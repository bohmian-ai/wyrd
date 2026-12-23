//! IO-free engine behavior over scripted executors and in-memory evidence.
//!
//! Time is paused, so a block that waits forever makes its timeout or the
//! execution deadline fire at once instead of sleeping; overlap is proven
//! with barriers that only open when blocks really run together.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::TimeZone as _;
use serde_json::json;
use tokio::sync::{Barrier, Notify};
use wyrd_spec::vala::ids::{SpanId, TraceId};
use wyrd_spec::vala::trace::{InstrumentationScope, Resource, SpanKind, SpanRecord, SpanStatus};
use wyrd_spec::verification::DriftWindow;
use wyrd_spec::verification::PublicationName;
use wyrd_spec::verification::execution::{
    ApprovalStatus, ExecutedRequirement, Locator, Producer, ProducerInvocation,
    PublicationCollection, Speculation, Verdict,
};

use super::*;
use crate::InMemoryTraceSource;
use crate::blocks::{ToolLimits, ToolSession};
use wyrd_spec::verification::state::InvocationRecord;

mod protected_execution;

/// A referenced rule retains the native judgment for dependent checks.
#[test]
fn referenced_requirement_preserves_native_reason() {
    let spec: VerifierSpec = serde_json::from_value(json!({
        "requirements": [{
            "id": "judge",
            "requirement": {"kind":"Requirement", "name":"rule", "version":"1.0.0"},
            "check": {"kind":"assert", "path":"inputs.answer", "operator":"is_not_null"}
        }],
        "inputs":{"answer":{"type":"json"}}
    }))
    .expect("verifier");
    let judgment = Judged::bare(RequirementOutcome::Failed, "native explanation".into()).report(
        &spec,
        (None, 0),
        (None, None),
    );
    assert_eq!(judgment.result.reason, "native explanation");
}

/// A downstream check sees the same reason for an inline and a pinned rule.
#[tokio::test]
async fn referenced_verdict_matches_inline() {
    let body = json!({
        "inputs":{"answer":{"type":"json"}},
        "steps":[
            {"id":"draft", "action":code_action(json!({})),
             "requirements":[{"id":"first", "statement":"Answer is one",
                "check":{"kind":"assert", "path":"inputs.answer", "operator":"equals", "expected":1}}]},
            {"id":"review", "depends_on":["draft"], "action":code_action(json!({"reason":"steps.draft.requirements.first.reason"})),
             "requirements":[{"id":"second", "statement":"Reason is preserved",
                "check":{"kind":"assert", "path":"steps.review.output", "operator":"is_not_null"}}]}
        ]
    });
    let script = Arc::new(Script::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 1);
    let inline = verifier(body);
    let mut pinned = (*inline).clone();
    pinned.steps[0].requirements[0].requirement = Some(
        serde_json::from_value(json!({
            "kind":"Requirement", "name":"answer-rule", "version":"1.0.0"
        }))
        .expect("rule reference"),
    );
    let a = run(&engine, &inline, json!({"answer":1}))
        .await
        .expect("inline");
    let inline_mount = script.mounts.lock().expect("mounts")["review"].clone();
    let b = run(&engine, &Arc::new(pinned), json!({"answer":1}))
        .await
        .expect("pinned");
    assert_eq!(
        inline_mount,
        script.mounts.lock().expect("mounts")["review"]
    );
    assert_eq!(outcomes(&a.value), outcomes(&b.value));
    assert_eq!(
        requirement(&b.value, "second").outcome,
        RequirementOutcome::Passed
    );
    assert_eq!(
        requirement(&a.value, "first").reason,
        requirement(&b.value, "first").reason
    );
}

/// One finished one-second span named `name` in `trace`.
///
/// Rebuilds a complete [`SpanRecord`] fixed at 2026-06-10 12:00:00-12:00:01
/// UTC with an OK status and one `gen_ai.system` attribute, so trace checks
/// read a deterministic span through the in-memory trace source.
///
/// # Panics
/// Panics when either static timestamp is not a single valid UTC instant,
/// which would mean the fixture literals themselves are wrong.
fn span(trace: TraceId, span: SpanId, name: &str) -> SpanRecord {
    let start_time = chrono::Utc
        .with_ymd_and_hms(2026, 6, 10, 12, 0, 0)
        .single()
        .expect("static timestamp is valid");
    let end_time = chrono::Utc
        .with_ymd_and_hms(2026, 6, 10, 12, 0, 1)
        .single()
        .expect("static timestamp is valid");
    let mut attributes = serde_json::Map::new();
    attributes.insert("gen_ai.system".to_owned(), json!("wyrd-test"));
    SpanRecord {
        trace_id: trace,
        span_id: span,
        parent_span_id: None,
        flags: 0,
        trace_state: String::new(),
        name: name.to_owned(),
        kind: SpanKind::Internal,
        start_time,
        end_time,
        duration_ms: 1000,
        status: SpanStatus::Ok,
        attributes,
        dropped_attributes_count: 0,
        events: Vec::new(),
        dropped_events_count: 0,
        links: Vec::new(),
        dropped_links_count: 0,
        scope: InstrumentationScope {
            name: "vala-verify-test".to_owned(),
            version: None,
            attributes: serde_json::Map::new(),
        },
        resource: Resource {
            service_name: "verify-test".to_owned(),
            service_namespace: None,
            service_version: None,
            service_instance_id: None,
            attributes: serde_json::Map::new(),
        },
    }
}

/// What a scripted block does when called.
enum Behavior {
    /// Return an admitted output with a known allocation.
    Charged(wyrd_runtime::resources::ByteLedger),
    /// Return these errors on successive attempts, then this output.
    Attempts(Vec<BlockError>, Value),
    /// Wait for every sibling at the barrier, then return this output.
    Together(Arc<Barrier>, Value),
    /// Never finish; notify when the call is dropped.
    Hang(Arc<Notify>),
    /// Start host work that outlives the call, registering its settlement
    /// with the invocation, then never finish; the work ends once its
    /// release is signalled and then records `settled`.
    Settling(Arc<HeldWork>),
    /// Panic with this message.
    Panic(&'static str),
    /// Refuse capacity on the first attempt of an item in `busy`; else
    /// wait `delays[item]` seconds (none when absent), record
    /// `done:<call>`, then fail terminally when the item is in `fail`, or
    /// return the call's inputs as one JSON object.
    Echo {
        /// Seconds each item waits, by item index (0 without fanout).
        delays: Vec<u64>,
        /// Items that fail.
        fail: Vec<u32>,
        /// Items whose first attempt is refused capacity.
        busy: Vec<u32>,
    },
    /// Spend `first` tool requests of `limit` and then be refused capacity
    /// on the first attempt; on later attempts, spend requests until the
    /// allowance refuses one and return how many were admitted.
    Spends {
        /// Requests the refused first attempt spends.
        first: u32,
        /// The invocation's request allowance.
        limit: u32,
    },
}

/// The log label of one call: its block ID, then `[item]` and `#iteration`
/// when the call has them.
fn label<B>(call: &BlockCall<'_, B>) -> String {
    let item = call
        .item_index
        .map(|item| format!("[{item}]"))
        .unwrap_or_default();
    let iteration = call
        .iteration_index
        .map(|iteration| format!("#{iteration}"))
        .unwrap_or_default();
    format!("{}{item}{iteration}", call.id.as_str())
}

/// Host work a [`Behavior::Settling`] call starts and the test ends.
#[derive(Default)]
struct HeldWork {
    /// Signalled by the test to end the work.
    release: Notify,
    /// Set once the work has ended.
    settled: std::sync::atomic::AtomicBool,
}

impl HeldWork {
    /// Whether the work has ended.
    fn settled(&self) -> bool {
        self.settled.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Notifies when the hanging call that owns it is dropped.
struct DropSignal(Arc<Notify>);

impl Drop for DropSignal {
    /// Signal that the engine cancelled the call.
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

/// Scripted action and check executor recording every call in order.
#[derive(Default)]
struct Script {
    /// Action behavior by step ID; unscripted steps output `{}`.
    actions: HashMap<&'static str, Behavior>,
    /// Check result by requirement ID; unscripted checks error.
    checks: HashMap<&'static str, Result<CheckOutput, BlockError>>,
    /// Judge the resolved candidate against its document instead of a fixed response.
    judge_candidate: bool,
    /// Checks that wait for their signal before returning their result.
    held: HashMap<&'static str, Arc<Notify>>,
    /// `action:<id>` / `check:<id>` in call order.
    log: Mutex<Vec<String>>,
    /// Attempts made per step.
    attempts: Mutex<HashMap<String, usize>>,
    /// Each call's workspace by block ID.
    mounts: Mutex<HashMap<String, BTreeMap<String, CallInput>>>,
}

impl Script {
    /// The calls made so far.
    ///
    /// # Panics
    /// Panics when a recording call panicked while holding the log lock.
    fn calls(&self) -> Vec<String> {
        self.log.lock().expect("log").clone()
    }

    /// Record one call.
    ///
    /// # Panics
    /// Panics when another recording call panicked while holding the log
    /// lock.
    fn record(&self, entry: String) {
        self.log.lock().expect("log").push(entry);
    }

    /// Record one call's workspace.
    ///
    /// # Panics
    /// Panics when another recording call panicked while holding the
    /// mounts lock.
    fn mount(&self, id: &TaskId, workspace: &BTreeMap<String, CallInput>) {
        self.mounts
            .lock()
            .expect("mounts")
            .insert(id.as_str().to_owned(), workspace.clone());
    }
}

#[async_trait]
impl ActionExecutor for Script {
    /// Run the step's scripted behavior.
    ///
    /// # Errors
    /// Returns the scripted error of the current attempt.
    ///
    /// # Panics
    /// Panics when another call panicked while holding the log or attempts
    /// lock, and with the scripted message for a `Panic` step.
    ///
    /// # Cancellation
    /// A `Together` call waits at its barrier and a `Hang` call never
    /// finishes; dropping either is safe, and a dropped `Hang` call notifies
    /// its signal.
    async fn execute(&self, call: BlockCall<'_, Action>) -> Result<ActionOutput, BlockError> {
        let id = call.id.as_str().to_owned();
        let label = label(&call);
        self.record(format!("action:{label}"));
        self.mount(call.id, &call.workspace);
        let attempt = {
            let mut attempts = self.attempts.lock().expect("attempts");
            let count = attempts.entry(label.clone()).or_default();
            *count += 1;
            *count - 1
        };
        let output = |output: &Value| ActionOutput {
            output: output.clone().into(),
            provenance: None,
        };
        match self.actions.get(id.as_str()) {
            None => Ok(output(&json!({}))),
            Some(Behavior::Charged(ledger)) => {
                let memory = ledger.try_charge(128).expect("scripted output fits");
                Ok(ActionOutput {
                    output: Retained {
                        value: Value::String("x".repeat(128)),
                        memory: Some(memory),
                    },
                    provenance: None,
                })
            }
            Some(Behavior::Attempts(errors, value)) => match errors.get(attempt) {
                Some(error) => Err(error.clone()),
                None => Ok(output(value)),
            },
            Some(Behavior::Together(barrier, value)) => {
                barrier.wait().await;
                Ok(output(value))
            }
            Some(Behavior::Hang(dropped)) => {
                let _signal = DropSignal(Arc::clone(dropped));
                std::future::pending().await
            }
            Some(Behavior::Settling(work)) => {
                let work = Arc::clone(work);
                let session = ToolSession::new(
                    skald_tool::ToolRegistry::new(),
                    ToolLimits {
                        max_result_bytes: 1024,
                        max_argument_bytes: 1024,
                        max_calls: 1,
                    },
                    Box::new(()),
                )
                .with_settlement(async move {
                    work.release.notified().await;
                    work.settled
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                });
                session.register_with(&call.tool_calls);
                std::future::pending().await
            }
            Some(Behavior::Panic(message)) => panic!("{message}"),
            Some(Behavior::Spends { first, limit }) => {
                if attempt == 0 {
                    for _ in 0..*first {
                        assert!(call.tool_calls.spend(*limit), "the first attempt spends");
                    }
                    return Err(BlockError::Busy {
                        reason: "no worker".to_owned(),
                    });
                }
                let mut admitted = 0_u32;
                while call.tool_calls.spend(*limit) {
                    admitted += 1;
                }
                Ok(output(&json!(admitted)))
            }
            Some(Behavior::Echo { delays, fail, busy }) => {
                let item = call.item_index.unwrap_or(0);
                if attempt == 0 && busy.contains(&item) {
                    return Err(BlockError::Busy {
                        reason: format!("item {item} found no worker"),
                    });
                }
                let delay = delays.get(item as usize).copied().unwrap_or(0);
                tokio::time::sleep(Duration::from_secs(delay)).await;
                self.record(format!("done:{label}"));
                if fail.contains(&item) {
                    return Err(BlockError::Terminal {
                        reason: format!("item {item} failed"),
                    });
                }
                let inputs = call
                    .inputs
                    .iter()
                    .map(|(name, input)| (name.clone(), json(input).into_owned()))
                    .collect();
                Ok(output(&Value::Object(inputs)))
            }
        }
    }
}

#[async_trait]
impl CheckExecutor for Script {
    /// Return the requirement's scripted result, after its signal when it
    /// is held.
    ///
    /// # Errors
    /// Returns the scripted error, or a terminal error when unscripted.
    ///
    /// # Panics
    /// Panics when another call panicked while holding the log lock.
    ///
    /// # Cancellation
    /// A held call waits for its signal; dropping it is safe.
    async fn execute(&self, call: BlockCall<'_, Check>) -> Result<CheckOutput, BlockError> {
        self.record(format!("check:{}", label(&call)));
        self.mount(call.id, &call.workspace);
        if let Some(signal) = self.held.get(call.id.as_str()) {
            signal.notified().await;
        }
        if self.judge_candidate {
            let citations = if json(&call.inputs["answer"]) == json(&call.inputs["document"]) {
                json!([{"slot":"document"}])
            } else {
                json!([])
            };
            return Ok(verdict(VerificationVerdict::Passed, citations));
        }
        self.checks
            .get(call.id.as_str())
            .cloned()
            .unwrap_or_else(|| {
                Err(BlockError::Terminal {
                    reason: "unscripted check".to_owned(),
                })
            })
    }
}

/// A validated Verifier.
///
/// # Panics
/// Panics when `body` is not a valid Verifier spec.
fn verifier(body: Value) -> Arc<VerifierSpec> {
    let spec: VerifierSpec = serde_json::from_value(body).expect("Verifier");
    spec.validate().expect("valid Verifier");
    Arc::new(spec)
}

/// An engine over `script`, `traces`, and a concurrency bound.
///
/// # Panics
/// Panics when `concurrency` is zero or exceeds the semaphore's permit
/// limit.
fn engine(
    script: &Arc<Script>,
    traces: InMemoryTraceSource,
    concurrency: usize,
) -> VerificationEngine {
    VerificationEngine::new(
        Arc::clone(script) as Arc<dyn ActionExecutor>,
        Arc::clone(script) as Arc<dyn CheckExecutor>,
        Arc::new(traces),
        NonZeroUsize::new(concurrency).expect("positive"),
    )
}

/// Run `spec` with JSON inputs and a 60-second deadline.
///
/// Each key of the `inputs` object becomes a JSON evidence slot.
///
/// # Errors
/// Returns the engine's [`EngineError`] unchanged, including
/// [`EngineError::DeadlineExceeded`] once the 60-second deadline passes,
/// which cancels the running blocks.
///
/// # Panics
/// Panics when `inputs` is not an object or a key is not a valid slot name.
async fn run(
    engine: &VerificationEngine,
    spec: &Arc<VerifierSpec>,
    inputs: Value,
) -> Result<Retained<ExecutedOutcome>, EngineError> {
    let evidence = inputs
        .as_object()
        .expect("object")
        .iter()
        .map(|(slot, value)| {
            (
                SlotName::new(slot).expect("slot"),
                InputDeclaration::Json {
                    value: value.clone(),
                },
            )
        })
        .collect();
    engine
        .run(
            Arc::clone(spec),
            evidence,
            Instant::now() + Duration::from_secs(60),
        )
        .await
}

/// Outcome and reason of each requirement by ID.
fn outcomes(outcome: &ExecutedOutcome) -> BTreeMap<&str, RequirementOutcome> {
    outcome
        .requirements
        .iter()
        .map(|requirement| (requirement.result.id.as_str(), requirement.result.outcome))
        .collect()
}

/// The result of one requirement.
///
/// # Panics
/// Panics when `outcome` has no requirement `id`.
fn requirement<'a>(outcome: &'a ExecutedOutcome, id: &str) -> &'a RequirementResult {
    &recorded(outcome, id).result
}

/// The recorded requirement, check and provenance included.
///
/// # Panics
/// Panics when `outcome` has no requirement `id`.
fn recorded<'a>(outcome: &'a ExecutedOutcome, id: &str) -> &'a ExecutedRequirement {
    outcome
        .requirements
        .iter()
        .find(|requirement| requirement.result.id.as_str() == id)
        .expect("requirement result")
}

/// The result of one step.
///
/// # Panics
/// Panics when `outcome` has no step `id`.
fn step<'a>(outcome: &'a ExecutedOutcome, id: &str) -> &'a StepResult {
    outcome
        .steps
        .iter()
        .find(|result| result.id.as_str() == id)
        .expect("step result")
}

/// A code check over `inputs`.
fn code_check(inputs: Value) -> Value {
    json!({"kind": "code", "entrypoint": "check", "source": {"inline": "def check(**kw): pass"}, "inputs": inputs})
}

/// A code action over `inputs`.
fn code_action(inputs: Value) -> Value {
    json!({"kind": "code", "entrypoint": "run", "source": {"inline": "def run(**kw): pass"}, "inputs": inputs})
}

/// A scripted Verdict.
///
/// # Panics
/// Panics when `citations` is not a JSON array of valid citations.
fn verdict(outcome: VerificationVerdict, citations: Value) -> CheckOutput {
    CheckOutput {
        verdict: Verdict {
            outcome,
            reason: "scripted".to_owned(),
            citations: serde_json::from_value(citations).expect("citations"),
            data: None,
        },
        actual: None,
        detail: None,
        provenance: None,
        consumed: std::collections::BTreeSet::new(),
    }
}

/// A no-step Verifier judges declared inputs: a failed assertion is a
/// normal result with its actual value, an incomparable value is
/// inconclusive rather than failed, and trace checks read declared trace
/// evidence, including a trace that cannot be found.
///
/// # Panics
/// Panics when an outcome, actual value, or verdict differs.
#[tokio::test(start_paused = true)]
async fn no_step_verifier_judges_inputs_and_traces() {
    let trace = TraceId::from_hex("0af7651916cd43dd8448eb211c80319c").expect("trace");
    let absent = TraceId::from_hex("1af7651916cd43dd8448eb211c80319c").expect("trace");
    let traces = InMemoryTraceSource::new();
    traces
        .insert(
            trace,
            vec![span(
                trace,
                SpanId::from_hex("b7ad6b7169203331").expect("span id"),
                "retrieve",
            )],
        )
        .await;
    let assert = |path: &str, operator: &str, expected: Value| json!({"kind": "assert", "path": path, "operator": operator, "expected": expected});
    let trace_check = |slot: &str, expected: &str| json!({"kind": "trace", "on": format!("inputs.{slot}"), "span_selector": "$.spans[0].name", "operator": "equals", "expected": expected});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}, "trace": {"type": "trace"}, "lost": {"type": "trace"}},
        "requirements": [
            {"id": "no-guarantee", "statement": "No guarantees", "check": assert("inputs.answer.text", "not_contains", json!("guaranteed refund"))},
            {"id": "short", "statement": "Short", "check": assert("inputs.answer.words", "less_than", json!(10))},
            {"id": "typed", "statement": "Typed", "check": assert("inputs.answer.text", "greater_than", json!(1))},
            {"id": "retrieved", "statement": "Retrieved", "check": trace_check("trace", "retrieve")},
            {"id": "ranked", "statement": "Ranked", "check": trace_check("trace", "rank")},
            {"id": "lost", "statement": "Lost", "check": trace_check("lost", "retrieve")}
        ]
    }));
    let script = Arc::new(Script::default());
    let evidence = BTreeMap::from([
        (
            SlotName::new("answer").expect("slot"),
            InputDeclaration::Json {
                value: json!({"text": "A guaranteed refund applies.", "words": 4}),
            },
        ),
        (
            SlotName::new("trace").expect("slot"),
            InputDeclaration::Trace { trace_id: trace },
        ),
        (
            SlotName::new("lost").expect("slot"),
            InputDeclaration::Trace { trace_id: absent },
        ),
    ]);
    let outcome = engine(&script, traces, 4)
        .run(
            Arc::clone(&spec),
            evidence.clone(),
            Instant::now() + Duration::from_secs(60),
        )
        .await
        .expect("outcome");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("no-guarantee", RequirementOutcome::Failed),
            ("short", RequirementOutcome::Passed),
            ("typed", RequirementOutcome::Inconclusive),
            ("retrieved", RequirementOutcome::Passed),
            ("ranked", RequirementOutcome::Failed),
            ("lost", RequirementOutcome::Inconclusive),
        ])
    );
    let failed = requirement(&outcome, "no-guarantee");
    assert_eq!(failed.actual, Some(json!("A guaranteed refund applies.")));
    assert_eq!(
        recorded(&outcome, "no-guarantee").check,
        spec.requirements[0].check
    );
    assert!(requirement(&outcome, "lost").reason.contains("not found"));
    assert_eq!(outcome.verdict, VerificationVerdict::Failed);
    assert_eq!(outcome.evidence, evidence);
    assert!(outcome.steps.is_empty());
    assert!(
        script.calls().is_empty(),
        "deterministic checks call no executor"
    );
}

/// Context capture applies the existing rule to actual values: `hash`
/// stores the digest and `redact` stores nothing, without changing outcomes.
/// A hashed digest is the SHA-256 of exactly the compact `serde_json` bytes,
/// pinned against hand-written bytes for nested, escaped and Unicode values.
///
/// # Panics
/// Panics when a captured actual value differs.
#[tokio::test(start_paused = true)]
async fn context_capture_hashes_or_redacts_actual_values() {
    use sha2::Digest as _;

    let script = Arc::new(Script::default());
    for (capture, expected) in [
        (
            "hash",
            Some(Value::String(
                crate::assertion::capture_actual(
                    Some(std::borrow::Cow::Owned(json!(4))),
                    ContextCapture::Hash,
                )
                .expect("hash")
                .and_then(|v| v.as_str().map(str::to_owned))
                .expect("digest"),
            )),
        ),
        ("redact", None),
    ] {
        let spec = verifier(json!({
            "inputs": {"answer": {"type": "json"}},
            "requirements": [{"id": "count", "statement": "Count", "check": {"kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 4}}],
            "context_capture": capture
        }));
        let outcome = run(
            &engine(&script, InMemoryTraceSource::new(), 1),
            &spec,
            json!({"answer": 4}),
        )
        .await
        .expect("outcome");
        assert_eq!(outcome.verdict, VerificationVerdict::Passed);
        assert_eq!(requirement(&outcome, "count").actual, expected, "{capture}");
    }

    // Digests of the compact serde_json bytes, written out by hand: member
    // order as parsed, `"`, `\\`, newline and control escapes, and raw UTF-8.
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [{"id": "count", "statement": "Count", "check": {"kind": "assert", "path": "inputs.answer", "operator": "is_not_null"}}],
        "context_capture": "hash"
    }));
    let answer: Value = serde_json::from_str(
        r#"{"z":[1,-2.5,true,null,{"y":{}}],"a":"\u00e9 \u2603 \"q\" \\ \n \u0001"}"#,
    )
    .expect("answer");
    for (answer, bytes) in [
        (
            answer,
            "{\"z\":[1,-2.5,true,null,{\"y\":{}}],\"a\":\"\u{e9} \u{2603} \\\"q\\\" \\\\ \\n \\u0001\"}",
        ),
        (json!("\u{1f980}"), "\"\u{1f980}\""),
    ] {
        let outcome = run(
            &engine(&script, InMemoryTraceSource::new(), 1),
            &spec,
            json!({"answer": answer}),
        )
        .await
        .expect("outcome");
        let digest = format!("{:x}", sha2::Sha256::digest(bytes.as_bytes()));
        assert_eq!(
            requirement(&outcome, "count").actual,
            Some(Value::String(digest)),
            "{bytes}"
        );
    }
}

