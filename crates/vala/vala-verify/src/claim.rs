//! One claim of a queued execution, from recovery to settlement.
//!
//! [`Claim::run`] drives a claim the host already holds. In order, it
//! recovers the accepted state, honors a decision that state already holds,
//! ends a refused, exhausted or expired execution, and otherwise runs the
//! engine and classifies what it returned. It then waits until every change
//! that decision depends on is accepted, delivers a selected outcome until
//! its result is durable, and only then settles the claim through the
//! [`VerificationQueue`], fenced by its lease. Each wait is background work
//! under that lease. The host reads, computes and builds the result through
//! [`ClaimHost`].
//!
//! Every failure of a claim is classified here: [`EngineOutcome::classify`]
//! for the engine, [`ReadFailure`] for the host's reads of an execution's
//! records, and [`Requeue::unusable`] for its state. The errors are persisted
//! and exposed in execution status, so each message names only the failed
//! operation and its cause goes to the diagnostic log.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;
use vala_verify_eval::{Decisions, EngineError, HostWork, Retained};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, PrincipalId};
use wyrd_spec::card::verifier::VerifierSpec;
use wyrd_spec::ids::{CardUid, ExecutionId, GroupId, SlotName};
use wyrd_spec::reference::CardRef;
use wyrd_spec::vala::ids::RunId;
use wyrd_spec::verification::execution::ExecutedOutcome;
use wyrd_spec::verification::state::{
    ApprovalOccurrence, ExecutionIdentity, RecordedApproval, TerminalSelection,
};
use wyrd_spec::verification::{VerificationError, VerificationExecutionStatus};

use crate::engine::tightened;
use crate::progress::ClaimRecording;
use crate::{
    ClaimSettlement, Decision, RunState, Settled, StateError, StateRow, VerificationQueue,
};

/// Stable error code when an execution exceeded its deadline.
pub const EXECUTION_TIMED_OUT: &str = "execution_timed_out";
/// Stable error code when the Verifier's step graph cannot be planned.
pub const VERIFIER_INVALID: &str = "verifier_invalid";
/// Stable error code when a block task stopped unexpectedly.
pub const EXECUTION_INTERRUPTED: &str = "execution_interrupted";
/// Stable error code when a completed result could not be encoded.
pub const RESULT_INVALID: &str = "result_invalid";
/// Stable error code when a block was refused process capacity, so the
/// execution is deferred.
pub const RUNTIME_BUSY: &str = "verification_runtime_busy";
/// Stable error code when the submitted evidence does not conform to the
/// Verifier's input slots or exceeds an input bound, so no block ran.
pub const INPUT_INVALID: &str = "input_invalid";
/// Stable error code when the evidence metadata admission needs could not
/// be read, so no block ran.
pub const EVIDENCE_UNAVAILABLE: &str = "evidence_unavailable";
/// Stable error code when an exact Agent or Prompt Card the Verifier
/// requires is unavailable, such as deleted before its work started.
pub const CAPABILITY_UNAVAILABLE: &str = "capability_unavailable";
/// Stable error code when an execution's recoverable state cannot be read or
/// written now, so the execution is deferred rather than started fresh.
pub const STATE_UNAVAILABLE: &str = "execution_state_unavailable";
/// Stable error code when an execution's recoverable state is in a format
/// this worker does not run, so the execution is deferred unchanged.
pub const STATE_INCOMPATIBLE: &str = "execution_state_incompatible";
/// Stable error code when the tenant has no active `UUIDv7` SYSTEM principal
/// to execute and attribute the result as.
pub const SYSTEM_PRINCIPAL_MISSING: &str = "system_principal_missing";
/// Stable error code when an execution recorded all its history can hold, so
/// it cannot continue.
pub const EXECUTION_EXHAUSTED: &str = "execution_history_exhausted";
/// Stable error code when the lease of an execution's final attempt expired
/// before it recorded a decision.
const LEASE_EXPIRED: &str = "lease_expired";
/// Stable error code when the host did not durably record a selected result,
/// so the attempt is retried within its budget.
const RESULT_UNDELIVERED: &str = "result_undelivered";

/// First wait before a failed settlement is offered again.
const SETTLE_INITIAL: Duration = Duration::from_millis(50);
/// Longest wait between settlement attempts.
const SETTLE_MAX: Duration = Duration::from_secs(5);

