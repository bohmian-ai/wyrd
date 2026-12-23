//! Provider-backed human login steps shared by the CLI and SDK journeys.
//!
//! Every journey that needs a saved Wyrd user login drives the same served
//! path a person does: a tenant administrator stages, tests, and activates the
//! public Keycloak `wyrd-human` connection; the CLI's device login begins at
//! `POST /auth/device_authorization`; the fixture user approves the user code
//! on the verification page and signs in at the provider it redirects to;
//! the provider's return reaches the server's common callback; and the device
//! code is redeemed at `POST /auth/token`. [`HumanSso::save_login`] then
//! stores the credential exactly as `wyrd auth login` does, so the Rust,
//! Python, and TypeScript journeys exercise the CLI-established record
//! without each re-implementing the device flow.
//!
//! These helpers need the identity lane's Keycloak; every caller is an
//! ignored journey that lane selects.

use std::path::Path;

use serde_json::{Value, json};
use url::Url;
use wyrd_client::auth::TokenExchange;
use wyrd_client::saved_login::{SavedLogin, SavedLogins, canonical_origin};
use wyrd_spec::auth::{SecretBearer, TokenResponse};
use wyrd_spec::ids::TenantSlug;

/// Host of the deployment the human journeys sign in to.
pub const HUMAN_PUBLIC_HOST: &str = "test-tenant-1.wyrd.test";

/// Origin of [`HUMAN_PUBLIC_HOST`]; the Keycloak fixture clients register
/// `{origin}/auth/callback`, so a human journey's server runs with this
/// `WYRD_PUBLIC_URL`.
pub const HUMAN_PUBLIC_ORIGIN: &str = "http://test-tenant-1.wyrd.test";

/// Route key of the harness's fixture tenant.
pub const FIXTURE_TENANT_SLUG: &str = "test-tenant-1";

/// Extract the exact `wyrd_session_<tenant>=<value>` cookie pair from `headers`.
///
/// Matches the requested tenant's cookie name strictly rather than accepting any
/// `wyrd_session_*` cookie.
#[must_use]
pub fn tenant_session_cookie(headers: &axum::http::HeaderMap, tenant: &str) -> Option<String> {
    let expected = format!("wyrd_session_{tenant}=");
    headers
        .get_all(axum::http::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| {
            value
                .split(';')
                .next()
                .map(str::trim)
                .filter(|pair| pair.starts_with(&expected) && pair.len() > expected.len())
        })
        .map(str::to_owned)
}

/// Send `POST /auth/browser/password/login` with an explicit `Origin` header.
///
/// # Errors
/// Returns [`reqwest::Error`] when the HTTP request fails to send.
pub async fn post_password_login(
    client: &reqwest::Client,
    server_base: &str,
    origin: &str,
    tenant: &str,
    username: &str,
    password: &str,
) -> Result<reqwest::Response, reqwest::Error> {
    let base = server_base.trim_end_matches('/');
    client
        .post(format!("{base}/auth/browser/password/login"))
        .header(reqwest::header::ORIGIN, origin)
        .json(&json!({
            "tenant": tenant,
            "username": username,
            "password": password,
        }))
        .send()
        .await
}

/// Sign in via `oneshot` `POST /auth/browser/password/login` and return the
/// exact `wyrd_session_<tenant>=<value>` cookie pair.
///
/// # Errors
/// Returns [`crate::WyrdTestServerError::Auth`] when login is refused or sets
/// no session cookie for `tenant`.
pub async fn oneshot_password_cookie(
    server: &crate::WyrdTestServer,
    origin: &str,
    tenant: &str,
    username: &str,
    password: &str,
) -> Result<String, crate::WyrdTestServerError> {
    let body = json!({
        "tenant": tenant,
        "username": username,
        "password": password,
    })
    .to_string();
    let request = axum::http::Request::builder()
        .method(axum::http::Method::POST)
        .uri("/auth/browser/password/login")
        .header(axum::http::header::ORIGIN, origin)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(body))
        .map_err(|error| crate::WyrdTestServerError::Auth(error.to_string()))?;
    let response = server.oneshot(request).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(crate::WyrdTestServerError::Auth(format!(
            "password login for {username} answered {status}"
        )));
    }
    tenant_session_cookie(response.headers(), tenant).ok_or_else(|| {
        crate::WyrdTestServerError::Auth(format!(
            "password login for {username} set no session cookie for {tenant}"
        ))
    })
}

