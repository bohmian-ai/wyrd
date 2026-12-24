//! Connected hosted context compaction, recovery, and authority journeys
//! against a real bound `WyrdTestServer`, repository Postgres, Bifrost, object
//! storage, governed gateway, and real hosted Experiment, Artifact, and
//! external MCP tools.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{FromRequestParts as _, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine as _;
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ErrorData, InitializeResult,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerInfo, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use skald_agent::{
    CompactionMethod, Journal, JournalError, JournalEvent, Role, SessionId, SessionMemory,
    SessionTurn, WyrdGatewayCall, WyrdGatewayCaller,
};
use skald_prompt::{
    OpenAiChatOptions, OpenAiResponsesOptions, Prompt, openai_chat, openai_responses,
};
use skald_providers::ProviderError;
use skald_runtime::ProviderRegistry;
use skald_spec::wire::common::TokenUsage;
use skald_spec::wire::openai_chat::{
    OpenAiChatChoice, OpenAiChatMessage, OpenAiChatResponse, OpenAiContentPart,
    OpenAiMessageContent, OpenAiToolCall, OpenAiToolFunctionCall, OpenAiUsage,
};
use skald_spec::wire::openai_responses::{
    OpenAiFunctionCallOutput, OpenAiResponseContentPart, OpenAiResponseItem, OpenAiResponsesInput,
    OpenAiResponsesResponse, OpenAiResponsesSettings,
};
use skald_spec::{MessageNum, NativeCompactionResult, ProviderRequest, ProviderResponse};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use vala_verify::blocks::{
    ActionExecutor, AgentCardResolver, AgentExecutor, AgentToolset, BlockCall, BlockClock,
    BlockError, CallInput, CallValue, DriftChecks, Position, PromptCardResolver, ToolCallsOwner,
    ToolSession,
};
use wyrd_client::WyrdClient;
use wyrd_client::auth::AuthMiddleware;
use wyrd_client::cards::{CardRef, CardSelector, Cards};
use wyrd_client::config::ClientConfig;
use wyrd_client::experiments::{
    ExperimentRun, Experiments, Metric, Parameter, RunId, RunRecord, RunStatus, StartRun,
};
use wyrd_client::transport::HttpTransport;
use wyrd_client::transport::config::HttpConfig;
use wyrd_client::transport::credential::ResolvedCredential;
use wyrd_loader::{build_declaration_input, load};
use wyrd_runtime::{
    AcceptedAuthority, BifrostPermissionScope, BifrostTableScope, Permission, PermissionScope,
};
use wyrd_server_auth::Caller;
use wyrd_server_auth::SystemReadAuthority;
use wyrd_server_bifrost::AuthorizedQueryRunner;
use wyrd_server_gateway::GatewayAdministration;
use wyrd_server_outbox::GatewayCallContext;
use wyrd_server_verification::hosted::HostedLimits;
use wyrd_server_verification::hosted::blocks::{Execution, HostedBlocks};
use wyrd_server_verification::hosted::evidence::TenantEvidence;
use wyrd_server_verification::hosted::sandbox::Sandbox;
use wyrd_server_verification::hosted::session::HostedSessionStore;
use wyrd_server_verification::hosted::tools::HostedTools;
use wyrd_server_verification::inputs::InputResolver;
use wyrd_server_verification::state::{RunState, StateRow, stand_in_identity};
use wyrd_server_verification::telemetry::{Envelopes, ExecutionMode};
use wyrd_spec::auth::{Attribution, CardPermissionScope, PrincipalId};
use wyrd_spec::card::agent::{
    AgentRunConfigSpec, AgentSpec, BuiltinTool, ContextOverflow, ExecutionRoute, McpSelection,
    ToolSource,
};
use wyrd_spec::card::verifier::{Action, AgentCall, VerifierSpec};
use wyrd_spec::gateway::ProviderDeployment;
use wyrd_spec::ids::{CardName, CardUid, ExecutionId, ProviderDeploymentName, SlotName};
use wyrd_spec::reference::InlineableRef;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::verification::execution::{InputDeclaration, Producer, RequirementOutcome};
use wyrd_spec::verification::{TaskId, VerificationVerdict};
use wyrd_sql::queries::auth::service_accounts::system_principal_id;
use wyrd_testing::{Bootstrap, WyrdTestServer};

use crate::pg_hosted_artifacts::user as caller_with;
use wyrd_testing::server_journeys::{roomy, worker, workspaces};

/// How long a Bifrost read may take to reflect an acknowledged Experiment Run.
const VISIBLE: Duration = Duration::from_secs(60);

/// Experiment name used by the connected inspect-compact-recover journey.
const EXPERIMENT: &str = "churn_compaction_journey";

/// Marker prefix embedding retained compaction state inside a summary message.
const SUMMARY_STATE_MARKER: &str = "RETAINED_STATE_JSON:";

/// Valid 1x1 PNG (Run A ROC plot — red pixel).
const ROC_A_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";

/// Valid 1x1 PNG (Run B decoy ROC plot — blue pixel, distinct bytes from Run A).
const ROC_B_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPj/HwADBwIAMCbHYQAAAABJRU5ErkJggg==";

/// Run A multi-page prediction table CSV (6 rows so `limit=2` yields pages 1 and 2).
const PREDICTIONS_A_CSV: &str = "\
sample_id,score,label
run-a-row-1,0.91,churn
run-a-row-2,0.88,churn
run-a-row-3,0.12,retain
run-a-row-4,0.09,retain
run-a-row-5,0.77,churn
run-a-row-6,0.15,retain
";

/// Run B decoy prediction table CSV.
const PREDICTIONS_B_CSV: &str = "\
sample_id,score,label
run-b-decoy-1,0.50,decoy
run-b-decoy-2,0.49,decoy
run-b-decoy-3,0.48,decoy
run-b-decoy-4,0.47,decoy
";

/// Structured evidence reference state carried across compaction checkpoints
/// so recovered invocations reread Run A strictly from persisted continuation.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RetainedRunState {
    /// Discovered Experiment Run identifier.
    run_id: String,
    /// Discovered Artifact Card reference JSON.
    artifact: Value,
    /// Table pagination cursor for the next page of `predictions.csv`.
    cursor: String,
}

/// Structured external tool handle carried across compaction checkpoints so
/// recovered invocations target the previously selected handle.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RetainedExternalHandle {
    /// Hosted tool name selected before compaction.
    tool_name: String,
}

/// Build an authenticated HTTP client for `base_url` with bearer `jwt`.
///
/// # Panics
/// Panics when the static test client configuration is invalid.
fn client(base_url: &str, jwt: &str) -> WyrdClient {
    let config = ClientConfig {
        http: HttpConfig {
            base_url: base_url.to_owned(),
            ..HttpConfig::default()
        },
        ..ClientConfig::default()
    };
    let auth = AuthMiddleware::new(
        &config,
        ResolvedCredential::BearerToken(SecretString::from(jwt.to_owned())),
    )
    .expect("client auth builds");
    let transport = HttpTransport::new(&config.http, Arc::clone(&auth)).expect("transport builds");
    WyrdClient::from_parts(auth, transport, config.grpc)
}

/// Resolve the live [`Caller`] for bearer `jwt` through the production
/// [`AuthenticatedPrincipal`] pipeline against `server`'s live Postgres grants
/// and authority cache.
///
/// # Panics
/// Panics when building the synthetic request header or authenticating `jwt`
/// fails.
async fn resolve_caller_from_jwt(server: &WyrdTestServer, jwt: &str) -> Caller {
    let request = axum::http::Request::builder()
        .uri("/v1/tenants/test-tenant-1/cards")
        .header("x-wyrd-access-token", format!("Bearer {jwt}"))
        .body(())
        .expect("auth request builds");
    let (mut parts, ()) = request.into_parts();
    let wyrd_server_http::HttpPrincipal(principal) =
        wyrd_server_http::HttpPrincipal::from_request_parts(&mut parts, server.state())
            .await
            .expect("bearer JWT authenticates against live Postgres authority");
    Caller::from_authenticated(&principal, RequestId::now_v7())
}

/// Register one Artifact Card holding `roc_plot.png` and `predictions.csv`.
///
/// # Panics
/// Panics when writing fixture files or declaring the Artifact fails.
async fn declare_run_artifact(cards: &Cards, name: &str, png_b64: &str, csv: &str) -> CardRef {
    let temp = tempfile::tempdir().expect("tempdir creates");
    let png = base64::engine::general_purpose::STANDARD
        .decode(png_b64)
        .expect("valid base64 png");
    std::fs::write(temp.path().join("roc_plot.png"), png).expect("png writes");
    std::fs::write(temp.path().join("predictions.csv"), csv).expect("csv writes");
    let card = temp.path().join("artifact.yaml");
    std::fs::write(
        &card,
        format!(
            "apiVersion: wyrd/v1\nkind: Artifact\nmetadata:\n  name: {name}\n  version: 1.0.0\nartifacts:\n  - relative_path: roc_plot.png\n    content_type: image/png\n  - relative_path: predictions.csv\n    content_type: text/csv\nspec:\n  artifact_kind: dataset\n"
        ),
    )
    .expect("card yaml writes");
    let input = build_declaration_input(load(&card).expect("loader tree"))
        .expect("declaration input builds");
    Box::pin(cards.declare(&input))
        .await
        .expect("Artifact declares")
        .root
}

/// Start, log, finish, and wait for visibility of one Experiment Run.
///
/// # Panics
/// Panics when tracking calls fail or the Run never becomes visible.
async fn finish_run(
    experiments: &Experiments,
    run_name: &str,
    variant: &str,
    auc: f64,
    artifact: CardRef,
) -> RunRecord {
    let start = StartRun::builder(EXPERIMENT)
        .run_name(run_name)
        .build()
        .expect("valid start");
    let run: ExperimentRun = experiments.start_run(start).await.expect("run starts");
    let run_id = run.run_id().clone();
    run.log_parameter(Parameter::new("variant", variant).expect("valid parameter"))
        .expect("parameter queues");
    run.log_metric(
        Metric::new("auc", auc)
            .and_then(|metric| metric.with_step(1))
            .expect("valid metric"),
    )
    .expect("metric queues");
    run.log_artifact(artifact, Some("outputs"))
        .await
        .expect("artifact logs");
    run.end(RunStatus::Finished).await.expect("run ends");
    wait_visible(experiments, &run_id).await
}

