//! Wyrd's Model Context Protocol adapter.
//!
//! One [`rmcp`] Streamable HTTP endpoint is mounted at `/mcp` on the existing
//! public listener. `rmcp` owns framing, MCP headers, protocol negotiation, and
//! request cancellation; this crate owns only the adapter edge — reading the
//! already-verified Wyrd request context out of request extensions, authorizing
//! and auditing each call, holding a shutdown-observed task token for the life
//! of the work, and translating public [`WyrdError`] values into
//! protocol-correct MCP errors.
//!
//! `tools/list` advertises a compact catalog: seven direct investigation
//! tools (`wyrd.guide`, `cards.list`, `cards.get`, `bifrost.list_tables`,
//! `bifrost.describe_table`, `bifrost.query`, `verification.get_execution`)
//! plus `wyrd.search_operations`, `wyrd.describe_operation`, `wyrd.read`,
//! and, for a caller qualifying for any mutation, `wyrd.write`. Every other
//! existing operation keeps its ID and is discovered and invoked on demand
//! through those (see [`discovery`]), with its own authorization and audit.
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
use wyrd_server_auth::{AuthenticatedPrincipal, Caller};
use wyrd_server_http::internal_failure;
use wyrd_server_http::middleware::trace_context;
use wyrd_spec::error::WyrdError;
use wyrd_spec::request_id::RequestId;

/// Saved analytics tools.
mod analytics;
mod bifrost;
mod cards;
mod discovery;
mod experiments;
mod gateway;
/// Tenant GitHub connection over MCP.
mod github;
mod guide;
mod operators;
mod principals;
#[cfg(any(test, feature = "test-support"))]
pub mod probe;
pub mod state;
/// Tenant usage over MCP.
mod usage;
mod verification;

pub use state::{McpState, McpStateInner};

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

/// The only MCP protocol revision Wyrd serves.
const WYRD_MCP_PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::V_2026_07_28;

/// The concrete Wyrd MCP request handler.
///
/// It owns the process's [`McpState`] and nothing else: identity, tenancy, and
/// authorization all come from the verified request context rather than from
/// handler-local state, so one instance per request is free to construct.
#[derive(Clone)]
pub struct WyrdMcpHandler {
    /// Shared server domain states used for authorization, audit, and task tracking.
    state: McpState,
}

impl WyrdMcpHandler {
    /// Build a handler bound to this process's MCP state.
    #[must_use]
    pub const fn new(state: McpState) -> Self {
        Self { state }
    }

    /// Recover the verified Wyrd request context for the current MCP request.
    ///
    /// # Errors
    /// Returns [`WyrdError::Internal`] when the transport did not carry the
    /// HTTP parts, or when either extension is absent.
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
    /// # Errors
    /// Propagates [`Self::request_context`]'s wiring failures.
    fn caller(context: &RequestContext<RoleServer>) -> Result<Caller, WyrdError> {
        let (principal, request_id) = Self::request_context(context)?;
        Ok(Caller::from_authenticated(&principal, request_id))
    }

