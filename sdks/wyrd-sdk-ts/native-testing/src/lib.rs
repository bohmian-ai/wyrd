//! Test-tier napi projection of the in-process Wyrd server harness.

#![deny(missing_docs)]

use std::fmt::Display;
use std::path::Path;
use std::result::Result as StdResult;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow::datatypes::{DataType, Field};
use bifrost_oracle::catalog::{CreateTableRequest, TableRef};
use bifrost_oracle::namespaces::BifrostNamespace;
use napi::{Env, Error, JsValue, Result};
use napi_derive::napi;
use serde_json::Value;
use wyrd_spec::error::WyrdError;
use wyrd_testing::Bootstrap;
use wyrd_testing::github::GithubAppMock;
use wyrd_testing::human_login::HumanSso;
use wyrd_testing::server::{
    OccupiedForTest, WyrdTestServer, WyrdTestServerBuilder, WyrdTestServerError,
};

pub mod cli;
/// Test-tier napi projection of the loopback GitHub App and its browser.
pub mod github;

/// In-process server handle used only by TypeScript integration tests.
///
/// Journeys steer the server through exactly eight test controls, each backed
/// by the production code path: `flushBifrost`, `waitForBaseline`,
/// `makeBindingDue`, `holdPublications`, `staleConsoleProof`,
/// `withdrawPlatformPermission`, and, for
/// contended process memory, `occupyHostedMemory` and `waitForHostedWaiters`.
/// One more, `removeSettledExecutionRow`, stands in for cleanup of terminal
/// coordination state, which no production owner performs yet, and
/// `backdateUsagePricing` for the passage of the months a pricing revision
/// waits before it applies. One probe,
/// `bifrostReadDecisionCount`, reads the audited Bifrost reads so a page
/// journey asserts how many queries it ran. The remaining members start,
/// address, or credential the server.
#[napi]
pub struct NativeWyrdTestServer {
    /// Owned Rust harness dropped only after explicit asynchronous shutdown.
    server: Arc<Mutex<Option<WyrdTestServer>>>,
    /// Bound HTTP base URL.
    base_url: String,
    /// Bound gRPC ingest URL used by public TypeScript write journeys.
    grpc_url: String,
    /// Admin access token minted through the real auth route.
    token: String,
    /// Registered table reached by the public query journey.
    table_fqn: String,
    /// API key of the bootstrapped writer principal, for the write journey.
    api_key: String,
    /// Card the writer principal is scoped to, which its rows correlate to.
    card_ref: String,
    /// The loopback GitHub App the server is configured against, when started
    /// with `githubApp`.
    github: Option<GithubAppMock>,
}

#[napi]
impl NativeWyrdTestServer {
    /// Returns the bound HTTP base URL.
    #[napi(getter)]
    pub fn base_url(&self) -> String {
        self.base_url.clone()
    }

    /// Returns the bound gRPC ingest URL.
    #[napi(getter)]
    pub fn grpc_url(&self) -> String {
        self.grpc_url.clone()
    }

    /// Returns the integration-only admin bearer.
    #[napi(getter)]
    pub fn token(&self) -> String {
        self.token.clone()
    }

    /// Returns the registered table used by the TypeScript Oracle journey.
    #[napi(getter)]
    pub fn table_fqn(&self) -> String {
        self.table_fqn.clone()
    }

    /// Returns the writer principal's API key, which `Bifrost` authenticates with.
    ///
    /// The query journeys exchange this for a bearer through
    /// [`Self::token`]; the write journey needs the key itself because the
    /// write handle resolves its own credential.
    #[napi(getter)]
    pub fn api_key(&self) -> String {
        self.api_key.clone()
    }

    /// Returns the Card the writer principal is scoped to.
    ///
    /// Every row written with [`Self::api_key`] must correlate to this Card, so
    /// the harness publishes it rather than making each test restate it.
    #[napi(getter)]
    pub fn card_ref(&self) -> String {
        self.card_ref.clone()
    }

    /// Flush Scribe so rows written through the public SDK become queryable.
    ///
    /// A client `flush` only proves the server accepted the batch; the rows
    /// reach a readable source after Scribe drains, which a test must wait for
    /// rather than sleep on.
    ///
    /// # Errors
    ///
    /// Throws a `WyrdError`-shaped error (`code`, `status`, `title`, `detail`,
    /// `remediation`, `details`) when the harness is closed or the flush
    /// fails.
    #[napi]
    pub fn flush_bifrost(&self, env: Env) -> Result<()> {
        self.control(|server| wyrd_runtime::runtime().block_on(server.flush_bifrost()))
            .map_err(|error| thrown(env, &error))
    }

    /// Count retained Bifrost read decisions, one per query the server read,
    /// after every staged decision is retained: the fixture tenant's, or
    /// tenant `tenant_id`'s when given, such as one from [`Self::seed_tenant`].
    ///
    /// The count is cumulative, so a before/after pair measures the reads
    /// between them.
    ///
    /// # Errors
    ///
    /// Returns a napi error when `tenant_id` is not a tenant ID; throws a
    /// `WyrdError`-shaped error when the harness is closed or the retained
    /// history cannot be read.
    #[napi]
    pub fn bifrost_read_decision_count(&self, env: Env, tenant_id: Option<String>) -> Result<i64> {
        let tenant = tenant_id
            .map(|id| id.parse::<wyrd_spec::DataTenantId>())
            .transpose()
            .map_err(reason)?;
        self.control(|server| {
            wyrd_runtime::runtime().block_on(async {
                match tenant {
                    Some(tenant) => server.bifrost_read_decision_count_for_tenant(tenant).await,
                    None => server.bifrost_read_decision_count().await,
                }
            })
        })
        .map_err(|error| thrown(env, &error))
    }

