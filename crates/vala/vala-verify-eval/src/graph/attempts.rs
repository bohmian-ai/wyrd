//! Attempts of one block: retries, timeouts, capacity, budgets and timing.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use serde_json::Value;
use tokio::time::{Instant, timeout_at};
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::card::verifier::{Action, Check, Step};
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::Producer;
use wyrd_spec::verification::execution::{
    InvocationSettlement, ProducerInvocation, Speculation, StepResult, StepStatus, ToolCallRecord,
};

use super::binding::{Bindings, pull_request_source};
use super::progress::{instance_key, producer};
use super::scope::{Missing, Settled, StepDone, attempt_records};
use super::{Instance, VerificationGraph};
use crate::block::{ActionOutput, BlockCall, EffectBound, Position, Retained};
use crate::calls::ToolCallsOwner;
use crate::checkpoints::{Checkpoints, Growth};
use crate::error::{BlockError, EngineError};

/// Step or requirement reason when the run's `max_agent_invocations` budget
/// is spent.
pub(super) const BUDGET_SPENT: &str = "the Verifier's max_agent_invocations budget is spent";

/// Step reason when interrupted attempts already spent every retry.
pub(super) const ATTEMPTS_INTERRUPTED: &str = "the step's attempts were spent by interrupted calls";

/// Histogram of every action attempt and check the engine runs, seconds,
/// labelled `block` (`action` or `check`), `kind` (the block kind), and
/// `outcome` (`ok`, or `error` when the block failed rather than judged).
/// It times the block itself, after its concurrency permit; the host
/// registers its buckets.
pub const BLOCK_DURATION_SECONDS: &str = "wyrd_verification_block_duration_seconds";

/// The intervals one execution's actions and checks ran, shared by every
/// block of that execution.
///
/// This is the Verifier's own execution time: the host subtracts its union
/// from the whole execution to get the runtime's overhead. The engine
/// records into it; the host reads it once the execution settles. Cloning
/// shares the same record.
#[derive(Debug, Clone, Default)]
pub struct BlockClock {
    /// `[start, end)` of every finished block, in completion order.
    intervals: Arc<std::sync::Mutex<Vec<(std::time::Instant, std::time::Instant)>>>,
}

impl BlockClock {
    /// Every finished block's `[start, end)`, in completion order; blocks
    /// may overlap when they ran concurrently.
    #[must_use]
    pub fn intervals(&self) -> Vec<(std::time::Instant, std::time::Instant)> {
        self.lock().clone()
    }

    /// Record one finished block.
    fn record(&self, start: std::time::Instant, end: std::time::Instant) {
        self.lock().push((start, end));
    }

    /// Lock the record, recovering it from a poisoned lock: no code path
    /// panics while holding it, and timing must never fail an execution.
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(std::time::Instant, std::time::Instant)>> {
        self.intervals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Times one action attempt or check into [`BLOCK_DURATION_SECONDS`] and the
/// execution's [`BlockClock`].
///
/// Every label is a static string, so recording allocates nothing; a timer
/// dropped without [`BlockTimer::finish`], by cancellation, records nothing.
pub(super) struct BlockTimer<'a> {
    /// The execution's record of block time.
    clock: &'a BlockClock,
    /// `action` or `check`.
    block: &'static str,
    /// The block kind, such as `assert` or `agent`.
    kind: &'static str,
    /// When the block started.
    started: std::time::Instant,
}

impl<'a> BlockTimer<'a> {
    /// Start timing one `block` of `kind` into `clock`.
    pub(super) fn start(clock: &'a BlockClock, block: &'static str, kind: &'static str) -> Self {
        Self {
            clock,
            block,
            kind,
            started: std::time::Instant::now(),
        }
    }

    /// Record the block's interval on the clock and its elapsed time under
    /// `ok` (`outcome="ok"`) or a failure (`outcome="error"`).
    pub(super) fn finish(self, ok: bool) {
        let ended = std::time::Instant::now();
        self.clock.record(self.started, ended);
        metrics::histogram!(
            BLOCK_DURATION_SECONDS,
            "block" => self.block,
            "kind" => self.kind,
            "outcome" => if ok { "ok" } else { "error" }
        )
        .record((ended - self.started).as_secs_f64());
    }
}

/// The `kind` label of an action.
const fn action_kind(action: &Action) -> &'static str {
    match action {
        Action::Extract { .. } => "extract",
        Action::Agent(_) => "agent",
        Action::Code(_) => "code",
        Action::Approval { .. } => "approval",
    }
}

