//! Releasing ready blocks and deciding speculative dispositions.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use tokio::time::Instant;
use wyrd_spec::card::verifier::{Check, DependsOn, Step, VerifierSpec};
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{InputDeclaration, InputWait, Speculation, StepStatus};
use wyrd_spec::verification::state::{ApprovalOccurrence, ControlRecord};

use super::VerificationGraph;
use super::attempts::unrun;
use super::binding::condition;
use super::judgment::missing_requirements;
use super::scope::{Cause, Done, Ledger, Missing, Scope, Settled, StepDone};
use super::tasks::{Prepared, Tasks};
use crate::drift::DriftChecks;
use crate::error::EngineError;

/// One block the driver schedules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Node {
    /// The step at this index of `steps`, with its requirement instances.
    Step(usize),
    /// The whole-Verifier requirement at this index of `requirements`.
    Requirement(usize),
    /// The recorded disposition of the speculative step at this index.
    Disposition(usize),
}

impl Node {
    /// The ledger id this node settles.
    ///
    /// # Panics
    /// Panics when the node's index does not name a declaration of `spec`.
    fn id(self, spec: &VerifierSpec) -> &TaskId {
        match self {
            Self::Step(index) | Self::Disposition(index) => &spec.steps[index].id,
            Self::Requirement(at) => &spec.requirements[at].id,
        }
    }
}

/// The disposition a speculative `step`'s guard decides, once every guard
/// step is complete: admitted when `when` holds, discarded when it is false,
/// and blocked when it cannot be evaluated; `None` while a guard step is
/// incomplete.
fn guard(scope: &Scope<'_>, ledger: &Ledger, step: &Step) -> Option<(Speculation, String)> {
    let when = step.when.as_ref()?;
    if !step
        .guard_steps()
        .into_iter()
        .all(|guard| complete(ledger, guard))
    {
        return None;
    }
    Some(match condition(scope, when, "when") {
        Ok(true) => (Speculation::Admitted, format!("when `{}` held", when.path)),
        Ok(false) => (
            Speculation::Discarded,
            format!("when `{}` was false", when.path),
        ),
        Err(gap) => (Speculation::Blocked, gap.reason),
    })
}

/// The status and gap a withheld speculative contribution settles with: a
/// discarded one is skipped, a blocked one failed.
pub(super) fn withheld(speculation: Speculation, reason: &str) -> (StepStatus, Missing) {
    match speculation {
        Speculation::Discarded => (
            StepStatus::Skipped,
            Missing {
                cause: Cause::Skipped,
                reason: reason.to_owned(),
            },
        ),
        _ => (StepStatus::Failed, Missing::failed(reason)),
    }
}

/// Whether `task` settled and, when it is a speculative step, its
/// disposition is decided.
fn complete(ledger: &Ledger, task: &TaskId) -> bool {
    match ledger.get(task).map(AsRef::as_ref) {
        Some(Done::Step(done)) => done.speculation != Speculation::Pending,
        Some(Done::Requirement(_)) => true,
        Some(Done::Awaiting(_)) | None => false,
    }
}

/// Whether the pending `node` may start against `ledger`.
///
/// # Panics
/// Panics when a [`Node::Step`] index does not name a step of `spec`.
fn ready(spec: &VerifierSpec, ledger: &Ledger, node: Node) -> bool {
    match node {
        Node::Step(index) => {
            let step = &spec.steps[index];
            let candidates = match &step.depends_on {
                DependsOn::AnySucceeded { any_succeeded } => {
                    any_succeeded.iter().any(|candidate| {
                        complete(ledger, candidate)
                            && matches!(
                                ledger.get(candidate).map(AsRef::as_ref),
                                Some(Done::Step(done))
                                    if matches!(done.state, Settled::Succeeded { .. })
                            )
                    }) || any_succeeded
                        .iter()
                        .all(|candidate| complete(ledger, candidate))
                }
                DependsOn::After(_) => true,
            };
            candidates
                && step
                    .prerequisites()
                    .into_iter()
                    .all(|prerequisite| complete(ledger, prerequisite))
        }
        Node::Requirement(_) => spec.steps.iter().all(|step| complete(ledger, &step.id)),
        Node::Disposition(_) => true,
    }
}