    /// The test-support context probe, when this server opted into it.
    fn probe_descriptors(&self) -> Vec<Tool> {
        #[cfg(any(test, feature = "test-support"))]
        if self.state.context_probe_enabled() {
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
        info.instructions = Some(r#"New to Wyrd? The setup prompt adds Wyrd to the current project and confirms a first verification. Call wyrd.guide {"topic":"start"} for the Declare -> Observe -> Verify workflow on an application you own, then use the direct tools, or wyrd.search_operations -> wyrd.describe_operation -> wyrd.read or wyrd.write for every other operation, such as execution details, history, Experiments, and administration. Call wyrd.guide with overview, cards, verification, or bifrost_sql for investigation workflows. Discovery grants no permission; attribute answers to exact evidence and report refusals or incomplete queries."#.to_owned());
        info
    }

    /// Restrict negotiation to the revision requiring stateless request metadata.
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Owned(vec![WYRD_MCP_PROTOCOL_VERSION])
    }

    /// Resolve only tools this process may advertise.
    fn get_tool(&self, name: &str) -> Option<Tool> {
        discovery::descriptor(name).or_else(|| {
            self.probe_descriptors()
                .into_iter()
                .find(|tool| tool.name == name)
        })
    }

    /// Return the compact catalog after public-edge authentication.
    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        let caller = Self::caller(&context).ok();
        let mut catalog = discovery::advertised(caller.as_ref());
        catalog.extend(self.probe_descriptors());
        std::future::ready(Ok(ListToolsResult::with_all_items(catalog)
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Private)))
    }

    /// Advertise the one static `setup` prompt to every authenticated caller.
    fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListPromptsResult, ErrorData>> + Send + '_ {
        std::future::ready(Ok(ListPromptsResult::with_all_items(vec![
            guide::prompt_descriptor(),
        ])
        .with_ttl_ms(0)
        .with_cache_scope(CacheScope::Private)))
    }

    /// Return the `setup` prompt's release text without executing any step.
    fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<GetPromptResponse, ErrorData>> + Send + '_ {
        std::future::ready(guide::prompt(&request).map(Into::into))
    }

    /// Dispatch tools inside the HTTP request's span.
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
    async fn dispatch(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        #[cfg(any(test, feature = "test-support"))]
        if self.state.context_probe_enabled() && request.name == probe::TOOL_NAME {
            let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
            let (principal, _) = Self::request_context(&context).map_err(wyrd_error_to_mcp)?;
            return probe::invoke(&self.state, caller, &principal, request, context)
                .await
                .map(CallToolResponse::Complete)
                .map_err(wyrd_error_to_mcp);
        }
        let _token = self.state.mcp.tasks.token();
        let name: &str = request.name.as_ref();
        let outcome = match name {
            discovery::SEARCH => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                discovery::search(&caller, request.arguments)
            }
            discovery::DESCRIBE => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                discovery::describe(&caller, request.arguments)
            }
            discovery::READ | discovery::WRITE => {
                let caller = Self::caller(&context).map_err(wyrd_error_to_mcp)?;
                let effect = if name == discovery::READ {
                    wyrd_spec::discovery::Effect::Read
                } else {
                    wyrd_spec::discovery::Effect::Write
                };
                let (operation, arguments) =
                    discovery::envelope(name, effect, &caller, request.arguments)?;
                self.invoke_operation(&operation, Some(arguments), &context)
                    .await
            }
            direct if discovery::DIRECT.contains(&direct) => {
                self.invoke_operation(direct, request.arguments, &context)
                    .await
            }
            unknown => Err(ErrorData::new(
                ErrorCode::INVALID_PARAMS,
                format!("unknown Wyrd MCP tool: {unknown}"),
                None,
            )),
        }?;
        Ok(CallToolResponse::Complete(outcome))
    }

    /// Run catalogued operation `name` with `arguments` through its existing
    /// typed adapter. A normal write of a workspace over its plan's seats or
    /// unpaid, and any operation a closed subscription no longer allows its
    /// caller, is refused first.
    async fn invoke_operation(
        &self,
        name: &str,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
        self.state
            .registry
            .admit_caller(&caller.principal)
            .await
            .map_err(wyrd_error_to_mcp)?;
        if discovery::needs_seats(name) {
            self.state
                .registry
                .admit(caller.data_tenant_id, &[])
                .await
                .map_err(wyrd_error_to_mcp)?;
        }
        match name {
            guide::GUIDE => {
                let _caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                guide::invoke(arguments).map_err(wyrd_error_to_mcp)
            }
            bifrost::LIST_TABLES => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.list_tables(caller, arguments).await
            }
            bifrost::DESCRIBE_TABLE => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.describe_table(caller, arguments).await
            }
            bifrost::QUERY => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.query(caller, arguments, context).await
            }
            bifrost::VALIDATE_PREDICATE => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.validate_predicate(caller, arguments).await
            }
            bifrost::QUERY_PROFILE => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.query_profile(caller, arguments).await
            }
            principals::LIST_CREDENTIALS => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_list_credentials(caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            principals::ME => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_me(caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            principals::REVOKE_CREDENTIAL => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_revoke_credential(caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            principals::SET_WORKLOAD_RESTRICTION => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_set_workload_restriction(caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            name if principals::ACCESS_TOOLS.contains(&name) => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_access(name, caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            cards::GET => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_get_card(caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            cards::LIST => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_list_cards(caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            cards::LOOKUP => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_lookup_cards(caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            cards::RELATED => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_related_cards(caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            cards::REPOSITORIES => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_list_repositories(caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            verification::GET_BINDING => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_get_binding(caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            verification::GET_EXECUTION => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_get_execution(caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            verification::GET_EXECUTION_DETAILS => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_get_execution_details(caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            name @ (verification::LIST_INVOCATIONS
            | verification::LIST_PUBLICATIONS
            | verification::GET_PUBLICATION
            | verification::DOWNLOAD_PUBLICATION) => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_verification_inspect(name, caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            name @ (verification::EVIDENCE
            | verification::PUBLISH_EVIDENCE
            | verification::EXECUTE
            | verification::ENQUEUE
            | verification::CANCEL
            | verification::DECIDE_APPROVAL) => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_verification_write(name, caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            name if experiments::TOOLS.contains(&name) => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_experiments(name, caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            name if analytics::TOOLS.contains(&name) => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_analytics(name, caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            name if gateway::TOOLS.contains(&name) => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.gateway_tool(name, caller, arguments).await
            }
            name @ (operators::LIST
            | operators::GET
            | operators::CREATE
            | operators::UPDATE
            | operators::DISABLE) => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_operator_connections(name, caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            name @ (github::GET | github::CONNECT | github::DISCONNECT | github::REVIEW) => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_github(name, caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            usage::READ => {
                let caller = Self::caller(context).map_err(wyrd_error_to_mcp)?;
                self.mcp_usage(caller, arguments)
                    .await
                    .map_err(wyrd_error_to_mcp)
            }
            unknown => Err(ErrorData::new(
                ErrorCode::INVALID_PARAMS,
                format!("unknown Wyrd MCP operation: {unknown}"),
                None,
            )),
        }
    }
}

/// Compose the single `/mcp` Streamable HTTP service for this process.
///
/// The transport's cancellation token is [`McpStateInner::shutdown_token`], so
/// process shutdown both stops admission and cancels every in-flight MCP
/// request context.
#[must_use]
pub fn mcp_service(state: McpState) -> StreamableHttpService<WyrdMcpHandler, NeverSessionManager> {
    let config = StreamableHttpServerConfig::default()
        .with_cancellation_token(state.shutdown_token.clone())
        .with_legacy_session_mode(false)
        .with_stateless_protocol_metadata_required(true)
        .disable_allowed_hosts()
        .disable_allowed_origins();
    StreamableHttpService::new(
        move || Ok(WyrdMcpHandler::new(state.clone())),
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
        serde_json::to_value(value)
            .map_err(|error| internal_failure("tool answer could not be projected", &error))?,
    ))
}

/// Project a public Wyrd error onto the MCP protocol error shape.
#[must_use]
pub fn wyrd_error_to_mcp(error: WyrdError) -> ErrorData {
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
    use super::{discovery, operators};

    /// Top-level input keywords OpenAI function tools refuse, rejecting the
    /// whole tool list when any advertised tool carries one.
    const ROOT_COMBINATORS: [&str; 6] = ["oneOf", "anyOf", "allOf", "enum", "const", "not"];

    /// Proves every advertised tool and every on-demand operation has a
    /// plain object input root and an object output root.
    #[test]
    fn every_tool_schema_is_accepted_by_common_tool_callers() {
        let catalog: Vec<_> = discovery::operations()
            .iter()
            .map(|(_, op)| op.tool.clone())
            .chain(discovery::advertised(None))
            .chain(discovery::descriptor(discovery::WRITE))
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
