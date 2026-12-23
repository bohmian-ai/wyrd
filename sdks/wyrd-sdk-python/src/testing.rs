//! `PyO3` boundary for the in-process Wyrd test server, `wyrd.testing`.
//!
//! [`WyrdTestServer`] is a Python context manager over the Rust-native
//! [`TestServer`] harness. Each method converts Python arguments, blocks on the
//! shared Wyrd runtime for the owning harness operation, and projects the
//! result back to plain Python values; server composition, fixtures, and
//! lifecycle stay in `wyrd-testing`. The module exists only with the SDK's
//! `testing` feature, so the production wheel never exposes it.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict, PyModule};
use secrecy::{ExposeSecret, SecretString};
use url::Url;
use wyrd_runtime::Permission;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_testing::github::{
    GithubAppMock as NativeGithubAppMock, GithubBrowser as NativeGithubBrowser, PullRequest,
};
use wyrd_testing::human_login::HumanSso;
use wyrd_testing::{
    Bootstrap, UnmigratedDatabase as EmptyDatabase, WyrdTestServer as TestServer,
    WyrdTestServerError,
};
use wyrd_utils::py::{WyrdPyError, WyrdPyResult, json_to_pyobject, pyobject_to_json};

/// Serializes every harness mutation of the `WYRD_*` endpoint variables.
static ENV_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();

/// Returns the process-wide lock guarding harness environment mutations.
fn env_mutex() -> &'static Mutex<()> {
    ENV_MUTEX.get_or_init(|| Mutex::new(()))
}

/// Endpoint variables captured before a context manager publishes its own,
/// restored on exit.
struct EnvSnapshot {
    /// Prior `WYRD_SERVER_URL`.
    server_url: Option<String>,
    /// Prior `WYRD_GRPC_URL`.
    grpc_url: Option<String>,
    /// Prior `WYRD_API_KEY`.
    api_key: Option<String>,
}

impl EnvSnapshot {
    /// Reads the current endpoint variables from the process environment.
    fn capture() -> Self {
        Self {
            server_url: std::env::var("WYRD_SERVER_URL").ok(),
            grpc_url: std::env::var("WYRD_GRPC_URL").ok(),
            api_key: std::env::var("WYRD_API_KEY").ok(),
        }
    }

    /// Republishes every captured value, removing variables that were unset.
    ///
    /// # Errors
    /// Returns a Python error when `os.environ` cannot be updated.
    fn restore(self, py: Python<'_>) -> WyrdPyResult<()> {
        for (key, value) in [
            ("WYRD_SERVER_URL", self.server_url),
            ("WYRD_GRPC_URL", self.grpc_url),
            ("WYRD_API_KEY", self.api_key),
        ] {
            publish_env(py, key, value.as_deref())?;
        }
        Ok(())
    }
}

/// Publishes one harness endpoint variable to both environment views.
///
/// The Rust client tier resolves from the process environment, while Python
/// code reads `os.environ`, which the interpreter builds once at start.
/// Assigning or deleting an `os.environ` item also calls `putenv` or
/// `unsetenv`, so writing through it keeps a Python caller and a Rust client
/// in agreement on what the harness published.
///
/// # Errors
///
/// Returns a Python error when `os.environ` cannot be reached; deleting an
/// absent key is not an error.
fn publish_env(py: Python<'_>, key: &str, value: Option<&str>) -> WyrdPyResult<()> {
    let environ = py.import("os")?.getattr("environ")?;
    match value {
        Some(value) => environ.set_item(key, value)?,
        None => {
            if environ.contains(key)? {
                environ.del_item(key)?;
            }
        }
    }
    Ok(())
}

/// Python context manager for the Wyrd in-process test server.
#[pyclass(module = "wyrd._wyrd.testing")]
pub struct WyrdTestServer {
    /// Whether entering publishes the `WYRD_*` endpoint variables.
    mutate_env: bool,
    /// Whether the verification runtime is composed during the fixture.
    verification_runtime: bool,
    /// Root every built-in gateway adapter targets; `None` keeps a gateway
    /// that dispatches nothing unless `live_providers` is set.
    provider_base_url: Option<Url>,
    /// Whether every built-in gateway adapter targets its real provider
    /// endpoint, for the opt-in live smoke lane.
    live_providers: bool,
    /// Access-token lifetime in seconds, verified with no clock-skew
    /// allowance, for a journey that outlives its first token; `None` keeps
    /// the production lifetime.
    access_ttl_seconds: Option<i64>,
    /// Scribe outbox capacity in items, so a journey can fill verification
    /// staging with a few calls; `None` keeps the production capacity.
    scribe_outbox_capacity: Option<usize>,
    /// GitHub mock the deployment's GitHub App is configured against; `None`
    /// configures no App.
    github: Option<NativeGithubAppMock>,
    /// Direct verification deadline from arrival, replacing the default.
    verify_timeout_seconds: Option<f64>,
    /// Bound HTTP base URL while entered.
    base_url: Option<String>,
    /// Bound gRPC endpoint while entered.
    grpc_url: Option<String>,
    /// Writer service API key bootstrapped on entry.
    api_key: Option<String>,
    /// Fixture data tenant id while entered.
    tenant_id: Option<String>,
    /// Running harness while entered.
    server: Option<TestServer>,
    /// Endpoint variables to restore on exit when `mutate_env` published them.
    env_snapshot: Option<EnvSnapshot>,
    /// Principal `scoped_api_key` bootstrapped for each seeded role, so
    /// `revoke_scoped_role` can revoke that exact grant.
    scoped_principals: Mutex<BTreeMap<String, Bootstrap>>,
}

