//! Agent sessions: run configuration, compaction and recovered checkpoints.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use skald_agent::{CompactionMethod, Journal, JournalError, JournalEvent};
use skald_prompt::{
    OpenAiChatOptions, OpenAiResponsesOptions, ResponseFormat, openai_chat, openai_responses,
};
use skald_providers::{ProviderError, ProviderStream};
use skald_runtime::{Provider, ProviderRegistry};
use skald_spec::wire::common::TokenUsage;
use skald_spec::wire::openai_chat::{
    OpenAiChatChoice, OpenAiChatMessage, OpenAiChatResponse, OpenAiMessageContent, OpenAiToolCall,
    OpenAiToolFunctionCall, OpenAiUsage,
};
use skald_spec::wire::openai_responses::{
    OpenAiResponseContentPart, OpenAiResponseItem, OpenAiResponsesResponse,
};
use skald_spec::{
    MessageNum, NativeCompactionResult, ProviderName, ProviderRequest, ProviderResponse,
};
use skald_tool::{AgentTool, ToolError, ToolRegistry};
use tokio::time::Instant;
use vala_verify_agent::{AgentExecutor, AgentSession, AgentToolset, ToolLimits, ToolSession};
use vala_verify_eval::{BlockError, CallInput, CallValue};
use wyrd_spec::card::agent::{
    AgentRunConfigSpec, AgentSpec, BuiltinTool, ContextOverflow, ExecutionRoute,
};
use wyrd_spec::card::verifier::AgentCall;
use wyrd_spec::reference::InlineableRef;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::Producer;

use crate::support::{NoRegistry, openai_text_response, step, structured_prompt};

/// In-memory journal capturing shared Skald Agent events during hosted
/// [`AgentExecutor`] runs.
#[derive(Default)]
struct CapturingJournal {
    /// Captured journal events in append order.
    events: Mutex<Vec<JournalEvent>>,
}

impl CapturingJournal {
    /// Return a cloned snapshot of all recorded journal events.
    ///
    /// # Panics
    /// Panics if the mutex is poisoned.
    fn snapshot(&self) -> Vec<JournalEvent> {
        self.events.lock().expect("unpoisoned").clone()
    }
}

#[async_trait]
impl Journal for CapturingJournal {
    /// Append `event` to the in-memory log.
    ///
    /// # Errors
    /// Never fails.
    async fn append(&self, event: JournalEvent) -> Result<(), JournalError> {
        self.events.lock().expect("unpoisoned").push(event);
        Ok(())
    }
}

/// In-memory [`skald_agent::SessionMemory`] capturing session turns and
/// compaction checkpoints across hosted [`AgentExecutor`] invocations.
#[derive(Default)]
struct CapturingSession {
    /// Persisted turns keyed by session ID string.
    sessions: Mutex<BTreeMap<String, Vec<skald_agent::SessionTurn>>>,
}

impl CapturingSession {
    /// Return a snapshot of turns recorded for `session_id`.
    ///
    /// # Panics
    /// Panics if the mutex is poisoned.
    fn turns_for(&self, session_id: &str) -> Vec<skald_agent::SessionTurn> {
        self.sessions
            .lock()
            .expect("unpoisoned")
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }
}

/// It records any number of turns.
impl AgentSession for CapturingSession {}

#[async_trait]
impl skald_agent::SessionMemory for CapturingSession {
    /// Return up to `limit` most recent turns persisted for `session_id`.
    ///
    /// # Errors
    /// Never fails.
    async fn recent(
        &self,
        session_id: &skald_agent::SessionId,
        limit: usize,
    ) -> Result<Vec<skald_agent::SessionTurn>, skald_agent::SessionError> {
        let guard = self.sessions.lock().expect("unpoisoned");
        let Some(turns) = guard.get(session_id.as_str()) else {
            return Ok(Vec::new());
        };
        let start = turns.len().saturating_sub(limit);
        Ok(turns[start..].to_vec())
    }

