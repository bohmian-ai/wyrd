//! The platform control-plane handle.

use std::sync::Arc;

use reqwest::Method;
use secrecy::{ExposeSecret, SecretString};
use serde::Serialize;
use serde::de::DeserializeOwned;
use uuid::Uuid;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{
    ConfigurePlatformOidcRequest, CreateTenantRequest, CreateTenantResponse,
    CredentialListResponse, IssuePlatformCredentialRequest, IssuedCredential,
    PlatformOidcConnectionView, PlatformPrincipalListResponse, PrincipalId, ProvisionedTenant,
    ProvisionedTenantAdmin, RecoverTenantAdminRequest, RegisterPlatformAdminRequest,
    RegisterPlatformAdminResponse, SecretBearer, SetPlatformPasswordRequest,
    SetPlatformPrincipalStatusRequest, SetTenantStatusRequest, TenantListResponse,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::platform_telemetry::{
    MetricsQueryRequest, MetricsQueryResponse, ServerTraceDetail, TelemetryStatus,
    TraceSearchRequest, TraceSearchResponse,
};
use wyrd_spec::vala::ids::TraceId;

use crate::auth::{AuthMiddleware, TokenExchange};
use crate::client::WyrdClient;
use crate::config::ClientConfig;
use crate::transport::config::HttpConfig;
use crate::transport::credential::ResolvedCredential;
use crate::transport::http::HttpTransport;
use std::fmt::{Debug, Formatter, Result as FmtResult};

/// A short-lived platform session token.
///
/// Held rather than re-exchanged per call, because the exchange is the one
/// operation that reads credential material and doing it repeatedly would move
/// a secret through the process far more often than the contract requires.
#[derive(Clone)]
pub struct PlatformSession(SecretString);

impl Debug for PlatformSession {
    /// Prints the session without its token.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_tuple("PlatformSession")
            .field(&"[REDACTED]")
            .finish()
    }
}

/// Platform control-plane client.
///
/// Owns one authenticated client bound to one session. Cheap to clone; every
/// clone presents the same session, so they expire together.
#[derive(Clone, Debug)]
pub struct Platform {
    /// Shared client whose credential is the platform session, so every request
    /// travels the same transport, retry policy, and error mapping as any other
    /// Wyrd call.
    client: Arc<WyrdClient>,
}

impl Platform {
    /// Exchange the ambient platform credential for a session and bind a
    /// client to it.
    ///
    /// The server URL and credential resolve as [`WyrdClient::from_global`]
    /// resolves them; the credential must be a platform credential, which is
    /// classified as presented-as-is, so resolution makes no tenant exchange.
    /// Then this is [`Self::connect_with`].
    ///
    /// # Errors
    /// Returns the configuration or credential-resolution error, and
    /// otherwise as [`Self::connect_with`].
    pub async fn connect() -> Result<Self, WyrdError> {
        Self::connect_with(&WyrdClient::from_global().map_err(WyrdError::from)?).await
    }

    /// Exchange `client`'s platform credential for a session and bind a
    /// client to it.
    ///
    /// `client` names the server and carries the platform credential, which
    /// its constructor classifies as a presented-as-is token because it is not
    /// an API key. This is the only call that reads that credential material.
    /// The session it returns becomes the new client's bearer, so every later
    /// request presents it on `X-Wyrd-Access-Token` like any other Wyrd token —
    /// the plane is separated by the session's scope marker and by the
    /// extractor its routes declare, never by which header carried the token.
    ///
    /// # Arguments
    /// * `client` - A client built with the platform credential and the
    ///   server URL; only those two are read.
    ///
    /// # Errors
    /// Returns [`WyrdError::Unauthenticated`] when `client` carries anything
    /// but a presented-as-is credential, and for every credential rejection,
    /// indistinguishably, and a transport error when the server cannot be
    /// reached.
    pub async fn connect_with(client: &WyrdClient) -> Result<Self, WyrdError> {
        let auth = &client.auth;
        let ResolvedCredential::BearerToken(credential) = auth.credential() else {
            return Err(WyrdError::Unauthenticated {
                message: "a platform client needs a platform credential".to_owned(),
                details: serde_json::json!({}),
            });
        };
        let config = ClientConfig {
            http: HttpConfig {
                base_url: client.server_url().trim_end_matches('/').to_owned(),
                ..HttpConfig::default()
            },
            ..ClientConfig::default()
        };
        let exchange = TokenExchange::new(&config.http.base_url, config.http.timeout_ms)
            .map_err(WyrdError::from)?;
        let response = exchange
            .platform_session(&SecretBearer::new(credential.expose_secret().to_owned()))
            .await
            .map_err(crate::auth::AuthError::into_wyrd)?;
        let session = PlatformSession(SecretString::from(
            response.access_token.expose().to_owned(),
        ));
        Self::with_session(config, session)
    }