/// How long after its admission a queued execution waits without spending
/// attempts for its input record to publish: the same bound an incomplete
/// group selection retries within.
const PUBLICATION_BOUND: Duration = Duration::from_mins(5);

/// How long a parked execution stays queued before its claim rechecks the
/// accepted evidence itself, which repairs a publication whose wake was
/// lost; a publication wakes it at once, and the deadline bounds it.
const PARK_RECHECK: Duration = Duration::from_mins(1);

/// What the host's durable claim froze about one execution, borrowed from it
/// so a claim that ends before its state is recovered copies nothing.
#[derive(Debug, Clone)]
pub struct ClaimFacts<'a> {
    /// The execution's tenant.
    pub tenant: DataTenantId,
    /// The execution.
    pub execution_id: ExecutionId,
    /// The Verifier running it.
    pub verifier_uid: &'a CardUid,
    /// The Card verified.
    pub card_uid: &'a CardUid,
    /// The owner Service, when known.
    pub owner_card_uid: Option<&'a CardUid>,
    /// The application Run judged, when there is one.
    pub run_id: Option<&'a RunId>,
    /// The caller group the execution belongs to, or the group it judges.
    pub group_id: Option<&'a GroupId>,
    /// The accepted deployment environment tag.
    pub deployment_environment: Option<&'a str>,
    /// The subject the execution serves.
    pub subject: PrincipalId,
    /// This attempt's number, starting at 1.
    pub attempt: i32,
    /// The attempt budget frozen at admission.
    pub max_attempts: i32,
    /// Whether the claim took the expired lease of the final attempt, so it
    /// only ends the execution and never computes.
    pub exhausted: bool,
    /// Whether an earlier claim leased the execution. Only a lease holder
    /// writes its state, so `false` proves there is none to recover.
    pub claimed_before: bool,
    /// No later than the instant `age` and `remaining` were read, so loading
    /// and handing off the claim spend the deadline.
    pub claimed_at: Instant,
    /// How long before the claim the execution was admitted.
    pub age: Duration,
    /// What remained of the execution's deadline at the claim.
    pub remaining: Duration,
}

impl ClaimFacts<'_> {
    /// The original deadline, or `spec`'s own `limits.timeout_seconds` after
    /// admission when that is sooner. Queue and retry waits spend both, and
    /// a reclaim never replenishes either.
    fn deadline(&self, spec: Option<&VerifierSpec>) -> Instant {
        let ceiling = self.claimed_at + self.remaining;
        spec.map_or(ceiling, |spec| {
            tightened(spec, self.claimed_at, self.age, ceiling)
        })
    }

    /// The row every revision of the execution records, written as `system`
    /// under `identity`.
    fn row(&self, system: PrincipalId, identity: ExecutionIdentity) -> StateRow {
        StateRow {
            execution_id: self.execution_id,
            verifier_uid: self.verifier_uid.clone(),
            card_uid: self.card_uid.clone(),
            owner_card_uid: self.owner_card_uid.cloned(),
            run_id: self.run_id.cloned(),
            deployment_environment: self.deployment_environment.map(str::to_owned),
            attribution: Attribution::new(self.subject, system),
            identity,
        }
    }

    /// The exact identity of `verifier` judging `subject` under the group,
    /// owner and environment the claim froze.
    fn identity(&self, verifier: CardRef, subject: CardRef) -> ExecutionIdentity {
        ExecutionIdentity {
            verifier,
            subject,
            deployment_environment: self.deployment_environment.map(str::to_owned),
            group_id: self.group_id.cloned(),
            owner_card_uid: self.owner_card_uid.cloned(),
        }
    }
}

/// What the claim resolved its execution's exact target to.
#[derive(Debug)]
pub enum ClaimTarget<'a, T> {
    /// The target can run.
    Ready {
        /// The host's resolved target.
        target: &'a T,
        /// The Verifier's building-block spec.
        spec: &'a VerifierSpec,
        /// The exact Verifier its state records.
        verifier: &'a CardRef,
        /// The exact subject its state records.
        subject: &'a CardRef,
    },
    /// The target cannot run, so nothing is computed.
    Refused {
        /// The error the execution ends with.
        error: VerificationError,
        /// The exact Verifier and subject to record it under when the state
        /// holds no identity; `None` when either cannot be read.
        cards: Option<(CardRef, CardRef)>,
    },
}