/// The Keycloak issuer the identity lane serves, overridable through
/// `WYRD_KEYCLOAK_ISSUER`.
#[must_use]
pub fn keycloak_issuer() -> String {
    std::env::var("WYRD_KEYCLOAK_ISSUER")
        .unwrap_or_else(|_| "http://localhost:8180/realms/wyrd-test".to_owned())
}

/// The route key of the tenant `token` belongs to, as the server at `server`
/// answers it.
///
/// # Panics
/// Panics when the server refuses the token or answers no route key.
pub(crate) async fn token_tenant(http: &reqwest::Client, server: &str, token: &str) -> String {
    let route: Value = http
        .get(format!("{server}/auth/tenant"))
        .header("x-wyrd-access-token", format!("Bearer {token}"))
        .send()
        .await
        .expect("server answers")
        .json()
        .await
        .expect("tenant route is JSON");
    route["tenant"]
        .as_str()
        .unwrap_or_else(|| panic!("the token names its tenant: {route}"))
        .to_owned()
}

/// Served human-login steps against one bound server.
pub struct HumanSso {
    /// The server's bound base URL.
    server: String,
    /// Public browser origin sent on browser-session mutations.
    public_origin: String,
    /// The server's unauthenticated `/auth` surface.
    exchange: TokenExchange,
    /// Client for administration calls and the provider callback.
    http: reqwest::Client,
}

impl HumanSso {
    /// Steps against the bound server at `server`, using
    /// [`HUMAN_PUBLIC_ORIGIN`] as the browser `Origin`.
    ///
    /// # Panics
    /// Panics when `server` is not a usable base URL.
    #[must_use]
    pub fn new(server: &str) -> Self {
        Self::with_public_origin(server, HUMAN_PUBLIC_ORIGIN)
    }

    /// Steps against the bound server at `server`, sending `public_origin` as
    /// the browser `Origin` on password-login and device-approval mutations.
    ///
    /// # Panics
    /// Panics when `server` is not a usable base URL.
    #[must_use]
    pub fn with_public_origin(server: &str, public_origin: impl Into<String>) -> Self {
        Self {
            server: server.trim_end_matches('/').to_owned(),
            public_origin: public_origin.into(),
            exchange: TokenExchange::new(server, 30_000).expect("token exchange builds"),
            http: reqwest::Client::new(),
        }
    }

    /// Stage, test, and activate the public Keycloak `wyrd-human` connection
    /// for the tenant `admin_key` belongs to, mapping `wyrd-admins` to
    /// `admin`, `wyrd-editors` to `editor`, and `wyrd-viewers` to `viewer`.
    ///
    /// The candidate test is a real sign-in as Keycloak's `alice`;
    /// `admin_key` is both the caller and the activation recovery key.
    ///
    /// # Panics
    /// Panics when any step fails.
    pub async fn activate_keycloak(&self, admin_key: &str) {
        let token = self.access_token(admin_key).await;
        let tenant = token_tenant(&self.http, &self.server, &token).await;
        let candidate = self
            .call(
                &token,
                reqwest::Method::PUT,
                &format!("/v1/tenants/{tenant}/identity/oidc/candidate"),
                json!({
                    "issuer": keycloak_issuer(),
                    "client_id": "wyrd-human",
                    "client_auth": "Public",
                    "claim_mapping": { "subject": "sub", "email": "email", "groups": "groups" },
                    "group_role_map": {
                        "wyrd-admins": ["admin"],
                        "wyrd-editors": ["editor"],
                        "wyrd-viewers": ["viewer"],
                    },
                }),
            )
            .await;
        let revision = candidate["revision"].clone();
        let begun = self
            .call(
                &token,
                reqwest::Method::POST,
                &format!("/v1/tenants/{tenant}/identity/oidc/candidate/test"),
                json!({ "expected_revision": revision }),
            )
            .await;
        let authorization_url: Url = begun["authorization_url"]
            .as_str()
            .expect("the test returns an authorization URL")
            .parse()
            .expect("authorization URL parses");
        let page = self
            .sign_in(&authorization_url, "alice", "alice-password")
            .await;
        assert!(
            page.contains("Connection test complete"),
            "the test sign-in completes: {page}"
        );
        // The sign-in can outlive a short-lived access token.
        let token = self.access_token(admin_key).await;
        self.call(
            &token,
            reqwest::Method::POST,
            &format!("/v1/tenants/{tenant}/identity/oidc/candidate/activate"),
            json!({ "expected_revision": revision, "recovery_api_key": admin_key }),
        )
        .await;
    }