#[pymethods]
impl WyrdTestServer {
    /// Creates an unstarted server; `__enter__` boots it.
    ///
    /// `provider_base_url` roots every built-in gateway adapter at one local
    /// mock upstream (`OpenAI` under `/v1`), so gateway journeys dispatch over
    /// HTTP with the harness's operator credential bindings; without it the
    /// gateway reaches no provider. Verifier agent checks reach that upstream
    /// through the gateway. `live_providers` instead points every
    /// built-in adapter at its real provider endpoint, which only the opt-in
    /// live smoke lane asks for. `access_ttl_seconds` mints access tokens of that lifetime,
    /// verified with no clock-skew allowance, so a journey can outlive one.
    /// `scribe_outbox_capacity` replaces the Scribe outbox capacity.
    /// The keyword-only `deployment` options: `github` configures the
    /// deployment's GitHub App against that mock; `verify_timeout_seconds`
    /// ends each direct verification that long after its arrival.
    ///
    /// # Errors
    /// Raises the harness error when `provider_base_url` is not an absolute
    /// URL, or when it is combined with `live_providers`, and `TypeError` for
    /// an unknown or mistyped `deployment` option.
    #[new]
    #[pyo3(signature = (mutate_env = true, verification_runtime = false, provider_base_url = None, live_providers = false, access_ttl_seconds = None, scribe_outbox_capacity = None, **deployment))]
    fn __new__(
        mutate_env: bool,
        verification_runtime: bool,
        provider_base_url: Option<&str>,
        live_providers: bool,
        access_ttl_seconds: Option<i64>,
        scribe_outbox_capacity: Option<usize>,
        deployment: Option<&Bound<'_, PyDict>>,
    ) -> WyrdPyResult<Self> {
        let mut github = None;
        let mut verify_timeout_seconds = None;
        for (key, value) in deployment.into_iter().flatten() {
            match key.extract::<String>()?.as_str() {
                "github" => {
                    github = value
                        .extract::<Option<PyRef<'_, GithubAppMock>>>()?
                        .map(|mock| mock.inner.clone());
                }
                "verify_timeout_seconds" => verify_timeout_seconds = value.extract()?,
                other => {
                    return Err(PyTypeError::new_err(format!(
                        "WyrdTestServer() got an unexpected keyword argument '{other}'"
                    ))
                    .into());
                }
            }
        }
        if live_providers && provider_base_url.is_some() {
            return Err(harness_error(
                "provider_base_url and live_providers are mutually exclusive",
            ));
        }
        let provider_base_url = provider_base_url
            .map(|base| {
                Url::parse(base)
                    .map_err(|error| harness_error(format!("invalid provider_base_url: {error}")))
            })
            .transpose()?;
        Ok(Self {
            mutate_env,
            verification_runtime,
            provider_base_url,
            live_providers,
            access_ttl_seconds,
            scribe_outbox_capacity,
            github,
            verify_timeout_seconds,
            base_url: None,
            grpc_url: None,
            api_key: None,
            tenant_id: None,
            server: None,
            env_snapshot: None,
            scoped_principals: Mutex::new(BTreeMap::new()),
        })
    }

    /// Start a bound server, bootstrap its writer service key, and optionally
    /// publish the endpoints through the documented `WYRD_*` environment vars.
    ///
    /// # Errors
    /// Returns a Python error when server startup, service bootstrap, or
    /// environment setup cannot complete.
    fn __enter__(mut slf: PyRefMut<'_, Self>) -> WyrdPyResult<PyRefMut<'_, Self>> {
        let root = slf.provider_base_url.clone();
        let live_providers = slf.live_providers;
        let verification_runtime = slf.verification_runtime;
        let access_ttl_seconds = slf.access_ttl_seconds;
        let scribe_outbox_capacity = slf.scribe_outbox_capacity;
        let github = slf.github.clone();
        let verify_timeout = slf
            .verify_timeout_seconds
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|error| harness_error(format!("invalid verify_timeout_seconds: {error}")))?;
        let (server, api_key) = slf
            .py()
            .detach(|| {
                wyrd_runtime::runtime().block_on(async {
                    let mut builder = TestServer::builder();
                    if verification_runtime {
                        builder = builder.with_verification_runtime_for_test();
                    }
                    if let Some(capacity) = scribe_outbox_capacity {
                        builder = builder.with_scribe_outbox_capacity_for_test(capacity);
                    }
                    if let Some(timeout) = verify_timeout {
                        builder = builder.with_verify_timeout_for_test(timeout);
                    }
                    if let Some(seconds) = access_ttl_seconds {
                        builder = builder
                            .with_access_ttl(chrono::Duration::seconds(seconds))
                            .with_auth_verify_settings(wyrd_auth_verify::WyrdAuthVerifySettings {
                                allowed_clock_skew: std::time::Duration::ZERO,
                            });
                    }
                    if let Some(mock) = &github {
                        builder = builder.with_github_app_for_test(mock);
                    }
                    if let Some(root) = root {
                        builder = builder.with_gateway_provider_root_for_test(root);
                    } else if live_providers {
                        builder = builder.with_live_gateway_providers_for_test();
                    }
                    let server = Box::pin(builder.start_bound()).await?;
                    let bootstrap = server
                        .bootstrap_service("python-integration-writer", &["admin"])
                        .await?;
                    let Bootstrap::Machine { api_key, .. } = bootstrap else {
                        return Err(WyrdError::HarnessStart {
                            message: "Python test server writer bootstrap returned a user"
                                .to_owned(),
                            details: serde_json::json!({}),
                        });
                    };
                    Ok((server, api_key.expose_secret().to_owned()))
                })
            })
            .map_err(WyrdPyError::from)?;
        let base_url = server.base_url().unwrap_or("").to_owned();
        let grpc_url = server.grpc_url().unwrap_or_default();

        if slf.mutate_env {
            let _guard = env_mutex()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let snapshot = EnvSnapshot::capture();
            let py = slf.py();
            publish_env(py, "WYRD_SERVER_URL", Some(&base_url))?;
            publish_env(py, "WYRD_GRPC_URL", Some(&grpc_url))?;
            publish_env(py, "WYRD_API_KEY", Some(&api_key))?;
            slf.env_snapshot = Some(snapshot);
        }

        slf.tenant_id = Some(server.data_tenant_id().to_string());
        slf.base_url = Some(base_url);
        slf.grpc_url = Some(grpc_url);
        slf.api_key = Some(api_key);
        slf.server = Some(server);
        Ok(slf)
    }

    /// Restores published endpoint variables and shuts the server down.
    ///
    /// Never suppresses an exception raised inside the `with` block.
    ///
    /// # Errors
    /// Returns a Python error when `os.environ` cannot be restored.
    fn __exit__(
        &mut self,
        py: Python<'_>,
        _exc_type: Option<Bound<'_, PyAny>>,
        _exc_value: Option<Bound<'_, PyAny>>,
        _traceback: Option<Bound<'_, PyAny>>,
    ) -> WyrdPyResult<bool> {
        if let Some(snapshot) = self.env_snapshot.take() {
            let _guard = env_mutex()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            snapshot.restore(py)?;
        }
        if let Some(server) = self.server.take() {
            py.detach(|| {
                wyrd_runtime::runtime().block_on(async {
                    let _ = server.shutdown().await;
                });
            });
        }
        Ok(false)
    }

