//! Fixtures shared by the Agent integration cases.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use skald_prompt::{OpenAiChatOptions, Prompt, ResponseFormat, openai_chat};
use skald_providers::{ProviderError, ProviderStream};
use skald_runtime::{MockProvider, Provider, ProviderRegistry};
use skald_spec::wire::openai_chat::{
    OpenAiChatChoice, OpenAiChatMessage, OpenAiChatResponse, OpenAiMessageContent, OpenAiToolCall,
    OpenAiToolFunctionCall,
};
use skald_spec::{MediaRef, ProviderName, ProviderRequest, ProviderResponse};
use skald_tool::{AgentTool, ToolError, ToolRegistry};
use tokio::time::Instant;
use vala_verify_agent::{
    AgentCardResolver, AgentExecutor, AgentToolset, EvidenceMedia, PromptCardResolver, ToolLimits,
    ToolSession,
};
use vala_verify_eval::{
    ActionExecutor, ActionOutput, BlockCall, BlockError, CallInput, CallValue, CheckExecutor,
    CheckOutput, EngineError, EvidenceReader, Position, Retained, ToolCallsOwner,
};
use wyrd_spec::card::agent::{AgentRunConfigSpec, AgentSpec, BuiltinTool, ExecutionRoute};
use wyrd_spec::card::verifier::{Action, AgentCall, Check};
use wyrd_spec::ids::SlotName;
use wyrd_spec::reference::{CardRef, InlineableRef};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{
    Citation, ExecutedOutcome, InputDeclaration, Locator, Producer,
};

/// Build the [`TaskId`] used for a requirement or step in these fixtures.
///
/// # Panics
/// Panics when `value` fails [`TaskId`] validation, which means the static
/// test literal itself is wrong.
pub(crate) fn tid(value: &str) -> TaskId {
    TaskId::new(value).expect("static task id is valid")
}

/// A structured judge prompt returning `{"passed": bool}`.
///
/// Builds an OpenAI chat Prompt whose response format is a strict JSON
/// schema requiring one boolean `passed` field, so Agent checks receive a
/// structured verdict from the mocked provider.
///
/// # Panics
/// Panics when the static JSON schema is rejected as a response format or
/// the static prompt fails construction.
pub(crate) fn structured_prompt() -> Prompt {
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["passed"],
        "properties": { "passed": { "type": "boolean" } }
    });
    openai_chat(
        "gpt-test",
        OpenAiChatOptions {
            messages: vec!["Judge: {{response}}".to_owned()],
            output: Some(ResponseFormat::json_schema("judge_result", schema).expect("schema")),
            ..OpenAiChatOptions::default()
        },
    )
    .expect("static prompt is valid")
}

/// One mocked OpenAI chat completion answering `text`.
pub(crate) fn openai_text_response(text: &str) -> ProviderResponse {
    ProviderResponse::OpenAiChatCompletion(OpenAiChatResponse {
        id: "resp_1".to_owned(),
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
        usage: None,
        system_fingerprint: None,
        service_tier: None,
    })
}

/// Refuses every registry lookup; the tests author Agents inline.
pub(crate) struct NoRegistry;

#[async_trait]
impl AgentCardResolver for NoRegistry {
    /// Always refuses.
    ///
    /// # Errors
    /// Always [`BlockError::Terminal`].
    async fn resolve(&self, _agent_ref: &CardRef) -> Result<AgentSpec, BlockError> {
        Err(BlockError::Terminal {
            reason: "no registry".to_owned(),
        })
    }
}

#[async_trait]
impl PromptCardResolver for NoRegistry {
    /// Always refuses.
    ///
    /// # Errors
    /// Always [`BlockError::Terminal`].
    async fn resolve(&self, _prompt_ref: &CardRef) -> Result<Prompt, BlockError> {
        Err(BlockError::Terminal {
            reason: "no registry".to_owned(),
        })
    }
}

/// A `fs.read` double answering every call with fixed text.
pub(crate) struct FixedRead;

#[async_trait]
impl AgentTool for FixedRead {
    /// The built-in wire name.
    fn name(&self) -> &str {
        BuiltinTool::FsRead.as_str()
    }

    /// A fixed description.
    fn description(&self) -> &'static str {
        "read a workspace file"
    }

    /// Any object.
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Any object.
    fn output_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Return fixed file text.
    ///
    /// # Errors
    /// Never fails.
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        Ok(json!({"text": "revenue is 42"}))
    }
}