    /// Persist `turn` under `session_id`.
    ///
    /// # Errors
    /// Never fails.
    async fn append(
        &self,
        session_id: &skald_agent::SessionId,
        turn: skald_agent::SessionTurn,
    ) -> Result<(), skald_agent::SessionError> {
        self.sessions
            .lock()
            .expect("unpoisoned")
            .entry(session_id.as_str().to_owned())
            .or_default()
            .push(turn);
        Ok(())
    }
}

/// Scripted [`Provider`] recording every normal and native compaction request
/// sent through [`AgentExecutor`].
struct CompactionProvider {
    /// Provider name reported to the registry.
    name: ProviderName,
    /// Queued scripted responses for normal model calls.
    calls: Mutex<VecDeque<Result<ProviderResponse, ProviderError>>>,
    /// Queued scripted responses for native compaction calls.
    compactions: Mutex<VecDeque<Result<Option<NativeCompactionResult>, ProviderError>>>,
    /// Recorded normal requests in dispatch order.
    seen_calls: Mutex<Vec<ProviderRequest>>,
    /// Recorded native compaction requests in dispatch order.
    seen_compactions: Mutex<Vec<ProviderRequest>>,
}

impl CompactionProvider {
    /// Create a scripted provider with queued `calls` and `compactions`.
    fn new(
        calls: impl IntoIterator<Item = Result<ProviderResponse, ProviderError>>,
        compactions: impl IntoIterator<Item = Result<Option<NativeCompactionResult>, ProviderError>>,
    ) -> Self {
        Self {
            name: ProviderName::OpenAi,
            calls: Mutex::new(calls.into_iter().collect()),
            compactions: Mutex::new(compactions.into_iter().collect()),
            seen_calls: Mutex::new(Vec::new()),
            seen_compactions: Mutex::new(Vec::new()),
        }
    }

    /// Return all recorded normal model requests.
    ///
    /// # Panics
    /// Panics if the mutex is poisoned.
    fn seen_calls(&self) -> Vec<ProviderRequest> {
        self.seen_calls.lock().expect("unpoisoned").clone()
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
impl Provider for CompactionProvider {
    /// Record `request` and pop the next scripted normal response.
    ///
    /// # Errors
    /// Returns the scripted [`ProviderError`] when queued.
    async fn send(&self, request: &ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        self.seen_calls
            .lock()
            .expect("unpoisoned")
            .push(request.clone());
        self.calls
            .lock()
            .expect("unpoisoned")
            .pop_front()
            .expect("scripted provider call")
    }

    /// Refuse streaming; not exercised by compaction fixtures.
    ///
    /// # Errors
    /// Always returns [`ProviderError::bad_request`].
    async fn stream(&self, _request: &ProviderRequest) -> Result<ProviderStream, ProviderError> {
        Err(ProviderError::bad_request(
            "test",
            "streaming not used in compaction fixture",
        ))
    }

    /// Return the configured provider name.
    fn name(&self) -> ProviderName {
        self.name.clone()
    }

    /// Record `request` and pop the next scripted native compaction result.
    ///
    /// # Errors
    /// Returns the scripted [`ProviderError`] when queued.
    async fn compact(
        &self,
        request: &ProviderRequest,
    ) -> Result<Option<NativeCompactionResult>, ProviderError> {
        self.seen_compactions
            .lock()
            .expect("unpoisoned")
            .push(request.clone());
        self.compactions
            .lock()
            .expect("unpoisoned")
            .pop_front()
            .unwrap_or(Ok(None))
    }
}

/// A `fs.read` double returning a large deterministic payload so the hosted
/// tool loop crosses a small test `max_context_tokens` budget.
struct LargeRead {
    /// Payload text returned on every invocation.
    payload: String,
}

#[async_trait]
impl AgentTool for LargeRead {
    /// Return the built-in `fs.read` tool name.
    fn name(&self) -> &str {
        BuiltinTool::FsRead.as_str()
    }

    /// Return a short tool description.
    fn description(&self) -> &'static str {
        "read a workspace file"
    }

    /// Return a permissive object input schema.
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Return a permissive object output schema.
    fn output_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Return the configured large payload attributed to `art-run-a`.
    ///
    /// # Errors
    /// Never fails.
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        Ok(json!({
            "artifact_id": "art-run-a",
            "text": self.payload,
        }))
    }
}