/// Independent actions overlap: two steps meet at a barrier only when they
/// run together, so the bound of one concurrent block makes them miss the
/// deadline instead.
///
/// # Panics
/// Panics when the steps do not overlap under the wider bound, or overlap
/// under the bound of one.
#[tokio::test(start_paused = true)]
async fn independent_actions_overlap_within_the_concurrency_bound() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "a", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "b", "action": code_action(json!({"x": "inputs.answer"}))}
        ],
        "requirements": [{"id": "both", "statement": "Both ran", "check": {"kind": "assert", "path": "steps.b.output.ok", "operator": "equals", "expected": true}}]
    }));
    let script = || {
        let barrier = Arc::new(Barrier::new(2));
        Arc::new(Script {
            actions: HashMap::from([
                (
                    "a",
                    Behavior::Together(Arc::clone(&barrier), json!({"ok": true})),
                ),
                ("b", Behavior::Together(barrier, json!({"ok": true}))),
            ]),
            ..Script::default()
        })
    };
    let outcome = run(
        &engine(&script(), InMemoryTraceSource::new(), 2),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("overlapping steps finish");
    assert_eq!(outcome.verdict, VerificationVerdict::Passed);
    let serial = run(
        &engine(&script(), InMemoryTraceSource::new(), 1),
        &spec,
        json!({"answer": 1}),
    )
    .await;
    assert!(
        matches!(serial, Err(EngineError::DeadlineExceeded)),
        "{serial:?}"
    );
}

/// A panicking block fails the run with [`EngineError::Join`] carrying its
/// message, and the rest of its stage is dropped rather than left running.
///
/// # Panics
/// Panics when the run does not fail with the block's message or the
/// sibling block is not dropped.
#[tokio::test(start_paused = true)]
async fn a_panicking_block_fails_the_run_and_drops_its_stage() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "a", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "b", "action": code_action(json!({"x": "inputs.answer"}))}
        ],
        "requirements": [{"id": "ran", "statement": "Ran", "check": {"kind": "assert", "path": "steps.a.output.ok", "operator": "equals", "expected": true}}]
    }));
    let dropped = Arc::new(Notify::new());
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("a", Behavior::Hang(Arc::clone(&dropped))),
            ("b", Behavior::Panic("block exploded")),
        ]),
        ..Script::default()
    });
    let ran = run(
        &engine(&script, InMemoryTraceSource::new(), 2),
        &spec,
        json!({"answer": 1}),
    )
    .await;
    assert!(
        matches!(&ran, Err(EngineError::Join(message)) if message == "block exploded"),
        "{ran:?}"
    );
    tokio::time::timeout(Duration::from_secs(1), dropped.notified())
        .await
        .expect("the hanging sibling is dropped");
}

/// A dependent waits for its upstream action and that step's requirements;
/// whole-Verifier requirements run once after every stage and every
/// verdict reaches the result exactly once, in plan order.
///
/// # Panics
/// Panics when calls run out of order or a verdict is missing or repeated.
#[tokio::test(start_paused = true)]
async fn dependents_wait_for_upstream_step_requirements() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "draft", "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [{"id": "draft-ok", "statement": "Draft ok", "check": code_check(json!({"draft": "steps.draft.output"}))}]},
            {"id": "review", "action": code_action(json!({"draft": "steps.draft.output", "gate": "steps.draft.requirements.draft-ok.outcome"})),
             "requirements": [{"id": "review-ok", "statement": "Review ok", "check": code_check(json!({"review": "steps.review.output"}))}]}
        ],
        "requirements": [{"id": "final", "statement": "Final", "check": code_check(json!({"review": "steps.review.output", "answer": "inputs.answer"}))}]
    }));
    let cited = json!([{"slot": "answer", "locator": {"json_pointer": "/text"}}]);
    let script = Arc::new(Script {
        actions: HashMap::from([
            (
                "draft",
                Behavior::Attempts(Vec::new(), json!({"text": "draft"})),
            ),
            (
                "review",
                Behavior::Attempts(Vec::new(), json!({"score": 5})),
            ),
        ]),
        checks: HashMap::from([
            (
                "draft-ok",
                Ok(verdict(VerificationVerdict::Passed, cited.clone())),
            ),
            (
                "review-ok",
                Ok(verdict(VerificationVerdict::Passed, cited.clone())),
            ),
            ("final", Ok(verdict(VerificationVerdict::Passed, cited))),
        ]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": {"text": "hi"}}),
    )
    .await
    .expect("outcome");
    assert_eq!(
        script.calls(),
        [
            "action:draft",
            "check:draft-ok",
            "action:review",
            "check:review-ok",
            "check:final"
        ]
    );
    let ids: Vec<_> = outcome
        .requirements
        .iter()
        .map(|r| {
            (
                r.result.id.as_str(),
                r.result.step.as_ref().map(TaskId::as_str),
            )
        })
        .collect();
    assert_eq!(
        ids,
        [
            ("draft-ok", Some("draft")),
            ("review-ok", Some("review")),
            ("final", None)
        ]
    );
    let steps: Vec<_> = outcome
        .steps
        .iter()
        .map(|s| (s.id.as_str(), s.status, s.attempts))
        .collect();
    assert_eq!(
        steps,
        [
            ("draft", StepStatus::Succeeded, 1),
            ("review", StepStatus::Succeeded, 1)
        ]
    );
    assert_eq!(step(&outcome, "review").output, Some(json!({"score": 5})));
    assert_eq!(outcome.verdict, VerificationVerdict::Passed);
}

/// Each selector compares every wildcard match of a step output or input; an
/// empty selection is inconclusive `empty_selection` in step and inline
/// requirements alike, and a failing element fails the requirement.
///
/// # Panics
/// Panics when an `each` outcome differs.
#[tokio::test(start_paused = true)]
async fn each_assertion_compares_every_wildcard_match() {
    let each = |id: &str| json!({"id": format!("{id}-ok"), "statement": "No cell errors", "check": {"kind": "assert", "each": format!("steps.{id}.output.sheets[*].cells[*].error"), "operator": "is_null"}});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [{"id": "inline-ok", "statement": "No item errors", "check": {"kind": "assert", "each": "inputs.answer.items[*].error", "operator": "is_null"}}],
        "steps": [
            {"id": "clean", "action": code_action(json!({"x": "inputs.answer"})), "requirements": [each("clean")]},
            {"id": "broken", "action": code_action(json!({"x": "inputs.answer"})), "requirements": [each("broken")]},
            {"id": "empty", "action": code_action(json!({"x": "inputs.answer"})), "requirements": [each("empty")]}
        ]
    }));
    let sheets = |errors: Value| json!({"sheets": [{"cells": errors}]});
    let script = Arc::new(Script {
        actions: HashMap::from([
            (
                "clean",
                Behavior::Attempts(
                    Vec::new(),
                    sheets(json!([{"error": null}, {"error": null}])),
                ),
            ),
            (
                "broken",
                Behavior::Attempts(
                    Vec::new(),
                    sheets(json!([{"error": null}, {"error": "#REF!"}])),
                ),
            ),
            (
                "empty",
                Behavior::Attempts(Vec::new(), json!({"sheets": []})),
            ),
        ]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": {"items": []}}),
    )
    .await
    .expect("outcome");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("inline-ok", RequirementOutcome::Inconclusive),
            ("clean-ok", RequirementOutcome::Passed),
            ("broken-ok", RequirementOutcome::Failed),
            ("empty-ok", RequirementOutcome::Inconclusive),
        ])
    );
    for id in ["inline-ok", "empty-ok"] {
        assert_eq!(requirement(&outcome, id).reason, "empty_selection");
    }
}

/// Intentional skips are not applicable through dependent steps, failures
/// and their blocked descendants are inconclusive, failure wins when both
/// causes reach one check, missing values never call a check, and a
/// status-only read is still judged.
///
/// # Panics
/// Panics when an outcome, step status, or call differs.
#[tokio::test(start_paused = true)]
async fn skip_causes_propagate_and_failure_wins() {
    let assert_present = |id: &str, path: &str| json!({"id": id, "statement": id, "check": {"kind": "assert", "path": path, "operator": "is_not_null"}});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "gated", "when": {"path": "inputs.answer.draft", "operator": "equals", "expected": true},
             "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [assert_present("gated-ok", "steps.gated.output")]},
            {"id": "after-gated", "action": code_action(json!({"x": "steps.gated.output"})),
             "requirements": [assert_present("after-gated-ok", "inputs.answer")]},
            {"id": "broken", "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [assert_present("broken-ok", "inputs.answer")]},
            {"id": "after-broken", "action": code_action(json!({"x": "steps.broken.output"}))},
            {"id": "transitive", "action": code_action(json!({"x": "steps.after-broken.output"})),
             "requirements": [assert_present("transitive-ok", "inputs.answer")]}
        ],
        "requirements": [
            assert_present("needs-gated", "steps.after-gated.output"),
            {"id": "mixed", "statement": "mixed", "check": code_check(json!({"a": "steps.after-gated.output", "b": "steps.transitive.output"}))},
            {"id": "status-read", "statement": "status", "check": {"kind": "assert", "path": "steps.broken.status", "operator": "equals", "expected": "failed"}},
            {"id": "skipped-status", "statement": "status", "check": {"kind": "assert", "path": "steps.after-broken.status", "operator": "equals", "expected": "skipped"}}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([(
            "broken",
            Behavior::Attempts(
                vec![BlockError::Terminal {
                    reason: "provider rejected".to_owned(),
                }],
                json!({}),
            ),
        )]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": {"draft": false}}),
    )
    .await
    .expect("outcome");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("gated-ok", RequirementOutcome::NotApplicable),
            ("after-gated-ok", RequirementOutcome::NotApplicable),
            ("broken-ok", RequirementOutcome::Inconclusive),
            ("transitive-ok", RequirementOutcome::Inconclusive),
            ("needs-gated", RequirementOutcome::NotApplicable),
            ("mixed", RequirementOutcome::Inconclusive),
            ("status-read", RequirementOutcome::Passed),
            ("skipped-status", RequirementOutcome::Passed),
        ])
    );
    let statuses: BTreeMap<_, _> = outcome
        .steps
        .iter()
        .map(|s| (s.id.as_str(), s.status))
        .collect();
    assert_eq!(
        statuses,
        BTreeMap::from([
            ("gated", StepStatus::Skipped),
            ("after-gated", StepStatus::Skipped),
            ("broken", StepStatus::Failed),
            ("after-broken", StepStatus::Skipped),
            ("transitive", StepStatus::Skipped),
        ])
    );
    assert_eq!(
        step(&outcome, "broken").reason.as_deref(),
        Some("provider rejected")
    );
    assert!(
        requirement(&outcome, "transitive-ok")
            .reason
            .contains("provider rejected")
    );
    assert!(
        !script.calls().iter().any(|call| call.starts_with("check:")),
        "no check runs on missing evidence: {:?}",
        script.calls()
    );
    assert_eq!(outcome.verdict, VerificationVerdict::Inconclusive);
}

/// A requirement on an intentionally skipped step still sees its explicit
/// evidence gaps: reading a failed ancestor's output or an omitted required
/// slot is inconclusive with the failure's reason, never a quiet
/// not-applicable that lets `all` pass, while a requirement with no other
/// gap keeps the owner's skip. No check runs on missing evidence.
///
/// # Panics
/// Panics when an outcome, reason, verdict, or check call differs.
#[tokio::test(start_paused = true)]
async fn skipped_owner_keeps_failed_check_evidence() {
    let assert_present = |id: &str, path: &str| json!({"id": id, "statement": id, "check": {"kind": "assert", "path": path, "operator": "is_not_null"}});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}, "note": {"type": "json"}},
        "steps": [
            {"id": "broken", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "gated", "depends_on": ["broken"],
             "when": {"path": "inputs.answer.draft", "operator": "equals", "expected": true},
             "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [
                 {"id": "reads-broken", "statement": "reads-broken", "check": code_check(json!({"x": "steps.broken.output"}))},
                 assert_present("reads-missing", "inputs.note"),
                 assert_present("pure-skip", "inputs.answer")
             ]}
        ],
        "requirements": [assert_present("independent", "inputs.answer")]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([(
            "broken",
            Behavior::Attempts(
                vec![BlockError::Terminal {
                    reason: "provider rejected".to_owned(),
                }],
                json!({}),
            ),
        )]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": {"draft": false}}),
    )
    .await
    .expect("outcome");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("reads-broken", RequirementOutcome::Inconclusive),
            ("reads-missing", RequirementOutcome::Inconclusive),
            ("pure-skip", RequirementOutcome::NotApplicable),
            ("independent", RequirementOutcome::Passed),
        ])
    );
    assert!(
        requirement(&outcome, "reads-broken")
            .reason
            .contains("provider rejected")
    );
    assert!(
        requirement(&outcome, "reads-missing")
            .reason
            .contains("`note` was not supplied")
    );
    assert!(
        !script.calls().iter().any(|call| call.starts_with("check:")),
        "no check runs on missing evidence: {:?}",
        script.calls()
    );
    assert_eq!(outcome.verdict, VerificationVerdict::Inconclusive);
}

/// An elapsed deadline refuses work that would complete without
/// suspending, such as an empty Verifier or one whose only requirement
/// lacks evidence, instead of publishing a verdict outside the budget.
///
/// # Panics
/// Panics when an elapsed-deadline execution returns a verdict.
#[tokio::test(start_paused = true)]
async fn elapsed_deadline_refuses_ready_work() {
    let script = Arc::new(Script::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 1);
    let missing = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [{"id": "r", "statement": "r", "check": {"kind": "assert", "path": "inputs.answer", "operator": "is_not_null"}}]
    }));
    for spec in [verifier(json!({})), missing] {
        let result = engine.run(spec, BTreeMap::new(), Instant::now()).await;
        assert!(
            matches!(result, Err(EngineError::DeadlineExceeded)),
            "{result:?}"
        );
    }
}

/// Omitted evidence stays missing, never `null`: an assertion on an omitted
/// slot or its child, an action binding it, a `when` condition reading it,
/// and a trace check on an omitted trace are inconclusive, never passed or
/// intentionally skipped, and an absent output field is missing too. An
/// independent supplied-input check still runs and passes, and the overall
/// verdict aggregates as before.
///
/// # Panics
/// Panics when an outcome, reason, call, or verdict differs.
#[tokio::test(start_paused = true)]
async fn missing_evidence_is_inconclusive_never_null() {
    let assert = |id: &str, path: &str, operator: &str| json!({"id": id, "statement": id, "check": {"kind": "assert", "path": path, "operator": operator}});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}, "note": {"type": "json"}, "policy": {"type": "media", "formats": ["pdf"]}, "trace": {"type": "trace"}},
        "steps": [
            {"id": "pages", "action": {"kind": "extract", "from": "inputs.policy"},
             "requirements": [assert("has-pages", "steps.pages.output.pages", "is_not_null")]},
            {"id": "reads-note", "action": code_action(json!({"note": "inputs.note"})),
             "requirements": [assert("note-read", "steps.reads-note.output", "is_not_null")]},
            {"id": "gated", "when": {"path": "inputs.note", "operator": "is_null"},
             "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [assert("gated-ran", "inputs.answer", "is_not_null")]}
        ],
        "requirements": [
            assert("no-note", "inputs.note", "is_null"),
            assert("note-text", "inputs.note.text", "is_null"),
            assert("absent-field", "inputs.answer.missing", "is_null"),
            {"id": "no-call", "statement": "no-call", "check": {"kind": "trace", "on": "inputs.trace", "span_selector": "$.spans[?(@.name == 'call')]", "operator": "is_empty"}},
            assert("present", "inputs.answer.text", "is_not_null")
        ]
    }));
    let script = Arc::new(Script::default());
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": {"text": "hi"}}),
    )
    .await
    .expect("omission is not a refusal");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("has-pages", RequirementOutcome::Inconclusive),
            ("note-read", RequirementOutcome::Inconclusive),
            ("gated-ran", RequirementOutcome::Inconclusive),
            ("no-note", RequirementOutcome::Inconclusive),
            ("note-text", RequirementOutcome::Inconclusive),
            ("absent-field", RequirementOutcome::Inconclusive),
            ("no-call", RequirementOutcome::Inconclusive),
            ("present", RequirementOutcome::Passed),
        ])
    );
    for (id, slot) in [
        ("pages", "policy"),
        ("reads-note", "note"),
        ("gated", "note"),
    ] {
        assert!(
            step(&outcome, id)
                .reason
                .as_deref()
                .is_some_and(|r| r.contains(&format!("`{slot}` was not supplied"))),
            "{id}: {:?}",
            step(&outcome, id).reason
        );
    }
    assert!(
        script.calls().is_empty(),
        "no block runs on missing evidence: {:?}",
        script.calls()
    );
    assert_eq!(outcome.verdict, VerificationVerdict::Inconclusive);
}

/// Supplied evidence that does not conform to its declared slot is refused
/// before any block runs: an undeclared slot, a declaration of another kind,
/// a JSON value violating its slot schema, a file in an unaccepted format,
/// and a file above its slot's `max_bytes`. Conforming evidence runs.
///
/// # Panics
/// Panics when nonconforming evidence is not refused with the expected
/// error, a block runs for it, or the conforming control does not pass.
#[tokio::test(start_paused = true)]
async fn nonconforming_evidence_is_refused_before_any_block() {
    let spec = verifier(json!({
        "inputs": {
            "x": {"type": "json", "schema": {"type": "integer"}},
            "policy": {"type": "media", "formats": ["pdf"], "max_bytes": 10}
        },
        "steps": [{"id": "draft", "action": code_action(json!({"x": "inputs.x"}))}],
        "requirements": [{"id": "x", "statement": "x", "check": {"kind": "assert", "path": "inputs.x", "operator": "is_not_null"}}]
    }));
    let file = |format: &str, size_bytes: u64| InputDeclaration::File {
        sha256: wyrd_spec::auth::Sha256Hex::digest(b"policy"),
        size_bytes,
        format: format.parse().expect("format"),
        filename: None,
    };
    let json_input = |value: Value| InputDeclaration::Json { value };
    let slot = |name: &str| SlotName::new(name).expect("slot");
    let cases = [
        (
            vec![("x", json_input(json!(1))), ("extra", json_input(json!(1)))],
            "declares no such input",
            false,
        ),
        (
            vec![(
                "x",
                InputDeclaration::Trace {
                    trace_id: TraceId::from_hex("0af7651916cd43dd8448eb211c80319c").expect("trace"),
                },
            )],
            "not the slot's kind",
            false,
        ),
        (
            vec![("x", json_input(json!("one")))],
            "violates the slot schema",
            false,
        ),
        (
            vec![("x", json_input(json!(1))), ("policy", file("png", 5))],
            "does not accept",
            false,
        ),
        (
            vec![("x", json_input(json!(1))), ("policy", file("pdf", 11))],
            "10-byte limit",
            true,
        ),
    ];
    for (inputs, expected, too_large) in cases {
        let script = Arc::new(Script::default());
        let evidence = inputs
            .into_iter()
            .map(|(name, declaration)| (slot(name), declaration))
            .collect();
        let refused = engine(&script, InMemoryTraceSource::new(), 1)
            .run(
                Arc::clone(&spec),
                evidence,
                Instant::now() + Duration::from_secs(60),
            )
            .await;
        let ((Err(EngineError::InputInvalid(reason)), false)
        | (Err(EngineError::InputTooLarge(reason)), true)) = (&refused, too_large)
        else {
            panic!("expected a refusal containing {expected:?}: {refused:?}")
        };
        assert!(reason.contains(expected), "{reason}");
        assert!(
            script.calls().is_empty(),
            "no block ran: {:?}",
            script.calls()
        );
    }

    let script = Arc::new(Script::default());
    let outcome = engine(&script, InMemoryTraceSource::new(), 1)
        .run(
            Arc::clone(&spec),
            BTreeMap::from([
                (slot("x"), json_input(json!(1))),
                (slot("policy"), file("pdf", 10)),
            ]),
            Instant::now() + Duration::from_secs(60),
        )
        .await
        .expect("conforming evidence runs");
    assert_eq!(outcome.verdict, VerificationVerdict::Passed);
}

/// A supplied `null` is admitted or refused by the slot's schema alone: a
/// schema admitting `null` passes it through as `null`, and one rejecting
/// `null` refuses it before any block runs.
///
/// # Panics
/// Panics when a null-admitting slot refuses `null`, a null-rejecting one
/// admits it, or an admitted `null` does not read as `null`.
#[tokio::test(start_paused = true)]
async fn supplied_null_follows_the_slot_schema() {
    let spec = verifier(json!({
        "inputs": {
            "nullable": {"type": "json", "schema": {"type": ["object", "null"]}},
            "strict": {"type": "json", "schema": {"type": "object"}},
        },
        "requirements": [
            {"id": "nullable", "statement": "n", "check": {"kind": "assert", "path": "inputs.nullable", "operator": "is_null"}},
        ]
    }));
    let script = Arc::new(Script::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 1);
    let admitted = run(&engine, &spec, json!({"nullable": null}))
        .await
        .expect("a null-admitting slot admits null");
    assert_eq!(admitted.verdict, VerificationVerdict::Passed);
    let refused = run(&engine, &spec, json!({"strict": null})).await;
    assert!(
        matches!(&refused, Err(EngineError::InputInvalid(reason)) if reason.contains("strict")),
        "{refused:?}"
    );
    assert!(
        script.calls().is_empty(),
        "no block ran: {:?}",
        script.calls()
    );
}

/// No requirements, or only not-applicable ones, is inconclusive.
///
/// # Panics
/// Panics when an empty or all-skipped Verifier does not stay inconclusive.
#[tokio::test(start_paused = true)]
async fn empty_and_all_skipped_verifiers_are_inconclusive() {
    let script = Arc::new(Script::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 1);
    let empty = run(&engine, &verifier(json!({})), json!({}))
        .await
        .expect("outcome");
    assert_eq!(empty.verdict, VerificationVerdict::Inconclusive);
    let skipped = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "never", "when": {"path": "inputs.answer", "operator": "equals", "expected": 2},
                   "action": code_action(json!({"x": "inputs.answer"})),
                   "requirements": [{"id": "r", "statement": "r", "check": {"kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 1}}]}]
    }));
    let outcome = run(&engine, &skipped, json!({"answer": 1}))
        .await
        .expect("outcome");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([("r", RequirementOutcome::NotApplicable)])
    );
    assert_eq!(outcome.verdict, VerificationVerdict::Inconclusive);
}

/// `all` and `pass_rate` count each applicable verdict once, keep
/// inconclusive results in the pass-rate denominator, and treat the
/// threshold as inclusive.
///
/// # Panics
/// Panics when a rollup differs from the approved rule.
#[test]
fn decide_rules_count_inconclusive_requirements() {
    use RequirementOutcome::{Failed as F, Inconclusive as I, NotApplicable as N, Passed as P};
    use VerificationVerdict::{Failed, Inconclusive, Passed};
    let rate = |threshold| Decide::PassRate { threshold };
    let mut one_of_ten = vec![P];
    one_of_ten.extend([I; 9]);
    for (rule, outcomes, expected) in [
        (Decide::All, vec![P, P, N], Passed),
        (Decide::All, vec![P, I, N], Inconclusive),
        (Decide::All, vec![P, I, F], Failed),
        (Decide::All, vec![N, N], Inconclusive),
        (Decide::All, vec![], Inconclusive),
        (rate(0.75), vec![P, P, P, F], Passed),
        (rate(0.75), vec![P, P, F, F], Failed),
        (rate(0.75), vec![P, P, I, F], Inconclusive),
        (rate(0.5), vec![P, F, N, N], Passed),
        (rate(0.5), vec![P, I], Passed),
        (rate(1.0), vec![P, P, N], Passed),
        (rate(0.5), one_of_ten.clone(), Inconclusive),
        (rate(0.1), one_of_ten, Passed),
        (rate(0.5), vec![N], Inconclusive),
    ] {
        assert_eq!(
            decide(rule, outcomes.clone().into_iter()),
            expected,
            "{rule:?} {outcomes:?}"
        );
    }
}