/// Session limits small enough to reach in a test.
pub(crate) const fn limits() -> ToolLimits {
    ToolLimits {
        max_result_bytes: 1024,
        max_argument_bytes: 1024,
        max_calls: 16,
    }
}

/// A toolset binding [`FixedRead`] for any call.
pub(crate) struct FixedToolset;

#[async_trait]
impl AgentToolset for FixedToolset {
    /// Open a session holding only [`FixedRead`].
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the empty registry refuses its one tool.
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
            .register(Arc::new(FixedRead))
            .expect("one tool registers");
        Ok(ToolSession::new(registry, limits(), Box::new(())))
    }
}

/// An OpenAI text Prompt over `{{document}}`.
///
/// # Panics
/// Panics when the static Prompt is invalid.
pub(crate) fn text_prompt() -> Prompt {
    openai_chat(
        "gpt-4o",
        OpenAiChatOptions {
            messages: vec!["Summarize: {{document}}".to_owned()],
            ..OpenAiChatOptions::default()
        },
    )
    .expect("static prompt is valid")
}

/// An OpenAI Prompt over `{{response}}` answering with any JSON object.
///
/// # Panics
/// Panics when the static Prompt or schema is invalid.
pub(crate) fn verdict_prompt() -> Prompt {
    openai_chat(
        "gpt-test",
        OpenAiChatOptions {
            messages: vec!["Judge: {{response}}".to_owned()],
            output: Some(
                ResponseFormat::json_schema("verdict", json!({"type": "object"})).expect("schema"),
            ),
            ..OpenAiChatOptions::default()
        },
    )
    .expect("static prompt is valid")
}

/// An inline native-route Agent over `prompt` declaring `tools`.
pub(crate) fn agent(prompt: Prompt, tools: &[&str]) -> AgentCall {
    AgentCall {
        agent: InlineableRef::Inline(Box::new(AgentSpec {
            prompt: InlineableRef::Inline(Box::new(prompt.into_native())),
            execution_route: ExecutionRoute::Native {},
            tool_names: tools.iter().map(|&name| name.to_owned()).collect(),
            tool_sources: Vec::new(),
            run_config: AgentRunConfigSpec::default(),
            verified_by: Vec::new(),
        })),
        inputs: BTreeMap::new(),
        workspace: BTreeMap::new(),
    }
}

/// `call` with a one-iteration budget, so its first invalid structured
/// answer exhausts the Agent instead of being repaired.
pub(crate) fn once(mut call: AgentCall) -> AgentCall {
    if let InlineableRef::Inline(spec) = &mut call.agent {
        spec.run_config.max_iterations = Some(1);
    }
    call
}

/// A provider registry answering with `responses` in order.
pub(crate) fn providers(responses: Vec<ProviderResponse>) -> Arc<ProviderRegistry> {
    let mock = MockProvider::new(ProviderName::OpenAi);
    for response in responses {
        mock.push_response(response);
    }
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(mock));
    Arc::new(providers)
}

/// An executor with no registry over `responses`.
pub(crate) fn executor(responses: Vec<ProviderResponse>) -> AgentExecutor {
    AgentExecutor::new(
        providers(responses),
        Arc::new(NoRegistry),
        Arc::new(NoRegistry),
    )
}

/// One JSON input named `name`.
pub(crate) fn input(name: &str, value: Value) -> BTreeMap<String, CallInput> {
    BTreeMap::from([(
        name.to_owned(),
        CallInput {
            value: CallValue::Json(value.into()),
            sources: BTreeSet::new(),
        },
    )])
}

/// The model's `wyrd_tool` call invoking selected tool `tool` with
/// `arguments`.
pub(crate) fn routed(tool: &str, arguments: Value) -> OpenAiToolFunctionCall {
    OpenAiToolFunctionCall {
        name: "wyrd_tool".to_owned(),
        arguments: json!({ "tool": tool, "arguments": arguments }).to_string(),
        parsed_arguments: None,
    }
}