    /// Sign `username` in at a provider authorization URL and deliver the
    /// provider's return to the server's common callback, returning the
    /// callback page.
    ///
    /// # Panics
    /// Panics when the URL names no callback, the provider sign-in fails, or
    /// the callback does not answer successfully.
    pub async fn sign_in(&self, authorization_url: &Url, username: &str, password: &str) -> String {
        let (_, callback) = authorization_url
            .query_pairs()
            .find(|(name, _)| name == "redirect_uri")
            .expect("the sign-in names the deployment callback");
        let returned =
            crate::provider_sign_in(authorization_url, username, password, &callback).await;
        let reply = self
            .http
            .get(format!(
                "{}/auth/callback?{}",
                self.server,
                returned.query().unwrap_or_default()
            ))
            .send()
            .await
            .expect("callback answers");
        let status = reply.status();
        let page = reply.text().await.unwrap_or_default();
        assert!(status.is_success(), "callback answered {status}: {page}");
        page
    }

    /// Complete one CLI device login for `tenant` as `username`: authorize a
    /// device code, approve its user code on the verification page, sign in
    /// at the provider it redirects to, and redeem the device code with the
    /// `oauth2` poll `wyrd auth login` runs.
    ///
    /// # Panics
    /// Panics when any step fails or the device code is never redeemed.
    pub async fn cli_login(&self, tenant: &str, username: &str, password: &str) -> TokenResponse {
        let tenant: TenantSlug = tenant.parse().expect("tenant route key parses");
        let device = self
            .exchange
            .device_authorization(&tenant)
            .await
            .expect("the device login begins");
        let login_url = self.approve(&tenant, device.user_code().secret()).await;
        self.sign_in(&login_url, username, password).await;
        self.exchange
            .device_access_token(&device)
            .await
            .expect("the device code redeems")
    }

