//! The tool-call allowance across attempts, siblings and nested code calls.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use skald_runtime::{MockProvider, ProviderRegistry};
use skald_spec::wire::openai_chat::{
    OpenAiChatChoice, OpenAiChatMessage, OpenAiChatResponse, OpenAiToolCall,
};
use skald_spec::{ProviderName, ProviderResponse};
use skald_tool::{AgentTool, ToolError, ToolRegistry};
use tokio::time::Instant;
use vala_verify_agent::{AgentExecutor, AgentToolset, ToolLimits, ToolSession};
use vala_verify_eval::{
    ActionExecutor, BlockError, CallInput, CheckExecutor, EngineError, ToolCallsOwner,
};
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::card::agent::BuiltinTool;
use wyrd_spec::card::verifier::{Action, Check};
use wyrd_spec::ids::SlotName;
use wyrd_spec::reference::InlineableRef;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{InputDeclaration, Producer, ToolRecipient};

use crate::support::{
    CodeFace, FixedRead, FixedToolset, NoRegistry, agent, bound, code_call, executor, input,
    iterations, limits, named_judge, openai_text_response, query_call, read_call, routed,
    run_engine, step_recording, structured_prompt, text_prompt,
};

/// A `code.run` double refused process capacity, as the hosted sandbox
/// refuses it.
struct BusyCode;

#[async_trait]
impl AgentTool for BusyCode {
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

    /// Fail with a [`BlockError::Busy`] cause after yielding once, so a
    /// sibling call is already in flight when the session stops.
    ///
    /// # Errors
    /// Always [`ToolError::Invocation`] caused by [`BlockError::Busy`].
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        tokio::task::yield_now().await;
        let busy = BlockError::Busy {
            reason: "no worker".to_owned(),
        };
        Err(ToolError::Invocation {
            detail: busy.to_string(),
            cause: Some(Box::new(busy)),
        })
    }
}

/// A `bifrost.query` double that never answers and raises `dropped` when
/// its pending call is dropped.
struct PendingQuery {
    /// Set once a pending call's future is dropped.
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

/// Raises its flag when dropped with the pending call that owns it.
struct DropFlag(Arc<std::sync::atomic::AtomicBool>);

impl Drop for DropFlag {
    /// Record that the owning future was dropped.
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl AgentTool for PendingQuery {
    /// The built-in wire name.
    fn name(&self) -> &str {
        BuiltinTool::BifrostQuery.as_str()
    }

    /// A fixed description.
    fn description(&self) -> &'static str {
        "query"
    }

    /// Any object.
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Any object.
    fn output_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Wait forever while holding a [`DropFlag`].
    ///
    /// # Errors
    /// Never returns.
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        let _flag = DropFlag(Arc::clone(&self.dropped));
        std::future::pending().await
    }
}

/// A toolset binding [`BusyCode`] and a [`PendingQuery`] sharing `dropped`.
struct BusyToolset {
    /// Flag handed to the pending query.
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl AgentToolset for BusyToolset {
    /// Open a session holding [`BusyCode`] and [`PendingQuery`].
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the empty registry refuses either tool.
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
            .register(Arc::new(BusyCode))
            .expect("code registers");
        registry
            .register(Arc::new(PendingQuery {
                dropped: Arc::clone(&self.dropped),
            }))
            .expect("query registers");
        Ok(ToolSession::new(registry, limits(), Box::new(())))
    }
}