/// An OpenAI answer invoking `fs.read` once through `wyrd_tool`.
pub(crate) fn read_call() -> ProviderResponse {
    ProviderResponse::OpenAiChatCompletion(OpenAiChatResponse {
        id: "resp_tool".to_owned(),
        object: "chat.completion".to_owned(),
        created: 0,
        model: "gpt-test".to_owned(),
        choices: vec![OpenAiChatChoice {
            index: 0,
            message: OpenAiChatMessage {
                role: "assistant".to_owned(),
                tool_calls: Some(vec![OpenAiToolCall {
                    id: "call_1".to_owned(),
                    kind: "function".to_owned(),
                    function: routed("fs.read", json!({"path": "/inputs/report.txt"})),
                    index: None,
                    extra_content: None,
                }]),
                ..Default::default()
            },
            finish_reason: Some("tool_calls".to_owned()),
            logprobs: None,
        }],
        usage: None,
        system_fingerprint: None,
        service_tier: None,
    })
}

/// Run `call` as a step action with `inputs`.
///
/// # Errors
/// Returns the executor's [`BlockError`] for the step.
pub(crate) async fn step(
    executor: &AgentExecutor,
    call: &AgentCall,
    inputs: BTreeMap<String, CallInput>,
) -> Result<ActionOutput, BlockError> {
    step_recording(executor, call, inputs, &ToolCallsOwner::default()).await
}

/// Run `call` as a step action with `inputs`, recording into `calls`, and
/// return once the host work it started has settled.
///
/// # Errors
/// Returns the executor's [`BlockError`] for the step.
pub(crate) async fn step_recording(
    executor: &AgentExecutor,
    call: &AgentCall,
    inputs: BTreeMap<String, CallInput>,
    calls: &ToolCallsOwner,
) -> Result<ActionOutput, BlockError> {
    let id = tid("summarize");
    let action = Action::Agent(call.clone());
    let output = ActionExecutor::execute(
        executor,
        BlockCall {
            id: &id,
            position: Position::Step,
            block: &action,
            inputs,
            workspace: BTreeMap::new(),
            deadline: Instant::now() + Duration::from_secs(30),
            attempt: 1,
            item_index: None,
            iteration_index: None,
            tool_calls: calls.handle(),
        },
    )
    .await;
    calls.settle().await;
    output
}

/// Run `call` as a Verifier requirement check with `inputs`, returning once
/// the host work it started has settled.
///
/// # Errors
/// Returns the executor's [`BlockError`] for the check.
pub(crate) async fn check(
    executor: &AgentExecutor,
    call: &AgentCall,
    inputs: BTreeMap<String, CallInput>,
) -> Result<CheckOutput, BlockError> {
    let id = tid("grounded");
    let block = Check::Agent(call.clone().into());
    let calls = ToolCallsOwner::default();
    let output = CheckExecutor::execute(
        executor,
        BlockCall {
            id: &id,
            position: Position::VerifierCheck,
            block: &block,
            inputs,
            workspace: BTreeMap::new(),
            deadline: Instant::now() + Duration::from_secs(30),
            attempt: 1,
            item_index: None,
            iteration_index: None,
            tool_calls: calls.handle(),
        },
    )
    .await;
    calls.settle().await;
    output
}

/// What an evidence fixture answers to a media read.
pub(crate) type NativeMedia = Result<(MediaRef, Box<dyn std::any::Any + Send + Sync>), BlockError>;

/// A pinned five-page `deck` slot: page citations into it are valid when
/// the slot is reachable.
pub(crate) struct PinnedDeck;

#[async_trait]
impl EvidenceMedia for PinnedDeck {
    /// No native media is bound in these tests.
    ///
    /// # Errors
    /// Always [`BlockError::Terminal`].
    async fn media(&self, _evidence: &InputDeclaration) -> NativeMedia {
        Err(BlockError::Terminal {
            reason: "no media".to_owned(),
        })
    }
}

#[async_trait]
impl EvidenceReader for PinnedDeck {
    /// Accept `deck` citations of the whole deck or a page within its five
    /// pages, and reject any other.
    ///
    /// # Errors
    /// Never fails.
    async fn validate(&self, citations: &[&Citation]) -> Result<Vec<Option<String>>, BlockError> {
        Ok(citations
            .iter()
            .map(|citation| {
                (citation.slot.as_str() != "deck"
                    || !matches!(citation.locator, None | Some(Locator::Page(1..=5))))
                .then(|| format!("slot {} has no such location", citation.slot))
            })
            .collect())
    }
}