/// `finished`'s value, or its error once every other task in `running`
/// finished when the error is a capacity refusal: the execution is deferred
/// without spending attempts already dispatched, which settle and are
/// recorded instead of being dropped and counted as interrupted.
///
/// # Errors
/// Returns `finished`'s error.
pub(super) async fn settled<K: PartialEq, O>(
    finished: Result<O, EngineError>,
    running: &mut Tasks<'_, K, O, EngineError>,
) -> Result<O, EngineError> {
    if matches!(finished, Err(EngineError::Busy(_))) {
        running.drain(EngineError::Join).await;
    }
    finished
}

impl VerificationGraph {
    /// Release every block as soon as the blocks it depends on are complete,
    /// until every step and whole-Verifier requirement has settled.
    ///
    /// A step is ready once each of its [`Step::prerequisites`] is complete,
    /// and, for `any_succeeded`, once one candidate succeeded or every
    /// candidate is complete. A step is complete once it settled and, when
    /// speculative, its disposition is decided. Whole-Verifier requirements
    /// are ready once every step is complete. A speculative step's guard is
    /// decided as soon as its guard steps complete: a running step the guard
    /// does not admit is cancelled, and a settled one's disposition is
    /// recorded before anything reads it.
    ///
    /// A block reading a `waiting` deferred slot is never released, so it and
    /// everything downstream of it stay pending while independent blocks
    /// run; once nothing runs and such a block is still pending, the drive
    /// returns [`EngineError::Waiting`] naming the slots it waits for. Before
    /// anything is dispatched, the drive reports every such direct consumer
    /// and its missing slots through [`Checkpoints::waits`]: the snapshot
    /// stays the same for the whole drive, since its waiting slots are fixed
    /// and a block reading one is never released.
    ///
    /// Each whole-Verifier drift requirement takes its score out of `drift`
    /// as it is prepared.
    ///
    /// # Errors
    /// Returns [`EngineError::Capture`], [`EngineError::Join`],
    /// [`EngineError::Busy`], [`EngineError::DefinitionUnavailable`],
    /// [`EngineError::Checkpoint`], or [`EngineError::Waiting`]; every
    /// running block is then dropped, except that a capacity refusal
    /// ([`EngineError::Busy`]) first lets every running block settle and
    /// dispatches nothing more.
    pub(super) async fn drive(
        &self,
        spec: &Arc<VerifierSpec>,
        evidence: &Arc<BTreeMap<SlotName, InputDeclaration>>,
        waiting: &BTreeSet<SlotName>,
        mut drift: DriftChecks,
        deadline: Instant,
    ) -> Result<Ledger, EngineError> {
        let waited = |node: Node| -> BTreeSet<SlotName> {
            if waiting.is_empty() {
                return BTreeSet::new();
            }
            let reads = match node {
                Node::Step(index) => spec.steps[index].input_slots(),
                Node::Requirement(index) => spec.requirements[index].input_slots(),
                Node::Disposition(_) => BTreeSet::new(),
            };
            reads
                .into_iter()
                .filter(|slot| waiting.contains(*slot))
                .cloned()
                .collect()
        };
        let mut ledger = Ledger::default();
        let mut pending: Vec<Node> = (0..spec.steps.len())
            .map(Node::Step)
            .chain((0..spec.requirements.len()).map(Node::Requirement))
            .collect();
        let mut waits: Vec<InputWait> = pending
            .iter()
            .filter_map(|&node| {
                let slots = waited(node);
                (!slots.is_empty()).then(|| InputWait {
                    task_id: node.id(spec).clone(),
                    slots,
                })
            })
            .collect();
        waits.sort();
        self.waits(&waits)?;
        let mut tasks: Tasks<'_, Node, Arc<Done>, EngineError> = Tasks::default();
        let mut disposed = BTreeSet::new();
        // Steps holding an undecided approval occurrence, by step index:
        // never settled, so nothing downstream of them is released.
        let mut awaiting: BTreeMap<usize, Vec<ApprovalOccurrence>> = BTreeMap::new();
        loop {
            let mut released = true;
            while released {
                released = false;
                for (index, step) in spec.steps.iter().enumerate() {
                    if !step.speculative || disposed.contains(&index) {
                        continue;
                    }
                    let scope = Scope::new(evidence, &ledger);
                    let Some((speculation, reason)) = guard(&scope, &ledger, step) else {
                        continue;
                    };
                    let settled = match ledger.get(&step.id).map(AsRef::as_ref) {
                        Some(Done::Step(done)) if done.speculation == Speculation::Pending => {
                            (**done).clone()
                        }
                        None if (tasks.contains(&Node::Step(index))
                            || awaiting.contains_key(&index))
                            && !speculation.admits() =>
                        {
                            if awaiting.remove(&index).is_none() {
                                tasks.cancel(&Node::Step(index));
                            }
                            let status = withheld(speculation, &reason).0;
                            let mut cancelled =
                                unrun(step, Missing::failed(reason.clone()), Speculation::Pending);
                            cancelled.invocations = self.attempted(&step.id, status, &reason);
                            cancelled
                        }
                        _ => continue,
                    };
                    let decided =
                        self.decide_speculation(spec, &scope, index, settled, speculation, &reason);
                    disposed.insert(index);
                    let engine = self;
                    let control = ControlRecord::Disposition {
                        step: step.id.clone(),
                        speculation,
                        reason,
                    };
                    tasks.push(
                        Node::Disposition(index),
                        Box::pin(async move {
                            // A cancelled block's started host work settles
                            // before its disposition is recorded.
                            engine.host_work.settle().await;
                            engine.control(&control)?;
                            Ok(Arc::new(Done::Step(Box::new(decided))))
                        }),
                    );
                }
                let mut at = 0;
                while at < pending.len() {
                    if !ready(spec, &ledger, pending[at]) || !waited(pending[at]).is_empty() {
                        at += 1;
                        continue;
                    }
                    let node = pending.remove(at);
                    released = true;
                    self.dispatching(spec, evidence, &ledger, node, &mut disposed);
                    match self.prepare(spec, evidence, &ledger, node, &mut drift, deadline)? {
                        Prepared::Settled(done) => ledger.insert(node.id(spec).clone(), done),
                        Prepared::Run(task) => tasks.push(node, task),
                    }
                }
            }
            if tasks.is_empty() {
                // Validation keeps the graph acyclic, so nothing stays
                // pending once nothing runs; bind the first anyway rather
                // than wait forever, so its gaps settle it.
                if pending.is_empty() && awaiting.is_empty() {
                    return Ok(ledger);
                }
                let blocked: BTreeSet<SlotName> =
                    pending.iter().flat_map(|node| waited(*node)).collect();
                if !blocked.is_empty() || !awaiting.is_empty() {
                    return Err(EngineError::Waiting {
                        inputs: blocked,
                        approvals: awaiting.into_values().flatten().collect(),
                    });
                }
                let node = pending.remove(0);
                self.dispatching(spec, evidence, &ledger, node, &mut disposed);
                match self.prepare(spec, evidence, &ledger, node, &mut drift, deadline)? {
                    Prepared::Settled(done) => ledger.insert(node.id(spec).clone(), done),
                    Prepared::Run(task) => tasks.push(node, task),
                }
                continue;
            }
            let (node, done) = tasks.next(EngineError::Join).await;
            let done = settled(done, &mut tasks).await?;
            match (node, done.as_ref()) {
                (Node::Step(index), Done::Awaiting(occurrences)) => {
                    for occurrence in occurrences {
                        self.reached(occurrence)?;
                    }
                    awaiting.insert(index, occurrences.clone());
                }
                _ => ledger.insert(node.id(spec).clone(), done),
            }
        }
    }

