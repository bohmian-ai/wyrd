//! The Verifier driver: data preparation, then judgments, then one verdict.
//!
//! [`VerificationGraph::run`] walks the stages [`VerifierSpec::plan`]
//! derives from references and `depends_on`. Within a stage, every runnable
//! step's action runs concurrently under the engine's concurrency bound;
//! after the stage's actions settle, their step requirements are judged, so a
//! dependent never starts before its upstream action and step requirements
//! finish. Whole-Verifier requirements run once after the last stage. Each
//! requirement is judged exactly once and reaches the `decide` rule once.
//!
//! Bindings are resolved against the [`Scope`](scope::Scope) before any executor runs.
//! A value that cannot be supplied never reaches an executor: the dependent
//! step is skipped, or the requirement takes the outcome of the gap's cause,
//! so a failure cannot hide behind a skipped dependency. Executor and
//! check-isolated failures become step failures or inconclusive requirements,
//! never subject failures; only the execution-wide deadline and orchestration
//! faults surface as [`EngineError`].
//!
//! A queued execution runs with [`Checkpoints`](crate::Checkpoints): each action or check attempt
//! is recorded before it is dispatched and each settled block is committed
//! before its dependents run, so a reclaimed execution restores every
//! settled block instead of running it again and counts every attempt that
//! never settled against the step's retries.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroUsize;
use std::sync::Arc;

use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout_at};
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::card::verifier::VerifierSpec;
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{ApprovalReceipt, ExecutedOutcome, InputDeclaration};

use crate::block::{ActionExecutor, CheckExecutor, Retained};
use crate::calls::HostWork;
use crate::checkpoints::{Checkpoints, Unrecorded};
use crate::citation::EvidenceReader;
use crate::drift::DriftChecks;
use crate::error::EngineError;
use crate::trace::TraceSource;

mod attempts;
mod binding;
mod fanout;
mod judgment;
mod progress;
mod readiness;
mod scope;
mod tasks;

pub use attempts::{BLOCK_DURATION_SECONDS, BlockClock};
pub use binding::conform;

use attempts::{Begun, Budget};
use binding::Attached;
use fanout::merge_memory;
use judgment::{TraceReads, decide};
use progress::Checkpointed;
use scope::{Done, Settled, StepDone};

/// The graph of one Verifier execution, composed from injected capabilities.
///
/// Built per execution with executors that carry the accepted caller
/// authority, and consumed by [`Self::run`]. Cloning shares the same executors
/// and concurrency bound, but copies any scored drift reports.
///
/// `C` is the store a queued execution records its progress in, known at
/// compile time, so a run without one, or with one that has no limits, never
/// measures what it records.
#[derive(Clone)]
pub struct VerificationGraph<C: Checkpoints = Unrecorded> {
    /// Runs step actions.
    actions: Arc<dyn ActionExecutor>,
    /// Runs Agent and code checks.
    checks: Arc<dyn CheckExecutor>,
    /// Reads declared trace evidence for `trace` checks.
    traces: Arc<dyn TraceSource>,
    /// Scheduled evidence for `drift` checks; [`Self::run`] moves each report
    /// into its requirement's result.
    drift: DriftChecks,
    /// Bounds concurrently running actions and checks.
    permits: Arc<Semaphore>,
    /// The host's evidence reader, asked to admit the pinned evidence
    /// before any block runs; `None` admits what slot validation accepts.
    evidence: Option<Arc<dyn EvidenceReader>>,
    /// Where every block's run interval is recorded.
    clock: BlockClock,
    /// Whether a not-yet-landed trace stops the run with
    /// [`EngineError::EvidenceUnavailable`] instead of an inconclusive check.
    defer_unlanded: bool,
    /// The current run's trace reads by trace ID; [`Self::run`] starts each
    /// run with none, so every check naming one trace in that run judges the
    /// same read and a later run reads afresh.
    reads: TraceReads,
    /// The current run's fixed workspace attachments; [`Self::run`] selects
    /// them afresh each run.
    attached: Arc<Attached>,
    /// The queued execution's invocation record; `None` runs without one.
    checkpoints: Option<Arc<Checkpointed<C>>>,
    /// The memory of what [`Self::checkpoints`] restored and of the copy the
    /// outcome repeats, in equal parts.
    restored: Option<Arc<ByteCharge>>,
    /// The current run's Agent invocation budget; `None` without
    /// `limits.max_agent_invocations`.
    budget: Option<Arc<Budget>>,
    /// The current run's own concurrency bound beneath the engine's;
    /// `None` without `limits.concurrency`.
    run_permits: Option<Arc<Semaphore>>,
    /// The accepted decision of each approval occurrence decided so far,
    /// keyed by step, item, and iteration; an occurrence absent here waits.
    decisions: Arc<Decisions>,
    /// The highest attempt the current run began per block and instance;
    /// [`Self::run`] starts each run with none.
    begun: Begun,
    /// Host work of invocations dropped mid-attempt, settled before a
    /// discarded step's disposition or a deadline result is recorded.
    host_work: HostWork,
}

