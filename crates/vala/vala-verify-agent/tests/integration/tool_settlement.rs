//! Tool sessions that end early: halts, refusals, held work and settlement.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use skald_runtime::{MockProvider, ProviderRegistry};
use skald_spec::{ProviderName, ProviderResponse};
use skald_tool::{AgentTool, ToolError, ToolRegistry};
use tokio::time::Instant;
use vala_verify_agent::{AgentExecutor, AgentToolset, ToolLimits, ToolSession};
use vala_verify_eval::{BlockError, CallInput, EngineError, ToolCallsOwner};
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::card::agent::BuiltinTool;
use wyrd_spec::card::verifier::{Action, Check};
use wyrd_spec::reference::InlineableRef;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{Producer, ToolRecipient};

use crate::support::{
    CodeFace, NoRegistry, agent, bound, code_call, executor, input, limits, named_judge,
    openai_text_response, query_call, read_call, routed, run_engine, step, step_recording,
    text_prompt,
};

/// A `fs.read` double recording each invoked path; a read of `/held`
/// waits for one permit of `gate`.
struct GatedRead {
    /// Paths invoked, in order.
    invoked: Arc<std::sync::Mutex<Vec<String>>>,
    /// Released by the program to let the held read finish.
    gate: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl AgentTool for GatedRead {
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

    /// Record the path, wait on the gate for `/held`, and return the path.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the record lock is poisoned or the gate is closed.
    async fn invoke(&self, args: Value) -> Result<Value, ToolError> {
        let path = args["path"].as_str().unwrap_or_default().to_owned();
        self.invoked.lock().expect("invoked").push(path.clone());
        if path == "/held" {
            self.gate.acquire().await.expect("gate").forget();
        }
        Ok(json!({"text": path}))
    }
}

/// A `code.run` program that starts a read holding the only permit and a
/// second read waiting for it, then makes a request past the allowance and
/// only afterwards releases the first read and awaits both, all within one
/// poll of the program.
struct HaltScript {
    /// The gate of the held read.
    gate: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl vala_verify_agent::CodeTool for HaltScript {
    /// Run the fixed program through `bridge`.
    ///
    /// # Errors
    /// Never fails; outcomes are part of the result.
    ///
    /// # Panics
    /// Panics when a read finishes before the refusal.
    async fn run(
        &self,
        _args: Value,
        bridge: vala_verify_agent::ToolBridge,
    ) -> Result<Value, ToolError> {
        let outcome = |result: Result<vala_verify_agent::Delivery, ToolError>| match result {
            Ok(delivery) => delivery.deliver(),
            Err(error) => json!(wyrd_spec::error::WyrdError::from(&error).code()),
        };
        let mut held = std::pin::pin!(bridge.call("fs.read", json!({"path": "/held"})));
        let mut waiting = std::pin::pin!(bridge.call("fs.read", json!({"path": "/waiting"})));
        for read in [held.as_mut(), waiting.as_mut()] {
            assert!(futures_poll_once(read).is_none(), "a read finished early");
        }
        let refused = outcome(bridge.call("fs.read", json!({"path": "/refused"})).await);
        self.gate.add_permits(1);
        let held = outcome(held.await);
        let waiting = outcome(waiting.await);
        Ok(json!({"outcomes": [held, waiting, refused], "halted": bridge.halted()}))
    }
}

/// Poll `future` once, returning its output when it is ready.
fn futures_poll_once<F: Future>(future: std::pin::Pin<&mut F>) -> Option<F::Output> {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match future.poll(&mut context) {
        std::task::Poll::Ready(output) => Some(output),
        std::task::Poll::Pending => None,
    }
}

/// A toolset binding [`HaltScript`] and a [`GatedRead`] with three
/// requests.
struct HaltToolset {
    /// Paths the read invoked.
    invoked: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl AgentToolset for HaltToolset {
    /// Open a session running [`HaltScript`] with a gated read.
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
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let registry = ToolRegistry::new();
        registry
            .register(Arc::new(GatedRead {
                invoked: Arc::clone(&self.invoked),
                gate: Arc::clone(&gate),
            }))
            .expect("read registers");
        registry
            .register(Arc::new(CodeFace))
            .expect("code registers");
        Ok(ToolSession::new(
            registry,
            ToolLimits {
                max_calls: 3,
                ..limits()
            },
            Box::new(()),
        )
        .with_code(Arc::new(HaltScript { gate })))
    }
}

/// At concurrency cap 1 with three requests, `code.run` spends the first,
/// a held read the second, and a read waiting for the permit the third;
/// the program's fourth request stops the session before the held read
/// finishes in that same poll. The waiting read is never invoked, though
/// the permit frees before the Agent executor regains control, and stays
/// recorded in admission order as cancelled, with no digest or bytes; the
/// step fails with the budget code and no model call follows.
///
/// # Panics
/// Panics when the waiting read runs, its record is lost or reports a
/// value, the spent count passes three, or the model is called again.
#[tokio::test(flavor = "multi_thread")]
async fn admitted_waiters_survive_halt_without_dispatch() {
    let invoked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mock = MockProvider::new(ProviderName::OpenAi);
    mock.push_response(code_call());
    mock.push_response(openai_text_response("unreachable"));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(mock.clone()));
    let executor = AgentExecutor::new(
        Arc::new(registry),
        Arc::new(NoRegistry),
        Arc::new(NoRegistry),
    )
    .with_toolset(Arc::new(HaltToolset {
        invoked: Arc::clone(&invoked),
    }));
    let mut call = agent(text_prompt(), &["fs.read", "code.run"]);
    if let InlineableRef::Inline(spec) = &mut call.agent {
        spec.run_config.tool_concurrency_cap = Some(1);
    }
    let calls = ToolCallsOwner::default();
    let error = step_recording(&executor, &call, input("document", json!("x")), &calls)
        .await
        .expect_err("the spent allowance stops the step");
    assert!(
        matches!(&error, BlockError::Terminal { reason }
            if reason.starts_with("WYRD_VERIFICATION_422_TOOL_BUDGET_EXCEEDED: ")),
        "{error}"
    );
    assert_eq!(
        *invoked.lock().expect("invoked"),
        ["/held"],
        "nothing was invoked after the stop"
    );
    assert_eq!(mock.remaining(), 1, "no model call followed the stop");
    let records = calls.settled();
    let shape: Vec<_> = records
        .iter()
        .map(|record| (record.tool.clone(), record.arguments["path"].clone()))
        .collect();
    assert_eq!(
        shape,
        [
            (BuiltinTool::CodeRun.into(), Value::Null),
            (BuiltinTool::FsRead.into(), json!("/held")),
            (BuiltinTool::FsRead.into(), json!("/waiting")),
        ],
        "admitted calls in start order; the refused request has no record"
    );
    let waiting = &records[2];
    assert_eq!(waiting.recipient, ToolRecipient::Code);
    assert_eq!((waiting.output_sha256, waiting.returned_bytes), (None, 0));
    assert!(
        waiting
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("cancelled")),
        "{waiting:?}"
    );
}