/// Poll `experiments.get_run` until `run_id` reads `Finished`.
///
/// # Panics
/// Panics if the Run does not become visible within [`VISIBLE`].
async fn wait_visible(experiments: &Experiments, run_id: &RunId) -> RunRecord {
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        if let Ok(record) = experiments.get_run(run_id).await
            && record.summary.status == RunStatus::Finished
        {
            return record;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "run {run_id} did not become visible within {VISIBLE:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// In-memory [`Journal`] capturing shared Skald Agent events.
#[derive(Default)]
struct RecordingJournal {
    /// Captured journal events in append order.
    events: Mutex<Vec<JournalEvent>>,
}

impl RecordingJournal {
    /// Return a cloned snapshot of all recorded journal events.
    ///
    /// # Panics
    /// Panics if the mutex is poisoned.
    fn snapshot(&self) -> Vec<JournalEvent> {
        self.events.lock().expect("unpoisoned").clone()
    }

    /// The one recorded result of `call_id`.
    ///
    /// # Errors
    /// Returns the stable code the tool call failed with.
    ///
    /// # Panics
    /// Panics when the call has no single result or its failure has no code.
    #[track_caller]
    fn outcome(&self, call_id: &str) -> Result<(), String> {
        let results = self
            .snapshot()
            .into_iter()
            .filter_map(|event| match event {
                JournalEvent::ToolResult {
                    call_id: id,
                    ok,
                    output,
                    ..
                } if id == call_id => Some((ok, output)),
                _ => None,
            })
            .collect::<Vec<_>>();
        let [(ok, output)] = results.as_slice() else {
            panic!("{call_id} must have exactly one result: {results:?}");
        };
        if *ok {
            return Ok(());
        }
        Err(output["code"]
            .as_str()
            .unwrap_or_else(|| panic!("{call_id} failed without a code: {output}"))
            .to_owned())
    }
}

#[async_trait]
impl Journal for RecordingJournal {
    /// Append `event` to the in-memory log.
    ///
    /// # Errors
    /// Never fails.
    async fn append(&self, event: JournalEvent) -> Result<(), JournalError> {
        self.events.lock().expect("unpoisoned").push(event);
        Ok(())
    }
}

/// Refuses Card resolution; tests author Agents inline.
struct InlineOnlyRegistry;

#[async_trait]
impl AgentCardResolver for InlineOnlyRegistry {
    /// Refuse Agent Card resolution for inline-only fixtures.
    ///
    /// # Errors
    /// Always returns [`BlockError::Terminal`].
    async fn resolve(&self, _agent_ref: &CardRef) -> Result<AgentSpec, BlockError> {
        Err(BlockError::Terminal {
            reason: "inline only".to_owned(),
        })
    }
}

#[async_trait]
impl PromptCardResolver for InlineOnlyRegistry {
    /// Refuse Prompt Card resolution for inline-only fixtures.
    ///
    /// # Errors
    /// Always returns [`BlockError::Terminal`].
    async fn resolve(&self, _prompt_ref: &CardRef) -> Result<Prompt, BlockError> {
        Err(BlockError::Terminal {
            reason: "inline only".to_owned(),
        })
    }
}

/// Dynamic scripted callback handling each outgoing [`ProviderRequest`].
type CallHandler =
    Box<dyn FnMut(&ProviderRequest) -> Result<ProviderResponse, ProviderError> + Send>;

/// Dynamic scripted callback handling each native [`WyrdGatewayCaller::compact`] request.
type CompactHandler = Box<
    dyn FnMut(&ProviderRequest) -> Result<Option<NativeCompactionResult>, ProviderError> + Send,
>;

/// Scripted [`WyrdGatewayCaller`] supporting both normal calls and native
/// compaction through [`WyrdGatewayCaller::compact`].
struct DynamicGateway {
    /// Handler invoked on each normal model call.
    on_call: Mutex<CallHandler>,
    /// Handler invoked on each native compaction call.
    on_compact: Mutex<CompactHandler>,
    /// Recorded normal requests in dispatch order.
    seen_calls: Mutex<Vec<ProviderRequest>>,
    /// Recorded native compaction requests in dispatch order.
    seen_compactions: Mutex<Vec<ProviderRequest>>,
}

impl DynamicGateway {
    /// Create a scripted gateway with custom `on_call` and `on_compact` handlers.
    fn with_compact_handler(
        on_call: impl FnMut(&ProviderRequest) -> Result<ProviderResponse, ProviderError>
        + Send
        + 'static,
        on_compact: impl FnMut(
            &ProviderRequest,
        ) -> Result<Option<NativeCompactionResult>, ProviderError>
        + Send
        + 'static,
    ) -> Self {
        Self {
            on_call: Mutex::new(Box::new(on_call)),
            on_compact: Mutex::new(Box::new(on_compact)),
            seen_calls: Mutex::new(Vec::new()),
            seen_compactions: Mutex::new(Vec::new()),
        }
    }

    /// Create a scripted gateway with queued static native compaction results.
    fn new(
        on_call: impl FnMut(&ProviderRequest) -> Result<ProviderResponse, ProviderError>
        + Send
        + 'static,
        compactions: impl IntoIterator<Item = Result<Option<NativeCompactionResult>, ProviderError>>,
    ) -> Self {
        let mut queue: VecDeque<_> = compactions.into_iter().collect();
        Self::with_compact_handler(on_call, move |_| queue.pop_front().unwrap_or(Ok(None)))
    }

    /// Return all recorded native compaction requests.
    ///
    /// # Panics
    /// Panics if the mutex is poisoned.
    fn seen_compactions(&self) -> Vec<ProviderRequest> {
        self.seen_compactions.lock().expect("unpoisoned").clone()
    }
}

#[async_trait]
impl WyrdGatewayCaller for DynamicGateway {
    /// Record `call.request` and invoke the scripted normal handler.
    ///
    /// # Errors
    /// Returns whatever [`ProviderError`] the handler produces.
    async fn call(
        &self,
        call: WyrdGatewayCall<'_>,
        _cancellation: &CancellationToken,
    ) -> Result<ProviderResponse, ProviderError> {
        self.seen_calls
            .lock()
            .expect("unpoisoned")
            .push(call.request.clone());
        let mut handler = self.on_call.lock().expect("unpoisoned");
        (handler)(call.request)
    }

    /// Record `call.request` and invoke the scripted native compaction handler.
    ///
    /// # Errors
    /// Returns whatever [`ProviderError`] the handler produces.
    async fn compact(
        &self,
        call: WyrdGatewayCall<'_>,
        _cancellation: &CancellationToken,
    ) -> Result<Option<NativeCompactionResult>, ProviderError> {
        self.seen_compactions
            .lock()
            .expect("unpoisoned")
            .push(call.request.clone());
        let mut handler = self.on_compact.lock().expect("unpoisoned");
        (handler)(call.request)
    }
}

/// Build an OpenAI Chat tool-call response.
fn chat_tool_calls(calls: &[(&str, &str, Value)]) -> ProviderResponse {
    ProviderResponse::OpenAiChatCompletion(OpenAiChatResponse {
        id: "chat_resp".to_owned(),
        object: "chat.completion".to_owned(),
        created: 0,
        model: "gpt-test".to_owned(),
        choices: vec![OpenAiChatChoice {
            index: 0,
            message: OpenAiChatMessage {
                role: "assistant".to_owned(),
                content: None,
                tool_calls: Some(
                    calls
                        .iter()
                        .map(|(id, name, args)| OpenAiToolCall {
                            id: (*id).to_owned(),
                            kind: "function".to_owned(),
                            function: OpenAiToolFunctionCall {
                                name: (*name).to_owned(),
                                arguments: args.to_string(),
                            },
                        })
                        .collect(),
                ),
                ..Default::default()
            },
            finish_reason: Some("tool_calls".to_owned()),
            logprobs: None,
        }],
        usage: Some(OpenAiUsage {
            prompt_tokens: 100,
            completion_tokens: 20,
            total_tokens: 120,
            ..Default::default()
        }),
        system_fingerprint: None,
        service_tier: None,
    })
}

/// Build an OpenAI Chat text response with explicit usage.
fn chat_text(text: &str, prompt_tokens: u64, completion_tokens: u64) -> ProviderResponse {
    ProviderResponse::OpenAiChatCompletion(OpenAiChatResponse {
        id: "chat_text".to_owned(),
        object: "chat.completion".to_owned(),
        created: 0,
        model: "gpt-test".to_owned(),
        choices: vec![OpenAiChatChoice {
            index: 0,
            message: OpenAiChatMessage {
                role: "assistant".to_owned(),
                content: Some(OpenAiMessageContent::Text(text.to_owned())),
                ..Default::default()
            },
            finish_reason: Some("stop".to_owned()),
            logprobs: None,
        }],
        usage: Some(OpenAiUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens + completion_tokens,
            ..Default::default()
        }),
        system_fingerprint: None,
        service_tier: None,
    })
}

/// Build an OpenAI Responses tool-call response.
fn responses_tool_calls(calls: &[(&str, &str, Value)]) -> ProviderResponse {
    ProviderResponse::OpenAiResponses(OpenAiResponsesResponse {
        id: "resp_tc".to_owned(),
        object: "response".to_owned(),
        model: "gpt-test".to_owned(),
        status: "completed".to_owned(),
        created_at: 0,
        output: calls
            .iter()
            .map(|(id, name, args)| OpenAiResponseItem::FunctionCall {
                call_id: (*id).to_owned(),
                name: (*name).to_owned(),
                arguments: args.to_string(),
            })
            .collect(),
        usage: None,
        previous_response_id: None,
    })
}

/// Build an OpenAI Responses assistant text response.
fn responses_text(text: &str) -> ProviderResponse {
    ProviderResponse::OpenAiResponses(OpenAiResponsesResponse {
        id: "resp_txt".to_owned(),
        object: "response".to_owned(),
        model: "gpt-test".to_owned(),
        status: "completed".to_owned(),
        created_at: 0,
        output: vec![OpenAiResponseItem::Message {
            role: "assistant".to_owned(),
            content: vec![OpenAiResponseContentPart::OutputText {
                text: text.to_owned(),
            }],
        }],
        usage: None,
        previous_response_id: None,
    })
}

/// Extract all JSON tool results carried in a Chat or Responses request.
fn extract_tool_outputs(request: &ProviderRequest) -> Vec<(String, Value)> {
    let mut results = Vec::new();
    match request {
        ProviderRequest::OpenAiChatCompletion(req) => {
            for message in &req.messages {
                if message.role == "tool"
                    && let Some(call_id) = &message.tool_call_id
                    && let Some(content) = &message.content
                {
                    let text = match content {
                        OpenAiMessageContent::Text(t) => Some(t.as_str()),
                        OpenAiMessageContent::Parts(parts) => parts.iter().find_map(|p| match p {
                            OpenAiContentPart::Text { text } => Some(text.as_str()),
                            _ => None,
                        }),
                    };
                    if let Some(text) = text
                        && let Ok(val) = serde_json::from_str::<Value>(text)
                    {
                        results.push((call_id.clone(), val));
                    }
                }
            }
        }
        ProviderRequest::OpenAiResponses(req) => {
            if let OpenAiResponsesInput::Items(items) = &req.input {
                for item in items {
                    if let OpenAiResponseItem::FunctionCallOutput { call_id, output } = item {
                        let text = match output {
                            OpenAiFunctionCallOutput::Text(t) => Some(t.as_str()),
                            OpenAiFunctionCallOutput::Parts(parts) => {
                                parts.iter().find_map(|p| match p {
                                    OpenAiResponseContentPart::InputText { text } => {
                                        Some(text.as_str())
                                    }
                                    _ => None,
                                })
                            }
                        };
                        if let Some(text) = text
                            && let Ok(val) = serde_json::from_str::<Value>(text)
                        {
                            results.push((call_id.clone(), val));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    results
}

/// Extract retained JSON state from a recovered [`ProviderRequest`]:
/// either from the `RETAINED_STATE_JSON:` marker in a replayed summary message
/// or from an opaque [`OpenAiResponseItem::Compaction::encrypted_content`] item.
fn extract_recovered_state<T: for<'de> Deserialize<'de>>(request: &ProviderRequest) -> Option<T> {
    match request {
        ProviderRequest::OpenAiChatCompletion(req) => {
            for message in &req.messages {
                let Some(content) = &message.content else {
                    continue;
                };
                let text = match content {
                    OpenAiMessageContent::Text(t) => Some(t.as_str()),
                    OpenAiMessageContent::Parts(parts) => {
                        parts.iter().find_map(|part| match part {
                            OpenAiContentPart::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                    }
                };
                if let Some(text) = text
                    && let Some((_, rest)) = text.split_once(SUMMARY_STATE_MARKER)
                    && let Ok(parsed) = serde_json::from_str::<T>(rest.trim())
                {
                    return Some(parsed);
                }
            }
            None
        }
        ProviderRequest::OpenAiResponses(req) => {
            let OpenAiResponsesInput::Items(items) = &req.input else {
                return None;
            };
            items.iter().find_map(|item| match item {
                OpenAiResponseItem::Compaction {
                    encrypted_content, ..
                } => serde_json::from_str::<T>(encrypted_content).ok(),
                _ => None,
            })
        }
        _ => None,
    }
}

/// Check whether a prepared outgoing provider request carries an inline image
/// whose base64 payload matches `expected_b64`.
fn request_contains_image_b64(request: &ProviderRequest, expected_b64: &str) -> bool {
    match request {
        ProviderRequest::OpenAiChatCompletion(req) => req.messages.iter().any(|message| {
            matches!(
                &message.content,
                Some(OpenAiMessageContent::Parts(parts))
                    if parts.iter().any(|part| matches!(
                        part,
                        OpenAiContentPart::ImageUrl { image_url }
                            if image_url.url.contains(expected_b64)
                    ))
            )
        }),
        ProviderRequest::OpenAiResponses(req) => {
            let OpenAiResponsesInput::Items(items) = &req.input else {
                return false;
            };
            items.iter().any(|item| match item {
                OpenAiResponseItem::FunctionCallOutput {
                    output: OpenAiFunctionCallOutput::Parts(parts),
                    ..
                }
                | OpenAiResponseItem::Message { content: parts, .. } => parts.iter().any(|part| {
                    matches!(
                        part,
                        OpenAiResponseContentPart::InputImage { image_url, .. }
                            if image_url.contains(expected_b64)
                    )
                }),
                _ => false,
            })
        }
        _ => false,
    }
}

/// Resolve an [`AuthorizedQueryRunner`] authorized as `SYSTEM` to read
/// `bifrost.verification.execution_events` and its sibling verification
/// tables, ensuring the built-in tables are registered for `server`'s tenant.
///
/// # Panics
/// Panics when ensuring built-in tables, acquiring a Postgres connection, or
/// resolving `SYSTEM` read authority fails.
async fn verification_query_caller(
    server: &WyrdTestServer,
) -> (PrincipalId, AuthorizedQueryRunner) {
    let tenant = server.data_tenant_id();
    server
        .ensure_builtin_tables_for_test(tenant)
        .await
        .expect("built-in tables register");
    let mut conn = server
        .tenant_conn_for(tenant)
        .await
        .expect("tenant connection opens");
    let system = system_principal_id(&mut conn)
        .await
        .expect("SYSTEM reads")
        .map(PrincipalId::new)
        .expect("the tenant has SYSTEM");
    let tables = ["execution_inputs", "execution_outputs", "execution_events"]
        .map(|name| TableRef::new(BifrostNamespace::Verification, name));
    let read = SystemReadAuthority::resolve(
        &server.state().bifrost,
        &server.state().postgres,
        tenant,
        Some(system),
        &tables,
    )
    .await
    .expect("SYSTEM read authority resolves");
    let caller = AuthorizedQueryRunner::new(
        Arc::clone(&server.state().bifrost),
        read.into_context(),
        CancellationToken::new(),
    );
    (system, caller)
}

/// Build a [`StateRow`] identifying one queued execution for [`RunState`]
/// persistence and recovery tests, attributing rows to the registered
/// `card_uid`.
///
/// # Panics
/// Panics if a generated UUIDv7 fails to construct a [`CardUid`].
fn test_state_row(execution_id: ExecutionId, card_uid: CardUid, system: PrincipalId) -> StateRow {
    let verifier_uid = CardUid::from_uuid(uuid::Uuid::now_v7()).expect("verifier uid");
    StateRow {
        execution_id,
        identity: stand_in_identity(&verifier_uid, &card_uid),
        verifier_uid,
        card_uid,
        owner_card_uid: None,
        run_id: None,
        deployment_environment: None,
        attribution: Attribution::new(system, system),
    }
}

/// Recover a lease-fenced [`RunState`] for `row` through the production
/// [`RunState::recover`] path backed by `server`'s live Scribe outbox and
/// Bifrost `execution_events` table.
///
/// # Panics
/// Panics when [`RunState::recover`] fails.
async fn recover_run_state(
    server: &WyrdTestServer,
    row: StateRow,
    lost: CancellationToken,
    query: &AuthorizedQueryRunner,
) -> Arc<RunState> {
    Arc::new(
        RunState::recover(
            server.state().verification_state(),
            Arc::clone(server.state().bifrost.scribe_outbox()),
            server.data_tenant_id(),
            row,
            Instant::now() + Duration::from_secs(300),
            lost,
            &InputResolver::new(query, None),
        )
        .await
        .expect("RunState recovers from Bifrost"),
    )
}

/// Build a production [`HostedTools`] bound to `caller` on `server`.
///
/// # Panics
/// Panics if the local sandbox pool fails to initialize.
async fn build_hosted_tools(server: &WyrdTestServer, caller: Caller) -> Arc<HostedTools> {
    let limits = HostedLimits {
        monty_min_workers: 0,
        ..HostedLimits::default()
    };
    let evidence = Arc::new(TenantEvidence::new(
        server.state().verification_state().clone(),
        caller.clone(),
        limits,
        wyrd_runtime::resources::ByteLedger::new(u64::MAX),
        wyrd_server_verification::hosted::index::CitationIndex::unbounded(),
    ));
    Arc::new(HostedTools::new(
        server.state().verification_state().clone(),
        caller,
        evidence,
        Arc::new(workspaces(limits)),
        Arc::new(
            Sandbox::start(worker(), limits, &roomy())
                .await
                .expect("sandbox starts"),
        ),
        limits,
    ))
}

/// Toolset wrapper that hands back one pre-opened [`ToolSession`] to prove
/// that a restored external source handle still refuses calls after Card
/// revocation without issuing any upstream HTTP request.
struct RestoredSessionToolset {
    /// Previously opened session carrying the bound external tool handle.
    session: Mutex<Option<ToolSession>>,
}

impl RestoredSessionToolset {
    /// Wrap `session` so the next [`AgentToolset::open`] restores it.
    fn new(session: ToolSession) -> Self {
        Self {
            session: Mutex::new(Some(session)),
        }
    }
}

#[async_trait]
impl AgentToolset for RestoredSessionToolset {
    /// Return the previously opened [`ToolSession`].
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] if the session was already consumed.
    async fn open(
        &self,
        _id: &TaskId,
        _workspace: &BTreeMap<String, CallInput>,
        _deadline: Instant,
        _tools: &[BuiltinTool],
        _sources: &[McpSelection],
        _producer: Option<&Producer>,
    ) -> Result<ToolSession, BlockError> {
        self.session
            .lock()
            .expect("unpoisoned")
            .take()
            .ok_or_else(|| BlockError::Terminal {
                reason: "restored tool session already consumed".to_owned(),
            })
    }
}

/// Minimal local MCP server fixture implementing [`ServerHandler`] over
/// Streamable HTTP, counting every upstream `tools/call` invocation.
#[derive(Clone)]
struct MockExternalMcpHandler {
    /// Number of `tools/call` invocations received by this fixture.
    call_hits: Arc<AtomicUsize>,
}

impl MockExternalMcpHandler {
    /// Build the tool descriptor advertised by `tools/list`.
    ///
    /// # Panics
    /// Panics if the static JSON schema is not an object.
    fn artifact_tool() -> Tool {
        let schema = json!({
            "type": "object",
            "properties": {
                "id": { "type": "string" }
            }
        });
        let input_schema = schema
            .as_object()
            .cloned()
            .expect("static input schema is an object");
        Tool::new(
            Cow::Borrowed("get_artifact"),
            Cow::Borrowed("Read an external artifact payload by id."),
            Arc::new(input_schema),
        )
    }
}

impl ServerHandler for MockExternalMcpHandler {
    /// Advertise tool capability for the local mock MCP fixture.
    fn get_info(&self) -> ServerInfo {
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
    }

    /// Return the single `get_artifact` tool.
    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        std::future::ready(Ok(ListToolsResult::with_all_items(vec![
            Self::artifact_tool(),
        ])))
    }

    /// Record the upstream hit and return a deterministic artifact payload.
    fn call_tool(
        &self,
        _request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + Send + '_ {
        self.call_hits.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(CallToolResponse::from(CallToolResult::structured(
            json!({
                "payload": format!("external-artifact-payload-a {}", "meta ".repeat(220))
            }),
        ))))
    }
}

/// Connected hosted inspect-compact-recover-reread journey through production
/// [`AgentExecutor`], [`HostedTools`], [`HostedSessionStore`], and lease-fenced
/// [`RunState`] over real `WyrdTestServer`, repository Postgres, Bifrost, and
/// object storage, exercising both summary fallback and native compaction.
///
/// Phase 1 discovers Run A and its Artifact through compact tool discovery,
/// inspects its ROC plot and predictions table page 1, crosses the context
/// budget, compacts, and persists its continuation checkpoint to
/// `bifrost.verification.execution_events` via [`RunState::persisted`]. After
/// lease loss, unaccepted writes are refused and never enter the accepted
/// prefix. While recovering, Run B finishes with decoy evidence. Phase 2
/// simulates a fresh replica with zero shared local directory: it recovers the
/// accepted revision from Bifrost via [`RunState::accepted`] /
/// [`RunState::recover`], opens a fresh [`HostedSessionStore`] and
/// [`AgentExecutor`], recovers Run A's retained references solely from the
/// persisted continuation (with zero externally injected references), rereads
/// Run A's image and next table page, verifies zero replay of completed calls,
/// and selects Run B via a fresh search.
///
/// # Panics
/// Panics when actual media/table cells are missing before or after recovery,
/// when Run A identities/citations drift to Run B, when completed tool calls
/// replay on recovery, when unaccepted writes bypass lease fencing, or when a
/// fresh explicit search cannot select Run B.
#[tokio::test(flavor = "multi_thread")]
async fn hosted_inspect_compact_recover_and_reread_pinned_run() {
    let server = WyrdTestServer::builder()
        .start_bound()
        .await
        .expect("bound test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("compaction-journey-admin", &["admin"])
        .await
        .expect("admin bootstraps")
    else {
        panic!("expected user bootstrap");
    };
    let http_client = client(server.base_url().expect("bound server base url"), &jwt);
    let cards = Cards::connect_with(&http_client)
        .await
        .expect("cards connects");
    let experiments = Experiments::connect_with(&http_client)
        .await
        .expect("experiments connects");

    // 1. Record Run A with real ROC plot PNG + multi-page prediction CSV.
    let artifact_a =
        declare_run_artifact(&cards, "run-a-evidence", ROC_A_PNG_B64, PREDICTIONS_A_CSV).await;
    let run_a = finish_run(&experiments, "run-a", "A", 0.91, artifact_a.clone()).await;
    let run_a_id = run_a.summary.run_id.to_string();

    let tool_names = vec![
        BuiltinTool::ExperimentsSearchRuns.as_str().to_owned(),
        BuiltinTool::ExperimentsListArtifacts.as_str().to_owned(),
        BuiltinTool::CardsList.as_str().to_owned(),
        BuiltinTool::ArtifactsListFiles.as_str().to_owned(),
        BuiltinTool::ArtifactsOpen.as_str().to_owned(),
    ];
    let caller = caller_with(
        server.data_tenant_id(),
        [
            Permission::tool_invoke_any(),
            Permission::card_read(),
            Permission::bifrost_query_read(),
        ],
    );

    let (system_principal, query_caller) = verification_query_caller(&server).await;

    // Exercise both summary fallback (OpenAI Chat) and native compaction (OpenAI Responses).
    for use_native in [false, true] {
        let mode = if use_native { "native" } else { "summary" };
        let execution_id = ExecutionId::new_v7();
        let state_row = test_state_row(
            execution_id,
            artifact_a.uid.clone().expect("artifact_a uid"),
            system_principal,
        );
        let session_scope = format!("{}:{execution_id}", server.data_tenant_id());
        let step_id = TaskId::new("inspect_run_a").expect("valid task id");
        let full_session_id =
            SessionId::new(format!("{session_scope}:step:{}:-:-", step_id.as_str()));
        let deployment = ProviderDeploymentName::new("compaction-dep").expect("deployment");

        let phase1_saw_roc_a = Arc::new(AtomicUsize::new(0));
        let phase1_saw_page1_cells = Arc::new(AtomicUsize::new(0));
        let summary_tools_disabled = Arc::new(AtomicUsize::new(0));
        let journal = Arc::new(RecordingJournal::default());

        // Phase 1: production AgentExecutor + HostedTools + RunState-backed HostedSessionStore.
        {
            let phase1_lost = CancellationToken::new();
            let phase1_run_state = recover_run_state(
                &server,
                state_row.clone(),
                phase1_lost.clone(),
                &query_caller,
            )
            .await;
            let session_store = Arc::new(HostedSessionStore::for_run_state(Arc::clone(
                &phase1_run_state,
            )));
            let hosted_tools = build_hosted_tools(&server, caller.clone()).await;

            // State discovered dynamically by the model from real hosted tool outputs.
            let discovered_run: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let discovered_artifact: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
            let discovered_cursor: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

            let run_slot_call = Arc::clone(&discovered_run);
            let art_slot_call = Arc::clone(&discovered_artifact);
            let cur_slot_call = Arc::clone(&discovered_cursor);
            let run_slot_cmp = Arc::clone(&discovered_run);
            let art_slot_cmp = Arc::clone(&discovered_artifact);
            let cur_slot_cmp = Arc::clone(&discovered_cursor);
            let saw_roc_a = Arc::clone(&phase1_saw_roc_a);
            let saw_page1 = Arc::clone(&phase1_saw_page1_cells);
            let tools_disabled = Arc::clone(&summary_tools_disabled);
            let mut step = 0_usize;

            let gateway = Arc::new(DynamicGateway::with_compact_handler(
                move |req: &ProviderRequest| {
                    // Summary compaction call (tools disabled).
                    if let ProviderRequest::OpenAiChatCompletion(chat) = req
                        && chat.tools.as_ref().is_none_or(Vec::is_empty)
                    {
                        tools_disabled.fetch_add(1, Ordering::SeqCst);
                        let state = RetainedRunState {
                            run_id: run_slot_call
                                .lock()
                                .expect("unpoisoned")
                                .clone()
                                .expect("run_id discovered before compaction"),
                            artifact: art_slot_call
                                .lock()
                                .expect("unpoisoned")
                                .clone()
                                .expect("artifact discovered before compaction"),
                            cursor: cur_slot_call
                                .lock()
                                .expect("unpoisoned")
                                .clone()
                                .expect("cursor discovered before compaction"),
                        };
                        let encoded = serde_json::to_string(&state).expect("state serializes");
                        return Ok(chat_text(
                            &format!(
                                "Findings: inspected ROC plot and predictions page 1. \
                                 Completed: experiments.search_runs, experiments.list_artifacts, \
                                 artifacts.open(roc_plot.png), artifacts.open(predictions.csv page 1). \
                                 {SUMMARY_STATE_MARKER}{encoded}"
                            ),
                            620,
                            40,
                        ));
                    }

                    step += 1;
                    match step {
                        1 => {
                            let calls = [
                                ("p1_search", "wyrd_search_tools", json!({})),
                                (
                                    "p1_desc_open",
                                    "wyrd_describe_tool",
                                    json!({"tool": "artifacts.open"}),
                                ),
                            ];
                            Ok(if use_native {
                                responses_tool_calls(&calls)
                            } else {
                                chat_tool_calls(&calls)
                            })
                        }
                        2 => {
                            let calls = [(
                                "p1_runs",
                                "wyrd_tool",
                                json!({
                                    "tool": "experiments.search_runs",
                                    "arguments": {"experiment": EXPERIMENT}
                                }),
                            )];
                            Ok(if use_native {
                                responses_tool_calls(&calls)
                            } else {
                                chat_tool_calls(&calls)
                            })
                        }
                        3 => {
                            // Extract discovered run_id from real experiments.search_runs output.
                            let found_run_id = extract_tool_outputs(req)
                                .into_iter()
                                .find(|(id, _)| id == "p1_runs")
                                .and_then(|(_, val)| {
                                    val["items"]
                                        .as_array()
                                        .and_then(|runs| {
                                            runs.iter()
                                                .find(|r| r["run_name"].as_str() == Some("run-a"))
                                        })
                                        .and_then(|r| r["run_id"].as_str())
                                        .map(str::to_owned)
                                })
                                .expect("experiments.search_runs returns Run A");
                            *run_slot_call.lock().expect("unpoisoned") = Some(found_run_id.clone());

                            let calls = [
                                (
                                    "p1_cards",
                                    "wyrd_tool",
                                    json!({
                                        "tool": "cards.list",
                                        "arguments": {"kind": "Artifact"}
                                    }),
                                ),
                                (
                                    "p1_arts",
                                    "wyrd_tool",
                                    json!({
                                        "tool": "experiments.list_artifacts",
                                        "arguments": {"run_id": found_run_id}
                                    }),
                                ),
                            ];
                            Ok(if use_native {
                                responses_tool_calls(&calls)
                            } else {
                                chat_tool_calls(&calls)
                            })
                        }
                        4 => {
                            // Extract discovered Artifact CardRef from real cards.list output.
                            let found_artifact = extract_tool_outputs(req)
                                .into_iter()
                                .find(|(id, _)| id == "p1_cards")
                                .and_then(|(_, val)| {
                                    val["items"]
                                        .as_array()
                                        .and_then(|cards| {
                                            cards.iter().find(|c| {
                                                c["name"].as_str() == Some("run-a-evidence")
                                            })
                                        })
                                        .map(|c| {
                                            json!({
                                                "kind": "Artifact",
                                                "name": c["name"],
                                                "version": c["version"],
                                                "uid": c["card_uid"],
                                            })
                                        })
                                })
                                .expect("cards.list returns registered Artifact CardRef");
                            *art_slot_call.lock().expect("unpoisoned") =
                                Some(found_artifact.clone());

                            let calls = [
                                (
                                    "p1_open_plot",
                                    "wyrd_tool",
                                    json!({
                                        "tool": "artifacts.open",
                                        "arguments": {
                                            "source": {
                                                "artifact": {
                                                    "card": found_artifact,
                                                    "path": "roc_plot.png"
                                                }
                                            },
                                            "selection": "auto"
                                        }
                                    }),
                                ),
                                (
                                    "p1_open_csv_1",
                                    "wyrd_tool",
                                    json!({
                                        "tool": "artifacts.open",
                                        "arguments": {
                                            "source": {
                                                "artifact": {
                                                    "card": found_artifact,
                                                    "path": "predictions.csv"
                                                }
                                            },
                                            "selection": {"table": {"limit": 2}}
                                        }
                                    }),
                                ),
                            ];
                            Ok(if use_native {
                                responses_tool_calls(&calls)
                            } else {
                                chat_tool_calls(&calls)
                            })
                        }
                        5 => {
                            // Verify actual ROC A pixels + page 1 cells reached the model before compaction.
                            if request_contains_image_b64(req, ROC_A_PNG_B64) {
                                saw_roc_a.fetch_add(1, Ordering::SeqCst);
                            }
                            for (call_id, val) in extract_tool_outputs(req) {
                                if call_id == "p1_open_csv_1" {
                                    let text = val.to_string();
                                    if text.contains("run-a-row-1") && text.contains("run-a-row-2")
                                    {
                                        saw_page1.fetch_add(1, Ordering::SeqCst);
                                    }
                                    if let Some(cursor) =
                                        val.get("next_cursor").and_then(Value::as_str)
                                    {
                                        *cur_slot_call.lock().expect("unpoisoned") =
                                            Some(cursor.to_owned());
                                    }
                                }
                            }
                            let found_artifact = art_slot_call
                                .lock()
                                .expect("unpoisoned")
                                .clone()
                                .expect("artifact discovered");
                            // Issue additional listing + descriptions so context crosses the trigger.
                            let calls = [
                                (
                                    "p1_list_files",
                                    "wyrd_tool",
                                    json!({
                                        "tool": "artifacts.list_files",
                                        "arguments": {"card": found_artifact}
                                    }),
                                ),
                                (
                                    "p1_desc_search",
                                    "wyrd_describe_tool",
                                    json!({"tool": "experiments.search_runs"}),
                                ),
                                (
                                    "p1_desc_arts",
                                    "wyrd_describe_tool",
                                    json!({"tool": "experiments.list_artifacts"}),
                                ),
                                (
                                    "p1_desc_list",
                                    "wyrd_describe_tool",
                                    json!({"tool": "artifacts.list_files"}),
                                ),
                            ];
                            Ok(if use_native {
                                responses_tool_calls(&calls)
                            } else {
                                chat_tool_calls(&calls)
                            })
                        }
                        _ => {
                            let discovered = run_slot_call
                                .lock()
                                .expect("unpoisoned")
                                .clone()
                                .unwrap_or_default();
                            Ok(if use_native {
                                responses_text(&format!(
                                    "phase1-complete run={discovered} artifact=run-a-evidence"
                                ))
                            } else {
                                chat_text(
                                    &format!(
                                        "phase1-complete run={discovered} artifact=run-a-evidence"
                                    ),
                                    150,
                                    20,
                                )
                            })
                        }
                    }
                },
                move |_| {
                    if !use_native {
                        return Ok(None);
                    }
                    let state = RetainedRunState {
                        run_id: run_slot_cmp
                            .lock()
                            .expect("unpoisoned")
                            .clone()
                            .expect("run_id discovered before native compaction"),
                        artifact: art_slot_cmp
                            .lock()
                            .expect("unpoisoned")
                            .clone()
                            .expect("artifact discovered before native compaction"),
                        cursor: cur_slot_cmp
                            .lock()
                            .expect("unpoisoned")
                            .clone()
                            .expect("cursor discovered before native compaction"),
                    };
                    let encrypted = serde_json::to_string(&state).expect("state serializes");
                    Ok(Some(NativeCompactionResult {
                        continuation: vec![MessageNum::OpenAiResponses(vec![
                            OpenAiResponseItem::Compaction {
                                id: Some("cmp_hosted_run_a".to_owned()),
                                encrypted_content: encrypted,
                            },
                        ])],
                        usage: Some(TokenUsage {
                            input_tokens: 1_800,
                            output_tokens: 60,
                            ..Default::default()
                        }),
                    }))
                },
            ));

            let prompt = if use_native {
                openai_responses(
                    "gpt-4o",
                    OpenAiResponsesOptions {
                        instructions: Some(
                            "Inspect experiment runs and retain exact Artifact citations."
                                .to_owned(),
                        ),
                        messages: vec!["Inspect experiment {{experiment}} evidence.".to_owned()],
                        settings: OpenAiResponsesSettings {
                            max_output_tokens: Some(64),
                            ..Default::default()
                        },
                        ..OpenAiResponsesOptions::default()
                    },
                )
                .expect("responses prompt")
            } else {
                openai_chat(
                    "gpt-4o",
                    OpenAiChatOptions {
                        system: Some(
                            "Inspect experiment runs and retain exact Artifact citations."
                                .to_owned(),
                        ),
                        messages: vec!["Inspect experiment {{experiment}} evidence.".to_owned()],
                        settings: skald_spec::wire::openai_chat::OpenAiChatSettings {
                            max_completion_tokens: Some(64),
                            ..Default::default()
                        },
                        ..OpenAiChatOptions::default()
                    },
                )
                .expect("chat prompt")
            };

            let executor = AgentExecutor::new(
                Arc::new(ProviderRegistry::new()),
                Arc::new(InlineOnlyRegistry),
                Arc::new(InlineOnlyRegistry),
            )
            .with_toolset(hosted_tools)
            .with_wyrd_gateway(Arc::clone(&gateway) as Arc<dyn WyrdGatewayCaller>)
            .with_journal(Arc::clone(&journal) as Arc<dyn Journal>)
            .with_session(
                Arc::clone(&session_store) as Arc<dyn SessionMemory>,
                session_scope.clone(),
            );

            let action = Action::Agent(AgentCall {
                agent: InlineableRef::Inline(Box::new(AgentSpec {
                    prompt: InlineableRef::Inline(Box::new(prompt.into_native())),
                    execution_route: ExecutionRoute::WyrdGateway {
                        deployment: deployment.clone(),
                    },
                    tool_names: tool_names.clone(),
                    tool_sources: Vec::new(),
                    run_config: AgentRunConfigSpec {
                        max_iterations: Some(12),
                        max_context_tokens: Some(11_000),
                        context_overflow: Some(ContextOverflow::Compact),
                        compact_at_percent: Some(75),
                        ..AgentRunConfigSpec::default()
                    },
                    verified_by: Vec::new(),
                })),
                inputs: BTreeMap::new(),
                workspace: BTreeMap::new(),
            });
            let inputs = BTreeMap::from([(
                "experiment".to_owned(),
                CallInput {
                    value: CallValue::Json(json!(EXPERIMENT).into()),
                    sources: BTreeSet::new(),
                },
            )]);
            let calls_owner = ToolCallsOwner::default();
            let output = executor
                .execute(BlockCall {
                    id: &step_id,
                    position: Position::Step,
                    block: &action,
                    inputs,
                    workspace: BTreeMap::new(),
                    deadline: Instant::now() + Duration::from_secs(60),
                    tool_calls: calls_owner.handle(),
                    item_index: None,
                    iteration_index: None,
                    attempt: 1,
                })
                .await
                .expect("phase 1 completes after compaction");
            assert!(
                output
                    .output
                    .as_str()
                    .is_some_and(|s| s.contains(&run_a_id)),
                "{mode}: phase 1 output should cite discovered Run A: {:?}",
                output.output
            );
            assert_eq!(
                phase1_saw_roc_a.load(Ordering::SeqCst),
                1,
                "{mode}: actual ROC A PNG pixels must reach model before compaction"
            );
            assert_eq!(
                phase1_saw_page1_cells.load(Ordering::SeqCst),
                1,
                "{mode}: actual Run A page 1 cells must reach model before compaction"
            );
            if use_native {
                assert!(
                    !gateway.seen_compactions().is_empty(),
                    "native mode must invoke WyrdGatewayCaller::compact"
                );
            } else {
                assert!(
                    summary_tools_disabled.load(Ordering::SeqCst) >= 1,
                    "summary mode must disable tools during summary call"
                );
            }

            let compacted_event = journal
                .snapshot()
                .into_iter()
                .find_map(|event| match event {
                    JournalEvent::ContextCompacted {
                        method,
                        before,
                        after,
                        compaction_usage,
                        ..
                    } => Some((method, before, after, compaction_usage)),
                    _ => None,
                })
                .expect("ContextCompacted event recorded");
            assert_eq!(
                compacted_event.0,
                if use_native {
                    CompactionMethod::Native
                } else {
                    CompactionMethod::Summary
                }
            );
            assert!(compacted_event.2.total_tokens() < compacted_event.1.total_tokens());
            assert!(
                compacted_event.3.is_some(),
                "compaction usage must be recorded"
            );

            phase1_run_state
                .persisted()
                .await
                .expect("phase 1 compacted revision persists to Bifrost");

            let (accepted_rev, accepted_state) =
                RunState::accepted(execution_id, &InputResolver::new(&query_caller, None))
                    .await
                    .expect("accepted state reads back from Bifrost");
            assert!(
                accepted_rev >= 1,
                "{mode}: accepted revision must advance after compaction"
            );
            let persisted_turns = session_store
                .recent(&full_session_id, 50)
                .await
                .expect("persisted session readable from RunState");
            assert!(
                persisted_turns.iter().any(|turn| turn.compaction.is_some()),
                "{mode}: RunState must persist compacted continuation checkpoint"
            );
            assert!(
                accepted_state
                    .agent_sessions
                    .get(full_session_id.as_str())
                    .is_some_and(|turns| {
                        turns.iter().any(|turn| {
                            turn.get("compaction").is_some_and(|value| !value.is_null())
                        })
                    }),
                "{mode}: Bifrost accepted ExecutionState must hold compacted checkpoint"
            );

            // Prove lease-fenced accepted-prefix semantics: after replica 1
            // loses its lease, appending an unaccepted turn is refused and
            // never appears in the accepted revision read from Bifrost.
            phase1_lost.cancel();
            let stale_append = session_store
                .append(
                    &full_session_id,
                    SessionTurn {
                        role: Role::Assistant,
                        content: "unaccepted-decoy-turn".to_owned(),
                        call_id: None,
                        media: Vec::new(),
                        failed: false,
                        exchange: None,
                        compaction: None,
                    },
                )
                .await;
            assert!(
                stale_append.is_err(),
                "{mode}: lease-lost HostedSessionStore must refuse unaccepted writes"
            );
            let (after_loss_rev, after_loss_state) =
                RunState::accepted(execution_id, &InputResolver::new(&query_caller, None))
                    .await
                    .expect("accepted state still reads cleanly after lease loss");
            assert_eq!(
                after_loss_rev, accepted_rev,
                "{mode}: refused write must not advance accepted revision"
            );
            assert!(
                !serde_json::to_string(&after_loss_state)
                    .expect("state serializes")
                    .contains("unaccepted-decoy-turn"),
                "{mode}: unaccepted turn must never appear in accepted state"
            );
            assert!(
                !calls_owner.settled().is_empty(),
                "{mode}: Phase 1 tool calls must be recorded"
            );
        }

        // 2. While recovering, finish Run B (decoy plot + decoy table) in real Bifrost.
        let artifact_b = declare_run_artifact(
            &cards,
            &format!("run-b-decoy-{mode}"),
            ROC_B_PNG_B64,
            PREDICTIONS_B_CSV,
        )
        .await;
        let run_b = finish_run(
            &experiments,
            &format!("run-b-{mode}"),
            "B",
            0.50,
            artifact_b.clone(),
        )
        .await;
        let run_b_id = run_b.summary.run_id.to_string();

        // 3. Phase 2 (Fresh replica recovery with ZERO shared local directory):
        //    recover RunState directly from Bifrost (`RunState::recover` ->
        //    `RunState::accepted`), construct a brand-new HostedSessionStore +
        //    AgentExecutor + HostedTools. Zero Run A Artifact references or
        //    cursors are injected externally; Phase 2 parses them strictly from
        //    the persisted continuation replayed in ProviderRequest.
        {
            let phase2_run_state = recover_run_state(
                &server,
                state_row.clone(),
                CancellationToken::new(),
                &query_caller,
            )
            .await;
            let recovered_store = Arc::new(HostedSessionStore::for_run_state(Arc::clone(
                &phase2_run_state,
            )));
            let hosted_tools = build_hosted_tools(&server, caller.clone()).await;

            let phase2_saw_roc_a = Arc::new(AtomicUsize::new(0));
            let phase2_saw_roc_b = Arc::new(AtomicUsize::new(0));
            let phase2_saw_page2_a = Arc::new(AtomicUsize::new(0));
            let phase2_saw_decoy_b = Arc::new(AtomicUsize::new(0));
            let phase2_explicit_search_found_b = Arc::new(AtomicUsize::new(0));

            let saw_roc_a = Arc::clone(&phase2_saw_roc_a);
            let saw_roc_b = Arc::clone(&phase2_saw_roc_b);
            let saw_page2_a = Arc::clone(&phase2_saw_page2_a);
            let saw_decoy_b = Arc::clone(&phase2_saw_decoy_b);
            let found_b = Arc::clone(&phase2_explicit_search_found_b);
            let run_b_id_check = run_b_id.clone();

            let mut recovered_state: Option<RetainedRunState> = None;
            let mut step = 0_usize;

            let recovery_gateway = Arc::new(DynamicGateway::new(
                move |req: &ProviderRequest| {
                    step += 1;
                    match step {
                        1 => {
                            // Parse retained Run A references strictly from persisted continuation.
                            let state = extract_recovered_state::<RetainedRunState>(req).expect(
                                "recovered ProviderRequest must replay persisted compaction state",
                            );
                            recovered_state = Some(state);
                            // Rediscover compacted tool schema within selected catalog.
                            let calls = [(
                                "p2_desc_open",
                                "wyrd_describe_tool",
                                json!({"tool": "artifacts.open"}),
                            )];
                            Ok(if use_native {
                                responses_tool_calls(&calls)
                            } else {
                                chat_tool_calls(&calls)
                            })
                        }
                        2 => {
                            let state = recovered_state
                                .as_ref()
                                .expect("retained state recovered on step 1");
                            let calls = [
                                (
                                    "p2_reread_plot",
                                    "wyrd_tool",
                                    json!({
                                        "tool": "artifacts.open",
                                        "arguments": {
                                            "source": {
                                                "artifact": {
                                                    "card": state.artifact,
                                                    "path": "roc_plot.png"
                                                }
                                            },
                                            "selection": "auto"
                                        }
                                    }),
                                ),
                                (
                                    "p2_reread_csv_2",
                                    "wyrd_tool",
                                    json!({
                                        "tool": "artifacts.open",
                                        "arguments": {
                                            "source": {
                                                "artifact": {
                                                    "card": state.artifact,
                                                    "path": "predictions.csv"
                                                }
                                            },
                                            "selection": {"table": {"cursor": state.cursor}}
                                        }
                                    }),
                                ),
                            ];
                            Ok(if use_native {
                                responses_tool_calls(&calls)
                            } else {
                                chat_tool_calls(&calls)
                            })
                        }
                        3 => {
                            if request_contains_image_b64(req, ROC_A_PNG_B64) {
                                saw_roc_a.fetch_add(1, Ordering::SeqCst);
                            }
                            if request_contains_image_b64(req, ROC_B_PNG_B64) {
                                saw_roc_b.fetch_add(1, Ordering::SeqCst);
                            }
                            for (call_id, val) in extract_tool_outputs(req) {
                                if call_id == "p2_reread_csv_2" {
                                    let text = val.to_string();
                                    if text.contains("run-a-row-3") && text.contains("run-a-row-4")
                                    {
                                        saw_page2_a.fetch_add(1, Ordering::SeqCst);
                                    }
                                    if text.contains("run-b-decoy") {
                                        saw_decoy_b.fetch_add(1, Ordering::SeqCst);
                                    }
                                }
                            }
                            // Separate fresh explicit search proves Run B is selectable.
                            let calls = [(
                                "p2_fresh_search",
                                "wyrd_tool",
                                json!({
                                    "tool": "experiments.search_runs",
                                    "arguments": {"experiment": EXPERIMENT}
                                }),
                            )];
                            Ok(if use_native {
                                responses_tool_calls(&calls)
                            } else {
                                chat_tool_calls(&calls)
                            })
                        }
                        _ => {
                            for (call_id, val) in extract_tool_outputs(req) {
                                if call_id == "p2_fresh_search"
                                    && val.to_string().contains(&run_b_id_check)
                                {
                                    found_b.fetch_add(1, Ordering::SeqCst);
                                }
                            }
                            let cited_run_id = recovered_state
                                .as_ref()
                                .map_or("", |state| state.run_id.as_str());
                            Ok(if use_native {
                                responses_text(&format!(
                                    "recovered-verdict cited={cited_run_id} artifact=run-a-evidence"
                                ))
                            } else {
                                chat_text(
                                    &format!(
                                        "recovered-verdict cited={cited_run_id} artifact=run-a-evidence"
                                    ),
                                    200,
                                    25,
                                )
                            })
                        }
                    }
                },
                [],
            ));

            let prompt = if use_native {
                openai_responses(
                    "gpt-4o",
                    OpenAiResponsesOptions {
                        instructions: Some(
                            "Resume inspection from persisted checkpoint without switching runs."
                                .to_owned(),
                        ),
                        messages: vec![
                            "Resume inspection from checkpoint and check for newer runs."
                                .to_owned(),
                        ],
                        settings: OpenAiResponsesSettings {
                            max_output_tokens: Some(64),
                            ..Default::default()
                        },
                        ..OpenAiResponsesOptions::default()
                    },
                )
                .expect("responses prompt")
            } else {
                openai_chat(
                    "gpt-4o",
                    OpenAiChatOptions {
                        system: Some(
                            "Resume inspection from persisted checkpoint without switching runs."
                                .to_owned(),
                        ),
                        messages: vec![
                            "Resume inspection from checkpoint and check for newer runs."
                                .to_owned(),
                        ],
                        settings: skald_spec::wire::openai_chat::OpenAiChatSettings {
                            max_completion_tokens: Some(64),
                            ..Default::default()
                        },
                        ..OpenAiChatOptions::default()
                    },
                )
                .expect("chat prompt")
            };

            let recovered_executor = AgentExecutor::new(
                Arc::new(ProviderRegistry::new()),
                Arc::new(InlineOnlyRegistry),
                Arc::new(InlineOnlyRegistry),
            )
            .with_toolset(hosted_tools)
            .with_wyrd_gateway(Arc::clone(&recovery_gateway) as Arc<dyn WyrdGatewayCaller>)
            .with_session(
                Arc::clone(&recovered_store) as Arc<dyn SessionMemory>,
                session_scope.clone(),
            );

            let action = Action::Agent(AgentCall {
                agent: InlineableRef::Inline(Box::new(AgentSpec {
                    prompt: InlineableRef::Inline(Box::new(prompt.into_native())),
                    execution_route: ExecutionRoute::WyrdGateway {
                        deployment: deployment.clone(),
                    },
                    tool_names: tool_names.clone(),
                    tool_sources: Vec::new(),
                    run_config: AgentRunConfigSpec {
                        max_iterations: Some(10),
                        max_context_tokens: Some(20_000),
                        context_overflow: Some(ContextOverflow::Compact),
                        compact_at_percent: Some(90),
                        ..AgentRunConfigSpec::default()
                    },
                    verified_by: Vec::new(),
                })),
                inputs: BTreeMap::new(),
                workspace: BTreeMap::new(),
            });
            let calls_owner = ToolCallsOwner::default();
            let recovered_output = recovered_executor
                .execute(BlockCall {
                    id: &step_id,
                    position: Position::Step,
                    block: &action,
                    inputs: BTreeMap::new(),
                    workspace: BTreeMap::new(),
                    deadline: Instant::now() + Duration::from_secs(60),
                    tool_calls: calls_owner.handle(),
                    item_index: None,
                    iteration_index: None,
                    attempt: 2,
                })
                .await
                .expect("recovered AgentExecutor invocation completes");

            assert!(
                recovered_output
                    .output
                    .as_str()
                    .is_some_and(|s| s.contains(&run_a_id)),
                "{mode}: recovered output must retain original Run A citation: {:?}",
                recovered_output.output
            );
            assert_eq!(
                phase2_saw_roc_a.load(Ordering::SeqCst),
                1,
                "{mode}: actual ROC A PNG pixels must be delivered after recovery"
            );
            assert_eq!(
                phase2_saw_roc_b.load(Ordering::SeqCst),
                0,
                "{mode}: recovery must never substitute Run B decoy plot"
            );
            assert_eq!(
                phase2_saw_page2_a.load(Ordering::SeqCst),
                1,
                "{mode}: actual Run A page 2 cells must be delivered after recovery"
            );
            assert_eq!(
                phase2_saw_decoy_b.load(Ordering::SeqCst),
                0,
                "{mode}: recovery must never substitute Run B decoy rows"
            );
            assert_eq!(
                phase2_explicit_search_found_b.load(Ordering::SeqCst),
                1,
                "{mode}: fresh explicit search must be able to select Run B separately"
            );

            let recovery_tool_names: Vec<String> = calls_owner
                .settled()
                .into_iter()
                .map(|call| call.tool.to_string())
                .collect();
            assert!(
                !recovery_tool_names
                    .iter()
                    .any(|name| name == "experiments.list_artifacts"),
                "{mode}: recovery must not replay completed Phase 1 tool calls: {recovery_tool_names:?}"
            );
            assert!(
                recovery_tool_names
                    .iter()
                    .any(|name| name == "artifacts.open"),
                "{mode}: recovery must reread through artifacts.open"
            );
        }
    }
}

/// Local mock OpenAI HTTP server state for testing real [`HostedBlocks`] ->
/// `ServerWyrdGatewayCaller` -> `GatewayInvocation` summary fallback.
struct MockOpenAiHttp {
    /// Recorded JSON request bodies received by the mock server.
    calls: Mutex<Vec<Value>>,
    /// Queued scripted JSON responses returned to callers.
    responses: Mutex<VecDeque<Value>>,
}

/// Handle `POST /v1/chat/completions` on the local mock OpenAI server.
async fn mock_openai_chat(
    State(state): State<Arc<MockOpenAiHttp>>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    state.calls.lock().expect("unpoisoned").push(body);
    let next = state
        .responses
        .lock()
        .expect("unpoisoned")
        .pop_front()
        .expect("scripted mock OpenAI HTTP response");
    (StatusCode::OK, Json(next))
}

/// Real `WyrdTestServer` + governed [`HostedBlocks`] (`ServerWyrdGatewayCaller`
/// -> `GatewayInvocation`):
/// - Default `run_config` runs a small hosted step without compaction.
/// - `context_overflow: stop` fails terminally with
///   `SKALD_AGENT_413_CONTEXT_OVERFLOW` and zero upstream HTTP calls.
/// - Real `ServerWyrdGatewayCaller` falls back to bounded same-model summary
///   with tools disabled and continues through `GatewayInvocation`.
///
/// # Panics
/// Panics when governed gateway routing, stop enforcement, or summary fallback
/// fails.
#[tokio::test(flavor = "multi_thread")]
async fn hosted_governed_gateway_summary_fallback_and_stop() {
    let server = WyrdTestServer::builder()
        .start_bound()
        .await
        .expect("bound test server starts");
    let tenant = server.data_tenant_id();
    let state = server.state().clone();

    let mock_http = Arc::new(MockOpenAiHttp {
        calls: Mutex::new(Vec::new()),
        responses: Mutex::new(VecDeque::from([
            // Small default request answers directly.
            json!({
                "id": "chatcmpl_1",
                "object": "chat.completion",
                "created": 0,
                "model": "gpt-test",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "small-ok"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 20, "completion_tokens": 5, "total_tokens": 25}
            }),
            // Initial tool call before summary compaction.
            json!({
                "id": "chatcmpl_2",
                "object": "chat.completion",
                "created": 0,
                "model": "gpt-test",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_gw_1",
                            "type": "function",
                            "function": {
                                "name": "wyrd_search_tools",
                                "arguments": "{}"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": {"prompt_tokens": 120, "completion_tokens": 20, "total_tokens": 140}
            }),
            // Bounded summary compaction call with tools disabled.
            json!({
                "id": "chatcmpl_summary",
                "object": "chat.completion",
                "created": 0,
                "model": "gpt-test",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "Summary: discovered hosted tools. Completed: wyrd_search_tools. Next: answer."
                    },
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 410, "completion_tokens": 25, "total_tokens": 435}
            }),
            // Continued normal call after compaction.
            json!({
                "id": "chatcmpl_4",
                "object": "chat.completion",
                "created": 0,
                "model": "gpt-test",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "governed-summary-continued"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 180, "completion_tokens": 12, "total_tokens": 192}
            }),
        ])),
    });
    let app = Router::new()
        .route("/v1/chat/completions", post(mock_openai_chat))
        .with_state(Arc::clone(&mock_http));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds loopback");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let admin = caller_with(
        tenant,
        [
            Permission::gateway_write(),
            Permission::gateway_read(),
            Permission::gateway_invoke_any(),
            Permission::tool_invoke_any(),
            Permission::card_read(),
        ],
    );
    let deployment_name = ProviderDeploymentName::new("local-compaction").expect("deployment");
    let deployment: ProviderDeployment = serde_json::from_value(json!({
        "name": deployment_name.as_str(),
        "adapter": {"openai_compatible": {"base_url": format!("http://{addr}/v1")}},
        "auth": "none",
        "capabilities": ["chat_completions"],
    }))
    .expect("deployment decodes");
    GatewayAdministration::new(state.gateway_state())
        .put_deployment(&admin, &deployment_name, deployment)
        .await
        .expect("deployment registers");

    let limits = HostedLimits {
        monty_min_workers: 0,
        ..HostedLimits::default()
    };
    let scratch = tempfile::tempdir().expect("scratch tempdir");
    let blocks = HostedBlocks::start(worker(), limits, &roomy(), scratch.path().to_path_buf())
        .await
        .expect("hosted blocks start");

    let route = ExecutionRoute::WyrdGateway {
        deployment: deployment_name.clone(),
    };
    let msg_slot = SlotName::new("msg").expect("slot");

    let run_hosted_step = |prompt: Prompt,
                           tool_names: Vec<String>,
                           run_config: AgentRunConfigSpec,
                           msg_text: String| {
        let blocks = &blocks;
        let state = &state;
        let admin = &admin;
        let route = route.clone();
        let msg_slot = msg_slot.clone();
        async move {
            let agent_spec: AgentSpec = AgentSpec {
                prompt: InlineableRef::Inline(Box::new(prompt.into_native())),
                execution_route: route,
                tool_names,
                tool_sources: Vec::new(),
                run_config,
                verified_by: Vec::new(),
            };
            let verifier: VerifierSpec = serde_json::from_value(json!({
                "inputs": { "msg": { "type": "json" } },
                "steps": [{
                    "id": "hosted_gw_step",
                    "action": {
                        "kind": "agent",
                        "agent": agent_spec,
                        "inputs": { "msg": "inputs.msg" }
                    }
                }],
                "requirements": [{
                    "id": "check_output",
                    "statement": "The hosted agent step produced output.",
                    "check": {
                        "kind": "assert",
                        "path": "steps.hosted_gw_step.output",
                        "operator": "is_not_null"
                    }
                }]
            }))
            .expect("Verifier decodes");
            let verifier_scope = CardPermissionScope::Family {
                kind: wyrd_spec::envelope::CardKind::Verifier,
                name: CardName::new("hosted-compaction").expect("card name"),
            };
            let engine = blocks.engine(
                state.verification_state(),
                Execution {
                    caller: admin,
                    verifier: &verifier_scope,
                    routes: &BTreeMap::new(),
                    subject: GatewayCallContext::default(),
                    defer_unlanded_traces: false,
                    drift: DriftChecks::new(None, BTreeMap::new(), BTreeMap::new()),
                    clock: BlockClock::default(),
                    envelopes: Envelopes::default(),
                    execution: None,
                    mode: ExecutionMode::Direct,
                    pull_request: None,
                },
            );
            let inputs = BTreeMap::from([(
                msg_slot,
                InputDeclaration::Json {
                    value: json!(msg_text),
                },
            )]);
            engine
                .run(
                    Arc::new(verifier),
                    inputs,
                    Instant::now() + Duration::from_secs(30),
                )
                .await
                .expect("verification engine runs")
        }
    };

    // 1. Default run_config runs a small request cleanly with 1 gateway call.
    let small_prompt = openai_chat(
        "gpt-test",
        OpenAiChatOptions {
            messages: vec!["Say ok: {{msg}}".to_owned()],
            settings: skald_spec::wire::openai_chat::OpenAiChatSettings {
                max_completion_tokens: Some(32),
                ..Default::default()
            },
            ..OpenAiChatOptions::default()
        },
    )
    .expect("small prompt");
    let small_run = run_hosted_step(
        small_prompt,
        Vec::new(),
        AgentRunConfigSpec::default(),
        "hello".to_owned(),
    )
    .await;
    assert_eq!(small_run.verdict, VerificationVerdict::Passed);
    assert_eq!(small_run.steps[0].output, Some(json!("small-ok")));
    assert_eq!(mock_http.calls.lock().expect("unpoisoned").len(), 1);

    // 2. `context_overflow: stop` rejects an over-budget request with 0 extra HTTP calls.
    let stop_prompt = openai_chat(
        "gpt-test",
        OpenAiChatOptions {
            messages: vec!["Process: {{msg}}".to_owned()],
            settings: skald_spec::wire::openai_chat::OpenAiChatSettings {
                max_completion_tokens: Some(16),
                ..Default::default()
            },
            ..OpenAiChatOptions::default()
        },
    )
    .expect("stop prompt");
    let stop_run = run_hosted_step(
        stop_prompt,
        Vec::new(),
        AgentRunConfigSpec {
            max_context_tokens: Some(80),
            context_overflow: Some(ContextOverflow::Stop),
            compact_at_percent: Some(90),
            ..AgentRunConfigSpec::default()
        },
        "token ".repeat(150),
    )
    .await;
    assert_eq!(stop_run.verdict, VerificationVerdict::Inconclusive);
    let stop_reason = stop_run.steps[0]
        .reason
        .as_deref()
        .expect("stop step reason recorded");
    assert!(
        stop_reason.contains("SKALD_AGENT_413_CONTEXT_OVERFLOW"),
        "expected SKALD_AGENT_413_CONTEXT_OVERFLOW, got {stop_reason}"
    );
    assert_eq!(
        mock_http.calls.lock().expect("unpoisoned").len(),
        1,
        "stop must not send any gateway or summary HTTP request"
    );

    // 3. Real `ServerWyrdGatewayCaller` falls back to summary compaction with tools disabled.
    let compact_prompt = openai_chat(
        "gpt-test",
        OpenAiChatOptions {
            messages: vec!["Inspect hosted catalog: {{msg}}".to_owned()],
            settings: skald_spec::wire::openai_chat::OpenAiChatSettings {
                max_completion_tokens: Some(64),
                ..Default::default()
            },
            ..OpenAiChatOptions::default()
        },
    )
    .expect("compact prompt");
    let compact_run = run_hosted_step(
        compact_prompt,
        vec![
            BuiltinTool::ExperimentsSearchRuns.as_str().to_owned(),
            BuiltinTool::ExperimentsListArtifacts.as_str().to_owned(),
            BuiltinTool::ArtifactsListFiles.as_str().to_owned(),
            BuiltinTool::ArtifactsOpen.as_str().to_owned(),
        ],
        AgentRunConfigSpec {
            max_context_tokens: Some(1_800),
            context_overflow: Some(ContextOverflow::Compact),
            compact_at_percent: Some(75),
            ..AgentRunConfigSpec::default()
        },
        "hello".to_owned(),
    )
    .await;
    assert_eq!(compact_run.verdict, VerificationVerdict::Passed);
    assert_eq!(
        compact_run.steps[0].output,
        Some(json!("governed-summary-continued"))
    );
    assert_eq!(
        compact_run.requirements[0].result.outcome,
        RequirementOutcome::Passed
    );

    let recorded_http = mock_http.calls.lock().expect("unpoisoned").clone();
    assert_eq!(
        recorded_http.len(),
        4,
        "1 small call + 1 initial tool call + 1 summary compaction call + 1 continued call"
    );
    let summary_body = &recorded_http[2];
    assert!(
        summary_body.get("tools").is_none()
            || summary_body["tools"].as_array().is_some_and(Vec::is_empty),
        "summary compaction request through real gateway must disable tools: {summary_body}"
    );
}

/// Authority boundaries, real Postgres grant revocation, external MCP source
/// handle revocation after restoration, and terminal compaction failure:
/// - A real user principal granted a table-scoped role in Postgres retains its
///   accepted authority mid-run even after the role is revoked in Postgres,
///   never widens authority after compaction/recovery, and emits no secrets in
///   journals or persisted session state.
/// - A subsequent accepted run for the same principal resolving fresh grants
///   from Postgres observes the revocation and is refused.
/// - An external `Mcp` tool handle selected and invoked before compaction is
///   refused after the `Mcp` Card is revoked and the continuation is restored,
///   sending zero further upstream HTTP requests.
/// - Failed/ineffective compaction is terminal
///   (`SKALD_AGENT_422_CONTEXT_COMPACTION_FAILED`), is not retried, and does
///   not corrupt persisted session continuation.
///
/// # Panics
/// Panics if authority widens, real grant revocation does not propagate to a
/// subsequent run, a revoked external source receives an upstream HTTP request,
/// or failed compaction corrupts session state.
#[tokio::test(flavor = "multi_thread")]
async fn hosted_authority_grant_and_external_source_revocation() {
    let server = WyrdTestServer::builder()
        .start_bound()
        .await
        .expect("bound test server starts");
    let tenant = server.data_tenant_id();
    let catalog = server.bifrost_catalog();

    // Ensure two built-in tables so the real role grants ONLY `logs.records`.
    let mut uids = Vec::new();
    for (namespace, name) in [("logs", "records"), ("traces", "spans")] {
        let definition = bifrost_oracle::tables::builtin_table(namespace, name).expect("built-in");
        uids.push(
            catalog
                .ensure_builtin(tenant, definition, Attribution::unresolved())
                .await
                .expect("built-in registers"),
        );
    }
    let logs_only = Permission {
        scope: PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
            catalog: "bifrost".to_owned(),
            schema: "logs".to_owned(),
            table_uid: uuid::Uuid::from_bytes(*uids[0].as_bytes()),
        })),
        ..Permission::bifrost_query_read()
    };

    // 1. Seed a real Postgres role, bootstrap a real user, grant the role, and
    //    resolve live authority through the production auth pipeline.
    server
        .seed_role(
            "compaction_logs_only",
            &[
                Permission::tool_invoke_any(),
                Permission::card_read(),
                logs_only.clone(),
            ],
        )
        .await
        .expect("role seeds in Postgres");
    let user = server
        .bootstrap_user("compaction-scoped-user", &[])
        .await
        .expect("scoped user bootstraps");
    server
        .grant_role(&user, "compaction_logs_only")
        .await
        .expect("role grants in Postgres");
    let Bootstrap::User { jwt: user_jwt, .. } = &user else {
        panic!("expected user bootstrap");
    };

    let granted = wyrd_testing::principal::within_propagation(&true, || async {
        let caller = resolve_caller_from_jwt(&server, user_jwt).await;
        caller.principal.effective_permissions.contains(&logs_only)
    })
    .await;
    assert!(granted, "granted role must propagate to live principal");

    let live_caller = resolve_caller_from_jwt(&server, user_jwt).await;
    let accepted = AcceptedAuthority::new(&live_caller.principal, &live_caller.delegation_chain)
        .expect("authority accepts");
    let system_actor = PrincipalId::new(uuid::Uuid::now_v7());
    let accepted_caller = Caller::accepted(&accepted, system_actor);

    // Bootstrap an admin client for declaring subject Cards and external MCP Cards.
    let Bootstrap::User { jwt: admin_jwt, .. } = server
        .bootstrap_user("external-mcp-admin", &["admin"])
        .await
        .expect("admin bootstraps")
    else {
        panic!("expected user bootstrap");
    };
    let http_client = client(
        server.base_url().expect("bound server base url"),
        &admin_jwt,
    );
    let cards = Cards::connect_with(&http_client)
        .await
        .expect("cards connects");
    let auth_subject =
        declare_run_artifact(&cards, "auth-subject", ROC_A_PNG_B64, PREDICTIONS_A_CSV).await;
    let (system_principal, query_caller) = verification_query_caller(&server).await;

    // Run Phase 1 of an accepted AgentExecutor invocation with RunState-backed HostedSessionStore.
    let auth_execution_id = ExecutionId::new_v7();
    let auth_state_row = test_state_row(
        auth_execution_id,
        auth_subject.uid.clone().expect("auth subject uid"),
        system_principal,
    );
    let auth_run_state = recover_run_state(
        &server,
        auth_state_row.clone(),
        CancellationToken::new(),
        &query_caller,
    )
    .await;
    let auth_session = Arc::new(HostedSessionStore::for_run_state(Arc::clone(
        &auth_run_state,
    )));
    let auth_scope = "accepted-authority-exec".to_owned();
    let auth_step_id = TaskId::new("audit_query").expect("task id");
    let journal = Arc::new(RecordingJournal::default());
    let deployment = ProviderDeploymentName::new("auth-dep").expect("deployment");

    let mut auth_step = 0_usize;

    let auth_gateway = Arc::new(DynamicGateway::new(
        move |req: &ProviderRequest| {
            if let ProviderRequest::OpenAiChatCompletion(chat) = req
                && chat.tools.as_ref().is_none_or(Vec::is_empty)
            {
                return Ok(chat_text(
                    "Summary: queried logs.records; traces.spans denied. Next: finalize.",
                    300,
                    20,
                ));
            }
            auth_step += 1;
            if auth_step == 1 {
                Ok(chat_tool_calls(&[
                    (
                        "c_logs",
                        "wyrd_tool",
                        json!({
                            "tool": "bifrost.query",
                            "arguments": {"sql": "SELECT severity_text FROM bifrost.logs.records LIMIT 1"}
                        }),
                    ),
                    (
                        "c_spans",
                        "wyrd_tool",
                        json!({
                            "tool": "bifrost.query",
                            "arguments": {"sql": "SELECT name FROM bifrost.traces.spans LIMIT 1"}
                        }),
                    ),
                ]))
            } else {
                Ok(chat_text("authority-preserved", 90, 10))
            }
        },
        [Ok(None)],
    ));

    let auth_prompt = openai_chat(
        "gpt-test",
        OpenAiChatOptions {
            system: Some("Audit query under accepted authority.".to_owned()),
            messages: vec!["Query logs and spans.".to_owned()],
            settings: skald_spec::wire::openai_chat::OpenAiChatSettings {
                max_completion_tokens: Some(32),
                ..Default::default()
            },
            ..OpenAiChatOptions::default()
        },
    )
    .expect("auth prompt");

    let hosted_tools_in_flight = build_hosted_tools(&server, accepted_caller.clone()).await;
    let auth_executor = AgentExecutor::new(
        Arc::new(ProviderRegistry::new()),
        Arc::new(InlineOnlyRegistry),
        Arc::new(InlineOnlyRegistry),
    )
    .with_toolset(hosted_tools_in_flight)
    .with_wyrd_gateway(Arc::clone(&auth_gateway) as Arc<dyn WyrdGatewayCaller>)
    .with_journal(Arc::clone(&journal) as Arc<dyn Journal>)
    .with_session(
        Arc::clone(&auth_session) as Arc<dyn SessionMemory>,
        auth_scope.clone(),
    );

    let auth_action = Action::Agent(AgentCall {
        agent: InlineableRef::Inline(Box::new(AgentSpec {
            prompt: InlineableRef::Inline(Box::new(auth_prompt.clone().into_native())),
            execution_route: ExecutionRoute::WyrdGateway {
                deployment: deployment.clone(),
            },
            tool_names: vec![BuiltinTool::BifrostQuery.as_str().to_owned()],
            tool_sources: Vec::new(),
            run_config: AgentRunConfigSpec {
                max_iterations: Some(6),
                max_context_tokens: Some(2_000),
                context_overflow: Some(ContextOverflow::Compact),
                compact_at_percent: Some(73),
                ..AgentRunConfigSpec::default()
            },
            verified_by: Vec::new(),
        })),
        inputs: BTreeMap::new(),
        workspace: BTreeMap::new(),
    });
    let calls_owner = ToolCallsOwner::default();
    let run1 = auth_executor
        .execute(BlockCall {
            id: &auth_step_id,
            position: Position::Step,
            block: &auth_action,
            inputs: BTreeMap::new(),
            workspace: BTreeMap::new(),
            deadline: Instant::now() + Duration::from_secs(30),
            tool_calls: calls_owner.handle(),
            item_index: None,
            iteration_index: None,
            attempt: 1,
        })
        .await
        .expect("accepted run completes with captured authority");
    assert_eq!(run1.output, json!("authority-preserved"));
    let spans_forbidden = Err("WYRD_VALA_403_QUERY_FORBIDDEN".to_owned());
    assert_eq!(
        journal.outcome("c_logs"),
        Ok(()),
        "logs.records must succeed under accepted authority"
    );
    assert_eq!(
        journal.outcome("c_spans"),
        spans_forbidden,
        "traces.spans must remain denied under accepted authority"
    );
    let auth_session_id =
        SessionId::new(format!("{auth_scope}:step:{}:-:-", auth_step_id.as_str()));
    auth_run_state
        .persisted()
        .await
        .expect("accepted run's checkpoint persists to Bifrost");

    // Revoke the role in Postgres mid-flight and wait for live authority propagation.
    server
        .revoke_role(&user, "compaction_logs_only")
        .await
        .expect("role revokes in Postgres");
    let revoked_propagated = wyrd_testing::principal::within_propagation(&false, || async {
        let caller = resolve_caller_from_jwt(&server, user_jwt).await;
        caller.principal.effective_permissions.contains(&logs_only)
    })
    .await;
    assert!(
        !revoked_propagated,
        "revoked role must disappear from live principal resolution"
    );

    // In-flight attempt, recovered from durable state alone, under the SAME accepted
    // authority still keeps its accepted scope (logs.records allowed, traces.spans
    // still denied).
    let recovered_auth_session = Arc::new(HostedSessionStore::for_run_state(
        recover_run_state(
            &server,
            auth_state_row,
            CancellationToken::new(),
            &query_caller,
        )
        .await,
    ));
    assert!(
        recovered_auth_session
            .recent(&auth_session_id, 50)
            .await
            .expect("recovered session reads")
            .iter()
            .any(|turn| turn.compaction.is_some()),
        "the accepted run's compaction checkpoint must be recovered from durable storage"
    );
    let recovery_journal = Arc::new(RecordingJournal::default());
    let mut recover_step = 0_usize;
    let recover_gateway = Arc::new(DynamicGateway::new(
        move |req: &ProviderRequest| {
            if let ProviderRequest::OpenAiChatCompletion(chat) = req
                && chat.tools.as_ref().is_none_or(Vec::is_empty)
            {
                return Ok(chat_text("Summary: accepted scope re-read.", 300, 20));
            }
            recover_step += 1;
            if recover_step == 1 {
                Ok(chat_tool_calls(&[
                    (
                        "c_logs_r",
                        "wyrd_tool",
                        json!({
                            "tool": "bifrost.query",
                            "arguments": {"sql": "SELECT severity_text FROM bifrost.logs.records LIMIT 1"}
                        }),
                    ),
                    (
                        "c_spans_r",
                        "wyrd_tool",
                        json!({
                            "tool": "bifrost.query",
                            "arguments": {"sql": "SELECT name FROM bifrost.traces.spans LIMIT 1"}
                        }),
                    ),
                ]))
            } else {
                Ok(chat_text("in-flight-authority-stable", 90, 10))
            }
        },
        [Ok(None)],
    ));
    let recovered_in_flight = AgentExecutor::new(
        Arc::new(ProviderRegistry::new()),
        Arc::new(InlineOnlyRegistry),
        Arc::new(InlineOnlyRegistry),
    )
    .with_toolset(build_hosted_tools(&server, accepted_caller).await)
    .with_wyrd_gateway(Arc::clone(&recover_gateway) as Arc<dyn WyrdGatewayCaller>)
    .with_journal(Arc::clone(&recovery_journal) as Arc<dyn Journal>)
    .with_session(
        Arc::clone(&recovered_auth_session) as Arc<dyn SessionMemory>,
        auth_scope.clone(),
    );
    let in_flight_out = recovered_in_flight
        .execute(BlockCall {
            id: &auth_step_id,
            position: Position::Step,
            block: &auth_action,
            inputs: BTreeMap::new(),
            workspace: BTreeMap::new(),
            deadline: Instant::now() + Duration::from_secs(30),
            tool_calls: ToolCallsOwner::default().handle(),
            item_index: None,
            iteration_index: None,
            attempt: 2,
        })
        .await
        .expect("in-flight recovered attempt continues under accepted authority");
    assert_eq!(in_flight_out.output, json!("in-flight-authority-stable"));
    assert_eq!(
        recovery_journal.outcome("c_logs_r"),
        Ok(()),
        "in-flight accepted authority must keep reading logs.records after mid-run revocation"
    );
    assert_eq!(
        recovery_journal.outcome("c_spans_r"),
        spans_forbidden,
        "in-flight accepted authority must never widen to traces.spans after recovery"
    );

    // Ensure no credentials or KMS material appear in any journal event or persisted session turn.
    let journal_json = serde_json::to_string(&[journal.snapshot(), recovery_journal.snapshot()])
        .expect("journals serialize");
    let persisted_auth_turns = recovered_auth_session
        .recent(&auth_session_id, 50)
        .await
        .expect("persisted auth session reads");
    let session_json = serde_json::to_string(&persisted_auth_turns).expect("session serializes");
    for forbidden in ["Bearer ", "WYRD_KMS", "secret_key", "private_key", user_jwt] {
        assert!(!journal_json.contains(forbidden));
        assert!(!session_json.contains(forbidden));
    }

    // 2. Subsequent accepted run for the SAME user resolving fresh grants from
    //    Postgres observes the real grant revocation and refuses `bifrost.query`.
    let fresh_caller = resolve_caller_from_jwt(&server, user_jwt).await;
    let fresh_accepted =
        AcceptedAuthority::new(&fresh_caller.principal, &fresh_caller.delegation_chain)
            .expect("revoked authority accepts");
    let subsequent_caller = Caller::accepted(&fresh_accepted, system_actor);
    let subsequent_denied = Arc::new(AtomicUsize::new(0));
    let subsequent_denied_cb = Arc::clone(&subsequent_denied);
    let mut sub_step = 0_usize;
    let subsequent_gateway = Arc::new(DynamicGateway::new(
        move |req: &ProviderRequest| {
            sub_step += 1;
            if sub_step == 1 {
                Ok(chat_tool_calls(&[(
                    "c_logs_revoked",
                    "wyrd_tool",
                    json!({
                        "tool": "bifrost.query",
                        "arguments": {"sql": "SELECT severity_text FROM bifrost.logs.records LIMIT 1"}
                    }),
                )]))
            } else {
                for (call_id, val) in extract_tool_outputs(req) {
                    if call_id == "c_logs_revoked"
                        && val["code"] == "WYRD_PERMISSION_403_DENIED_RBAC"
                    {
                        subsequent_denied_cb.fetch_add(1, Ordering::SeqCst);
                    }
                }
                Ok(chat_text("subsequent-refused", 80, 10))
            }
        },
        [],
    ));
    let subsequent_executor = AgentExecutor::new(
        Arc::new(ProviderRegistry::new()),
        Arc::new(InlineOnlyRegistry),
        Arc::new(InlineOnlyRegistry),
    )
    .with_toolset(build_hosted_tools(&server, subsequent_caller).await)
    .with_wyrd_gateway(Arc::clone(&subsequent_gateway) as Arc<dyn WyrdGatewayCaller>);
    let sub_out = subsequent_executor
        .execute(BlockCall {
            id: &TaskId::new("subsequent_query").expect("task id"),
            position: Position::Step,
            block: &auth_action,
            inputs: BTreeMap::new(),
            workspace: BTreeMap::new(),
            deadline: Instant::now() + Duration::from_secs(30),
            tool_calls: ToolCallsOwner::default().handle(),
            item_index: None,
            iteration_index: None,
            attempt: 1,
        })
        .await
        .expect("subsequent run completes after tool refusal");
    assert_eq!(sub_out.output, json!("subsequent-refused"));
    assert!(
        subsequent_denied.load(Ordering::SeqCst) >= 1,
        "subsequent accepted run after Postgres role revocation must refuse bifrost.query"
    );

    // 3. Real external MCP source handle selection, persistence across compaction,
    //    Card revocation, and refusal on restored handle with ZERO upstream HTTP hits.
    let upstream_call_hits = Arc::new(AtomicUsize::new(0));
    let mcp_handler = MockExternalMcpHandler {
        call_hits: Arc::clone(&upstream_call_hits),
    };
    let mcp_service = StreamableHttpService::new(
        move || Ok(mcp_handler.clone()),
        Arc::new(NeverSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .disable_allowed_hosts()
            .disable_allowed_origins(),
    );
    let mcp_app = Router::new().nest_service("/mcp", mcp_service);
    let mcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds mcp mock");
    let mcp_addr = mcp_listener.local_addr().expect("mcp addr");
    tokio::spawn(async move {
        let _ = axum::serve(mcp_listener, mcp_app).await;
    });

    let temp = tempfile::tempdir().expect("tempdir");
    let mcp_yaml = temp.path().join("external_mcp.yaml");
    std::fs::write(
        &mcp_yaml,
        format!(
            "apiVersion: wyrd/v1\nkind: Mcp\nmetadata:\n  name: revoked-mlflow\n  version: 1.0.0\nspec:\n  transport: http\n  url: http://{mcp_addr}/mcp\n"
        ),
    )
    .expect("mcp yaml writes");
    let mcp_input =
        build_declaration_input(load(&mcp_yaml).expect("loader")).expect("mcp declaration input");
    let mcp_card = Box::pin(cards.declare(&mcp_input))
        .await
        .expect("Mcp Card declares")
        .root;

    let mcp_execution_id = ExecutionId::new_v7();
    let mcp_state_row = test_state_row(
        mcp_execution_id,
        mcp_card.uid.clone().expect("mcp card uid"),
        system_principal,
    );
    let mcp_run_state_phase1 = recover_run_state(
        &server,
        mcp_state_row.clone(),
        CancellationToken::new(),
        &query_caller,
    )
    .await;
    let mcp_caller = caller_with(
        tenant,
        [Permission::tool_invoke_any(), Permission::card_read()],
    );
    let mcp_session_store = Arc::new(HostedSessionStore::for_run_state(Arc::clone(
        &mcp_run_state_phase1,
    )));
    let mcp_scope = format!("{tenant}:{mcp_execution_id}");
    let mcp_step_id = TaskId::new("mcp_inspect").expect("task id");
    let mcp_source_name = CardName::new("revoked-mlflow").expect("card name");
    let mcp_selection = McpSelection {
        name: mcp_source_name.clone(),
        version: None,
        only: None,
        named: Vec::new(),
    };

    // Open a real HostedTools session bound to the external MCP Card before revocation,
    // and also pre-open a second session simulating a restored handle after recovery.
    let mcp_hosted_tools = build_hosted_tools(&server, mcp_caller.clone()).await;
    let restored_tool_session = mcp_hosted_tools
        .open(
            &mcp_step_id,
            &BTreeMap::new(),
            Instant::now() + Duration::from_secs(60),
            &[],
            std::slice::from_ref(&mcp_selection),
            None,
        )
        .await
        .expect("pre-revocation external MCP session binds");

    let selected_handle: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let selected_handle_cb = Arc::clone(&selected_handle);
    let saw_external_payload = Arc::new(AtomicUsize::new(0));
    let saw_external_payload_cb = Arc::clone(&saw_external_payload);
    let mut mcp_phase1_step = 0_usize;

    let mcp_phase1_gateway = Arc::new(DynamicGateway::new(
        move |req: &ProviderRequest| {
            if let ProviderRequest::OpenAiChatCompletion(chat) = req
                && chat.tools.as_ref().is_none_or(Vec::is_empty)
            {
                let tool_name = selected_handle_cb
                    .lock()
                    .expect("unpoisoned")
                    .clone()
                    .expect("external handle selected before compaction");
                let encoded = serde_json::to_string(&RetainedExternalHandle { tool_name })
                    .expect("handle serializes");
                return Ok(chat_text(
                    &format!(
                        "Summary: read external artifact via selected handle. \
                         {SUMMARY_STATE_MARKER}{encoded}"
                    ),
                    300,
                    25,
                ));
            }
            mcp_phase1_step += 1;
            match mcp_phase1_step {
                1 => Ok(chat_tool_calls(&[(
                    "m_search",
                    "wyrd_search_tools",
                    json!({}),
                )])),
                2 => {
                    let discovered_tool = extract_tool_outputs(req)
                        .into_iter()
                        .find(|(id, _)| id == "m_search")
                        .and_then(|(_, val)| {
                            val["tools"].as_array().and_then(|tools| {
                                tools
                                    .iter()
                                    .filter_map(|t| t["tool"].as_str())
                                    .find(|name| name.contains("get_artifact"))
                                    .map(str::to_owned)
                            })
                        })
                        .expect("wyrd_search_tools discovers external MCP handle");
                    *selected_handle_cb.lock().expect("unpoisoned") = Some(discovered_tool.clone());
                    Ok(chat_tool_calls(&[(
                        "m_call",
                        "wyrd_tool",
                        json!({
                            "tool": discovered_tool,
                            "arguments": {"id": "art-1"}
                        }),
                    )]))
                }
                3 => {
                    for (call_id, val) in extract_tool_outputs(req) {
                        if call_id == "m_call"
                            && val.to_string().contains("external-artifact-payload-a")
                        {
                            saw_external_payload_cb.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    let discovered_tool = selected_handle_cb
                        .lock()
                        .expect("unpoisoned")
                        .clone()
                        .expect("external handle selected");
                    Ok(chat_tool_calls(&[(
                        "m_desc",
                        "wyrd_describe_tool",
                        json!({"tool": discovered_tool}),
                    )]))
                }
                _ => Ok(chat_text("external-phase1-ok", 100, 15)),
            }
        },
        [Ok(None)],
    ));

    let mcp_prompt = openai_chat(
        "gpt-test",
        OpenAiChatOptions {
            system: Some("Inspect external MCP artifact.".to_owned()),
            messages: vec!["Read artifact from external MCP source.".to_owned()],
            settings: skald_spec::wire::openai_chat::OpenAiChatSettings {
                max_completion_tokens: Some(32),
                ..Default::default()
            },
            ..OpenAiChatOptions::default()
        },
    )
    .expect("mcp prompt");

    let mcp_action = Action::Agent(AgentCall {
        agent: InlineableRef::Inline(Box::new(AgentSpec {
            prompt: InlineableRef::Inline(Box::new(mcp_prompt.clone().into_native())),
            execution_route: ExecutionRoute::WyrdGateway {
                deployment: deployment.clone(),
            },
            tool_names: Vec::new(),
            tool_sources: vec![ToolSource::Mcp {
                name: mcp_source_name,
                version: None,
                only: None,
            }],
            run_config: AgentRunConfigSpec {
                max_iterations: Some(8),
                max_context_tokens: Some(2_600),
                context_overflow: Some(ContextOverflow::Compact),
                compact_at_percent: Some(72),
                ..AgentRunConfigSpec::default()
            },
            verified_by: Vec::new(),
        })),
        inputs: BTreeMap::new(),
        workspace: BTreeMap::new(),
    });

    let mcp_executor1 = AgentExecutor::new(
        Arc::new(ProviderRegistry::new()),
        Arc::new(InlineOnlyRegistry),
        Arc::new(InlineOnlyRegistry),
    )
    .with_toolset(Arc::clone(&mcp_hosted_tools) as Arc<dyn AgentToolset>)
    .with_wyrd_gateway(Arc::clone(&mcp_phase1_gateway) as Arc<dyn WyrdGatewayCaller>)
    .with_session(
        Arc::clone(&mcp_session_store) as Arc<dyn SessionMemory>,
        mcp_scope.clone(),
    );
    let mcp_out1 = mcp_executor1
        .execute(BlockCall {
            id: &mcp_step_id,
            position: Position::Step,
            block: &mcp_action,
            inputs: BTreeMap::new(),
            workspace: BTreeMap::new(),
            deadline: Instant::now() + Duration::from_secs(30),
            tool_calls: ToolCallsOwner::default().handle(),
            item_index: None,
            iteration_index: None,
            attempt: 1,
        })
        .await
        .expect("external MCP phase 1 succeeds before revocation");
    assert_eq!(mcp_out1.output, json!("external-phase1-ok"));
    assert_eq!(
        saw_external_payload.load(Ordering::SeqCst),
        1,
        "external MCP tool must return payload before revocation"
    );
    assert_eq!(
        upstream_call_hits.load(Ordering::SeqCst),
        1,
        "external MCP fixture must receive exactly 1 call before revocation"
    );
    mcp_run_state_phase1
        .persisted()
        .await
        .expect("external MCP phase 1 checkpoint persists to Bifrost");
    let mcp_persisted = mcp_session_store
        .recent(
            &SessionId::new(format!("{mcp_scope}:step:{}:-:-", mcp_step_id.as_str())),
            50,
        )
        .await
        .expect("mcp session readable");
    assert!(
        mcp_persisted.iter().any(|turn| turn.compaction.is_some()),
        "external MCP phase 1 must persist a compaction checkpoint before revocation"
    );

    // Independently revoke the external Mcp Card by deleting it from the registry.
    cards
        .delete(CardSelector::Named {
            kind: wyrd_spec::envelope::CardKind::Mcp,
            name: CardName::new("revoked-mlflow").expect("card name"),
            version: Some(mcp_card.version.clone()),
        })
        .await
        .expect("Mcp Card revokes");

    let hits_after_revoke = upstream_call_hits.load(Ordering::SeqCst);

    // Phase 2a: Recover AgentExecutor from persisted HostedSessionStore with
    // the restored tool session handle; attempt to invoke the recovered external
    // tool handle via wyrd_tool -> MUST be refused with ZERO upstream HTTP hits!
    let restored_call_refused = Arc::new(AtomicUsize::new(0));
    let restored_call_refused_cb = Arc::clone(&restored_call_refused);
    let mut mcp_phase2_step = 0_usize;
    let mcp_phase2_gateway = Arc::new(DynamicGateway::new(
        move |req: &ProviderRequest| {
            mcp_phase2_step += 1;
            if mcp_phase2_step == 1 {
                let retained = extract_recovered_state::<RetainedExternalHandle>(req)
                    .expect("recovered request must carry persisted external tool handle");
                Ok(chat_tool_calls(&[(
                    "m_reread_revoked",
                    "wyrd_tool",
                    json!({
                        "tool": retained.tool_name,
                        "arguments": {"id": "art-1"}
                    }),
                )]))
            } else {
                for (call_id, val) in extract_tool_outputs(req) {
                    let rendered = val.to_string();
                    if call_id == "m_reread_revoked"
                        && (rendered.contains("NOT_FOUND")
                            || rendered.contains("not found")
                            || rendered.contains("error"))
                    {
                        restored_call_refused_cb.fetch_add(1, Ordering::SeqCst);
                    }
                }
                Ok(chat_text("revoked-handle-refused", 80, 10))
            }
        },
        [],
    ));
    let mcp_run_state_phase2 = recover_run_state(
        &server,
        mcp_state_row,
        CancellationToken::new(),
        &query_caller,
    )
    .await;
    let mcp_recovered_store = Arc::new(HostedSessionStore::for_run_state(mcp_run_state_phase2));
    let mcp_executor2 = AgentExecutor::new(
        Arc::new(ProviderRegistry::new()),
        Arc::new(InlineOnlyRegistry),
        Arc::new(InlineOnlyRegistry),
    )
    .with_toolset(Arc::new(RestoredSessionToolset::new(restored_tool_session)))
    .with_wyrd_gateway(Arc::clone(&mcp_phase2_gateway) as Arc<dyn WyrdGatewayCaller>)
    .with_session(
        Arc::clone(&mcp_recovered_store) as Arc<dyn SessionMemory>,
        mcp_scope.clone(),
    );
    let mcp_out2 = mcp_executor2
        .execute(BlockCall {
            id: &mcp_step_id,
            position: Position::Step,
            block: &mcp_action,
            inputs: BTreeMap::new(),
            workspace: BTreeMap::new(),
            deadline: Instant::now() + Duration::from_secs(30),
            tool_calls: ToolCallsOwner::default().handle(),
            item_index: None,
            iteration_index: None,
            attempt: 2,
        })
        .await
        .expect("recovered invocation completes after external tool refusal");
    assert_eq!(mcp_out2.output, json!("revoked-handle-refused"));
    assert_eq!(
        restored_call_refused.load(Ordering::SeqCst),
        1,
        "invoking restored external MCP handle after revocation must be refused"
    );
    assert_eq!(
        upstream_call_hits.load(Ordering::SeqCst),
        hits_after_revoke,
        "revoked external MCP handle must send zero further upstream HTTP requests"
    );

    // Phase 2b: Re-opening HostedTools for the revoked Mcp Card also refuses
    // cleanly at bind time with ZERO upstream HTTP hits.
    let mcp_rebind_executor = AgentExecutor::new(
        Arc::new(ProviderRegistry::new()),
        Arc::new(InlineOnlyRegistry),
        Arc::new(InlineOnlyRegistry),
    )
    .with_toolset(mcp_hosted_tools)
    .with_wyrd_gateway(Arc::clone(&mcp_phase2_gateway) as Arc<dyn WyrdGatewayCaller>)
    .with_session(mcp_recovered_store as Arc<dyn SessionMemory>, mcp_scope);
    let rebind_err = mcp_rebind_executor
        .execute(BlockCall {
            id: &mcp_step_id,
            position: Position::Step,
            block: &mcp_action,
            inputs: BTreeMap::new(),
            workspace: BTreeMap::new(),
            deadline: Instant::now() + Duration::from_secs(30),
            tool_calls: ToolCallsOwner::default().handle(),
            item_index: None,
            iteration_index: None,
            attempt: 3,
        })
        .await
        .expect_err("re-binding revoked external MCP Card must fail");
    assert!(!rebind_err.is_retryable());
    assert_eq!(
        upstream_call_hits.load(Ordering::SeqCst),
        hits_after_revoke,
        "re-binding revoked external MCP Card must send zero upstream HTTP requests"
    );

    // 4. Failed/ineffective compaction is terminal (`SKALD_AGENT_422_CONTEXT_COMPACTION_FAILED`)
    //    and does not corrupt persisted session continuation.
    let turns_before = auth_session
        .recent(
            &SessionId::new(format!("{auth_scope}:step:{}:-:-", auth_step_id.as_str())),
            50,
        )
        .await
        .expect("auth session readable")
        .len();
    let failing_gateway = Arc::new(DynamicGateway::new(
        |_req: &ProviderRequest| Ok(chat_text(&"oversized ".repeat(800), 300, 300)),
        [Ok(None)],
    ));
    let fail_executor = AgentExecutor::new(
        Arc::new(ProviderRegistry::new()),
        Arc::new(InlineOnlyRegistry),
        Arc::new(InlineOnlyRegistry),
    )
    .with_wyrd_gateway(Arc::clone(&failing_gateway) as Arc<dyn WyrdGatewayCaller>)
    .with_session(
        Arc::clone(&auth_session) as Arc<dyn SessionMemory>,
        auth_scope.clone(),
    );
    let fail_prompt = openai_chat(
        "gpt-test",
        OpenAiChatOptions {
            messages: vec!["Review: {{body}}".to_owned()],
            settings: skald_spec::wire::openai_chat::OpenAiChatSettings {
                max_completion_tokens: Some(32),
                ..Default::default()
            },
            ..OpenAiChatOptions::default()
        },
    )
    .expect("fail prompt");
    let fail_action = Action::Agent(AgentCall {
        agent: InlineableRef::Inline(Box::new(AgentSpec {
            prompt: InlineableRef::Inline(Box::new(fail_prompt.into_native())),
            execution_route: ExecutionRoute::WyrdGateway { deployment },
            tool_names: Vec::new(),
            tool_sources: Vec::new(),
            run_config: AgentRunConfigSpec {
                max_context_tokens: Some(100),
                context_overflow: Some(ContextOverflow::Compact),
                compact_at_percent: Some(80),
                ..AgentRunConfigSpec::default()
            },
            verified_by: Vec::new(),
        })),
        inputs: BTreeMap::new(),
        workspace: BTreeMap::new(),
    });
    let oversized_input = BTreeMap::from([(
        "body".to_owned(),
        CallInput {
            value: CallValue::Json(json!("immutable-oversized ".repeat(120)).into()),
            sources: BTreeSet::new(),
        },
    )]);
    let fail_err = fail_executor
        .execute(BlockCall {
            id: &auth_step_id,
            position: Position::Step,
            block: &fail_action,
            inputs: oversized_input,
            workspace: BTreeMap::new(),
            deadline: Instant::now() + Duration::from_secs(30),
            tool_calls: ToolCallsOwner::default().handle(),
            item_index: None,
            iteration_index: None,
            attempt: 3,
        })
        .await
        .expect_err("oversized immutable input must fail compaction");
    assert!(!fail_err.is_retryable());
    match fail_err {
        BlockError::Terminal { reason } => {
            assert!(
                reason.starts_with("SKALD_AGENT_422_CONTEXT_COMPACTION_FAILED"),
                "expected SKALD_AGENT_422_CONTEXT_COMPACTION_FAILED, got {reason}"
            );
        }
        other => panic!("expected Terminal, got {other:?}"),
    }
    let turns_after = auth_session
        .recent(
            &SessionId::new(format!("{auth_scope}:step:{}:-:-", auth_step_id.as_str())),
            50,
        )
        .await
        .expect("auth session readable after failure")
        .len();
    assert_eq!(
        turns_after, turns_before,
        "failed compaction must not corrupt persisted session continuation"
    );
}