/// Retryable failures spend the retry budget, terminal failures do not
/// retry, and attempts stay visible whether the step finally succeeds or
/// fails.
///
/// # Panics
/// Panics when an attempt count, status, or reason differs.
#[tokio::test(start_paused = true)]
async fn retries_spend_the_budget_and_keep_attempts_visible() {
    let retryable = || BlockError::Retryable {
        reason: "provider unavailable".to_owned(),
    };
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "recovers", "retries": 2, "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "exhausts", "retries": 1, "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "terminal", "retries": 3, "action": code_action(json!({"x": "inputs.answer"}))}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([
            (
                "recovers",
                Behavior::Attempts(vec![retryable(), retryable()], json!({"ok": true})),
            ),
            (
                "exhausts",
                Behavior::Attempts(vec![retryable(), retryable()], json!({})),
            ),
            (
                "terminal",
                Behavior::Attempts(
                    vec![BlockError::Terminal {
                        reason: "malformed output".to_owned(),
                    }],
                    json!({}),
                ),
            ),
        ]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let steps: BTreeMap<_, _> = outcome
        .steps
        .iter()
        .map(|s| (s.id.as_str(), (s.status, s.attempts, s.reason.clone())))
        .collect();
    assert_eq!(
        steps,
        BTreeMap::from([
            ("recovers", (StepStatus::Succeeded, 3, None)),
            (
                "exhausts",
                (
                    StepStatus::Failed,
                    2,
                    Some("provider unavailable".to_owned())
                )
            ),
            (
                "terminal",
                (StepStatus::Failed, 1, Some("malformed output".to_owned()))
            ),
        ])
    );
}

/// A step timeout ends and retries a hung attempt, the expired step fails
/// as `timed out` with its attempts, and an unrelated requirement still
/// finishes.
///
/// # Panics
/// Panics when the timed-out step or the unrelated requirement differs.
#[tokio::test(start_paused = true)]
async fn step_timeouts_fail_the_step_and_let_unrelated_work_finish() {
    let hung = Arc::new(Notify::new());
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "slow", "timeout_seconds": 5, "retries": 1, "action": code_action(json!({"x": "inputs.answer"})),
                   "requirements": [{"id": "slow-ok", "statement": "s", "check": {"kind": "assert", "path": "steps.slow.output", "operator": "is_not_null"}}]}],
        "requirements": [{"id": "unrelated", "statement": "u", "check": {"kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 1}}]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([("slow", Behavior::Hang(Arc::clone(&hung)))]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let slow = step(&outcome, "slow");
    assert_eq!(
        (slow.status, slow.attempts, slow.reason.as_deref()),
        (StepStatus::Failed, 2, Some("timed out"))
    );
    assert_eq!(slow.duration_ms, 10_000);
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("slow-ok", RequirementOutcome::Inconclusive),
            ("unrelated", RequirementOutcome::Passed)
        ])
    );
}

/// The execution deadline is an execution error, not a fabricated check
/// failure, and it cancels the running action.
///
/// # Panics
/// Panics when the deadline does not surface or the hung call is not dropped.
#[tokio::test(start_paused = true)]
async fn execution_deadline_cancels_running_work() {
    let dropped = Arc::new(Notify::new());
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "hung", "action": code_action(json!({"x": "inputs.answer"}))}]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([("hung", Behavior::Hang(Arc::clone(&dropped)))]),
        ..Script::default()
    });
    let result = run(
        &engine(&script, InMemoryTraceSource::new(), 1),
        &spec,
        json!({"answer": 1}),
    )
    .await;
    assert!(
        matches!(result, Err(EngineError::DeadlineExceeded)),
        "{result:?}"
    );
    tokio::time::timeout(Duration::from_secs(1), dropped.notified())
        .await
        .expect("the hung action is dropped on cancellation");
}

/// An expiring execution deadline drops a running action but returns its
/// deadline result only after the host work the action started settles.
///
/// # Panics
/// Panics when the result outruns the held work or is not the deadline.
#[tokio::test(start_paused = true)]
async fn execution_deadline_waits_for_started_host_work() {
    let work = Arc::new(HeldWork::default());
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "held", "action": code_action(json!({"x": "inputs.answer"}))}]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([("held", Behavior::Settling(Arc::clone(&work)))]),
        ..Script::default()
    });
    let engine = engine(&script, InMemoryTraceSource::new(), 1);
    let running = run(&engine, &spec, json!({"answer": 1}));
    tokio::pin!(running);
    assert!(
        tokio::time::timeout(Duration::from_secs(120), &mut running)
            .await
            .is_err(),
        "the deadline result waits for the started host work"
    );
    assert!(!work.settled());
    work.release.notify_one();
    let result = running.await;
    assert!(work.settled(), "the result follows settlement");
    assert!(
        matches!(result, Err(EngineError::DeadlineExceeded)),
        "{result:?}"
    );
}

/// A speculative step discarded while running stops at once, but its
/// disposition is recorded only after the host work it started settles, and
/// its output stays withheld.
///
/// # Panics
/// Panics when the disposition outruns the held work or the step's content
/// is admitted.
#[tokio::test(start_paused = true)]
async fn discarded_speculation_records_after_its_host_work_settles() {
    let work = Arc::new(HeldWork::default());
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "compare", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "dropped", "speculative": true,
             "when": {"path": "steps.compare.output.x", "operator": "equals", "expected": 2},
             "action": code_action(json!({"y": "inputs.answer"}))}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("compare", echo(&[5])),
            ("dropped", Behavior::Settling(Arc::clone(&work))),
        ]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let disposed = || {
        ledger
            .controls
            .lock()
            .expect("ledger")
            .iter()
            .any(|control| matches!(control, ControlRecord::Disposition { .. }))
    };
    let running = run(&engine, &spec, json!({"answer": 1}));
    tokio::pin!(running);
    assert!(
        tokio::time::timeout(Duration::from_secs(30), &mut running)
            .await
            .is_err(),
        "the run waits for the discarded step's host work"
    );
    assert!(
        script.calls().contains(&"done:compare".to_owned()),
        "the guard was decided: {:?}",
        script.calls()
    );
    assert!(!disposed(), "no disposition before settlement");
    work.release.notify_one();
    let outcome = running.await.expect("outcome");
    assert!(work.settled() && disposed());
    assert_eq!(step(&outcome, "dropped").output, None);
}

/// Whether `ledger` recorded a disposition for `step`.
///
/// # Panics
/// Panics when a recording call panicked while holding the ledger lock.
fn disposed(ledger: &Ledger, step: &str) -> bool {
    ledger.controls.lock().expect("ledger").iter().any(|control| {
        matches!(control, ControlRecord::Disposition { step: id, .. } if id.as_str() == step)
    })
}

/// A run whose timed-out attempt is already awaiting its started host work
/// when the execution deadline expires still returns its deadline result
/// only once that work ends.
///
/// # Panics
/// Panics when the result outruns the held work or is not the deadline.
#[tokio::test(start_paused = true)]
async fn execution_deadline_waits_for_an_attempt_already_settling() {
    let work = Arc::new(HeldWork::default());
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "held", "timeout_seconds": 5,
                   "action": code_action(json!({"x": "inputs.answer"}))}]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([("held", Behavior::Settling(Arc::clone(&work)))]),
        ..Script::default()
    });
    let engine = engine(&script, InMemoryTraceSource::new(), 1);
    let running = run(&engine, &spec, json!({"answer": 1}));
    tokio::pin!(running);
    assert!(
        tokio::time::timeout(Duration::from_secs(120), &mut running)
            .await
            .is_err(),
        "the deadline result waits for the settling attempt's host work"
    );
    assert!(!work.settled());
    work.release.notify_one();
    let result = running.await;
    assert!(work.settled(), "the result follows settlement");
    assert!(
        matches!(result, Err(EngineError::DeadlineExceeded)),
        "{result:?}"
    );
}

/// A speculative step discarded while its timed-out attempt is awaiting its
/// started host work records its disposition only once that work ends, and
/// its output stays withheld.
///
/// # Panics
/// Panics when the disposition outruns the held work or the step's content
/// is admitted.
#[tokio::test(start_paused = true)]
async fn discard_during_settlement_waits_for_its_host_work() {
    let work = Arc::new(HeldWork::default());
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "compare", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "dropped", "speculative": true, "timeout_seconds": 5,
             "when": {"path": "steps.compare.output.x", "operator": "equals", "expected": 2},
             "action": code_action(json!({"y": "inputs.answer"}))}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("compare", echo(&[20])),
            ("dropped", Behavior::Settling(Arc::clone(&work))),
        ]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let running = run(&engine, &spec, json!({"answer": 1}));
    tokio::pin!(running);
    assert!(
        tokio::time::timeout(Duration::from_secs(40), &mut running)
            .await
            .is_err(),
        "the run waits for the discarded step's host work"
    );
    assert!(script.calls().contains(&"done:compare".to_owned()));
    assert!(
        !disposed(&ledger, "dropped"),
        "no disposition before settlement"
    );
    work.release.notify_one();
    let outcome = running.await.expect("outcome");
    assert!(work.settled() && disposed(&ledger, "dropped"));
    assert_eq!(step(&outcome, "dropped").output, None);
}

/// The execution deadline expiring while a discarded step's disposition is
/// awaiting its host work still returns the deadline result only once that
/// work ends, and records no disposition.
///
/// # Panics
/// Panics when the result outruns the held work, is not the deadline, or a
/// disposition is recorded.
#[tokio::test(start_paused = true)]
async fn execution_deadline_during_a_disposition_waits_for_its_host_work() {
    let work = Arc::new(HeldWork::default());
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "compare", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "dropped", "speculative": true,
             "when": {"path": "steps.compare.output.x", "operator": "equals", "expected": 2},
             "action": code_action(json!({"y": "inputs.answer"}))}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("compare", echo(&[10])),
            ("dropped", Behavior::Settling(Arc::clone(&work))),
        ]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let running = run(&engine, &spec, json!({"answer": 1}));
    tokio::pin!(running);
    assert!(
        tokio::time::timeout(Duration::from_secs(120), &mut running)
            .await
            .is_err(),
        "the deadline result waits for the disposition's host work"
    );
    assert!(!work.settled());
    work.release.notify_one();
    let result = running.await;
    assert!(work.settled(), "the result follows settlement");
    assert!(
        matches!(result, Err(EngineError::DeadlineExceeded)),
        "{result:?}"
    );
    assert!(
        !disposed(&ledger, "dropped"),
        "a cancelled disposition is not recorded"
    );
}

/// Concurrent dispositions of discarded steps each wait for all host work
/// the run's dropped blocks started, so neither is recorded while the other
/// step's work is still held.
///
/// # Panics
/// Panics when a disposition outruns any held work or a discarded step's
/// content is admitted.
#[tokio::test(start_paused = true)]
async fn concurrent_dispositions_wait_for_all_held_host_work() {
    let (first, second) = (Arc::new(HeldWork::default()), Arc::new(HeldWork::default()));
    let speculative = |id: &str, input: &str| {
        json!({"id": id, "speculative": true,
               "when": {"path": "steps.compare.output.x", "operator": "equals", "expected": 2},
               "action": code_action(json!({input: "inputs.answer"}))})
    };
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "compare", "action": code_action(json!({"x": "inputs.answer"}))},
            speculative("first", "y"),
            speculative("second", "z")
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("compare", echo(&[10])),
            ("first", Behavior::Settling(Arc::clone(&first))),
            ("second", Behavior::Settling(Arc::clone(&second))),
        ]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let running = run(&engine, &spec, json!({"answer": 1}));
    tokio::pin!(running);
    assert!(
        tokio::time::timeout(Duration::from_secs(20), &mut running)
            .await
            .is_err()
    );
    first.release.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(10), &mut running)
            .await
            .is_err(),
        "the run still waits for the second step's work"
    );
    assert!(
        !disposed(&ledger, "first") && !disposed(&ledger, "second"),
        "no disposition while any discarded step's work is held"
    );
    second.release.notify_one();
    let outcome = running.await.expect("outcome");
    assert!(first.settled() && second.settled());
    assert!(disposed(&ledger, "first") && disposed(&ledger, "second"));
    assert_eq!(step(&outcome, "first").output, None);
    assert_eq!(step(&outcome, "second").output, None);
}

/// Agent and code verdicts keep their authored outcome, a pass with no
/// citation included, and `decide` aggregates them unchanged; a citation of a
/// source the check cannot reach is rejected with its reason, never dropped
/// or accepted, and a check error stays inconclusive with its reason.
///
/// # Panics
/// Panics when an outcome, citation, or reason differs.
#[tokio::test(start_paused = true)]
async fn hosted_check_verdicts_are_kept_as_authored() {
    let check = |id: &str| json!({"id": id, "statement": id, "check": code_check(json!({"answer": "inputs.answer", "claim": "requirement.statement"}))});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}, "policy": {"type": "json"}},
        "requirements": [check("cited"), check("uncited"), check("unsure"), check("elsewhere"), check("errored"), check("rejected")]
    }));
    let answer = json!([{"slot": "answer", "locator": {"json_pointer": "/text"}}]);
    let policy = json!([{"slot": "policy", "locator": {"page": 1}}]);
    let script = Arc::new(Script {
        checks: HashMap::from([
            (
                "cited",
                Ok(verdict(VerificationVerdict::Passed, answer.clone())),
            ),
            (
                "uncited",
                Ok(verdict(VerificationVerdict::Passed, json!([]))),
            ),
            (
                "unsure",
                Ok(verdict(VerificationVerdict::Inconclusive, json!([]))),
            ),
            (
                "elsewhere",
                Ok(verdict(VerificationVerdict::Passed, policy)),
            ),
            (
                "errored",
                Err(BlockError::Terminal {
                    reason: "invalid verdict".to_owned(),
                }),
            ),
            (
                "rejected",
                Ok(verdict(VerificationVerdict::Failed, json!([]))),
            ),
        ]),
        ..Script::default()
    });
    let hosted = engine(&script, InMemoryTraceSource::new(), 4);
    let outcome = run(
        &hosted,
        &spec,
        json!({"answer": {"text": "hi"}, "policy": {}}),
    )
    .await
    .expect("outcome");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("cited", RequirementOutcome::Passed),
            ("uncited", RequirementOutcome::Passed),
            ("unsure", RequirementOutcome::Inconclusive),
            ("elsewhere", RequirementOutcome::Passed),
            ("errored", RequirementOutcome::Inconclusive),
            ("rejected", RequirementOutcome::Failed),
        ])
    );
    assert_eq!(requirement(&outcome, "cited").citations.len(), 1);
    assert_eq!(requirement(&outcome, "uncited").reason, "scripted");
    assert_eq!(requirement(&outcome, "unsure").reason, "scripted");
    let elsewhere = requirement(&outcome, "elsewhere");
    assert!(elsewhere.citations.is_empty());
    assert_eq!(
        elsewhere.rejected_citations[0].reason,
        "slot policy is not evidence this check reaches"
    );
    assert_eq!(requirement(&outcome, "errored").reason, "invalid verdict");
    assert_eq!(outcome.verdict, VerificationVerdict::Failed);

    let passes = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [check("cited"), check("uncited")]
    }));
    let outcome = run(&hosted, &passes, json!({"answer": {"text": "hi"}}))
        .await
        .expect("outcome");
    assert_eq!(outcome.verdict, VerificationVerdict::Passed);
}

/// Locates a citation's JSON pointer in pinned JSON evidence, and cannot
/// read the `flaky` slot now: [`BlockError::Retryable`], or
/// [`BlockError::Busy`] once `busy` is set.
#[derive(Default)]
struct Pointers {
    /// The run's pinned evidence, as admitted.
    pinned: Mutex<Arc<BTreeMap<SlotName, InputDeclaration>>>,
    /// Whether the `flaky` slot is busy rather than retryable.
    busy: bool,
    /// Every precise citation the reader was asked to locate.
    located: Mutex<Vec<Citation>>,
}

#[async_trait]
impl EvidenceReader for Pointers {
    /// No native media.
    ///
    /// # Errors
    /// Always [`BlockError::Terminal`].
    async fn media(
        &self,
        _evidence: &InputDeclaration,
    ) -> Result<(skald_spec::MediaRef, Box<dyn std::any::Any + Send + Sync>), BlockError> {
        Err(BlockError::Terminal {
            reason: "no media".to_owned(),
        })
    }

    /// Reject a citation of an unpinned slot or an absent pointer.
    ///
    /// # Errors
    /// Returns the transient failure of a `flaky` citation.
    ///
    /// # Panics
    /// Panics when a lock is poisoned.
    async fn validate(&self, citations: &[&Citation]) -> Result<Vec<Option<String>>, BlockError> {
        let pinned = Arc::clone(&self.pinned.lock().expect("pinned"));
        citations
            .iter()
            .map(|citation| {
                if citation.slot.as_str() == "flaky" {
                    let reason = "storage unavailable".to_owned();
                    return Err(if self.busy {
                        BlockError::Busy { reason }
                    } else {
                        BlockError::Retryable { reason }
                    });
                }
                let Some(InputDeclaration::Json { value }) = pinned.get(&citation.slot) else {
                    return Ok(Some(format!("slot {} is not pinned", citation.slot)));
                };
                let Some(locator) = &citation.locator else {
                    return Ok(None);
                };
                self.located
                    .lock()
                    .expect("located")
                    .push((*citation).clone());
                Ok(match locator {
                    Locator::JsonPointer(pointer) if value.pointer(pointer).is_some() => None,
                    _ => Some(format!("slot {} has no such location", citation.slot)),
                })
            })
            .collect()
    }

    /// Keep the admitted evidence.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the lock is poisoned.
    async fn admit(
        &self,
        _slots: &BTreeMap<SlotName, InputSlot>,
        evidence: &Arc<BTreeMap<SlotName, InputDeclaration>>,
    ) -> Result<(), EngineError> {
        *self.pinned.lock().expect("pinned") = Arc::clone(evidence);
        Ok(())
    }
}

/// An inline direct-Verdict Agent check over `answer`, needing an accepted
/// citation when `required`.
fn citing_agent(required: bool) -> Value {
    let mut check = answer_agent();
    check["inputs"] = json!({"answer": "inputs.answer"});
    check.as_object_mut().expect("check").remove("workspace");
    check["agent"]["tool_names"] = json!([]);
    check["agent"]["prompt"]["messages"] = json!([{"role": "user", "content": "Judge ${answer}"}]);
    if required {
        check["citations_required"] = json!(true);
    }
    check
}

/// Settle claims, then recover their saved result with no executor answers.
///
/// # Panics
/// Panics if a settled claim changes or needs another invocation on recovery.
async fn recorded_claims(
    script: &Arc<Script>,
    spec: &Arc<VerifierSpec>,
    inputs: Value,
) -> Retained<ExecutedOutcome> {
    let ledger = Arc::new(Ledger::default());
    let hosted = engine(script, InMemoryTraceSource::new(), 2)
        .with_evidence(Arc::new(Pointers::default()))
        .with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        );
    let outcome = run(&hosted, spec, inputs.clone()).await.expect("claims");
    let recovered = Arc::new(Script::default());
    let resumed = engine(&recovered, InMemoryTraceSource::new(), 2)
        .with_evidence(Arc::new(Pointers::default()))
        .with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        );
    let saved = run(&resumed, spec, inputs).await.expect("saved claims");
    assert!(recovered.calls().is_empty());
    assert_eq!(saved.verdict, outcome.verdict);
    assert_eq!(saved.requirements, outcome.requirements);
    outcome
}