/// The `kind` label of a check.
pub(super) const fn check_kind(check: &Check) -> &'static str {
    match check {
        Check::Assert { .. } => "assert",
        Check::Trace(_) => "trace",
        Check::Agent(_) => "agent",
        Check::Code(_) => "code",
        Check::Drift(_) => "drift",
    }
}

/// One run's highest begun attempt per step and instance.
pub(super) type Begun = Arc<std::sync::Mutex<HashMap<(TaskId, Instance), u32>>>;

/// One run's Agent invocation budget: every Agent action or check attempt,
/// recorded ones included, spends one of `limit`; nothing replenishes it.
pub(super) struct Budget {
    /// `limits.max_agent_invocations`.
    limit: u32,
    /// Attempts spent so far.
    spent: AtomicU32,
}

impl Budget {
    /// A budget of `limit` invocations, `spent` of them already spent by
    /// earlier runs of this execution.
    pub(super) const fn new(limit: u32, spent: u32) -> Self {
        Self {
            limit,
            spent: AtomicU32::new(spent),
        }
    }

    /// Spend one invocation, or return `false` when none remains.
    fn spend(&self) -> bool {
        self.spent
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |spent| {
                (spent < self.limit).then_some(spent + 1)
            })
            .is_ok()
    }
}

/// The original slots a settled invocation's output derives from.
pub(super) fn sources(state: &Settled) -> BTreeSet<SlotName> {
    match state {
        Settled::Succeeded { sources, .. } => sources.clone(),
        Settled::NoOutput { .. } => BTreeSet::new(),
    }
}

/// Copy a settled invocation for the checkpoint that outlives the step.
///
/// # Errors
/// Returns busy before copying a charged output beyond the process budget.
pub(super) fn reported(done: &StepDone) -> Result<Retained<StepResult>, EngineError> {
    let mut result = done.result.clone();
    let mut memory = None;
    if let Settled::Succeeded { output, .. } = &done.state {
        let copy = output.duplicate()?;
        result.output = Some(copy.value);
        memory = copy.memory;
    }
    Ok(Retained {
        value: result,
        memory,
    })
}

/// The settled invocation `instance` of a step from its reported `result`,
/// whose output moves into the shared state that bindings select from.
pub(super) fn own(
    mut result: StepResult,
    sources: BTreeSet<SlotName>,
    instance: Instance,
    memory: Option<ByteCharge>,
) -> StepDone {
    let state = match (result.status, result.output.take()) {
        (StepStatus::Succeeded, Some(output)) => Settled::Succeeded {
            output: Arc::new(Retained {
                value: output,
                memory,
            }),
            sources,
        },
        (status, _) => Settled::NoOutput {
            status,
            gap: Missing::failed(result.reason.clone().unwrap_or_default()),
        },
    };
    let invocations = attempt_records(
        instance.0,
        instance.1,
        result.attempts,
        result.status,
        result.reason.as_deref(),
    )
    .collect();
    let member = matches!(state, Settled::Succeeded { .. })
        .then(|| producer(&result.id, instance, result.attempts));
    StepDone {
        result,
        state,
        requirements: Vec::new(),
        invocations,
        member,
        speculation: Speculation::None,
    }
}

/// A step that did not run, skipped with `gap` and no requirement
/// judgments yet.
pub(super) fn unrun(step: &Step, gap: Missing, speculation: Speculation) -> StepDone {
    StepDone {
        result: StepResult {
            id: step.id.clone(),
            status: StepStatus::Skipped,
            output: None,
            attempts: 0,
            duration_ms: 0,
            reason: Some(gap.reason.clone()),
            provenance: None,
            tool_calls: Vec::new(),
        },
        state: Settled::NoOutput {
            status: StepStatus::Skipped,
            gap,
        },
        requirements: Vec::new(),
        invocations: Vec::new(),
        member: None,
        speculation,
    }
}

