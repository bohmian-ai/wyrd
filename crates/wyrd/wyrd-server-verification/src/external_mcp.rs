//! Outbound connections to registered external MCP servers.
//!
//! [`crate::mcp`] serves Wyrd's own `/mcp` surface to callers. This module is
//! the opposite direction: Wyrd acting as a standard MCP client of an
//! independently deployed Streamable HTTP server that a tenant registered as
//! an `Mcp` Card. An operator `server.toml` registration and a runtime
//! registry declaration both produce that Card, so this one owner resolves
//! and connects either.
//!
//! A protected server is reached through the protocol's standard
//! authorization: the SDK discovers the server's authorization server and runs
//! the client-credentials grant. The client identity is the tenant's own
//! Operator connection for that authorization server's origin, so it stays in
//! the existing envelope-encrypted credential owner. The only credential an
//! external server ever sees is the token issued for it; no Wyrd caller token
//! leaves the process.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResult, CancelledNotificationParam,
    ClientRequest, ProtocolVersion, RequestId, ServerResult, Tool,
};
use rmcp::service::{Peer, PeerRequestOptions, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::auth::{
    AuthClient, AuthorizationManager, ClientCredentialsConfig, OAuthHttpClient,
    OAuthHttpClientError, OAuthHttpClientFuture, OAuthHttpRedirectPolicy, OAuthHttpRequest,
};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientLifecycleMode, ClientServiceExt as _, RoleClient};
use url::Url;
use wyrd_auth_oidc::screening::read_bounded_body;
use wyrd_auth_oidc::{ScreenError, ScreenedHttp};
use wyrd_semver::{VersionBlock, VersionRange};
use wyrd_spec::DataTenantId;
use wyrd_spec::card::mcp::McpSpec;
use wyrd_spec::envelope::{CardKind, Spec};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardName, CardUid};
use wyrd_spec::operator_connection::{
    ConnectionSecret, HttpAuthScheme, HttpsOrigin, OperatorConnectionConfig,
    OperatorConnectionStatus,
};
use wyrd_spec::reference::CardRef;

use wyrd_server_auth::operators::OperatorSecrets;
use wyrd_server_foundation::ServerPostgres;
use wyrd_server_foundation::registry_db_error;

/// Whole-request ceiling of every HTTP exchange with an external MCP server.
// ponytail: one ceiling for calls and the server-push stream, which the
// transport reopens after each expiry; split them if long-lived streams matter.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Redirects one authorization discovery request may follow.
const MAX_AUTHORIZATION_REDIRECTS: usize = 5;

/// Where this deployment lets an external MCP connection go.
///
/// The deployment's ordinary screening applies to every registration, however
/// it was made. The operator alone may name private origins; a Card can never
/// add one, and an allowlisted origin is still screened and pinned, still
/// refused when it is a cloud-metadata or link-local address, and still needs
/// the scheme the deployment requires.
struct Destinations {
    /// The deployment's destination policy; builds screened, pinned clients.
    http: ScreenedHttp,
    /// Private origins the operator allowlisted in `[mcp.network]`.
    private_origins: Vec<HttpsOrigin>,
}

impl Destinations {
    /// Build a client that can reach only `url`'s screened, pinned addresses
    /// and follows no redirect.
    ///
    /// # Errors
    /// Returns [`ScreenError::Blocked`] when the scheme or any resolved
    /// address is refused, [`ScreenError::Unresolved`] when the name does not
    /// resolve, and [`ScreenError::Client`] when the client cannot be built.
    async fn client_for(&self, url: &Url) -> Result<reqwest::Client, ScreenError> {
        let allowlisted =
            HttpsOrigin::of_url(url).is_ok_and(|origin| self.private_origins.contains(&origin));
        if !allowlisted {
            return self.http.client_for(url).await;
        }
        // The allowlist lifts only the private-range refusal: the deployment
        // still decides the scheme, and the internal-allowing screen still
        // refuses metadata and link-local addresses and pins what it resolved.
        self.http.screen_scheme(url)?;
        ScreenedHttp::allowing_internal()
            .with_timeout(REQUEST_TIMEOUT)
            .client_for(url)
            .await
    }
}