    /// Bind a client to an already minted session.
    ///
    /// # Errors
    /// Returns a transport error when the HTTP client cannot be assembled.
    fn with_session(config: ClientConfig, session: PlatformSession) -> Result<Self, WyrdError> {
        let auth = AuthMiddleware::new(&config, ResolvedCredential::BearerToken(session.0.clone()))
            .map_err(WyrdError::from)?;
        let http = HttpTransport::new(&config.http, Arc::clone(&auth)).map_err(WyrdError::from)?;
        Ok(Self {
            client: Arc::new(WyrdClient {
                auth,
                http,
                grpc_config: config.grpc,
            }),
        })
    }

    /// Provision a tenant and receive its one-time administrative credential.
    ///
    /// The credential is the only way into the new tenant and is returned
    /// exactly once. Store it before dropping the response.
    ///
    /// # Arguments
    /// * `request` - The new tenant's slug and display name.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks tenant creation, the slug is
    /// taken, or provisioning fails.
    pub async fn create_tenant(
        &self,
        request: &CreateTenantRequest,
    ) -> Result<CreateTenantResponse, WyrdError> {
        self.call(Method::POST, "/platform/tenants", Some(request))
            .await
    }

    /// List every tenant in the directory, in every lifecycle state.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks tenant reading or the read
    /// fails.
    pub async fn list_tenants(&self) -> Result<TenantListResponse, WyrdError> {
        self.call::<(), _>(Method::GET, "/platform/tenants", None)
            .await
    }

    /// Read one tenant's directory row.
    ///
    /// # Arguments
    /// * `tenant_id` - The tenant whose directory row is read.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks tenant reading or no such
    /// tenant exists.
    pub async fn tenant(&self, tenant_id: DataTenantId) -> Result<ProvisionedTenant, WyrdError> {
        self.call::<(), _>(Method::GET, &format!("/platform/tenants/{tenant_id}"), None)
            .await
    }

    /// Suspend a tenant or restore it.
    ///
    /// Suspension freezes admission and destroys nothing, so resuming restores
    /// exactly what was there. The transition is refused when the tenant is not
    /// already in the opposite state.
    ///
    /// # Arguments
    /// * `tenant_id` - The tenant to transition.
    /// * `status` - The target status, `active` or `suspended`.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks tenant suspension, the status
    /// is neither `active` nor `suspended`, or the tenant is not in the state
    /// the transition requires.
    pub async fn set_tenant_status(
        &self,
        tenant_id: DataTenantId,
        status: &str,
    ) -> Result<(), WyrdError> {
        let request = SetTenantStatusRequest {
            status: status.to_owned(),
        };
        self.call_no_content(
            Method::PUT,
            &format!("/platform/tenants/{tenant_id}/status"),
            Some(&request),
        )
        .await
    }