/// Only the candidate named in the original evidence earns a citation,
/// both across whole-Verifier claims and across invocations of one step.
///
/// # Panics
/// Panics if candidate binding, evidence attribution, or aggregation differs.
#[tokio::test(start_paused = true)]
async fn mandatory_claims_keep_their_own_evidence() {
    let claim = |id: &str, binding: &str| {
        let mut check = citing_agent(true);
        check["inputs"] = json!({"answer": binding, "document": "inputs.document"});
        check["agent"]["prompt"]["messages"] =
            json!([{"role":"user","content":"Judge ${answer} against ${document}"}]);
        json!({"id":id, "statement":id, "check":check})
    };
    let inputs = json!({"candidates":{"type":"json"}, "document":{"type":"json"}});
    let siblings = verifier(json!({
        "inputs":inputs,
        "requirements":[claim("first","inputs.candidates[0]"), claim("second","inputs.candidates[1]")]
    }));
    let fanout = verifier(json!({
        "inputs":inputs,
        "steps":[{"id":"review", "foreach":{"items":"inputs.candidates","max_items":2},
            "action":code_action(json!({"candidate":"item"})),
            "requirements":[claim("supported","steps.review.output.candidate")]}]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([("review", echo(&[]))]),
        judge_candidate: true,
        ..Script::default()
    });
    for (spec, step, ids, indexes) in [
        (&siblings, None, ["first", "second"], [None, None]),
        (
            &fanout,
            Some("review"),
            ["supported"; 2],
            [Some(0), Some(1)],
        ),
    ] {
        for supported in 0..2 {
            let candidates = ["alpha", "beta"];
            let outcome = recorded_claims(
                &script,
                spec,
                json!({"candidates":candidates, "document":candidates[supported]}),
            )
            .await;
            assert_eq!(outcome.verdict, VerificationVerdict::Inconclusive);
            assert_eq!(outcome.requirements.len(), 2);
            for (i, id) in ids.iter().enumerate() {
                let result = outcome
                    .requirements
                    .iter()
                    .map(|r| &r.result)
                    .find(|r| r.id.as_str() == *id && r.item_index == indexes[i])
                    .expect("distinct claim identity");
                assert_eq!(result.step.as_ref().map(TaskId::as_str), step);
                assert!(result.rejected_citations.is_empty());
                assert!(result.detail.is_none());
                if i == supported {
                    assert_eq!(result.outcome, RequirementOutcome::Passed);
                    assert_eq!(json!(result.citations), json!([{"slot":"document"}]));
                } else {
                    assert_eq!(result.outcome, RequirementOutcome::Inconclusive);
                    assert!(result.reason.contains("no accepted citation"), "{result:?}");
                    assert!(result.citations.is_empty());
                }
            }
        }
    }
}

/// Validate the actual custom Verdict shape before submitting it to settlement.
///
/// # Panics
/// Panics if the authored named format is invalid.
///
/// # Errors
/// Returns the same terminal error as the Agent for a malformed response.
fn authored_answer(check: &Value, answer: Value) -> Result<CheckOutput, BlockError> {
    let format = serde_json::from_value(check["agent"]["prompt"]["response_format"].clone())
        .expect("named verdict");
    let schema = skald_spec::SharedSchema::new(Value::Object(
        Verdict::response_format(&format).expect("declared schema"),
    ));
    let verdict =
        crate::blocks::verdict_from(&skald_spec::PreparedSchemas::default(), &schema, answer)?;
    Ok(CheckOutput {
        verdict,
        actual: None,
        detail: None,
        provenance: None,
        consumed: BTreeSet::new(),
    })
}

/// Only an accepted, opted-in inconclusive counts as an authored abstention.
/// Custom data cannot assign server detail, even when it names that detail.
///
/// # Panics
/// Panics on incorrect schema acceptance, settlement, or pass-rate accounting.
#[tokio::test(start_paused = true)]
async fn authored_abstention_is_applicable_and_server_owned() {
    let mut check = citing_agent(true);
    check["agent"]["prompt"]["response_format"] = json!({"kind":"verdict", "data":{
        "type":"object", "required":["detail"], "additionalProperties":false,
        "properties":{"detail":{"type":"string"}}
    }});
    let data = json!({"detail":"abstention"});
    let citation = json!({"slot":"answer", "locator":{"json_pointer":"/text"}, "quote":"valid"});
    let bad = json!({"slot":"answer", "locator":{"json_pointer":"/absent"}, "quote":"valid"});
    let answer = |outcome: &str, citations: Value| {
        json!({
            "outcome":outcome, "reason":"cannot establish scope","citations":citations,"data":data
        })
    };
    let empty = answer("inconclusive", json!([]));
    let mut spoof = empty.clone();
    spoof["detail"] = json!("abstention");
    let mut malformed = empty.clone();
    malformed["data"]["detail"] = json!(false);
    for invalid in [spoof, malformed] {
        assert!(matches!(
            authored_answer(&check, invalid),
            Err(BlockError::Terminal { .. })
        ));
    }
    let inputs = json!({"answer":{"text":"valid"}});
    for enabled in [false, true] {
        if enabled {
            check["allow_uncited_inconclusive"] = json!(true);
        }
        for (response, accepted, marked) in [
            (answer("passed", json!([citation])), true, false),
            (answer("inconclusive", json!([citation])), true, enabled),
            (empty.clone(), enabled, enabled),
            (answer("passed", json!([])), false, false),
            (answer("failed", json!([])), false, false),
            (answer("inconclusive", json!([citation, bad])), false, false),
            (answer("inconclusive", json!([bad])), false, false),
        ] {
            let output = authored_answer(&check, response.clone()).expect("schema valid");
            let script = Arc::new(Script {
                checks: HashMap::from([("claim", Ok(output))]),
                ..Script::default()
            });
            for threshold in [0.5, 0.51] {
                let spec = verifier(json!({
                    "inputs":{"answer":{"type":"json"}},
                    "requirements":[
                        {"id":"present","statement":"present","check":{"kind":"assert","path":"inputs.answer","operator":"is_not_null"}},
                        {"id":"claim","statement":"claim","check":check}
                    ],
                    "decide":{"pass_rate":{"threshold":threshold}}
                }));
                let outcome = recorded_claims(&script, &spec, inputs.clone()).await;
                let result = requirement(&outcome, "claim");
                let passed = accepted && response["outcome"] == "passed";
                assert_eq!(
                    result.outcome,
                    if passed {
                        RequirementOutcome::Passed
                    } else {
                        RequirementOutcome::Inconclusive
                    }
                );
                assert_eq!(
                    outcome.verdict,
                    if passed || threshold <= 0.5 {
                        VerificationVerdict::Passed
                    } else {
                        VerificationVerdict::Inconclusive
                    }
                );
                assert_eq!(
                    json!(result.detail),
                    if marked {
                        json!("abstention")
                    } else {
                        Value::Null
                    }
                );
                if accepted {
                    assert_eq!(result.reason, response["reason"]);
                    assert_eq!(json!(result.data), data);
                    assert_eq!(json!(result.citations), response["citations"]);
                    assert!(result.rejected_citations.is_empty());
                } else {
                    assert!(result.data.is_none() && result.citations.is_empty());
                    assert_ne!(result.reason, response["reason"]);
                    if response["citations"] == json!([]) {
                        assert!(result.rejected_citations.is_empty());
                        assert!(result.reason.contains("no accepted citation"));
                    } else {
                        assert_eq!(result.rejected_citations.len(), 1);
                        assert_eq!(json!(result.rejected_citations[0].citation), bad);
                        assert!(
                            result.rejected_citations[0]
                                .reason
                                .contains("no such location")
                        );
                    }
                }
            }
        }
    }
}

/// Only settlement sees the retained pull request. Keep the cited pointer and
/// quote fixed while changing the original, then require a quote in passage mode.
///
/// # Panics
/// Panics if a mismatched or missing highlight supports a passage judgment.
#[tokio::test(start_paused = true)]
async fn pull_request_passages_are_checked_against_the_settled_extraction() {
    let mut check = citing_agent(true);
    check["inputs"] = json!({"answer":"steps.extract.output"});
    for passage in [false, true] {
        if passage {
            check["citation_precision"] = json!("passage");
        }
        let spec = verifier(json!({
            "steps":[{"id":"extract","action":{"kind":"extract","extractor":"pull_request"}}],
            "requirements":[{"id":"claim","statement":"review the change","check":check}]
        }));
        for (original, quote, accepted) in [
            ("limit 500", Some("500"), true),
            ("limit 501", Some("500"), false),
            ("limit 500", None, !passage),
        ] {
            let citation = json!({"slot":PULL_REQUEST_SOURCE,"locator":{"json_pointer":"/pr/title"},"quote":quote});
            let output = verdict(VerificationVerdict::Passed, json!([citation]));
            let canonical = output.verdict.citations[0].clone();
            let script = Arc::new(Script {
                actions: HashMap::from([(
                    "extract",
                    Behavior::Attempts(vec![], json!({"pr":{"title":original}})),
                )]),
                checks: HashMap::from([("claim", Ok(output))]),
                ..Script::default()
            });
            let outcome = run(
                &engine(&script, InMemoryTraceSource::new(), 1),
                &spec,
                json!({}),
            )
            .await
            .expect("review");
            let result = requirement(&outcome, "claim");
            if accepted {
                assert_eq!(outcome.verdict, VerificationVerdict::Passed);
                assert_eq!(result.citations, [canonical]);
                assert!(result.rejected_citations.is_empty());
            } else {
                assert_eq!(outcome.verdict, VerificationVerdict::Inconclusive);
                assert!(result.citations.is_empty() && result.detail.is_none());
                assert_eq!(result.rejected_citations.len(), 1);
                assert_eq!(result.rejected_citations[0].citation, canonical);
                assert!(!result.rejected_citations[0].reason.is_empty());
            }
        }
    }
}

/// Unreadable originals, missing input and provider failures never become
/// authored abstentions, even with the waiver enabled.
///
/// # Panics
/// Panics on a lost failure classification, synthetic judgment, or spurious dispatch.
#[tokio::test(start_paused = true)]
async fn abstention_never_masks_operational_failures() {
    let mut check = citing_agent(true);
    check["inputs"] = json!({"answer":"inputs.flaky"});
    let input = json!({"flaky":{"text":"evidence"}});
    for enabled in [false, true] {
        if enabled {
            check["allow_uncited_inconclusive"] = json!(true);
            check["citation_precision"] = json!("passage");
        }
        let spec = verifier(json!({
            "inputs":{"flaky":{"type":"json"}},
            "requirements":[{"id":"claim","statement":"claim","check":check}]
        }));
        let supplied = verdict(
            VerificationVerdict::Inconclusive,
            json!([
                {"slot":"flaky","locator":{"json_pointer":"/text"},"quote":"evidence"}
            ]),
        );
        let script = Arc::new(Script {
            checks: HashMap::from([("claim", Ok(supplied))]),
            ..Script::default()
        });
        let hosted = engine(&script, InMemoryTraceSource::new(), 1)
            .with_evidence(Arc::new(Pointers::default()));
        let missing = run(&hosted, &spec, json!({})).await.expect("missing input");
        assert!(script.calls().is_empty());
        let unavailable = run(&hosted, &spec, input.clone())
            .await
            .expect("storage failure");
        let provider = Arc::new(Script {
            checks: HashMap::from([(
                "claim",
                Err(BlockError::Retryable {
                    reason: "provider unavailable".to_owned(),
                }),
            )]),
            ..Script::default()
        });
        let failed = run(
            &engine(&provider, InMemoryTraceSource::new(), 1),
            &spec,
            input.clone(),
        )
        .await
        .expect("provider failure");
        for (outcome, reason) in [
            (missing, "was not supplied"),
            (unavailable, "storage unavailable"),
            (failed, "provider unavailable"),
        ] {
            let result = requirement(&outcome, "claim");
            assert_eq!(outcome.verdict, VerificationVerdict::Inconclusive);
            assert_eq!(result.outcome, RequirementOutcome::Inconclusive);
            assert!(result.reason.contains(reason), "{result:?}");
            assert!(result.detail.is_none() && result.data.is_none());
            assert!(result.citations.is_empty() && result.rejected_citations.is_empty());
        }
        let busy =
            engine(&script, InMemoryTraceSource::new(), 1).with_evidence(Arc::new(Pointers {
                busy: true,
                ..Pointers::default()
            }));
        assert!(matches!(run(&busy, &spec, input.clone()).await,
            Err(EngineError::Busy(reason)) if reason == "storage unavailable"));
    }
}

/// Each supplied citation is classified on its own: a reachable, located one
/// is accepted, and an unreachable or unlocated one is rejected with its
/// reason without changing an optional check's judgment; a whole-source
/// citation is accepted without locating anything. A check requiring
/// citations is inconclusive, any outcome, with none accepted or with one
/// rejected, which stays listed. A transient evidence failure is never a rejection,
/// even after a known-invalid citation: it stays inconclusive, or busy.
///
/// # Panics
/// Panics when an outcome, accepted or rejected citation, or reason differs.
#[tokio::test(start_paused = true)]
async fn citations_are_classified_without_losing_the_judgment() {
    let check = |id: &str, check: Value| json!({"id": id, "statement": id, "check": check});
    let code = || code_check(json!({"answer": "inputs.answer"}));
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}, "policy": {"type": "json"}, "flaky": {"type": "json"}},
        "requirements": [
            check("mixed", code()),
            check("whole", code()),
            check("required-none", citing_agent(true)),
            check("required-mixed", citing_agent(true)),
            check("required-empty", citing_agent(true)),
            check("optional-agent", citing_agent(false)),
            check("transient", code_check(json!({"answer": "inputs.answer", "flaky": "inputs.flaky"}))),
        ]
    }));
    let text = json!({"slot": "answer", "locator": {"json_pointer": "/text"}});
    let missing = json!({"slot": "answer", "locator": {"json_pointer": "/note"}});
    let unreachable = json!({"slot": "policy", "locator": {"json_pointer": ""}});
    let whole = json!({"slot": "answer"});
    let flaky = json!({"slot": "flaky", "locator": {"json_pointer": ""}});
    let scripted = |outcome, citations: Value| Ok(verdict(outcome, citations));
    let script = Arc::new(Script {
        checks: HashMap::from([
            (
                "mixed",
                scripted(
                    VerificationVerdict::Passed,
                    json!([text, missing, unreachable]),
                ),
            ),
            (
                "whole",
                scripted(VerificationVerdict::Failed, json!([whole])),
            ),
            (
                "required-none",
                scripted(VerificationVerdict::Passed, json!([missing])),
            ),
            (
                "required-mixed",
                scripted(VerificationVerdict::Failed, json!([missing, text])),
            ),
            (
                "required-empty",
                scripted(VerificationVerdict::Inconclusive, json!([])),
            ),
            (
                "optional-agent",
                scripted(VerificationVerdict::Passed, json!([missing])),
            ),
            (
                "transient",
                scripted(VerificationVerdict::Passed, json!([missing, flaky])),
            ),
        ]),
        ..Script::default()
    });
    let reader = Arc::new(Pointers::default());
    let hosted = engine(&script, InMemoryTraceSource::new(), 4)
        .with_evidence(Arc::clone(&reader) as Arc<dyn EvidenceReader>);
    let inputs = json!({"answer": {"text": "hi"}, "policy": {}, "flaky": {}});
    let outcome = run(&hosted, &spec, inputs.clone()).await.expect("outcome");

    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("mixed", RequirementOutcome::Passed),
            ("whole", RequirementOutcome::Failed),
            ("required-none", RequirementOutcome::Inconclusive),
            ("required-mixed", RequirementOutcome::Inconclusive),
            ("required-empty", RequirementOutcome::Inconclusive),
            ("optional-agent", RequirementOutcome::Passed),
            ("transient", RequirementOutcome::Inconclusive),
        ])
    );
    let cited =
        |id: &str| serde_json::to_value(&requirement(&outcome, id).citations).expect("json");
    let rejected = |id: &str| {
        requirement(&outcome, id)
            .rejected_citations
            .iter()
            .map(|rejected| {
                (
                    serde_json::to_value(&rejected.citation).expect("json"),
                    rejected.reason.as_str(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(cited("mixed"), json!([text]));
    assert_eq!(
        rejected("mixed"),
        [
            (missing.clone(), "slot answer has no such location"),
            (
                unreachable,
                "slot policy is not evidence this check reaches"
            ),
        ]
    );
    assert_eq!(
        requirement(&outcome, "mixed").reason,
        "scripted",
        "the judgment is kept"
    );
    assert_eq!(
        (cited("whole"), rejected("whole")),
        (json!([whole]), vec![])
    );
    assert_eq!(cited("required-none"), json!([]));
    assert_eq!(
        rejected("required-none"),
        [(missing.clone(), "slot answer has no such location")]
    );
    assert!(
        requirement(&outcome, "required-none")
            .reason
            .contains("no accepted citation"),
        "{}",
        requirement(&outcome, "required-none").reason
    );
    assert_eq!(
        rejected("required-mixed"),
        [(missing.clone(), "slot answer has no such location")]
    );
    assert!(
        requirement(&outcome, "required-mixed")
            .reason
            .contains("one it supplied was rejected"),
        "{}",
        requirement(&outcome, "required-mixed").reason
    );
    assert!(
        requirement(&outcome, "required-empty")
            .reason
            .contains("no accepted citation")
    );
    assert_eq!(cited("optional-agent"), json!([]));
    assert_eq!(rejected("optional-agent").len(), 1);
    let transient = requirement(&outcome, "transient");
    assert_eq!(
        (
            transient.reason.as_str(),
            transient.citations.len(),
            transient.rejected_citations.len()
        ),
        ("storage unavailable", 0, 0),
        "a transient failure is never a rejection"
    );
    assert!(
        !reader
            .located
            .lock()
            .expect("located")
            .iter()
            .any(|citation| citation.locator.is_none()),
        "a whole-source citation is never located"
    );

    let busy = Arc::new(Pointers {
        busy: true,
        ..Pointers::default()
    });
    let refused = engine(&script, InMemoryTraceSource::new(), 4)
        .with_evidence(busy as Arc<dyn EvidenceReader>);
    assert!(matches!(
        run(&refused, &spec, inputs).await,
        Err(EngineError::Busy(reason)) if reason == "storage unavailable"
    ));
}

/// A one-column numeric sample batch.
fn samples(
    column: &str,
    values: impl IntoIterator<Item = f64>,
) -> arrow::record_batch::RecordBatch {
    use arrow::array::Float64Array;
    use arrow::datatypes::{DataType, Field, Schema};
    let schema = Schema::new(vec![Field::new(column, DataType::Float64, true)]);
    let values: Float64Array = values.into_iter().collect::<Vec<_>>().into();
    arrow::record_batch::RecordBatch::try_new(Arc::new(schema), vec![Arc::new(values)])
        .expect("sample batch")
}

/// A drift requirement over `inputs.<slot>` with the given method fields.
///
/// # Panics
/// Panics when `method` is not a JSON object.
fn drift_requirement(id: &str, slot: &str, method: Value) -> Value {
    let mut check = json!({"kind": "drift", "on": format!("inputs.{slot}"), "condition": {"kind": "Statistical"}});
    check
        .as_object_mut()
        .expect("object")
        .extend(method.as_object().expect("object").clone());
    json!({"id": id, "statement": id, "check": check})
}

/// Drift requirements score through `vala-drift`: Custom compares the
/// window mean, PSI scores against fitted state and keeps the report as
/// detail, and missing samples, unready baselines, and too few rows are
/// inconclusive with the scorer's reason, all with drift provenance.
///
/// # Panics
/// Panics when a drift outcome, detail, or provenance differs.
#[tokio::test(start_paused = true)]
async fn drift_requirements_score_through_vala_drift() {
    let custom = |id: &str, baseline: f64| {
        drift_requirement(
            id,
            "latency",
            json!({"method": "Custom", "signal": {"kind": "Metric", "name": "ms"},
            "profile": {"kind": "Custom", "metric_name": "ms", "baseline_value": baseline, "alert_threshold": 5.0}}),
        )
    };
    let psi = |id: &str, slot: &str| {
        drift_requirement(
            id,
            slot,
            json!({"method": "Psi",
            "signal": {"kind": "Distribution", "baseline_ref": {"kind": "Data", "name": "train", "version": "1.0.0"}, "features": ["x"]},
            "profile": {"kind": "Psi", "binning_strategy": {"kind": "EqualWidth", "n_bins": 4}, "threshold": {"kind": "Fixed", "value": 0.2}}}),
        )
    };
    let spec = verifier(json!({
        "inputs": {
            "latency": {"type": "samples", "features": ["ms"]},
            "shifted": {"type": "samples", "features": ["x"]},
            "few": {"type": "samples", "features": ["x"]},
            "unrecorded": {"type": "samples", "features": ["x"]}
        },
        "requirements": [
            custom("steady", 100.0), custom("slow", 50.0),
            psi("psi-shift", "shifted"), psi("psi-unready", "shifted"), psi("psi-few", "few"), psi("psi-none", "unrecorded")
        ]
    }));
    let check = |id: &str| match &spec
        .requirements
        .iter()
        .find(|r| r.id.as_str() == id)
        .expect("requirement")
        .check
    {
        Check::Drift(check) => check.spec.clone(),
        other => panic!("not a drift check: {other:?}"),
    };
    let baseline = vala_drift::fit_baseline(
        &samples("x", (0..200).map(|i| f64::from(i % 100))),
        &check("psi-shift"),
    )
    .expect("fitted baseline");
    let drift = DriftChecks::new(
        None,
        BTreeMap::from([
            (TaskId::new("psi-shift").expect("id"), baseline.clone()),
            (TaskId::new("psi-few").expect("id"), baseline),
        ]),
        BTreeMap::from([
            (
                SlotName::new("latency").expect("slot"),
                samples("ms", [99.0, 101.0, 100.0]),
            ),
            (
                SlotName::new("shifted").expect("slot"),
                samples("x", (0..200).map(|i| f64::from(75 + i % 25))),
            ),
            (
                SlotName::new("few").expect("slot"),
                samples("x", (0..10).map(f64::from)),
            ),
        ]),
    );
    let script = Arc::new(Script::default());
    let outcome = engine(&script, InMemoryTraceSource::new(), 4)
        .with_drift(drift)
        .run(
            Arc::clone(&spec),
            BTreeMap::new(),
            Instant::now() + Duration::from_secs(60),
        )
        .await
        .expect("outcome");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("steady", RequirementOutcome::Passed),
            ("slow", RequirementOutcome::Failed),
            ("psi-shift", RequirementOutcome::Failed),
            ("psi-unready", RequirementOutcome::Inconclusive),
            ("psi-few", RequirementOutcome::Inconclusive),
            ("psi-none", RequirementOutcome::Inconclusive),
        ])
    );
    let shifted = requirement(&outcome, "psi-shift");
    assert!(
        matches!(shifted.detail, Some(RequirementDetail::Drift(_))),
        "{shifted:?}"
    );
    assert!(
        requirement(&outcome, "psi-unready")
            .reason
            .contains("not ready")
    );
    assert!(
        requirement(&outcome, "psi-none")
            .reason
            .contains("no samples")
    );
    assert!(
        outcome
            .requirements
            .iter()
            .all(|r| r.provenance == Some(CallProvenance::Drift { window: None })),
        "every drift result names its window"
    );
    assert!(script.calls().is_empty());
}

/// A caller-scored drift report maps without samples or fitted state, so
/// server-side window aggregates reach the same requirement projection.
///
/// # Panics
/// Panics when the pre-scored report is not the requirement's outcome.
#[tokio::test(start_paused = true)]
async fn drift_requirement_maps_caller_scored_report() {
    let spec = verifier(json!({
        "inputs": {"current": {"type": "samples", "features": ["x"]}},
        "requirements": [drift_requirement(
            "psi-shift",
            "current",
            json!({"method": "Psi",
            "signal": {"kind": "Distribution", "baseline_ref": {"kind": "Data", "name": "train", "version": "1.0.0"}, "features": ["x"]},
            "profile": {"kind": "Psi", "binning_strategy": {"kind": "EqualWidth", "n_bins": 4}, "threshold": {"kind": "Fixed", "value": 0.2}}}),
        )]
    }));
    let report: vala_drift::DriftReport = serde_json::from_value(json!({
        "method": "Psi",
        "features": {"x": {"feature": "x", "score": 0.9, "threshold": 0.2, "verdict": "Drift"}},
        "verdict": "Drift"
    }))
    .expect("report");
    let drift = DriftChecks::default().with_report(TaskId::new("psi-shift").expect("id"), report);
    let script = Arc::new(Script::default());
    let outcome = engine(&script, InMemoryTraceSource::new(), 1)
        .with_drift(drift)
        .run(
            spec,
            BTreeMap::new(),
            Instant::now() + Duration::from_secs(60),
        )
        .await
        .expect("outcome");
    let shifted = requirement(&outcome, "psi-shift");
    assert_eq!(shifted.outcome, RequirementOutcome::Failed);
    assert_eq!(shifted.reason, "1 of 1 features drifted (Drift)");
    assert!(matches!(shifted.detail, Some(RequirementDetail::Drift(_))));
}

/// A Custom drift window with a null measurement of its configured metric
/// is unscored and inconclusive, keeping its window and empty report, rather
/// than passing on the non-null mean; nulls in unrelated columns do not
/// matter, complete windows still pass or fail, and a missing metric column
/// is still the scorer's refusal.
///
/// # Panics
/// Panics when a Custom outcome, detail, or provenance differs.
#[tokio::test(start_paused = true)]
async fn custom_drift_needs_complete_measurements() {
    use arrow::array::{Float64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use chrono::{TimeZone, Utc};
    let custom = |id: &str, slot: &str, baseline: f64| {
        drift_requirement(
            id,
            slot,
            json!({"method": "Custom", "signal": {"kind": "Metric", "name": "ms"},
            "profile": {"kind": "Custom", "metric_name": "ms", "baseline_value": baseline, "alert_threshold": 5.0}}),
        )
    };
    let spec = verifier(json!({
        "inputs": {
            "holes": {"type": "samples", "features": ["ms"]},
            "noted": {"type": "samples", "features": ["ms"]},
            "renamed": {"type": "samples", "features": ["ms"]}
        },
        "requirements": [
            custom("holes", "holes", 100.0), custom("noted", "noted", 100.0),
            custom("noted-slow", "noted", 50.0), custom("renamed", "renamed", 100.0)
        ]
    }));
    let schema = Schema::new(vec![
        Field::new("ms", DataType::Float64, true),
        Field::new("note", DataType::Utf8, true),
    ]);
    let noted = arrow::record_batch::RecordBatch::try_new(
        Arc::new(schema),
        vec![
            Arc::new(Float64Array::from(vec![99.0, 101.0])),
            Arc::new(StringArray::from(vec![None::<&str>, None])),
        ],
    )
    .expect("noted batch");
    let holes = arrow::record_batch::RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("ms", DataType::Float64, true)])),
        vec![Arc::new(Float64Array::from(vec![Some(100.0), None]))],
    )
    .expect("holes batch");
    let window = DriftWindow {
        start: Utc
            .with_ymd_and_hms(2026, 10, 1, 0, 0, 0)
            .single()
            .expect("start"),
        end: Utc
            .with_ymd_and_hms(2026, 10, 2, 0, 0, 0)
            .single()
            .expect("end"),
    };
    let drift = DriftChecks::new(
        Some(window),
        BTreeMap::new(),
        BTreeMap::from([
            (SlotName::new("holes").expect("slot"), holes),
            (SlotName::new("noted").expect("slot"), noted),
            (
                SlotName::new("renamed").expect("slot"),
                samples("latency", [100.0]),
            ),
        ]),
    );
    let script = Arc::new(Script::default());
    let outcome = engine(&script, InMemoryTraceSource::new(), 4)
        .with_drift(drift)
        .run(
            Arc::clone(&spec),
            BTreeMap::new(),
            Instant::now() + Duration::from_secs(60),
        )
        .await
        .expect("outcome");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("holes", RequirementOutcome::Inconclusive),
            ("noted", RequirementOutcome::Passed),
            ("noted-slow", RequirementOutcome::Failed),
            ("renamed", RequirementOutcome::Inconclusive),
        ])
    );
    assert_eq!(outcome.verdict, VerificationVerdict::Failed);
    let holes = requirement(&outcome, "holes");
    assert!(
        matches!(&holes.detail, Some(RequirementDetail::Drift(report)) if report.features.is_empty()),
        "{holes:?}"
    );
    assert!(
        requirement(&outcome, "renamed").reason.contains("ms"),
        "the scorer's missing-feature refusal is kept"
    );
    assert!(
        outcome.requirements.iter().all(|r| r.provenance
            == Some(CallProvenance::Drift {
                window: Some(window)
            })),
        "every drift result names its window"
    );
}