/// Carries the SDK's authorization requests under the same destination policy
/// as the MCP connection itself.
///
/// Every discovery and token request, and every redirect hop of a discovery
/// request, goes through a client screened and pinned for exactly that
/// destination, with a bounded response body. Only a credential-free `GET` is
/// ever followed across a redirect, so client credentials reach no destination
/// other than the token endpoint they were addressed to.
struct ScreenedAuthorization {
    /// Where an authorization request may go.
    destinations: Arc<Destinations>,
}

impl ScreenedAuthorization {
    /// Send `request` to its screened destination and return the raw answer,
    /// following redirects of a `GET` when `follow` is set.
    ///
    /// # Errors
    /// Returns an error when a destination is refused or unreachable, the
    /// answer exceeds the body cap, or the redirects exceed
    /// [`MAX_AUTHORIZATION_REDIRECTS`].
    async fn send(
        &self,
        request: axum::http::Request<Vec<u8>>,
        follow: bool,
    ) -> Result<axum::http::Response<Vec<u8>>, OAuthHttpClientError> {
        {
            let (parts, body) = request.into_parts();
            let follow = follow && parts.method == reqwest::Method::GET;
            let mut url = Url::parse(&parts.uri.to_string())?;
            for _ in 0..=MAX_AUTHORIZATION_REDIRECTS {
                let response = self
                    .destinations
                    .client_for(&url)
                    .await?
                    .request(parts.method.clone(), url.clone())
                    .headers(parts.headers.clone())
                    .body(body.clone())
                    .send()
                    .await?;
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|location| location.to_str().ok());
                if follow
                    && response.status().is_redirection()
                    && let Some(location) = location
                {
                    url = url.join(location)?;
                    continue;
                }
                let mut answer = axum::http::Response::builder().status(response.status());
                for (name, value) in response.headers() {
                    answer = answer.header(name, value);
                }
                return Ok(answer.body(read_bounded_body(response).await?)?);
            }
            Err(OAuthHttpClientError::from(
                "the authorization server redirected too many times",
            ))
        }
    }
}

impl OAuthHttpClient for ScreenedAuthorization {
    /// Send one authorization request under the redirect policy it asks for.
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        let follow = request.redirect_policy == OAuthHttpRedirectPolicy::Follow;
        Box::pin(self.send(request.request, follow))
    }
}

/// One live protocol session with an external MCP server.
type Connection = RunningService<RoleClient, ()>;

/// The registered external MCP connections of this process.
///
/// A connection is identified by its tenant and the exact registered Card, so
/// one tenant can never reach another tenant's registration and a new Card
/// version is a new connection. Every use re-reads the Card under the tenant's
/// row-level security before touching a cached connection: a registration
/// that is deleted or belongs to another tenant fails before any request
/// leaves the process. Tool definitions are always the remote server's own,
/// discovered through the protocol.
pub struct ExternalMcp {
    /// Tenant-scoped registry reads.
    postgres: Arc<ServerPostgres>,
    /// Opens the tenant's sealed Operator connection secrets.
    secrets: OperatorSecrets,
    /// Where a connection and its authorization requests may go.
    destinations: Arc<Destinations>,
    /// Live connections by tenant and exact Card.
    connections: tokio::sync::Mutex<HashMap<(DataTenantId, CardUid), Arc<Connection>>>,
}

impl ExternalMcp {
    /// Own external connections over `postgres` under the destination policy
    /// `http`, plus the operator's allowlisted `private_origins`, opening
    /// tenant client identities with `secrets`.
    #[must_use]
    pub fn new(
        postgres: Arc<ServerPostgres>,
        secrets: OperatorSecrets,
        http: ScreenedHttp,
        private_origins: Vec<HttpsOrigin>,
    ) -> Self {
        Self {
            postgres,
            secrets,
            destinations: Arc::new(Destinations {
                http: http.with_timeout(REQUEST_TIMEOUT),
                private_origins,
            }),
            connections: tokio::sync::Mutex::default(),
        }
    }