    /// Approve `user_code` for `tenant` on the verification page, posting
    /// from the deployment's origin as the page's own form does, and return
    /// the provider sign-in URL it redirects to.
    ///
    /// # Panics
    /// Panics when the page refuses the approval.
    pub async fn approve(&self, tenant: &TenantSlug, user_code: &str) -> Url {
        let page = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client builds");
        let reply = page
            .post(format!("{}/auth/device", self.server))
            .header(reqwest::header::ORIGIN, &self.public_origin)
            .form(&[
                ("tenant", tenant.as_str()),
                ("user_code", user_code),
                ("decision", "approve"),
            ])
            .send()
            .await
            .expect("verification page answers");
        assert_eq!(
            reply.status(),
            reqwest::StatusCode::SEE_OTHER,
            "approval redirects to sign-in"
        );
        reply
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|location| location.to_str().ok())
            .expect("approval names the sign-in URL")
            .parse()
            .expect("sign-in URL parses")
    }

    /// Complete one CLI device login for `tenant` as the local User
    /// `username`, with no identity provider: authorize a device code, sign
    /// in with the local password, approve the user code on the verification
    /// page with that fresh browser session, and redeem the device code.
    ///
    /// # Panics
    /// Panics when any step fails or the device code is never redeemed.
    pub async fn local_cli_login(
        &self,
        tenant: &str,
        username: &str,
        password: &str,
    ) -> TokenResponse {
        let tenant: TenantSlug = tenant.parse().expect("tenant route key parses");
        let device = self
            .exchange
            .device_authorization(&tenant)
            .await
            .expect("the device login begins");
        let (browser, cookie) = self.password_session(&tenant, username, password).await;
        let approved = browser
            .post(format!("{}/auth/device", self.server))
            .header(reqwest::header::ORIGIN, &self.public_origin)
            .header(reqwest::header::COOKIE, cookie)
            .form(&[
                ("tenant", tenant.as_str()),
                ("user_code", device.user_code().secret()),
                ("decision", "approve"),
            ])
            .send()
            .await
            .expect("verification page answers");
        let status = approved.status();
        let page = approved.text().await.unwrap_or_default();
        assert_eq!(
            status,
            reqwest::StatusCode::OK,
            "local approval answered {status}: {page}"
        );
        self.exchange
            .device_access_token(&device)
            .await
            .expect("the device code redeems")
    }

    /// Sign the local User `username` in to `tenant` with `password` through
    /// the browser password route; returns the browser and its session
    /// cookie pair.
    ///
    /// # Panics
    /// Panics when the client cannot be built or the login is refused.
    async fn password_session(
        &self,
        tenant: &TenantSlug,
        username: &str,
        password: &str,
    ) -> (reqwest::Client, String) {
        let browser = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client builds");
        let login = post_password_login(
            &browser,
            &self.server,
            &self.public_origin,
            tenant.as_str(),
            username,
            password,
        )
        .await
        .expect("password login answers");
        assert!(
            login.status().is_success(),
            "password login answered {}",
            login.status()
        );
        let cookie = tenant_session_cookie(login.headers(), tenant.as_str())
            .expect("password login sets a session cookie");
        (browser, cookie)
    }

    /// Change the local User `username`'s password in `tenant` from
    /// `current` to `new` through the browser password routes, as the
    /// account page does.
    ///
    /// # Panics
    /// Panics when the sign-in or the change is refused.
    pub async fn change_local_password(
        &self,
        tenant: &str,
        username: &str,
        current: &str,
        new: &str,
    ) {
        let tenant: TenantSlug = tenant.parse().expect("tenant route key parses");
        let (browser, cookie) = self.password_session(&tenant, username, current).await;
        let changed = browser
            .post(format!("{}/auth/browser/password/change", self.server))
            .header(reqwest::header::ORIGIN, &self.public_origin)
            .header(reqwest::header::COOKIE, cookie)
            .json(&serde_json::json!({
                "tenant": tenant.as_str(),
                "current_password": current,
                "new_password": new,
            }))
            .send()
            .await
            .expect("password change answers");
        let status = changed.status();
        assert!(
            status.is_success(),
            "password change answered {status}: {}",
            changed.text().await.unwrap_or_default()
        );
    }

    /// Log the local User `username` in to `tenant` through the CLI device
    /// login, with no identity provider, and save the credential under
    /// `config_home`, exactly as `wyrd auth login` does.
    ///
    /// # Panics
    /// Panics when the login or the save fails.
    pub async fn save_local_login(
        &self,
        config_home: &Path,
        tenant: &str,
        username: &str,
        password: &str,
    ) -> SavedLogin {
        let token = self.local_cli_login(tenant, username, password).await;
        let record = SavedLogin::from_token(
            self.origin(),
            tenant.parse().expect("tenant route key parses"),
            token,
        )
        .expect("the login carries a refresh token");
        saved_logins(config_home)
            .save(record.clone())
            .expect("the login saves");
        record
    }

    /// Log `username` in to `tenant` through the CLI device login and save
    /// the credential under `config_home`, exactly as `wyrd auth login` does.
    ///
    /// # Panics
    /// Panics when the login or the save fails.
    pub async fn save_login(
        &self,
        config_home: &Path,
        tenant: &str,
        username: &str,
        password: &str,
    ) -> SavedLogin {
        let token = self.cli_login(tenant, username, password).await;
        let record = SavedLogin::from_token(
            self.origin(),
            tenant.parse().expect("tenant route key parses"),
            token,
        )
        .expect("the login carries a refresh token");
        saved_logins(config_home)
            .save(record.clone())
            .expect("the login saves");
        record
    }

    /// Revoke the refresh chain `refresh_token` belongs to on the server
    /// without touching any saved record, as another device's logout would.
    ///
    /// # Panics
    /// Panics when the server refuses the revocation.
    pub async fn revoke(&self, refresh_token: &SecretBearer) {
        self.exchange
            .revoke_refresh_token(refresh_token)
            .await
            .expect("the refresh chain revokes");
    }

    /// Make this server's saved login for `tenant` under `config_home` stale,
    /// so the next client renews it.
    ///
    /// # Panics
    /// Panics when the login is missing or cannot be saved.
    pub fn expire_saved(&self, config_home: &Path, tenant: &str) {
        expire_saved_access(config_home, &self.origin(), tenant);
    }

    /// This server's saved login for `tenant` under `config_home`.
    ///
    /// # Panics
    /// Panics when the login is missing.
    #[must_use]
    pub fn saved(&self, config_home: &Path, tenant: &str) -> SavedLogin {
        saved_login(config_home, &self.origin(), tenant)
    }

    /// Whether this server's saved login for `tenant` under `config_home`
    /// holds an expired access token; a journey checks it before and after a
    /// client call to prove the renewal was saved.
    ///
    /// # Panics
    /// Panics when the login is missing.
    #[must_use]
    pub fn saved_is_stale(&self, config_home: &Path, tenant: &str) -> bool {
        self.saved(config_home, tenant).access_expires_at <= chrono::Utc::now()
    }

    /// Revoke the server-side refresh chain of this server's saved login for
    /// `tenant` under `config_home`, keeping the record, as another device's
    /// logout would.
    ///
    /// # Panics
    /// Panics when the login is missing or the server refuses.
    pub async fn revoke_saved(&self, config_home: &Path, tenant: &str) {
        let login = saved_login(config_home, &self.origin(), tenant);
        self.revoke(&login.refresh_token).await;
    }

    /// The canonical origin this server's saved logins are keyed by.
    ///
    /// # Panics
    /// Panics when the server URL is not a usable origin.
    fn origin(&self) -> String {
        canonical_origin(&self.server).expect("server origin parses")
    }

    /// Exchange an API key for an access token.
    ///
    /// # Panics
    /// Panics when the exchange fails.
    async fn access_token(&self, api_key: &str) -> String {
        let body: Value = self
            .http
            .post(format!("{}/auth/token", self.server))
            .form(&[
                (
                    "grant_type",
                    "urn:ietf:params:oauth:grant-type:token-exchange",
                ),
                ("subject_token", api_key),
                ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
            ])
            .send()
            .await
            .expect("token endpoint answers")
            .json()
            .await
            .expect("token body is JSON");
        body["access_token"]
            .as_str()
            .unwrap_or_else(|| panic!("api key exchanges: {body}"))
            .to_owned()
    }

    /// Call one authenticated JSON route and return its body.
    ///
    /// # Panics
    /// Panics when the route does not answer successfully.
    async fn call(&self, token: &str, method: reqwest::Method, path: &str, body: Value) -> Value {
        let response = self
            .http
            .request(method, format!("{}{path}", self.server))
            .header("x-wyrd-access-token", format!("Bearer {token}"))
            .json(&body)
            .send()
            .await
            .expect("server answers");
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        assert!(status.is_success(), "{path} returned {status}: {body}");
        body
    }
}