/// A `bifrost.query` double failing with `error`'s structured catalog
/// problem, exactly as the hosted query tool projects an Oracle refusal.
struct RefusedQuery {
    /// The Oracle error every call fails with.
    error: wyrd_spec::vala::error::BifrostError,
}

#[async_trait]
impl AgentTool for RefusedQuery {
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

    /// Fail with the structured problem of the configured Oracle error.
    ///
    /// # Errors
    /// Always that problem.
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        Err(vala_verify_agent::tool_error(
            &wyrd_spec::error::WyrdError::from(self.error.clone()),
        ))
    }
}

/// A `code.run` program that catches every failure of a nested query and
/// then reads a file, returning what each call gave it.
struct CatchAll;

#[async_trait]
impl vala_verify_agent::CodeTool for CatchAll {
    /// Run the fixed program through `bridge`.
    ///
    /// # Errors
    /// Never fails; the query's failure is caught.
    async fn run(
        &self,
        _args: Value,
        bridge: vala_verify_agent::ToolBridge,
    ) -> Result<Value, ToolError> {
        let outcome = |result: Result<vala_verify_agent::Delivery, ToolError>| match result {
            Ok(delivery) => delivery.deliver(),
            Err(error) => json!(wyrd_spec::error::WyrdError::from(&error).code()),
        };
        let query = outcome(
            bridge
                .call("bifrost.query", json!({"sql": "SELECT 1"}))
                .await,
        );
        let read = outcome(bridge.call("fs.read", json!({"path": "/after"})).await);
        Ok(json!({"query": query, "read": read}))
    }
}

/// A toolset of a [`RefusedQuery`], a recording [`GatedRead`], and
/// [`CatchAll`] as `code.run`.
struct RefusedToolset {
    /// The Oracle error of every query.
    error: wyrd_spec::vala::error::BifrostError,
    /// Paths the read invoked.
    invoked: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl AgentToolset for RefusedToolset {
    /// Open a session over the refused query, the read, and [`CatchAll`].
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the empty registry refuses a tool.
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
            .register(Arc::new(RefusedQuery {
                error: self.error.clone(),
            }))
            .expect("query registers");
        registry
            .register(Arc::new(GatedRead {
                invoked: Arc::clone(&self.invoked),
                gate: Arc::new(tokio::sync::Semaphore::new(0)),
            }))
            .expect("read registers");
        registry
            .register(Arc::new(CodeFace))
            .expect("code registers");
        Ok(ToolSession::new(registry, limits(), Box::new(())).with_code(Arc::new(CatchAll)))
    }
}