    /// Publish every accepted row and record its usage, so a following usage
    /// read reports it.
    ///
    /// Runs the production usage projector, which the pod otherwise runs every
    /// minute, until every published summary is recorded.
    ///
    /// # Errors
    ///
    /// Throws a `WyrdError`-shaped error when the harness is closed, the rows
    /// cannot publish, or a summary is still unrecorded after the harness
    /// bound.
    #[napi]
    pub fn project_usage(&self, env: Env) -> Result<()> {
        self.control(|server| wyrd_runtime::runtime().block_on(server.project_usage()))
            .map_err(|error| thrown(env, &error))
    }

    /// Move every usage pricing revision of tenant `tenant_id` back `months`
    /// UTC calendar months, as if the operator had written it that much
    /// earlier, so a journey can read a month it prices.
    ///
    /// # Errors
    ///
    /// Returns a napi error when `tenant_id` is not a tenant ID; throws a
    /// `WyrdError`-shaped error when the harness is closed or the update
    /// fails.
    #[napi]
    pub fn backdate_usage_pricing(&self, env: Env, tenant_id: String, months: u32) -> Result<()> {
        let tenant = tenant_id
            .parse::<wyrd_spec::DataTenantId>()
            .map_err(reason)?;
        self.control(|server| {
            wyrd_runtime::runtime().block_on(server.backdate_usage_pricing_for_test(tenant, months))
        })
        .map_err(|error| thrown(env, &error))
    }

    /// Bring binding `binding_id`'s schedule cursor to database time, so the
    /// verification runtime schedules its next occurrence now.
    ///
    /// # Errors
    ///
    /// Throws a `WyrdError`-shaped error when the harness is closed,
    /// `binding_id` is not a binding ID, or the update fails.
    #[napi]
    pub fn make_binding_due(&self, env: Env, binding_id: String) -> Result<()> {
        let parsed = binding_id.parse::<wyrd_spec::ids::BindingId>();
        drop(binding_id);
        parsed
            .map_err(harness)
            .and_then(|binding| {
                self.control(|server| {
                    wyrd_runtime::runtime().block_on(server.make_binding_due(binding))
                })
            })
            .map_err(|error| thrown(env, &error))
    }

    /// Remove settled execution `execution_id`'s scheduling row, so a journey
    /// reads the execution from its retained records alone.
    ///
    /// # Errors
    ///
    /// Throws a `WyrdError`-shaped error when the harness is closed,
    /// `execution_id` is not an execution ID, the execution has no settled
    /// row, or the delete fails.
    #[napi]
    pub fn remove_settled_execution_row(&self, env: Env, execution_id: String) -> Result<()> {
        let parsed = execution_id.parse::<wyrd_spec::ids::ExecutionId>();
        drop(execution_id);
        parsed
            .map_err(harness)
            .and_then(|execution| {
                self.control(|server| {
                    wyrd_runtime::runtime().block_on(server.remove_settled_execution_row(execution))
                })
            })
            .map_err(|error| thrown(env, &error))
    }

    /// Wait until Drift Verifier `verifier`'s fitted baseline is ready.
    ///
    /// `verifier` is the Verifier Card UID. The harness polls the baseline
    /// status a Card read serves for at most `timeoutMs` milliseconds.
    ///
    /// # Errors
    ///
    /// Throws a `WyrdError`-shaped error when the harness is closed or
    /// `verifier` is not a Card UID, and one with code
    /// `WYRD_VERIFICATION_409_BASELINE_NOT_READY` whose `details.baseline` is
    /// the last observed baseline status when `timeoutMs` elapses first.
    #[napi]
    pub fn wait_for_baseline(&self, env: Env, verifier: String, timeout_ms: u32) -> Result<()> {
        let parsed = verifier.parse::<wyrd_spec::ids::CardUid>();
        drop(verifier);
        let timeout = Duration::from_millis(u64::from(timeout_ms));
        parsed
            .map_err(harness)
            .and_then(|verifier| {
                self.control(|server| {
                    wyrd_runtime::runtime().block_on(server.wait_for_baseline(&verifier, timeout))
                })
            })
            .map_err(|error| thrown(env, &error))
    }

    /// Hold process memory so at most `leave` bytes stay free until the
    /// returned hold is released, charged to Verification, so a hosted
    /// verification waits while the hold keeps Verification over its
    /// contended share and one whose request does not fit is refused.
    ///
    /// # Errors
    ///
    /// Throws a `WyrdError`-shaped error when the harness is closed or hosts
    /// no Verifiers.
    #[napi]
    pub fn occupy_hosted_memory(&self, env: Env, leave: u32) -> Result<NativeHeldMemory> {
        let _runtime = wyrd_runtime::runtime().enter();
        self.control(|server| server.occupy_hosted_memory(u64::from(leave)))
            .map(|held| NativeHeldMemory {
                held: Mutex::new(Some(held)),
            })
            .map_err(|error| thrown(env, &error))
    }