/// `answered` citations as a result records them: an absent quote, the
/// `null` a model answer spells, is omitted.
pub(crate) fn recorded(mut answered: Value) -> Value {
    match &mut answered {
        Value::Array(items) => {
            for item in items.iter_mut() {
                *item = recorded(item.take());
            }
        }
        Value::Object(map) => {
            map.retain(|key, value| key != "quote" || !value.is_null());
            for value in map.values_mut() {
                *value = recorded(value.take());
            }
        }
        _ => {}
    }
    answered
}

/// One JSON input derived from the `deck` slot.
///
/// # Panics
/// Never; the slot name is valid.
pub(crate) fn from_deck(value: Value) -> BTreeMap<String, CallInput> {
    BTreeMap::from([(
        "response".to_owned(),
        CallInput {
            value: CallValue::Json(value.into()),
            sources: BTreeSet::from([SlotName::new("deck").expect("slot")]),
        },
    )])
}

/// An Agent Card whose inline portable Prompt over `{{response}}` declares
/// `format` as its `response_format`, decoded the way Cards are.
///
/// # Panics
/// Panics when the Agent does not decode.
pub(crate) fn named_judge(format: Value) -> AgentCall {
    let spec: AgentSpec = serde_json::from_value(json!({
        "prompt": {"provider": "openai", "model": "gpt-test",
            "messages": [{"role": "user", "content": "Judge: {{response}}"}],
            "response_format": format},
        "execution_route": {"kind": "native"},
    }))
    .expect("the named-format Agent decodes");
    AgentCall {
        agent: InlineableRef::Inline(Box::new(spec)),
        inputs: BTreeMap::new(),
        workspace: BTreeMap::new(),
    }
}

/// A provider that records each native request before answering from a
/// [`MockProvider`] queue.
#[derive(Clone)]
pub(crate) struct Recording {
    /// The scripted answers.
    pub(crate) mock: MockProvider,
    /// Requests in send order.
    pub(crate) requests: Arc<std::sync::Mutex<Vec<ProviderRequest>>>,
}

#[async_trait]
impl Provider for Recording {
    /// Records `request` and answers from the queue.
    ///
    /// # Errors
    /// Returns the mock's error for an empty queue.
    ///
    /// # Panics
    /// Panics when the request log's lock is poisoned.
    async fn send(&self, request: &ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        self.requests
            .lock()
            .expect("unpoisoned")
            .push(request.clone());
        self.mock.send(request).await
    }

    /// Streams are not used.
    ///
    /// # Errors
    /// Always the mock's empty-stream error.
    async fn stream(&self, request: &ProviderRequest) -> Result<ProviderStream, ProviderError> {
        self.mock.stream(request).await
    }

    /// The mocked provider name.
    fn name(&self) -> ProviderName {
        self.mock.name()
    }
}

/// An executor over a [`Recording`] OpenAI provider answering `responses`.
pub(crate) fn recording(responses: Vec<ProviderResponse>) -> (AgentExecutor, Recording) {
    recording_as(ProviderName::OpenAi, responses)
}

/// An executor over a [`Recording`] provider named `name` answering
/// `responses`.
pub(crate) fn recording_as(
    name: ProviderName,
    responses: Vec<ProviderResponse>,
) -> (AgentExecutor, Recording) {
    let provider = Recording {
        mock: MockProvider::new(name),
        requests: Arc::default(),
    };
    for response in responses {
        provider.mock.push_response(response);
    }
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(provider.clone()));
    let executor = AgentExecutor::new(
        Arc::new(providers),
        Arc::new(NoRegistry),
        Arc::new(NoRegistry),
    )
    .with_evidence(Arc::new(PinnedDeck));
    (executor, provider)
}

/// One JSON `response` input whose provenance is `slots`.
///
/// # Panics
/// Panics when a slot name is invalid.
pub(crate) fn sourced(value: &str, slots: &[&str]) -> BTreeMap<String, CallInput> {
    BTreeMap::from([(
        "response".to_owned(),
        CallInput {
            value: CallValue::Json(json!(value).into()),
            sources: slots
                .iter()
                .map(|&slot| SlotName::new(slot).expect("slot"))
                .collect(),
        },
    )])
}