/// Static toolset serving [`LargeRead`] through the hosted discovery controls.
struct LargeReadToolset {
    /// Payload text passed to [`LargeRead`].
    payload: String,
}

#[async_trait]
impl AgentToolset for LargeReadToolset {
    /// Open a tool session exposing [`LargeRead`].
    ///
    /// # Errors
    /// Never fails.
    async fn open(
        &self,
        _id: &TaskId,
        _workspace: &BTreeMap<String, CallInput>,
        _deadline: Instant,
        _tools: &[BuiltinTool],
        _sources: &[wyrd_spec::card::agent::McpSelection],
        _producer: Option<&Producer>,
    ) -> Result<ToolSession, BlockError> {
        let registry = ToolRegistry::new();
        registry
            .register(Arc::new(LargeRead {
                payload: self.payload.clone(),
            }))
            .expect("one tool registers");
        Ok(ToolSession::new(
            registry,
            ToolLimits {
                max_result_bytes: 64 * 1024,
                max_argument_bytes: 4096,
                max_calls: 16,
            },
            Box::new(()),
        ))
    }
}

/// Hosted [`AgentExecutor`] forwards `run_config` unchanged: default settings
/// run a small request without compaction, while `context_overflow: stop`
/// rejects an over-budget request as a terminal `SKALD_AGENT_413_CONTEXT_OVERFLOW`
/// failure without making any model or summary call.
///
/// # Panics
/// Panics when defaults compact unnecessarily, or when `stop` retries or calls
/// the provider.
#[tokio::test]
async fn hosted_agent_executor_applies_run_config_and_fails_on_stop_without_summary() {
    let route = ExecutionRoute::Native {};

    // 1. Default run_config (300_000 / compact / 90%) runs a small request with no compaction.
    let provider = Arc::new(CompactionProvider::new(
        [Ok(openai_text_response(r#"{"passed": true}"#))],
        [],
    ));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::clone(&provider) as Arc<dyn Provider>);
    let journal = Arc::new(CapturingJournal::default());
    let executor = AgentExecutor::new(
        Arc::new(registry),
        Arc::new(NoRegistry),
        Arc::new(NoRegistry),
    )
    .with_journal(Arc::clone(&journal) as Arc<dyn Journal>);
    let call = AgentCall {
        agent: InlineableRef::Inline(Box::new(AgentSpec {
            prompt: InlineableRef::Inline(Box::new(structured_prompt().into_native())),
            execution_route: route.clone(),
            tool_names: Vec::new(),
            tool_sources: Vec::new(),
            run_config: AgentRunConfigSpec::default(),
            verified_by: Vec::new(),
        })),
        inputs: BTreeMap::new(),
        workspace: BTreeMap::new(),
    };
    let inputs = BTreeMap::from([(
        "response".to_owned(),
        CallInput {
            value: CallValue::Json(json!("ok").into()),
            sources: BTreeSet::new(),
        },
    )]);
    let output = step(&executor, &call, inputs.clone())
        .await
        .expect("default run_config admits small request");
    assert_eq!(output.output, json!({"passed": true}));
    assert!(provider.seen_compactions().is_empty());
    let events = journal.snapshot();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, JournalEvent::ContextAccounted { .. })),
        "preflight accounting event must be recorded"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, JournalEvent::ContextCompacted { .. })),
        "small request must not trigger unnecessary compaction"
    );

    // 2. Overridden tiny budget with `context_overflow: stop` fails explicitly without any call.
    let stop_provider = Arc::new(CompactionProvider::new([], []));
    let mut stop_registry = ProviderRegistry::new();
    stop_registry.register(Arc::clone(&stop_provider) as Arc<dyn Provider>);
    let stop_executor = AgentExecutor::new(
        Arc::new(stop_registry),
        Arc::new(NoRegistry),
        Arc::new(NoRegistry),
    );
    let stop_prompt = openai_chat(
        "gpt-test",
        OpenAiChatOptions {
            messages: vec!["Judge: {{response}}".to_owned()],
            output: Some(
                ResponseFormat::json_schema(
                    "judge_result",
                    json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["passed"],
                        "properties": { "passed": { "type": "boolean" } }
                    }),
                )
                .expect("schema"),
            ),
            settings: skald_spec::wire::openai_chat::OpenAiChatSettings {
                max_completion_tokens: Some(16),
                ..Default::default()
            },
            ..OpenAiChatOptions::default()
        },
    )
    .expect("stop prompt");
    let stop_call = AgentCall {
        agent: InlineableRef::Inline(Box::new(AgentSpec {
            prompt: InlineableRef::Inline(Box::new(stop_prompt.into_native())),
            execution_route: route,
            tool_names: Vec::new(),
            tool_sources: Vec::new(),
            run_config: AgentRunConfigSpec {
                max_context_tokens: Some(80),
                context_overflow: Some(ContextOverflow::Stop),
                compact_at_percent: Some(90),
                ..AgentRunConfigSpec::default()
            },
            verified_by: Vec::new(),
        })),
        inputs: BTreeMap::new(),
        workspace: BTreeMap::new(),
    };
    let big_inputs = BTreeMap::from([(
        "response".to_owned(),
        CallInput {
            value: CallValue::Json(json!("word ".repeat(120)).into()),
            sources: BTreeSet::new(),
        },
    )]);
    let error = step(&stop_executor, &stop_call, big_inputs)
        .await
        .expect_err("stop policy must reject over-budget request");
    assert!(!error.is_retryable(), "context overflow is terminal");
    match error {
        BlockError::Terminal { reason } => {
            assert!(
                reason.starts_with("SKALD_AGENT_413_CONTEXT_OVERFLOW"),
                "expected SKALD_AGENT_413_CONTEXT_OVERFLOW, got {reason}"
            );
        }
        other => panic!("expected Terminal, got {other:?}"),
    }
    assert!(
        stop_provider.seen_calls().is_empty(),
        "stop must make no normal or summary call"
    );
    assert!(
        stop_provider.seen_compactions().is_empty(),
        "stop must make no native compaction call"
    );
}