/// One claimed execution, ready to [run](Self::run).
#[derive(Debug)]
pub struct Claim<'a, T> {
    /// What the durable claim froze.
    pub facts: ClaimFacts<'a>,
    /// The tenant's SYSTEM principal the execution runs and records as, when
    /// it has one.
    pub system: Option<PrincipalId>,
    /// The resolved target.
    pub target: ClaimTarget<'a, T>,
    /// Cancelled when the claim's lease is lost or `abandon` is, which stops
    /// its state's writer.
    pub lost: CancellationToken,
    /// Cancelled when the process stops claiming: a retryable failure is then
    /// the process's, not the execution's.
    pub stop: CancellationToken,
    /// Cancelled when the process stops waiting for running claims.
    pub abandon: CancellationToken,
}

/// The queue completion of `H`'s claims.
type Completion<H> = <<H as ClaimHost>::Queue as VerificationQueue>::Completion;

/// The built result of `H`'s claims.
type Recorded<H> = <<H as ClaimHost>::Recording as ClaimRecording>::Result;

/// One claim's authorized reads, engine and result encoding, supplied by its
/// host.
pub trait ClaimHost: Send + Sync {
    /// The host's resolved target.
    type Target: Send + Sync;

    /// Where the claim's state revisions are recorded.
    type Recording: ClaimRecording;

    /// The queue the claim was taken from.
    type Queue: VerificationQueue;

    /// The recording this claim's state and result are written through.
    fn recording(&self) -> Self::Recording;

    /// The execution's stored state, read as `system`. A recording of whole
    /// checkpoints reads the newest accepted revision and its value, `None`
    /// when none was accepted; one of selected progress reads the frames the
    /// claim's revision and those before it may be made of.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when the host does not admit the read
    /// now, and [`StateError::Unavailable`] when it fails.
    fn stored_state(
        &self,
        system: PrincipalId,
    ) -> impl Future<Output = Result<<Self::Recording as ClaimRecording>::Stored, StateError>> + Send;

    /// Run `target`'s engine over the execution's frozen input as `system`,
    /// resuming `state` and leaving to `work` the host work it does not
    /// await. `defer_unlanded_traces` is set on every attempt before the
    /// last: a trace that has not landed then stops the attempt so it is
    /// retried, instead of being judged inconclusive. Dropped at the claim's
    /// deadline.
    fn execute(
        &self,
        target: &Self::Target,
        system: PrincipalId,
        state: &Arc<RunState<Self::Recording>>,
        work: &HostWork,
        defer_unlanded_traces: bool,
    ) -> impl Future<Output = EngineOutcome> + Send;

    /// The accepted decision of each occurrence in `recorded` that has one,
    /// read as `system`.
    ///
    /// # Errors
    /// Returns [`ReadFailure::ApprovalsUnreadable`] when a decision cannot be
    /// read, so it is never mistaken for absence.
    fn decisions(
        &self,
        system: PrincipalId,
        recorded: &[RecordedApproval],
    ) -> impl Future<Output = Result<Decisions, ReadFailure>> + Send;

    /// Build the outcome `selected` into the result to record, attributed to
    /// `attribution`, and the completion that settles with it.
    ///
    /// It carries the selected identity, times and detail, so every delivery
    /// of one selection records the same result. `None` when it cannot be
    /// encoded; the host logs why.
    fn result(
        &self,
        selected: &TerminalSelection,
        attribution: Attribution,
    ) -> Option<(Completion<Self>, Recorded<Self>)>;
}

/// The typed result of one engine execution, before the attempt limit
/// applies.
#[derive(Debug, PartialEq)]
pub enum EngineOutcome {
    /// The engine produced a verdict and its breakdown.
    Completed(Retained<ExecutedOutcome>),
    /// A transient failure; the same execution and frozen input may be
    /// attempted again within the attempt budget.
    Retry(VerificationError),
    /// The host refused an input read or a hosted block at admission. That is
    /// backpressure from shared capacity, not a failure of this execution, so
    /// it waits and tries again without spending an attempt.
    Deferred(VerificationError),
    /// Every runnable step settled and the rest read deferred inputs not yet
    /// published or wait on undecided approval occurrences, both named here.
    /// The execution releases its compute and waits for the publication or
    /// decision, or its deadline.
    Parked(BTreeSet<SlotName>, Vec<ApprovalOccurrence>),
    /// A terminal failure that carries no verdict.
    Terminal(VerificationExecutionStatus, VerificationError),
}