    /// Return once exactly `count` hosted Python operations wait for process
    /// memory, such as behind `occupyHostedMemory`, waiting at most
    /// `timeoutMs`. A verify already called keeps running meanwhile: the
    /// native call starts it before its promise is awaited.
    ///
    /// # Errors
    ///
    /// Throws a `WyrdError`-shaped error when the harness is closed, hosts no
    /// Verifiers, or `timeoutMs` elapses first, with the last observed count.
    #[napi]
    pub fn wait_for_hosted_waiters(&self, env: Env, count: u32, timeout_ms: u32) -> Result<()> {
        let timeout = Duration::from_millis(u64::from(timeout_ms));
        self.control(|server| {
            wyrd_runtime::runtime()
                .block_on(server.wait_for_hosted_waiters(count as usize, timeout))
        })
        .map_err(|error| thrown(env, &error))
    }

    /// Run one test control against the open harness, projecting every
    /// failure onto its catalogued [`WyrdError`].
    ///
    /// # Errors
    ///
    /// Returns `WYRD_TESTING_500_HARNESS_START` when the harness lock is
    /// poisoned or the server is shut down, and the control's own catalogued
    /// error when `call` fails.
    fn control<T>(
        &self,
        call: impl FnOnce(&WyrdTestServer) -> StdResult<T, WyrdTestServerError>,
    ) -> StdResult<T, WyrdError> {
        let guard = self
            .server
            .lock()
            .map_err(|_| harness("test server lock poisoned"))?;
        let server = guard
            .as_ref()
            .ok_or_else(|| harness("test server is shut down"))?;
        call(server).map_err(WyrdError::from)
    }

    /// The fixture tenant's slug, which a browser signs in to.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the harness is closed.
    #[napi(getter)]
    pub fn tenant_slug(&self) -> Result<String> {
        self.with_server(|server| Ok(server.pg_fixture().tenant_slug().to_owned()))
    }

    /// Initialize this deployment's platform and return its one root platform
    /// credential, as `wyrd-server init` discloses it to an operator.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the harness is closed or the deployment is
    /// already initialized.
    #[napi]
    pub fn initialize_platform_root(&self) -> Result<String> {
        self.with_server(|server| {
            wyrd_runtime::runtime().block_on(async {
                let root = server.initialize_platform_root().await.map_err(reason)?;
                Ok(secrecy::ExposeSecret::expose_secret(&root).to_owned())
            })
        })
    }

    /// Age every platform console session's fresh proof past the shared
    /// five-minute window, so a journey's next destructive console change
    /// asks the operator to confirm it is them. The sessions stay live.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the harness is closed or the update fails.
    #[napi]
    pub fn stale_console_proof(&self) -> Result<()> {
        self.with_server(|server| {
            wyrd_runtime::runtime()
                .block_on(server.stale_platform_console_proof())
                .map_err(reason)
        })
    }

    /// Withdraw platform resource `resource` (for example
    /// `platform_telemetry`) from every platform administrator's grant, so a
    /// live console session is refused that capability on its next read.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the harness is closed or the update fails.
    #[napi]
    pub fn withdraw_platform_permission(&self, resource: String) -> Result<()> {
        self.with_server(|server| {
            wyrd_runtime::runtime()
                .block_on(server.withdraw_platform_permission(&resource))
                .map_err(reason)
        })
    }

    /// The loopback GitHub App this server is configured against.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the server was started without `githubApp`.
    #[napi(getter)]
    pub fn github_app(&self) -> Result<github::NativeGithubAppMock> {
        self.github
            .clone()
            .map(|mock| github::NativeGithubAppMock { mock })
            .ok_or_else(|| reason("the test server was started without githubApp"))
    }

    /// Mint an API key for a principal holding exactly `permissions`.
    ///
    /// Each permission is either a `resource:action` string, which grants every
    /// object of that operation, or an object in the persisted typed
    /// permission projection (`resource`, `action`, `scope`), which expresses
    /// object scope such as one Verifier. This is the door a journey uses to
    /// prove an access gate from the caller's side: it seeds one role carrying
    /// only those grants and bootstraps a service onto it. A permission object is
    /// stored as given, so one the current schema rejects reaches the server and
    /// is refused by its own issuance decode.
    ///
    /// # Errors
    ///
    /// Returns a napi error for an unparsable permission string, or when the harness
    /// is closed or role seeding or bootstrapping fails.
    #[napi]
    pub fn scoped_api_key(
        &self,
        role: String,
        permissions: Vec<serde_json::Value>,
    ) -> Result<String> {
        let result = self.scoped_api_key_borrowed(&role, &permissions);
        drop(role);
        drop(permissions);
        result
    }