    /// Bound HTTP base URL.
    ///
    /// # Errors
    /// Raises the harness error outside the context manager.
    #[getter]
    fn base_url(&self) -> WyrdPyResult<String> {
        self.base_url.clone().ok_or_else(not_started)
    }

    /// Bound gRPC endpoint, for a client built against a server entered with
    /// `mutate_env=False`.
    ///
    /// # Errors
    /// Raises the harness error outside the context manager.
    #[getter]
    fn grpc_url(&self) -> WyrdPyResult<String> {
        self.grpc_url.clone().ok_or_else(not_started)
    }

    /// Writer service API key bootstrapped on entry.
    ///
    /// # Errors
    /// Raises the harness error outside the context manager.
    #[getter]
    fn api_key(&self) -> WyrdPyResult<String> {
        self.api_key.clone().ok_or_else(not_started)
    }

    /// Fixture data tenant id.
    ///
    /// # Errors
    /// Raises the harness error outside the context manager.
    #[getter]
    fn tenant_id(&self) -> WyrdPyResult<String> {
        self.tenant_id.clone().ok_or_else(not_started)
    }

    /// Fixture tenant slug, the tenant a browser signs in to.
    ///
    /// # Errors
    /// Raises the harness error outside the context manager.
    #[getter]
    fn tenant_slug(&self) -> WyrdPyResult<String> {
        Ok(self.started()?.pg_fixture().tenant_slug().to_owned())
    }

    /// Exchanges the harness's retained API key for a bearer access token.
    ///
    /// Lets a Python test hand an unmodified OTLP exporter or provider SDK the
    /// Wyrd access token it needs. The key itself never leaves the harness.
    ///
    /// # Errors
    ///
    /// Raises the harness error when the context manager is inactive, and a
    /// Wyrd Python error when the exchange route refuses the key.
    fn access_token(&self, py: Python<'_>) -> WyrdPyResult<String> {
        let server = self.started()?;
        let api_key = self.api_key.as_ref().ok_or_else(not_started)?;
        let key = SecretString::from(api_key.clone());
        py.detach(|| wyrd_runtime::runtime().block_on(server.exchange_api_key(&key)))
            .map_err(py_error)
    }

    /// Bootstrap a service principal, returning its scoped API key string.
    ///
    /// `roles` is a list of Wyrd built-in role names; an empty list creates a
    /// principal with no grants (useful for negative RBAC journeys). Must be
    /// called inside the context manager.
    ///
    /// # Errors
    /// Raises a Wyrd Python error when the context manager is inactive or
    /// bootstrap fails or yields a user.
    #[pyo3(signature = (roles, name = "svc"))]
    fn bootstrap_service(
        &self,
        py: Python<'_>,
        roles: Vec<String>,
        name: &str,
    ) -> WyrdPyResult<String> {
        let server = self.started()?;
        let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
        let bootstrap = py
            .detach(|| wyrd_runtime::runtime().block_on(server.bootstrap_service(name, &roles)))
            .map_err(py_error)?;
        machine_key(
            bootstrap,
            "expected Machine bootstrap from bootstrap_service",
        )
    }

    /// Issue a key for the tenant's unbound administrator, the key `wyrd
    /// setup` prints.
    ///
    /// Must be called inside the context manager.
    ///
    /// # Errors
    /// Raises a Wyrd Python error when the context manager is inactive or the
    /// key cannot be issued.
    fn tenant_admin_key(&self, py: Python<'_>) -> WyrdPyResult<String> {
        let server = self.started()?;
        let key = py
            .detach(|| wyrd_runtime::runtime().block_on(server.tenant_admin_key()))
            .map_err(py_error)?;
        Ok(key.expose_secret().to_owned())
    }

    /// Bootstrap a signed-in user holding identity-provider `roles`,
    /// returning the user's principal id.
    ///
    /// The roles are recorded as a login would record them, so a journey can
    /// prove a direct grant coexists with them. Must be called inside the
    /// context manager.
    ///
    /// # Errors
    /// Raises a Wyrd Python error when the context manager is inactive or
    /// bootstrap fails.
    #[pyo3(signature = (roles, name))]
    fn bootstrap_user(
        &self,
        py: Python<'_>,
        roles: Vec<String>,
        name: &str,
    ) -> WyrdPyResult<String> {
        let server = self.started()?;
        let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
        let bootstrap = py
            .detach(|| wyrd_runtime::runtime().block_on(server.bootstrap_user(name, &roles)))
            .map_err(py_error)?;
        Ok(bootstrap.id().to_string())
    }

    /// Create a local password User `name` holding the built-in `roles`, sign
    /// them in, and create one of their own keys limited to `ceiling` through
    /// the production routes; returns the principal id and the key. Must be
    /// called inside the context manager.
    ///
    /// # Errors
    /// Raises a Wyrd Python error when the context manager is inactive or a
    /// route refuses.
    #[pyo3(signature = (roles, name, ceiling))]
    fn bootstrap_user_key(
        &self,
        py: Python<'_>,
        roles: Vec<String>,
        name: &str,
        ceiling: Vec<String>,
    ) -> WyrdPyResult<(String, String)> {
        let server = self.started()?;
        let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
        let ceiling: Vec<&str> = ceiling.iter().map(String::as_str).collect();
        let (id, key) = py
            .detach(|| {
                wyrd_runtime::runtime().block_on(server.bootstrap_user_key(name, &roles, &ceiling))
            })
            .map_err(py_error)?;
        Ok((id.to_string(), key.expose_secret().to_owned()))
    }