impl EngineOutcome {
    /// Classify the graph failure `error` of `execution`.
    ///
    /// An expired deadline times out. An unplannable Verifier, an
    /// uncapturable actual value, an unavailable definition, or nonconforming
    /// evidence terminates `errored`. A stopped block task, an uncommitted
    /// checkpoint, unreadable evidence metadata, or a deferred not-yet-landed
    /// trace retries. A block refused process capacity defers. Steps waiting
    /// for unpublished deferred inputs or undecided approvals park.
    #[must_use]
    pub fn classify(execution: ExecutionId, error: EngineError) -> Self {
        if let EngineError::Waiting { inputs, approvals } = error {
            tracing::info!(execution_id = %execution, ?inputs, approvals = approvals.len(), "the verification waits for deferred inputs or approvals");
            return Self::Parked(inputs, approvals);
        }
        tracing::warn!(execution_id = %execution, %error, "the verification engine failed");
        match error {
            EngineError::DeadlineExceeded => Self::timed_out(),
            EngineError::Plan(_) => {
                Self::errored(VERIFIER_INVALID, "the Verifier cannot be planned")
            }
            EngineError::Capture(_) => Self::errored(
                RESULT_INVALID,
                "a requirement actual value cannot be captured",
            ),
            EngineError::Join(_) => Self::Retry(failure(
                EXECUTION_INTERRUPTED,
                "a verification block task stopped unexpectedly",
            )),
            EngineError::Busy(_) => Self::Deferred(failure(
                RUNTIME_BUSY,
                "a verification block was refused process capacity",
            )),
            EngineError::DefinitionUnavailable(reason) => {
                Self::errored(CAPABILITY_UNAVAILABLE, reason)
            }
            EngineError::InputInvalid(reason) | EngineError::InputTooLarge(reason) => {
                Self::errored(INPUT_INVALID, reason)
            }
            EngineError::EvidenceUnavailable(_) => Self::Retry(failure(
                EVIDENCE_UNAVAILABLE,
                "the verification evidence cannot be admitted now",
            )),
            EngineError::Checkpoint(_) => Self::Retry(failure(
                EXECUTION_INTERRUPTED,
                "a verification checkpoint cannot commit",
            )),
            EngineError::Waiting { inputs, approvals } => Self::Parked(inputs, approvals),
        }
    }

    /// A terminal `errored` failure with `code` and `message`.
    fn errored(code: &str, message: impl Into<String>) -> Self {
        Self::Terminal(VerificationExecutionStatus::Errored, failure(code, message))
    }

    /// The terminal failure of an execution past its deadline.
    fn timed_out() -> Self {
        Self::Terminal(
            VerificationExecutionStatus::TimedOut,
            failure(
                EXECUTION_TIMED_OUT,
                "the Verifier exceeded its execution deadline",
            ),
        )
    }
}

/// Why a host read of an execution's own records returned nothing to run on.
/// The host logs the cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadFailure {
    /// The input record, or a record it names, could not be read.
    InputUnreadable,
    /// The input record, or a record it names, is not visible yet.
    InputUnpublished {
        /// How long before the claim the execution was admitted.
        age: Duration,
    },
    /// The accepted evidence of a deferred input could not be read.
    EvidenceUnreadable,
    /// The decisions of recorded approvals could not be read.
    ApprovalsUnreadable,
    /// A source its pinned selection names could not be read whole.
    SourcesUnreadable,
    /// The process has no memory for what the read holds now.
    Busy,
}

