//! Wyrd's Model Context Protocol adapter.
//!
//! One [`rmcp`] Streamable HTTP endpoint is mounted at `/mcp` on the existing
//! public listener. `rmcp` owns framing, MCP headers, protocol negotiation, and
//! request cancellation; this module owns only the adapter edge — reading the
//! already-verified Wyrd request context out of request extensions, authorizing
//! and auditing each call, holding a shutdown-observed task token for the life
//! of the work, and translating public [`WyrdError`] values into
//! protocol-correct MCP errors.
//!
//! The production catalog exposes three read-only Bifrost tools for table
//! discovery, schema/layout description, and bounded terminal-safe queries,
//! the Card read, Verification status, Operator connection, and tenant
//! gateway read tools, and per-caller write tools for credential revocation,
//! manual Verifier runs, Operator connection management, and tenant gateway
//! administration.
//! A test-support context probe is available only through explicit fixture opt-in.

use std::borrow::Cow;
use std::sync::Arc;

use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ErrorCode, ErrorData,
    GetPromptRequestParams, GetPromptResponse, InitializeResult, ListPromptsResult,
    ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerInfo, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{RoleServer, ServerHandler};
use serde::Serialize;
use tracing::Instrument as _;
use wyrd_spec::error::WyrdError;
use wyrd_spec::request_id::RequestId;

use crate::components::auth::{AuthenticatedPrincipal, Caller};
use crate::http::middleware::trace_context;
use crate::state::AppState;

/// The `/mcp` surface's in-flight work.
///
/// Every tool invocation holds a [`tokio_util::task::TaskTracker`] token for
/// the life of its work, including cancellation cleanup; shutdown drains it
/// through [`Self::drain`] after transport admission stops, so a pod cannot
/// report a clean drain while a tool is still settling.
#[derive(Default)]
pub struct Mcp {
    /// In-flight tool work.
    pub tasks: tokio_util::task::TaskTracker,
}

impl Mcp {
    /// Wait until every in-flight tool's work finished or `deadline` passes,
    /// returning whether it drained.
    ///
    /// Closing the tracker makes its wait complete once empty; an
    /// already-empty tracker returns immediately even at the deadline.
    /// Cancelling the wait leaves the tracker closed and its work running.
    pub async fn drain(&self, deadline: tokio::time::Instant) -> bool {
        self.tasks.close();
        tokio::time::timeout_at(deadline, self.tasks.wait())
            .await
            .is_ok()
    }
}

/// Saved analytics tools.
mod analytics;
pub(crate) mod bifrost;
pub(crate) mod cards;
mod gateway;
/// Tenant GitHub connection over MCP.
mod github;
mod guide;
mod operators;
mod principals;
#[cfg(feature = "test-support")]
pub mod probe;
/// Tenant usage over MCP.
mod usage;
mod verification;

/// The only MCP protocol revision Wyrd serves.
///
/// Narrowing the advertised set is what lets the transport require per-request
/// protocol metadata: an rmcp client negotiated below this revision does not
/// attach it, so accepting older revisions would mean accepting requests the
/// stateless validator then rejects.
///
/// Serving exactly one revision also fixes the lifecycle: `initialize`
/// negotiates only down to a pre-2026-07-28 revision, so a client reaches
/// `/mcp` through `server/discover` plus self-contained per-request protocol
/// metadata. That is the same session-free shape the stateless transport below
/// is configured for.
///
/// Wyrd does not serve the older lifecycle, and that is deliberate rather than
/// pending: a client that cannot speak 2026-07-28 cannot reach `/mcp` at all.
/// The cost is interoperability with MCP clients pinned to an earlier
/// revision; the return is one protocol shape with no session affinity, no
/// per-revision branch in the adapter, and per-request metadata the stateless
/// validator can require. Widening this set is a product decision about which
/// agents Wyrd serves, not a local change here — every value added has to
/// carry its own lifecycle through the same authorization, audit, tenancy, and
/// cancellation path.
const WYRD_MCP_PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::V_2026_07_28;

/// The concrete Wyrd MCP request handler.
///
/// It owns the process's [`AppState`] and nothing else: identity, tenancy, and
/// authorization all come from the verified request context rather than from
/// handler-local state, so one instance per request is free to construct.
#[derive(Clone)]
pub struct WyrdMcpHandler {
    /// Shared server state used for authorization, audit, and task tracking.
    state: AppState,
}