/// A block refused process capacity stops the whole execution busy: a busy
/// action spends none of its authored retries and leaves no step result,
/// and a busy check is never judged inconclusive. A retryable failure keeps
/// its authored retry.
///
/// # Panics
/// Panics when a busy block is retried, judged, or settled, or a retryable
/// failure loses its retry.
#[tokio::test(start_paused = true)]
async fn capacity_refusal_stops_the_execution_without_judging() {
    let busy = || BlockError::Busy {
        reason: "no worker".to_owned(),
    };
    let stepped = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "draft", "action": code_action(json!({"x": "inputs.answer"})), "retries": 2}]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([(
            "draft",
            Behavior::Attempts(vec![busy(), busy(), busy()], json!({})),
        )]),
        ..Script::default()
    });
    let refused = run(
        &engine(&script, InMemoryTraceSource::new(), 1),
        &stepped,
        json!({"answer": "a"}),
    )
    .await;
    assert!(
        matches!(refused, Err(EngineError::Busy(ref reason)) if reason == "no worker"),
        "{refused:?}"
    );
    assert_eq!(
        script.calls(),
        ["action:draft"],
        "a busy action is not retried"
    );

    let checked = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [{"id": "judged", "statement": "Judged", "check": code_check(json!({"x": "inputs.answer"}))}]
    }));
    let script = Arc::new(Script {
        checks: HashMap::from([("judged", Err(busy()))]),
        ..Script::default()
    });
    let refused = run(
        &engine(&script, InMemoryTraceSource::new(), 1),
        &checked,
        json!({"answer": "a"}),
    )
    .await;
    assert!(
        matches!(refused, Err(EngineError::Busy(_))),
        "a busy check is not judged: {refused:?}"
    );

    let script = Arc::new(Script {
        actions: HashMap::from([(
            "draft",
            Behavior::Attempts(
                vec![BlockError::Retryable {
                    reason: "provider".to_owned(),
                }],
                json!({}),
            ),
        )]),
        ..Script::default()
    });
    let retried = run(
        &engine(&script, InMemoryTraceSource::new(), 1),
        &stepped,
        json!({"answer": "a"}),
    )
    .await
    .expect("a retryable failure keeps its retry");
    assert_eq!(script.calls(), ["action:draft", "action:draft"]);
    assert_eq!(step(&retried, "draft").attempts, 2);
}

/// A tool-call spend survives its attempt: each request reports its count
/// while the attempt runs, the reclaimed attempt after a refusal resumes
/// from the two requests the refused one spent and is admitted only the
/// remaining three of five, spending no retry, an attempt interrupted after
/// recording three leaves the next attempt two, and a fresh invocation gets
/// all five.
///
/// # Panics
/// Panics when a spend is not reported, a resumed allowance admits other
/// than its remaining requests, or the refusal spends a retry.
#[tokio::test]
async fn refused_attempts_keep_their_tool_spend() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "draft", "retries": 1, "action": code_action(json!({"x": "inputs.answer"}))}]
    }));
    let spends = || {
        Arc::new(Script {
            actions: HashMap::from([("draft", Behavior::Spends { first: 2, limit: 5 })]),
            ..Script::default()
        })
    };
    let ledger = Arc::new(Ledger::default());
    let refused = engine(&spends(), InMemoryTraceSource::new(), 1).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    assert!(matches!(
        run(&refused, &spec, json!({"answer": 1})).await,
        Err(EngineError::Busy(_))
    ));
    let first = Producer::plain(&TaskId::new("draft").expect("task"), 1);
    assert_eq!(
        ledger.spends.lock().expect("ledger").get(&first),
        Some(&2),
        "each request reports its count while the attempt runs"
    );

    let reclaimed = |state: &ExecutionState| {
        let script = spends();
        // The reclaim's script starts past its refused first attempt.
        script
            .attempts
            .lock()
            .expect("attempts")
            .insert("draft".to_owned(), 1);
        engine(&script, InMemoryTraceSource::new(), 1)
            .with_checkpoints(Arc::clone(&ledger) as Arc<dyn Checkpoints>, state)
    };
    let resumed = run(&reclaimed(&ledger.recorded()), &spec, json!({"answer": 1}))
        .await
        .expect("outcome");
    let draft = step(&resumed, "draft");
    assert_eq!(
        (draft.output.clone(), draft.attempts),
        (Some(json!(3)), 1),
        "the retry resumes from two spent and spends no retry"
    );

    let interrupted = ExecutionState {
        invocations: vec![InvocationRecord {
            sequence: 1,
            producer: first,
            settlement: None,
            tool_calls_spent: 3,
            released: false,
        }],
        ..ExecutionState::default()
    };
    let recovered = run(&reclaimed(&interrupted), &spec, json!({"answer": 1}))
        .await
        .expect("outcome");
    assert_eq!(
        step(&recovered, "draft").output,
        Some(json!(2)),
        "the retry after an interruption resumes from the recorded three"
    );

    let fresh = run(
        &reclaimed(&ExecutionState::default()),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    assert_eq!(step(&fresh, "draft").output, Some(json!(5)));
}

/// A capacity refusal defers the execution without throwing away work
/// already dispatched: a fanout sibling and an unrelated step that were
/// running settle and are recorded before the refusal returns, the refused
/// attempt is forgotten, and the reclaimed execution runs only the refused
/// item, without spending the step's single attempt on the siblings.
///
/// # Panics
/// Panics when the refusal drops running work, a settled block runs again,
/// or the reclaimed step fails.
#[tokio::test(start_paused = true)]
async fn capacity_refusal_lets_dispatched_work_settle() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "map", "foreach": {"count": 2}, "action": code_action(json!({}))},
            {"id": "other", "action": code_action(json!({"x": "inputs.answer"}))}
        ]
    }));
    let script = |busy: Vec<u32>| {
        Arc::new(Script {
            actions: HashMap::from([
                (
                    "map",
                    Behavior::Echo {
                        delays: vec![5],
                        fail: Vec::new(),
                        busy,
                    },
                ),
                ("other", echo(&[5])),
            ]),
            ..Script::default()
        })
    };
    let refused = script(vec![1]);
    let ledger = Arc::new(Ledger::default());
    let outcome = run(
        &engine(&refused, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await;
    assert!(matches!(outcome, Err(EngineError::Busy(_))), "{outcome:?}");
    assert_eq!(
        ledger.attempts(),
        [("map".to_owned(), 1, true), ("other".to_owned(), 1, true)],
        "running work settles and the refused attempt is forgotten"
    );

    let reclaimed = script(Vec::new());
    let outcome = run(
        &engine(&reclaimed, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::new(Ledger::default()) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("the reclaimed execution runs");
    assert_eq!(reclaimed.calls(), ["action:map[1]", "done:map[1]"]);
    assert_eq!(step(&outcome, "map").status, StepStatus::Succeeded);
    assert_eq!(step(&outcome, "other").status, StepStatus::Succeeded);
}

/// Every action attempt and check is timed into the block histogram under
/// its block and kind: a judged assertion and a succeeded action record
/// `ok`, and a check whose executor failed records `error`.
///
/// # Panics
/// Panics when the outcome fails or the rendered exposition lacks a series.
#[tokio::test(start_paused = true)]
async fn every_block_is_timed_by_block_kind_and_outcome() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [
            {"id": "yes", "statement": "Answered yes", "check": {"kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": "yes"}},
            {"id": "coded", "statement": "Code judged", "check": code_check(json!({"x": "inputs.answer"}))}
        ],
        "steps": [{"id": "work", "action": code_action(json!({"x": "inputs.answer"}))}]
    }));
    let script = Arc::new(Script::default());
    run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": "yes"}),
    )
    .await
    .expect("outcome");
    let text = handle.render();
    for series in [
        r#"block="check",kind="assert",outcome="ok""#,
        r#"block="check",kind="code",outcome="error""#,
        r#"block="action",kind="code",outcome="ok""#,
    ] {
        assert!(
            text.contains(&format!(
                "wyrd_verification_block_duration_seconds_count{{{series}}} 1"
            )),
            "{series}: {text}"
        );
    }
}

/// The execution's block clock records one interval per action attempt and
/// check, so the host can subtract the Verifier's own time from the whole
/// execution.
///
/// # Panics
/// Panics when the outcome fails or the clock holds another count.
#[tokio::test(start_paused = true)]
async fn block_clock_records_every_block_once() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [
            {"id": "yes", "statement": "Answered yes", "check": {"kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": "yes"}}
        ],
        "steps": [{"id": "work", "action": code_action(json!({"x": "inputs.answer"}))}]
    }));
    let script = Arc::new(Script::default());
    let clock = super::BlockClock::default();
    run(
        &engine(&script, InMemoryTraceSource::new(), 4).with_clock(clock.clone()),
        &spec,
        json!({"answer": "yes"}),
    )
    .await
    .expect("outcome");
    let intervals = clock.intervals();
    assert_eq!(intervals.len(), 2, "one action and one check");
    assert!(intervals.iter().all(|(start, end)| start <= end));
}

/// A trace source counting fetches per trace: `landed` returns its spans,
/// every other trace has not landed yet, and each fetch yields once so
/// concurrent checks really overlap the read.
#[derive(Default)]
struct CountingTraces {
    /// Spans of every landed trace.
    landed: HashMap<TraceId, Arc<Vec<SpanRecord>>>,
    /// Fetches made per trace.
    fetches: Mutex<HashMap<TraceId, usize>>,
}

impl CountingTraces {
    /// Fetches of `trace` so far.
    ///
    /// # Panics
    /// Panics when a fetch panicked while holding the count lock.
    fn fetches(&self, trace: TraceId) -> usize {
        self.fetches
            .lock()
            .expect("fetches")
            .get(&trace)
            .copied()
            .unwrap_or(0)
    }
}

#[async_trait]
impl TraceSource for CountingTraces {
    /// Count the fetch, yield, then return the landed spans.
    ///
    /// # Errors
    /// Returns [`TraceUnavailable::NotYetLanded`] for a trace not landed.
    ///
    /// # Panics
    /// Panics when another fetch panicked while holding the count lock.
    async fn fetch(
        &self,
        trace_id: TraceId,
        _deadline: Duration,
    ) -> Result<Arc<Vec<SpanRecord>>, TraceUnavailable> {
        *self
            .fetches
            .lock()
            .expect("fetches")
            .entry(trace_id)
            .or_default() += 1;
        tokio::task::yield_now().await;
        self.landed
            .get(&trace_id)
            .cloned()
            .ok_or(TraceUnavailable::NotYetLanded { trace_id })
    }
}

/// A Verifier over trace slots `a`, `b` (naming the same trace as `a`), and
/// `late`: two concurrent checks on `a`, one on `b`, and one on `late`.
///
/// # Panics
/// Panics when the fixture is not a valid Verifier spec, as [`verifier`]
/// does.
fn shared_trace_verifier() -> Arc<VerifierSpec> {
    let check = |slot: &str, selector: &str, expected: Value| json!({"kind": "trace", "on": format!("inputs.{slot}"), "span_selector": selector, "operator": "equals", "expected": expected});
    verifier(json!({
        "inputs": {"a": {"type": "trace"}, "b": {"type": "trace"}, "late": {"type": "trace"}},
        "requirements": [
            {"id": "first", "statement": "Retrieves first", "check": check("a", "$.spans[0].name", json!("retrieve"))},
            {"id": "second", "statement": "Ranks second", "check": check("a", "$.spans[1].name", json!("rank"))},
            {"id": "same", "statement": "Same trace", "check": check("b", "$.spans[1].name", json!("rank"))},
            {"id": "late", "statement": "Late trace", "check": check("late", "$.spans[0].name", json!("retrieve"))}
        ]
    }))
}

/// Trace evidence of `shared_trace_verifier` over `landed` and `late`.
///
/// # Panics
/// Panics when a slot name is invalid.
fn trace_evidence(landed: TraceId, late: TraceId) -> BTreeMap<SlotName, InputDeclaration> {
    [("a", landed), ("b", landed), ("late", late)]
        .into_iter()
        .map(|(slot, trace_id)| {
            (
                SlotName::new(slot).expect("slot"),
                InputDeclaration::Trace { trace_id },
            )
        })
        .collect()
}

/// Concurrent checks and different slots naming one trace share one read
/// per attempt and judge the same collection, a different trace is read
/// separately, and a new run reads afresh.
///
/// # Panics
/// Panics when a fetch count or outcome differs.
#[tokio::test(start_paused = true)]
async fn trace_checks_share_one_attempt_read() {
    let landed = TraceId::from_hex("0af7651916cd43dd8448eb211c80319c").expect("trace");
    let late = TraceId::from_hex("1af7651916cd43dd8448eb211c80319c").expect("trace");
    let spans = vec![
        span(
            landed,
            SpanId::from_hex("b7ad6b7169203331").expect("span"),
            "retrieve",
        ),
        span(
            landed,
            SpanId::from_hex("b7ad6b7169203332").expect("span"),
            "rank",
        ),
    ];
    let traces = Arc::new(CountingTraces {
        landed: HashMap::from([(landed, Arc::new(spans))]),
        ..CountingTraces::default()
    });
    let script = Arc::new(Script::default());
    let engine = VerificationEngine::new(
        Arc::clone(&script) as Arc<dyn ActionExecutor>,
        Arc::clone(&script) as Arc<dyn CheckExecutor>,
        Arc::clone(&traces) as Arc<dyn TraceSource>,
        NonZeroUsize::new(4).expect("positive"),
    );
    for attempt in 1..=2 {
        let outcome = engine
            .run(
                shared_trace_verifier(),
                trace_evidence(landed, late),
                Instant::now() + Duration::from_secs(60),
            )
            .await
            .expect("outcome");
        assert_eq!(
            outcomes(&outcome),
            BTreeMap::from([
                ("first", RequirementOutcome::Passed),
                ("second", RequirementOutcome::Passed),
                ("same", RequirementOutcome::Passed),
                ("late", RequirementOutcome::Inconclusive),
            ])
        );
        assert_eq!(
            traces.fetches(landed),
            attempt,
            "one read of the landed trace"
        );
        assert_eq!(traces.fetches(late), attempt, "one read of the late trace");
    }
}

/// Only a deferring engine turns a not-yet-landed trace into
/// [`EngineError::EvidenceUnavailable`]; otherwise it is an inconclusive
/// requirement under the normal decision rule, and another read failure
/// (here a trace the source knows is absent) is never deferred.
///
/// # Panics
/// Panics when an engine result differs.
#[tokio::test(start_paused = true)]
async fn unlanded_traces_defer_only_a_deferring_engine() {
    let landed = TraceId::from_hex("0af7651916cd43dd8448eb211c80319c").expect("trace");
    let late = TraceId::from_hex("1af7651916cd43dd8448eb211c80319c").expect("trace");
    let script = Arc::new(Script::default());
    let engine = |traces: Arc<dyn TraceSource>| {
        VerificationEngine::new(
            Arc::clone(&script) as Arc<dyn ActionExecutor>,
            Arc::clone(&script) as Arc<dyn CheckExecutor>,
            traces,
            NonZeroUsize::new(4).expect("positive"),
        )
    };
    let deadline = || Instant::now() + Duration::from_secs(60);
    let deferred = engine(Arc::new(CountingTraces::default()))
        .with_unlanded_traces_deferred()
        .run(
            shared_trace_verifier(),
            trace_evidence(landed, late),
            deadline(),
        )
        .await;
    assert!(
        matches!(deferred, Err(EngineError::EvidenceUnavailable(ref reason)) if reason.contains("not yet landed")),
        "{deferred:?}"
    );
    let judged = engine(Arc::new(CountingTraces::default()))
        .run(
            shared_trace_verifier(),
            trace_evidence(landed, late),
            deadline(),
        )
        .await
        .expect("outcome");
    assert!(
        judged
            .requirements
            .iter()
            .all(
                |requirement| requirement.result.outcome == RequirementOutcome::Inconclusive
                    && requirement.result.reason.contains("not yet landed")
            ),
        "{judged:?}"
    );
    assert_eq!(judged.verdict, VerificationVerdict::Inconclusive);
    let failed = engine(Arc::new(InMemoryTraceSource::new()))
        .with_unlanded_traces_deferred()
        .run(
            shared_trace_verifier(),
            trace_evidence(landed, late),
            deadline(),
        )
        .await
        .expect("another read failure is judged, never deferred");
    assert_eq!(failed.verdict, VerificationVerdict::Inconclusive);
}

/// One Artifact holding `docs/a.txt`, `docs/b.txt`, and `docsx/c.txt`,
/// selected by exact file, `/`-bounded directory, or whole collection.
struct Kit;

#[async_trait]
impl EvidenceReader for Kit {
    /// No native media.
    ///
    /// # Errors
    /// Always [`BlockError::Terminal`].
    async fn media(
        &self,
        _evidence: &InputDeclaration,
    ) -> Result<(skald_spec::MediaRef, Box<dyn std::any::Any + Send + Sync>), BlockError> {
        Err(BlockError::Terminal {
            reason: "no media".to_owned(),
        })
    }

    /// Accept every citation.
    ///
    /// # Errors
    /// Never fails.
    async fn validate(&self, citations: &[&Citation]) -> Result<Vec<Option<String>>, BlockError> {
        Ok(vec![None; citations.len()])
    }

    /// Select the kit's files.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a selection matching nothing.
    async fn select(
        &self,
        _card: &wyrd_spec::reference::CardRef,
        path: Option<&str>,
    ) -> Result<Vec<String>, BlockError> {
        let files = ["docs/a.txt", "docs/b.txt", "docsx/c.txt"];
        let selected: Vec<String> = files
            .iter()
            .filter(|file| {
                path.is_none_or(|path| {
                    **file == path
                        || file
                            .strip_prefix(path)
                            .is_some_and(|rest| rest.starts_with('/'))
                })
            })
            .map(|file| (*file).to_owned())
            .collect();
        if selected.is_empty() {
            return Err(BlockError::Terminal {
                reason: "no such file".to_owned(),
            });
        }
        Ok(selected)
    }
}

/// An inline Agent declaring `fs.read` over `workspace`.
fn reader_agent(workspace: Value) -> Value {
    json!({
        "kind": "agent",
        "agent": {
            "prompt": {"provider": "openai", "model": "gpt-4o", "messages": [{"role": "user", "content": "Judge"}], "response_format": "verdict"},
            "execution_route": {"kind": "wyrd_gateway", "deployment": "openai-primary"},
            "tool_names": ["fs.read"],
        },
        "workspace": workspace,
    })
}

/// Fixed Artifact selections mount exactly their files at selected-relative
/// paths for steps and checks alike; each file is one pinned evidence slot
/// shared by every selection reaching it, and a citation into it survives.
/// Without a reader, or for a selection matching nothing, the run is refused.
///
/// # Panics
/// Panics when a mount, slot, or refusal differs.
#[tokio::test(start_paused = true)]
async fn fixed_attachments_mount_selected_files_as_pinned_slots() {
    let kit = |path: Option<&str>| {
        let mut artifact = json!({"card": {"kind": "Artifact", "name": "kit", "version": "1.0.0"}});
        if let Some(path) = path {
            artifact["path"] = json!(path);
        }
        json!({"artifact": artifact})
    };
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "read", "action": reader_agent(json!({
            "/inputs/kit": kit(Some("docs")),
            "/inputs/one.txt": kit(Some("docs/a.txt")),
            "/inputs/answer.json": "inputs.answer",
        }))}],
        "requirements": [{"id": "judged", "statement": "s", "check": reader_agent(json!({"/inputs/all": kit(None)}))}],
    }));
    let cited = json!([{"slot": "attachment_2", "locator": {"lines": {"start": 1, "end": 1}}}]);
    let script = Arc::new(Script {
        checks: HashMap::from([("judged", Ok(verdict(VerificationVerdict::Passed, cited)))]),
        ..Script::default()
    });
    let hosted = engine(&script, InMemoryTraceSource::new(), 2).with_evidence(Arc::new(Kit));
    let outcome = run(&hosted, &spec, json!({"answer": {}}))
        .await
        .expect("outcome");
    let slot = |name: &str| BTreeSet::from([SlotName::new(name).expect("slot")]);
    let mounts: HashMap<String, BTreeMap<String, BTreeSet<SlotName>>> = script
        .mounts
        .lock()
        .expect("mounts")
        .iter()
        .map(|(id, workspace)| {
            let sources = workspace
                .iter()
                .map(|(path, input)| (path.clone(), input.sources.clone()))
                .collect();
            (id.clone(), sources)
        })
        .collect();
    assert_eq!(
        mounts["read"],
        BTreeMap::from([
            ("/inputs/answer.json".to_owned(), slot("answer")),
            ("/inputs/kit/a.txt".to_owned(), slot("attachment_0")),
            ("/inputs/kit/b.txt".to_owned(), slot("attachment_1")),
            ("/inputs/one.txt".to_owned(), slot("attachment_0")),
        ])
    );
    assert_eq!(
        mounts["judged"],
        BTreeMap::from([
            ("/inputs/all/docs/a.txt".to_owned(), slot("attachment_0")),
            ("/inputs/all/docs/b.txt".to_owned(), slot("attachment_1")),
            ("/inputs/all/docsx/c.txt".to_owned(), slot("attachment_2")),
        ])
    );
    assert_eq!(
        outcome.evidence[&SlotName::new("attachment_2").expect("slot")],
        InputDeclaration::Artifact {
            artifact: serde_json::from_value(
                json!({"kind": "Artifact", "name": "kit", "version": "1.0.0"})
            )
            .expect("card"),
            path: Some("docsx/c.txt".to_owned()),
        }
    );
    assert_eq!(
        requirement(&outcome, "judged").outcome,
        RequirementOutcome::Passed
    );

    let readerless = engine(&script, InMemoryTraceSource::new(), 2);
    assert!(matches!(
        run(&readerless, &spec, json!({"answer": {}})).await,
        Err(EngineError::InputInvalid(_))
    ));
    let missing = verifier(json!({
        "requirements": [{"id": "judged", "statement": "s", "check": reader_agent(json!({"/inputs/x": kit(Some("doc"))}))}],
    }));
    assert!(matches!(
        run(&hosted, &missing, json!({})).await,
        Err(EngineError::InputInvalid(_))
    ));
}