impl From<ReadFailure> for EngineOutcome {
    /// An unreadable input record retries. One not visible yet defers for its
    /// first five minutes and retries afterwards, so a record that
    /// never publishes ends the execution instead of deferring it forever.
    /// Unreadable evidence, decisions or selected sources defer, and so does
    /// memory pressure.
    fn from(read: ReadFailure) -> Self {
        let unavailable = |message: &str| failure(EVIDENCE_UNAVAILABLE, message);
        match read {
            ReadFailure::InputUnreadable => {
                Self::Retry(unavailable("the execution's input record cannot be read"))
            }
            ReadFailure::InputUnpublished { age } => {
                let error = unavailable("the execution's input record is not visible yet");
                if age < PUBLICATION_BOUND {
                    Self::Deferred(error)
                } else {
                    Self::Retry(error)
                }
            }
            ReadFailure::EvidenceUnreadable => Self::Deferred(unavailable(
                "the execution's deferred evidence cannot be read now",
            )),
            ReadFailure::ApprovalsUnreadable => Self::Deferred(unavailable(
                "the execution's approval decisions cannot be read now",
            )),
            ReadFailure::SourcesUnreadable => Self::Deferred(unavailable(
                "the execution's selected sources cannot be read now",
            )),
            ReadFailure::Busy => Self::Deferred(failure(
                RUNTIME_BUSY,
                "process memory pressure pauses the execution's reads",
            )),
        }
    }
}

/// How an execution without a terminal decision returns to its queue.
#[derive(Debug, Clone, PartialEq)]
pub enum Requeue {
    /// Attempt it again within its attempt budget.
    Retry(VerificationError),
    /// Attempt it again soon without spending an attempt.
    Defer(VerificationError),
    /// It is parked in its state: claim it again after this delay, unless a
    /// publication or decision wakes it first, without spending an attempt.
    Park(Duration),
}

impl Requeue {
    /// How `execution` continues when its state cannot be used: state that
    /// cannot be read now, is in another format, is corrupt or was admitted
    /// for other Cards than the claim's target defers, and state whose change
    /// was not accepted retries. Corruption and other Cards are told apart
    /// only in the diagnostic log. None of them starts fresh.
    #[must_use]
    fn unusable(execution: ExecutionId, error: &StateError) -> Self {
        if !matches!(error, StateError::Busy) {
            tracing::warn!(execution_id = %execution, %error, "the execution state cannot be used");
        }
        match error {
            StateError::Busy => Self::Defer(failure(
                RUNTIME_BUSY,
                "process memory pressure pauses new executions",
            )),
            StateError::Unavailable(_) | StateError::Corrupt(_) | StateError::Mismatched => {
                Self::Defer(failure(
                    STATE_UNAVAILABLE,
                    "the execution state cannot be read or written now",
                ))
            }
            StateError::Incompatible(_) => Self::Defer(failure(
                STATE_INCOMPATIBLE,
                "the execution state is in a format this worker does not run",
            )),
            StateError::Stale => Self::Retry(failure(
                EXECUTION_INTERRUPTED,
                "the execution state change was not accepted",
            )),
        }
    }
}

/// What a claim that holds its execution's state decided.
#[derive(Debug, PartialEq)]
enum Ending {
    /// The execution's one terminal decision.
    Decided(Decision),
    /// Nothing terminal: how the execution is queued again.
    Undecided(Requeue),
}

/// How one claim ends.
enum ClaimEnd<W: ClaimRecording> {
    /// The claim holds this state. Its ending applies only once
    /// [`RunState::persisted`] accepts every change it depends on.
    Held(RunState<W>, Ending),
    /// The execution ends `errored` with no state record, because it has no
    /// SYSTEM principal or no identity to write one under.
    Unrecorded(VerificationError),
    /// The state could not be recovered, so nothing was decided or changed.
    Unrecovered(Requeue),
}