    /// Delegates the N-API-owned role and permissions without extending their
    /// ownership into the Rust harness call.
    ///
    /// # Errors
    ///
    /// Returns a napi error for an unparsable permission, or when the harness
    /// lock is poisoned, the server is closed, or seeding or bootstrapping
    /// fails.
    fn scoped_api_key_borrowed(
        &self,
        role: &str,
        permissions: &[serde_json::Value],
    ) -> Result<String> {
        let guard = self
            .server
            .lock()
            .map_err(|_| napi::Error::from_reason("test server lock poisoned".to_owned()))?;
        let server = guard
            .as_ref()
            .ok_or_else(|| napi::Error::from_reason("test server is shut down".to_owned()))?;
        let parsed = permissions
            .iter()
            .map(|value| match value {
                serde_json::Value::String(token) => token
                    .parse::<wyrd_runtime::Permission>()
                    .map(|permission| serde_json::json!(permission))
                    .map_err(|_| {
                        napi::Error::from_reason(format!(
                            "`{token}` is not a resource:action permission"
                        ))
                    }),
                typed => Ok(typed.clone()),
            })
            .collect::<Result<Vec<_>>>()?;
        let bootstrap = wyrd_runtime::runtime()
            .block_on(async {
                server.seed_role(role, &parsed).await?;
                server.bootstrap_service(role, &[role]).await
            })
            .map_err(|error| napi::Error::from_reason(error.to_string()))?;
        match bootstrap {
            Bootstrap::Machine { api_key, .. } => {
                Ok(secrecy::ExposeSecret::expose_secret(&api_key).to_owned())
            }
            Bootstrap::User { .. } => Err(napi::Error::from_reason(
                "expected a machine bootstrap".to_owned(),
            )),
        }
    }

    /// Provision a second active tenant so a journey can prove cross-tenant
    /// isolation, returning its tenant ID.
    ///
    /// The tenant is seeded through the same operator path the Rust harness
    /// uses, so the journey observes the production tenancy boundary.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the harness is closed or seeding fails.
    #[napi]
    pub fn seed_tenant(&self, slug: String) -> Result<String> {
        let result = self.with_server(|server| {
            wyrd_runtime::runtime()
                .block_on(server.seed_tenant(&slug))
                .map(|tenant| tenant.to_string())
                .map_err(reason)
        });
        drop(slug);
        result
    }

    /// Bootstrap a service principal holding exactly the built-in or seeded
    /// `roles` in the fixture tenant and return its API key.
    ///
    /// The door a journey uses for a machine caller with a known role set,
    /// such as one holding only `workload` to prove a gate from the caller's
    /// side.
    ///
    /// # Arguments
    ///
    /// * `roles` - The role names the principal holds.
    /// * `name` - The principal's fixture Service name, unique per harness.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the harness is closed or bootstrapping fails.
    #[napi]
    pub fn bootstrap_service(&self, roles: Vec<String>, name: String) -> Result<String> {
        let result = self.with_server(|server| {
            let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
            match wyrd_runtime::runtime()
                .block_on(server.bootstrap_service(&name, &roles))
                .map_err(reason)?
            {
                Bootstrap::Machine { api_key, .. } => {
                    Ok(secrecy::ExposeSecret::expose_secret(&api_key).to_owned())
                }
                Bootstrap::User { .. } => Err(napi::Error::from_reason(
                    "expected a machine bootstrap".to_owned(),
                )),
            }
        });
        drop((roles, name));
        result
    }

    /// Sign in a fixture-tenant user holding identity-provider `roles` and
    /// return the user's principal id.
    ///
    /// The roles are recorded as a login would record them, so a journey can
    /// prove a direct grant coexists with them.
    ///
    /// # Arguments
    ///
    /// * `roles` - The role names the identity provider grants.
    /// * `name` - The user's name; the email is `<name>@test.wyrd`.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the harness is closed or bootstrapping fails.
    #[napi]
    pub fn bootstrap_user(&self, roles: Vec<String>, name: String) -> Result<String> {
        let result = self.with_server(|server| {
            let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
            let bootstrap = wyrd_runtime::runtime()
                .block_on(server.bootstrap_user(&name, &roles))
                .map_err(reason)?;
            Ok(bootstrap.id().to_string())
        });
        drop((roles, name));
        result
    }

    /// Create a local password User `name` holding the built-in `roles`, sign
    /// them in, and create one of their own keys limited to `ceiling` through
    /// the production routes; returns `[principalId, key]`.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the harness is closed or a route refuses.
    #[napi]
    pub fn bootstrap_user_key(
        &self,
        roles: Vec<String>,
        name: String,
        ceiling: Vec<String>,
    ) -> Result<Vec<String>> {
        let result = self.with_server(|server| {
            let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
            let ceiling: Vec<&str> = ceiling.iter().map(String::as_str).collect();
            let (id, key) = wyrd_runtime::runtime()
                .block_on(server.bootstrap_user_key(&name, &roles, &ceiling))
                .map_err(reason)?;
            Ok(vec![
                id.to_string(),
                secrecy::ExposeSecret::expose_secret(&key).to_owned(),
            ])
        });
        drop((roles, name, ceiling));
        result
    }