/// An Oracle queue refusal is the process's capacity, not the program's
/// failure: whether the model calls `bifrost.query` directly or a program
/// calls it and catches every error, the invocation stops busy, nothing
/// the program asks for afterwards runs, no model call follows, and the
/// engine stops the execution busy so its host defers it unjudged. An
/// admitted query that ran out of its own resources stays an ordinary
/// failure the program catches and continues past, and a fresh invocation
/// after the refusal answers normally.
///
/// # Panics
/// Panics when a queue refusal is caught or judged, work follows it, or the
/// ordinary failure stops the step.
#[tokio::test(flavor = "multi_thread")]
async fn oracle_queue_refusal_is_busy_at_every_origin() {
    use wyrd_spec::vala::error::BifrostError;
    let run = |error: BifrostError, responses: Vec<ProviderResponse>| {
        let invoked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mock = MockProvider::new(ProviderName::OpenAi);
        for response in responses {
            mock.push_response(response);
        }
        let mut registry = ProviderRegistry::new();
        registry.register(Arc::new(mock.clone()));
        let executor = AgentExecutor::new(
            Arc::new(registry),
            Arc::new(NoRegistry),
            Arc::new(NoRegistry),
        )
        .with_toolset(Arc::new(RefusedToolset {
            error,
            invoked: Arc::clone(&invoked),
        }));
        (executor, mock, invoked)
    };
    let tools = ["bifrost.query", "fs.read", "code.run"];
    for (origin, first) in [("direct", query_call()), ("nested", code_call())] {
        let (executor, mock, invoked) = run(
            BifrostError::QueryQueueFull,
            vec![first.clone(), openai_text_response("unreachable")],
        );
        let calls = ToolCallsOwner::default();
        let error = step_recording(
            &executor,
            &agent(text_prompt(), &tools),
            input("document", json!("x")),
            &calls,
        )
        .await
        .expect_err("a queue refusal stops the step");
        assert!(
            matches!(&error, BlockError::Busy { reason }
                if reason.starts_with("WYRD_VALA_429_QUERY_QUEUE_FULL: ")),
            "{origin}: {error}"
        );
        assert!(invoked.lock().expect("invoked").is_empty(), "{origin}");
        assert_eq!(mock.remaining(), 1, "{origin}: no model call followed");
        let query = calls
            .settled()
            .into_iter()
            .find(|record| record.tool == BuiltinTool::BifrostQuery)
            .expect("the refused query is recorded");
        assert!(
            query
                .error
                .as_deref()
                .is_some_and(|error| error.ends_with("query queue full")),
            "{origin}: {query:?}"
        );

        let (executor, _, _) = run(BifrostError::QueryQueueFull, vec![first]);
        let mut action = bound(Action::Agent(agent(text_prompt(), &tools)));
        action["inputs"] = json!({"document": "inputs.document"});
        let refused = run_engine(
            executor,
            json!({
                "inputs": {"document": {"type": "json"}},
                "steps": [{"id": "draft", "action": action, "retries": 1}],
                "requirements": [{"id": "drafted", "statement": "Drafted", "check": {
                    "kind": "assert", "path": "steps.draft.output", "operator": "is_not_null"
                }}]
            }),
        )
        .await;
        assert!(
            matches!(&refused, Err(EngineError::Busy(reason))
                if reason.starts_with("WYRD_VALA_429_QUERY_QUEUE_FULL: ")),
            "{origin}: {refused:?}"
        );
    }

    let (executor, mock, invoked) = run(
        BifrostError::QueryResourcesExhausted,
        vec![code_call(), openai_text_response("done")],
    );
    let output = step(
        &executor,
        &agent(text_prompt(), &tools),
        input("document", json!("x")),
    )
    .await
    .expect("an exhausted query is the program's to handle");
    assert_eq!(output.output, json!("done"));
    assert_eq!(*invoked.lock().expect("invoked"), ["/after"]);
    assert_eq!(mock.remaining(), 0);
}

/// A `fs.extract` double whose blocking work takes the caller's permit with
/// [`vala_verify_agent::hold_permit`], reports that it started, runs
/// until released, and reports that it finished.
struct HeldWork {
    /// Gains one permit when the work starts.
    started: Arc<tokio::sync::Semaphore>,
    /// Gains one permit when the work ends.
    finished: Arc<tokio::sync::Semaphore>,
    /// Ends the work when sent to or dropped.
    release: Arc<std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
    /// Whether the work received the caller's permit.
    held: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl AgentTool for HeldWork {
    /// The built-in wire name.
    fn name(&self) -> &str {
        BuiltinTool::FsExtract.as_str()
    }

    /// A fixed description.
    fn description(&self) -> &'static str {
        "extract a workspace document"
    }

    /// Any object.
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Any object.
    fn output_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Run the held work on the blocking pool, keeping the caller's permit
    /// until it ends.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the release lock is poisoned or the blocking task
    /// panics.
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        let permit = vala_verify_agent::hold_permit();
        self.held
            .store(permit.is_some(), std::sync::atomic::Ordering::SeqCst);
        let started = Arc::clone(&self.started);
        let finished = Arc::clone(&self.finished);
        let release = Arc::clone(&self.release);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            started.add_permits(1);
            release.lock().expect("release").recv().ok();
            finished.add_permits(1);
        })
        .await
        .expect("the work runs");
        Ok(json!({}))
    }
}