impl<T: Send + Sync> Claim<'_, T> {
    /// Drive this claim to its one settlement of `lease` and report what was
    /// committed.
    ///
    /// The claim [ends](Self::conclude) unless its lease is lost, which
    /// settles nothing, or the process abandons it, which releases it. A
    /// retryable failure of a stopping process releases too. An exhausted
    /// claim has no attempt to give back or spend, so it never releases,
    /// retries or defers: its lease expires into another exhausted claim,
    /// and a dependency that is unavailable now never ends it falsely.
    ///
    /// Losing the lease or being abandoned drops the graph at once, so
    /// nothing new starts. The host work it had already started belongs to
    /// this call, which returns or settles only once that work has ended, so
    /// the caller's execution capacity stays held until then.
    ///
    /// A settlement that fails is offered again with doubling waits until the
    /// lease is lost. The first offer is always made, so abandoned work,
    /// whose lease is no longer watched, is still released.
    ///
    /// Dropping the future leaves the execution to the lease's expiry, unless
    /// a settlement being committed already applied.
    ///
    /// # Errors
    /// Returns the queue's latest failure when the lease was lost before a
    /// settlement committed.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled.
    pub async fn run<H: ClaimHost<Target = T>>(
        self,
        host: &H,
        lease: &mut <H::Queue as VerificationQueue>::Lease,
    ) -> Result<Settled, <H::Queue as VerificationQueue>::Error> {
        let exhausted = self.facts.exhausted;
        let (lost, stop, abandon) = (self.lost.clone(), self.stop.clone(), self.abandon.clone());
        let work = HostWork::default();
        let ended = tokio::select! {
            biased;
            () = lost.cancelled() => None,
            ended = self.conclude(host, &work) => ended,
        };
        let ended = match ended {
            None if abandon.is_cancelled() => Some(ClaimSettlement::Release),
            Some(ClaimSettlement::Requeue(Requeue::Retry(_))) if stop.is_cancelled() => {
                Some(ClaimSettlement::Release)
            }
            ended => ended,
        };
        work.settle().await;
        let settlement = match ended {
            None => return Ok(Settled::Stale),
            Some(
                ClaimSettlement::Release
                | ClaimSettlement::Requeue(Requeue::Retry(_) | Requeue::Defer(_)),
            ) if exhausted => return Ok(Settled::Stale),
            Some(settlement) => settlement,
        };
        let mut pause = SETTLE_INITIAL;
        loop {
            let error = match H::Queue::settle(lease, &settlement).await {
                Ok(settled) => return Ok(settled),
                Err(error) => error,
            };
            tracing::warn!(%error, "a verification execution transaction failed; retrying while the lease holds");
            tokio::select! {
                () = lost.cancelled() => return Err(error),
                () = tokio::time::sleep(pause) => {}
            }
            pause = (pause * 2).min(SETTLE_MAX);
        }
    }

    /// The settlement this claim ends in once what it depends on is durable;
    /// `None` when its lease was lost first.
    ///
    /// The claim is [decided](Self::decide), then an accepted revision of its
    /// state must hold every change it made, whatever it ends in, so the next
    /// claim recovers them. A selected outcome is built once, releasing the
    /// decision's charge, and completes only once its result is durable;
    /// until then a later claim delivers the same selection again. A lease
    /// lost while the result is built delivers nothing.
    ///
    /// Host work the engine started and did not await is left to `work`.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled.
    async fn conclude<H: ClaimHost<Target = T>>(
        self,
        host: &H,
        work: &HostWork,
    ) -> Option<ClaimSettlement<Completion<H>>> {
        let tenant = self.facts.tenant;
        let lost = self.lost.clone();
        let errored =
            |error| ClaimSettlement::Terminate(VerificationExecutionStatus::Errored, error);
        let (state, ending) = match self.decide(host, work).await {
            ClaimEnd::Held(state, ending) => (state, ending),
            ClaimEnd::Unrecorded(error) => return Some(errored(error)),
            ClaimEnd::Unrecovered(requeue) => return Some(ClaimSettlement::Requeue(requeue)),
        };
        if let Err(error) = state.persisted().await {
            return (!lost.is_cancelled()).then(|| {
                ClaimSettlement::Requeue(Requeue::unusable(state.execution_id(), &error))
            });
        }
        let selected = match ending {
            Ending::Undecided(requeue) => return Some(ClaimSettlement::Requeue(requeue)),
            Ending::Decided(Decision::Failed(failure)) => {
                return Some(ClaimSettlement::Terminate(failure.status, failure.error));
            }
            Ending::Decided(Decision::Selected(selected)) => selected,
        };
        let built = host.result(&selected, state.attribution());
        // Building awaits nothing, so `run` cannot have seen a lease lost
        // meanwhile. Each later poll checks it before the delivery resumes.
        if lost.is_cancelled() {
            return None;
        }
        let Some((completion, result)) = built else {
            return Some(errored(failure(
                RESULT_INVALID,
                "the verification result cannot be encoded",
            )));
        };
        drop(selected);
        Some(if host.recording().deliver(tenant, result).await {
            ClaimSettlement::Complete(completion)
        } else {
            ClaimSettlement::Requeue(Requeue::Retry(failure(
                RESULT_UNDELIVERED,
                "Scribe did not accept the verification result",
            )))
        })
    }

    /// Decide how this claim ends through `host`.
    ///
    /// An execution without a SYSTEM principal errors with no state record.
    /// The state is then recovered by its recording's protocol, which may
    /// refuse a target its admission does not name, and a decision it already
    /// holds is the answer whether the target is refused,
    /// the attempts are exhausted or the deadline has passed. Otherwise a
    /// refused target ends with its own error, an exhausted claim errors, an
    /// execution past its deadline times out without dispatching anything,
    /// and the engine runs until the deadline. A verdict, a terminal failure
    /// or a retryable failure of the final attempt is decided. Host work the
    /// engine started and did not await is left to `work`.
    ///
    /// Never fails: every failure becomes the [`ClaimEnd`] it maps to.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled.
    async fn decide<H: ClaimHost<Target = T>>(
        self,
        host: &H,
        work: &HostWork,
    ) -> ClaimEnd<H::Recording> {
        let Self {
            facts,
            system,
            target,
            lost,
            ..
        } = self;
        let execution = facts.execution_id;
        let Some(system) = system else {
            return ClaimEnd::Unrecorded(match target {
                ClaimTarget::Ready { .. } => failure(
                    SYSTEM_PRINCIPAL_MISSING,
                    "the tenant has no SYSTEM principal to execute the Verifier as",
                ),
                ClaimTarget::Refused { error, .. } => {
                    tracing::warn!(execution_id = %execution, "the tenant has no SYSTEM principal; the failure is not recorded in the execution state");
                    error
                }
            });
        };
        let recording = host.recording();
        let cards = match &target {
            ClaimTarget::Ready {
                verifier, subject, ..
            } => Some((*verifier, *subject)),
            ClaimTarget::Refused { .. } => None,
        };
        let accepted = match recording.recover(host, &facts, system, cards).await {
            Ok(accepted) => accepted,
            Err(error) => return ClaimEnd::Unrecovered(Requeue::unusable(execution, &error)),
        };
        let (runnable, identity) = match target {
            ClaimTarget::Ready {
                target,
                spec,
                verifier,
                subject,
            } => (
                Ok((target, spec)),
                facts.identity(verifier.clone(), subject.clone()),
            ),
            ClaimTarget::Refused { error, cards } => {
                let held = accepted.state.identity.clone();
                let Some(identity) = held
                    .or_else(|| cards.map(|(verifier, subject)| facts.identity(verifier, subject)))
                else {
                    tracing::warn!(execution_id = %execution, "the execution's identity cannot be read; the failure is not recorded in the execution state");
                    return ClaimEnd::Unrecorded(error);
                };
                (Err(error), identity)
            }
        };
        let deadline = facts.deadline(runnable.as_ref().ok().map(|(_, spec)| *spec));
        let last_attempt = facts.attempt >= facts.max_attempts;
        let state = RunState::resume(
            recording,
            facts.tenant,
            facts.row(system, identity),
            accepted,
            deadline,
            lost,
        );
        let errored = |error: &VerificationError| {
            state
                .fail(VerificationExecutionStatus::Errored, error)
                .map(Ending::Decided)
        };
        let ending = if let Some(decision) = state.decision() {
            Ok(Ending::Decided(decision))
        } else {
            match &runnable {
                Err(error) => errored(error),
                Ok(_) if facts.exhausted => errored(&failure(
                    LEASE_EXPIRED,
                    "the execution's lease expired after its final attempt",
                )),
                Ok((target, spec)) => {
                    compute(host, system, target, spec, &state, work, last_attempt).await
                }
            }
        }
        .unwrap_or_else(|error| Ending::Undecided(Requeue::unusable(execution, &error)));
        ClaimEnd::Held(state, ending)
    }
}