/// A fresh temporary Wyrd configuration directory for `WYRD_CONFIG_HOME`,
/// writable only by its owner as the credential file requires; `tempfile`'s
/// own default follows the umask and may leave it group-writable.
///
/// # Panics
/// Panics when the directory cannot be created.
#[must_use]
pub fn private_config_home() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    builder
        .permissions(<std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700));
    builder.tempdir().expect("private config home")
}

/// The saved logins in `credentials.toml` under the Wyrd configuration
/// directory `config_home`, the one `WYRD_CONFIG_HOME` names.
#[must_use]
pub fn saved_logins(config_home: &Path) -> SavedLogins {
    SavedLogins::at(config_home.to_path_buf())
}

/// The saved login for `tenant` at `origin` under `config_home`.
///
/// # Panics
/// Panics when the store refuses the selection or holds no such login.
#[must_use]
pub fn saved_login(config_home: &Path, origin: &str, tenant: &str) -> SavedLogin {
    saved_logins(config_home)
        .select(origin, Some(tenant))
        .expect("store selects")
        .expect("saved login exists")
}

/// Make the saved login for `tenant` at `origin` stale, so the next client
/// renews it. Saving it again makes it the newest login for `origin`.
///
/// # Panics
/// Panics when the record is missing or cannot be saved.
pub fn expire_saved_access(config_home: &Path, origin: &str, tenant: &str) {
    let mut record = saved_login(config_home, origin, tenant);
    record.access_expires_at = chrono::Utc::now() - chrono::Duration::minutes(1);
    saved_logins(config_home)
        .save(record)
        .expect("stale login saves");
}