/// A `code.run` program that drops an extraction once its blocking work
/// has started, checks that a following read is not dispatched, then
/// releases the work and awaits the read.
struct InterruptScript {
    /// Gains one permit when the extraction's work starts.
    started: Arc<tokio::sync::Semaphore>,
    /// Releases the extraction's work.
    release: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
    /// Paths the read invoked.
    invoked: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl vala_verify_agent::CodeTool for InterruptScript {
    /// Run the fixed program through `bridge`.
    ///
    /// # Errors
    /// Returns the read's error.
    ///
    /// # Panics
    /// Panics when the extraction ends while held, or a lock or channel
    /// fails.
    async fn run(
        &self,
        _args: Value,
        bridge: vala_verify_agent::ToolBridge,
    ) -> Result<Value, ToolError> {
        let mut extract = Box::pin(bridge.call("fs.extract", json!({})));
        tokio::select! {
            ended = &mut extract => panic!("the extraction ended while held: {:?}", ended.map(vala_verify_agent::Delivery::deliver)),
            started = self.started.acquire() => started.expect("started").forget(),
        }
        drop(extract);
        let mut read = Box::pin(bridge.call("fs.read", json!({"path": "/after"})));
        let polled = futures_poll_once(read.as_mut());
        let pending = polled.is_none() && self.invoked.lock().expect("invoked").is_empty();
        self.release
            .lock()
            .expect("release")
            .send(())
            .expect("the work waits");
        let read = match polled {
            Some(read) => read,
            None => read.await,
        }?
        .deliver();
        Ok(json!({"pending": pending, "read": read}))
    }
}

/// A toolset binding [`InterruptScript`] over [`HeldWork`] and a
/// [`GatedRead`].
struct InterruptToolset {
    /// Paths the read invoked.
    invoked: Arc<std::sync::Mutex<Vec<String>>>,
    /// Whether the held work received the caller's permit.
    held: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl AgentToolset for InterruptToolset {
    /// Open a session running [`InterruptScript`].
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the empty registry refuses a tool.
    async fn open(
        &self,
        _id: &TaskId,
        _workspace: &BTreeMap<String, CallInput>,
        _deadline: Instant,
        _tools: &[BuiltinTool],
        _sources: &[wyrd_spec::card::agent::McpSelection],
        _producer: Option<&Producer>,
    ) -> Result<ToolSession, BlockError> {
        let started = Arc::new(tokio::sync::Semaphore::new(0));
        let (release, gate) = std::sync::mpsc::channel();
        let registry = ToolRegistry::new();
        registry
            .register(Arc::new(HeldWork {
                started: Arc::clone(&started),
                finished: Arc::new(tokio::sync::Semaphore::new(0)),
                release: Arc::new(std::sync::Mutex::new(gate)),
                held: Arc::clone(&self.held),
            }))
            .expect("extract registers");
        registry
            .register(Arc::new(GatedRead {
                invoked: Arc::clone(&self.invoked),
                gate: Arc::new(tokio::sync::Semaphore::new(0)),
            }))
            .expect("read registers");
        registry
            .register(Arc::new(CodeFace))
            .expect("code registers");
        Ok(
            ToolSession::new(registry, limits(), Box::new(())).with_code(Arc::new(
                InterruptScript {
                    started,
                    release: std::sync::Mutex::new(release),
                    invoked: Arc::clone(&self.invoked),
                },
            )),
        )
    }
}

/// At concurrency cap 1, blocking work keeps its call's permit after the
/// call is dropped: a following read is not dispatched until the work is
/// released, then runs. The dropped call is recorded as cancelled with no
/// digest.
///
/// # Panics
/// Panics when the permit frees before the work ends, the work never
/// receives it, or a record is lost or misreported.
#[tokio::test(flavor = "multi_thread")]
async fn interrupted_blocking_work_keeps_its_permit() {
    let invoked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let held = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let executor = executor(vec![code_call(), openai_text_response("done")]).with_toolset(
        Arc::new(InterruptToolset {
            invoked: Arc::clone(&invoked),
            held: Arc::clone(&held),
        }),
    );
    let mut call = agent(text_prompt(), &["fs.extract", "fs.read", "code.run"]);
    if let InlineableRef::Inline(spec) = &mut call.agent {
        spec.run_config.tool_concurrency_cap = Some(1);
    }
    let calls = ToolCallsOwner::default();
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        step_recording(&executor, &call, input("document", json!("x")), &calls),
    )
    .await
    .expect("the step ends")
    .expect("the step runs");
    assert_eq!(output.output, json!("done"));
    assert!(
        held.load(std::sync::atomic::Ordering::SeqCst),
        "the work holds the permit"
    );
    let records = calls.settled();
    assert_eq!(
        records[0].output_sha256,
        Some(Sha256Hex::digest(
            json!({"pending": true, "read": {"text": "/after"}})
                .to_string()
                .as_bytes()
        )),
        "the read waited for the work's permit: {records:?}"
    );
    let shape: Vec<_> = records.iter().map(|record| record.tool.clone()).collect();
    assert_eq!(
        shape,
        [
            BuiltinTool::CodeRun,
            BuiltinTool::FsExtract,
            BuiltinTool::FsRead
        ]
    );
    assert_eq!(
        (records[1].output_sha256, records[1].returned_bytes),
        (None, 0)
    );
    assert!(
        records[1]
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("cancelled")),
        "{records:?}"
    );
    assert_eq!(*invoked.lock().expect("invoked"), ["/after"]);
}

/// An OpenAI answer invoking `fs.extract` once.
///
/// # Panics
/// Panics when [`read_call`] carries no tool call.
fn extract_call() -> ProviderResponse {
    let ProviderResponse::OpenAiChatCompletion(mut response) = read_call() else {
        unreachable!("read_call is an OpenAI completion");
    };
    let call = &mut response.choices[0]
        .message
        .tool_calls
        .as_mut()
        .expect("calls")[0];
    call.function = routed("fs.extract", json!({"path": "/inputs/report.txt"}));
    ProviderResponse::OpenAiChatCompletion(response)
}

/// How a [`SettlingToolset`]'s held extraction starts and how the Agent ends
/// while it runs.
#[derive(Debug, Clone)]
enum Held {
    /// The model calls `fs_extract` directly and waits on it.
    Direct,
    /// A [`DropHeld`] program returns once the extraction starts.
    Returned,
    /// A [`DropHeld`] program stops the session with this host error once
    /// the extraction starts.
    Stopped(BlockError),
}