/// `call` limited to `iterations` model calls.
pub(crate) fn iterations(mut call: AgentCall, iterations: u32) -> AgentCall {
    if let InlineableRef::Inline(spec) = &mut call.agent {
        spec.run_config.max_iterations = Some(iterations);
    }
    call
}

/// Run `spec` once over a JSON `document` on `executor`.
///
/// # Errors
/// Returns the engine's error for the execution.
///
/// # Panics
/// Panics when `spec` is not a valid Verifier.
pub(crate) async fn run_engine(
    executor: AgentExecutor,
    spec: Value,
) -> Result<Retained<ExecutedOutcome>, EngineError> {
    run_document(executor, spec, json!("report"), None).await
}

/// Execute a JSON document with an optional pinned reader for settlement.
///
/// # Errors
/// Propagates the engine's execution error.
///
/// # Panics
/// Panics for an invalid Verifier or document slot.
pub(crate) async fn run_document(
    executor: AgentExecutor,
    spec: Value,
    document: Value,
    reader: Option<Arc<dyn EvidenceMedia>>,
) -> Result<Retained<ExecutedOutcome>, EngineError> {
    let spec: wyrd_spec::card::verifier::VerifierSpec =
        serde_json::from_value(spec).expect("Verifier");
    spec.validate().expect("valid Verifier");
    let executor = Arc::new(executor);
    let mut engine = vala_verify_eval::VerificationGraph::new(
        Arc::clone(&executor) as Arc<dyn ActionExecutor>,
        executor as Arc<dyn CheckExecutor>,
        Arc::new(vala_verify_eval::InMemoryTraceSource::new()),
        std::num::NonZeroUsize::new(1).expect("positive"),
    );
    if let Some(reader) = reader {
        engine = engine.with_evidence(reader);
    }
    engine
        .run(
            Arc::new(spec),
            BTreeMap::from([(
                SlotName::new("document").expect("slot"),
                InputDeclaration::Json { value: document },
            )]),
            Instant::now() + Duration::from_secs(60),
        )
        .await
}

/// `block` bound to `inputs.document` through `{{response}}` and as its
/// workspace file.
///
/// # Panics
/// Panics when `block` does not serialize to a JSON object.
pub(crate) fn bound<B: serde::Serialize>(block: B) -> Value {
    let mut block = serde_json::to_value(block).expect("block serializes");
    block["inputs"] = json!({"response": "inputs.document"});
    block["workspace"] = json!({"/inputs/report.txt": "inputs.document"});
    block
}

/// An OpenAI answer invoking `bifrost.query` once.
///
/// # Panics
/// Panics when [`read_call`] carries no tool call.
pub(crate) fn query_call() -> ProviderResponse {
    let ProviderResponse::OpenAiChatCompletion(mut response) = read_call() else {
        unreachable!("read_call is an OpenAI completion");
    };
    let call = &mut response.choices[0]
        .message
        .tool_calls
        .as_mut()
        .expect("calls")[0];
    call.function = routed("bifrost.query", json!({}));
    ProviderResponse::OpenAiChatCompletion(response)
}

/// The registry face of `code.run`; the session runs [`Script`] instead.
pub(crate) struct CodeFace;

#[async_trait]
impl AgentTool for CodeFace {
    /// The built-in wire name.
    fn name(&self) -> &str {
        BuiltinTool::CodeRun.as_str()
    }

    /// A fixed description.
    fn description(&self) -> &'static str {
        "run code"
    }

    /// Any object.
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Any object.
    fn output_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Refuse: a session with a [`CodeTool`] never reaches this.
    ///
    /// # Errors
    /// Always [`ToolError::Invocation`].
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        Err(ToolError::Invocation {
            detail: "ran without a bridge".to_owned(),
            cause: None,
        })
    }
}

/// An OpenAI answer invoking `code.run` once.
///
/// # Panics
/// Panics when [`read_call`] carries no tool call.
pub(crate) fn code_call() -> ProviderResponse {
    let ProviderResponse::OpenAiChatCompletion(mut response) = read_call() else {
        unreachable!("read_call is an OpenAI completion");
    };
    let call = &mut response.choices[0]
        .message
        .tool_calls
        .as_mut()
        .expect("calls")[0];
    call.function = routed("code.run", json!({"source": "..."}));
    ProviderResponse::OpenAiChatCompletion(response)
}