/// The final attempt of one step action.
pub(super) struct Attempted {
    /// Attempts made, retries included.
    pub(super) attempts: u32,
    /// Wall time across every attempt.
    duration: Duration,
    /// The output, or the final failure reason.
    result: Result<ActionOutput, String>,
    /// Every attempt's tool calls in start order.
    tool_calls: Vec<ToolCallRecord>,
}

impl Attempted {
    /// The settled invocation `instance` of `step`.
    pub(super) fn settle(
        self,
        step: &Step,
        sources: BTreeSet<SlotName>,
        instance: Instance,
    ) -> StepDone {
        let duration_ms = u64::try_from(self.duration.as_millis()).unwrap_or(u64::MAX);
        let mut memory = None;
        let result = match self.result {
            Ok(output) => {
                memory = output.output.memory;
                StepResult {
                    id: step.id.clone(),
                    status: StepStatus::Succeeded,
                    output: Some(output.output.value),
                    attempts: self.attempts,
                    duration_ms,
                    reason: None,
                    provenance: output.provenance,
                    tool_calls: self.tool_calls,
                }
            }
            Err(reason) => StepResult {
                id: step.id.clone(),
                status: StepStatus::Failed,
                output: None,
                attempts: self.attempts,
                duration_ms,
                reason: Some(reason),
                provenance: None,
                tool_calls: self.tool_calls,
            },
        };
        own(result, sources, instance, memory)
    }
}

/// The bounded cause a block error carries.
pub(super) fn reason(error: &BlockError) -> String {
    match error {
        BlockError::Retryable { reason }
        | BlockError::Terminal { reason }
        | BlockError::Busy { reason }
        | BlockError::Unavailable { reason } => reason.clone(),
    }
}

impl<C: Checkpoints> VerificationGraph<C> {
    /// The accepted decision of approval `step`'s `instance` as the step's
    /// output: its receipt.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] when the occurrence has no accepted
    /// decision or its receipt does not serialize; the caller only asks for
    /// a decided occurrence.
    fn decided(&self, step: &TaskId, instance: Instance) -> Result<ActionOutput, BlockError> {
        let receipt = self
            .decisions
            .get(&(step.clone(), instance.0, instance.1))
            .ok_or_else(|| BlockError::Terminal {
                reason: "the approval has no accepted decision".to_owned(),
            })?;
        let output = serde_json::to_value(receipt).map_err(|error| BlockError::Terminal {
            reason: format!("the approval receipt cannot be read: {error}"),
        })?;
        Ok(ActionOutput {
            output: output.into(),
            provenance: None,
        })
    }

    /// Spend one Agent invocation of the run's budget, or return `false` when
    /// it is spent; always `true` without a budget.
    pub(super) fn spend(&self) -> bool {
        self.budget.as_ref().is_none_or(|budget| budget.spend())
    }

    /// Wait for capacity for one block: the run's own bound first, then the
    /// engine's, so a block waiting on its run holds no shared permit.
    pub(super) async fn admit(
        &self,
    ) -> (
        Option<tokio::sync::OwnedSemaphorePermit>,
        Option<tokio::sync::SemaphorePermit<'_>>,
    ) {
        let run = match &self.run_permits {
            Some(permits) => Arc::clone(permits).acquire_owned().await.ok(),
            None => None,
        };
        (run, self.permits.acquire().await.ok())
    }

