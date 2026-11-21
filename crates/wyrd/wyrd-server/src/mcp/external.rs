//! Outbound connections to registered external MCP servers.
//!
//! [`crate::mcp`] serves Wyrd's own `/mcp` surface to callers. This module is
//! the opposite direction: Wyrd acting as a standard MCP client of an
//! independently deployed Streamable HTTP server that a tenant registered as
//! an `Mcp` Card. An operator `server.toml` registration and a runtime
//! registry declaration both produce that Card, so this one owner resolves
//! and connects either.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{CallToolRequestParams, CallToolResult, ProtocolVersion, Tool};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientLifecycleMode, ClientServiceExt as _, RoleClient};
use url::Url;
use wyrd_auth_oidc::{ScreenError, ScreenedHttp};
use wyrd_spec::DataTenantId;
use wyrd_spec::card::mcp::McpSpec;
use wyrd_spec::envelope::{CardKind, Spec};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_spec::reference::CardRef;

use crate::postgres::ServerPostgres;
use crate::state::registry_db_error;

/// Whole-request ceiling of every HTTP exchange with an external MCP server.
// ponytail: one ceiling for calls and the server-push stream, which the
// transport reopens after each expiry; split them if long-lived streams matter.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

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
    /// The deployment's destination policy; builds screened, pinned clients.
    http: ScreenedHttp,
    /// Live connections by tenant and exact Card.
    connections: tokio::sync::Mutex<HashMap<(DataTenantId, CardUid), Arc<Connection>>>,
}

impl ExternalMcp {
    /// Own external connections over `postgres` under the destination policy
    /// `http`.
    #[must_use]
    pub fn new(postgres: Arc<ServerPostgres>, http: ScreenedHttp) -> Self {
        Self {
            postgres,
            http: http.with_timeout(REQUEST_TIMEOUT),
            connections: tokio::sync::Mutex::default(),
        }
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
        let connection = self.connection(tenant, card).await?;
        connection
            .list_all_tools()
            .await
            .map_err(|error| upstream("external MCP tool discovery failed", &error))
    }

    /// Call one tool of the registered server `card` of `tenant`, passing the
    /// upstream arguments through unchanged.
    ///
    /// A tool-level failure the server reports is an `Ok` result with
    /// `is_error` set, exactly as the protocol carries it.
    ///
    /// # Errors
    /// Every error of [`Self::connection`], and
    /// `WYRD_SPEC_502_UPSTREAM_FAILURE` when the exchange itself fails.
    pub async fn call(
        &self,
        tenant: DataTenantId,
        card: &CardRef,
        request: CallToolRequestParams,
    ) -> Result<CallToolResult, WyrdError> {
        let connection = self.connection(tenant, card).await?;
        connection
            .call_tool(request)
            .await
            .map_err(|error| upstream("external MCP tool call failed", &error))
    }

    /// Resolve `card` in `tenant` and return its live connection, connecting
    /// on first use.
    ///
    /// # Errors
    /// Returns `WYRD_SPEC_400_VALIDATION` when `card` is not an `Mcp` Card or
    /// its destination is refused by deployment policy, the registry's
    /// not-found or unavailable errors for the tenant read, and
    /// `WYRD_SPEC_502_UPSTREAM_FAILURE` when the server cannot be reached or
    /// does not complete the protocol handshake.
    async fn connection(
        &self,
        tenant: DataTenantId,
        card: &CardRef,
    ) -> Result<Arc<Connection>, WyrdError> {
        let (uid, spec) = self.registration(tenant, card).await?;
        let key = (tenant, uid);
        if let Some(connection) = self.connections.lock().await.get(&key)
            && !connection.is_closed()
        {
            return Ok(Arc::clone(connection));
        }
        let connection = Arc::new(self.connect(&spec).await?);
        // Two first uses may both connect; the later one replaces the earlier,
        // whose session closes when its last caller drops it.
        self.connections
            .lock()
            .await
            .insert(key, Arc::clone(&connection));
        Ok(connection)
    }

    /// Read the exact active `Mcp` Card `card` under `tenant`'s isolation.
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
        match row.spec {
            Spec::Mcp(spec) if row.card_blob_uri.is_some() => Ok((row.card_uid, spec)),
            _ => Err(WyrdError::registry_card_not_found(
                "Mcp Card is not available until its immutable blob is active",
            )),
        }
    }

    /// Open a protocol session with the server `spec` registers.
    ///
    /// # Errors
    /// See [`Self::connection`].
    async fn connect(&self, spec: &McpSpec) -> Result<Connection, WyrdError> {
        let endpoint = spec.url.as_str();
        let url = Url::parse(endpoint).map_err(|error| refused(&error))?;
        // The client reaches only the screened addresses it was pinned to and
        // follows no redirect, so the destination that passed deployment
        // policy is the only one this session can talk to.
        let client = self
            .http
            .client_for(&url)
            .await
            .map_err(|error| match error {
                ScreenError::Blocked => refused(&error),
                ScreenError::Unresolved | ScreenError::Client => {
                    upstream("external MCP server could not be reached", &error)
                }
            })?;
        let transport = StreamableHttpClientTransport::with_client(
            client,
            StreamableHttpClientTransportConfig::with_uri(endpoint),
        );
        ().serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Auto {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                legacy_version: None,
            },
        )
        .await
        .map_err(|error| upstream("external MCP server did not complete the handshake", &error))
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
