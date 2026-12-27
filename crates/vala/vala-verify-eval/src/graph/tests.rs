//! IO-free engine behavior over scripted executors and in-memory evidence.
//!
//! Time is paused, so a block that waits forever makes its timeout or the
//! execution deadline fire at once instead of sleeping; overlap is proven
//! with barriers that only open when blocks really run together.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::TimeZone as _;
use serde_json::{Value, json};
use tokio::sync::{Barrier, Notify};
use tokio::time::Instant;
use wyrd_spec::card::verifier::pull_request::PULL_REQUEST_SOURCE;
use wyrd_spec::card::verifier::{Action, Check, Decide, InputSlot, VerifierSpec};
use wyrd_spec::ids::SlotName;
use wyrd_spec::vala::ids::{SpanId, TraceId};
use wyrd_spec::vala::trace::{InstrumentationScope, Resource, SpanKind, SpanRecord, SpanStatus};
use wyrd_spec::verification::execution::{
    ApprovalReceipt, ApprovalStatus, Citation, ExecutedOutcome, ExecutedRequirement,
    InputDeclaration, InputWait, InvocationSettlement, Locator, Producer, ProducerInvocation,
    PublicationCollection, RequirementDetail, RequirementOutcome, RequirementResult, Speculation,
    StepResult, StepStatus, Verdict,
};
use wyrd_spec::verification::state::{
    ApprovalOccurrence, ControlRecord, ExecutionState, InvocationRecord,
};
use wyrd_spec::verification::{ContextCapture, PublicationName, TaskId, VerificationVerdict};

use super::attempts::{ATTEMPTS_INTERRUPTED, BUDGET_SPENT};
use super::binding::json;
use super::*;
use crate::*;

mod attempts;
mod checkpoints;
mod citations;
mod fanout;
mod host_work;
mod inputs;
mod readiness;
mod speculation;
mod traces;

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
                call.tool_calls.defer(Box::pin(async move {
                    work.release.notified().await;
                    work.settled
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }));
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
) -> VerificationGraph {
    VerificationGraph::new(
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
async fn run<C: Checkpoints + Clone>(
    engine: &VerificationGraph<C>,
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
        .clone()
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

/// An in-memory invocation record keyed by task and attempt, which every
/// clone shares.
#[derive(Clone, Default)]
struct Ledger {
    /// Whether every new attempt's record is refused.
    refuses: bool,
    /// Every recorded attempt and its settlement, once it has one.
    attempts: Arc<Mutex<BTreeMap<Producer, Option<InvocationSettlement>>>>,
    /// Every forgotten refused attempt and the tool requests it recorded.
    released: Arc<Mutex<Vec<(Producer, u32)>>>,
    /// The latest tool spend each unsettled attempt reported.
    spends: Arc<Mutex<BTreeMap<Producer, u32>>>,
    /// Every recorded scheduling decision, in order.
    controls: Arc<Mutex<Vec<ControlRecord>>>,
    /// Every reached approval occurrence, in order.
    reached: Arc<Mutex<Vec<ApprovalOccurrence>>>,
    /// Every input-wait snapshot reported, in order.
    waits: Arc<Mutex<Vec<Vec<InputWait>>>>,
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

impl Checkpoints for Ledger {
    const LIMITED: bool = false;

    type Room = ();

    /// Have room for everything.
    ///
    /// # Errors
    /// Never returns an error.
    fn admit(&self, _growth: Growth<'_>) -> impl Future<Output = Result<(), EngineError>> + Send {
        std::future::ready(Ok(()))
    }

    /// Record the attempt unsettled.
    ///
    /// # Errors
    /// Returns a reason when the ledger refuses attempts.
    ///
    /// # Panics
    /// Panics when another call panicked while holding the lock.
    fn begin(&self, producer: &Producer) -> Result<(), String> {
        if self.refuses {
            return Err("lease lost".to_owned());
        }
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
    fn forget(&self, producer: &Producer, tool_calls_spent: u32) -> Result<(), String> {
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
    fn settle(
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
    fn control(&self, control: &ControlRecord) -> Result<(), String> {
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
    fn reached(&self, occurrence: &ApprovalOccurrence) -> Result<(), String> {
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

/// An echoing step behavior: each item waits its delay in seconds.
fn echo(delays: &[u64]) -> Behavior {
    Behavior::Echo {
        delays: delays.to_vec(),
        fail: Vec::new(),
        busy: Vec::new(),
    }
}

/// An inline Agent action or check reading the `answer` input.
fn answer_agent() -> Value {
    reader_agent(json!({"/inputs/answer.json": "inputs.answer"}))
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