    /// Lock the current run's begun attempts, recovering them from a
    /// poisoned lock: no code path panics while holding it.
    fn begun_attempts(&self) -> std::sync::MutexGuard<'_, HashMap<(TaskId, Instance), u32>> {
        self.begun
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Every attempt of `step` that began, in this run or an earlier run
    /// of this execution, ordered by item, iteration, then attempt, for a
    /// contribution withheld before it settled in this run. A restored
    /// settlement reports its own records; every other instance's last
    /// attempt ends as `status` for `reason`. Nothing begun is an empty
    /// list.
    pub(super) fn attempted(
        &self,
        step: &TaskId,
        status: StepStatus,
        reason: &str,
    ) -> Vec<ProducerInvocation> {
        let mut instances: BTreeMap<Instance, u32> = BTreeMap::new();
        let recorded = self
            .checkpoints
            .iter()
            .flat_map(|checkpointed| &checkpointed.attempts)
            .map(|(key, attempts)| (key.clone(), *attempts));
        let begun: Vec<_> = self
            .begun_attempts()
            .iter()
            .map(|(key, attempts)| (key.clone(), *attempts))
            .collect();
        for ((task, instance), attempts) in recorded.chain(begun) {
            if task == *step && attempts > 0 {
                let seen = instances.entry(instance).or_default();
                *seen = (*seen).max(attempts);
            }
        }
        instances
            .into_iter()
            .flat_map(
                |(instance, attempts)| match self.restored_action(step, instance) {
                    Some(done) => done.invocations,
                    None => attempt_records(instance.0, instance.1, attempts, status, Some(reason))
                        .collect(),
                },
            )
            .collect()
    }

    /// Note that step attempt `producer` is this run's highest begun
    /// attempt of its instance, or `producer`'s predecessor once it is
    /// forgotten, so a withheld contribution reports it. Only steps are
    /// noted: [`Self::attempted`] reads step attempts alone.
    pub(super) fn note_step(&self, producer: &Producer, attempt: u32) {
        self.begun_attempts()
            .insert(instance_key(producer), attempt);
    }