/// The accepted decision of each decided approval occurrence, keyed by its
/// step, fanout item, and repeat iteration.
pub type Decisions = HashMap<(TaskId, Option<u32>, Option<u32>), ApprovalReceipt>;

/// One invocation of a block: its zero-based fanout item and repeat
/// iteration, each `None` when its step does not fan out or repeat.
type Instance = (Option<u32>, Option<u32>);

impl VerificationGraph {
    /// An engine running at most `concurrency` blocks at once, with no
    /// scheduled drift evidence.
    ///
    /// # Panics
    /// Panics when `concurrency` exceeds [`Semaphore::MAX_PERMITS`].
    #[must_use]
    pub fn new(
        actions: Arc<dyn ActionExecutor>,
        checks: Arc<dyn CheckExecutor>,
        traces: Arc<dyn TraceSource>,
        concurrency: NonZeroUsize,
    ) -> Self {
        Self {
            actions,
            checks,
            traces,
            drift: DriftChecks::default(),
            permits: Arc::new(Semaphore::new(concurrency.get())),
            evidence: None,
            clock: BlockClock::default(),
            defer_unlanded: false,
            reads: TraceReads::default(),
            attached: Arc::default(),
            checkpoints: None,
            restored: None,
            budget: None,
            run_permits: None,
            begun: Begun::default(),
            decisions: Arc::default(),
            host_work: HostWork::default(),
        }
    }
}

impl<C: Checkpoints> VerificationGraph<C> {
    /// Settle each approval occurrence in `decisions` with its accepted
    /// decision; every other approval occurrence the run reaches waits.
    #[must_use]
    pub fn with_approvals(mut self, decisions: Decisions) -> Self {
        self.decisions = Arc::new(decisions);
        self
    }

    /// Stop a run whose declared trace has not landed yet with
    /// [`EngineError::EvidenceUnavailable`], so a queued host can retry the
    /// same execution once the evidence lands. Without it, such a trace check
    /// is inconclusive. Every other trace failure stays an inconclusive check.
    #[must_use]
    pub const fn with_unlanded_traces_deferred(mut self) -> Self {
        self.defer_unlanded = true;
        self
    }

    /// Record every block's run interval on `clock`, the host's measure of
    /// the Verifier's own execution time.
    #[must_use]
    pub fn with_clock(mut self, clock: BlockClock) -> Self {
        self.clock = clock;
        self
    }

    /// Admit each execution's pinned evidence through `evidence` before any
    /// block runs, after the engine's own slot validation.
    #[must_use]
    pub fn with_evidence(mut self, evidence: Arc<dyn EvidenceReader>) -> Self {
        self.evidence = Some(evidence);
        self
    }

    /// Leave host work of invocations dropped mid-attempt to `work`, so a
    /// host that drops [`Self::run`] itself, as at its own deadline, can
    /// settle that work before it records a result.
    #[must_use]
    pub fn with_host_work(mut self, work: HostWork) -> Self {
        self.host_work = work;
        self
    }

    /// Use `drift` as the scheduled evidence of `drift` checks.
    #[must_use]
    pub fn with_drift(mut self, drift: DriftChecks) -> Self {
        self.drift = drift;
        self
    }