    /// The exact registered `Mcp` Card `name` of `tenant`, with its UID:
    /// `version` when given, otherwise the latest stable Active version.
    ///
    /// # Errors
    /// Returns the registry's not-found or unavailable errors; another
    /// tenant's Card is not found.
    pub async fn resolve(
        &self,
        tenant: DataTenantId,
        name: &CardName,
        version: Option<&VersionBlock>,
    ) -> Result<CardRef, WyrdError> {
        let mut conn = self
            .postgres
            .tenant_conn(tenant)
            .await
            .map_err(registry_db_error)?;
        let row = match version {
            Some(version) => {
                wyrd_sql::queries::cards::get_card_by_ref(&mut conn, CardKind::Mcp, name, version)
                    .await?
            }
            None => {
                wyrd_sql::queries::cards::get_latest_card_by_range(
                    &mut conn,
                    CardKind::Mcp,
                    name,
                    &VersionRange::default(),
                )
                .await?
            }
        };
        conn.commit().await.map_err(registry_db_error)?;
        Ok(CardRef {
            kind: CardKind::Mcp,
            name: row.name,
            version: row.version,
            uid: Some(row.card_uid),
        })
    }

    /// Discover every tool the registered server `card` of `tenant` offers,
    /// following the server's pagination to the end.
    ///
    /// # Errors
    /// Every error of [`Self::connection`], and
    /// `WYRD_SPEC_502_UPSTREAM_FAILURE` when the server fails the listing.
    pub async fn tools(
        &self,
        tenant: DataTenantId,
        card: &CardRef,
    ) -> Result<Vec<Tool>, WyrdError> {
        let (key, connection) = self.connection(tenant, card).await?;
        match connection.list_all_tools().await {
            Ok(tools) => Ok(tools),
            Err(error) => {
                self.forget(key, &connection).await;
                Err(upstream("external MCP tool discovery failed", &error))
            }
        }
    }

    /// Call one tool of the registered server `card` of `tenant`, passing the
    /// upstream arguments through unchanged.
    ///
    /// A tool-level failure the server reports is an `Ok` result with
    /// `is_error` set, exactly as the protocol carries it. Dropping the
    /// returned future before it resolves tells the server to cancel the
    /// call, so an abandoned call does not keep running remotely.
    ///
    /// # Errors
    /// Every error of [`Self::connection`], and
    /// `WYRD_SPEC_502_UPSTREAM_FAILURE` when the exchange itself fails or the
    /// server answers with anything but a tool result.
    pub async fn call(
        &self,
        tenant: DataTenantId,
        card: &CardRef,
        request: CallToolRequestParams,
    ) -> Result<CallToolResult, WyrdError> {
        let (key, connection) = self.connection(tenant, card).await?;
        let response = async {
            let handle = connection
                .peer()
                .send_cancellable_request(
                    ClientRequest::CallToolRequest(CallToolRequest::new(request)),
                    PeerRequestOptions::no_options(),
                )
                .await?;
            let mut abandoned = Abandoned {
                peer: handle.peer.clone(),
                request: Some(handle.id.clone()),
            };
            let response = handle.await_response().await;
            abandoned.request = None;
            response
        }
        .await;
        match response {
            Ok(ServerResult::CallToolResult(result)) => Ok(result),
            Ok(_) => Err(upstream(
                "external MCP tool call failed",
                &"the server did not return a tool result",
            )),
            Err(error) => {
                self.forget(key, &connection).await;
                Err(upstream("external MCP tool call failed", &error))
            }
        }
    }

    /// Drop the cached `connection` after a failed exchange, so the next use
    /// reconnects and, for a protected server, acquires a fresh token.
    // ponytail: any failed exchange reconnects, including a request the
    // server merely rejected; tell those apart if reconnects become costly.
    async fn forget(&self, key: (DataTenantId, CardUid), connection: &Arc<Connection>) {
        let mut connections = self.connections.lock().await;
        if connections
            .get(&key)
            .is_some_and(|cached| Arc::ptr_eq(cached, connection))
        {
            connections.remove(&key);
        }
    }