/// Publication references resolve to typed host mounts: a named member to
/// the successful attempt and its sources, a collection to every settled
/// producer's honest status and attempts once its requirements are judged, and a named member of a step with
/// no successful attempt to a gap that skips its consumer before it runs.
///
/// # Panics
/// Panics when a resolved mount, attempt record, or gap differs.
#[tokio::test(start_paused = true)]
async fn publication_references_resolve_to_attempts_and_statuses() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "review", "retries": 1, "action": reader_agent(json!({"/inputs/a.json": "inputs.answer"})),
             "requirements": [{"id": "review-ok", "statement": "s", "check": code_check(json!({"r": "steps.review.output"}))}]},
            {"id": "broken", "action": reader_agent(json!({"/inputs/a.json": "inputs.answer"}))},
            {"id": "gated", "when": {"path": "inputs.answer.go", "operator": "equals", "expected": true},
             "action": reader_agent(json!({"/inputs/a.json": "inputs.answer"}))},
            {"id": "consume", "action": reader_agent(json!({
                "/inputs/report": "steps.review.publications.report",
                "/inputs/reviews": "steps.review.publications",
                "/inputs/broken": "steps.broken.publications",
                "/inputs/gated": "steps.gated.publications",
            }))},
            {"id": "blocked", "action": reader_agent(json!({"/inputs/report": "steps.broken.publications.report"}))},
            {"id": "none", "foreach": {"items": "inputs.answer.none", "max_items": 3},
             "action": reader_agent(json!({"/inputs/a.json": "inputs.answer"}))},
            {"id": "after-none", "action": reader_agent(json!({"/inputs/none": "steps.none.publications"}))},
        ],
        "requirements": [{"id": "ran", "statement": "s", "check": {"kind": "assert", "path": "inputs.answer", "operator": "is_not_null"}}],
    }));
    let flaky = BlockError::Retryable {
        reason: "flaky".to_owned(),
    };
    let broken = BlockError::Terminal {
        reason: "broken".to_owned(),
    };
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("review", Behavior::Attempts(vec![flaky], json!({}))),
            ("broken", Behavior::Attempts(vec![broken], json!({}))),
        ]),
        checks: HashMap::from([(
            "review-ok",
            Ok(verdict(
                VerificationVerdict::Passed,
                json!([{"slot": "answer", "locator": {"json_pointer": "/go"}}]),
            )),
        )]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": {"go": false, "none": []}}),
    )
    .await
    .expect("outcome");
    let consumed = script.mounts.lock().expect("mounts")["consume"].clone();
    let after_none = script.mounts.lock().expect("mounts")["after-none"].clone();
    let calls = script.calls();
    assert!(
        at(&calls, "check:review-ok") < at(&calls, "action:consume"),
        "a collection consumer waits for its producer's requirements: {calls:?}"
    );
    assert!(
        matches!(
            &after_none["/inputs/none"].value,
            CallValue::Publications { collection, .. }
                if collection.status == StepStatus::Succeeded
                    && collection.invocations.is_empty()
                    && collection.entries.is_empty()
        ),
        "an empty fanout mounts an empty successful collection: {after_none:?}"
    );
    let collection = |status, reason: Option<&str>, invocations: Vec<ProducerInvocation>| {
        CallValue::Publications {
            step: TaskId::new("x").expect("task"),
            collection: PublicationCollection {
                status,
                reason: reason.map(str::to_owned),
                speculation: Speculation::None,
                invocations,
                entries: Vec::new(),
            },
        }
    };
    let invocation = |attempt, status, reason: Option<&str>| ProducerInvocation {
        item_index: None,
        iteration_index: None,
        attempt,
        status,
        reason: reason.map(str::to_owned),
    };
    let answer = BTreeSet::from([SlotName::new("answer").expect("slot")]);
    let observed: BTreeMap<&str, (CallValue, BTreeSet<SlotName>)> = consumed
        .iter()
        .map(|(path, input)| {
            let value = match &input.value {
                CallValue::Publications { collection, .. } => CallValue::Publications {
                    step: TaskId::new("x").expect("task"),
                    collection: collection.clone(),
                },
                value => value.clone(),
            };
            (path.as_str(), (value, input.sources.clone()))
        })
        .collect();
    assert_eq!(
        observed,
        BTreeMap::from([
            (
                "/inputs/report",
                (
                    CallValue::Publication {
                        producer: Producer {
                            step_id: TaskId::new("review").expect("task"),
                            item_index: None,
                            iteration_index: None,
                            attempt: 2,
                        },
                        name: PublicationName::new("report").expect("name"),
                    },
                    answer.clone(),
                ),
            ),
            (
                "/inputs/reviews",
                (
                    collection(
                        StepStatus::Succeeded,
                        None,
                        vec![
                            invocation(1, StepStatus::Failed, Some(crate::blocks::scope::RETRIED)),
                            invocation(2, StepStatus::Succeeded, None),
                        ],
                    ),
                    answer,
                ),
            ),
            (
                "/inputs/broken",
                (
                    collection(
                        StepStatus::Failed,
                        Some("broken"),
                        vec![invocation(1, StepStatus::Failed, Some("broken"))],
                    ),
                    BTreeSet::new(),
                ),
            ),
            (
                "/inputs/gated",
                (
                    collection(
                        StepStatus::Skipped,
                        Some("when `inputs.answer.go` was false"),
                        Vec::new(),
                    ),
                    BTreeSet::new(),
                ),
            ),
        ])
    );
    let blocked = step(&outcome, "blocked");
    assert_eq!(blocked.status, StepStatus::Skipped);
    assert!(
        blocked
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("no successful attempt to publish")),
        "{blocked:?}"
    );
    assert!(!script.calls().contains(&"action:blocked".to_owned()));
}

/// An in-memory invocation record keyed by task and attempt.
#[derive(Default)]
struct Ledger {
    /// Every recorded attempt and its settlement, once it has one.
    attempts: Mutex<BTreeMap<Producer, Option<InvocationSettlement>>>,
    /// Every forgotten refused attempt and the tool requests it recorded.
    released: Mutex<Vec<(Producer, u32)>>,
    /// The latest tool spend each unsettled attempt reported.
    spends: Mutex<BTreeMap<Producer, u32>>,
    /// Every recorded scheduling decision, in order.
    controls: Mutex<Vec<ControlRecord>>,
    /// Every reached approval occurrence, in order.
    reached: Mutex<Vec<ApprovalOccurrence>>,
    /// Every input-wait snapshot reported, in order.
    waits: Mutex<Vec<Vec<InputWait>>>,
}

impl Ledger {
    /// The execution state a reclaimed execution reads back.
    ///
    /// # Panics
    /// Panics when a recording call panicked while holding a lock.
    fn recorded(&self) -> ExecutionState {
        ExecutionState {
            invocations: (1_i64..)
                .zip(self.attempts.lock().expect("ledger").iter())
                .map(|(sequence, (producer, settled))| InvocationRecord {
                    sequence,
                    producer: producer.clone(),
                    settlement: settled.clone(),
                    tool_calls_spent: self
                        .spends
                        .lock()
                        .expect("ledger")
                        .get(producer)
                        .copied()
                        .unwrap_or_default(),
                    released: false,
                })
                .chain(
                    self.released
                        .lock()
                        .expect("ledger")
                        .iter()
                        .map(|(producer, spent)| InvocationRecord {
                            sequence: 0,
                            producer: producer.clone(),
                            settlement: None,
                            tool_calls_spent: *spent,
                            released: true,
                        }),
                )
                .collect(),
            controls: self.controls.lock().expect("ledger").clone(),
            ..ExecutionState::default()
        }
    }

    /// Each recorded attempt and whether it settled.
    ///
    /// # Panics
    /// Panics when a recording call panicked while holding the lock.
    fn attempts(&self) -> Vec<(String, u32, bool)> {
        self.attempts
            .lock()
            .expect("ledger")
            .iter()
            .map(|(producer, settled)| {
                (
                    producer.step_id.as_str().to_owned(),
                    producer.attempt,
                    settled.is_some(),
                )
            })
            .collect()
    }
}

#[async_trait]
impl Checkpoints for Ledger {
    /// Record the attempt unsettled.
    ///
    /// # Errors
    /// Never returns an error.
    ///
    /// # Panics
    /// Panics when another call panicked while holding the lock.
    async fn begin(&self, producer: &Producer) -> Result<(), String> {
        self.attempts
            .lock()
            .expect("ledger")
            .insert(producer.clone(), None);
        Ok(())
    }

    /// Release the attempt, keeping the tool requests it spent.
    ///
    /// # Errors
    /// Never returns an error.
    ///
    /// # Panics
    /// Panics when another call panicked while holding a lock.
    async fn forget(&self, producer: &Producer, tool_calls_spent: u32) -> Result<(), String> {
        self.attempts.lock().expect("ledger").remove(producer);
        self.released
            .lock()
            .expect("ledger")
            .push((producer.clone(), tool_calls_spent));
        Ok(())
    }

    /// Keep the attempt's latest reported tool spend.
    ///
    /// # Panics
    /// Panics when another call panicked while holding the lock.
    fn spent(&self, producer: &Producer, tool_calls_spent: u32) {
        self.spends
            .lock()
            .expect("ledger")
            .insert(producer.clone(), tool_calls_spent);
    }

    /// Record the attempt's settlement.
    ///
    /// # Errors
    /// Never returns an error.
    ///
    /// # Panics
    /// Panics when another call panicked while holding the lock.
    async fn settle(
        &self,
        producer: &Producer,
        settled: Retained<InvocationSettlement>,
    ) -> Result<(), String> {
        self.attempts
            .lock()
            .expect("ledger")
            .insert(producer.clone(), Some(settled.value));
        Ok(())
    }

    /// Record the decision.
    ///
    /// # Errors
    /// Never returns an error.
    ///
    /// # Panics
    /// Panics when another call panicked while holding the lock.
    async fn control(&self, control: &ControlRecord) -> Result<(), String> {
        self.controls.lock().expect("ledger").push(control.clone());
        Ok(())
    }

    /// Record the reached occurrence.
    ///
    /// # Errors
    /// Never returns an error.
    ///
    /// # Panics
    /// Panics when another call panicked while holding the lock.
    async fn reached(&self, occurrence: &ApprovalOccurrence) -> Result<(), String> {
        self.reached
            .lock()
            .expect("ledger")
            .push(occurrence.clone());
        Ok(())
    }

    /// Record the reported snapshot.
    ///
    /// # Errors
    /// Never returns an error.
    ///
    /// # Panics
    /// Panics when another call panicked while holding the lock.
    fn waits(&self, waits: &[InputWait]) -> Result<(), String> {
        self.waits.lock().expect("ledger").push(waits.to_vec());
        Ok(())
    }
}

/// A reclaimed execution restores a settled action and its requirement
/// without calling them again, retries an interrupted attempt within the
/// step's remaining retries, and fails a step whose interrupted attempts
/// spent them without dispatching it.
///
/// # Panics
/// Panics when a block runs again, an attempt is replenished, or a restored
/// result differs.
#[tokio::test(start_paused = true)]
async fn checkpoints_restore_settled_blocks_and_count_interrupted_attempts() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "review", "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [{"id": "agrees", "statement": "the review agrees",
                 "check": code_check(json!({"review": "steps.review.output"}))}]},
            {"id": "late", "retries": 1, "depends_on": ["review"],
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "stuck", "depends_on": ["review"],
             "action": code_action(json!({"x": "inputs.answer"}))}
        ]
    }));
    let passes = || Ok(verdict(VerificationVerdict::Passed, json!([])));
    let hung = Arc::new(Notify::new());
    let crashed = Arc::new(Script {
        actions: HashMap::from([
            ("review", Behavior::Attempts(Vec::new(), json!("reviewed"))),
            ("late", Behavior::Hang(Arc::clone(&hung))),
            ("stuck", Behavior::Hang(Arc::clone(&hung))),
        ]),
        checks: HashMap::from([("agrees", passes())]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let first = engine(&crashed, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    assert!(matches!(
        run(&first, &spec, json!({"answer": 1})).await,
        Err(EngineError::DeadlineExceeded)
    ));
    let settled = |task: &str, attempt| (task.to_owned(), attempt, true);
    let open = |task: &str, attempt| (task.to_owned(), attempt, false);
    assert_eq!(
        ledger.attempts(),
        vec![
            settled("agrees", 1),
            open("late", 1),
            settled("review", 1),
            open("stuck", 1)
        ]
    );

    let recovered = Arc::new(Script {
        actions: HashMap::from([("late", Behavior::Attempts(Vec::new(), json!("late")))]),
        ..Script::default()
    });
    let second = engine(&recovered, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ledger.recorded(),
    );
    let outcome = run(&second, &spec, json!({"answer": 1}))
        .await
        .expect("outcome");
    assert_eq!(recovered.calls(), vec!["action:late"]);
    assert_eq!(step(&outcome, "review").output, Some(json!("reviewed")));
    assert_eq!(step(&outcome, "review").attempts, 1);
    assert_eq!(
        requirement(&outcome, "agrees").step,
        Some(step(&outcome, "review").id.clone())
    );
    assert_eq!(
        (
            step(&outcome, "late").status,
            step(&outcome, "late").attempts
        ),
        (StepStatus::Succeeded, 2)
    );
    let stuck = step(&outcome, "stuck");
    assert_eq!(
        (stuck.status, stuck.attempts, stuck.reason.as_deref()),
        (StepStatus::Failed, 1, Some(ATTEMPTS_INTERRUPTED))
    );
    assert_eq!(
        ledger.attempts(),
        vec![
            settled("agrees", 1),
            open("late", 1),
            settled("late", 2),
            settled("review", 1),
            settled("stuck", 1)
        ]
    );
}

/// An unavailable exact definition stops the whole execution: the action is
/// not retried or settled, and the check is never judged inconclusive.
///
/// # Panics
/// Panics when an unavailable block is retried, judged, or settled.
#[tokio::test(start_paused = true)]
async fn unavailable_definition_stops_the_execution_without_judging() {
    let gone = || BlockError::Unavailable {
        reason: "agent/reviewer@1 is unavailable".to_owned(),
    };
    let stepped = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "draft", "action": code_action(json!({"x": "inputs.answer"})), "retries": 2}]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([("draft", Behavior::Attempts(vec![gone(), gone()], json!({})))]),
        ..Script::default()
    });
    let refused = run(
        &engine(&script, InMemoryTraceSource::new(), 1),
        &stepped,
        json!({"answer": "a"}),
    )
    .await;
    assert!(
        matches!(refused, Err(EngineError::DefinitionUnavailable(ref reason)) if reason.contains("agent/reviewer@1")),
        "{refused:?}"
    );
    assert_eq!(script.calls(), ["action:draft"], "it is not retried");

    let checked = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [{"id": "judged", "statement": "Judged", "check": code_check(json!({"x": "inputs.answer"}))}]
    }));
    let script = Arc::new(Script {
        checks: HashMap::from([("judged", Err(gone()))]),
        ..Script::default()
    });
    let refused = run(
        &engine(&script, InMemoryTraceSource::new(), 1),
        &checked,
        json!({"answer": "a"}),
    )
    .await;
    assert!(
        matches!(refused, Err(EngineError::DefinitionUnavailable(_))),
        "it is not judged: {refused:?}"
    );
}

/// The position of the first `entry` in `calls`.
///
/// # Panics
/// Panics when `calls` holds no `entry`.
fn at(calls: &[String], entry: &str) -> usize {
    calls
        .iter()
        .position(|call| call == entry)
        .unwrap_or_else(|| panic!("{entry} is not in {calls:?}"))
}

/// An echoing step behavior: each item waits its delay in seconds.
fn echo(delays: &[u64]) -> Behavior {
    Behavior::Echo {
        delays: delays.to_vec(),
        fail: Vec::new(),
        busy: Vec::new(),
    }
}

/// A step is released as soon as its own prerequisites complete, while an
/// unrelated step still runs. An `any_succeeded` step starts after its
/// first successful candidate; when every candidate failed or was skipped
/// it starts nothing and keeps the strongest cause; and it never waives an
/// ordinary binding.
///
/// # Panics
/// Panics when a successor waits for an unrelated step, or a step without a
/// successful candidate or with a missing binding runs.
#[tokio::test(start_paused = true)]
async fn ready_successors_do_not_wait_for_unrelated_steps() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "a", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "slow", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "fails", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "skipped", "when": {"path": "inputs.answer", "operator": "equals", "expected": 2},
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "after_a", "depends_on": ["a"], "action": code_action(json!({"x": "steps.a.output"}))},
            {"id": "any", "depends_on": {"any_succeeded": ["fails", "a", "slow"]},
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "none", "depends_on": {"any_succeeded": ["fails", "skipped"]},
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "strict", "depends_on": {"any_succeeded": ["a"]},
             "action": code_action(json!({"x": "steps.fails.output"}))}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("a", echo(&[1])),
            ("slow", echo(&[30])),
            (
                "fails",
                Behavior::Attempts(
                    vec![BlockError::Terminal {
                        reason: "broken".to_owned(),
                    }],
                    json!(null),
                ),
            ),
            ("after_a", echo(&[0])),
            ("any", echo(&[0])),
        ]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 8),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let calls = script.calls();
    assert!(
        at(&calls, "action:after_a") < at(&calls, "done:slow"),
        "{calls:?}"
    );
    assert!(
        at(&calls, "action:any") < at(&calls, "done:slow"),
        "{calls:?}"
    );
    assert!(
        at(&calls, "done:a") < at(&calls, "action:any"),
        "the failed candidate does not release `any`: {calls:?}"
    );
    assert!(
        at(&calls, "done:a") < at(&calls, "action:after_a"),
        "{calls:?}"
    );
    assert_eq!(
        step(&outcome, "after_a").output,
        Some(json!({"x": {"x": 1}}))
    );
    for unrun in ["none", "strict"] {
        assert!(
            !calls.contains(&format!("action:{unrun}")),
            "{unrun}: {calls:?}"
        );
        assert_eq!(step(&outcome, unrun).status, StepStatus::Skipped, "{unrun}");
    }
    assert_eq!(step(&outcome, "none").reason.as_deref(), Some("broken"));
}

/// An `items` fanout freezes its whole array before dispatch, keeps
/// duplicates at distinct indices, judges each item's requirements, and
/// returns the outputs in item order whatever order they finish in. An
/// empty array succeeds with `[]` and no call; a non-array or an array over
/// `max_items` fails without a call; a failed item fails the step without a
/// partial aggregate. A `count` fanout retries an item as more attempts of
/// that item, not as more items. Recovery expands the recorded items, not a
/// re-resolved array.
///
/// # Panics
/// Panics when an expansion, order, call, status, or record differs.
#[tokio::test(start_paused = true)]
async fn array_fanout_freezes_and_orders_items() {
    let fanout = |items: &str, max: u32| json!({"items": items, "max_items": max});
    let spec = verifier(json!({
        "inputs": {"doc": {"type": "json"}, "answer": {"type": "json"}},
        "steps": [
            {"id": "map", "foreach": fanout("inputs.doc.sections", 5),
             "action": code_action(json!({"s": "item", "i": "item_index"})),
             "requirements": [{"id": "per", "statement": "each item ran",
                 "check": {"kind": "assert", "path": "steps.map.output.i", "operator": "greater_than_or_equals", "expected": 0}}]},
            {"id": "empty", "foreach": fanout("inputs.doc.none", 5),
             "action": code_action(json!({"s": "item"}))},
            {"id": "wide", "foreach": fanout("inputs.doc.sections", 2),
             "action": code_action(json!({"s": "item"}))},
            {"id": "scalar", "foreach": fanout("inputs.answer", 5),
             "action": code_action(json!({"s": "item"}))},
            {"id": "partial", "foreach": fanout("inputs.doc.sections", 5),
             "action": code_action(json!({"s": "item"}))},
            {"id": "sweep", "retries": 1, "foreach": {"count": 2}, "action": code_action(json!({}))},
            {"id": "counted", "foreach": {"count": 2}, "action": code_action(json!({}))}
        ],
        "requirements": [{"id": "empty-covers", "statement": "the empty fanout covered something",
            "check": {"kind": "assert", "each": "steps.empty.output[*]", "operator": "is_not_null"}}]
    }));
    let script = || {
        Arc::new(Script {
            actions: HashMap::from([
                ("map", echo(&[3, 2, 1])),
                ("counted", echo(&[])),
                (
                    "partial",
                    Behavior::Echo {
                        delays: Vec::new(),
                        fail: vec![1],
                        busy: Vec::new(),
                    },
                ),
                (
                    "sweep",
                    Behavior::Attempts(
                        vec![BlockError::Retryable {
                            reason: "flaky".to_owned(),
                        }],
                        json!("ok"),
                    ),
                ),
            ]),
            ..Script::default()
        })
    };
    let first = script();
    let ledger = Arc::new(Ledger::default());
    let outcome = run(
        &engine(&first, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        ),
        &spec,
        json!({"doc": {"sections": ["b", "a", "a"], "none": []}, "answer": 3}),
    )
    .await
    .expect("outcome");
    let calls = first.calls();
    assert_eq!(
        step(&outcome, "map").output,
        Some(json!([{"s": "b", "i": 0}, {"s": "a", "i": 1}, {"s": "a", "i": 2}]))
    );
    assert!(
        at(&calls, "done:map[2]") < at(&calls, "done:map[0]"),
        "{calls:?}"
    );
    assert_eq!(
        outcome
            .requirements
            .iter()
            .filter(|result| result.result.id.as_str() == "per")
            .map(|result| (result.result.item_index, result.result.outcome))
            .collect::<Vec<_>>(),
        (0..3)
            .map(|item| (Some(item), RequirementOutcome::Passed))
            .collect::<Vec<_>>()
    );
    let empty = step(&outcome, "empty");
    assert_eq!(
        (empty.status, empty.output.clone()),
        (StepStatus::Succeeded, Some(json!([])))
    );
    assert_eq!(
        outcome
            .requirements
            .iter()
            .find(|result| result.result.id.as_str() == "empty-covers")
            .map(|result| result.result.outcome),
        Some(RequirementOutcome::Inconclusive),
        "an empty fanout alone passes no requirement"
    );
    assert_eq!(
        step(&outcome, "counted").output,
        Some(json!([{}, {}])),
        "count items receive no injected inputs"
    );
    assert!(
        ["action:counted[0]", "action:counted[1]"]
            .iter()
            .all(|call| calls.iter().filter(|seen| seen == call).count() == 1),
        "{calls:?}"
    );
    for (refused, reason) in [
        ("wide", "more than max_items 2"),
        ("scalar", "is not an array"),
    ] {
        let refused_step = step(&outcome, refused);
        assert_eq!(refused_step.status, StepStatus::Failed, "{refused}");
        assert!(
            refused_step
                .reason
                .as_deref()
                .is_some_and(|text| text.contains(reason)),
            "{refused_step:?}"
        );
    }
    for unrun in ["empty", "wide", "scalar"] {
        assert!(
            !calls
                .iter()
                .any(|call| call.starts_with(&format!("action:{unrun}"))),
            "{unrun}: {calls:?}"
        );
    }
    let partial = step(&outcome, "partial");
    assert_eq!(
        (partial.status, partial.output.clone()),
        (StepStatus::Failed, None)
    );
    assert!(
        partial
            .reason
            .as_deref()
            .is_some_and(|text| text.starts_with("item 1:")),
        "{partial:?}"
    );
    let items: BTreeMap<_, _> = ledger
        .recorded()
        .invocations
        .iter()
        .filter(|record| record.producer.step_id.as_str() == "partial")
        .filter_map(|record| match record.settlement.as_ref()? {
            InvocationSettlement::Action { result, .. } => {
                Some((record.producer.item_index, result.status))
            }
            InvocationSettlement::Requirement { .. } => None,
        })
        .collect();
    assert_eq!(
        items,
        BTreeMap::from([
            (Some(0), StepStatus::Succeeded),
            (Some(1), StepStatus::Failed),
            (Some(2), StepStatus::Succeeded),
        ]),
        "every item keeps its own status"
    );
    let sweep = step(&outcome, "sweep");
    assert_eq!(
        (sweep.status, sweep.output.clone(), sweep.attempts),
        (StepStatus::Succeeded, Some(json!(["ok", "ok"])), 4)
    );
    for item in ["action:sweep[0]", "action:sweep[1]"] {
        assert_eq!(
            calls.iter().filter(|call| *call == item).count(),
            2,
            "{calls:?}"
        );
    }
    assert!(!calls.iter().any(|call| call.starts_with("action:sweep[2]")));
    let frozen = ControlRecord::Items {
        step: TaskId::new("map").expect("task"),
        items: vec![json!("b"), json!("a"), json!("a")],
    };
    let recorded = ledger.recorded();
    assert!(
        recorded.controls.contains(&frozen),
        "{:?}",
        recorded.controls
    );

    let recovered = script();
    let controls_only = ExecutionState {
        controls: recorded.controls,
        ..ExecutionState::default()
    };
    let outcome = run(
        &engine(&recovered, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::new(Ledger::default()) as Arc<dyn Checkpoints>,
            &controls_only,
        ),
        &spec,
        json!({"doc": {"sections": ["z"], "none": []}, "answer": 3}),
    )
    .await
    .expect("recovered outcome");
    assert_eq!(
        step(&outcome, "map").output,
        Some(json!([{"s": "b", "i": 0}, {"s": "a", "i": 1}, {"s": "a", "i": 2}]))
    );

    let refused = script();
    let oversized = ExecutionState {
        controls: vec![ControlRecord::Items {
            step: TaskId::new("map").expect("task"),
            items: (0..6).map(|item| json!(item)).collect(),
        }],
        ..ExecutionState::default()
    };
    let outcome = run(
        &engine(&refused, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::new(Ledger::default()) as Arc<dyn Checkpoints>,
            &oversized,
        ),
        &spec,
        json!({"doc": {"sections": ["z"], "none": []}, "answer": 3}),
    )
    .await
    .expect("refused outcome");
    assert_eq!(step(&outcome, "map").status, StepStatus::Failed);
    assert!(
        !refused
            .calls()
            .iter()
            .any(|call| call.starts_with("action:map")),
        "recorded items beyond the bound dispatch nothing: {:?}",
        refused.calls()
    );
}