    /// Execute `spec` over the pinned `evidence` before `deadline`.
    ///
    /// Returns the verdict, every requirement in plan order (each step's
    /// requirement instances by step, in item, iteration, then declaration
    /// order, then whole-Verifier requirements in declaration order), every
    /// step in plan order, and the evidence unchanged.
    ///
    /// The Verifier's `limits` apply to this run only: `concurrency` lowers
    /// the engine's bound, and `max_agent_invocations` counts every Agent
    /// action and check attempt, those earlier runs recorded included.
    ///
    /// The evidence has one owner for the whole run: the engine pins it,
    /// with its synthetic attachment slots, behind one [`Arc`] that the host
    /// reader is admitted with and every block resolves against, and moves
    /// it back out into the outcome once every block has settled. The graph
    /// itself is consumed, so each scored drift report moves into its result.
    ///
    /// The deadline is checked before any work and again before the verdict
    /// is published, so work that completes without suspending, such as an
    /// empty Verifier, never reports a verdict outside its budget; pending
    /// work is cancelled when the deadline passes.
    ///
    /// Before any block runs, every supplied declaration must conform to its
    /// declared slot (see [`conform`]) and the host's evidence reader, when
    /// set, must admit the whole set. A declared slot left unsupplied is not
    /// refused here: it leaves the checks that need it inconclusive.
    ///
    /// # Errors
    /// Returns [`EngineError::InputInvalid`] or [`EngineError::InputTooLarge`]
    /// for nonconforming evidence and [`EngineError::EvidenceUnavailable`]
    /// when the host cannot admit it now or, on a deferring engine, a trace
    /// has not landed yet, [`EngineError::Plan`] for an
    /// unplannable graph,
    /// [`EngineError::DeadlineExceeded`] when `deadline` is reached before
    /// the verdict, [`EngineError::Capture`] when an actual value cannot be
    /// hashed, [`EngineError::Join`] when a block task panics, and
    /// [`EngineError::Busy`] when any action or check is refused process
    /// capacity, and [`EngineError::DefinitionUnavailable`] when one's exact
    /// definition is unavailable.
    ///
    /// # Cancellation
    /// Dropping the future, or the deadline expiring, aborts every running
    /// action and check and no partial result is returned. Host work they
    /// started is left to the engine's [`HostWork`]: an expired deadline
    /// settles it before returning, and a host dropping this future settles
    /// the work it supplied through [`Self::with_host_work`].
    pub async fn run(
        mut self,
        spec: Arc<VerifierSpec>,
        evidence: BTreeMap<SlotName, InputDeclaration>,
        deadline: Instant,
    ) -> Result<Retained<ExecutedOutcome>, EngineError> {
        let expired = || Instant::now() >= deadline;
        if expired() {
            return Err(EngineError::DeadlineExceeded);
        }
        conform(&spec, &evidence)?;
        let plan = spec.plan().map_err(EngineError::Plan)?;
        let waiting: BTreeSet<SlotName> = spec
            .inputs
            .iter()
            .filter(|(name, slot)| slot.is_deferred() && !evidence.contains_key(*name))
            .map(|(name, _)| name.clone())
            .collect();
        let limits = spec.limits.as_ref();
        let driven = timeout_at(deadline, async {
            let (evidence, attached) = self.attach(&spec, evidence).await?;
            let evidence = Arc::new(evidence);
            if let Some(reader) = &self.evidence {
                reader.admit(&spec.inputs, &evidence).await?;
            }
            self.reads = TraceReads::default();
            self.begun = Begun::default();
            self.attached = Arc::new(attached);
            self.consumed(None)?;
            self.budget = limits
                .and_then(|limits| limits.max_agent_invocations)
                .map(|limit| Arc::new(Budget::new(limit, self.agent_attempts(&spec))));
            self.run_permits = limits
                .and_then(|limits| limits.concurrency)
                .map(|bound| Arc::new(Semaphore::new(bound as usize)));
            let drift = std::mem::take(&mut self.drift);
            let ledger = self
                .drive(&spec, &evidence, &waiting, drift, deadline)
                .await?;
            Ok::<_, EngineError>((ledger, evidence))
        })
        .await;
        let Ok(driven) = driven else {
            // The timed drive dropped every running block; host work they
            // started settles before the deadline result is returned.
            self.host_work.settle().await;
            return Err(EngineError::DeadlineExceeded);
        };
        let (ledger, evidence) = driven?;
        // Every block has settled, so each settlement has one owner left and
        // moves into the outcome, its shared step output uncopied.
        let (index, settlements) = ledger.into_parts();
        let mut settled: Vec<Option<Done>> = settlements
            .into_iter()
            .map(|done| Some(Arc::unwrap_or_clone(done)))
            .collect();
        let mut take = |id: &TaskId| index.get(id).and_then(|&at| settled[at].take());
        let mut memory = None;
        let (mut steps, mut requirements) = (Vec::new(), Vec::new());
        for id in plan.stages.iter().flat_map(|stage| &stage.tasks) {
            if let Some(Done::Step(done)) = take(id) {
                let StepDone {
                    mut result,
                    state,
                    requirements: instances,
                    ..
                } = *done;
                if let Settled::Succeeded { output, .. } = state {
                    let retained = Retained::take(output)?;
                    merge_memory(&mut memory, retained.memory);
                    result.output = Some(retained.value);
                }
                steps.push(result);
                requirements.extend(instances);
            }
        }
        for requirement in &spec.requirements {
            if let Some(Done::Requirement(result)) = take(&requirement.id) {
                requirements.push(*result);
            }
        }
        // Restored settlements are now only in the outcome, which keeps its
        // half of their charge.
        drop(self.checkpoints.take());
        if let Some(mut restored) = self.restored.take().and_then(Arc::into_inner) {
            let copied = restored.bytes() / 2;
            merge_memory(&mut memory, restored.split(copied));
        }
        let verdict = decide(
            spec.decide,
            requirements
                .iter()
                .map(|requirement| requirement.result.outcome),
        );
        if expired() {
            return Err(EngineError::DeadlineExceeded);
        }
        Ok(Retained {
            memory,
            value: ExecutedOutcome {
                verdict,
                requirements,
                steps,
                // Every block has settled and readers keep only a weak view, so
                // this is the last owner and the evidence moves out uncopied,
                // joined by the sources tools read beyond it.
                evidence: {
                    let mut evidence = Arc::unwrap_or_clone(evidence);
                    for (slot, declaration) in self
                        .evidence
                        .as_ref()
                        .map(|reader| reader.consumed())
                        .unwrap_or_default()
                    {
                        evidence.entry(slot).or_insert(declaration);
                    }
                    evidence
                },
            },
        })
    }
}

#[cfg(test)]
mod tests;