impl WyrdMcpHandler {
    /// Build a handler bound to this process's server state.
    #[must_use]
    pub fn new(state: AppState) -> Self {
        Self { state }
    }

    /// Recover the verified Wyrd request context for the current MCP request.
    ///
    /// The Streamable HTTP transport stores the original [`axum::http::request::Parts`]
    /// in the request's extensions, so the values the `/mcp` edge already
    /// verified — [`AuthenticatedPrincipal`] from `require_authenticated` and
    /// the [`RequestId`] minted by `attach_request_id` — are read back here
    /// rather than reconstructed. Nothing in the tool arguments participates.
    ///
    /// # Errors
    ///
    /// Returns [`WyrdError::Internal`] when the transport did not carry the
    /// HTTP parts, or when either extension is absent — both mean the route was
    /// mounted outside the layers that produce them, which is a wiring failure
    /// rather than a client error.
    fn request_context(
        context: &RequestContext<RoleServer>,
    ) -> Result<(AuthenticatedPrincipal, RequestId), WyrdError> {
        let parts = context
            .extensions
            .get::<axum::http::request::Parts>()
            .ok_or_else(|| missing_context("axum::http::request::Parts"))?;
        let principal = parts
            .extensions
            .get::<AuthenticatedPrincipal>()
            .cloned()
            .ok_or_else(|| missing_context("AuthenticatedPrincipal"))?;
        let request_id = parts
            .extensions
            .get::<RequestId>()
            .cloned()
            .ok_or_else(|| missing_context("RequestId"))?;
        Ok((principal, request_id))
    }

    /// Derive the tenant-scoped [`Caller`] every Wyrd service operation takes.
    ///
    /// The whole verified principal is handed to
    /// [`Caller::from_authenticated`] so the token's delegation chain reaches
    /// the operation's audit record alongside the effective principal that
    /// authorizes it.
    ///
    /// # Errors
    ///
    /// Propagates [`Self::request_context`]'s wiring failures.
    fn caller(context: &RequestContext<RoleServer>) -> Result<Caller, WyrdError> {
        let (principal, request_id) = Self::request_context(context)?;
        Ok(Caller::from_authenticated(&principal, request_id))
    }

    /// The tools this handler advertises to every authenticated caller.
    ///
    /// Ordinary startup — production and an ordinary `WyrdTestServer` alike —
    /// advertises the three read-only Bifrost tools, the read-only principal
    /// credential listing, the Card, Verification, Operator connection and
    /// GitHub connection read tools, the usage read, and the gateway tools, whose replacement and delete
    /// operations require explicit gateway write or delete scopes at dispatch.
    /// Principal write tools are per caller and the test-support probe is
    /// opt-in, so neither belongs here.
    fn catalog() -> Vec<Tool> {
        let mut catalog = bifrost::descriptors();
        catalog.extend(principals::descriptors_unscoped());
        catalog.extend(cards::descriptors());
        catalog.extend(verification::descriptors_unscoped());
        catalog.extend(operators::descriptors_unscoped());
        catalog.extend(github::descriptors_unscoped());
        catalog.extend(gateway::descriptors_unscoped());
        catalog.extend(analytics::descriptors_unscoped());
        catalog.extend(usage::descriptors());
        catalog.push(guide::descriptor());
        catalog
    }

    /// The test-support context probe, when this server opted into it.
    ///
    /// Kept out of [`Self::catalog`] so the probe trails the complete shipped
    /// catalog — read tools, then the caller's write tools — rather than
    /// splitting it. Compiling `test-support` is not enough to expose it; a
    /// test server must ask for it explicitly.
    fn probe_descriptors(&self) -> Vec<Tool> {
        #[cfg(feature = "test-support")]
        if self.state.test_hooks.mcp_context_probe {
            return vec![probe::descriptor()];
        }
        Vec::new()
    }
}

impl ServerHandler for WyrdMcpHandler {
    /// Advertise Wyrd's tools and prompts capabilities and sole supported
    /// protocol revision.
    fn get_info(&self) -> ServerInfo {
        let mut info = InitializeResult::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .build(),
        );
        info.protocol_version = WYRD_MCP_PROTOCOL_VERSION;
        info.instructions = Some(r#"New to Wyrd? The setup prompt adds Wyrd to the current project and confirms a first verification. Call wyrd.guide {"topic":"start"} for the Declare -> Observe -> Verify workflow on an application you own, then use tools/list for the current caller-dependent tool catalog and schemas. Call wyrd.guide with overview, cards, verification, or bifrost_sql for investigation workflows. Discovery grants no permission; attribute answers to exact evidence and report refusals or incomplete queries."#.to_owned());
        info
    }