/// Hosted [`AgentExecutor`] on a native-capable route compacts via
/// [`Provider::compact`], replays the returned opaque native item,
/// and records before/after accounting and actual compaction usage in the
/// shared journal.
///
/// # Panics
/// Panics when native compaction is skipped, opaque state is not replayed, or
/// journal events omit before/after accounting or compaction usage.
#[tokio::test]
async fn hosted_agent_executor_compacts_natively_and_journals_events() {
    let prompt = openai_responses(
        "gpt-test",
        OpenAiResponsesOptions {
            instructions: Some("Inspect evidence and return final status.".to_owned()),
            messages: vec!["Inspect {{task}}".to_owned()],
            settings: skald_spec::wire::openai_responses::OpenAiResponsesSettings {
                max_output_tokens: Some(64),
                ..Default::default()
            },
            ..OpenAiResponsesOptions::default()
        },
    )
    .expect("responses prompt");

    let first_tool_call = ProviderResponse::OpenAiResponses(OpenAiResponsesResponse {
        id: "resp_1".to_owned(),
        object: "response".to_owned(),
        model: "gpt-test".to_owned(),
        status: "completed".to_owned(),
        created_at: 0,
        output: vec![OpenAiResponseItem::FunctionCall {
            call_id: "call_read_1".to_owned(),
            name: "wyrd_tool".to_owned(),
            namespace: None,
            arguments: json!({"tool": "fs.read", "arguments": {}}).to_string(),
        }],
        usage: None,
        previous_response_id: None,
    });
    let native_compaction = NativeCompactionResult {
        continuation: vec![MessageNum::OpenAiResponses(vec![
            OpenAiResponseItem::Compaction {
                id: Some("cmp_hosted_1".to_owned()),
                encrypted_content: "opaque-hosted-compaction-blob".to_owned(),
            },
        ])],
        usage: Some(TokenUsage {
            input_tokens: 900,
            output_tokens: 45,
            ..Default::default()
        }),
    };
    let final_answer = ProviderResponse::OpenAiResponses(OpenAiResponsesResponse {
        id: "resp_2".to_owned(),
        object: "response".to_owned(),
        model: "gpt-test".to_owned(),
        status: "completed".to_owned(),
        created_at: 0,
        output: vec![OpenAiResponseItem::Message {
            role: "assistant".to_owned(),
            content: vec![OpenAiResponseContentPart::OutputText {
                text: "inspected art-run-a".to_owned(),
            }],
        }],
        usage: None,
        previous_response_id: None,
    });

    let provider = Arc::new(CompactionProvider::new(
        [Ok(first_tool_call), Ok(final_answer)],
        [Ok(Some(native_compaction))],
    ));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::clone(&provider) as Arc<dyn Provider>);
    let journal = Arc::new(CapturingJournal::default());
    let executor = AgentExecutor::new(
        Arc::new(registry),
        Arc::new(NoRegistry),
        Arc::new(NoRegistry),
    )
    .with_toolset(Arc::new(LargeReadToolset {
        payload: "evidence-token ".repeat(350),
    }))
    .with_journal(Arc::clone(&journal) as Arc<dyn Journal>);

    let call = AgentCall {
        agent: InlineableRef::Inline(Box::new(AgentSpec {
            prompt: InlineableRef::Inline(Box::new(prompt.into_native())),
            execution_route: ExecutionRoute::Native {},
            tool_names: vec![BuiltinTool::FsRead.as_str().to_owned()],
            tool_sources: Vec::new(),
            run_config: AgentRunConfigSpec {
                max_context_tokens: Some(3_000),
                context_overflow: Some(ContextOverflow::Compact),
                compact_at_percent: Some(50),
                ..AgentRunConfigSpec::default()
            },
            verified_by: Vec::new(),
        })),
        inputs: BTreeMap::new(),
        workspace: BTreeMap::new(),
    };
    let inputs = BTreeMap::from([(
        "task".to_owned(),
        CallInput {
            value: CallValue::Json(json!("Run A plot and table").into()),
            sources: BTreeSet::new(),
        },
    )]);

    let output = step(&executor, &call, inputs)
        .await
        .expect("hosted native compaction succeeds");
    assert_eq!(output.output, json!("inspected art-run-a"));
    assert_eq!(
        provider.seen_compactions().len(),
        1,
        "native compaction must run once"
    );

    let seen_calls = provider.seen_calls();
    assert_eq!(
        seen_calls.len(),
        2,
        "two normal model calls (no summary fallback)"
    );
    let ProviderRequest::OpenAiResponses(second_req) = &seen_calls[1] else {
        panic!("expected OpenAiResponses second request");
    };
    let has_opaque = matches!(
        &second_req.input,
        skald_spec::wire::openai_responses::OpenAiResponsesInput::Items(items)
            if items.iter().any(|item| matches!(
                item,
                OpenAiResponseItem::Compaction { encrypted_content, .. }
                    if encrypted_content == "opaque-hosted-compaction-blob"
            ))
    );
    assert!(
        has_opaque,
        "second normal request must replay opaque native compaction state"
    );

    let compacted = journal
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
    assert_eq!(compacted.0, CompactionMethod::Native);
    assert!(compacted.2.total_tokens() < compacted.1.total_tokens());
    let usage = compacted.3.expect("compaction usage recorded");
    assert_eq!(usage.input_tokens + usage.output_tokens, 945);
}