/// Run `target`'s engine until `state`'s deadline and decide what its outcome
/// ends the attempt in, recording it in `state`.
///
/// Reaching the deadline drops the engine with its running blocks and times
/// the attempt out, but only once the host work those blocks started, left to
/// `work`, has settled, so no outcome is accepted while it still runs.
///
/// An execution whose history can hold nothing more fails here, whatever its
/// engine returned.
///
/// `last_attempt` is the one attempt-limit decision: it ends a retryable
/// failure, and tells the engine to judge an unlanded trace, not defer it.
///
/// # Errors
/// Returns [`StateError::Stale`] when the ending cannot be recorded because
/// the writer broke or lost its lease.
///
/// # Panics
/// Panics outside a Tokio runtime with time enabled.
async fn compute<H: ClaimHost>(
    host: &H,
    system: PrincipalId,
    target: &H::Target,
    spec: &VerifierSpec,
    state: &RunState<H::Recording>,
    work: &HostWork,
    last_attempt: bool,
) -> Result<Ending, StateError> {
    let started_at = Utc::now();
    state.declare(spec);
    let outcome = if state.deadline() <= Instant::now() {
        EngineOutcome::timed_out()
    } else {
        let shared = state.share();
        let outcome = timeout_at(
            state.deadline(),
            host.execute(target, system, &shared, work, !last_attempt),
        )
        .await
        .unwrap_or_else(|_| EngineOutcome::timed_out());
        work.settle().await;
        // Whatever stopped the engine, an execution that can record nothing
        // more would only stop there again.
        match outcome {
            EngineOutcome::Terminal(..) => outcome,
            _ if state.exhausted() => {
                EngineOutcome::Terminal(VerificationExecutionStatus::Errored, exhausted())
            }
            outcome => outcome,
        }
    };
    let decision = match outcome {
        EngineOutcome::Completed(mut outcome) => {
            // The input record owns the declared evidence; the outcome keeps
            // only the slots the engine added, whose originals its output
            // record stores.
            outcome
                .value
                .evidence
                .retain(|slot, _| !spec.inputs.contains_key(slot));
            state.select(outcome, started_at)?
        }
        EngineOutcome::Terminal(status, error) => state.fail(status, &error)?,
        EngineOutcome::Retry(error) if last_attempt => {
            state.fail(VerificationExecutionStatus::Errored, &error)?
        }
        EngineOutcome::Retry(error) => return Ok(Ending::Undecided(Requeue::Retry(error))),
        EngineOutcome::Deferred(error) => return Ok(Ending::Undecided(Requeue::Defer(error))),
        EngineOutcome::Parked(waiting, approvals) => {
            match park(host, system, state, waiting, approvals).await {
                Err(_) if state.exhausted() => {
                    state.fail(VerificationExecutionStatus::Errored, &exhausted())?
                }
                recheck => return Ok(Ending::Undecided(Requeue::Park(recheck?))),
            }
        }
    };
    Ok(Ending::Decided(decision))
}