    /// Restrict negotiation to the revision requiring stateless request metadata.
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Owned(vec![WYRD_MCP_PROTOCOL_VERSION])
    }

    /// Resolve only tools in this process's configured Wyrd catalog.
    fn get_tool(&self, name: &str) -> Option<Tool> {
        Self::catalog()
            .into_iter()
            .chain(principals::write_descriptors())
            .chain(principals::admin_descriptors())
            .chain(verification::write_descriptors())
            .chain(verification::approve_descriptors())
            .chain(operators::write_descriptors())
            .chain(github::write_descriptors())
            .chain(github::review_descriptors())
            .chain(gateway::descriptors())
            .chain(analytics::write_descriptors())
            .chain(self.probe_descriptors())
            .find(|tool| tool.name == name)
    }

    /// Return the complete bounded catalog after public-edge authentication.
    ///
    /// # Errors
    /// This hook is infallible; authentication failures are handled by the
    /// edge. The catalog is built before the returned future is polled.
    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        // The advertised catalog is per caller, not per process: a write tool
        // appears only to a caller whose verified token already carries the
        // permission it needs. An agent therefore never discovers a capability
        // it cannot use, and naming one anyway is still refused at dispatch.
        let mut catalog = Self::catalog();
        if let Ok(caller) = Self::caller(&context) {
            if principals::may_administer(&caller) {
                catalog.extend(principals::write_descriptors());
            }
            if principals::may_administer_tenant(&caller) {
                catalog.extend(principals::admin_descriptors());
            }
            if verification::may_run_verifiers(&caller) {
                catalog.extend(verification::write_descriptors());
                catalog.extend(github::review_descriptors());
            }
            if verification::may_approve(&caller) {
                catalog.extend(verification::approve_descriptors());
            }
            if operators::may_manage(&caller) {
                catalog.extend(operators::write_descriptors());
            }
            if github::may_manage(&caller) {
                catalog.extend(github::write_descriptors());
            }
            catalog.extend(gateway::write_descriptors(&caller));
            if analytics::may_save(&caller) {
                catalog.extend(analytics::write_descriptors());
            }
        }
        catalog.extend(self.probe_descriptors());
        // Protocol 2026-07-28 requires cache metadata on list results. The
        // catalog depends on the caller's permissions, which can change at
        // any time, so it is private to the caller and immediately stale.
        std::future::ready(Ok(ListToolsResult::with_all_items(catalog)
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Private)))
    }

    /// Advertise the one static `setup` prompt to every authenticated caller.
    ///
    /// # Errors
    /// This hook is infallible; authentication failures are handled by the edge.
    fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListPromptsResult, ErrorData>> + Send + '_ {
        // Release text, identical for every caller but served only to
        // authenticated ones, so it is never cached as public.
        std::future::ready(Ok(ListPromptsResult::with_all_items(vec![
            guide::prompt_descriptor(),
        ])
        .with_ttl_ms(0)
        .with_cache_scope(CacheScope::Private)))
    }

    /// Return the `setup` prompt's release text without executing any step.
    ///
    /// # Errors
    /// Returns invalid parameters for an unknown prompt or any argument.
    fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<GetPromptResponse, ErrorData>> + Send + '_ {
        std::future::ready(guide::prompt(&request).map(Into::into))
    }

    /// Dispatch tools inside the HTTP request's span.
    ///
    /// The transport serves each request on a task of its own, so the request
    /// span is not current here; it is read again from the original request,
    /// so every span a tool
    /// opens — a `verification.execute` and the judge and gateway calls inside
    /// it — descends from the request span, which continues the agent's trace
    /// like an HTTP verification does.
    ///
    /// # Errors
    /// Every error of [`WyrdMcpHandler::dispatch`].
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let parts = context.extensions.get::<axum::http::request::Parts>();
        let span = parts
            .and_then(|parts| parts.extensions.get::<trace_context::RequestSpan>())
            .map_or_else(tracing::Span::current, |span| span.0.clone());
        self.dispatch(request, context).instrument(span).await
    }
}