    /// What the attempt `producer` of `step`, dispatched as `call`, may
    /// record: its bounded effect beside what earlier attempts' `tool_calls`
    /// already add to the settlement. An approval returns its decided receipt.
    fn action_growth<'a>(
        &self,
        step: &Step,
        bindings: &Bindings,
        producer: &'a Producer,
        call: &BlockCall<'_, Action>,
        tool_calls: &ToolCallsOwner<C::Room>,
    ) -> Growth<'a> {
        let mut sources = bindings.sources();
        sources.insert(pull_request_source());
        let instance = (producer.item_index, producer.iteration_index);
        let bound = if matches!(step.action, Action::Approval { .. }) {
            self.decisions
                .get(&(step.id.clone(), instance.0, instance.1))
                .and_then(|receipt| serde_json::to_vec(receipt).ok())
                .map(|receipt| EffectBound::returning(receipt.len() as u64))
        } else {
            self.actions.bound(call)
        };
        Growth::Effect {
            producer,
            settlement: InvocationSettlement::Action {
                result: Box::new(StepResult {
                    id: step.id.clone(),
                    status: StepStatus::Succeeded,
                    output: Some(Value::Null),
                    attempts: producer.attempt,
                    duration_ms: u64::MAX,
                    reason: Some(BUDGET_SPENT.to_owned()),
                    provenance: None,
                    tool_calls: tool_calls.settled(),
                }),
                sources,
            },
            bound,
        }
    }

    /// Run one step's action, retrying retryable failures and per-attempt
    /// timeouts within its retry budget.
    ///
    /// A step `timeout_seconds` earlier than the execution deadline bounds
    /// each attempt; otherwise the execution deadline governs and its expiry
    /// surfaces as [`EngineError::DeadlineExceeded`] instead of a step
    /// failure. Host work an attempt started settles before the attempt is
    /// retried or its result produced, including a timed-out attempt; the
    /// outcome is captured first, so a result the attempt returned in time
    /// keeps its classification however long its work takes to settle.
    ///
    /// Each attempt is timed into [`BLOCK_DURATION_SECONDS`] after the
    /// permit is held, inside a debug `verification.block` span.
    ///
    /// On a checkpointed execution every attempt of the invocation
    /// `instance` is recorded before it is dispatched and counts with the
    /// attempts earlier runs recorded, so an invocation whose interrupted
    /// attempts already spent its retries fails without dispatching again.
    /// An Agent action finding the run's invocation budget spent fails
    /// without dispatching, with reason [`BUDGET_SPENT`]. Each attempt first
    /// waits, spending nothing and holding no permit, for room to record all it
    /// may produce, which `tool_calls` keeps until the caller committed the
    /// result.
    ///
    /// # Errors
    /// Returns [`EngineError::Busy`] as soon as an attempt is refused process
    /// capacity and [`EngineError::DefinitionUnavailable`] as soon as its
    /// exact definition is unavailable, either without spending the step's
    /// retries or settling the step, and [`EngineError::Checkpoint`] when an
    /// attempt cannot be recorded, as when there can be no room for it.
    #[tracing::instrument(
        name = "verification.block",
        level = "debug",
        skip_all,
        fields(block = "action", kind = action_kind(&step.action), id = step.id.as_str())
    )]
    pub(super) async fn attempt(
        &self,
        step: &Step,
        bindings: &Bindings,
        deadline: Instant,
        instance: Instance,
        tool_calls: &mut ToolCallsOwner<C::Room>,
    ) -> Result<Attempted, EngineError> {
        let mut attempts = self.recorded(&step.id, instance);
        if attempts > step.retries {
            return Ok(Attempted {
                attempts,
                duration: Duration::ZERO,
                result: Err(ATTEMPTS_INTERRUPTED.to_owned()),
                tool_calls: Vec::new(),
            });
        }
        let (mut permits, mut started) = (None, None);
        let agent = matches!(step.action, Action::Agent(_));
        loop {
            let producer = producer(&step.id, instance, attempts + 1);
            let mut call = BlockCall {
                id: &step.id,
                position: Position::Step,
                block: &step.action,
                inputs: bindings.inputs.clone(),
                workspace: bindings.workspace.clone(),
                deadline,
                attempt: attempts + 1,
                item_index: instance.0,
                iteration_index: instance.1,
                tool_calls: tool_calls.handle(),
            };
            // Whoever waits for room holds no permit, so whoever has room can
            // always run and give it back.
            if C::LIMITED {
                permits = None;
            }
            self.keep(tool_calls, |tool_calls| {
                self.action_growth(step, bindings, &producer, &call, tool_calls)
            })
            .await?;
            if permits.is_none() {
                permits = Some(self.admit().await);
            }
            let started = *started.get_or_insert_with(Instant::now);
            if agent && !self.spend() {
                return Ok(Attempted {
                    attempts,
                    duration: started.elapsed(),
                    result: Err(BUDGET_SPENT.to_owned()),
                    tool_calls: tool_calls.settled(),
                });
            }
            attempts += 1;
            self.note_step(&producer, attempts);
            self.begin(&producer)?;
            self.record_spend(tool_calls, &producer);
            let timeout = step
                .timeout_seconds
                .map(|seconds| Instant::now() + Duration::from_secs(u64::from(seconds)))
                .filter(|at| *at < deadline);
            call.deadline = timeout.unwrap_or(deadline);
            let timer = BlockTimer::start(&self.clock, "action", action_kind(&step.action));
            let result = if matches!(step.action, Action::Approval { .. }) {
                self.decided(&step.id, instance)
            } else {
                match timeout {
                    Some(at) => timeout_at(at, self.actions.execute(call))
                        .await
                        .unwrap_or_else(|_| {
                            Err(BlockError::Retryable {
                                reason: "timed out".to_owned(),
                            })
                        }),
                    None => self.actions.execute(call).await,
                }
            };
            tool_calls.settle().await;
            timer.finish(result.is_ok());
            self.consumed(Some(&producer))?;
            match result {
                Err(BlockError::Busy { reason }) => {
                    self.note_step(&producer, attempts - 1);
                    self.forget(&producer, tool_calls.spent())?;
                    return Err(EngineError::Busy(reason));
                }
                Err(BlockError::Unavailable { reason }) => {
                    self.note_step(&producer, attempts - 1);
                    self.forget(&producer, tool_calls.spent())?;
                    return Err(EngineError::DefinitionUnavailable(reason));
                }
                Err(error) if error.is_retryable() && attempts <= step.retries => {
                    tracing::debug!(step = step.id.as_str(), attempts, %error, "retrying step");
                }
                result => {
                    return Ok(Attempted {
                        attempts,
                        duration: started.elapsed(),
                        result: result.map_err(|error| reason(&error)),
                        tool_calls: tool_calls.settled(),
                    });
                }
            }
        }
    }
}