/// Hosted [`AgentExecutor`] on a route without native compaction falls back
/// to bounded same-model summarization with tools disabled, recounts the
/// replacement, and continues to completion.
///
/// # Panics
/// Panics when summary fallback does not disable tools or fails to record
/// `CompactionMethod::Summary`.
#[tokio::test]
async fn hosted_agent_executor_falls_back_to_summary_compaction_with_tools_disabled() {
    let prompt = openai_chat(
        "gpt-test",
        OpenAiChatOptions {
            messages: vec!["Inspect {{task}}".to_owned()],
            settings: skald_spec::wire::openai_chat::OpenAiChatSettings {
                max_completion_tokens: Some(64),
                ..Default::default()
            },
            ..OpenAiChatOptions::default()
        },
    )
    .expect("chat prompt");

    let first_tool_call = ProviderResponse::OpenAiChatCompletion(OpenAiChatResponse {
        id: "resp_1".to_owned(),
        object: "chat.completion".to_owned(),
        created: 0,
        model: "gpt-test".to_owned(),
        choices: vec![OpenAiChatChoice {
            index: 0,
            message: OpenAiChatMessage {
                role: "assistant".to_owned(),
                content: None,
                tool_calls: Some(vec![OpenAiToolCall {
                    id: "call_read_1".to_owned(),
                    kind: "function".to_owned(),
                    function: OpenAiToolFunctionCall {
                        name: "wyrd_tool".to_owned(),
                        arguments: json!({"tool": "fs.read", "arguments": {}}).to_string(),
                    },
                }]),
                ..Default::default()
            },
            finish_reason: Some("tool_calls".to_owned()),
            logprobs: None,
        }],
        usage: None,
        system_fingerprint: None,
        service_tier: None,
    });
    let summary_response = ProviderResponse::OpenAiChatCompletion(OpenAiChatResponse {
        id: "resp_summary".to_owned(),
        object: "chat.completion".to_owned(),
        created: 0,
        model: "gpt-test".to_owned(),
        choices: vec![OpenAiChatChoice {
            index: 0,
            message: OpenAiChatMessage {
                role: "assistant".to_owned(),
                content: Some(OpenAiMessageContent::Text(
                    "Findings: inspected art-run-a. Completed: fs.read. Next: finalize.".to_owned(),
                )),
                ..Default::default()
            },
            finish_reason: Some("stop".to_owned()),
            logprobs: None,
        }],
        usage: Some(OpenAiUsage {
            prompt_tokens: 720,
            completion_tokens: 28,
            total_tokens: 748,
            ..Default::default()
        }),
        system_fingerprint: None,
        service_tier: None,
    });
    let final_answer = openai_text_response("summary-continued art-run-a");

    let provider = Arc::new(CompactionProvider::new(
        [Ok(first_tool_call), Ok(summary_response), Ok(final_answer)],
        [Ok(None)],
    ));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::clone(&provider) as Arc<dyn Provider>);
    let journal = Arc::new(CapturingJournal::default());
    let executor = AgentExecutor::new(
        Arc::new(registry),
        Arc::new(NoRegistry),
        Arc::new(NoRegistry),
    )
    .with_toolset(Arc::new(LargeReadToolset {
        payload: "evidence-token ".repeat(350),
    }))
    .with_journal(Arc::clone(&journal) as Arc<dyn Journal>);

    let call = AgentCall {
        agent: InlineableRef::Inline(Box::new(AgentSpec {
            prompt: InlineableRef::Inline(Box::new(prompt.into_native())),
            execution_route: ExecutionRoute::Native {},
            tool_names: vec![BuiltinTool::FsRead.as_str().to_owned()],
            tool_sources: Vec::new(),
            run_config: AgentRunConfigSpec {
                max_context_tokens: Some(3_000),
                context_overflow: Some(ContextOverflow::Compact),
                compact_at_percent: Some(50),
                ..AgentRunConfigSpec::default()
            },
            verified_by: Vec::new(),
        })),
        inputs: BTreeMap::new(),
        workspace: BTreeMap::new(),
    };
    let inputs = BTreeMap::from([(
        "task".to_owned(),
        CallInput {
            value: CallValue::Json(json!("Run A evidence").into()),
            sources: BTreeSet::new(),
        },
    )]);

    let output = step(&executor, &call, inputs)
        .await
        .expect("hosted summary fallback succeeds");
    assert_eq!(output.output, json!("summary-continued art-run-a"));

    let seen_calls = provider.seen_calls();
    assert_eq!(
        seen_calls.len(),
        3,
        "initial call + summary call + continued call"
    );
    let ProviderRequest::OpenAiChatCompletion(summary_req) = &seen_calls[1] else {
        panic!("expected OpenAiChatCompletion summary request");
    };
    assert!(
        summary_req.tools.as_ref().is_none_or(Vec::is_empty),
        "tools must be disabled during summary compaction call"
    );

    let compacted = journal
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
    assert_eq!(compacted.0, CompactionMethod::Summary);
    assert!(compacted.2.total_tokens() < compacted.1.total_tokens());
    let usage = compacted.3.expect("compaction usage recorded");
    assert_eq!(usage.input_tokens + usage.output_tokens, 748);
}