    /// Mark speculative step `node` disposed in `disposed` when its
    /// disposition is already known as it is dispatched: [`Self::step`] then
    /// decides and records it, so `drive` must neither decide it again nor
    /// cancel the task that records it.
    fn dispatching(
        &self,
        spec: &VerifierSpec,
        evidence: &Arc<BTreeMap<SlotName, InputDeclaration>>,
        ledger: &Ledger,
        node: Node,
        disposed: &mut BTreeSet<usize>,
    ) {
        if let Node::Step(index) = node
            && spec.steps[index].speculative
            && self
                .known_disposition(&Scope::new(evidence, ledger), ledger, &spec.steps[index])
                .is_some()
        {
            disposed.insert(index);
        }
    }

    /// The disposition of speculative `step` known now: the one an earlier
    /// run recorded, else its guard's once every guard step is complete.
    pub(super) fn known_disposition(
        &self,
        scope: &Scope<'_>,
        ledger: &Ledger,
        step: &Step,
    ) -> Option<(Speculation, String)> {
        self.disposition(&step.id)
            .or_else(|| guard(scope, ledger, step))
    }

    /// Prepare one ready `node` against the blocks already in `ledger`, moving
    /// a drift requirement's score out of `drift`.
    ///
    /// # Errors
    /// Returns [`EngineError::Capture`] when a requirement's actual value
    /// cannot be captured.
    fn prepare(
        &self,
        spec: &Arc<VerifierSpec>,
        evidence: &Arc<BTreeMap<SlotName, InputDeclaration>>,
        ledger: &Ledger,
        node: Node,
        drift: &mut DriftChecks,
        deadline: Instant,
    ) -> Result<Prepared<'_, Arc<Done>, EngineError>, EngineError> {
        match node {
            Node::Step(index) | Node::Disposition(index) => {
                self.step(spec, evidence, ledger, index, deadline)
            }
            Node::Requirement(at) => {
                let scope = Scope::new(evidence, ledger);
                let requirement = &spec.requirements[at];
                let scored = match &requirement.check {
                    Check::Drift(check) => Some(drift.judge(&requirement.id, check)),
                    _ => None,
                };
                let key = (None, at);
                Ok(
                    match self.requirement(spec, &scope, key, (None, None), scored, deadline) {
                        Prepared::Settled(result) => {
                            Prepared::Settled(Arc::new(Done::Requirement(Box::new(result))))
                        }
                        Prepared::Run(task) => Prepared::Run(Box::pin(async move {
                            Ok(Arc::new(Done::Requirement(Box::new(task.await?))))
                        })),
                    },
                )
            }
        }
    }

    /// The settlement of speculative step `index` once its guard decided
    /// `speculation`: an admitted contribution is kept, any other is
    /// withheld, its output and requirement judgments replaced by the
    /// guard's gap while its invocations stay reported.
    fn decide_speculation(
        &self,
        spec: &VerifierSpec,
        scope: &Scope<'_>,
        index: usize,
        mut done: StepDone,
        speculation: Speculation,
        reason: &str,
    ) -> StepDone {
        done.speculation = speculation;
        if speculation.admits() {
            return done;
        }
        let (status, gap) = withheld(speculation, reason);
        done.result.status = status;
        done.result.attempts = u32::try_from(done.invocations.len()).unwrap_or(u32::MAX);
        done.result.output = None;
        done.result.reason = Some(gap.reason.clone());
        done.state = Settled::NoOutput { status, gap };
        done.member = None;
        done.requirements = missing_requirements(spec, scope, &self.attached, index, &done);
        done
    }
}