    /// Issue a replacement credential for a tenant that has lost every one.
    ///
    /// Restores the existing administrative principal rather than creating a
    /// second, so the tenant's roles and history are untouched.
    ///
    /// # Arguments
    /// * `tenant_id` - The tenant whose administrative principal receives the
    ///   replacement credential.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller is unauthorized or the tenant has
    /// no administrative principal.
    pub async fn recover_tenant_admin(
        &self,
        tenant_id: DataTenantId,
    ) -> Result<ProvisionedTenantAdmin, WyrdError> {
        self.call(
            Method::POST,
            "/platform/tenants/admin/credentials",
            Some(&RecoverTenantAdminRequest { tenant_id }),
        )
        .await
    }

    /// Install or replace the deployment's platform OIDC connection.
    ///
    /// # Arguments
    /// * `request` - The issuer URL, client id, and client authentication to install.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller is unauthorized, the issuer cannot
    /// be screened and discovered, or the write fails.
    pub async fn configure_oidc(
        &self,
        request: &ConfigurePlatformOidcRequest,
    ) -> Result<PlatformOidcConnectionView, WyrdError> {
        self.call(Method::PUT, "/platform/oidc/connection", Some(request))
            .await
    }

    /// Read the configured connection, which never carries the provider secret.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller is unauthorized or no connection is
    /// configured.
    pub async fn oidc_connection(&self) -> Result<PlatformOidcConnectionView, WyrdError> {
        self.call::<(), _>(Method::GET, "/platform/oidc/connection", None)
            .await
    }

    /// Pre-register a human platform administrator.
    ///
    /// # Arguments
    /// * `request` - The administrator's name and the identity-provider claim it
    ///   matches.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller is unauthorized, no connection is
    /// configured, or the name or claim is already registered.
    pub async fn register_admin(
        &self,
        request: &RegisterPlatformAdminRequest,
    ) -> Result<RegisterPlatformAdminResponse, WyrdError> {
        self.call(Method::POST, "/platform/admins", Some(request))
            .await
    }

    /// List every platform principal, including suspended ones.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller is unauthorized or the read fails.
    pub async fn list_admins(&self) -> Result<PlatformPrincipalListResponse, WyrdError> {
        self.call::<(), _>(Method::GET, "/platform/admins", None)
            .await
    }

    /// Suspend or restore a platform principal.
    ///
    /// # Arguments
    /// * `principal_id` - The platform principal to transition.
    /// * `status` - The target status, such as `active` or `suspended`.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller is unauthorized, the principal is
    /// unknown, or the change would leave the deployment with no active
    /// principal.
    pub async fn set_admin_status(
        &self,
        principal_id: &PrincipalId,
        status: &str,
    ) -> Result<(), WyrdError> {
        let request = SetPlatformPrincipalStatusRequest {
            status: status.to_owned(),
        };
        self.call_no_content(
            Method::PUT,
            &format!("/platform/admins/{principal_id}/status"),
            Some(&request),
        )
        .await
    }

    /// Set or replace a human platform administrator's platform-user password.
    ///
    /// Replacing a password ends every platform browser session created by the
    /// previous password.
    ///
    /// # Arguments
    /// * `principal_id` - The platform `user` principal whose password to set.
    /// * `password` - The new password, subject to the local-password policy.
    ///
    /// # Errors
    /// Returns a Wyrd error when the password fails policy, the caller is
    /// unauthorized or lacks fresh proof, the principal is not a platform
    /// `user`, or the write fails.
    pub async fn set_admin_password(
        &self,
        principal_id: &PrincipalId,
        password: SecretBearer,
    ) -> Result<(), WyrdError> {
        let request = SetPlatformPasswordRequest { password };
        self.call_no_content(
            Method::PUT,
            &format!("/platform/admins/{principal_id}/password"),
            Some(&request),
        )
        .await
    }