/// An OpenAI answer invoking `code.run` and `bifrost.query` in parallel.
fn busy_and_pending_calls() -> ProviderResponse {
    let call = |id: &str, name: &str| OpenAiToolCall {
        id: id.to_owned(),
        kind: "function".to_owned(),
        function: routed(name, json!({})),
        index: None,
        extra_content: None,
    };
    ProviderResponse::OpenAiChatCompletion(OpenAiChatResponse {
        id: "resp_tools".to_owned(),
        object: "chat.completion".to_owned(),
        created: 0,
        model: "gpt-test".to_owned(),
        choices: vec![OpenAiChatChoice {
            index: 0,
            message: OpenAiChatMessage {
                role: "assistant".to_owned(),
                tool_calls: Some(vec![
                    call("call_code", "code.run"),
                    call("call_query", "bifrost.query"),
                ]),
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

/// A `code.run` refused process capacity while a parallel sibling tool is
/// still pending ends the engine's timed Agent step busy at once: the step
/// deadline is not reached, no authored retry or further model call runs,
/// and the pending sibling's future is dropped.
///
/// # Panics
/// Panics when the execution is not [`EngineError::Busy`],
/// waits for the step deadline, retries, calls the model again, or leaves
/// the sibling pending.
#[tokio::test(start_paused = true)]
async fn busy_tool_ends_the_agent_step_before_a_pending_sibling() {
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mock = MockProvider::new(ProviderName::OpenAi);
    mock.push_response(busy_and_pending_calls());
    mock.push_response(busy_and_pending_calls());
    mock.push_response(openai_text_response("unreachable"));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let executor = Arc::new(
        AgentExecutor::new(
            Arc::new(registry),
            Arc::new(NoRegistry),
            Arc::new(NoRegistry),
        )
        .with_toolset(Arc::new(BusyToolset {
            dropped: Arc::clone(&dropped),
        })),
    );
    let mut action = serde_json::to_value(Action::Agent(agent(
        text_prompt(),
        &["code.run", "bifrost.query"],
    )))
    .expect("action serializes");
    action["inputs"] = json!({"document": "inputs.document"});
    let spec: wyrd_spec::card::verifier::VerifierSpec = serde_json::from_value(json!({
        "inputs": {"document": {"type": "json"}},
        "steps": [{
            "id": "draft",
            "action": action,
            "timeout_seconds": 30,
            "retries": 1
        }],
        "requirements": [{"id": "drafted", "statement": "Drafted", "check": {
            "kind": "assert", "path": "steps.draft.output", "operator": "is_not_null"
        }}]
    }))
    .expect("Verifier");
    spec.validate().expect("valid Verifier");
    let engine = vala_verify_eval::VerificationGraph::new(
        Arc::clone(&executor) as Arc<dyn ActionExecutor>,
        executor as Arc<dyn CheckExecutor>,
        Arc::new(vala_verify_eval::InMemoryTraceSource::new()),
        std::num::NonZeroUsize::new(1).expect("positive"),
    );
    let started = Instant::now();
    let refused = engine
        .run(
            Arc::new(spec),
            BTreeMap::from([(
                SlotName::new("document").expect("slot"),
                InputDeclaration::Json {
                    value: json!("report"),
                },
            )]),
            started + Duration::from_secs(60),
        )
        .await;

    assert!(
        matches!(refused, Err(EngineError::Busy(ref reason)) if reason == "no worker"),
        "{refused:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the refusal waited for the step deadline: {:?}",
        started.elapsed()
    );
    assert_eq!(
        mock.remaining(),
        2,
        "neither a retry nor a second model call ran"
    );
    assert!(
        dropped.load(std::sync::atomic::Ordering::SeqCst),
        "the pending sibling was dropped"
    );
}

/// Tool calls an Agent made before its answer was refused stay on the
/// produced result: a failed step and an inconclusive check each carry
/// their completed call with its digest.
///
/// # Panics
/// Panics when the step does not fail, the check is not inconclusive, or
/// either result loses its recorded call.
#[tokio::test(flavor = "multi_thread")]
async fn agent_records_survive_failed_steps_and_inconclusive_checks() {
    let executor = executor(vec![
        read_call(),
        openai_text_response(r#"{"passed": "not a boolean"}"#),
        read_call(),
        openai_text_response(r#"{"not": "a verdict"}"#),
    ])
    .with_toolset(Arc::new(FixedToolset));
    let step = bound(Action::Agent(iterations(
        agent(structured_prompt(), &["fs.read"]),
        2,
    )));
    let mut judge = named_judge(json!("verdict"));
    if let InlineableRef::Inline(spec) = &mut judge.agent {
        spec.tool_names = vec!["fs.read".to_owned()];
    }
    let check = bound(Check::Agent(iterations(judge, 2).into()));
    let outcome = run_engine(
        executor,
        json!({
            "inputs": {"document": {"type": "json"}},
            "steps": [{"id": "draft", "action": step}],
            "requirements": [{"id": "grounded", "statement": "Grounded", "check": check}]
        }),
    )
    .await
    .expect("the execution settles");
    let returned = json!({"text": "revenue is 42"}).to_string();
    let step = &outcome.steps[0];
    assert_eq!(
        step.status,
        wyrd_spec::verification::execution::StepStatus::Failed,
        "{step:?}"
    );
    assert_eq!(step.tool_calls.len(), 1, "failed step records: {step:?}");
    assert_eq!(
        step.tool_calls[0].output_sha256,
        Some(Sha256Hex::digest(returned.as_bytes()))
    );
    let requirement = &outcome.requirements[0];
    assert_eq!(
        requirement.result.outcome,
        wyrd_spec::verification::execution::RequirementOutcome::Inconclusive,
        "{requirement:?}"
    );
    assert_eq!(
        requirement.tool_calls.len(),
        1,
        "inconclusive check records: {requirement:?}"
    );
    assert_eq!(requirement.tool_calls[0].tool, BuiltinTool::FsRead);
}

/// A toolset binding [`FixedRead`] and a [`PendingQuery`] within a
/// `max_calls` allowance.
struct BudgetToolset {
    /// Requests each logical invocation may make.
    max_calls: u32,
    /// Flag handed to the pending query.
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl AgentToolset for BudgetToolset {
    /// Open a session holding [`FixedRead`] and [`PendingQuery`].
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the empty registry refuses either tool.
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
            .expect("read registers");
        registry
            .register(Arc::new(PendingQuery {
                dropped: Arc::clone(&self.dropped),
            }))
            .expect("query registers");
        Ok(ToolSession::new(
            registry,
            ToolLimits {
                max_calls: self.max_calls,
                ..limits()
            },
            Box::new(()),
        ))
    }
}

/// One step's request allowance spans its retries without refund: a call
/// cancelled by the attempt timeout still spent its request and is recorded
/// with no digest, zero bytes, and a cancellation error; the retry's next
/// request fails the step terminally with the budget code and no further
/// model call. Spending exactly the allowance still lets the Agent answer.
///
/// # Panics
/// Panics when the allowance is refunded, exceeded, or renewed by the
/// retry, the cancelled call is lost or reports a result, or the final
/// allowance cannot answer.
#[tokio::test(start_paused = true)]
async fn agent_tool_budget_spans_attempts_without_refund() {
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mock = MockProvider::new(ProviderName::OpenAi);
    for response in [
        read_call(),
        query_call(),
        read_call(),
        openai_text_response("unreachable"),
    ] {
        mock.push_response(response);
    }
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let executor = AgentExecutor::new(
        Arc::new(registry),
        Arc::new(NoRegistry),
        Arc::new(NoRegistry),
    )
    .with_toolset(Arc::new(BudgetToolset {
        max_calls: 2,
        dropped: Arc::clone(&dropped),
    }));
    let mut action = bound(Action::Agent(agent(
        structured_prompt(),
        &["fs.read", "bifrost.query"],
    )));
    action["workspace"] = json!({"/inputs/report.txt": "inputs.document"});
    let outcome = run_engine(
        executor,
        json!({
            "inputs": {"document": {"type": "json"}},
            "steps": [{"id": "draft", "action": action, "timeout_seconds": 5, "retries": 1}],
            "requirements": [{"id": "drafted", "statement": "Drafted", "check": {
                "kind": "assert", "path": "steps.draft.output", "operator": "is_not_null"
            }}]
        }),
    )
    .await
    .expect("the execution settles");
    let step = &outcome.steps[0];
    assert_eq!(
        step.attempts, 2,
        "the timed-out attempt was retried: {step:?}"
    );
    let reason = step.reason.as_deref().unwrap_or_default();
    assert!(
        reason.starts_with("WYRD_VERIFICATION_422_TOOL_BUDGET_EXCEEDED: "),
        "{reason}"
    );
    assert_eq!(mock.remaining(), 1, "no model call followed the refusal");
    assert!(
        dropped.load(std::sync::atomic::Ordering::SeqCst),
        "the timed-out query was dropped"
    );
    let tools: Vec<_> = step
        .tool_calls
        .iter()
        .map(|record| record.tool.clone())
        .collect();
    assert_eq!(tools, [BuiltinTool::FsRead, BuiltinTool::BifrostQuery]);
    let cancelled = &step.tool_calls[1];
    assert_eq!(cancelled.output_sha256, None);
    assert_eq!(cancelled.returned_bytes, 0);
    assert!(
        cancelled
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("cancelled")),
        "{cancelled:?}"
    );

    let last = executor_with_budget(vec![
        read_call(),
        read_call(),
        openai_text_response(r#"{"passed": true}"#),
    ]);
    let calls = ToolCallsOwner::default();
    let output = step_recording(
        &last,
        &agent(structured_prompt(), &["fs.read", "bifrost.query"]),
        input("response", json!("ok")),
        &calls,
    )
    .await
    .expect("the final allowance still answers");
    assert_eq!(output.output, json!({"passed": true}));
    assert_eq!(calls.settled().len(), 2);
}

/// An executor over `responses` whose tools allow two requests.
fn executor_with_budget(responses: Vec<ProviderResponse>) -> AgentExecutor {
    executor(responses).with_toolset(Arc::new(BudgetToolset {
        max_calls: 2,
        dropped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    }))
}

/// A `fs.read` double that yields while active and keeps the peak number
/// of concurrent calls.
#[derive(Default)]
struct CountingRead {
    /// Calls running now.
    active: std::sync::atomic::AtomicUsize,
    /// Most calls ever running at once.
    peak: std::sync::atomic::AtomicUsize,
}

/// A registry entry over one shared [`CountingRead`].
struct SharedRead(Arc<CountingRead>);

#[async_trait]
impl AgentTool for SharedRead {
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

    /// Count this call as active across a few yields, then return its
    /// `path` back.
    ///
    /// # Errors
    /// Never fails.
    async fn invoke(&self, args: Value) -> Result<Value, ToolError> {
        use std::sync::atomic::Ordering::SeqCst;
        let now = self.0.active.fetch_add(1, SeqCst) + 1;
        self.0.peak.fetch_max(now, SeqCst);
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        self.0.active.fetch_sub(1, SeqCst);
        Ok(json!({"text": args["path"]}))
    }
}

/// A `code.run` program making two concurrent reads, then each refused
/// request kind, then a read it returns before receiving, and returning
/// every received outcome's value or stable code.
struct Script;

#[async_trait]
impl vala_verify_agent::CodeTool for Script {
    /// Run the fixed program through `bridge`.
    ///
    /// # Errors
    /// Never fails; refusals are part of the result.
    async fn run(
        &self,
        _args: Value,
        bridge: vala_verify_agent::ToolBridge,
    ) -> Result<Value, ToolError> {
        let outcome = |result: Result<vala_verify_agent::Delivery, ToolError>| match result {
            Ok(delivery) => delivery.deliver(),
            Err(error) => json!(wyrd_spec::error::WyrdError::from(&error).code()),
        };
        let (first, second) = tokio::join!(
            bridge.call("fs.read", json!({"path": "/inputs/a.txt"})),
            bridge.call("fs.read", json!({"path": "/inputs/b.txt"})),
        );
        let mut outcomes = vec![outcome(first), outcome(second)];
        for (name, args) in [
            ("cards.get", json!({})),
            ("code.run", json!({"source": "1"})),
            ("fs_read", json!({})),
            (
                "wyrd.tool",
                json!({"tool": "fs.read", "arguments": {"path": "/a"}}),
            ),
            ("wyrd_search_tools", json!({})),
            ("fs.read", json!(["/inputs/a.txt"])),
            ("fs.read", json!({"path": "x".repeat(2048)})),
        ] {
            outcomes.push(outcome(bridge.call(name, args).await));
        }
        drop(
            bridge
                .call("fs.read", json!({"path": "/inputs/unreceived.txt"}))
                .await,
        );
        Ok(json!({"outcomes": outcomes, "halted": bridge.halted()}))
    }
}

/// A toolset binding `code.run` through [`Script`] and a shared
/// [`CountingRead`].
struct ScriptToolset {
    /// The read every session shares.
    read: Arc<CountingRead>,
}

#[async_trait]
impl AgentToolset for ScriptToolset {
    /// Open a session running [`Script`] with nested reads.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the empty registry refuses either tool.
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
            .register(Arc::new(SharedRead(Arc::clone(&self.read))))
            .expect("read registers");
        registry
            .register(Arc::new(CodeFace))
            .expect("code registers");
        Ok(ToolSession::new(registry, limits(), Box::new(())).with_code(Arc::new(Script)))
    }
}

/// Nested requests take the direct path: a declared read returns its value
/// to the program and is recorded once with recipient `code` after the
/// outer `code.run` recorded for the model; undeclared, recursive, and
/// provider-spelled names are not in the Agent and malformed or oversized
/// arguments are invalid input, none of them recorded or halting; and at
/// concurrency cap 1 the outer `code.run` holds no permit, so its two
/// concurrent reads complete one at a time, while cap 2 runs them together.
/// A read that settles but is never received by the program keeps no
/// digest or size and settles as cancelled, while the received reads keep
/// theirs.
///
/// # Panics
/// Panics when a refusal has another code, is recorded, or halts, a read
/// is lost, an unreceived value is recorded as returned, or the shared cap
/// is passed or deadlocks.
#[tokio::test(flavor = "multi_thread")]
async fn code_bridge_shares_the_recorded_path() {
    for cap in [1, 2] {
        let read = Arc::new(CountingRead::default());
        let executor = executor(vec![code_call(), openai_text_response("done")]).with_toolset(
            Arc::new(ScriptToolset {
                read: Arc::clone(&read),
            }),
        );
        let mut call = agent(text_prompt(), &["fs.read", "code.run"]);
        if let InlineableRef::Inline(spec) = &mut call.agent {
            spec.run_config.tool_concurrency_cap = Some(cap);
        }
        let calls = ToolCallsOwner::default();
        let output = tokio::time::timeout(
            Duration::from_secs(10),
            step_recording(&executor, &call, input("document", json!("x")), &calls),
        )
        .await
        .unwrap_or_else(|_| panic!("cap {cap} deadlocked"))
        .expect("the step runs");
        assert_eq!(output.output, json!("done"));
        assert_eq!(
            read.peak.load(std::sync::atomic::Ordering::SeqCst),
            cap,
            "peak concurrent reads at cap {cap}"
        );
        let records = calls.settled();
        let shape: Vec<_> = records
            .iter()
            .map(|record| (record.tool.clone(), record.recipient))
            .collect();
        assert_eq!(
            shape,
            [
                (BuiltinTool::CodeRun.into(), ToolRecipient::Model),
                (BuiltinTool::FsRead.into(), ToolRecipient::Code),
                (BuiltinTool::FsRead.into(), ToolRecipient::Code),
                (BuiltinTool::FsRead.into(), ToolRecipient::Code),
            ]
        );
        for received in &records[1..3] {
            assert!(
                received.error.is_none() && received.output_sha256.is_some(),
                "{received:?}"
            );
        }
        let unreceived = &records[3];
        assert_eq!(
            (unreceived.output_sha256, unreceived.returned_bytes),
            (None, 0),
            "an unreceived value is not recorded as returned: {unreceived:?}"
        );
        assert!(
            unreceived
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with("cancelled")),
            "{unreceived:?}"
        );
        let result = json!({
                "outcomes": [
                    {"text": "/inputs/a.txt"},
                    {"text": "/inputs/b.txt"},
                    "WYRD_AGENT_404_TOOL_NOT_IN_AGENT",
                    "WYRD_AGENT_404_TOOL_NOT_IN_AGENT",
                    "WYRD_AGENT_404_TOOL_NOT_IN_AGENT",
                    "WYRD_AGENT_404_TOOL_NOT_IN_AGENT",
                    "WYRD_AGENT_404_TOOL_NOT_IN_AGENT",
                    "WYRD_TOOL_422_INPUT",
                    "WYRD_TOOL_422_INPUT",
                ],
            "halted": false
        });
        assert_eq!(
            records[0].output_sha256,
            Some(Sha256Hex::digest(result.to_string().as_bytes())),
            "the outer record digests the program's result"
        );
        assert!(records[0].error.is_none(), "{records:?}");
    }
}