/// A `code.run` program that starts a nested [`HeldWork`] extraction, drops
/// it once its work has started, and returns or stops as its [`Held`] says.
struct DropHeld {
    /// Has a permit once the extraction's work has started; only peeked.
    started: Arc<tokio::sync::Semaphore>,
    /// Gains one permit as the program ends.
    ended: Arc<tokio::sync::Semaphore>,
    /// How the program ends.
    held: Held,
}

#[async_trait]
impl vala_verify_agent::CodeTool for DropHeld {
    /// Run the fixed program through `bridge`.
    ///
    /// # Errors
    /// Returns [`ToolError::Invocation`] caused by the [`Held::Stopped`]
    /// error.
    ///
    /// # Panics
    /// Panics when the extraction ends while held.
    async fn run(
        &self,
        _args: Value,
        bridge: vala_verify_agent::ToolBridge,
    ) -> Result<Value, ToolError> {
        let mut extract = Box::pin(bridge.call("fs.extract", json!({})));
        tokio::select! {
            ended = &mut extract => panic!("the extraction ended while held: {:?}", ended.map(vala_verify_agent::Delivery::deliver)),
            started = self.started.acquire() => drop(started.expect("started")),
        }
        drop(extract);
        self.ended.add_permits(1);
        match &self.held {
            Held::Stopped(error) => Err(ToolError::Invocation {
                detail: error.to_string(),
                cause: Some(Box::new(error.clone())),
            }),
            Held::Direct | Held::Returned => Ok(json!({})),
        }
    }
}

/// A toolset whose first session runs one [`HeldWork`] extraction, started
/// as its [`Held`] says, and settles only once that work ends; later
/// sessions start no work.
struct SettlingToolset {
    /// How the held extraction starts and the Agent ends.
    held: Held,
    /// Gains one permit when the held work starts; only peeked.
    started: Arc<tokio::sync::Semaphore>,
    /// Gains one permit when the held work ends.
    finished: Arc<tokio::sync::Semaphore>,
    /// Gains one permit when a settlement is first polled.
    awaited: Arc<tokio::sync::Semaphore>,
    /// Gains one permit when a [`DropHeld`] program ends.
    ended: Arc<tokio::sync::Semaphore>,
    /// Releases the held work.
    release: Arc<std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
    /// The first session's deadline.
    deadline: std::sync::Mutex<Option<Instant>>,
    /// Resolves once the first session's settlement completes, or fails
    /// once it is dropped before completing.
    settled: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    /// For each session after the first, whether the held work had ended
    /// when it opened.
    reopened: Arc<std::sync::Mutex<Vec<bool>>>,
    /// Sessions opened.
    opens: std::sync::atomic::AtomicUsize,
}

impl SettlingToolset {
    /// A toolset holding its first extraction until `release` sends.
    fn new(held: Held, release: std::sync::mpsc::Receiver<()>) -> Self {
        Self {
            held,
            started: Arc::new(tokio::sync::Semaphore::new(0)),
            finished: Arc::new(tokio::sync::Semaphore::new(0)),
            awaited: Arc::new(tokio::sync::Semaphore::new(0)),
            ended: Arc::new(tokio::sync::Semaphore::new(0)),
            release: Arc::new(std::sync::Mutex::new(release)),
            deadline: std::sync::Mutex::new(None),
            settled: std::sync::Mutex::new(None),
            reopened: Arc::new(std::sync::Mutex::new(Vec::new())),
            opens: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// The first session's deadline.
    ///
    /// # Panics
    /// Panics before the first session opens or when the lock is poisoned.
    fn deadline(&self) -> Instant {
        self.deadline
            .lock()
            .expect("deadline")
            .expect("the first session opened")
    }

    /// Take the first session's settlement signal.
    ///
    /// # Panics
    /// Panics before the first session opens, once taken, or when the lock
    /// is poisoned.
    fn settled(&self) -> tokio::sync::oneshot::Receiver<()> {
        self.settled
            .lock()
            .expect("settled")
            .take()
            .expect("the first session opened")
    }
}

#[async_trait]
impl AgentToolset for SettlingToolset {
    /// Open a session over the held extraction, recording whether earlier
    /// work had ended.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the empty registry refuses a tool or a lock is poisoned.
    async fn open(
        &self,
        _id: &TaskId,
        _workspace: &BTreeMap<String, CallInput>,
        deadline: Instant,
        _tools: &[BuiltinTool],
        _sources: &[wyrd_spec::card::agent::McpSelection],
        _producer: Option<&Producer>,
    ) -> Result<ToolSession, BlockError> {
        let first = self.opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        let done = if first {
            *self.deadline.lock().expect("deadline") = Some(deadline);
            let (done, settled) = tokio::sync::oneshot::channel();
            *self.settled.lock().expect("settled") = Some(settled);
            Some(done)
        } else {
            self.reopened
                .lock()
                .expect("reopened")
                .push(self.finished.available_permits() > 0);
            None
        };
        let registry = ToolRegistry::new();
        registry
            .register(Arc::new(HeldWork {
                started: Arc::clone(&self.started),
                finished: Arc::clone(&self.finished),
                release: Arc::clone(&self.release),
                held: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }))
            .expect("extract registers");
        if !matches!(self.held, Held::Direct) {
            registry
                .register(Arc::new(CodeFace))
                .expect("code registers");
        }
        let awaited = Arc::clone(&self.awaited);
        let finished = Arc::clone(&self.finished);
        let session =
            ToolSession::new(registry, limits(), Box::new(())).with_settlement(async move {
                awaited.add_permits(1);
                if let Some(done) = done {
                    drop(finished.acquire().await.expect("finished"));
                    done.send(()).ok();
                }
            });
        Ok(match self.held {
            Held::Direct => session,
            Held::Returned | Held::Stopped(_) => session.with_code(Arc::new(DropHeld {
                started: Arc::clone(&self.started),
                ended: Arc::clone(&self.ended),
                held: self.held.clone(),
            })),
        })
    }
}

/// An executor over the `responses` script whose built-ins are `toolset`.
fn settling_executor(
    responses: Vec<ProviderResponse>,
    toolset: &Arc<SettlingToolset>,
) -> (AgentExecutor, MockProvider) {
    let mock = MockProvider::new(ProviderName::OpenAi);
    for response in responses {
        mock.push_response(response);
    }
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(mock.clone()));
    let executor = AgentExecutor::new(
        Arc::new(providers),
        Arc::new(NoRegistry),
        Arc::new(NoRegistry),
    )
    .with_toolset(Arc::clone(toolset) as Arc<dyn AgentToolset>);
    (executor, mock)
}

/// The one cancelled `fs.extract` record among `records`.
///
/// # Panics
/// Panics when there is not exactly one extraction, or it returned a value
/// or is not recorded as cancelled.
fn cancelled_extraction(
    label: &str,
    records: &[wyrd_spec::verification::execution::ToolCallRecord],
) {
    let extracts: Vec<_> = records
        .iter()
        .filter(|record| record.tool == BuiltinTool::FsExtract)
        .collect();
    let [extract] = extracts.as_slice() else {
        panic!("{label}: one extraction: {records:?}");
    };
    assert_eq!(
        (extract.output_sha256, extract.returned_bytes),
        (None, 0),
        "{label}"
    );
    assert!(
        extract
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("cancelled")),
        "{label}: {extract:?}"
    );
}