/// Park `state` waiting for the deferred inputs `waiting` and the undecided
/// `approvals`, and return how long until its claim rechecks them.
///
/// A decision accepted while independent work still ran found the execution
/// running, so its wake changed nothing; such an execution continues at once.
/// Decisions that cannot be read now are read again by the recheck.
///
/// # Errors
/// Returns [`StateError::Stale`] once the writer broke or lost its lease.
///
/// # Panics
/// Panics outside a Tokio runtime when the change must start the state's
/// background flush.
async fn park<H: ClaimHost>(
    host: &H,
    system: PrincipalId,
    state: &RunState<H::Recording>,
    waiting: BTreeSet<SlotName>,
    approvals: Vec<ApprovalOccurrence>,
) -> Result<Duration, StateError> {
    let parked: Vec<_> = approvals
        .iter()
        .map(|occurrence| {
            (
                occurrence.step.clone(),
                occurrence.item,
                occurrence.iteration,
            )
        })
        .collect();
    state.wait(waiting, approvals)?;
    let decided = !parked.is_empty()
        && host
            .decisions(system, &state.approvals())
            .await
            .is_ok_and(|decided| parked.iter().any(|key| decided.contains_key(key)));
    Ok(if decided {
        Duration::ZERO
    } else {
        state
            .deadline()
            .saturating_duration_since(Instant::now())
            .min(PARK_RECHECK)
    })
}

/// The failure of an execution that recorded all its history can hold.
pub(crate) fn exhausted() -> VerificationError {
    failure(
        EXECUTION_EXHAUSTED,
        "the execution exceeds what one execution can record",
    )
}

/// An execution failure with a stable `code` and public `message`.
fn failure(code: &str, message: impl Into<String>) -> VerificationError {
    VerificationError {
        code: code.to_owned(),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests;