    /// Mint a credential for an existing platform principal.
    ///
    /// The plaintext is in the response and nowhere else. Store it before
    /// dropping the response: no later call can recover it.
    ///
    /// # Arguments
    /// * `principal_id` - The platform principal the credential is minted for.
    /// * `expires_in_days` - The credential lifetime in days, or `None` for an
    ///   unbounded credential.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks platform credential
    /// administration, the principal is unknown, or the write fails.
    pub async fn issue_credential(
        &self,
        principal_id: &PrincipalId,
        expires_in_days: Option<u32>,
    ) -> Result<IssuedCredential, WyrdError> {
        self.call(
            Method::POST,
            &format!("/platform/admins/{principal_id}/credentials"),
            Some(&IssuePlatformCredentialRequest { expires_in_days }),
        )
        .await
    }

    /// List a platform principal's credential metadata, newest first.
    ///
    /// Never returns credential material; the listing exists so an operator can
    /// see what is live, expired, or already retired before rotating.
    ///
    /// # Arguments
    /// * `principal_id` - The platform principal whose credentials are listed.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller is unauthorized or the read fails.
    pub async fn list_credentials(
        &self,
        principal_id: &PrincipalId,
    ) -> Result<CredentialListResponse, WyrdError> {
        self.call::<(), _>(
            Method::GET,
            &format!("/platform/admins/{principal_id}/credentials"),
            None,
        )
        .await
    }

    /// Retire one of a platform principal's credentials.
    ///
    /// Takes effect on the next request: a platform session names the
    /// credential that minted it, so the retired credential's live sessions
    /// stop working immediately.
    ///
    /// # Arguments
    /// * `principal_id` - The platform principal that owns the credential.
    /// * `credential_id` - The credential to retire.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller is unauthorized, or the credential
    /// is not this principal's or is already retired.
    pub async fn revoke_credential(
        &self,
        principal_id: &PrincipalId,
        credential_id: Uuid,
    ) -> Result<(), WyrdError> {
        self.call_no_content::<()>(
            Method::DELETE,
            &format!("/platform/admins/{principal_id}/credentials/{credential_id}"),
            None,
        )
        .await
    }

    /// Run one bounded wrapping-key maintenance pass over every stored secret.
    ///
    /// Moves envelopes not under the deployment's active wrapping key onto it:
    /// `routine` rewraps each data key, `recovery` reseals each value under a
    /// fresh data key. The report counts only this pass's observations;
    /// repeat with the same mode while `remaining` is non-zero. The CLI's
    /// transport for `wyrd platform stored-secrets maintain`; not projected
    /// into any SDK.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks platform credential
    /// administration, the deployment has no `[kms]`, or the catalog read
    /// fails.
    #[cfg(feature = "internal")]
    pub async fn maintain_stored_secrets(
        &self,
        request: &wyrd_spec::security::stored_secret::StoredSecretMaintenanceRequest,
    ) -> Result<wyrd_spec::security::stored_secret::StoredSecretMaintenanceReport, WyrdError> {
        self.call(
            Method::POST,
            "/platform/stored-secrets/maintenance",
            Some(request),
        )
        .await
    }

    /// Stage every writable row on the server replica, publishing nothing.
    ///
    /// Reaches the benchmark control that only a server built with its `bench`
    /// feature serves. Returns the rows staged; every row acknowledged before
    /// the call is in a staged run when it returns.
    ///
    /// # Errors
    /// Returns a Wyrd error when the server lacks the control, the caller lacks
    /// platform administration, or staging fails; a retry stages the rest.
    #[cfg(feature = "test-support")]
    pub async fn stage_scribe(&self) -> Result<u64, WyrdError> {
        #[derive(serde::Deserialize)]
        struct Staged {
            rows_staged: u64,
        }
        let staged: Staged = self
            .call::<(), _>(Method::POST, "/platform/benchmark/scribe/stage", None)
            .await?;
        Ok(staged.rows_staged)
    }