impl WyrdMcpHandler {
    /// Dispatch tools with verified request context and retain the shutdown
    /// tracker token through execution and cancellation settlement.
    ///
    /// # Errors
    /// Returns invalid parameters for unknown tools, mapped context errors when
    /// trusted extensions are missing, or the owning tool's protocol error.
    /// Domain failures remain structured tool results.
    async fn dispatch(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        #[cfg(feature = "test-support")]
        if self.state.test_hooks.mcp_context_probe && request.name == probe::TOOL_NAME {
            let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
            let (principal, _) = Self::request_context(&context).map_err(wyrd_error_to_mcp)?;
            return probe::invoke(&self.state, caller, &principal, request, context)
                .await
                .map(CallToolResponse::Complete)
                .map_err(wyrd_error_to_mcp);
        }
        // Every Bifrost tool holds an MCP tracker token for its whole path, so
        // process shutdown waits for the work it cancelled rather than racing
        // the result back out.
        let _token = self.state.mcp.tasks.token();
        let outcome = match request.name.as_ref() {
            guide::GUIDE => {
                let _caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                guide::invoke(request.arguments).map_err(wyrd_error_to_mcp)
            }
            bifrost::LIST_TABLES => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.list_tables(caller, request.arguments).await
            }
            bifrost::DESCRIBE_TABLE => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.describe_table(caller, request.arguments).await
            }
            bifrost::QUERY => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.query(caller, request.arguments, &context).await
            }
            bifrost::VALIDATE_PREDICATE => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.validate_predicate(caller, request.arguments).await
            }
            bifrost::QUERY_PROFILE => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.query_profile(caller, request.arguments).await
            }
            principals::LIST_CREDENTIALS => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.mcp_list_credentials(caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            principals::ME => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.mcp_me(caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            principals::REVOKE_CREDENTIAL => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                // No scope check here. The operation this dispatches to
                // authorizes the same permission and records that decision in
                // the transaction that acts on it; a second check in front of
                // it would refuse identically while auditing nothing, so it
                // would only be a place for the two to drift apart.
                self.mcp_revoke_credential(caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            principals::SET_WORKLOAD_RESTRICTION => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                // As above: the operation authorizes and audits tenant
                // administration itself.
                self.mcp_set_workload_restriction(caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            name if principals::ACCESS_TOOLS.contains(&name) => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                // As above: each operation authorizes and audits itself.
                self.mcp_access(name, caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            cards::GET => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.mcp_get_card(caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            cards::LIST => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.mcp_list_cards(caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            cards::LOOKUP => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.mcp_lookup_cards(caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            cards::RELATED => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.mcp_related_cards(caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            cards::REPOSITORIES => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.mcp_list_repositories(caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            verification::GET_BINDING => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.mcp_get_binding(caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            verification::GET_EXECUTION => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.mcp_get_execution(caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            verification::GET_EXECUTION_DETAILS => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.mcp_get_execution_details(caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            name @ (verification::LIST_INVOCATIONS
            | verification::LIST_PUBLICATIONS
            | verification::GET_PUBLICATION
            | verification::DOWNLOAD_PUBLICATION) => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.mcp_verification_inspect(name, caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            name @ (verification::EVIDENCE
            | verification::PUBLISH_EVIDENCE
            | verification::EXECUTE
            | verification::ENQUEUE
            | verification::CANCEL
            | verification::DECIDE_APPROVAL) => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                // Authorized and audited by the operation, like revocation.
                self.mcp_verification_write(name, caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            name if analytics::TOOLS.contains(&name) => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                // Authorized and audited per asset by the operation.
                self.mcp_analytics(name, caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            name if gateway::TOOLS.contains(&name) => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                self.gateway_tool(name, caller, request.arguments).await
            }
            name @ (operators::LIST
            | operators::GET
            | operators::CREATE
            | operators::UPDATE
            | operators::DISABLE) => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                // Authorized and audited by the operation, like revocation.
                self.mcp_operator_connections(name, caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            name @ (github::GET | github::CONNECT | github::DISCONNECT | github::REVIEW) => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                // Authorized and audited by the operation.
                self.mcp_github(name, caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            usage::READ => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                // Authorized and audited by the read.
                self.mcp_usage(caller, request.arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            unknown => {
                return Err(ErrorData::new(
                    ErrorCode::INVALID_PARAMS,
                    format!("unknown Wyrd MCP tool: {unknown}"),
                    None,
                ));
            }
        };
        outcome.map(CallToolResponse::Complete)
    }
}

/// Compose the single `/mcp` Streamable HTTP service for this process.
///
/// Sessions are disabled (`NeverSessionManager`, legacy session mode off) so
/// every request is served statelessly and no replica affinity is implied.
/// `Host` validation is disabled because Wyrd's public listener and deployed
/// gateway own remote host routing; `Origin` validation is disabled explicitly
/// because Wyrd has no authoritative browser-origin allowlist — the gateway,
/// TLS, and the mandatory JWT edge are the current trust boundary, and a
/// browser-origin policy needs its own approved configuration source.
///
/// The transport's cancellation token is the process
/// [`AppState::shutdown_token`], so process shutdown both stops admission and
/// cancels every in-flight MCP request context.
pub(crate) fn mcp_service(
    state: &AppState,
) -> StreamableHttpService<WyrdMcpHandler, NeverSessionManager> {
    let config = StreamableHttpServerConfig::default()
        .with_cancellation_token(state.shutdown_token.clone())
        .with_legacy_session_mode(false)
        .with_stateless_protocol_metadata_required(true)
        .disable_allowed_hosts()
        .disable_allowed_origins();
    let handler_state = state.clone();
    StreamableHttpService::new(
        move || Ok(WyrdMcpHandler::new(handler_state.clone())),
        Arc::new(NeverSessionManager::default()),
        config,
    )
}

/// Report a request-context extension the `/mcp` layer stack should have set.
fn missing_context(extension: &'static str) -> WyrdError {
    WyrdError::Internal {
        message: format!("MCP request is missing the {extension} extension"),
        details: serde_json::json!({ "extension": extension }),
    }
}

/// Project one typed tool answer as a structured tool result.
///
/// # Errors
/// Returns an internal error when the answer cannot be serialized.
fn structured<T: Serialize>(value: &T) -> Result<CallToolResult, WyrdError> {
    Ok(CallToolResult::structured(
        serde_json::to_value(value).map_err(|error| {
            crate::http::error::internal_failure("tool answer could not be projected", &error)
        })?,
    ))
}

/// Project a public Wyrd error onto the MCP protocol error shape.
///
/// The complete RFC 9457 problem body — stable code, title, status, details,
/// and remediation — is preserved in `data` so an agent client sees the same
/// contract it would over HTTP; the JSON-RPC code carries only the coarse
/// client/server distinction the protocol defines.
pub(crate) fn wyrd_error_to_mcp(error: WyrdError) -> ErrorData {
    let code = if error.status() >= 500 {
        ErrorCode::INTERNAL_ERROR
    } else {
        ErrorCode::INVALID_REQUEST
    };
    let message = error.to_string();
    ErrorData::new(code, message, Some(error.as_problem_json()))
}

#[cfg(test)]
mod tests {
    use super::{WyrdMcpHandler, analytics, gateway, github, operators, principals, verification};

    /// Top-level input keywords OpenAI function tools refuse, rejecting the
    /// whole tool list when any advertised tool carries one.
    const ROOT_COMBINATORS: [&str; 6] = ["oneOf", "anyOf", "allOf", "enum", "const", "not"];

    /// Proves every tool a caller holding every scope can be shown has a plain
    /// object input root and an object output root, so common MCP clients and
    /// model tool-calling accept the complete catalog.
    ///
    /// # Panics
    ///
    /// Panics when the operator connection create tool is missing from the
    /// catalog, or when any tool's input or output root is not a plain object.
    #[test]
    fn every_tool_schema_is_accepted_by_common_tool_callers() {
        let catalog: Vec<_> = WyrdMcpHandler::catalog()
            .into_iter()
            .chain(principals::write_descriptors())
            .chain(principals::admin_descriptors())
            .chain(verification::write_descriptors())
            .chain(verification::approve_descriptors())
            .chain(operators::write_descriptors())
            .chain(github::write_descriptors())
            .chain(github::review_descriptors())
            .chain(gateway::descriptors())
            .chain(analytics::write_descriptors())
            .collect();
        assert!(catalog.iter().any(|tool| tool.name == operators::CREATE));
        for tool in &catalog {
            let name = tool.name.as_ref();
            assert_eq!(
                tool.input_schema.get("type"),
                Some(&"object".into()),
                "{name}"
            );
            for keyword in ROOT_COMBINATORS {
                assert!(
                    !tool.input_schema.contains_key(keyword),
                    "{name} input root carries {keyword}"
                );
            }
            if let Some(output) = &tool.output_schema {
                assert_eq!(output.get("type"), Some(&"object".into()), "{name}");
            }
        }
    }
}