    /// Resolve `card` in `tenant` and return its live connection and cache
    /// key, connecting on first use.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_400_VALIDATION` when `card` is not an `Mcp` Card or
    /// its destination is refused by deployment policy, the registry's
    /// not-found or unavailable errors for the tenant read, and
    /// `WYRD_SPEC_502_UPSTREAM_FAILURE` when the server cannot be reached,
    /// its authorization fails, or it does not complete the protocol
    /// handshake.
    async fn connection(
        &self,
        tenant: DataTenantId,
        card: &CardRef,
    ) -> Result<((DataTenantId, CardUid), Arc<Connection>), WyrdError> {
        let (uid, spec) = self.registration(tenant, card).await?;
        let key = (tenant, uid);
        if let Some(connection) = self.connections.lock().await.get(&key)
            && !connection.is_closed()
        {
            return Ok((key, Arc::clone(connection)));
        }
        let connection = Arc::new(self.connect(tenant, &spec).await?);
        // Two first uses may both connect; the later one replaces the earlier,
        // whose session closes when its last caller drops it.
        self.connections
            .lock()
            .await
            .insert(key.clone(), Arc::clone(&connection));
        Ok((key, connection))
    }

    /// Read the exact active `Mcp` Card `card` under `tenant`'s isolation.
    ///
    /// A `card` carrying a UID is that Card only: when its name and version
    /// now belong to another registration, declared after the first was
    /// deleted, it is not found, so no connection or request is made for it.
    /// A `card` without a UID is whatever holds the name and version.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_400_VALIDATION` when `card` names another kind, and
    /// the registry's not-found or unavailable errors.
    async fn registration(
        &self,
        tenant: DataTenantId,
        card: &CardRef,
    ) -> Result<(CardUid, McpSpec), WyrdError> {
        if card.kind != CardKind::Mcp {
            return Err(WyrdError::Validation {
                message: "an external MCP connection is registered by an Mcp Card".to_owned(),
                details: serde_json::json!({ "kind": card.kind }),
            });
        }
        let mut conn = self
            .postgres
            .tenant_conn(tenant)
            .await
            .map_err(registry_db_error)?;
        let row = wyrd_sql::queries::cards::get_card_by_ref(
            &mut conn,
            CardKind::Mcp,
            &card.name,
            &card.version,
        )
        .await?;
        conn.commit().await.map_err(registry_db_error)?;
        if card.uid.as_ref().is_some_and(|uid| *uid != row.card_uid) {
            return Err(WyrdError::registry_card_not_found(
                "the bound Mcp Card was replaced by another registration",
            ));
        }
        match row.spec {
            Spec::Mcp(spec) if row.card_blob_uri.is_some() => Ok((row.card_uid, spec)),
            _ => Err(WyrdError::registry_card_not_found(
                "Mcp Card is not available until its immutable blob is active",
            )),
        }
    }