    /// Create a local password User `name` holding the built-in `roles`, sign
    /// them in, and create one of their own keys limited to `ceiling` through
    /// the production routes; returns `[principalId, password, key]`.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the harness is closed or a route refuses.
    #[napi]
    pub fn bootstrap_password_user_key(
        &self,
        roles: Vec<String>,
        name: String,
        ceiling: Vec<String>,
    ) -> Result<Vec<String>> {
        let result = self.with_server(|server| {
            let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
            let ceiling: Vec<&str> = ceiling.iter().map(String::as_str).collect();
            let (id, password, key) = wyrd_runtime::runtime()
                .block_on(server.bootstrap_password_user_key_in_tenant(
                    server.data_tenant_id(),
                    server.pg_fixture().tenant_slug(),
                    &name,
                    &roles,
                    &ceiling,
                ))
                .map_err(reason)?;
            Ok(vec![
                id.to_string(),
                secrecy::ExposeSecret::expose_secret(&password).to_owned(),
                secrecy::ExposeSecret::expose_secret(&key).to_owned(),
            ])
        });
        drop((roles, name, ceiling));
        result
    }

    /// Create a local password User `name` in tenant `tenant_id` (route slug
    /// `slug`) holding `roles`, sign them in, and create one of their own keys
    /// limited to `ceiling`; returns `[principalId, password, key]`.
    ///
    /// # Errors
    ///
    /// Returns a napi error when `tenant_id` is not a tenant ID, the harness
    /// is closed, or a route refuses.
    #[napi]
    pub fn bootstrap_password_user_key_in_tenant(
        &self,
        tenant_id: String,
        slug: String,
        roles: Vec<String>,
        name: String,
        ceiling: Vec<String>,
    ) -> Result<Vec<String>> {
        let tenant = tenant_id.parse::<wyrd_spec::DataTenantId>().map_err(reason);
        let result = tenant.and_then(|tenant| {
            self.with_server(|server| {
                let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
                let ceiling: Vec<&str> = ceiling.iter().map(String::as_str).collect();
                let (id, password, key) = wyrd_runtime::runtime()
                    .block_on(server.bootstrap_password_user_key_in_tenant(
                        tenant, &slug, &name, &roles, &ceiling,
                    ))
                    .map_err(reason)?;
                Ok(vec![
                    id.to_string(),
                    secrecy::ExposeSecret::expose_secret(&password).to_owned(),
                    secrecy::ExposeSecret::expose_secret(&key).to_owned(),
                ])
            })
        });
        drop((tenant_id, slug, roles, name, ceiling));
        result
    }

    /// Store `count` valid keys for User `user` sharing one creation time, so
    /// their listing pages across timestamp ties; returns their ids.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the harness is closed, `user` is not a
    /// principal id, or the write fails.
    #[napi]
    pub fn seed_user_keys(&self, user: String, count: u32) -> Result<Vec<String>> {
        self.with_server(|server| {
            let user = user
                .parse::<wyrd_runtime::PrincipalId>()
                .map_err(|error| reason(format!("invalid principal id: {error}")))?;
            let ids = wyrd_runtime::runtime()
                .block_on(server.seed_user_keys(user, count as usize))
                .map_err(reason)?;
            Ok(ids.iter().map(ToString::to_string).collect())
        })
    }

    /// Bootstrap a service principal holding `roles` in tenant `tenant_id` and
    /// return its API key.
    ///
    /// Pairs with [`Self::seed_tenant`]: the key is the foreign caller a
    /// cross-tenant journey uses to prove the fixture tenant is unreachable.
    ///
    /// # Errors
    ///
    /// Returns a napi error when `tenant_id` is not a tenant ID, the harness
    /// is closed, or bootstrapping fails.
    #[napi]
    pub fn bootstrap_service_in_tenant(
        &self,
        tenant_id: String,
        roles: Vec<String>,
        name: String,
    ) -> Result<String> {
        let tenant = tenant_id.parse::<wyrd_spec::DataTenantId>().map_err(reason);
        let result = tenant.and_then(|tenant| {
            self.with_server(|server| {
                let roles: Vec<&str> = roles.iter().map(String::as_str).collect();
                let bootstrap = wyrd_runtime::runtime()
                    .block_on(server.bootstrap_service_in_tenant(tenant, &name, &roles))
                    .map_err(reason)?;
                match bootstrap {
                    Bootstrap::Machine { api_key, .. } => {
                        Ok(secrecy::ExposeSecret::expose_secret(&api_key).to_owned())
                    }
                    Bootstrap::User { .. } => Err(napi::Error::from_reason(
                        "expected a machine bootstrap".to_owned(),
                    )),
                }
            })
        });
        drop((tenant_id, roles, name));
        result
    }

    /// Issue a key for the fixture tenant's unbound administrator: the key
    /// `wyrd setup` prints, bound to no Card.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the harness is closed or issuing fails.
    #[napi]
    pub fn tenant_admin_key(&self) -> Result<String> {
        self.with_server(|server| {
            let key = wyrd_runtime::runtime()
                .block_on(server.tenant_admin_key())
                .map_err(reason)?;
            Ok(secrecy::ExposeSecret::expose_secret(&key).to_owned())
        })
    }

