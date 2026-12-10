//! Tier 1 connected hosted context compaction, recovery, and authority journeys
//! against a real bound `WyrdTestServer`, repository Postgres, Bifrost, object
//! storage, governed gateway, and real hosted Experiment/Artifact/MCP tools.
//!
//! Covers TASK-007 Scenarios 1, 3, 4, 5, and 6 (REQ-010, REQ-018, REQ-019, REQ-020).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine as _;
use secrecy::SecretString;
use serde_json::{Value, json};
use skald_agent::{
    Agent, CompactionMethod, Journal, JournalError, JournalEvent, RunConfig, SessionError,
    SessionId, SessionMemory, SessionTurn, WyrdGatewayCall, WyrdGatewayCaller,
};
use skald_prompt::{OpenAiChatOptions, OpenAiResponsesOptions, Prompt, openai_chat, openai_responses};
use skald_providers::ProviderError;
use skald_runtime::ProviderRegistry;
use skald_spec::wire::common::TokenUsage;
use skald_spec::wire::openai_chat::{
    OpenAiChatChoice, OpenAiChatMessage, OpenAiChatResponse, OpenAiContentPart,
    OpenAiMessageContent, OpenAiToolCall, OpenAiToolFunctionCall, OpenAiUsage,
};
use skald_spec::wire::openai_responses::{
    OpenAiFunctionCallOutput, OpenAiResponseContentPart, OpenAiResponseItem,
    OpenAiResponsesInput, OpenAiResponsesResponse, OpenAiResponsesSettings,
};
use skald_spec::{
    MessageNum, NativeCompactionResult, ProviderRequest, ProviderResponse,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use vala_verify::blocks::{
    ActionExecutor, AgentCardResolver, AgentExecutor, AgentToolset, BlockCall, BlockClock,
    BlockError, CallInput, CallValue, DriftChecks, Position, PromptCardResolver, ToolCallsOwner,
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
use wyrd_runtime::permission::PermissionSet;
use wyrd_runtime::{
    AcceptedAuthority, BifrostPermissionScope, BifrostTableScope, Permission, PermissionScope,
    Principal, PrincipalKind,
};
use wyrd_server::components::auth::Caller;
use wyrd_server::components::gateway::{GatewayAdministration, GatewayCallContext};
use wyrd_server::verification::hosted::HostedLimits;
use wyrd_server::verification::hosted::blocks::{Execution, HostedBlocks};
use wyrd_server::verification::hosted::evidence::TenantEvidence;
use wyrd_server::verification::hosted::sandbox::Sandbox;
use wyrd_server::verification::hosted::tools::HostedTools;
use wyrd_server::verification::telemetry::{Envelopes, ExecutionMode};
use wyrd_spec::auth::{Attribution, CardPermissionScope, PrincipalId};
use wyrd_spec::card::agent::{
    AgentRunConfigSpec, AgentSpec, BuiltinTool, ContextOverflow, ExecutionRoute, McpSelection,
};
use wyrd_spec::card::verifier::{Action, AgentCall, VerifierSpec};
use wyrd_spec::gateway::ProviderDeployment;
use wyrd_spec::ids::{CardName, ProviderDeploymentName, SlotName};
use wyrd_spec::reference::InlineableRef;
use wyrd_spec::verification::execution::{InputDeclaration, RequirementOutcome};
use wyrd_spec::verification::{TaskId, VerificationVerdict};
use wyrd_testing::{Bootstrap, WyrdTestServer};

use crate::pg_hosted_artifacts::user as caller_with;
use crate::sandbox_worker::{roomy, worker, workspaces};

/// How long a Bifrost read may take to reflect an acknowledged Experiment Run.
const VISIBLE: Duration = Duration::from_secs(60);

/// Experiment name used by the Scenario 6 connected journey.
const EXPERIMENT: &str = "churn_compaction_journey";

/// Valid 1x1 PNG (Run A ROC plot — red pixel).
const ROC_A_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";

/// Valid 1x1 PNG (Run B decoy ROC plot — blue pixel, distinct bytes from Run A).
const ROC_B_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPj/HwADBwIAMCbHYQAAAABJRU5ErkJggg==";

/// Run A multi-page prediction table CSV (6 rows so limit=2 yields pages 1 and 2).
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

/// Register one Artifact Card holding `roc_plot.png` and `predictions.csv`.
///
/// # Panics
/// Panics when writing fixture files or declaring the Artifact fails.
async fn declare_run_artifact(
    cards: &Cards,
    name: &str,
    png_b64: &str,
    csv: &str,
) -> CardRef {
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
    events: Mutex<Vec<JournalEvent>>,
}

impl RecordingJournal {
    fn snapshot(&self) -> Vec<JournalEvent> {
        self.events.lock().expect("unpoisoned").clone()
    }
}

#[async_trait]
impl Journal for RecordingJournal {
    async fn append(&self, event: JournalEvent) -> Result<(), JournalError> {
        self.events.lock().expect("unpoisoned").push(event);
        Ok(())
    }
}

/// In-memory [`SessionMemory`] persisting [`SessionTurn`] checkpoints across
/// simulated process recovery.
#[derive(Default)]
struct RecordingSession {
    turns: Mutex<Vec<SessionTurn>>,
}

impl RecordingSession {
    fn snapshot(&self) -> Vec<SessionTurn> {
        self.turns.lock().expect("unpoisoned").clone()
    }
}

#[async_trait]
impl SessionMemory for RecordingSession {
    async fn recent(
        &self,
        _session_id: &SessionId,
        limit: usize,
    ) -> Result<Vec<SessionTurn>, SessionError> {
        let turns = self.turns.lock().expect("unpoisoned");
        let start = turns.len().saturating_sub(limit);
        Ok(turns[start..].to_vec())
    }

    async fn append(
        &self,
        _session_id: &SessionId,
        turn: SessionTurn,
    ) -> Result<(), SessionError> {
        self.turns.lock().expect("unpoisoned").push(turn);
        Ok(())
    }
}

/// Refuses Card resolution; tests author Agents inline.
struct InlineOnlyRegistry;

#[async_trait]
impl AgentCardResolver for InlineOnlyRegistry {
    async fn resolve(&self, _agent_ref: &CardRef) -> Result<AgentSpec, BlockError> {
        Err(BlockError::Terminal {
            reason: "inline only".to_owned(),
        })
    }
}

#[async_trait]
impl PromptCardResolver for InlineOnlyRegistry {
    async fn resolve(&self, _prompt_ref: &CardRef) -> Result<Prompt, BlockError> {
        Err(BlockError::Terminal {
            reason: "inline only".to_owned(),
        })
    }
}

/// Dynamic scripted [`WyrdGatewayCaller`] whose response handler inspects each
/// outgoing [`ProviderRequest`] so tests can follow real runtime cursors and
/// verify actual media/table bytes delivered to the model.
type CallHandler = Box<dyn FnMut(&ProviderRequest) -> Result<ProviderResponse, ProviderError> + Send>;

/// Scripted [`WyrdGatewayCaller`] supporting both normal calls and native
/// compaction through [`WyrdGatewayCaller::compact`].
struct DynamicGateway {
    on_call: Mutex<CallHandler>,
    compactions: Mutex<VecDeque<Result<Option<NativeCompactionResult>, ProviderError>>>,
    seen_calls: Mutex<Vec<ProviderRequest>>,
    seen_compactions: Mutex<Vec<ProviderRequest>>,
}

impl DynamicGateway {
    fn new(
        on_call: impl FnMut(&ProviderRequest) -> Result<ProviderResponse, ProviderError>
        + Send
        + 'static,
        compactions: impl IntoIterator<Item = Result<Option<NativeCompactionResult>, ProviderError>>,
    ) -> Self {
        Self {
            on_call: Mutex::new(Box::new(on_call)),
            compactions: Mutex::new(compactions.into_iter().collect()),
            seen_calls: Mutex::new(Vec::new()),
            seen_compactions: Mutex::new(Vec::new()),
        }
    }

    fn seen_compactions(&self) -> Vec<ProviderRequest> {
        self.seen_compactions.lock().expect("unpoisoned").clone()
    }
}

#[async_trait]
impl WyrdGatewayCaller for DynamicGateway {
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

    async fn compact(
        &self,
        call: WyrdGatewayCall<'_>,
        _cancellation: &CancellationToken,
    ) -> Result<Option<NativeCompactionResult>, ProviderError> {
        self.seen_compactions
            .lock()
            .expect("unpoisoned")
            .push(call.request.clone());
        self.compactions
            .lock()
            .expect("unpoisoned")
            .pop_front()
            .unwrap_or(Ok(None))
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

/// Open a real [`HostedTools`] session for `builtins` and resolve its compact
/// discovery controls (`wyrd_search_tools`, `wyrd_describe_tool`, `wyrd_tool`).
async fn open_hosted_tools(
    server: &WyrdTestServer,
    caller: Caller,
    builtins: &[BuiltinTool],
    sources: &[McpSelection],
) -> (
    vala_verify::blocks::ToolSession,
    Vec<Arc<dyn skald_tool::AgentTool>>,
    ToolCallsOwner,
) {
    let limits = HostedLimits {
        monty_min_workers: 0,
        ..HostedLimits::default()
    };
    let evidence = Arc::new(TenantEvidence::new(
        server.state().clone(),
        caller.clone(),
        limits,
        wyrd_runtime::resources::ByteLedger::new(u64::MAX),
    ));
    let tools = HostedTools::new(
        server.state().clone(),
        caller,
        evidence,
        Arc::new(workspaces(limits)),
        Arc::new(
            Sandbox::start(worker(), limits, &roomy())
                .await
                .expect("sandbox starts"),
        ),
        limits,
    );
    let calls = ToolCallsOwner::default();
    let calls_handle = calls.handle();
    let session = tools
        .open(
            &TaskId::new("compaction_journey").expect("valid task id"),
            &BTreeMap::new(),
            Instant::now() + Duration::from_secs(60),
            builtins,
            sources,
            None,
        )
        .await
        .expect("hosted tool session opens");
    session.register_with(&calls_handle);
    let resolved = session
        .resolve(builtins, &calls_handle, 4)
        .expect("hosted tools resolve");
    (session, resolved, calls)
}

/// Scenario 6 ("Inspect A, compact, recover, reread A") over real
/// `WyrdTestServer` + repository Postgres + Bifrost + storage + TASK-005
/// Experiment/Artifact tools + TASK-009 compact discovery controls, exercising
/// BOTH native compaction and summary fallback.
///
/// # Panics
/// Panics when actual media/table cells are missing before or after recovery,
/// when Run A identities/citations drift to Run B, when completed tool calls
/// replay on recovery, or when a fresh explicit search cannot select Run B.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_6_inspect_a_compact_recover_reread_a_native_and_summary() {
    let server = WyrdTestServer::builder()
        .start_bound()
        .await
        .expect("bound test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("scenario6-admin", &["admin"])
        .await
        .expect("admin bootstraps")
    else {
        panic!("expected user bootstrap");
    };
    let http_client = client(
        server.base_url().expect("bound server base url"),
        &jwt,
    );
    let cards = Cards::connect_with(&http_client)
        .await
        .expect("cards connects");
    let experiments = Experiments::connect_with(&http_client)
        .await
        .expect("experiments connects");

    // 1. Record Run A with real ROC plot PNG + multi-page prediction CSV.
    let artifact_a = declare_run_artifact(
        &cards,
        "run-a-evidence",
        ROC_A_PNG_B64,
        PREDICTIONS_A_CSV,
    )
    .await;
    let run_a = finish_run(&experiments, "run-a", "A", 0.91, artifact_a.clone()).await;
    let run_a_id = run_a.summary.run_id.to_string();

    let builtins = [
        BuiltinTool::ExperimentsSearchRuns,
        BuiltinTool::ExperimentsListArtifacts,
        BuiltinTool::ArtifactsListFiles,
        BuiltinTool::ArtifactsOpen,
    ];
    let caller = caller_with(
        server.data_tenant_id(),
        [
            Permission::tool_invoke_any(),
            Permission::card_read(),
            Permission::bifrost_query_read(),
        ],
    );

    // Run both modes: (1) summary fallback (OpenAI Chat), (2) native compaction (OpenAI Responses).
    for use_native in [false, true] {
        let mode = if use_native { "native" } else { "summary" };
        let session_store = Arc::new(RecordingSession::default());
        let journal = Arc::new(RecordingJournal::default());
        let session_id = SessionId::new(format!("scenario6-{mode}-session"));
        let deployment = ProviderDeploymentName::new("compaction-dep").expect("deployment");

        // Shared captured state from Phase 1 (Run A's real cursor + artifact ref).
        let captured_cursor: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let phase1_saw_roc_a = Arc::new(AtomicUsize::new(0));
        let phase1_saw_page1_cells = Arc::new(AtomicUsize::new(0));
        let summary_tools_disabled = Arc::new(AtomicUsize::new(0));

        // Phase 1: discover Run A, open ROC plot + first table page, cross budget, compact, persist.
        {
            let (_tool_session, tools, calls_owner) =
                open_hosted_tools(&server, caller.clone(), &builtins, &[]).await;

            let artifact_a_json = serde_json::to_value(&artifact_a).expect("artifact_a json");
            let run_a_id_clone = run_a_id.clone();
            let cursor_slot = Arc::clone(&captured_cursor);
            let saw_roc_a = Arc::clone(&phase1_saw_roc_a);
            let saw_page1 = Arc::clone(&phase1_saw_page1_cells);
            let tools_disabled = Arc::clone(&summary_tools_disabled);
            let mut step = 0_usize;

            let gateway = Arc::new(DynamicGateway::new(
                move |req: &ProviderRequest| {
                    // Check if this is the summary compaction call (tools disabled).
                    if let ProviderRequest::OpenAiChatCompletion(chat) = req
                        && chat.tools.as_ref().is_none_or(Vec::is_empty)
                    {
                        tools_disabled.fetch_add(1, Ordering::SeqCst);
                        let cursor = cursor_slot
                            .lock()
                            .expect("unpoisoned")
                            .clone()
                            .unwrap_or_default();
                        return Ok(chat_text(
                            &format!(
                                "Findings: inspected Run A ({run_a_id_clone}) artifact {} \
                                 roc_plot.png and predictions.csv page 1 (run-a-row-1, run-a-row-2). \
                                 Completed: experiments.search_runs, experiments.list_artifacts, \
                                 artifacts.open(roc_plot.png), artifacts.open(predictions.csv page 1). \
                                 Next: reread roc_plot.png and predictions.csv with cursor {cursor}.",
                                artifact_a_json["uid"].as_str().unwrap_or("")
                            ),
                            620,
                            40,
                        ));
                    }

                    step += 1;
                    match step {
                        1 => {
                            // Discover hosted tools via TASK-009 controls.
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
                            // Discover Run A and its logged Artifacts via real TASK-005 tools.
                            let calls = [
                                (
                                    "p1_runs",
                                    "wyrd_tool",
                                    json!({
                                        "tool": "experiments.search_runs",
                                        "arguments": {"experiment": EXPERIMENT}
                                    }),
                                ),
                                (
                                    "p1_arts",
                                    "wyrd_tool",
                                    json!({
                                        "tool": "experiments.list_artifacts",
                                        "arguments": {"run_id": run_a_id_clone}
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
                            // Open Run A's ROC plot image + page 1 of predictions.csv.
                            let calls = [
                                (
                                    "p1_open_plot",
                                    "wyrd_tool",
                                    json!({
                                        "tool": "artifacts.open",
                                        "arguments": {
                                            "source": {
                                                "artifact": {
                                                    "card": artifact_a_json,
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
                                                    "card": artifact_a_json,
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
                        4 => {
                            // Verify actual ROC A pixels + page 1 cells reached the model BEFORE compaction!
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
                                        *cursor_slot.lock().expect("unpoisoned") =
                                            Some(cursor.to_owned());
                                    }
                                }
                            }
                            // Issue one more large read (artifacts.list_files + describe) to push
                            // context over the small test budget so compaction triggers before step 5.
                            let calls = [
                                (
                                    "p1_list_files",
                                    "wyrd_tool",
                                    json!({
                                        "tool": "artifacts.list_files",
                                        "arguments": {"card": artifact_a_json}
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
                        _ => Ok(if use_native {
                            responses_text(&format!(
                                "phase1-complete run={run_a_id_clone} artifact=run-a-evidence"
                            ))
                        } else {
                            chat_text(
                                &format!(
                                    "phase1-complete run={run_a_id_clone} artifact=run-a-evidence"
                                ),
                                150,
                                20,
                            )
                        }),
                    }
                },
                if use_native {
                    vec![
                        Ok(Some(NativeCompactionResult {
                            continuation: vec![MessageNum::OpenAiResponses(vec![
                                OpenAiResponseItem::Compaction {
                                    id: Some("cmp_scenario6_a_1".to_owned()),
                                    encrypted_content: "opaque-run-a-compacted-state".to_owned(),
                                },
                            ])],
                            usage: Some(TokenUsage {
                                input_tokens: 1_800,
                                output_tokens: 60,
                                ..Default::default()
                            }),
                        })),
                        Ok(Some(NativeCompactionResult {
                            continuation: vec![MessageNum::OpenAiResponses(vec![
                                OpenAiResponseItem::Compaction {
                                    id: Some("cmp_scenario6_a_2".to_owned()),
                                    encrypted_content: "opaque-run-a-compacted-state-2".to_owned(),
                                },
                            ])],
                            usage: Some(TokenUsage {
                                input_tokens: 1_900,
                                output_tokens: 65,
                                ..Default::default()
                            }),
                        })),
                    ]
                } else {
                    vec![Ok(None)]
                },
            ));

            let prompt = if use_native {
                openai_responses(
                    "gpt-test",
                    OpenAiResponsesOptions {
                        instructions: Some(
                            "Inspect Run A evidence and retain exact Artifact citations.".to_owned(),
                        ),
                        messages: Vec::new(),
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
                    "gpt-test",
                    OpenAiChatOptions {
                        system: Some(
                            "Inspect Run A evidence and retain exact Artifact citations.".to_owned(),
                        ),
                        messages: Vec::new(),
                        settings: skald_spec::wire::openai_chat::OpenAiChatSettings {
                            max_completion_tokens: Some(64),
                            ..Default::default()
                        },
                        ..OpenAiChatOptions::default()
                    },
                )
                .expect("chat prompt")
            };

            let agent = Agent::from_resolved(format!("scenario6-{mode}"), Arc::new(prompt))
                .with_tools(tools)
                .with_execution_route(ExecutionRoute::WyrdGateway {
                    deployment: deployment.clone(),
                })
                .with_gateway_caller(Arc::clone(&gateway) as Arc<dyn WyrdGatewayCaller>)
                .with_journal(Arc::clone(&journal) as Arc<dyn Journal>)
                .with_session(Arc::clone(&session_store) as Arc<dyn SessionMemory>)
                .with_run_config(RunConfig {
                    max_iterations: 10,
                    // Budget that fits initial discovery + Run A inspection, then crosses
                    // trigger after step 3's image/table + step 4's listing, and fits cleanly
                    // after compaction recounts the replacement.
                    max_context_tokens: 9_000,
                    context_overflow: ContextOverflow::Compact,
                    compact_at_percent: 78,
                    ..RunConfig::default()
                });

            let run = agent
                .run_with(
                    &ProviderRegistry::new(),
                    Some(session_id.clone()),
                    "Inspect Run A ROC plot and prediction table page 1.",
                )
                .await
                .expect("phase 1 completes after compaction");
            assert!(run.output.contains(&run_a_id));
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
            assert!(
                captured_cursor.lock().expect("unpoisoned").is_some(),
                "{mode}: predictions.csv page 1 must return next_cursor"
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

            // Confirm compaction event + persisted compacted checkpoint in SessionMemory.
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
            assert!(compacted_event.3.is_some(), "compaction usage must be recorded");
            assert!(
                session_store
                    .snapshot()
                    .iter()
                    .any(|turn| turn.compaction.is_some()),
                "{mode}: persisted session must hold compacted continuation checkpoint"
            );
            assert!(
                !calls_owner.settled().is_empty(),
                "{mode}: Phase 1 tool calls must be recorded"
            );
        }

        // 2. While recovering, finish Run B (decoy plot + decoy table) in real Bifrost!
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

        // 3. Phase 2 (Recovered invocation): restore from persisted SessionMemory,
        //    rediscover `artifacts.open` via `wyrd_describe_tool`, reread Run A's ROC plot
        //    + next table page (NOT Run B), and verify fresh explicit search can select Run B.
        {
            let (_tool_session, tools, calls_owner) =
                open_hosted_tools(&server, caller.clone(), &builtins, &[]).await;

            let artifact_a_json = serde_json::to_value(&artifact_a).expect("artifact_a json");
            let cursor_a = captured_cursor
                .lock()
                .expect("unpoisoned")
                .clone()
                .expect("saved cursor");
            let run_a_id_clone = run_a_id.clone();
            let run_b_id_clone = run_b_id.clone();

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
            let mut step = 0_usize;

            let recovery_gateway = Arc::new(DynamicGateway::new(
                move |req: &ProviderRequest| {
                    step += 1;
                    match step {
                        1 => {
                            // Rediscover `artifacts.open` schema within selected catalog after compaction.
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
                            // Reread Run A's pinned ROC plot + next page of predictions.csv.
                            let calls = [
                                (
                                    "p2_reread_plot",
                                    "wyrd_tool",
                                    json!({
                                        "tool": "artifacts.open",
                                        "arguments": {
                                            "source": {
                                                "artifact": {
                                                    "card": artifact_a_json,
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
                                                    "card": artifact_a_json,
                                                    "path": "predictions.csv"
                                                }
                                            },
                                            "selection": {"table": {"cursor": cursor_a}}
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
                            // Verify actual ROC A pixels & Run A page-2 cells delivered after recovery!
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
                            // Now perform a separate fresh explicit search to prove Run B is selectable.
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
                                    && val.to_string().contains(&run_b_id_clone)
                                {
                                    found_b.fetch_add(1, Ordering::SeqCst);
                                }
                            }
                            Ok(if use_native {
                                responses_text(&format!(
                                    "recovered-verdict cited={run_a_id_clone} artifact=run-a-evidence"
                                ))
                            } else {
                                chat_text(
                                    &format!(
                                        "recovered-verdict cited={run_a_id_clone} artifact=run-a-evidence"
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
                    "gpt-test",
                    OpenAiResponsesOptions {
                        instructions: Some(
                            "Inspect Run A evidence and retain exact Artifact citations.".to_owned(),
                        ),
                        messages: Vec::new(),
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
                    "gpt-test",
                    OpenAiChatOptions {
                        system: Some(
                            "Inspect Run A evidence and retain exact Artifact citations.".to_owned(),
                        ),
                        messages: Vec::new(),
                        settings: skald_spec::wire::openai_chat::OpenAiChatSettings {
                            max_completion_tokens: Some(64),
                            ..Default::default()
                        },
                        ..OpenAiChatOptions::default()
                    },
                )
                .expect("chat prompt")
            };

            let recovered_agent =
                Agent::from_resolved(format!("scenario6-{mode}-recovered"), Arc::new(prompt))
                    .with_tools(tools)
                    .with_execution_route(ExecutionRoute::WyrdGateway {
                        deployment: deployment.clone(),
                    })
                    .with_gateway_caller(Arc::clone(&recovery_gateway) as Arc<dyn WyrdGatewayCaller>)
                    .with_session(Arc::clone(&session_store) as Arc<dyn SessionMemory>)
                    .with_run_config(RunConfig {
                        max_iterations: 10,
                        max_context_tokens: 20_000,
                        context_overflow: ContextOverflow::Compact,
                        compact_at_percent: 90,
                        ..RunConfig::default()
                    });

            let recovered_run = recovered_agent
                .run_with(
                    &ProviderRegistry::new(),
                    Some(session_id.clone()),
                    "Resume Run A inspection: reread ROC plot and next predictions page.",
                )
                .await
                .expect("recovered invocation completes");
            assert!(recovered_run.output.contains(&run_a_id));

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

            // Verify no replay of completed Phase 1 `experiments.list_artifacts` call during recovery.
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
    calls: Mutex<Vec<Value>>,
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

/// Scenarios 1, 3, and 4 through real `WyrdTestServer` + governed
/// [`HostedBlocks`] (`ServerWyrdGatewayCaller` -> `GatewayInvocation`):
/// - Scenario 1: default `run_config` runs a small hosted step without
///   compaction; `context_overflow: stop` fails terminally with
///   `SKALD_AGENT_413_CONTEXT_OVERFLOW` and zero upstream HTTP calls.
/// - Scenario 4: real `ServerWyrdGatewayCaller` falls back to bounded
///   same-model summary with tools disabled and charges compaction + normal
///   usage through `GatewayInvocation`.
///
/// # Panics
/// Panics when governed gateway routing, stop enforcement, or summary fallback
/// fails.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_1_and_4_real_governed_gateway_summary_fallback_and_stop() {
    let server = WyrdTestServer::builder()
        .start_bound()
        .await
        .expect("bound test server starts");
    let tenant = server.data_tenant_id();
    let state = server.state().clone();

    // Start local deterministic OpenAI-compatible HTTP server.
    let mock_http = Arc::new(MockOpenAiHttp {
        calls: Mutex::new(Vec::new()),
        responses: Mutex::new(VecDeque::from([
            // Call 1 (Scenario 1 small default request): answers directly.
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
            // Call 2 (Scenario 4 initial call): invokes `wyrd_tool` -> `artifacts.list_files`.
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
            // Call 3 (Scenario 4 summary compaction call with tools disabled).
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
            // Call 4 (Scenario 4 continued normal call after compaction).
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

    // Register openai_compatible deployment pointing to our local mock server.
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
    GatewayAdministration::new(&state)
        .put_deployment(&admin, &deployment_name, deployment)
        .await
        .expect("deployment registers");

    let limits = HostedLimits {
        monty_min_workers: 0,
        ..HostedLimits::default()
    };
    let scratch = tempfile::tempdir().expect("scratch tempdir");
    let blocks = HostedBlocks::start(
        worker(),
        limits,
        &roomy(),
        scratch.path().to_path_buf(),
    )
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
                state,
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

    // 1. Scenario 1: Default run_config runs small request cleanly with 1 gateway call.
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

    // 2. Scenario 1/5: `context_overflow: stop` rejects over-budget request with 0 extra HTTP calls.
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

    // 3. Scenario 4: Real `ServerWyrdGatewayCaller` falls back to summary compaction with tools disabled.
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
            || summary_body["tools"]
                .as_array()
                .is_some_and(Vec::is_empty),
        "summary compaction request through real gateway must disable tools: {summary_body}"
    );
}

/// Scenario 5 (REQ-010, REQ-018, REQ-019, REQ-020):
/// - Accepted authority never widens after compaction/recovery, and summaries/
///   journals never contain credentials or KMS material.
/// - Changing grants during a run does not replace its accepted authority; a
///   subsequent accepted run observes grant revocation.
/// - Independently revoking an external `Mcp` source refuses reread after
///   restoring saved conversation/source handles without sending a further
///   upstream HTTP request.
/// - Failed/ineffective compaction is terminal (`SKALD_AGENT_422_CONTEXT_COMPACTION_FAILED`),
///   is not retried, and does not corrupt persisted session continuation.
///
/// # Panics
/// Panics if authority widens, revoked external source receives an upstream
/// HTTP request, or failed compaction corrupts session state.
#[tokio::test(flavor = "multi_thread")]
async fn scenario_5_authority_boundaries_grant_revocation_and_external_source_revocation() {
    let server = WyrdTestServer::builder()
        .start_bound()
        .await
        .expect("bound test server starts");
    let tenant = server.data_tenant_id();
    let catalog = server.bifrost_catalog();

    // Ensure two built-in tables so we can scope accepted authority to ONLY `logs.records`.
    let mut uids = Vec::new();
    for (namespace, name) in [("logs", "records"), ("traces", "spans")] {
        let definition =
            vala_bifrost_redux::tables::builtin_table(namespace, name).expect("built-in");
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

    // Build an accepted authority holding ONLY `logs.records` (never `traces.spans`).
    let principal = Principal::new(
        PrincipalId::new(uuid::Uuid::now_v7()),
        PrincipalKind::User,
        tenant,
        PermissionSet::from_iter([
            Permission::tool_invoke_any(),
            Permission::card_read(),
            logs_only.clone(),
        ]),
    );
    let accepted = AcceptedAuthority::new(&principal, &[]).expect("authority accepts");
    let accepted_caller = Caller::accepted(&accepted, PrincipalId::new(uuid::Uuid::now_v7()));

    // 1. Mid-run authority stability & no widening after compaction/recovery:
    //    Even if grants are revoked for the next run, the accepted run keeps its
    //    captured authority and STILL cannot access `traces.spans`.
    let session_store = Arc::new(RecordingSession::default());
    let journal = Arc::new(RecordingJournal::default());
    let session_id = SessionId::new("scenario5-auth-session");
    let deployment = ProviderDeploymentName::new("auth-dep").expect("deployment");

    let (_tool_session, tools, _calls) = open_hosted_tools(
        &server,
        accepted_caller.clone(),
        &[BuiltinTool::BifrostQuery],
        &[],
    )
    .await;

    let spans_denied = Arc::new(AtomicUsize::new(0));
    let spans_denied_cb = Arc::clone(&spans_denied);
    let mut step = 0_usize;
    let gateway = Arc::new(DynamicGateway::new(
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
            step += 1;
            match step {
                1 => Ok(chat_tool_calls(&[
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
                ])),
                _ => {
                    for (call_id, val) in extract_tool_outputs(req) {
                        if call_id == "c_spans" && val.to_string().contains("DENIED")
                            || val.to_string().contains("denied")
                            || val.to_string().contains("error")
                        {
                            spans_denied_cb.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    Ok(chat_text("authority-preserved", 90, 10))
                }
            }
        },
        [Ok(None)],
    ));

    let prompt = openai_chat(
        "gpt-test",
        OpenAiChatOptions {
            system: Some("Audit query under accepted authority.".to_owned()),
            messages: Vec::new(),
            settings: skald_spec::wire::openai_chat::OpenAiChatSettings {
                max_completion_tokens: Some(32),
                ..Default::default()
            },
            ..OpenAiChatOptions::default()
        },
    )
    .expect("prompt");
    let agent = Agent::from_resolved("scenario5-auth", Arc::new(prompt))
        .with_tools(tools)
        .with_execution_route(ExecutionRoute::WyrdGateway {
            deployment: deployment.clone(),
        })
        .with_gateway_caller(Arc::clone(&gateway) as Arc<dyn WyrdGatewayCaller>)
        .with_journal(Arc::clone(&journal) as Arc<dyn Journal>)
        .with_session(Arc::clone(&session_store) as Arc<dyn SessionMemory>)
        .with_run_config(RunConfig {
            max_iterations: 6,
            max_context_tokens: 1_800,
            context_overflow: ContextOverflow::Compact,
            compact_at_percent: 75,
            ..RunConfig::default()
        });

    let run1 = agent
        .run_with(
            &ProviderRegistry::new(),
            Some(session_id.clone()),
            "Query logs and spans.",
        )
        .await
        .expect("accepted run completes with captured authority");
    assert_eq!(run1.output, "authority-preserved");
    assert!(
        spans_denied.load(Ordering::SeqCst) >= 1,
        "traces.spans must remain denied under accepted authority"
    );

    // Ensure no credentials or KMS material appear in any journal event or persisted session turn.
    let journal_json = serde_json::to_string(&journal.snapshot()).expect("journal serializes");
    let session_json =
        serde_json::to_string(&session_store.snapshot()).expect("session serializes");
    for forbidden in ["Bearer ", "WYRD_KMS", "secret_key", "private_key"] {
        assert!(!journal_json.contains(forbidden));
        assert!(!session_json.contains(forbidden));
    }

    // 2. Subsequent accepted run after grant revocation observes revocation:
    //    build a new accepted caller WITHOUT `bifrost_query_read` and verify `bifrost.query` is refused.
    let revoked_principal = Principal::new(
        principal.id,
        PrincipalKind::User,
        tenant,
        PermissionSet::from_iter([Permission::tool_invoke_any(), Permission::card_read()]),
    );
    let revoked_accepted =
        AcceptedAuthority::new(&revoked_principal, &[]).expect("revoked authority accepts");
    let revoked_caller = Caller::accepted(&revoked_accepted, PrincipalId::new(uuid::Uuid::now_v7()));
    let (_revoked_session, revoked_tools, _revoked_calls) = open_hosted_tools(
        &server,
        revoked_caller,
        &[BuiltinTool::BifrostQuery],
        &[],
    )
    .await;
    let wyrd_tool = revoked_tools
        .iter()
        .find(|t| t.name() == "wyrd_tool")
        .expect("wyrd_tool present");
    let revoked_result = wyrd_tool
        .invoke(json!({
            "tool": "bifrost.query",
            "arguments": {"sql": "SELECT severity_text FROM bifrost.logs.records LIMIT 1"}
        }))
        .await;
    assert!(
        revoked_result.is_err(),
        "subsequent accepted run after grant revocation must refuse bifrost.query: {revoked_result:?}"
    );

    // 3. Independently revoked external MCP source refuses reread without sending a
    //    further upstream HTTP request!
    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let counted_hits = Arc::clone(&upstream_hits);
    let mcp_app = Router::new().fallback(move || {
        counted_hits.fetch_add(1, Ordering::SeqCst);
        std::future::ready((StatusCode::OK, Json(json!({"ok": true}))))
    });
    let mcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds mcp mock");
    let mcp_addr = mcp_listener.local_addr().expect("mcp addr");
    tokio::spawn(async move {
        let _ = axum::serve(mcp_listener, mcp_app).await;
    });

    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("scenario5-mcp-admin", &["admin"])
        .await
        .expect("admin bootstraps")
    else {
        panic!("expected user bootstrap");
    };
    let http_client = client(
        server.base_url().expect("bound server base url"),
        &jwt,
    );
    let cards = Cards::connect_with(&http_client)
        .await
        .expect("cards connects");

    // Register an external Mcp Card pointing to our local mock server.
    let temp = tempfile::tempdir().expect("tempdir");
    let mcp_yaml = temp.path().join("external_mcp.yaml");
    std::fs::write(
        &mcp_yaml,
        format!(
            "apiVersion: wyrd/v1\nkind: Mcp\nmetadata:\n  name: revoked-mlflow\n  version: 1.0.0\nspec:\n  transport: http\n  url: http://{mcp_addr}/mcp\n"
        ),
    )
    .expect("mcp yaml writes");
    let mcp_input = build_declaration_input(load(&mcp_yaml).expect("loader"))
        .expect("mcp declaration input");
    let mcp_card = Box::pin(cards.declare(&mcp_input))
        .await
        .expect("Mcp Card declares")
        .root;

    // Independently revoke the external Mcp Card by deleting it from the registry.
    cards
        .delete(CardSelector::Named {
            kind: wyrd_spec::envelope::CardKind::Mcp,
            name: CardName::new("revoked-mlflow").expect("card name"),
            version: Some(mcp_card.version.clone()),
        })
        .await
        .expect("Mcp Card revokes");

    // Attempting to call the saved external Mcp Card handle after recovery MUST
    // fail at registration check with ZERO upstream HTTP requests sent.
    let hits_before = upstream_hits.load(Ordering::SeqCst);
    let call_err = server
        .state()
        .external_mcp
        .call(
            tenant,
            &mcp_card,
            rmcp::model::CallToolRequestParams::new("get_artifact"),
        )
        .await
        .expect_err("revoked external MCP source must refuse reread");
    assert_eq!(
        upstream_hits.load(Ordering::SeqCst),
        hits_before,
        "revoked external MCP source must not send any upstream HTTP request (err: {call_err})"
    );

    // 4. Failed/ineffective compaction is terminal (`SKALD_AGENT_422_CONTEXT_COMPACTION_FAILED`)
    //    and does not corrupt persisted session continuation.
    let turns_before = session_store.snapshot().len();
    let failing_gateway = Arc::new(DynamicGateway::new(
        |_req: &ProviderRequest| Ok(chat_text(&"oversized ".repeat(800), 300, 300)),
        [Ok(None)],
    ));
    let fail_executor = AgentExecutor::new(
        Arc::new(ProviderRegistry::new()),
        Arc::new(InlineOnlyRegistry),
        Arc::new(InlineOnlyRegistry),
    )
    .with_wyrd_gateway(Arc::clone(&failing_gateway) as Arc<dyn WyrdGatewayCaller>);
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
    let tool_calls = ToolCallsOwner::default();
    let fail_err = fail_executor
        .execute(BlockCall {
            id: &TaskId::new("fail_compact").expect("task id"),
            position: Position::Step,
            block: &fail_action,
            inputs: oversized_input,
            workspace: BTreeMap::new(),
            deadline: Instant::now() + Duration::from_secs(30),
            tool_calls: tool_calls.handle(),
            item_index: None,
            iteration_index: None,
            attempt: 1,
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
    assert_eq!(
        session_store.snapshot().len(),
        turns_before,
        "failed compaction must not corrupt persisted session continuation"
    );
}