    /// Open a protocol session with the server `spec` registers for
    /// `tenant`, authorized when the server is protected and the tenant holds
    /// a client identity for its authorization server.
    ///
    /// # Errors
    /// See [`Self::connection`].
    async fn connect(&self, tenant: DataTenantId, spec: &McpSpec) -> Result<Connection, WyrdError> {
        let endpoint = spec.url.as_str();
        let url = Url::parse(endpoint).map_err(|error| refused(&error))?;
        // The client reaches only the screened addresses it was pinned to and
        // follows no redirect, so the destination that passed deployment
        // policy is the only one this session can talk to.
        let client = self
            .destinations
            .client_for(&url)
            .await
            .map_err(|error| match error {
                ScreenError::Blocked => refused(&error),
                ScreenError::Unresolved | ScreenError::Client => {
                    upstream("external MCP server could not be reached", &error)
                }
            })?;
        let config = StreamableHttpClientTransportConfig::with_uri(endpoint);
        let lifecycle = ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: None,
        };
        // Without a client identity the session is opened plainly; a
        // protected server then refuses it and the handshake fails explicitly.
        if let Some(authorization) = self.authorization(tenant, &url, spec).await? {
            let client = AuthClient::new(client, authorization);
            let transport = StreamableHttpClientTransport::with_client(client, config);
            ().serve_with_lifecycle(transport, lifecycle).await
        } else {
            let transport = StreamableHttpClientTransport::with_client(client, config);
            ().serve_with_lifecycle(transport, lifecycle).await
        }
        .map_err(|error| upstream("external MCP server did not complete the handshake", &error))
    }

    /// Acquire `tenant`'s integration token for the protected server at
    /// `url` through the standard client-credentials grant.
    ///
    /// `None` means the connection carries no credential: the server
    /// publishes no authorization metadata, or the tenant holds no client
    /// identity for the authorization server it names. The token is requested
    /// for exactly this MCP resource and the Card's scopes.
    ///
    /// Discovery runs once. The identity is selected for the token endpoint
    /// that discovery named and exchanged against that same metadata, so the
    /// server cannot name a different authorization server between selection
    /// and delivery.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_502_UPSTREAM_FAILURE` when discovery fails or the
    /// authorization server issues no token, and the errors of
    /// [`Self::client_identity`]. The error names the step that failed and
    /// never repeats what the remote servers answered: an authorization
    /// server's refusal may echo the client secret it was sent.
    async fn authorization(
        &self,
        tenant: DataTenantId,
        url: &Url,
        spec: &McpSpec,
    ) -> Result<Option<AuthorizationManager>, WyrdError> {
        let failed = |step: &'static str| upstream("external MCP authorization failed", &step);
        let discovery = |_| failed("authorization server discovery did not complete");
        let http: Arc<dyn OAuthHttpClient> = Arc::new(ScreenedAuthorization {
            destinations: Arc::clone(&self.destinations),
        });
        let mut manager = AuthorizationManager::new_with_oauth_http_client(url.as_str(), http)
            .await
            .map_err(discovery)?;
        let resolution = manager.resolve_metadata().await.map_err(discovery)?;
        if !resolution.source.is_discovered() {
            return Ok(None);
        }
        let unusable = || failed("the authorization server names an unusable token endpoint");
        let token_endpoint =
            Url::parse(&resolution.metadata.token_endpoint).map_err(|_| unusable())?;
        let issuer = HttpsOrigin::of_url(&token_endpoint).map_err(|_| unusable())?;
        let Some((client_id, client_secret)) = self.client_identity(tenant, &issuer).await? else {
            return Ok(None);
        };
        let grant = ClientCredentialsConfig::ClientSecret {
            client_id,
            client_secret,
            scopes: spec.scopes.clone(),
            resource: Some(url.as_str().to_owned()),
        };
        // The SDK's one-call grant discovers the metadata again; its steps
        // are run here on the metadata the identity was selected for.
        let refused = |_| failed("the authorization server did not issue a token");
        manager.set_metadata(resolution.metadata);
        manager
            .validate_client_credentials_metadata(&grant)
            .map_err(refused)?;
        manager
            .configure_client_credentials(&grant)
            .map_err(refused)?;
        manager
            .exchange_client_credentials(&grant)
            .await
            .map_err(refused)?;
        Ok(Some(manager))
    }

    /// Read `tenant`'s client identity for the authorization server at
    /// `issuer`: the username and password of its active HTTP Operator
    /// connection with basic credentials for exactly that origin.
    ///
    /// The read runs under the tenant's row-level security and the secret
    /// opens only under the tenant's own key context, so one tenant can never
    /// use another's identity.
    ///
    /// # Errors
    /// Returns the registry's unavailable error when the tenant read fails,
    /// and `WYRD_SPEC_502_UPSTREAM_FAILURE` when the stored credential cannot
    /// be opened.
    async fn client_identity(
        &self,
        tenant: DataTenantId,
        issuer: &HttpsOrigin,
    ) -> Result<Option<(String, String)>, WyrdError> {
        let mut conn = self
            .postgres
            .tenant_conn(tenant)
            .await
            .map_err(registry_db_error)?;
        let connections =
            wyrd_sql::queries::operator_connections::list_connections(&mut conn, None, None)
                .await
                .map_err(registry_db_error)?;
        // ponytail: the first matching connection in name order; add an
        // explicit choice if a tenant needs two identities at one origin.
        let Some(matched) = connections.into_iter().find(|view| {
            view.status == OperatorConnectionStatus::Active
                && matches!(
                    &view.config,
                    OperatorConnectionConfig::Http { origin, auth: HttpAuthScheme::Basic }
                        if origin == issuer
                )
        }) else {
            conn.commit().await.map_err(registry_db_error)?;
            return Ok(None);
        };
        let Some(stored) = wyrd_sql::queries::operator_connections::get_connection(
            &mut conn,
            matched.connection_id,
        )
        .await
        .map_err(registry_db_error)?
        else {
            conn.commit().await.map_err(registry_db_error)?;
            return Ok(None);
        };
        conn.commit().await.map_err(registry_db_error)?;
        let unusable = || {
            upstream(
                "external MCP authorization failed",
                &"the tenant's stored client identity could not be opened",
            )
        };
        let plaintext = self
            .secrets
            .open(tenant, &stored)
            .await
            .map_err(|_| unusable())?;
        match serde_json::from_slice(&plaintext) {
            Ok(ConnectionSecret::Basic { username, password }) => Ok(Some((
                username.expose().to_owned(),
                password.expose().to_owned(),
            ))),
            _ => Err(unusable()),
        }
    }
}