/// An attempt's host work settles before the engine retries the step or
/// produces its result, whether the step's `timeout_seconds` ends the
/// attempt while the Agent is running or after a host stop ended it early.
///
/// Each case starts an extraction held past the one-second attempt timeout.
/// Timed out while the model waits on it, the engine must await the
/// attempt's settlement while the work is held; once released, with one
/// retry a new session opens only after the old work ended and the step
/// succeeds, and with none the step fails as timed out with no further
/// model call. Stopped earlier by a `code.run` host error with the work
/// still running, the settlement must survive the attempt timeout instant
/// and the engine must not advance; once released, the stop keeps its own
/// classification, a failed step or a busy execution, and is not retried as
/// a timeout. Every result keeps the interrupted call as cancelled with no
/// digest.
///
/// # Panics
/// Panics when the engine retries or produces a result while the work is
/// held, the settlement is dropped or ends early, a new session overlaps
/// the old work, or the outcome or records differ.
#[tokio::test(flavor = "multi_thread")]
async fn timed_out_attempt_settles_before_retry_or_result() {
    use wyrd_spec::verification::execution::StepStatus;

    let limit = BlockError::Terminal {
        reason: "code.run exceeded its operation deadline".to_owned(),
    };
    let busy = BlockError::Busy {
        reason: "no worker".to_owned(),
    };
    for (retries, held) in [
        (1, Held::Direct),
        (0, Held::Direct),
        (1, Held::Stopped(limit)),
        (1, Held::Stopped(busy)),
    ] {
        let label = format!("retries {retries}, {held:?}");
        let (release, gate) = std::sync::mpsc::channel();
        let toolset = Arc::new(SettlingToolset::new(held.clone(), gate));
        let mut responses = vec![match held {
            Held::Direct => extract_call(),
            Held::Returned | Held::Stopped(_) => code_call(),
        }];
        if retries > 0 && matches!(held, Held::Direct) {
            responses.push(openai_text_response("done"));
        }
        let (executor, mock) = settling_executor(responses, &toolset);
        let tools: &[&str] = match held {
            Held::Direct => &["fs.extract"],
            Held::Returned | Held::Stopped(_) => &["fs.extract", "code.run"],
        };
        let mut action = bound(Action::Agent(agent(text_prompt(), tools)));
        action["inputs"] = json!({"document": "inputs.document"});
        let mut engine = tokio::spawn(run_engine(
            executor,
            json!({
                "inputs": {"document": {"type": "json"}},
                "steps": [{"id": "draft", "action": action, "retries": retries, "timeout_seconds": 1}],
                "requirements": [{"id": "drafted", "statement": "Drafted", "check": {
                    "kind": "assert", "path": "steps.draft.output", "operator": "is_not_null"
                }}]
            }),
        ));
        tokio::select! {
            ended = &mut engine => panic!("{label}: ended before the work started: {ended:?}"),
            started = toolset.started.acquire() => drop(started.expect("the work starts")),
        }
        tokio::select! {
            ended = &mut engine => panic!("{label}: advanced while the work was held: {ended:?}"),
            awaited = toolset.awaited.acquire() => awaited.expect("awaited").forget(),
        }
        if let Held::Stopped(_) = held {
            let deadline = toolset.deadline();
            assert_eq!(
                toolset.ended.available_permits(),
                1,
                "{label}: the Agent stopped first"
            );
            assert!(
                Instant::now() < deadline,
                "{label}: stopped before the attempt timeout"
            );
            let mut settled = toolset.settled();
            tokio::select! {
                ended = &mut engine => panic!("{label}: advanced while the work was held: {ended:?}"),
                settled = &mut settled => panic!(
                    "{label}: the settlement {} while the work was held",
                    if settled.is_ok() { "ended" } else { "was dropped" }
                ),
                () = tokio::time::sleep_until(deadline + Duration::from_secs(1)) => {}
            }
        }
        assert_eq!(
            toolset.opens.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{label}: no new session before settlement"
        );
        release.send(()).expect("the work waits for release");
        let outcome = engine.await.expect("the engine task runs");
        assert_eq!(mock.remaining(), 0, "{label}: the script is spent");
        if let Held::Stopped(BlockError::Busy { reason }) = &held {
            assert!(
                matches!(&outcome, Err(EngineError::Busy(busy)) if busy == reason),
                "{label}: {outcome:?}"
            );
            assert_eq!(toolset.opens.load(std::sync::atomic::Ordering::SeqCst), 1);
            continue;
        }
        let outcome = outcome.expect("the execution settles");
        let step = &outcome.steps[0];
        match &held {
            Held::Direct if retries > 0 => {
                assert_eq!(step.status, StepStatus::Succeeded, "{label}: {step:?}");
                assert_eq!(step.attempts, 2, "{label}: {step:?}");
                assert_eq!(
                    *toolset.reopened.lock().expect("reopened"),
                    [true],
                    "{label}: the retry opened only after the old work ended"
                );
            }
            Held::Direct => {
                assert_eq!(step.status, StepStatus::Failed, "{label}: {step:?}");
                assert!(
                    step.reason
                        .as_deref()
                        .is_some_and(|reason| reason.contains("timed out")),
                    "{label}: {step:?}"
                );
                assert_eq!(toolset.opens.load(std::sync::atomic::Ordering::SeqCst), 1);
            }
            Held::Returned | Held::Stopped(_) => {
                assert_eq!(step.status, StepStatus::Failed, "{label}: {step:?}");
                assert_eq!(step.attempts, 1, "{label}: a stop is not retried: {step:?}");
                assert_eq!(
                    step.reason.as_deref(),
                    Some("code.run exceeded its operation deadline"),
                    "{label}: the stop keeps its classification"
                );
                assert_eq!(toolset.opens.load(std::sync::atomic::Ordering::SeqCst), 1);
            }
        }
        cancelled_extraction(&label, &step.tool_calls);
    }
}