    /// Create a local password User `name` holding the built-in `roles`, sign
    /// them in, and create one of their own keys limited to `ceiling` through
    /// the production routes; returns the principal id, password, and key. Must
    /// be called inside the context manager.
    ///
    /// # Errors
    /// Raises a Wyrd Python error when the context manager is inactive or a
    /// route refuses.
    #[pyo3(signature = (roles, name, ceiling))]
    fn bootstrap_password_user_key(
        &self,
        py: Python<'_>,
        roles: Vec<String>,
        name: &str,
        ceiling: Vec<String>,
    ) -> WyrdPyResult<(String, String, String)> {
        let server = self.started()?;
        let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
        let ceiling: Vec<&str> = ceiling.iter().map(String::as_str).collect();
        let (id, password, key) = py
            .detach(|| {
                wyrd_runtime::runtime().block_on(server.bootstrap_password_user_key_in_tenant(
                    server.data_tenant_id(),
                    server.pg_fixture().tenant_slug(),
                    name,
                    &roles,
                    &ceiling,
                ))
            })
            .map_err(py_error)?;
        Ok((
            id.to_string(),
            password.expose_secret().to_owned(),
            key.expose_secret().to_owned(),
        ))
    }

    /// Create a local password User `name` in tenant `tenant_id` (route slug
    /// `slug`) holding `roles`, sign them in, and create one of their own keys
    /// limited to `ceiling`; returns the principal id, password, and key.
    ///
    /// # Errors
    /// Raises a harness error when `tenant_id` does not parse, or a Wyrd
    /// Python error when the context manager is inactive or a route refuses.
    #[pyo3(signature = (tenant_id, slug, roles, name, ceiling))]
    fn bootstrap_password_user_key_in_tenant(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        slug: &str,
        roles: Vec<String>,
        name: &str,
        ceiling: Vec<String>,
    ) -> WyrdPyResult<(String, String, String)> {
        let server = self.started()?;
        let tenant_id = tenant_id
            .parse::<DataTenantId>()
            .map_err(|error| harness_error(format!("invalid tenant id: {error}")))?;
        let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
        let ceiling: Vec<&str> = ceiling.iter().map(String::as_str).collect();
        let (id, password, key) = py
            .detach(|| {
                wyrd_runtime::runtime().block_on(
                    server.bootstrap_password_user_key_in_tenant(
                        tenant_id, slug, name, &roles, &ceiling,
                    ),
                )
            })
            .map_err(py_error)?;
        Ok((
            id.to_string(),
            password.expose_secret().to_owned(),
            key.expose_secret().to_owned(),
        ))
    }

    /// Store `count` valid keys for User `user` sharing one creation time,
    /// so their listing pages across timestamp ties; returns their ids.
    ///
    /// # Errors
    /// Raises a harness error for an invalid principal id, and a Wyrd
    /// Python error when the context manager is inactive or the write fails.
    fn seed_user_keys(
        &self,
        py: Python<'_>,
        user: &str,
        count: usize,
    ) -> WyrdPyResult<Vec<String>> {
        let server = self.started()?;
        let user = user
            .parse::<wyrd_runtime::PrincipalId>()
            .map_err(|error| harness_error(format!("invalid principal id: {error}")))?;
        let ids = py
            .detach(|| wyrd_runtime::runtime().block_on(server.seed_user_keys(user, count)))
            .map_err(py_error)?;
        Ok(ids.iter().map(ToString::to_string).collect())
    }

    /// Issue an API key for a registered Service Card's family runtime account.
    ///
    /// A credential fixture: the account restricted to the Card's family is
    /// reused or created and granted `roles`, standing in for the operator
    /// who provisions accounts in a deployment.
    ///
    /// # Errors
    /// Raises a harness error for an invalid Card identity or a failed write.
    fn credential_registered_service(
        &self,
        py: Python<'_>,
        card_ref: &str,
        roles: Vec<String>,
    ) -> WyrdPyResult<String> {
        let server = self.started()?;
        let card_ref = card_ref
            .parse::<wyrd_spec::reference::CardRef>()
            .map_err(|error| harness_error(format!("invalid card identity: {error}")))?;
        let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
        let bootstrap = py
            .detach(|| {
                wyrd_runtime::runtime()
                    .block_on(server.credential_registered_service(&card_ref, &roles))
            })
            .map_err(py_error)?;
        machine_key(bootstrap, "expected a machine bootstrap")
    }

    /// Mint an API key for a principal holding exactly `permissions`.
    ///
    /// Each permission is either a `resource:action` string, which grants every
    /// object of that operation, or a dict in the persisted typed permission
    /// projection (`resource`, `action`, `scope`), which expresses object
    /// scope such as one gateway model. This is the door a journey uses to
    /// prove an access gate from the caller's side: it seeds one role carrying
    /// only those grants and bootstraps a service named `role` onto it. A dict
    /// is stored as given, so one the current schema rejects reaches the
    /// server and is refused by its own issuance decode.
    ///
    /// # Errors
    ///
    /// Raises the harness error for an unparsable permission string, and a Wyrd
    /// Python error when the context manager is inactive or role seeding or
    /// bootstrapping fails.
    fn scoped_api_key(
        &self,
        py: Python<'_>,
        role: &str,
        permissions: Vec<Bound<'_, PyAny>>,
    ) -> WyrdPyResult<String> {
        let server = self.started()?;
        let dumps = py
            .import("json")
            .and_then(|json| json.getattr("dumps"))
            .map_err(harness_error)?;
        let parsed = permissions
            .iter()
            .map(|value| {
                if let Ok(token) = value.extract::<String>() {
                    let permission = token.parse::<Permission>().map_err(|_| {
                        harness_error(format!("`{token}` is not a resource:action permission"))
                    })?;
                    return serde_json::to_value(permission).map_err(harness_error);
                }
                let json: String = dumps
                    .call1((value,))
                    .and_then(|dumped| dumped.extract())
                    .map_err(harness_error)?;
                serde_json::from_str::<serde_json::Value>(&json).map_err(harness_error)
            })
            .collect::<WyrdPyResult<Vec<_>>>()?;
        let bootstrap = py
            .detach(|| {
                wyrd_runtime::runtime().block_on(async {
                    server.seed_role(role, &parsed).await?;
                    server.bootstrap_service(role, &[role]).await
                })
            })
            .map_err(py_error)?;
        self.scoped_principals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(role.to_owned(), bootstrap.clone());
        machine_key(bootstrap, "expected a machine bootstrap")
    }