/// Cancels an in-flight tool call at the remote server when its caller stops
/// waiting for it.
struct Abandoned {
    /// The session the call was sent on.
    peer: Peer<RoleClient>,
    /// The call still awaiting its response; `None` once it has answered.
    request: Option<RequestId>,
}

impl Drop for Abandoned {
    /// Send the protocol's cancellation for a call that never answered.
    fn drop(&mut self) {
        let (Some(request), Ok(runtime)) =
            (self.request.take(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        let peer = self.peer.clone();
        // `Drop` cannot await; the notification is one bounded control POST.
        runtime.spawn(async move {
            let cancelled = CancelledNotificationParam::new(
                Some(request),
                Some("the caller stopped waiting".to_owned()),
            );
            if let Err(error) = peer.notify_cancelled(cancelled).await {
                tracing::debug!(%error, "external MCP cancellation was not delivered");
            }
        });
    }
}

/// Report a destination that deployment policy does not let Wyrd reach.
fn refused(error: &dyn std::fmt::Display) -> WyrdError {
    WyrdError::Validation {
        message: format!("external MCP destination is not allowed: {error}"),
        details: serde_json::json!({}),
    }
}

/// Report a failed exchange with an external MCP server.
fn upstream(message: &str, error: &dyn std::fmt::Display) -> WyrdError {
    WyrdError::UpstreamFailure {
        message: format!("{message}: {error}"),
        details: serde_json::json!({}),
    }
}

#[cfg(test)]
mod tests {
    use wyrd_auth_oidc::AddressPolicy;

    use super::*;

    /// A production deployment's policy with the operator's `allowlist`.
    ///
    /// # Panics
    /// Panics when an `allowlist` entry is not a bare HTTPS origin.
    fn production(allowlist: &[&str]) -> Destinations {
        Destinations {
            http: ScreenedHttp::new(AddressPolicy::BlockInternal),
            private_origins: allowlist
                .iter()
                .map(|origin| HttpsOrigin::parse(origin).expect("test origin parses"))
                .collect(),
        }
    }

    /// Whether `destinations` lets a connection be built toward `url`.
    ///
    /// # Panics
    /// Panics when `url` is not a valid URL.
    async fn allowed(destinations: &Destinations, url: &str) -> bool {
        let url = Url::parse(url).expect("test URL parses");
        destinations.client_for(&url).await.is_ok()
    }

    /// Production refuses cleartext, private, loopback, link-local and
    /// cloud-metadata destinations before any connection exists.
    #[tokio::test]
    async fn production_refuses_cleartext_and_internal_destinations() {
        let destinations = production(&[]);
        for url in [
            "http://8.8.8.8/mcp",
            "https://10.0.0.5/mcp",
            "https://127.0.0.1/mcp",
            "https://169.254.169.254/mcp",
            "https://[fe80::1]/mcp",
        ] {
            assert!(!allowed(&destinations, url).await, "{url} must be refused");
        }
        assert!(allowed(&destinations, "https://8.8.8.8/mcp").await);
    }

    /// A name is judged by what it resolves to: one resolving to an internal
    /// address is refused in production unless the operator allowlisted its
    /// origin, and a name that does not resolve is never reachable.
    #[tokio::test]
    async fn a_name_is_screened_by_its_resolved_addresses() {
        assert!(!allowed(&production(&[]), "https://localhost/mcp").await);
        let destinations = production(&["https://localhost"]);
        assert!(allowed(&destinations, "https://localhost/mcp").await);
        assert!(!allowed(&destinations, "https://localhost:8443/mcp").await);
        assert!(!allowed(&destinations, "https://unresolvable.invalid/mcp").await);
    }

    /// A loopback endpoint answering every request with `status` and, when
    /// given, a `Location`; returns its URL and how often it was asked.
    ///
    /// # Panics
    /// Panics when no loopback port can be bound or the bound listener
    /// reports no address.
    async fn endpoint(
        status: axum::http::StatusCode,
        location: Option<String>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let app = axum::Router::new().fallback(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let location = location.clone().unwrap_or_default();
            std::future::ready((status, [(axum::http::header::LOCATION, location)]))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds a loopback port");
        let url = format!("http://{}/", listener.local_addr().expect("has an address"));
        tokio::spawn(async move { axum::serve(listener, app).await });
        (url, hits)
    }

    /// Send one authorization request with `method` to `url`.
    async fn sent(
        authorization: &ScreenedAuthorization,
        method: reqwest::Method,
        url: &str,
        follow: bool,
    ) -> Result<axum::http::StatusCode, OAuthHttpClientError> {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(url)
            .body(Vec::new())
            .expect("test request builds");
        Ok(authorization.send(request, follow).await?.status())
    }

    /// An authorization redirect is followed only for a discovery `GET` that
    /// asks for it, and every hop is screened again: a hop to a refused
    /// destination fails, a request that may carry credentials is never
    /// re-sent elsewhere, and a redirect loop ends.
    #[tokio::test]
    async fn authorization_redirects_stay_inside_destination_policy() {
        use axum::http::StatusCode;
        use reqwest::Method;
        use std::sync::atomic::Ordering;

        let development = ScreenedAuthorization {
            destinations: Arc::new(Destinations {
                http: ScreenedHttp::allowing_internal(),
                private_origins: Vec::new(),
            }),
        };
        let (target, reached) = endpoint(StatusCode::OK, None).await;
        let (hop, _) = endpoint(StatusCode::FOUND, Some(target.clone())).await;

        let followed = sent(&development, Method::GET, &hop, true).await;
        assert_eq!(followed.expect("the hop is allowed"), StatusCode::OK);
        assert_eq!(reached.load(Ordering::SeqCst), 1);

        let stopped = sent(&development, Method::GET, &hop, false).await;
        assert_eq!(stopped.expect("the answer is returned"), StatusCode::FOUND);
        let posted = sent(&development, Method::POST, &hop, true).await;
        assert_eq!(posted.expect("the answer is returned"), StatusCode::FOUND);
        assert_eq!(reached.load(Ordering::SeqCst), 1, "nothing was re-sent");

        let metadata = Some("http://169.254.169.254/latest/meta-data".to_owned());
        let (to_metadata, _) = endpoint(StatusCode::FOUND, metadata).await;
        assert!(
            sent(&development, Method::GET, &to_metadata, true)
                .await
                .is_err()
        );

        let (looping, asked) = endpoint(StatusCode::FOUND, Some("/again".to_owned())).await;
        assert!(
            sent(&development, Method::GET, &looping, true)
                .await
                .is_err()
        );
        assert_eq!(
            asked.load(Ordering::SeqCst),
            MAX_AUTHORIZATION_REDIRECTS + 1
        );

        // Production screens the first destination as well as every hop.
        let production = ScreenedAuthorization {
            destinations: Arc::new(production(&[])),
        };
        assert!(sent(&production, Method::GET, &target, true).await.is_err());
        assert_eq!(reached.load(Ordering::SeqCst), 1);
    }

    /// Only the exact origin the operator allowlisted becomes reachable, over
    /// HTTPS; metadata and link-local addresses stay refused even when listed.
    #[tokio::test]
    async fn only_an_operator_allowlisted_private_origin_is_reachable() {
        let destinations = production(&["https://10.0.0.5", "https://169.254.169.254"]);
        assert!(allowed(&destinations, "https://10.0.0.5/mcp").await);
        for url in [
            "https://10.0.0.6/mcp",
            "https://10.0.0.5:8443/mcp",
            "http://10.0.0.5/mcp",
            "https://169.254.169.254/mcp",
        ] {
            assert!(!allowed(&destinations, url).await, "{url} must be refused");
        }
    }
}