    /// Admit one execution of a fresh Drift Verifier named `name` and hold it
    /// running with the harness's four fixed publications.
    ///
    /// Attempt 1 of step `review` publishes JSON `verdict` `{"ok": true}` and
    /// JSON `nothing` `null`; attempt 1 of step `draft` publishes file
    /// `report` (`# Report` and a newline) and directory `tree` (`a.md` is
    /// `alpha`, `nested/b.md` is `beta`). Only for a server started without
    /// `verificationRuntime`, which would race for the execution.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the harness is closed, `name` is not a Card
    /// name, or the submission or a publication is refused.
    #[napi]
    pub fn hold_publications(&self, name: String) -> Result<HeldPublications> {
        self.with_server(|server| {
            let (execution, verifier) = wyrd_runtime::runtime()
                .block_on(server.hold_publications(&name))
                .map_err(reason)?;
            Ok(HeldPublications {
                execution_id: execution.to_string(),
                verifier: verifier.to_string(),
            })
        })
    }

    /// Run `call` against the open harness while holding its lock.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the lock is poisoned, the server is shut
    /// down, or `call` fails.
    fn with_server<T>(&self, call: impl FnOnce(&WyrdTestServer) -> Result<T>) -> Result<T> {
        let guard = self
            .server
            .lock()
            .map_err(|_| napi::Error::from_reason("test server lock poisoned".to_owned()))?;
        let server = guard
            .as_ref()
            .ok_or_else(|| napi::Error::from_reason("test server is shut down".to_owned()))?;
        call(server)
    }

    /// Activate the identity lane's Keycloak sign-in for one tenant and
    /// return its id: the fixture tenant when `tenantSlug` is absent, else a
    /// newly seeded tenant of that slug with its own administrator.
    ///
    /// Needs the identity lane's Keycloak.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the harness is closed, seeding fails, or any
    /// served activation step panics.
    #[napi(catch_unwind)]
    pub fn activate_human_sso(&self, tenant_slug: Option<String>) -> Result<String> {
        let guard = self
            .server
            .lock()
            .map_err(|_| napi::Error::from_reason("test server lock poisoned".to_owned()))?;
        let server = guard
            .as_ref()
            .ok_or_else(|| napi::Error::from_reason("test server is shut down".to_owned()))?;
        let sso = HumanSso::new(&self.base_url);
        wyrd_runtime::runtime().block_on(async {
            let Some(slug) = tenant_slug else {
                sso.activate_keycloak(&self.api_key).await;
                return Ok(server.data_tenant_id().to_string());
            };
            let tenant = server.seed_tenant(&slug).await.map_err(reason)?;
            let admin = server
                .bootstrap_service_in_tenant(tenant, &format!("{slug}-admin"), &["admin"])
                .await
                .map_err(reason)?;
            let Bootstrap::Machine { api_key, .. } = admin else {
                return Err(reason("service bootstrap returned a user principal"));
            };
            sso.activate_keycloak(secrecy::ExposeSecret::expose_secret(&api_key))
                .await;
            Ok(tenant.to_string())
        })
    }

    /// Log `username` in to `tenant` through the RFC 8628 device login and
    /// save the credential under the Wyrd configuration directory `configHome`,
    /// exactly as `wyrd auth login` does.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the login or the save panics.
    #[napi(catch_unwind)]
    pub fn save_human_login(
        &self,
        config_home: String,
        tenant: String,
        username: String,
        password: String,
    ) -> Result<()> {
        wyrd_runtime::runtime().block_on(HumanSso::new(&self.base_url).save_login(
            Path::new(&config_home),
            &tenant,
            &username,
            &password,
        ));
        drop((config_home, tenant, username, password));
        Ok(())
    }

    /// Make the saved login for `tenant` under `configHome` stale, so the
    /// next client renews it.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the login is missing or cannot be saved.
    #[napi(catch_unwind)]
    pub fn expire_saved_login(&self, config_home: String, tenant: String) -> Result<()> {
        HumanSso::new(&self.base_url).expire_saved(Path::new(&config_home), &tenant);
        drop((config_home, tenant));
        Ok(())
    }

    /// Whether the saved login for `tenant` under `configHome` holds an
    /// expired access token, so a journey can prove a renewal was saved.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the login is missing.
    #[napi(catch_unwind)]
    pub fn saved_login_is_stale(&self, config_home: String, tenant: String) -> Result<bool> {
        let stale = HumanSso::new(&self.base_url).saved_is_stale(Path::new(&config_home), &tenant);
        drop((config_home, tenant));
        Ok(stale)
    }

    /// Revoke the server-side refresh chain of the saved login for `tenant`
    /// under `configHome` without touching the record, as another device's
    /// logout would.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the login is not ready or the server refuses
    /// the revocation.
    #[napi(catch_unwind)]
    pub fn revoke_saved_login(&self, config_home: String, tenant: String) -> Result<()> {
        wyrd_runtime::runtime()
            .block_on(HumanSso::new(&self.base_url).revoke_saved(Path::new(&config_home), &tenant));
        drop((config_home, tenant));
        Ok(())
    }

    /// Gracefully shuts down the in-process server once.
    ///
    /// # Errors
    ///
    /// Returns a napi error when the Rust harness cannot complete shutdown.
    #[napi]
    pub fn shutdown(&self) -> Result<()> {
        let server = self
            .server
            .lock()
            .map_err(|_| napi::Error::from_reason("test server lock poisoned".to_owned()))?
            .take();
        if let Some(server) = server {
            wyrd_runtime::runtime()
                .block_on(server.shutdown())
                .map_err(|error| napi::Error::from_reason(error.to_string()))?;
        }
        Ok(())
    }
}