    /// Stage, claim and publish every row on the server replica.
    ///
    /// The benchmark control's second half; each claim teaches the server its
    /// learned layout as rotation does. Returns the claims published.
    ///
    /// # Errors
    /// As [`Self::stage_scribe`]; a retry publishes the rest.
    #[cfg(feature = "test-support")]
    pub async fn publish_scribe(&self) -> Result<u64, WyrdError> {
        #[derive(serde::Deserialize)]
        struct Published {
            claims_published: u64,
        }
        let published: Published = self
            .call::<(), _>(Method::POST, "/platform/benchmark/scribe/publish", None)
            .await?;
        Ok(published.claims_published)
    }

    /// Report each platform telemetry source's configuration and this
    /// server's diagnostic collection health.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks platform telemetry reading
    /// or the read fails.
    pub async fn telemetry_status(&self) -> Result<TelemetryStatus, WyrdError> {
        self.call::<(), _>(Method::GET, "/platform/telemetry/status", None)
            .await
    }

    /// Read a view's registered fleet metric panels over one bounded window,
    /// authorized and audited once.
    ///
    /// # Arguments
    /// * `request` - The panel reads and their shared window and step.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks platform telemetry reading,
    /// the window, a replica or the panel list is invalid, or metrics are
    /// unconfigured. A busy, slow or failing backend answers that panel's
    /// [`PanelOutcome::Problem`](wyrd_spec::platform_telemetry::PanelOutcome)
    /// instead.
    pub async fn query_metrics(
        &self,
        request: &MetricsQueryRequest,
    ) -> Result<MetricsQueryResponse, WyrdError> {
        self.call(
            Method::POST,
            "/platform/telemetry/metrics/query",
            Some(request),
        )
        .await
    }

    /// Search retained server traces by their entry spans, newest first.
    ///
    /// # Arguments
    /// * `request` - The window, filters, limit and the previous page's cursor.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks platform telemetry reading,
    /// a filter, cursor or limit is invalid, or the read is refused for load.
    pub async fn search_traces(
        &self,
        request: &TraceSearchRequest,
    ) -> Result<TraceSearchResponse, WyrdError> {
        self.call(
            Method::POST,
            "/platform/telemetry/traces/search",
            Some(request),
        )
        .await
    }

    /// Read one page of a retained server trace's safe spans, oldest first.
    ///
    /// # Arguments
    /// * `trace_id` - The trace to read.
    /// * `cursor` - The previous page's `next_cursor`, or `None` for the first.
    ///
    /// # Errors
    /// Returns a Wyrd error when the caller lacks platform telemetry reading,
    /// the cursor is invalid, no retained span has the id, or the read is
    /// refused for load.
    pub async fn server_trace(
        &self,
        trace_id: &TraceId,
        cursor: Option<&str>,
    ) -> Result<ServerTraceDetail, WyrdError> {
        let mut path = format!("/platform/telemetry/traces/{trace_id}");
        if let Some(cursor) = cursor {
            path.push_str("?cursor=");
            path.push_str(&urlencoding::encode(cursor));
        }
        self.call::<(), _>(Method::GET, &path, None).await
    }

    /// Send one authenticated platform request expecting a JSON body.
    ///
    /// # Errors
    /// Returns the server's stable Wyrd error, or a transport error.
    async fn call<S, D>(&self, method: Method, path: &str, body: Option<&S>) -> Result<D, WyrdError>
    where
        S: Serialize,
        D: DeserializeOwned,
    {
        self.client.http.request_json(method, path, body).await
    }

    /// Send one authenticated platform request expecting no body.
    ///
    /// The shared transport decodes an empty `2xx` body as JSON `null`, so the
    /// no-content routes need no second code path — only a unit target.
    ///
    /// # Errors
    /// Returns the server's stable Wyrd error, or a transport error.
    async fn call_no_content<S>(
        &self,
        method: Method,
        path: &str,
        body: Option<&S>,
    ) -> Result<(), WyrdError>
    where
        S: Serialize,
    {
        self.client
            .http
            .request_json::<S, ()>(method, path, body)
            .await
    }
}