/// A repeat runs one iteration at a time, exposing the zero-based index
/// and the previous output (`null` first), judges each iteration's
/// requirements before `until`, and stops when `until` holds; consumers read
/// the final output. Exhausting `max_iterations` or an unevaluable `until`
/// fails the step. Composed with fanout, each item repeats independently and
/// the outputs keep item order.
///
/// # Panics
/// Panics when an iteration, order, output, or status differs.
#[tokio::test(start_paused = true)]
async fn repeat_refines_one_iteration_at_a_time() {
    let until = |path: &str, expected: Value| json!({"path": path, "operator": "greater_than_or_equals", "expected": expected});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "refine", "repeat": {"max_iterations": 4, "until": until("iteration.output.n", json!(2))},
             "action": code_action(json!({"n": "iteration.index", "prev": "iteration.previous"})),
             "requirements": [{"id": "seen", "statement": "each iteration ran",
                 "check": {"kind": "assert", "path": "steps.refine.output.n", "operator": "greater_than_or_equals", "expected": 0}},
                 {"id": "judged", "statement": "each iteration was judged",
                 "check": code_check(json!({"n": "steps.refine.output.n"}))}]},
            {"id": "exhaust", "repeat": {"max_iterations": 2, "until": until("iteration.output.n", json!(5))},
             "action": code_action(json!({"n": "iteration.index"}))},
            {"id": "broken", "repeat": {"max_iterations": 3, "until": {"path": "iteration.output.n", "operator": "greater_than_or_equals", "expected": "high"}},
             "action": code_action(json!({"n": "iteration.index"}))},
            {"id": "grid", "foreach": {"count": 2},
             "repeat": {"max_iterations": 3, "until": until("iteration.output.n", json!(1))},
             "action": code_action(json!({"n": "iteration.index", "i": "item_index"}))},
            {"id": "reader", "action": code_action(json!({"x": "steps.refine.output.n"}))}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("refine", echo(&[1])),
            ("exhaust", echo(&[])),
            ("broken", echo(&[])),
            ("grid", echo(&[1, 2])),
            ("reader", echo(&[])),
        ]),
        checks: HashMap::from([(
            "judged",
            Ok(verdict(VerificationVerdict::Passed, json!([]))),
        )]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 8),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let calls = script.calls();
    assert_eq!(
        step(&outcome, "refine").output,
        Some(json!({"n": 2, "prev": {"n": 1, "prev": {"n": 0, "prev": null}}}))
    );
    assert!(
        at(&calls, "done:refine#0") < at(&calls, "action:refine#1"),
        "{calls:?}"
    );
    assert!(
        at(&calls, "done:refine#1") < at(&calls, "action:refine#2"),
        "{calls:?}"
    );
    assert!(!calls.contains(&"action:refine#3".to_owned()), "{calls:?}");
    for iteration in 0..2 {
        assert!(
            at(&calls, &format!("check:judged#{iteration}"))
                < at(&calls, &format!("action:refine#{}", iteration + 1)),
            "an iteration's requirements settle before the next starts: {calls:?}"
        );
    }
    assert!(
        calls.contains(&"check:judged#2".to_owned()),
        "the stopping iteration's requirements settle before until stops it: {calls:?}"
    );
    assert_eq!(
        outcome
            .requirements
            .iter()
            .filter(|result| result.result.id.as_str() == "seen")
            .map(|result| result.result.iteration_index)
            .collect::<Vec<_>>(),
        vec![Some(0), Some(1), Some(2)]
    );
    assert_eq!(step(&outcome, "reader").output, Some(json!({"x": 2})));
    for (failed, reason) in [
        ("exhaust", "max_iterations 2"),
        ("broken", "cannot be evaluated"),
    ] {
        let failed_step = step(&outcome, failed);
        assert_eq!(
            (failed_step.status, failed_step.output.clone()),
            (StepStatus::Failed, None)
        );
        assert!(
            failed_step
                .reason
                .as_deref()
                .is_some_and(|text| text.contains(reason)),
            "{failed_step:?}"
        );
    }
    assert!(!calls.contains(&"action:broken#1".to_owned()), "{calls:?}");
    assert_eq!(
        step(&outcome, "grid").output,
        Some(json!([{"n": 1, "i": 0}, {"n": 1, "i": 1}]))
    );
    for item in 0..2 {
        assert!(
            at(&calls, &format!("done:grid[{item}]#0"))
                < at(&calls, &format!("action:grid[{item}]#1")),
            "{calls:?}"
        );
    }
}

/// A speculative step runs while its guard is pending; its consumers wait
/// for the disposition. A true guard admits its output whether the action
/// finishes before or after the guard, a known-false guard
/// makes no call, a guard that turns false cancels running work and
/// withholds it, and an unevaluable guard blocks it as a failure; ordinary
/// consumers of discarded or blocked output or named publications are never
/// called. Every
/// disposition decided after the step started is recorded, and a recorded
/// disposition wins over a re-evaluated guard; a crash before a decision
/// commits reruns nothing and decides it again the same way.
///
/// # Panics
/// Panics when a call, order, admission, or record differs.
#[tokio::test(start_paused = true)]
async fn speculative_steps_withhold_content_until_admitted() {
    let guard = |path: &str, expected: Value| json!({"path": path, "operator": "equals", "expected": expected});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "compare", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "extra", "speculative": true, "when": guard("steps.compare.output.x", json!(1)),
             "action": code_action(json!({"y": "inputs.answer"}))},
            {"id": "consumer", "action": code_action(json!({"e": "steps.extra.output"}))},
            {"id": "early", "speculative": true, "when": guard("inputs.answer", json!(99)),
             "action": code_action(json!({"y": "inputs.answer"}))},
            {"id": "dropped", "speculative": true, "when": guard("steps.compare.output.x", json!(2)),
             "action": reader_agent(json!({"/inputs/a.json": "inputs.answer"}))},
            {"id": "blocked", "speculative": true, "when": guard("steps.compare.output.missing", json!(1)),
             "action": reader_agent(json!({"/inputs/a.json": "inputs.answer"}))},
            {"id": "late", "speculative": true, "when": guard("steps.compare.output.x", json!(1)),
             "action": code_action(json!({"y": "inputs.answer"}))},
            {"id": "late-consumer", "action": code_action(json!({"e": "steps.late.output"}))},
            {"id": "dropped-consumer", "action": code_action(json!({"e": "steps.dropped.output"}))},
            {"id": "blocked-consumer", "action": code_action(json!({"e": "steps.blocked.output"}))},
            {"id": "dropped-named", "action": reader_agent(json!({"/inputs/r": "steps.dropped.publications.report"}))},
            {"id": "blocked-named", "action": reader_agent(json!({"/inputs/r": "steps.blocked.publications.report"}))}
        ]
    }));
    let cancelled = Arc::new(Notify::new());
    let script = || {
        Arc::new(Script {
            actions: HashMap::from([
                ("compare", echo(&[5])),
                ("extra", echo(&[1])),
                ("consumer", echo(&[])),
                ("dropped", Behavior::Hang(Arc::clone(&cancelled))),
                ("blocked", echo(&[])),
                ("late", echo(&[9])),
                ("late-consumer", echo(&[])),
                ("dropped-consumer", echo(&[])),
                ("blocked-consumer", echo(&[])),
            ]),
            ..Script::default()
        })
    };
    let first = script();
    let ledger = Arc::new(Ledger::default());
    let outcome = run(
        &engine(&first, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let calls = first.calls();
    assert!(
        at(&calls, "done:extra") < at(&calls, "done:compare"),
        "{calls:?}"
    );
    assert!(
        at(&calls, "done:compare") < at(&calls, "action:consumer"),
        "{calls:?}"
    );
    assert_eq!(
        step(&outcome, "consumer").output,
        Some(json!({"e": {"y": 1}}))
    );
    assert!(
        at(&calls, "done:compare") < at(&calls, "done:late")
            && at(&calls, "done:late") < at(&calls, "action:late-consumer"),
        "an action finishing after its true guard is admitted on completion: {calls:?}"
    );
    assert_eq!(
        step(&outcome, "late-consumer").output,
        Some(json!({"e": {"y": 1}}))
    );
    for excluded in [
        "dropped-consumer",
        "blocked-consumer",
        "dropped-named",
        "blocked-named",
    ] {
        let consumer = step(&outcome, excluded);
        assert!(
            consumer.status != StepStatus::Succeeded && consumer.output.is_none(),
            "{consumer:?}"
        );
        assert!(
            !calls.contains(&format!("action:{excluded}")),
            "an ordinary consumer never receives excluded output: {calls:?}"
        );
    }
    assert!(!calls.contains(&"action:early".to_owned()), "{calls:?}");
    assert!(calls.contains(&"action:dropped".to_owned()), "{calls:?}");
    tokio::time::timeout(Duration::from_secs(1), cancelled.notified())
        .await
        .expect("the discarded work is cancelled");
    for (id, status, attempts) in [
        ("early", StepStatus::Skipped, 0),
        ("dropped", StepStatus::Skipped, 1),
        ("blocked", StepStatus::Failed, 1),
    ] {
        let withheld = step(&outcome, id);
        assert_eq!(
            (withheld.status, withheld.output.clone(), withheld.attempts),
            (status, None, attempts),
            "{id}"
        );
    }
    let disposition = |id: &str| {
        ledger
            .recorded()
            .controls
            .iter()
            .find_map(|control| match control {
                ControlRecord::Disposition {
                    step, speculation, ..
                } if step.as_str() == id => Some(*speculation),
                _ => None,
            })
    };
    assert_eq!(disposition("extra"), Some(Speculation::Admitted));
    assert_eq!(disposition("late"), Some(Speculation::Admitted));
    assert_eq!(disposition("dropped"), Some(Speculation::Discarded));
    assert_eq!(disposition("blocked"), Some(Speculation::Blocked));
    assert_eq!(
        disposition("early"),
        Some(Speculation::Discarded),
        "a guard known at dispatch is recorded too"
    );

    let recovered = script();
    let controls_only = ExecutionState {
        controls: ledger.recorded().controls,
        ..ExecutionState::default()
    };
    let outcome = run(
        &engine(&recovered, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::new(Ledger::default()) as Arc<dyn Checkpoints>,
            &controls_only,
        ),
        &spec,
        json!({"answer": 2}),
    )
    .await
    .expect("recovered outcome");
    assert_eq!(step(&outcome, "extra").output, Some(json!({"y": 2})));
    assert_eq!(step(&outcome, "dropped").status, StepStatus::Skipped);
    assert!(!recovered.calls().contains(&"action:dropped".to_owned()));

    let resumed = script();
    let outcome = run(
        &engine(&resumed, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::new(Ledger::default()) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("resumed outcome");
    for (id, status) in [
        ("dropped", StepStatus::Skipped),
        ("blocked", StepStatus::Failed),
    ] {
        let withheld = step(&outcome, id);
        assert_eq!(
            (withheld.status, withheld.attempts),
            (status, 1),
            "{id}: a recorded disposition keeps the attempt that ran"
        );
        assert!(!resumed.calls().contains(&format!("action:{id}")), "{id}");
    }

    let undecided = script();
    let recorded = ledger.recorded();
    let before_decisions = ExecutionState {
        controls: recorded
            .controls
            .iter()
            .filter(|control| !matches!(control, ControlRecord::Disposition { .. }))
            .cloned()
            .collect(),
        ..recorded
    };
    let outcome = run(
        &engine(&undecided, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::new(Ledger::default()) as Arc<dyn Checkpoints>,
            &before_decisions,
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome recovered before its decisions");
    assert_eq!(step(&outcome, "extra").output, Some(json!({"y": 1})));
    for (id, status) in [
        ("dropped", StepStatus::Skipped),
        ("blocked", StepStatus::Failed),
    ] {
        let withheld = step(&outcome, id);
        assert_eq!(
            (withheld.status, withheld.output.clone()),
            (status, None),
            "{id}: a crash before the decision commits decides it again the same way"
        );
    }
    for id in ["compare", "extra", "dropped", "blocked"] {
        assert!(
            !undecided.calls().contains(&format!("action:{id}")),
            "{id} reran: {:?}",
            undecided.calls()
        );
    }
}

/// A speculative step whose guard is already decided when it is dispatched
/// records that decision before its contribution is visible: admitted,
/// discarded, and blocked alike, including one withheld without a call. A
/// rerun from the recorded decisions reproduces each without recording it
/// again or calling a withheld action.
///
/// # Panics
/// Panics when a known decision is not recorded, is recorded again on
/// recovery, or recovery changes an admission.
#[tokio::test(start_paused = true)]
async fn speculative_guards_known_at_dispatch_are_recorded() {
    let guard = |path: &str, expected: Value| json!({"path": path, "operator": "equals", "expected": expected});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "compare", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "admitted", "speculative": true, "depends_on": ["compare"],
             "when": guard("steps.compare.output.x", json!(1)),
             "action": code_action(json!({"y": "inputs.answer"}))},
            {"id": "discarded", "speculative": true, "depends_on": ["compare"],
             "when": guard("steps.compare.output.x", json!(2)),
             "action": code_action(json!({"y": "inputs.answer"}))},
            {"id": "blocked", "speculative": true, "depends_on": ["compare"],
             "when": guard("steps.compare.output.missing", json!(1)),
             "action": code_action(json!({"y": "inputs.answer"}))},
            {"id": "consumer", "action": code_action(json!({"e": "steps.admitted.output"}))}
        ]
    }));
    let script = || {
        Arc::new(Script {
            actions: HashMap::from([
                ("compare", echo(&[1])),
                ("admitted", echo(&[1])),
                ("consumer", echo(&[])),
            ]),
            ..Script::default()
        })
    };
    let dispositions = |ledger: &Ledger| -> Vec<(String, Speculation)> {
        ledger
            .recorded()
            .controls
            .iter()
            .filter_map(|control| match control {
                ControlRecord::Disposition {
                    step, speculation, ..
                } => Some((step.as_str().to_owned(), *speculation)),
                ControlRecord::Items { .. } => None,
            })
            .collect()
    };
    let first = script();
    let ledger = Arc::new(Ledger::default());
    let outcome = run(
        &engine(&first, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let mut recorded = dispositions(&ledger);
    recorded.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        recorded,
        vec![
            ("admitted".to_owned(), Speculation::Admitted),
            ("blocked".to_owned(), Speculation::Blocked),
            ("discarded".to_owned(), Speculation::Discarded),
        ]
    );
    assert_eq!(
        step(&outcome, "consumer").output,
        Some(json!({"e": {"y": 1}}))
    );
    for (id, status) in [
        ("discarded", StepStatus::Skipped),
        ("blocked", StepStatus::Failed),
    ] {
        let withheld = step(&outcome, id);
        assert_eq!((withheld.status, withheld.attempts), (status, 0), "{id}");
        assert!(!first.calls().contains(&format!("action:{id}")), "{id}");
    }

    let recovered = script();
    let rerun = Arc::new(Ledger::default());
    let outcome = run(
        &engine(&recovered, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::clone(&rerun) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("recovered outcome");
    assert_eq!(step(&outcome, "admitted").status, StepStatus::Succeeded);
    assert!(
        dispositions(&rerun).is_empty(),
        "a restored decision is not recorded again: {:?}",
        dispositions(&rerun)
    );
}

/// A step graph whose only cycle runs through a speculative guard and a
/// fanout's items is refused before any block runs, so every potential
/// edge is checked rather than only ordinary bindings.
///
/// # Panics
/// Panics when the cycle is not refused or a block runs.
#[tokio::test(start_paused = true)]
async fn invalid_step_controls_reject_before_dispatch() {
    let spec: VerifierSpec = serde_json::from_value(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "split", "foreach": {"items": "steps.merge.output", "max_items": 3},
             "action": code_action(json!({"s": "item"}))},
            {"id": "merge", "speculative": true,
             "when": {"path": "steps.split.output", "operator": "equals", "expected": []},
             "action": code_action(json!({"x": "inputs.answer"}))}
        ]
    }))
    .expect("Verifier");
    let refusal = spec.validate().expect_err("the cycle is refused");
    assert!(refusal.to_string().contains("steps"), "{refusal}");
    let script = Arc::new(Script::default());
    let refused = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &Arc::new(spec),
        json!({"answer": 1}),
    )
    .await;
    assert!(matches!(refused, Err(EngineError::Plan(_))), "{refused:?}");
    assert!(script.calls().is_empty());
}

/// `limits.concurrency` and `foreach.concurrency` only lower the engine's
/// bound, and fanout never multiplies it: two blocks that must run together
/// finish only when every bound reaching them admits both.
///
/// # Panics
/// Panics when a bound admits more blocks than it allows, or a wide enough
/// bound does not let them overlap.
#[tokio::test(start_paused = true)]
async fn run_and_fanout_bounds_only_lower_engine_capacity() {
    let pair = |limits: Value| {
        verifier(json!({
            "inputs": {"answer": {"type": "json"}},
            "limits": limits,
            "steps": [
                {"id": "a", "action": code_action(json!({"x": "inputs.answer"}))},
                {"id": "b", "action": code_action(json!({"x": "inputs.answer"}))}
            ]
        }))
    };
    let swept = |foreach: Value| {
        verifier(json!({
            "inputs": {"answer": {"type": "json"}},
            "steps": [{"id": "a", "foreach": foreach, "action": code_action(json!({"x": "inputs.answer"}))}]
        }))
    };
    let together = |steps: &[&'static str]| {
        let barrier = Arc::new(Barrier::new(2));
        Arc::new(Script {
            actions: steps
                .iter()
                .map(|id| (*id, Behavior::Together(Arc::clone(&barrier), json!({}))))
                .collect(),
            ..Script::default()
        })
    };
    let cases = [
        (pair(json!({"concurrency": 2})), &["a", "b"][..], 4, true),
        (pair(json!({"concurrency": 1})), &["a", "b"][..], 4, false),
        (pair(json!({"concurrency": 4})), &["a", "b"][..], 1, false),
        (swept(json!({"count": 2})), &["a"][..], 4, true),
        (
            swept(json!({"count": 2, "concurrency": 1})),
            &["a"][..],
            4,
            false,
        ),
        (
            swept(json!({"count": 2, "concurrency": 2})),
            &["a"][..],
            1,
            false,
        ),
    ];
    for (spec, steps, capacity, overlaps) in cases {
        let script = together(steps);
        let outcome = run(
            &engine(&script, InMemoryTraceSource::new(), capacity),
            &spec,
            json!({"answer": 1}),
        )
        .await;
        assert_eq!(
            outcome.is_ok(),
            overlaps,
            "{:?} with capacity {capacity}: {outcome:?}",
            spec.limits
        );
        if !overlaps {
            assert!(
                matches!(outcome, Err(EngineError::DeadlineExceeded)),
                "{outcome:?}"
            );
        }
    }
}

/// A block waiting on its own run's `limits.concurrency` holds no shared
/// engine permit: while run X's `a` holds X's only permit, X's `b` waits
/// without taking the engine's second permit, so run Y's `c` can run
/// beside `a`.
///
/// # Panics
/// Panics when either run does not finish because a waiting block held the
/// shared permit.
#[tokio::test(start_paused = true)]
async fn waiting_blocks_release_unrelated_permits() {
    let x = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "limits": {"concurrency": 1},
        "steps": [
            {"id": "a", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "b", "action": code_action(json!({"x": "inputs.answer"}))}
        ]
    }));
    let y = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "c", "action": code_action(json!({"x": "inputs.answer"}))}]
    }));
    let barrier = Arc::new(Barrier::new(2));
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("a", Behavior::Together(Arc::clone(&barrier), json!({}))),
            ("c", Behavior::Together(barrier, json!({}))),
        ]),
        ..Script::default()
    });
    let engine = engine(&script, InMemoryTraceSource::new(), 2);
    let (x, y) = tokio::join!(
        run(&engine, &x, json!({"answer": 1})),
        run(&engine, &y, json!({"answer": 1}))
    );
    assert!(x.is_ok() && y.is_ok(), "{x:?} {y:?}");
    let calls = script.calls();
    assert!(at(&calls, "action:a") < at(&calls, "action:b"), "{calls:?}");
}

/// A check waiting for capacity spends nothing: while a code check holds
/// the run's only permit, the Agent check beside it is neither recorded nor
/// called, so after an interruption the reclaimed execution still has the
/// one Agent invocation to judge it. The interrupted code check, which was
/// dispatched, stays recorded.
///
/// # Panics
/// Panics when the waiting check is recorded or called before it is
/// admitted, or the reclaimed execution cannot judge it.
#[tokio::test(start_paused = true)]
async fn waiting_checks_spend_only_after_admission() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "limits": {"concurrency": 1, "max_agent_invocations": 1},
        "requirements": [
            {"id": "slow", "statement": "slow", "check": code_check(json!({"x": "inputs.answer"}))},
            {"id": "judged", "statement": "judged", "check": answer_agent()}
        ]
    }));
    let passed = || {
        Ok(verdict(
            VerificationVerdict::Passed,
            json!([{"slot": "answer", "locator": {"json_pointer": "/text"}}]),
        ))
    };
    let stalled = Arc::new(Script {
        checks: HashMap::from([("slow", passed()), ("judged", passed())]),
        held: HashMap::from([("slow", Arc::new(Notify::new()))]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let interrupted = run(
        &engine(&stalled, InMemoryTraceSource::new(), 4).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        ),
        &spec,
        json!({"answer": {"text": "a"}}),
    )
    .await;
    assert!(
        matches!(interrupted, Err(EngineError::DeadlineExceeded)),
        "{interrupted:?}"
    );
    assert_eq!(
        stalled.calls(),
        ["check:slow"],
        "the waiting check is not called"
    );
    assert_eq!(
        ledger.attempts(),
        [("slow".to_owned(), 1, false)],
        "only the dispatched check is recorded"
    );

    let recovered = Arc::new(Script {
        checks: HashMap::from([("slow", passed()), ("judged", passed())]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&recovered, InMemoryTraceSource::new(), 4).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        ),
        &spec,
        json!({"answer": {"text": "a"}}),
    )
    .await
    .expect("outcome");
    assert_eq!(recovered.calls(), ["check:slow", "check:judged"]);
    let judged = requirement(&outcome, "judged");
    assert_eq!(judged.outcome, RequirementOutcome::Passed, "{judged:?}");
    assert_eq!(
        ledger.attempts(),
        [
            ("judged".to_owned(), 1, true),
            ("slow".to_owned(), 1, false),
            ("slow".to_owned(), 2, true)
        ],
        "the interrupted check keeps its attempt"
    );
}

/// An admitted Agent check spends its invocation once dispatched: when the
/// execution is interrupted while the check runs, the reclaimed execution
/// with one Agent invocation finds it spent and does not call the check.
///
/// # Panics
/// Panics when the interrupted check is not recorded or recovery calls it
/// again.
#[tokio::test(start_paused = true)]
async fn interrupted_agent_checks_keep_their_invocation() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "limits": {"max_agent_invocations": 1},
        "requirements": [{"id": "judged", "statement": "judged", "check": answer_agent()}]
    }));
    let passed = || {
        Ok(verdict(
            VerificationVerdict::Passed,
            json!([{"slot": "answer", "locator": {"json_pointer": "/text"}}]),
        ))
    };
    let stalled = Arc::new(Script {
        checks: HashMap::from([("judged", passed())]),
        held: HashMap::from([("judged", Arc::new(Notify::new()))]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let interrupted = run(
        &engine(&stalled, InMemoryTraceSource::new(), 4).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        ),
        &spec,
        json!({"answer": {"text": "a"}}),
    )
    .await;
    assert!(
        matches!(interrupted, Err(EngineError::DeadlineExceeded)),
        "{interrupted:?}"
    );
    assert_eq!(stalled.calls(), ["check:judged"]);
    assert_eq!(ledger.attempts(), [("judged".to_owned(), 1, false)]);

    let recovered = Arc::new(Script {
        checks: HashMap::from([("judged", passed())]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&recovered, InMemoryTraceSource::new(), 4).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        ),
        &spec,
        json!({"answer": {"text": "a"}}),
    )
    .await
    .expect("outcome");
    assert!(recovered.calls().is_empty(), "{:?}", recovered.calls());
    let judged = requirement(&outcome, "judged");
    assert_eq!(
        (judged.outcome, judged.reason.as_str()),
        (RequirementOutcome::Inconclusive, BUDGET_SPENT)
    );
}

/// A capacity refusal from one step check defers the execution only after
/// the step's other dispatched check settles: the running Agent check's
/// settlement is recorded before the refusal returns, the refused check's
/// attempt is forgotten, and the reclaimed execution calls only the refused
/// check, without spending the one Agent invocation again.
///
/// # Panics
/// Panics when the refusal returns while the sibling still runs, drops its
/// settlement, or recovery calls the settled check again.
#[tokio::test(start_paused = true)]
async fn capacity_refusal_lets_dispatched_checks_settle() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "limits": {"max_agent_invocations": 1},
        "steps": [{
            "id": "work",
            "action": code_action(json!({"x": "inputs.answer"})),
            "requirements": [
                {"id": "running", "statement": "running", "check": answer_agent()},
                {"id": "refused", "statement": "refused", "check": code_check(json!({"x": "inputs.answer"}))}
            ]
        }]
    }));
    let passed = || {
        Ok(verdict(
            VerificationVerdict::Passed,
            json!([{"slot": "answer", "locator": {"json_pointer": "/text"}}]),
        ))
    };
    let release = Arc::new(Notify::new());
    let refusing = Arc::new(Script {
        checks: HashMap::from([
            ("running", passed()),
            (
                "refused",
                Err(BlockError::Busy {
                    reason: "no worker".to_owned(),
                }),
            ),
        ]),
        held: HashMap::from([("running", Arc::clone(&release))]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let engine_under_test = engine(&refusing, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let refusal = run(&engine_under_test, &spec, json!({"answer": {"text": "a"}}));
    tokio::pin!(refusal);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), &mut refusal)
            .await
            .is_err(),
        "the refusal waits for the running check"
    );
    assert_eq!(
        refusing.calls(),
        ["action:work", "check:running", "check:refused"]
    );
    release.notify_one();
    let refused = refusal.await;
    assert!(matches!(refused, Err(EngineError::Busy(_))), "{refused:?}");
    assert_eq!(
        ledger.attempts(),
        [
            ("running".to_owned(), 1, true),
            ("work".to_owned(), 1, true)
        ],
        "the running check settles and the refused attempt is forgotten"
    );

    let recovered = Arc::new(Script {
        checks: HashMap::from([("running", passed()), ("refused", passed())]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&recovered, InMemoryTraceSource::new(), 4).with_checkpoints(
            Arc::new(Ledger::default()) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        ),
        &spec,
        json!({"answer": {"text": "a"}}),
    )
    .await
    .expect("outcome");
    assert_eq!(recovered.calls(), ["check:refused"]);
    for id in ["running", "refused"] {
        let judged = requirement(&outcome, id);
        assert_eq!(judged.outcome, RequirementOutcome::Passed, "{judged:?}");
    }
}

/// A resumed execution keeps the Agent invocations it spent before waiting:
/// with one invocation, the step run before the park spends it, and once
/// the deferred input arrives the Agent step reading it is refused for a
/// spent budget instead of called.
///
/// # Panics
/// Panics when the execution does not wait, or the resume replenishes the
/// budget and calls the second Agent step.
#[tokio::test(start_paused = true)]
async fn a_resumed_execution_keeps_its_spent_agent_budget() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}, "ci": {"type": "json", "deferred": true}},
        "limits": {"max_agent_invocations": 1},
        "steps": [
            {"id": "first", "action": answer_agent()},
            {"id": "read-ci", "action": reader_agent(json!({"/inputs/ci.json": "inputs.ci"}))}
        ]
    }));
    let ledger = Arc::new(Ledger::default());
    let parked = Arc::new(Script::default());
    let waiting = run(
        &engine(&parked, InMemoryTraceSource::new(), 4).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await;
    assert!(
        matches!(waiting, Err(EngineError::Waiting { .. })),
        "{waiting:?}"
    );
    assert_eq!(parked.calls(), ["action:first"]);

    let resumed = Arc::new(Script::default());
    let outcome = run(
        &engine(&resumed, InMemoryTraceSource::new(), 4).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        ),
        &spec,
        json!({"answer": 1, "ci": {"ok": true}}),
    )
    .await
    .expect("the resumed execution completes");
    assert!(resumed.calls().is_empty(), "{:?}", resumed.calls());
    let read = step(&outcome, "read-ci");
    assert_eq!(
        (read.status, read.reason.as_deref()),
        (StepStatus::Failed, Some(BUDGET_SPENT))
    );
}