/// The execution [`NativeWyrdTestServer::hold_publications`] holds and the
/// Verifier it runs.
#[napi(object)]
pub struct HeldPublications {
    /// The held execution's ID.
    pub execution_id: String,
    /// The held execution's Verifier Card UID.
    pub verifier: String,
}

/// Process memory a journey holds on its test server; `release` returns it,
/// and so does garbage collection of the handle.
#[napi]
pub struct NativeHeldMemory {
    /// The held memory until released.
    held: Mutex<Option<OccupiedForTest>>,
}

#[napi]
impl NativeHeldMemory {
    /// Return the memory; releasing twice does nothing.
    #[napi]
    pub fn release(&self) {
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

/// Test-only capabilities a story's server starts with; every field is
/// optional and defaults to off.
#[napi(object)]
pub struct NativeTestServerOptions {
    /// Roots built-in gateway adapters at a local mock upstream; its `/v1`
    /// segment also serves the verification runtime's `OpenAI` judge,
    /// which calls `<providerBaseUrl>/v1/chat/completions`.
    pub provider_base_url: Option<String>,
    /// `true` runs Drift baseline fitting and Verifier runs.
    pub verification_runtime: Option<bool>,
    /// Access-token lifetime in seconds, verified with no clock-skew
    /// allowance, so a journey can outlive one token; omitted keeps the
    /// production lifetime.
    pub access_ttl_seconds: Option<u32>,
    /// Scribe outbox capacity in items, so a journey can fill verification
    /// staging with a few calls; omitted keeps the production capacity.
    pub scribe_outbox_capacity: Option<u32>,
    /// `true` configures the deployment's GitHub App against a fresh loopback
    /// GitHub mock, reachable as `githubApp`; omitted, no App is configured.
    pub github_app: Option<bool>,
    /// Direct verification deadline from arrival in milliseconds, so a
    /// journey reaches it quickly; omitted keeps the production deadline.
    pub verify_timeout_ms: Option<u32>,
    /// Google's OpenID Connect issuer, so a journey signs in at a local fake
    /// Google; omitted keeps the real provider.
    pub google_issuer: Option<String>,
    /// `true` makes the server self-collect its safe diagnostics, as
    /// `WYRD_SELF_COLLECT_SERVER_TRACES` does; omitted, it collects none.
    pub self_collect_server_traces: Option<bool>,
    /// The Prometheus-compatible HTTP API base the platform metric panels
    /// read, as `WYRD_PLATFORM_METRICS_URL` does; omitted, metrics are
    /// unconfigured.
    pub platform_metrics_url: Option<String>,
}

/// Returns the smallest boot-valid Scribe outbox capacity accepted by the test server.
///
/// # Panics
/// Panics if [`WyrdTestServerBuilder::MIN_SCRIBE_OUTBOX_CAPACITY`] exceeds `u32::MAX`.
#[napi]
#[must_use]
pub fn min_scribe_outbox_capacity() -> u32 {
    u32::try_from(WyrdTestServerBuilder::MIN_SCRIBE_OUTBOX_CAPACITY)
        .expect("minimum Scribe outbox capacity fits in u32")
}

/// Starts a real bound Wyrd test server and mints an admin access token.
///
/// `options` selects the test-only capabilities; omitted, the server keeps
/// its default upstreams and runs no verification runtime.
///
/// # Errors
///
/// Returns a napi error for an invalid provider URL or server setup failure.
#[napi]
pub fn start_test_server(
    options: Option<NativeTestServerOptions>,
) -> napi::Result<NativeWyrdTestServer> {
    let options = options.unwrap_or(NativeTestServerOptions {
        provider_base_url: None,
        verification_runtime: None,
        access_ttl_seconds: None,
        scribe_outbox_capacity: None,
        github_app: None,
        verify_timeout_ms: None,
        google_issuer: None,
        self_collect_server_traces: None,
        platform_metrics_url: None,
    });
    let provider_root = options
        .provider_base_url
        .as_deref()
        .map(|base| {
            url::Url::parse(base).map_err(|error| {
                napi::Error::from_reason(format!("invalid providerBaseUrl: {error}"))
            })
        })
        .transpose()?;
    wyrd_runtime::runtime().block_on(Box::pin(start_test_server_async(provider_root, options)))
}

/// Starts the bound harness with the test-only capabilities `options`
/// selects, rooting gateway adapters at `provider_root` when given; each
/// option is documented on [`NativeTestServerOptions`].
///
/// # Errors
///
/// Returns a napi error when any server setup step fails.
async fn start_test_server_async(
    provider_root: Option<url::Url>,
    options: NativeTestServerOptions,
) -> napi::Result<NativeWyrdTestServer> {
    let NativeTestServerOptions {
        verification_runtime,
        access_ttl_seconds,
        scribe_outbox_capacity,
        github_app,
        verify_timeout_ms,
        google_issuer,
        self_collect_server_traces,
        platform_metrics_url,
        ..
    } = options;
    let mut builder = WyrdTestServer::builder();
    if self_collect_server_traces.unwrap_or(false) {
        builder = builder.with_server_trace_self_collection_for_test();
    }
    if let Some(url) = &platform_metrics_url {
        builder = builder.with_platform_metrics_for_test(url, None);
    }
    if google_issuer.is_some() {
        builder = builder.with_social_endpoints_for_test(wyrd_testing::SocialConfig {
            google_issuer,
            ..Default::default()
        });
    }
    let github = github_app
        .unwrap_or(false)
        .then(GithubAppMock::start)
        .transpose()
        .map_err(reason)?;
    if let Some(mock) = &github {
        builder = builder.with_github_app_for_test(mock);
    }
    if let Some(millis) = verify_timeout_ms {
        builder = builder.with_verify_timeout_for_test(Duration::from_millis(u64::from(millis)));
    }
    if let Some(capacity) = scribe_outbox_capacity {
        builder = builder.with_scribe_outbox_capacity_for_test(capacity as usize);
    }
    if let Some(seconds) = access_ttl_seconds {
        builder = builder
            .with_access_ttl(chrono::Duration::seconds(i64::from(seconds)))
            .with_auth_verify_settings(wyrd_auth_verify::WyrdAuthVerifySettings {
                allowed_clock_skew: Duration::ZERO,
            });
    }
    if verification_runtime.unwrap_or(false) {
        builder = builder.with_verification_runtime_for_test();
    }
    if let Some(root) = provider_root {
        builder = builder.with_gateway_provider_root_for_test(root);
    }
    let server = Box::pin(builder.start_bound())
        .await
        .map_err(|error| napi::Error::from_reason(error.to_string()))?;
    let table_name = "typescript_oracle_query";
    server
        .state()
        .bifrost_catalog()
        .ok_or_else(|| napi::Error::from_reason("Redux catalog is unavailable".to_owned()))?
        .create_table(CreateTableRequest {
            table: TableRef::new(BifrostNamespace::Bifrost, table_name),
            user_fields: vec![Field::new("value", DataType::Int64, false)],
            tenant: server.data_tenant_id(),
            attribution: wyrd_spec::auth::Attribution::unresolved(),
            physical_layout: None,
        })
        .await
        .map_err(|error| napi::Error::from_reason(error.to_string()))?;
    let bootstrap = server
        .bootstrap_service("typescript-oracle-query", &["admin"])
        .await
        .map_err(|error| napi::Error::from_reason(error.to_string()))?;
    let card_ref = bootstrap
        .card_ref()
        .ok_or_else(|| {
            napi::Error::from_reason("service bootstrap returned a user principal".to_owned())
        })?
        .to_string();
    let api_key = match bootstrap {
        Bootstrap::Machine { api_key, .. } => api_key,
        Bootstrap::User { .. } => {
            return Err(napi::Error::from_reason(
                "service bootstrap returned a user principal".to_owned(),
            ));
        }
    };
    let token = server
        .exchange_api_key(&api_key)
        .await
        .map_err(|error| napi::Error::from_reason(error.to_string()))?;
    let base_url = server
        .base_url()
        .ok_or_else(|| napi::Error::from_reason("test server has no HTTP URL".to_owned()))?
        .to_owned();
    let grpc_url = server
        .grpc_url()
        .ok_or_else(|| napi::Error::from_reason("test server has no gRPC URL".to_owned()))?
        .clone();
    Ok(NativeWyrdTestServer {
        server: Arc::new(Mutex::new(Some(server))),
        base_url,
        grpc_url,
        token,
        table_fqn: format!("bifrost.bifrost.{table_name}"),
        api_key: secrecy::ExposeSecret::expose_secret(&api_key).to_owned(),
        card_ref,
        github,
    })
}

/// Convert a harness failure into a napi error carrying its message.
fn reason(error: impl Display) -> Error {
    Error::from_reason(error.to_string())
}

/// Build the catalogued harness failure for a refusal raised at this boundary.
fn harness(error: impl Display) -> WyrdError {
    WyrdError::HarnessStart {
        message: error.to_string(),
        details: serde_json::json!({}),
    }
}

/// Project a catalogued [`WyrdError`] onto a thrown JavaScript error.
///
/// The thrown object carries the same `name`, `code`, `status`, `title`,
/// `detail`, `remediation`, and `details` fields as the public SDK's
/// `WyrdError`, with public text taken from the problem document, so a test
/// asserts one exact catalog code the way it does for an SDK refusal. When the
/// JavaScript error itself cannot be built, the napi failure that prevented it
/// is thrown instead.
fn thrown(env: Env, error: &WyrdError) -> Error {
    let problem = error.as_problem_json();
    let text = |key: &str, fallback: String| {
        problem
            .get(key)
            .and_then(Value::as_str)
            .map_or(fallback, str::to_owned)
    };
    let detail = text("detail", error.to_string());
    env.create_error(Error::from_reason(detail.clone()))
        .and_then(|mut object| {
            object.set("name", "WyrdError")?;
            object.set("code", error.code())?;
            object.set("status", u32::from(error.status()))?;
            object.set("title", text("title", error.title().to_owned()))?;
            object.set("detail", detail)?;
            object.set("remediation", error.remediation())?;
            object.set(
                "details",
                problem.get("details").cloned().unwrap_or(Value::Null),
            )?;
            Ok(Error::from(object.to_unknown()))
        })
        .unwrap_or_else(|failure| failure)
}