    /// Revoke `role` from the service `scoped_api_key` bootstrapped for it.
    ///
    /// Removes the durable role grant through the harness's tenant role setup.
    /// Access tokens exchanged afterwards resolve the revoked grant set.
    ///
    /// # Errors
    ///
    /// Raises the harness error when `scoped_api_key` never seeded `role`, and
    /// a Wyrd Python error when the context manager is inactive or the
    /// revocation write fails.
    fn revoke_scoped_role(&self, py: Python<'_>, role: &str) -> WyrdPyResult<()> {
        let server = self.started()?;
        let principal = self
            .scoped_principals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(role)
            .cloned()
            .ok_or_else(|| harness_error(format!("no scoped principal holds role `{role}`")))?;
        py.detach(|| wyrd_runtime::runtime().block_on(server.revoke_role(&principal, role)))
            .map_err(py_error)
    }

    /// Provision a second tenant so a journey can prove cross-tenant isolation.
    ///
    /// The tenant is seeded through the same operator path the Rust harness
    /// uses, so a Python journey observes the production tenancy boundary
    /// rather than a fixture-only one.
    ///
    /// # Errors
    ///
    /// Raises a Wyrd Python error when the context manager is inactive or the
    /// tenant cannot be seeded.
    #[pyo3(signature = (slug))]
    fn seed_tenant(&self, py: Python<'_>, slug: &str) -> WyrdPyResult<String> {
        let server = self.started()?;
        let tenant_id = py
            .detach(|| wyrd_runtime::runtime().block_on(server.seed_tenant(slug)))
            .map_err(py_error)?;
        Ok(tenant_id.to_string())
    }

    /// Bootstrap a service principal under an explicit tenant.
    ///
    /// Pairs with [`seed_tenant`](Self::seed_tenant): the returned API key is
    /// the caller identity a cross-tenant journey uses to prove that the other
    /// tenant's Cards are unreachable.
    ///
    /// # Errors
    ///
    /// Raises a Wyrd Python error when the context manager is inactive, the
    /// tenant id does not parse, bootstrapping fails, or the bootstrap is not a
    /// machine principal.
    #[pyo3(signature = (tenant_id, roles, name = "svc"))]
    fn bootstrap_service_in_tenant(
        &self,
        py: Python<'_>,
        tenant_id: &str,
        roles: Vec<String>,
        name: &str,
    ) -> WyrdPyResult<String> {
        let server = self.started()?;
        let tenant_id = tenant_id
            .parse::<DataTenantId>()
            .map_err(|error| harness_error(format!("invalid tenant id: {error}")))?;
        let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
        let bootstrap = py
            .detach(|| {
                wyrd_runtime::runtime()
                    .block_on(server.bootstrap_service_in_tenant(tenant_id, name, &roles))
            })
            .map_err(py_error)?;
        machine_key(
            bootstrap,
            "expected a machine bootstrap from bootstrap_service_in_tenant",
        )
    }

    /// Move every accepted Bifrost row as far as `to`, then confirm it is there.
    ///
    /// `to` is where the next query reads the rows from:
    ///
    /// - `published` (the default): the outbox settles, every generation
    ///   freezes and stages, and the staged runs publish as hot objects;
    /// - `staged`: the outbox settles and every generation freezes into a
    ///   durable staged run, and nothing publishes; or
    /// - `memtable`: only the outbox settles, so every row is still in the
    ///   writable memtable.
    ///
    /// For `staged` and `memtable` the harness then reads where Scribe serves
    /// each generation from and refuses a state other than the one asked for,
    /// so a query that follows really reads that state. The harness bounds
    /// every step, so a Scribe that cannot settle fails the calling journey
    /// instead of blocking the interpreter thread forever.
    ///
    /// # Errors
    /// Raises a harness error for an unknown `to` or when the rows are not in
    /// the requested state, and a Wyrd Python error when the context manager
    /// is inactive, the production Scribe path cannot commit its buffered
    /// rows, or a step does not settle within the harness bound.
    #[pyo3(signature = (to = "published"))]
    fn flush_bifrost(&self, py: Python<'_>, to: &str) -> WyrdPyResult<()> {
        let server = self.started()?;
        let runtime = wyrd_runtime::runtime();
        match to {
            "published" => py
                .detach(|| runtime.block_on(server.flush_bifrost()))
                .map_err(py_error),
            "staged" => {
                py.detach(|| runtime.block_on(server.settle_bifrost_outbox()))
                    .map_err(py_error)?;
                py.detach(|| runtime.block_on(server.stage_bifrost_writable_for_test()))
                    .map_err(py_error)?;
                let found = hot_authorities(server)?;
                if found.is_empty() || found.iter().any(|label| *label != "staged_run") {
                    return Err(harness_error(format!(
                        "expected every generation in a staged run, found {found:?}"
                    )));
                }
                Ok(())
            }
            "memtable" => {
                py.detach(|| runtime.block_on(server.settle_bifrost_outbox()))
                    .map_err(py_error)?;
                // Scribe lists a generation only once it freezes, so an empty
                // list means every row is still in the writable memtable.
                let found = hot_authorities(server)?;
                if !found.is_empty() {
                    return Err(harness_error(format!(
                        "expected every row in the writable memtable, found {found:?}"
                    )));
                }
                Ok(())
            }
            other => Err(harness_error(format!(
                "flush_bifrost(to={other:?}): expected \"memtable\", \"staged\", or \"published\""
            ))),
        }
    }

    /// Publish every accepted row and record its usage, so a following
    /// usage read reports it.
    ///
    /// Runs the production usage projector, which the pod otherwise runs
    /// every minute, until every published summary is recorded.
    ///
    /// # Errors
    /// Raises a Wyrd Python error when the context manager is inactive, the
    /// rows cannot publish, or a summary is still unrecorded after the
    /// harness bound.
    fn project_usage(&self, py: Python<'_>) -> WyrdPyResult<()> {
        let server = self.started()?;
        py.detach(|| wyrd_runtime::runtime().block_on(server.project_usage()))
            .map_err(py_error)
    }

    /// Bring a binding's schedule cursor to database time, so the
    /// verification runtime schedules its next occurrence now.
    ///
    /// # Errors
    /// Raises a harness error for an invalid binding ID, and a Wyrd Python
    /// error when the context manager is inactive or the update fails.
    fn make_binding_due(&self, py: Python<'_>, binding_id: &str) -> WyrdPyResult<()> {
        let server = self.started()?;
        let binding = binding_id.parse().map_err(harness_error)?;
        py.detach(|| wyrd_runtime::runtime().block_on(server.make_binding_due(binding)))
            .map_err(py_error)
    }