/// An Agent check's host work settles before the engine judges the
/// requirement, whether the check returns an answer or a host stop ends it.
///
/// A `code.run` program drops a held extraction once it starts; the check
/// then answers a failed judgment, or its session stops with a terminal host
/// error. Either way the engine must await the check's settlement while
/// the work is held and must not produce the requirement until release;
/// then the failure or the inconclusive stop is judged with the interrupted
/// call recorded as cancelled with no digest.
///
/// # Panics
/// Panics when the engine produces a result while the work is held, the
/// check returns only after the work ends, or the judgment or records
/// differ.
#[tokio::test(flavor = "multi_thread")]
async fn agent_check_settles_before_result() {
    use wyrd_spec::verification::execution::RequirementOutcome;

    let limit = BlockError::Terminal {
        reason: "code.run exceeded its operation deadline".to_owned(),
    };
    for held in [Held::Returned, Held::Stopped(limit)] {
        let label = format!("{held:?}");
        let (release, gate) = std::sync::mpsc::channel();
        let toolset = Arc::new(SettlingToolset::new(held.clone(), gate));
        let mut responses = vec![code_call()];
        if let Held::Returned = held {
            responses.push(openai_text_response(
                &json!({"outcome": "failed", "reason": "judged", "citations": []}).to_string(),
            ));
        }
        let (executor, mock) = settling_executor(responses, &toolset);
        let mut judge = named_judge(json!("verdict"));
        if let InlineableRef::Inline(spec) = &mut judge.agent {
            spec.tool_names = vec!["fs.extract".to_owned(), "code.run".to_owned()];
        }
        let mut engine = tokio::spawn(run_engine(
            executor,
            json!({
                "inputs": {"document": {"type": "json"}},
                "requirements": [{"id": "grounded", "statement": "Grounded", "check": bound(Check::Agent(judge.into()))}]
            }),
        ));
        tokio::select! {
            ended = &mut engine => panic!("{label}: ended before the work started: {ended:?}"),
            started = toolset.started.acquire() => drop(started.expect("the work starts")),
        }
        tokio::select! {
            ended = &mut engine => panic!("{label}: judged while the work was held: {ended:?}"),
            awaited = toolset.awaited.acquire() => awaited.expect("awaited").forget(),
        }
        assert_eq!(
            toolset.ended.available_permits(),
            1,
            "{label}: the check returned while the work was held"
        );
        assert!(
            !engine.is_finished(),
            "{label}: judged while the work was held"
        );
        release.send(()).expect("the work waits for release");
        let outcome = engine
            .await
            .expect("the engine task runs")
            .expect("the execution settles");
        assert_eq!(mock.remaining(), 0, "{label}: the script is spent");
        let requirement = &outcome.requirements[0];
        if let Held::Stopped(BlockError::Terminal { reason }) = &held {
            assert_eq!(
                requirement.result.outcome,
                RequirementOutcome::Inconclusive,
                "{label}: {requirement:?}"
            );
            assert_eq!(&requirement.result.reason, reason, "{label}");
        } else {
            assert_eq!(
                requirement.result.outcome,
                RequirementOutcome::Failed,
                "{label}: {requirement:?}"
            );
            assert_eq!(requirement.result.reason, "judged", "{label}");
        }
        cancelled_extraction(&label, &requirement.tool_calls);
    }
}