/// Hosted [`AgentExecutor`] with session persistence records native compaction
/// checkpoints under the block's deterministic [`skald_agent::SessionId`] and
/// replays the persisted continuation on a subsequent recovered invocation
/// without replaying completed tool calls.
///
/// # Panics
/// Panics when the first run fails to persist a compaction checkpoint or when
/// the recovered run fails to replay the opaque compaction item.
#[tokio::test]
async fn hosted_agent_executor_persists_and_recovers_session_checkpoint() {
    let prompt = openai_responses(
        "gpt-test",
        OpenAiResponsesOptions {
            instructions: Some("Inspect evidence and return final status.".to_owned()),
            messages: vec!["Inspect {{task}}".to_owned()],
            settings: skald_spec::wire::openai_responses::OpenAiResponsesSettings {
                max_output_tokens: Some(64),
                ..Default::default()
            },
            ..OpenAiResponsesOptions::default()
        },
    )
    .expect("responses prompt");

    let session = Arc::new(CapturingSession::default());
    let first_tool_call = ProviderResponse::OpenAiResponses(OpenAiResponsesResponse {
        id: "resp_1".to_owned(),
        object: "response".to_owned(),
        model: "gpt-test".to_owned(),
        status: "completed".to_owned(),
        created_at: 0,
        output: vec![OpenAiResponseItem::FunctionCall {
            call_id: "call_read_1".to_owned(),
            name: "wyrd_tool".to_owned(),
            namespace: None,
            arguments: json!({"tool": "fs.read", "arguments": {}}).to_string(),
        }],
        usage: None,
        previous_response_id: None,
    });
    let native_compaction = NativeCompactionResult {
        continuation: vec![MessageNum::OpenAiResponses(vec![
            OpenAiResponseItem::Compaction {
                id: Some("cmp_persisted_1".to_owned()),
                encrypted_content: "opaque-persisted-continuation".to_owned(),
            },
        ])],
        usage: Some(TokenUsage {
            input_tokens: 900,
            output_tokens: 45,
            ..Default::default()
        }),
    };
    let phase1_answer = ProviderResponse::OpenAiResponses(OpenAiResponsesResponse {
        id: "resp_2".to_owned(),
        object: "response".to_owned(),
        model: "gpt-test".to_owned(),
        status: "completed".to_owned(),
        created_at: 0,
        output: vec![OpenAiResponseItem::Message {
            role: "assistant".to_owned(),
            content: vec![OpenAiResponseContentPart::OutputText {
                text: "phase1-done".to_owned(),
            }],
        }],
        usage: None,
        previous_response_id: None,
    });

    let provider1 = Arc::new(CompactionProvider::new(
        [Ok(first_tool_call), Ok(phase1_answer)],
        [Ok(Some(native_compaction))],
    ));
    let mut registry1 = ProviderRegistry::new();
    registry1.register(Arc::clone(&provider1) as Arc<dyn Provider>);
    let executor1 = AgentExecutor::new(
        Arc::new(registry1),
        Arc::new(NoRegistry),
        Arc::new(NoRegistry),
    )
    .with_toolset(Arc::new(LargeReadToolset {
        payload: "evidence-token ".repeat(1_200),
    }))
    .with_session(Arc::clone(&session) as Arc<dyn AgentSession>, "exec-42");

    let call = AgentCall {
        agent: InlineableRef::Inline(Box::new(AgentSpec {
            prompt: InlineableRef::Inline(Box::new(prompt.into_native())),
            execution_route: ExecutionRoute::Native {},
            tool_names: vec![BuiltinTool::FsRead.as_str().to_owned()],
            tool_sources: Vec::new(),
            run_config: AgentRunConfigSpec {
                max_context_tokens: Some(2_200),
                context_overflow: Some(ContextOverflow::Compact),
                compact_at_percent: Some(85),
                ..AgentRunConfigSpec::default()
            },
            verified_by: Vec::new(),
        })),
        inputs: BTreeMap::new(),
        workspace: BTreeMap::new(),
    };
    let inputs = BTreeMap::from([(
        "task".to_owned(),
        CallInput {
            value: CallValue::Json(json!("Run A plot and table").into()),
            sources: BTreeSet::new(),
        },
    )]);

    let out1 = step(&executor1, &call, inputs.clone())
        .await
        .expect("phase 1 succeeds and persists checkpoint");
    assert_eq!(out1.output, json!("phase1-done"));
    let persisted = session.turns_for("exec-42:step:summarize:-:-");
    assert!(
        persisted.iter().any(|turn| turn.compaction.is_some()),
        "AgentExecutor must persist compaction checkpoint under block session id"
    );

    // Phase 2: fresh executor sharing the same session store and scope resumes
    // from the persisted compaction checkpoint.
    let phase2_answer = ProviderResponse::OpenAiResponses(OpenAiResponsesResponse {
        id: "resp_3".to_owned(),
        object: "response".to_owned(),
        model: "gpt-test".to_owned(),
        status: "completed".to_owned(),
        created_at: 0,
        output: vec![OpenAiResponseItem::Message {
            role: "assistant".to_owned(),
            content: vec![OpenAiResponseContentPart::OutputText {
                text: "phase2-recovered".to_owned(),
            }],
        }],
        usage: None,
        previous_response_id: None,
    });
    let provider2 = Arc::new(CompactionProvider::new([Ok(phase2_answer)], []));
    let mut registry2 = ProviderRegistry::new();
    registry2.register(Arc::clone(&provider2) as Arc<dyn Provider>);
    let executor2 = AgentExecutor::new(
        Arc::new(registry2),
        Arc::new(NoRegistry),
        Arc::new(NoRegistry),
    )
    .with_toolset(Arc::new(LargeReadToolset {
        payload: "unused".to_owned(),
    }))
    .with_session(Arc::clone(&session) as Arc<dyn AgentSession>, "exec-42");

    let out2 = step(&executor2, &call, inputs)
        .await
        .expect("phase 2 recovers from persisted session checkpoint");
    assert_eq!(out2.output, json!("phase2-recovered"));
    let seen2 = provider2.seen_calls();
    assert_eq!(seen2.len(), 1);
    let ProviderRequest::OpenAiResponses(req2) = &seen2[0] else {
        panic!("expected OpenAiResponses request on recovery");
    };
    let replayed = matches!(
        &req2.input,
        skald_spec::wire::openai_responses::OpenAiResponsesInput::Items(items)
            if items.iter().any(|item| matches!(
                item,
                OpenAiResponseItem::Compaction { encrypted_content, .. }
                    if encrypted_content == "opaque-persisted-continuation"
            ))
    );
    assert!(
        replayed,
        "recovered AgentExecutor invocation must replay persisted compaction checkpoint"
    );
}