    /// Remove a settled execution's scheduling row, so a journey reads the
    /// execution from its retained records alone.
    ///
    /// # Errors
    /// Raises a harness error for an invalid execution ID, and a Wyrd Python
    /// error when the context manager is inactive, the execution has no
    /// settled row, or the delete fails.
    fn remove_settled_execution_row(&self, py: Python<'_>, execution_id: &str) -> WyrdPyResult<()> {
        let server = self.started()?;
        let execution = execution_id.parse().map_err(harness_error)?;
        py.detach(|| {
            wyrd_runtime::runtime().block_on(server.remove_settled_execution_row(execution))
        })
        .map_err(py_error)
    }

    /// Admit one execution of a fresh Drift Verifier named `name` and hold it
    /// running with the harness's four fixed publications.
    ///
    /// Returns the execution ID and the Verifier Card UID. Only for a server
    /// started without `verification_runtime`, which would race the claim.
    ///
    /// # Errors
    /// Raises a Wyrd Python error when the context manager is inactive,
    /// `name` is not a Card name, or the submission or a publication is
    /// refused.
    fn hold_publications(&self, py: Python<'_>, name: &str) -> WyrdPyResult<(String, String)> {
        let server = self.started()?;
        let (execution, verifier) = py
            .detach(|| wyrd_runtime::runtime().block_on(server.hold_publications(name)))
            .map_err(py_error)?;
        Ok((execution.to_string(), verifier.to_string()))
    }

    /// Wait until Drift Verifier `verifier`'s fitted baseline is ready.
    ///
    /// `verifier` is the Verifier Card UID and `timeout` is in seconds. The
    /// GIL is released while the harness polls the baseline status a Card read
    /// serves.
    ///
    /// # Errors
    /// Raises a harness error for an invalid UID or a negative or non-finite
    /// `timeout`, `WYRD_VERIFICATION_409_BASELINE_NOT_READY` carrying the last
    /// observed baseline state when `timeout` elapses first, and a Wyrd Python
    /// error when the context manager is inactive or the status read fails.
    fn wait_for_baseline(&self, py: Python<'_>, verifier: &str, timeout: f64) -> WyrdPyResult<()> {
        let server = self.started()?;
        let verifier = verifier.parse().map_err(harness_error)?;
        let timeout = Duration::try_from_secs_f64(timeout).map_err(harness_error)?;
        py.detach(|| wyrd_runtime::runtime().block_on(server.wait_for_baseline(&verifier, timeout)))
            .map_err(py_error)
    }

    /// Stage, test, and activate the identity lane's Keycloak sign-in for the
    /// tenant `admin_key` administers, mapping `wyrd-admins` to `admin`,
    /// `wyrd-editors` to `editor`, and `wyrd-viewers` to `viewer`.
    ///
    /// Needs the identity lane's Keycloak.
    ///
    /// # Errors
    /// Raises the harness error outside the context manager.
    ///
    /// # Panics
    /// Panics (a Python `PanicException`) when any served step fails.
    fn activate_human_sso(&self, py: Python<'_>, admin_key: &str) -> WyrdPyResult<()> {
        let sso = HumanSso::new(&self.base_url()?);
        py.detach(|| wyrd_runtime::runtime().block_on(sso.activate_keycloak(admin_key)));
        Ok(())
    }

    /// Log `username` in to `tenant` through the RFC 8628 device login and
    /// save the credential under the Wyrd configuration directory `config_home`,
    /// exactly as `wyrd auth login` does.
    ///
    /// # Errors
    /// Raises the harness error outside the context manager.
    ///
    /// # Panics
    /// Panics (a Python `PanicException`) when the login or the save fails.
    fn save_human_login(
        &self,
        py: Python<'_>,
        config_home: PathBuf,
        tenant: &str,
        username: &str,
        password: &str,
    ) -> WyrdPyResult<()> {
        let sso = HumanSso::new(&self.base_url()?);
        py.detach(move || {
            wyrd_runtime::runtime().block_on(sso.save_login(
                &config_home,
                tenant,
                username,
                password,
            ))
        });
        Ok(())
    }

    /// Make the saved login for `tenant` under `config_home` stale, so the
    /// next client renews it.
    ///
    /// # Errors
    /// Raises the harness error outside the context manager.
    ///
    /// # Panics
    /// Panics (a Python `PanicException`) when the login is missing or cannot
    /// be saved.
    fn expire_saved_login(
        &self,
        py: Python<'_>,
        config_home: PathBuf,
        tenant: &str,
    ) -> WyrdPyResult<()> {
        let sso = HumanSso::new(&self.base_url()?);
        py.detach(move || sso.expire_saved(&config_home, tenant));
        Ok(())
    }

    /// Whether the saved login for `tenant` under `config_home` holds an
    /// expired access token, so a journey can prove a renewal was saved.
    ///
    /// # Errors
    /// Raises the harness error outside the context manager.
    ///
    /// # Panics
    /// Panics (a Python `PanicException`) when the login is missing.
    fn saved_login_is_stale(
        &self,
        py: Python<'_>,
        config_home: PathBuf,
        tenant: &str,
    ) -> WyrdPyResult<bool> {
        let sso = HumanSso::new(&self.base_url()?);
        Ok(py.detach(move || sso.saved_is_stale(&config_home, tenant)))
    }

    /// Revoke the server-side refresh chain of the saved login for `tenant`
    /// under `config_home` without touching the record, as another device's
    /// logout would.
    ///
    /// # Errors
    /// Raises the harness error outside the context manager.
    ///
    /// # Panics
    /// Panics (a Python `PanicException`) when the login is not ready or the
    /// server refuses the revocation.
    fn revoke_saved_login(
        &self,
        py: Python<'_>,
        config_home: PathBuf,
        tenant: &str,
    ) -> WyrdPyResult<()> {
        let sso = HumanSso::new(&self.base_url()?);
        py.detach(move || {
            wyrd_runtime::runtime().block_on(sso.revoke_saved(&config_home, tenant));
        });
        Ok(())
    }