/// An inline Agent action or check reading the `answer` input.
fn answer_agent() -> Value {
    reader_agent(json!({"/inputs/answer.json": "inputs.answer"}))
}

/// `limits.max_agent_invocations` counts every Agent action and check
/// attempt, retries included: once spent, a later Agent action fails and an
/// Agent check is inconclusive without being called, while code blocks still
/// run. An Agent check spends the budget like an action. A reclaimed
/// execution counts the attempts it already recorded, so recovery never
/// replenishes the budget.
///
/// # Panics
/// Panics when a spent budget dispatches an Agent block, a code block is
/// refused, or recovery replenishes the budget.
#[tokio::test(start_paused = true)]
async fn agent_budget_counts_retries_and_is_never_replenished() {
    let retryable = || BlockError::Retryable {
        reason: "provider unavailable".to_owned(),
    };
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "limits": {"max_agent_invocations": 3},
        "steps": [
            {"id": "first", "retries": 2, "action": answer_agent()},
            {"id": "second", "depends_on": ["first"], "action": answer_agent()},
            {"id": "plain", "depends_on": ["first"], "action": code_action(json!({"x": "inputs.answer"}))}
        ],
        "requirements": [
            {"id": "judged", "statement": "judged", "check": answer_agent()},
            {"id": "coded", "statement": "coded", "check": {"kind": "assert", "path": "steps.plain.status", "operator": "equals", "expected": "succeeded"}}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([(
            "first",
            Behavior::Attempts(vec![retryable(), retryable()], json!({})),
        )]),
        checks: HashMap::from([(
            "judged",
            Ok(verdict(VerificationVerdict::Passed, json!([]))),
        )]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let calls = script.calls();
    assert_eq!(
        calls.iter().filter(|call| *call == "action:first").count(),
        3
    );
    assert!(!calls.contains(&"action:second".to_owned()), "{calls:?}");
    assert!(!calls.contains(&"check:judged".to_owned()), "{calls:?}");
    assert!(calls.contains(&"action:plain".to_owned()), "{calls:?}");
    let second = step(&outcome, "second");
    assert_eq!(
        (second.status, second.attempts, second.reason.as_deref()),
        (StepStatus::Failed, 0, Some(BUDGET_SPENT))
    );
    let judged = requirement(&outcome, "judged");
    assert_eq!(
        (judged.outcome, judged.reason.as_str()),
        (RequirementOutcome::Inconclusive, BUDGET_SPENT)
    );
    let coded = requirement(&outcome, "coded");
    assert_eq!(coded.outcome, RequirementOutcome::Passed, "{coded:?}");

    let checked = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "limits": {"max_agent_invocations": 2},
        "steps": [
            {"id": "one", "action": answer_agent(),
             "requirements": [{"id": "reviewed", "statement": "reviewed", "check": answer_agent()}]},
            {"id": "two", "depends_on": ["one"], "action": answer_agent()}
        ]
    }));
    let script = Arc::new(Script {
        checks: HashMap::from([(
            "reviewed",
            Ok(verdict(VerificationVerdict::Passed, json!([]))),
        )]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &checked,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let calls = script.calls();
    assert!(calls.contains(&"check:reviewed".to_owned()), "{calls:?}");
    assert!(
        !calls.contains(&"action:two".to_owned()),
        "a check spends the budget: {calls:?}"
    );
    let two = step(&outcome, "two");
    assert_eq!(
        (two.status, two.attempts, two.reason.as_deref()),
        (StepStatus::Failed, 0, Some(BUDGET_SPENT))
    );

    let resumable = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "limits": {"max_agent_invocations": 2},
        "steps": [{"id": "first", "retries": 3, "action": answer_agent()}]
    }));
    let hung = Arc::new(Notify::new());
    let crashed = Arc::new(Script {
        actions: HashMap::from([("first", Behavior::Hang(hung))]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let interrupted = engine(&crashed, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    assert!(matches!(
        run(&interrupted, &resumable, json!({"answer": 1})).await,
        Err(EngineError::DeadlineExceeded)
    ));
    let recovered = Arc::new(Script {
        actions: HashMap::from([("first", Behavior::Attempts(vec![retryable()], json!({})))]),
        ..Script::default()
    });
    let resumed = engine(&recovered, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ledger.recorded(),
    );
    let outcome = run(&resumed, &resumable, json!({"answer": 1}))
        .await
        .expect("outcome");
    assert_eq!(recovered.calls(), ["action:first"]);
    let first = step(&outcome, "first");
    assert_eq!(
        (first.status, first.attempts, first.reason.as_deref()),
        (StepStatus::Failed, 2, Some(BUDGET_SPENT))
    );
}

/// A `when` that reads missing data, cannot compare, or finds a value of
/// another JSON type than it expects fails its step without a call rather
/// than skipping it as false, and a speculative
/// step whose true guard admits a failed action stays visible as failed and
/// fails, not skips, its consumer.
///
/// # Panics
/// Panics when an unevaluable condition skips or runs its step, or an
/// admitted failure is hidden.
#[tokio::test(start_paused = true)]
async fn condition_errors_and_admitted_failures_stay_failures() {
    let when = |path: &str, operator: &str, expected: Value| json!({"path": path, "operator": operator, "expected": expected});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "compare", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "missing", "when": when("steps.compare.output.absent", "equals", json!(1)),
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "mistyped", "when": when("steps.compare.output.x", "greater_than", json!("high")),
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "unlike", "when": when("steps.compare.output.x", "equals", json!(true)),
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "extra", "speculative": true, "when": when("steps.compare.output.x", "equals", json!(1)),
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "consumer", "action": code_action(json!({"e": "steps.extra.output"}))}
        ]
    }));
    let ledger = Arc::new(Ledger::default());
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("compare", echo(&[1])),
            (
                "extra",
                Behavior::Attempts(
                    vec![BlockError::Terminal {
                        reason: "the extra review broke".to_owned(),
                    }],
                    json!(null),
                ),
            ),
        ]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let calls = script.calls();
    for refused in ["missing", "mistyped", "unlike"] {
        assert_eq!(
            step(&outcome, refused).status,
            StepStatus::Failed,
            "{refused}"
        );
        assert!(
            !calls.contains(&format!("action:{refused}")),
            "{refused}: {calls:?}"
        );
    }
    let extra = step(&outcome, "extra");
    assert_eq!(
        (extra.status, extra.reason.as_deref()),
        (StepStatus::Failed, Some("the extra review broke"))
    );
    assert!(
        ledger.recorded().controls.iter().any(|control| matches!(
            control,
            ControlRecord::Disposition { step, speculation: Speculation::Admitted, .. }
                if step.as_str() == "extra"
        )),
        "{:?}",
        ledger.recorded().controls
    );
    assert_ne!(step(&outcome, "consumer").status, StepStatus::Succeeded);
    assert!(!calls.contains(&"action:consumer".to_owned()), "{calls:?}");
}

/// A step reading a deferred slot whose evidence has not arrived waits with
/// its dependents and the whole-Verifier requirements, while an independent
/// step runs and settles; once nothing else can run, the engine reports the
/// slot it waits for. Run again with the evidence, it restores the settled
/// step without calling it again and judges the rest.
///
/// # Panics
/// Panics when a waiting block runs, the independent step does not, the
/// waiting slots differ, or the resumed run replays a settled block.
#[tokio::test(start_paused = true)]
async fn deferred_inputs_hold_only_their_consumers_until_supplied() {
    let assert = |id: &str, path: &str| json!({"id": id, "statement": id, "check": {"kind": "assert", "path": path, "operator": "is_not_null"}});
    let spec = verifier(json!({
        "inputs": {
            "answer": {"type": "json"},
            "ci": {"type": "json", "deferred": true},
            "later": {"type": "json", "deferred": true}
        },
        "steps": [
            {"id": "independent", "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [assert("independent-ran", "steps.independent.output")]},
            {"id": "read-ci", "action": code_action(json!({"ci": "inputs.ci"}))},
            {"id": "after-ci", "action": code_action(json!({"r": "steps.read-ci.output"}))}
        ],
        "requirements": [assert("ci-read", "steps.after-ci.output"), assert("later", "inputs.later")]
    }));
    let ledger = Arc::new(Ledger::default());
    let parked = Arc::new(Script::default());
    let first = engine(&parked, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let waiting = run(&first, &spec, json!({"answer": 1})).await;
    let Err(EngineError::Waiting { inputs: slots, .. }) = waiting else {
        panic!("the execution waits: {waiting:?}");
    };
    assert_eq!(
        slots,
        BTreeSet::from([
            SlotName::new("ci").expect("slot"),
            SlotName::new("later").expect("slot")
        ])
    );
    assert_eq!(parked.calls(), vec!["action:independent"]);

    let resumed = Arc::new(Script::default());
    let second = engine(&resumed, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ledger.recorded(),
    );
    let outcome = run(
        &second,
        &spec,
        json!({"answer": 1, "ci": {"ok": true}, "later": 2}),
    )
    .await
    .expect("the supplied execution completes");
    assert_eq!(resumed.calls(), vec!["action:read-ci", "action:after-ci"]);
    assert_eq!(step(&outcome, "independent").attempts, 1);
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("independent-ran", RequirementOutcome::Passed),
            ("ci-read", RequirementOutcome::Passed),
            ("later", RequirementOutcome::Passed),
        ])
    );
}

/// Before anything is dispatched, the engine reports exactly the tasks that
/// read a missing deferred input directly, each with its own missing slots
/// in task order: a step through its action or an attached requirement, a
/// step still behind an unfinished dependency, and a whole-Verifier
/// requirement. A task only downstream of a waiting one, and an unused
/// deferred slot, report nothing, and no waiting task is invoked.
///
/// # Panics
/// Panics when the reported snapshot differs, is reported more than once,
/// or a waiting task records an invocation.
#[tokio::test(start_paused = true)]
async fn input_waits_report_only_direct_consumers_before_dispatch() {
    let assert = |id: &str, path: &str| json!({"id": id, "statement": id, "check": {"kind": "assert", "path": path, "operator": "is_not_null"}});
    let spec = verifier(json!({
        "inputs": {
            "answer": {"type": "json"},
            "ci": {"type": "json", "deferred": true},
            "later": {"type": "json", "deferred": true},
            "unused": {"type": "json", "deferred": true}
        },
        "steps": [
            {"id": "independent", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "read-ci", "action": code_action(json!({"ci": "inputs.ci", "later": "inputs.later"}))},
            {"id": "checked", "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [assert("ci-green", "inputs.ci")]},
            {"id": "behind", "depends_on": ["independent"], "action": code_action(json!({"ci": "inputs.ci"}))},
            {"id": "after-ci", "action": code_action(json!({"r": "steps.read-ci.output"}))}
        ],
        "requirements": [assert("green", "inputs.ci"), assert("done", "steps.after-ci.output")]
    }));
    let ledger = Arc::new(Ledger::default());
    let script = Arc::new(Script::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let waiting = run(&engine, &spec, json!({"answer": 1})).await;
    assert!(
        matches!(waiting, Err(EngineError::Waiting { .. })),
        "{waiting:?}"
    );
    let wait = |task: &str, slots: &[&str]| InputWait {
        task_id: TaskId::new(task).expect("task id"),
        slots: slots
            .iter()
            .map(|slot| SlotName::new(*slot).expect("slot"))
            .collect(),
    };
    assert_eq!(
        *ledger.waits.lock().expect("ledger"),
        vec![vec![
            wait("behind", &["ci"]),
            wait("checked", &["ci"]),
            wait("green", &["ci"]),
            wait("read-ci", &["ci", "later"]),
        ]]
    );
    assert_eq!(ledger.attempts(), vec![("independent".to_owned(), 1, true)]);
}

/// A reached approval is recorded at once, while an independent step is
/// still running, so it can be decided before the execution parks.
///
/// # Panics
/// Panics when the hanging step finishes, or the occurrence is not
/// recorded while it runs.
#[tokio::test(start_paused = true)]
async fn a_reached_approval_is_recorded_while_independent_work_runs() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "independent", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "sign-off", "action": {"kind": "approval", "message": "Approve the release."}}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([("independent", Behavior::Hang(Arc::new(Notify::new())))]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let recorded = async {
        while ledger.reached.lock().expect("ledger").is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::select! {
        outcome = run(&engine, &spec, json!({"answer": 1})) => {
            panic!("the hanging step never lets the run end: {outcome:?}");
        }
        () = recorded => {}
        () = tokio::time::sleep(Duration::from_secs(60)) => {
            panic!("the reached approval was not recorded while the step ran");
        }
    }
    assert_eq!(
        *ledger.reached.lock().expect("ledger"),
        vec![ApprovalOccurrence {
            step: TaskId::new("sign-off").expect("task id"),
            item: None,
            iteration: None,
            message: "Approve the release.".to_owned(),
        }]
    );
    assert_eq!(script.calls(), vec!["action:independent"]);
}

/// An approval occurrence without a decision holds only its step and that
/// step's dependents: an independent step runs, and once nothing else can
/// run the engine reports each undecided occurrence, one per fanout item.
/// Run again with decisions, the settled step is restored, each decided
/// occurrence outputs its receipt, a rejection is data rather than a
/// failure, and the standard `status equals approved` requirement passes
/// only the approved occurrence. A third run restores every decision.
///
/// # Panics
/// Panics when a waiting block runs, the occurrences differ, a settled
/// block replays, or a requirement judges the wrong decision.
#[tokio::test(start_paused = true)]
async fn approvals_hold_only_their_dependents_until_decided() {
    let approved = |id: &str, path: &str| json!({"id": id, "statement": id, "check": {"kind": "assert", "path": path, "operator": "equals", "expected": "approved"}});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "independent", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "sign-off", "action": {"kind": "approval", "message": "Approve the release."}},
            {"id": "per-region", "foreach": {"count": 2},
             "action": {"kind": "approval", "message": "Approve this region."}},
            {"id": "after", "action": code_action(json!({"r": "steps.sign-off.output"}))}
        ],
        "requirements": [
            approved("signed", "steps.sign-off.output.status"),
            approved("first-region", "steps.per-region.output[0].status"),
            approved("second-region", "steps.per-region.output[1].status")
        ]
    }));
    let ledger = Arc::new(Ledger::default());
    let parked = Arc::new(Script::default());
    let first = engine(&parked, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let waiting = run(&first, &spec, json!({"answer": 1})).await;
    let Err(EngineError::Waiting { inputs, approvals }) = waiting else {
        panic!("the execution waits: {waiting:?}");
    };
    assert!(inputs.is_empty());
    let occurrence = |step: &str, item: Option<u32>, message: &str| ApprovalOccurrence {
        step: TaskId::new(step).expect("task id"),
        item,
        iteration: None,
        message: message.to_owned(),
    };
    assert_eq!(
        approvals.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([
            occurrence("sign-off", None, "Approve the release."),
            occurrence("per-region", Some(0), "Approve this region."),
            occurrence("per-region", Some(1), "Approve this region."),
        ])
    );
    assert_eq!(parked.calls(), vec!["action:independent"]);

    let receipt = |status: ApprovalStatus| ApprovalReceipt {
        approval_id: wyrd_spec::ids::ApprovalId::new_v7(),
        status,
        actor_id: Some(wyrd_spec::auth::PrincipalId::new(uuid::Uuid::now_v7())),
        decided_at: Some(chrono::Utc::now()),
        reason: None,
    };
    let key = |step: &str, item: Option<u32>| (TaskId::new(step).expect("task id"), item, None);
    let decisions = Decisions::from([
        (key("sign-off", None), receipt(ApprovalStatus::Approved)),
        (
            key("per-region", Some(0)),
            receipt(ApprovalStatus::Approved),
        ),
        (
            key("per-region", Some(1)),
            receipt(ApprovalStatus::Rejected),
        ),
    ]);
    let resumed = Arc::new(Script::default());
    let second = engine(&resumed, InMemoryTraceSource::new(), 4)
        .with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        )
        .with_approvals(decisions);
    let outcome = run(&second, &spec, json!({"answer": 1}))
        .await
        .expect("the decided execution completes");
    assert_eq!(resumed.calls(), vec!["action:after"]);
    assert_eq!(step(&outcome, "independent").attempts, 1);
    assert_eq!(step(&outcome, "per-region").status, StepStatus::Succeeded);
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("signed", RequirementOutcome::Passed),
            ("first-region", RequirementOutcome::Passed),
            ("second-region", RequirementOutcome::Failed),
        ])
    );

    let replayed = Arc::new(Script::default());
    let third = engine(&replayed, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ledger.recorded(),
    );
    let again = run(&third, &spec, json!({"answer": 1}))
        .await
        .expect("a recovered run restores every decision");
    assert!(replayed.calls().is_empty(), "{:?}", replayed.calls());
    assert_eq!(outcomes(&again), outcomes(&outcome));
}

/// A step's memory moves into the completed report. Dropping a waiting
/// execution or refusing its checkpoint copy releases the original.
///
/// # Panics
/// Panics if a live value loses its charge, refusal is misclassified, or
/// any completion path leaves bytes behind.
#[tokio::test(start_paused = true)]
async fn action_memory_survives_settlement_and_returns_on_cancellation_or_refusal() {
    let ledger = wyrd_runtime::resources::ByteLedger::new(128);
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("a", Behavior::Charged(ledger.clone())),
            ("b", Behavior::Hang(Arc::new(Notify::new()))),
        ]),
        ..Script::default()
    });
    let first = json!({"id":"a","action":code_action(json!({"x":"inputs.answer"}))});
    let mut definition = json!({
        "inputs":{"answer":{"type":"json"}},
        "steps":[first],
        "requirements":[{"id":"ok","statement":"Present","check":{"kind":"assert","path":"steps.a.output","operator":"is_not_null"}}]
    });
    let spec = verifier(definition.clone());
    let engine = engine(&script, InMemoryTraceSource::new(), 1);
    let inputs = json!({"answer":1});
    let report = run(&engine, &spec, inputs.clone())
        .await
        .expect("completed");
    assert_eq!(step(&report, "a").output, Some(json!("x".repeat(128))));
    assert_eq!(ledger.used(), 128);
    drop(report);
    assert_eq!(ledger.used(), 0);

    definition["steps"]
        .as_array_mut()
        .expect("steps")
        .push(json!({
            "id":"b","action":code_action(json!({"x":"steps.a.output"}))
        }));
    let waiting = verifier(definition);
    assert!(matches!(
        run(&engine, &waiting, inputs.clone()).await,
        Err(EngineError::DeadlineExceeded)
    ));
    assert_eq!(ledger.used(), 0);

    let checkpoints = Arc::new(Ledger::default());
    let checkpointed = engine.with_checkpoints(
        Arc::clone(&checkpoints) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    assert!(matches!(
        run(&checkpointed, &spec, inputs).await,
        Err(EngineError::Busy(_))
    ));
    assert_eq!(ledger.used(), 0);
    assert!(
        checkpoints.attempts().is_empty(),
        "busy leaves the attempt available"
    );
}

/// The fanout array takes over both members' buffers. At peak, each
/// individual root and its destination slot must fit at the same time.
///
/// # Panics
/// Panics if the aggregate overcommits, duplicates, or loses the charges.
#[tokio::test]
async fn fanout_transfers_member_charges_and_admits_array_slots() {
    let spec = verifier(json!({
        "inputs":{"answer":{"type":"json"}},
        "steps":[{"id":"a", "foreach":{"items":"inputs.answer", "max_items":2},
            "action":code_action(json!({"x":"item"}))}],
        "requirements":[{"id":"ok","statement":"Present","check":{"kind":"assert","path":"steps.a.output","operator":"is_not_null"}}]
    }));
    let slot = size_of::<Value>() as u64;
    let ledger = wyrd_runtime::resources::ByteLedger::new(256 + 3 * slot);
    let script = Arc::new(Script {
        actions: HashMap::from([("a", Behavior::Charged(ledger.clone()))]),
        ..Script::default()
    });
    let engine = engine(&script, InMemoryTraceSource::new(), 1);
    let inputs = json!({"answer":[1,2]});
    let pressure = ledger.try_charge(1).expect("pressure");
    assert!(matches!(
        run(&engine, &spec, inputs.clone()).await,
        Err(EngineError::Busy(_))
    ));
    assert_eq!(ledger.used(), 1);
    drop(pressure);
    let report = run(&engine, &spec, inputs).await.expect("the peak fits");
    assert_eq!(
        step(&report, "a").output,
        Some(json!(["x".repeat(128), "x".repeat(128)]))
    );
    assert_eq!(ledger.used(), 256 + slot);
    drop(report);
    assert_eq!(ledger.used(), 0);
}