/// A writable built-in double recording the provider call ID of each
/// invocation, `None` for a call outside any provider call.
struct WriteFace {
    /// The built-in it stands for.
    tool: BuiltinTool,
    /// Every invocation's call ID, in order.
    invoked: Arc<std::sync::Mutex<Vec<Option<String>>>>,
}

#[async_trait]
impl AgentTool for WriteFace {
    /// The built-in wire name.
    fn name(&self) -> &str {
        self.tool.as_str()
    }

    /// A fixed description.
    fn description(&self) -> &'static str {
        "write"
    }

    /// Any object.
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Any object.
    fn output_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Record a call without a provider call ID.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the record lock is poisoned.
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        self.invoked.lock().expect("invoked").push(None);
        Ok(json!({}))
    }

    /// Record provider call `call_id`.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the record lock is poisoned.
    async fn invoke_call(&self, call_id: &str, _args: Value) -> Result<Value, ToolError> {
        self.invoked
            .lock()
            .expect("invoked")
            .push(Some(call_id.to_owned()));
        Ok(json!({}))
    }
}

/// A `code.run` program requesting `fs.write` and `publish` and returning
/// each outcome's stable code or value.
struct WritingScript;

#[async_trait]
impl vala_verify_agent::CodeTool for WritingScript {
    /// Request both writable tools through `bridge`.
    ///
    /// # Errors
    /// Never fails; refusals are part of the result.
    async fn run(
        &self,
        _args: Value,
        bridge: vala_verify_agent::ToolBridge,
    ) -> Result<Value, ToolError> {
        let mut outcomes = Vec::new();
        for name in ["fs.write", "publish"] {
            outcomes.push(match bridge.call(name, json!({"path": "/work/a"})).await {
                Ok(delivery) => delivery.deliver(),
                Err(error) => json!(wyrd_spec::error::WyrdError::from(&error).code()),
            });
        }
        Ok(json!(outcomes))
    }
}

/// A toolset declaring `fs.write`, `publish`, and `code.run` through
/// [`WritingScript`], recording the writable calls in `invoked`.
struct WritingToolset {
    /// Every writable invocation's call ID.
    invoked: Arc<std::sync::Mutex<Vec<Option<String>>>>,
}

#[async_trait]
impl AgentToolset for WritingToolset {
    /// Open a session over the writable doubles and [`WritingScript`].
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the empty registry refuses a tool.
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
        for tool in [BuiltinTool::FsWrite, BuiltinTool::Publish] {
            registry
                .register(Arc::new(WriteFace {
                    tool,
                    invoked: Arc::clone(&self.invoked),
                }))
                .expect("writable tool registers");
        }
        registry
            .register(Arc::new(CodeFace))
            .expect("code registers");
        Ok(ToolSession::new(registry, limits(), Box::new(())).with_code(Arc::new(WritingScript)))
    }
}

/// The model's `publish` call reaches its tool under the provider call ID
/// it was made with, while code requesting the declared `fs.write` and
/// `publish` is refused as not in the Agent and never invokes either, so a
/// nested call can neither write nor publish.
///
/// # Panics
/// Panics when the model call loses its call ID, a nested writable call is
/// invoked or refused with another code, or the records disagree.
#[tokio::test(flavor = "multi_thread")]
async fn nested_calls_refuse_writable_tools_and_model_calls_keep_their_call_id() {
    let ProviderResponse::OpenAiChatCompletion(mut publish) = read_call() else {
        unreachable!("read_call is an OpenAI completion");
    };
    let call = &mut publish.choices[0]
        .message
        .tool_calls
        .as_mut()
        .expect("calls")[0];
    call.function = routed("publish", json!({"path": "/inputs/report.txt"}));
    let invoked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let executor = executor(vec![
        ProviderResponse::OpenAiChatCompletion(publish),
        code_call(),
        openai_text_response("done"),
    ])
    .with_toolset(Arc::new(WritingToolset {
        invoked: Arc::clone(&invoked),
    }));
    let calls = ToolCallsOwner::default();
    let output = step_recording(
        &executor,
        &agent(text_prompt(), &["fs.write", "publish", "code.run"]),
        input("document", json!("x")),
        &calls,
    )
    .await
    .expect("the step runs");
    assert_eq!(output.output, json!("done"));
    assert_eq!(
        *invoked.lock().expect("invoked"),
        [Some("call_1".to_owned())],
        "only the model's publish ran, under its provider call ID"
    );
    let records = calls.settled();
    let shape: Vec<_> = records
        .iter()
        .map(|record| (record.tool.clone(), record.recipient))
        .collect();
    assert_eq!(
        shape,
        [
            (BuiltinTool::Publish.into(), ToolRecipient::Model),
            (BuiltinTool::CodeRun.into(), ToolRecipient::Model),
        ],
        "refused nested requests are not recorded"
    );
    let refused = json!([
        "WYRD_AGENT_404_TOOL_NOT_IN_AGENT",
        "WYRD_AGENT_404_TOOL_NOT_IN_AGENT"
    ]);
    assert_eq!(
        records[1].output_sha256,
        Some(Sha256Hex::digest(refused.to_string().as_bytes())),
        "code saw both writable tools refused"
    );
}