    /// Charge all process memory available now but `leave` bytes until the
    /// returned hold is released, charged to Verification, so a hosted
    /// verification waits while the hold keeps Verification over its
    /// contended share and one whose request does not fit is refused.
    ///
    /// # Errors
    /// Raises the harness error outside the context manager or when the
    /// server hosts no Verifiers.
    fn occupy_hosted_memory(&self, leave: u64) -> WyrdPyResult<HeldMemory> {
        let server = self.started()?;
        let _runtime = wyrd_runtime::runtime().enter();
        let charge = server.occupy_hosted_memory(leave).map_err(harness_error)?;
        Ok(HeldMemory {
            charge: Mutex::new(Some(charge)),
        })
    }

    /// Wait until exactly `count` hosted Python operations wait for process
    /// memory; `timeout` is in seconds and the GIL is released meanwhile.
    ///
    /// # Errors
    /// Raises the harness error when `timeout` elapses first, for a negative
    /// or non-finite `timeout`, outside the context manager, or when the
    /// server hosts no Verifiers.
    fn wait_for_hosted_waiters(
        &self,
        py: Python<'_>,
        count: usize,
        timeout: f64,
    ) -> WyrdPyResult<()> {
        let server = self.started()?;
        let timeout = Duration::try_from_secs_f64(timeout).map_err(harness_error)?;
        py.detach(|| {
            wyrd_runtime::runtime().block_on(server.wait_for_hosted_waiters(count, timeout))
        })
        .map_err(harness_error)
    }
}

impl WyrdTestServer {
    /// The running harness.
    ///
    /// # Errors
    /// Returns the harness error when the context manager is not entered.
    fn started(&self) -> WyrdPyResult<&TestServer> {
        self.server.as_ref().ok_or_else(not_started)
    }
}

/// API key of a machine `bootstrap`.
///
/// # Errors
/// Returns the harness error carrying `unexpected` for a user bootstrap.
fn machine_key(bootstrap: Bootstrap, unexpected: &str) -> WyrdPyResult<String> {
    match bootstrap {
        Bootstrap::Machine { api_key, .. } => Ok(api_key.expose_secret().to_owned()),
        Bootstrap::User { .. } => Err(harness_error(unexpected)),
    }
}

/// Projects one harness failure onto the shared Wyrd boundary adapter.
fn py_error(error: WyrdTestServerError) -> WyrdPyError {
    WyrdPyError::from(WyrdError::from(error))
}

/// Where Scribe serves each frozen generation from, as its lifecycle label.
///
/// # Errors
/// Raises a Wyrd Python error when the server owns no Scribe.
fn hot_authorities(server: &TestServer) -> WyrdPyResult<Vec<&'static str>> {
    let authorities = server
        .bifrost_live_authorities_for_test()
        .map_err(py_error)?;
    Ok(authorities
        .iter()
        .map(|live| live.authority.label())
        .collect())
}

/// Builds the harness-start failure raised for a boundary-side refusal.
fn harness_error(error: impl Display) -> WyrdPyError {
    WyrdPyError::from(WyrdError::HarnessStart {
        message: error.to_string(),
        details: serde_json::json!({}),
    })
}

/// Build the harness failure raised when the server has not been started.
///
/// Every accessor requires the context manager to be entered first, so they
/// share one catalog-backed failure instead of raising a bare Python exception.
fn not_started() -> WyrdPyError {
    harness_error("WyrdTestServer not started (use as context manager)")
}

/// Python context manager over one isolated, unmigrated database.
///
/// Entering creates the database through the Rust fixture owner on the shared
/// runtime; exiting drops it. A deployment process under test receives
/// [`UnmigratedDatabase::url`] as its database URL and migrates it itself,
/// so the database lives exactly as long as the `with` block.
#[pyclass(module = "wyrd._wyrd.testing")]
pub struct UnmigratedDatabase {
    /// Created database while entered; dropping it removes the database.
    database: Option<EmptyDatabase>,
    /// Platform-login URL of the entered database.
    url: Option<SecretString>,
}

#[pymethods]
impl UnmigratedDatabase {
    /// Creates an unentered handle; `__enter__` creates the database.
    #[new]
    #[pyo3(signature = ())]
    fn __new__() -> Self {
        Self {
            database: None,
            url: None,
        }
    }

    /// Create the empty database and resolve its platform-login URL.
    ///
    /// # Errors
    /// Raises the harness error when the repository-managed test Postgres
    /// variables are unset or the database cannot be created.
    fn __enter__(mut slf: PyRefMut<'_, Self>) -> WyrdPyResult<PyRefMut<'_, Self>> {
        let database = slf
            .py()
            .detach(|| wyrd_runtime::runtime().block_on(EmptyDatabase::create()))
            .map_err(harness_error)?;
        slf.url = Some(database.url().map_err(harness_error)?);
        slf.database = Some(database);
        Ok(slf)
    }

    /// Drop the database, terminating any remaining connections to it.
    ///
    /// Never suppresses an exception raised inside the `with` block.
    fn __exit__(
        &mut self,
        _exc_type: Option<Bound<'_, PyAny>>,
        _exc_value: Option<Bound<'_, PyAny>>,
        _traceback: Option<Bound<'_, PyAny>>,
    ) -> bool {
        self.url = None;
        let _runtime = wyrd_runtime::runtime().enter();
        self.database = None;
        false
    }

    /// Platform-login URL of the entered database.
    ///
    /// # Errors
    /// Raises the harness error outside the context manager.
    #[getter]
    fn url(&self) -> WyrdPyResult<String> {
        self.url
            .as_ref()
            .map(|url| url.expose_secret().to_owned())
            .ok_or_else(|| harness_error("UnmigratedDatabase not entered (use as context manager)"))
    }
}

/// A loopback GitHub serving the test App, scripted by a journey and passed
/// to `WyrdTestServer(github=...)`.
#[pyclass(module = "wyrd._wyrd.testing")]
pub struct GithubAppMock {
    /// The Rust-native mock; clones share its state.
    inner: NativeGithubAppMock,
}

#[pymethods]
impl GithubAppMock {
    /// Start the mock on a loopback port.
    ///
    /// # Errors
    /// Raises the harness error when no port can be bound.
    #[new]
    #[pyo3(signature = ())]
    fn __new__() -> WyrdPyResult<Self> {
        Ok(Self {
            inner: NativeGithubAppMock::start().map_err(py_error)?,
        })
    }

    /// The host Wyrd reports in its connection view.
    #[getter]
    fn host(&self) -> String {
        self.inner.host()
    }

    /// Install the test App as `id` with `repositories` (id, `owner/name`).
    fn add_installation(&self, id: u64, repositories: Vec<(u64, String)>) {
        let repositories: Vec<(u64, &str)> = repositories
            .iter()
            .map(|(id, name)| (*id, name.as_str()))
            .collect();
        self.inner.add_installation(id, &repositories);
    }

    /// Create GitHub user `login` with access to `installations`.
    fn add_user(&self, login: &str, installations: Vec<u64>) {
        self.inner.add_user(login, &installations);
    }

    /// Deny user `login` repository `repository_id`.
    fn hide_repository(&self, login: &str, repository_id: u64) {
        self.inner.hide_repository(login, repository_id);
    }

    /// Sign the browser in to GitHub as `login`.
    fn sign_in(&self, login: &str) {
        self.inner.sign_in(login);
    }

    /// Make the install page select installation `id`.
    fn install_target(&self, id: u64) {
        self.inner.install_target(id);
    }

    /// Every code and token the mock issued plus the App's secrets.
    fn secrets(&self) -> Vec<String> {
        self.inner.secrets()
    }

    /// Make pull request `number` of `repository` open on `main` at
    /// `base_sha` with head `head_sha` from the same repository, or a draft
    /// or closed one, replacing any earlier state.
    #[pyo3(signature = (repository, number, base_sha, head_sha, *, draft = false, open = true))]
    fn set_pull_request(
        &self,
        repository: u64,
        number: u64,
        base_sha: &str,
        head_sha: &str,
        draft: bool,
        open: bool,
    ) {
        let mut pull_request = PullRequest::open(repository, base_sha, head_sha);
        pull_request.draft = draft;
        pull_request.open = open;
        self.inner
            .set_pull_request(repository, number, pull_request);
    }

    /// GitHub's `pull_request` webhook payload for `action` on pull request
    /// `number` of `repository` under `installation`, from its current state.
    ///
    /// # Errors
    /// Raises the harness error when the payload cannot convert.
    ///
    /// # Panics
    /// Panics when the mock holds no such pull request.
    fn pull_request_event(
        &self,
        py: Python<'_>,
        installation: u64,
        repository: u64,
        number: u64,
        action: &str,
    ) -> WyrdPyResult<Py<PyAny>> {
        Ok(json_to_pyobject(
            py,
            &self
                .inner
                .pull_request_event(installation, repository, number, action),
        )?)
    }

    /// Deliver webhook `event` with `payload` to `server_base`, signed with
    /// the configured secret, and return the HTTP status.
    ///
    /// # Errors
    /// Raises the harness error when `payload` is not JSON or the request
    /// cannot be sent.
    fn deliver(
        &self,
        py: Python<'_>,
        server_base: &str,
        event: &str,
        payload: &Bound<'_, PyAny>,
    ) -> WyrdPyResult<u16> {
        let payload = pyobject_to_json(payload)?;
        let status = py
            .detach(|| {
                wyrd_runtime::runtime().block_on(self.inner.deliver(server_base, event, &payload))
            })
            .map_err(py_error)?;
        Ok(status.as_u16())
    }
}

/// A browser signed in to one Wyrd tenant that follows redirects across Wyrd
/// and the GitHub mock, keeping Wyrd's cookies.
#[pyclass(module = "wyrd._wyrd.testing")]
pub struct GithubBrowser {
    /// The Rust-native browser.
    inner: NativeGithubBrowser,
}

#[pymethods]
impl GithubBrowser {
    /// Sign a browser in at `server_base` to tenant `tenant` as a local human
    /// password User through `POST /auth/browser/password/login`.
    ///
    /// # Errors
    /// Raises the harness error when sign-in refuses or cannot be sent.
    #[staticmethod]
    fn sign_in_password(
        py: Python<'_>,
        server_base: &str,
        tenant: &str,
        username: &str,
        password: &str,
    ) -> WyrdPyResult<Self> {
        let inner = py
            .detach(|| {
                wyrd_runtime::runtime().block_on(NativeGithubBrowser::sign_in_password(
                    server_base,
                    tenant,
                    username,
                    password,
                ))
            })
            .map_err(py_error)?;
        Ok(Self { inner })
    }

    /// Navigate to `url`, follow redirects, and return the final status, the
    /// final body (parsed JSON, else text), and every URL visited.
    ///
    /// # Errors
    /// Raises the harness error when a hop cannot be sent or the chain is
    /// longer than ten redirects.
    fn open(&mut self, py: Python<'_>, url: &str) -> WyrdPyResult<(u16, Py<PyAny>, Vec<String>)> {
        let inner = &mut self.inner;
        let answer = py
            .detach(|| wyrd_runtime::runtime().block_on(inner.open(url)))
            .map_err(py_error)?;
        let visited = answer.visited.iter().map(ToString::to_string).collect();
        Ok((answer.status, json_to_pyobject(py, &answer.body)?, visited))
    }
}

/// Process memory a journey holds charged on its test server.
///
/// A context manager: leaving the `with` block, or [`HeldMemory::release`],
/// returns the bytes, and so does dropping the hold.
#[pyclass(module = "wyrd._wyrd.testing")]
pub struct HeldMemory {
    /// The held charge until released.
    charge: Mutex<Option<wyrd_testing::server::OccupiedForTest>>,
}

#[pymethods]
impl HeldMemory {
    /// Return the hold itself; the memory is already held.
    const fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    /// Release the memory. Never suppresses an exception raised inside the
    /// `with` block.
    fn __exit__(
        &self,
        _exc_type: Option<Bound<'_, PyAny>>,
        _exc_value: Option<Bound<'_, PyAny>>,
        _traceback: Option<Bound<'_, PyAny>>,
    ) -> bool {
        self.release();
        false
    }

    /// Release the memory; releasing twice is a no-op.
    fn release(&self) {
        self.charge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

/// Registers the testing classes on the `wyrd._wyrd.testing` submodule.
///
/// # Errors
/// Returns a Python error when a class cannot be added.
pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add(
        "MIN_SCRIBE_OUTBOX_CAPACITY",
        wyrd_testing::WyrdTestServerBuilder::MIN_SCRIBE_OUTBOX_CAPACITY,
    )?;
    module.add_class::<WyrdTestServer>()?;
    module.add_class::<GithubAppMock>()?;
    module.add_class::<GithubBrowser>()?;
    module.add_class::<HeldMemory>()?;
    module.add_class::<UnmigratedDatabase>()
}
