use super::{
    AtomicUsize, DataTenantId, ForgeClaimStrategy, ForgeError, ForgeRewriteEvidenceRecord,
    ForgeTaskClaim, ForgeTaskStrategy, Mutex, Ordering,
};
use crate::forge::{Arc, AtomicBool, Uuid};

/// Observes successful durable task completion from supervised worker roles.
///
/// The observer is an optional test-support seam. It records only after the
/// production worker's claim execution returns success, so it cannot affect
/// scheduling, claim ownership, publication, or terminal transitions.
#[derive(Clone, Default)]
#[cfg(feature = "test-support")]
pub struct ForgeWorkerCompletionObserver {
    /// Ordered typed lifecycle events recorded by production scheduler and worker owners.
    pub(super) lifecycle_events: Arc<Mutex<Vec<ForgeLifecycleEvent>>>,
    /// Number of supervised execution attempts observed after their durable path returned.
    pub(super) attempts: Arc<AtomicUsize>,
    /// Errors returned by supervised execution attempts in observation order.
    pub(super) returned_errors: Arc<Mutex<Vec<String>>>,
    /// Typed unsettled-output evidence carried by each returned error.
    ///
    /// Index-aligned with [`Self::returned_errors`]. An entry is `None` when
    /// the returned failure was not a [`ForgeError::RewriteUnsettled`], and
    /// otherwise holds the attempt-global possible-output set exactly as the
    /// wrapper carried it. Retaining it typed is what lets a refusal scenario
    /// assert the exact object identities a failed attempt left behind instead
    /// of matching the wrapper's rendered text.
    ///
    /// Compiled only under `test-support`: retaining the wrapper's outputs is
    /// diagnostic evidence for refusal scenarios, so a default production build
    /// neither holds the vector nor clones an unsettled attempt's paths into it.
    #[cfg(feature = "test-support")]
    pub(super) returned_unsettled:
        Arc<Mutex<Vec<Option<Vec<crate::forge::managed::ForgeUnsettledOutput>>>>>,
    /// Publication evidence each admitted rewrite attempt produced, in order.
    ///
    /// Compiled only under `test-support`. Recorded at the production dispatch
    /// boundary once managed execution has produced the immutable evidence and
    /// before publication consumes it, so a journey can compare a landed
    /// snapshot's fingerprint properties against the attempt's own values
    /// without recomputing a fingerprint or reading a persisted column that
    /// does not carry them.
    #[cfg(feature = "test-support")]
    pub(super) rewrite_evidence: Arc<Mutex<Vec<ForgeRewriteEvidenceRecord>>>,
    /// Durable task identities whose attempt was released unresolved, in order.
    ///
    /// Compiled only under `test-support`. An attempt that cannot account for
    /// one of its operations writes nothing durable, so a journey that must
    /// sequence itself after that release — before lapsing the claim lease the
    /// successor recovers from — has no durable row to poll. This is that
    /// signal, appended after the release has already completed.
    #[cfg(feature = "test-support")]
    pub(super) released_attempts: Arc<Mutex<Vec<Uuid>>>,
    /// Number of successful task executions observed after their durable path returned.
    pub(super) completed: Arc<AtomicUsize>,
    /// Stable production worker identities that completed each observed task.
    pub(super) completed_workers: Arc<Mutex<Vec<Uuid>>>,
    /// Durable task identities completed in the same order as observed workers.
    pub(super) completed_tasks: Arc<Mutex<Vec<Uuid>>>,
    /// Strategies completed in the same order as the observed workers.
    pub(super) completed_strategies: Arc<Mutex<Vec<ForgeClaimStrategy>>>,
    /// Wakeup used by deterministic role-topology journeys.
    pub(super) ready: Arc<tokio::sync::Notify>,
    /// Unit-test seam around the notification-registration boundary.
    #[cfg(test)]
    pub(super) registration_gate: Arc<Mutex<Option<CompletionObserverRegistrationGate>>>,
    /// Integration-test barrier that holds supervised workers after their first claim.
    #[cfg(feature = "test-support")]
    pub(super) claim_gate: Arc<Mutex<Option<Arc<CompletionObserverClaimGate>>>>,
    /// One-shot supervised-worker loss seam after a durable claim.
    #[cfg(feature = "test-support")]
    pub(super) abandon_next_claim: Arc<AtomicBool>,
    /// Whether the one-shot loss seam has stopped a supervised worker.
    #[cfg(feature = "test-support")]
    pub(super) abandoned_claim: Arc<AtomicBool>,
    /// Exact durable identity of the worker claim stopped by the loss seam.
    #[cfg(feature = "test-support")]
    pub(super) abandoned_identity: Arc<Mutex<Option<(Uuid, Uuid, Uuid)>>>,
    /// Wakeup for topology tests waiting for the durable claim to be abandoned.
    #[cfg(feature = "test-support")]
    pub(super) abandoned_ready: Arc<tokio::sync::Notify>,
    /// One-shot passive barrier after the next supervised attempt returns.
    #[cfg(feature = "test-support")]
    pub(super) pause_after_next_attempt: Arc<AtomicBool>,
    /// Whether a returned attempt is currently held at the passive barrier.
    #[cfg(feature = "test-support")]
    pub(super) attempt_paused: Arc<AtomicBool>,
    /// Wakeup for tests waiting until the returned attempt is held.
    #[cfg(feature = "test-support")]
    pub(super) attempt_pause_ready: Arc<tokio::sync::Notify>,
    /// Release for the one returned attempt held by the passive barrier.
    #[cfg(feature = "test-support")]
    pub(super) attempt_pause_release: Arc<tokio::sync::Notify>,
    /// Tenant table whose planned task alone trips the returned-attempt barrier.
    ///
    /// `None` lets any attempt trip it. A server also runs Forge work for
    /// tables the test does not own, such as each tenant's audit log, so a
    /// barrier aimed at one table must not be consumed by that work.
    #[cfg(feature = "test-support")]
    pub(super) attempt_hold_table: Arc<Mutex<Option<(DataTenantId, String)>>>,
    /// One-shot passive barrier after the next managed rewrite handoff exists.
    #[cfg(feature = "test-support")]
    pub(super) pause_after_next_handoff: Arc<AtomicBool>,
    /// Whether a completed handoff is currently held at the passive barrier.
    #[cfg(feature = "test-support")]
    pub(super) handoff_paused: Arc<AtomicBool>,
    /// Wakeup for tests waiting until the completed handoff is held.
    #[cfg(feature = "test-support")]
    pub(super) handoff_pause_ready: Arc<tokio::sync::Notify>,
    /// Release for the one completed handoff held by the passive barrier.
    #[cfg(feature = "test-support")]
    pub(super) handoff_pause_release: Arc<tokio::sync::Notify>,
    /// One-shot passive barrier after the next rewrite's live-operation settlement.
    #[cfg(feature = "test-support")]
    pub(super) pause_after_next_rewrite_settlement: Arc<AtomicBool>,
    /// Whether a rewrite is currently held after its live-operation settlement.
    #[cfg(feature = "test-support")]
    pub(super) rewrite_settlement_paused: Arc<AtomicBool>,
    /// Wakeup for tests waiting until the settled rewrite is held.
    #[cfg(feature = "test-support")]
    pub(super) rewrite_settlement_pause_ready: Arc<tokio::sync::Notify>,
    /// Release for the one rewrite held after its live-operation settlement.
    #[cfg(feature = "test-support")]
    pub(super) rewrite_settlement_pause_release: Arc<tokio::sync::Notify>,
    /// One-shot injected failure of the next healthy-worker registration.
    #[cfg(feature = "test-support")]
    pub(super) fail_next_registration: Arc<AtomicBool>,
    /// One-shot injected failure of the next recovery-predicate query.
    #[cfg(feature = "test-support")]
    pub(super) fail_next_recovery_predicate: Arc<AtomicBool>,
    /// Count of slot joins fully processed by the production parent.
    #[cfg(feature = "test-support")]
    pub(super) joined_slots: Arc<AtomicUsize>,
    /// Notifies tests that a secondary result has reached parent error selection.
    #[cfg(feature = "test-support")]
    pub(super) joined_slot_ready: Arc<tokio::sync::Notify>,
    /// One-shot pause before post-fatal durable telemetry observation.
    #[cfg(feature = "test-support")]
    pub(super) hold_next_fatal_observation: Arc<AtomicBool>,
    /// Whether the fatal slot is waiting to observe its durable result.
    #[cfg(feature = "test-support")]
    pub(super) fatal_observation_paused: Arc<AtomicBool>,
    /// Notifies tests that fatal observation has reached its gate.
    #[cfg(feature = "test-support")]
    pub(super) fatal_observation_ready: Arc<tokio::sync::Notify>,
    /// Releases the original fatal slot to finish required observation.
    #[cfg(feature = "test-support")]
    pub(super) fatal_observation_resume: Arc<tokio::sync::Notify>,
    /// One-shot injected failure of the next cancelled-claim release.
    #[cfg(feature = "test-support")]
    pub(super) fail_next_cancelled_claim_release: Arc<AtomicBool>,
    /// One-shot injected failure of the next execution-failure settlement.
    #[cfg(feature = "test-support")]
    pub(super) fail_next_failure_settlement: Arc<AtomicBool>,
    /// One-shot passive barrier after a dispatch decides its terminal transition.
    #[cfg(feature = "test-support")]
    pub(super) pause_after_next_settlement: Arc<AtomicBool>,
    /// Whether a decided dispatch is currently held at that barrier.
    #[cfg(feature = "test-support")]
    pub(super) settlement_paused: Arc<AtomicBool>,
    /// Wakeup for tests waiting until the decided dispatch is held.
    #[cfg(feature = "test-support")]
    pub(super) settlement_pause_ready: Arc<tokio::sync::Notify>,
    /// Release for the one decided dispatch held by the barrier.
    #[cfg(feature = "test-support")]
    pub(super) settlement_pause_release: Arc<tokio::sync::Notify>,
}

/// Typed causal evidence from the production Forge scheduler and worker owners.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(feature = "test-support")]
pub enum ForgeLifecycleEvent {
    /// A fenced scheduler atomically enqueued the eligible inputs.
    Planned {
        /// Durable task identity assigned by the acknowledged enqueue transaction.
        task_id: Uuid,
        /// Tenant whose durable demand was acknowledged.
        tenant: DataTenantId,
        /// Physical table identity used by the scheduler.
        table: String,
        /// Sorted eligible published input identities carried by the durable plan.
        inputs: Vec<String>,
    },
    /// A production worker durably claimed one task.
    Claimed {
        /// Durable task identity claimed from `PostgreSQL`.
        task_id: Uuid,
        /// Production worker owner written into the claim.
        worker_id: Uuid,
    },
    /// The production rewrite path returned exact committed evidence.
    Rewritten {
        /// Durable task whose production dispatch returned rewrite evidence.
        task_id: Uuid,
        /// Exact planned input cardinality consumed by the rewrite.
        input_count: usize,
    },
    /// Catalog evidence names the committed replacement snapshot.
    CatalogCommitted {
        /// Durable task associated with the catalog evidence.
        task_id: Uuid,
        /// Committed Iceberg snapshot named by the production evidence.
        snapshot_id: i64,
    },
    /// The production worker returned after the durable terminal transition.
    Terminal {
        /// Durable task whose terminal path returned successfully.
        task_id: Uuid,
        /// Production worker that completed the terminal transition.
        worker_id: Uuid,
    },
}

/// Test-only barriers that pin the observer's race-sensitive wait boundary.
#[cfg(all(test, feature = "test-support"))]
#[derive(Clone)]
pub(super) struct CompletionObserverRegistrationGate {
    /// Signals that a waiter has registered its notification future.
    pub(super) registered: Arc<tokio::sync::Barrier>,
    /// Holds that waiter until the test records the racing completion.
    pub(super) release: Arc<tokio::sync::Barrier>,
}

/// Test-only coordination state that lets every role claim independent work before execution.
#[cfg(feature = "test-support")]
pub(super) struct CompletionObserverClaimGate {
    /// Number of claims the topology test must observe before releasing execution.
    pub(super) expected: usize,
    /// Number of supervised workers paused after a successful durable claim.
    pub(super) claimed: AtomicUsize,
    /// Signals that all expected workers have independently claimed work.
    pub(super) ready: tokio::sync::Notify,
    /// Releases all paused workers to execute their own claimed tasks.
    pub(super) release: tokio::sync::Notify,
    /// Whether the test has released the barrier.
    ///
    /// The paused workers wait on this rather than on the claim count. A
    /// rendezvous of `expected` workers reports itself through `ready`, but the
    /// pause itself ends only when the test says so, so a single supervised
    /// worker can be held after its durable claim exactly like a pair can.
    pub(super) released: AtomicBool,
}

#[cfg(feature = "test-support")]
impl ForgeWorkerCompletionObserver {
    /// Create an empty completion observer for one shared Forge worker topology.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Arm a one-shot failure of the next healthy-worker registration.
    ///
    /// A worker that cannot record itself healthy has no durable identity to
    /// claim under, so the startup boundary must be reachable in a test without
    /// a production configuration field. Consumed by the first registration
    /// that observes it, which is what lets the same worker respawn and recover.
    pub fn fail_next_registration(&self) {
        self.fail_next_registration.store(true, Ordering::Release);
    }

    /// Consume the armed one-shot registration failure, if any.
    #[must_use]
    pub(super) fn take_registration_failure(&self) -> bool {
        self.fail_next_registration.swap(false, Ordering::AcqRel)
    }

    /// Arm a one-shot failure of the next recovery-predicate query.
    ///
    /// The predicate is the last thing standing between recovery and published
    /// readiness, so a failure there must leave the worker unready rather than
    /// optimistically ready.
    pub fn fail_next_recovery_predicate(&self) {
        self.fail_next_recovery_predicate
            .store(true, Ordering::Release);
    }

    /// Consume the armed one-shot recovery-predicate failure, if any.
    #[must_use]
    pub(super) fn take_recovery_predicate_failure(&self) -> bool {
        self.fail_next_recovery_predicate
            .swap(false, Ordering::AcqRel)
    }

    /// Arm a one-shot failure of the next cancelled-claim release.
    ///
    /// A shutdown that cannot drain its own claim leaves durable state this
    /// owner still holds, so it must report the failure rather than exit clean.
    pub fn fail_next_cancelled_claim_release(&self) {
        self.fail_next_cancelled_claim_release
            .store(true, Ordering::Release);
    }

    /// Consume the armed one-shot cancelled-claim-release failure, if any.
    #[must_use]
    pub(super) fn take_cancelled_claim_release_failure(&self) -> bool {
        self.fail_next_cancelled_claim_release
            .swap(false, Ordering::AcqRel)
    }

    /// Arm a one-shot failure of the next execution-failure settlement.
    ///
    /// A failed attempt whose durable settlement cannot commit leaves its claim
    /// with an owner that cannot prove what it did, which is the worker's
    /// runtime fatal path: it must close readiness, claim nothing more, and
    /// leave the claim for expiry recovery by a successor.
    pub fn fail_next_failure_settlement(&self) {
        self.fail_next_failure_settlement
            .store(true, Ordering::Release);
    }

    /// Returns whether the armed settlement failure has not been consumed yet.
    #[must_use]
    pub fn failure_settlement_failure_armed(&self) -> bool {
        self.fail_next_failure_settlement.load(Ordering::Acquire)
    }

    /// Consume the armed one-shot settlement failure, if any.
    #[must_use]
    pub(super) fn take_failure_settlement_failure(&self) -> bool {
        self.fail_next_failure_settlement
            .swap(false, Ordering::AcqRel)
    }

    /// Return the number of successful worker executions observed so far.
    #[must_use]
    pub fn completed(&self) -> usize {
        self.completed.load(Ordering::Acquire)
    }

    /// Return typed lifecycle events in production-owner publication order.
    #[must_use]
    pub fn lifecycle_events(&self) -> Vec<ForgeLifecycleEvent> {
        self.lifecycle_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Wait until the typed lifecycle stream satisfies `predicate`.
    pub async fn wait_for_lifecycle(
        &self,
        predicate: impl Fn(&[ForgeLifecycleEvent]) -> bool,
    ) -> Vec<ForgeLifecycleEvent> {
        loop {
            let notified = self.ready.notified();
            let events = self.lifecycle_events();
            if predicate(&events) {
                return events;
            }
            notified.await;
        }
    }

    /// Record one scheduler- or worker-owned lifecycle transition.
    pub(crate) fn record_lifecycle(&self, event: ForgeLifecycleEvent) {
        self.lifecycle_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event);
        self.ready.notify_waiters();
    }

    /// Return the number of supervised execution attempts that have returned.
    ///
    /// Unlike [`Self::completed`], this includes failed and cancelled attempts.
    /// It is passive lifecycle evidence for deterministic failure-boundary tests.
    #[must_use]
    pub fn attempts(&self) -> usize {
        self.attempts.load(Ordering::Acquire)
    }

    /// Return errors observed after supervised execution attempts returned.
    ///
    /// Successful attempts do not add an entry, so this remains passive
    /// diagnostic evidence rather than a second completion ledger.
    #[must_use]
    pub fn returned_errors(&self) -> Vec<String> {
        self.returned_errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Return the typed unsettled-output evidence each returned error carried.
    ///
    /// Index-aligned with [`Self::returned_errors`]: entry `i` is `Some` only
    /// when that attempt ended as [`ForgeError::RewriteUnsettled`], in which
    /// case it is the exact possible-output set the wrapper preserved. Passive
    /// diagnostic evidence; recording it cannot affect any durable transition.
    ///
    /// Available only under `test-support`, alongside the field it reads: the
    /// default production surface of this observer does not expose it.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn returned_unsettled_outputs(
        &self,
    ) -> Vec<Option<Vec<crate::forge::managed::ForgeUnsettledOutput>>> {
        self.returned_unsettled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Record one admitted rewrite attempt's publication evidence.
    ///
    /// Passive: the record is appended after the evidence already exists and
    /// is never read by any durable path, so it cannot affect scheduling,
    /// publication, or settlement.
    #[cfg(feature = "test-support")]
    pub(crate) fn record_rewrite_evidence_for_test(&self, record: ForgeRewriteEvidenceRecord) {
        self.rewrite_evidence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(record);
        self.ready.notify_waiters();
    }

    /// Return the publication evidence every admitted rewrite attempt produced.
    ///
    /// Ordered by observation. A journey selects the entry whose identities
    /// match the snapshot it is inspecting rather than assuming a position,
    /// because one pod legitimately runs rewrites for several tables.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn rewrite_evidence_for_test(&self) -> Vec<ForgeRewriteEvidenceRecord> {
        self.rewrite_evidence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Record that one attempt was released to durable recovery unresolved.
    ///
    /// Passive: appended once the release has finished closing its local
    /// heartbeat and fence, and never read by any durable path.
    #[cfg(feature = "test-support")]
    pub(crate) fn record_released_attempt_for_test(&self, task_id: Uuid) {
        self.released_attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(task_id);
        self.ready.notify_waiters();
    }

    /// Return the durable tasks whose attempt was released unresolved.
    ///
    /// Ordered by observation, and repeated when the same task is released by
    /// more than one attempt.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn released_attempts_for_test(&self) -> Vec<Uuid> {
        self.released_attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Return the stable worker identities that completed observed tasks.
    ///
    /// The sequence preserves completion order and may contain repeated owners
    /// when a single worker completes multiple durable tasks.
    #[must_use]
    pub fn completed_workers(&self) -> Vec<Uuid> {
        self.completed_workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Return durable task identities in supervised completion order.
    #[must_use]
    pub fn completed_tasks(&self) -> Vec<Uuid> {
        self.completed_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Return completed task strategies in completion order.
    #[must_use]
    pub fn completed_strategies(&self) -> Vec<ForgeClaimStrategy> {
        self.completed_strategies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Wait until at least `expected` successful executions have completed.
    ///
    /// Callers own any timeout because a test's expected durable work count is
    /// specific to its fixture. The atomic read precedes notification waiting,
    /// and the notification registration precedes the read, preventing a
    /// completion that races at either boundary from being lost.
    pub async fn wait_for_at_least(&self, expected: usize) {
        loop {
            let notified = self.ready.notified();
            #[cfg(test)]
            self.pause_after_registration_for_test().await;
            if self.completed() >= expected {
                return;
            }
            notified.await;
        }
    }

    /// Wait until at least `expected` supervised execution attempts have returned.
    ///
    /// Callers own any timeout. Notification registration precedes the atomic
    /// read so an attempt return cannot be lost at the wait boundary.
    pub async fn wait_for_attempts_at_least(&self, expected: usize) {
        loop {
            let notified = self.ready.notified();
            if self.attempts() >= expected {
                return;
            }
            notified.await;
        }
    }

    /// Hold the next supervised attempt after its production execution returns.
    ///
    /// The barrier is passive: claim, execution, durable transitions, and the
    /// returned result are unchanged. Tests use it only to stop the worker
    /// before its next claim after observing a failure boundary.
    #[cfg(feature = "test-support")]
    pub fn hold_after_next_attempt_for_test(&self) {
        self.arm_attempt_hold(None);
    }

    /// Hold the next supervised attempt of a task planned for one tenant table.
    ///
    /// Identical to [`Self::hold_after_next_attempt_for_test`] except that
    /// attempts of tasks planned for any other table return without tripping
    /// the barrier. The table is the attempt's own durable task table, so an
    /// attempt of a task another observer planned, such as a successor's
    /// retry, is held too.
    #[cfg(feature = "test-support")]
    pub fn hold_after_next_table_attempt_for_test(&self, tenant: DataTenantId, table: &str) {
        self.arm_attempt_hold(Some((tenant, table.to_owned())));
    }

    /// Arm the one-shot returned-attempt barrier with an optional table filter.
    #[cfg(feature = "test-support")]
    pub(super) fn arm_attempt_hold(&self, table: Option<(DataTenantId, String)>) {
        *self
            .attempt_hold_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = table;
        self.attempt_paused.store(false, Ordering::Release);
        self.pause_after_next_attempt.store(true, Ordering::Release);
    }

    /// Wait until the armed returned-attempt barrier is holding the worker.
    #[cfg(feature = "test-support")]
    pub async fn wait_for_held_attempt_for_test(&self) {
        loop {
            let notified = self.attempt_pause_ready.notified();
            if self.attempt_paused.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Release the worker held after its returned production attempt.
    #[cfg(feature = "test-support")]
    pub fn release_held_attempt_for_test(&self) {
        self.attempt_pause_release.notify_one();
    }

    /// Hold the next managed rewrite once its handoff and outputs exist.
    ///
    /// The barrier is passive and sits after managed execution produced the
    /// five-field handoff and before publication reacquires authoritative
    /// metadata. It never manufactures a handoff, changes a verdict, skips IO,
    /// publishes, or settles: a held rewrite resumes into exactly the same
    /// production decisions it would have taken without the barrier. Tests use
    /// it to mutate real publication authority through its own owner while the
    /// rewrite is provably past execution and provably before validation.
    #[cfg(feature = "test-support")]
    pub fn hold_after_next_rewrite_handoff_for_test(&self) {
        self.handoff_paused.store(false, Ordering::Release);
        self.pause_after_next_handoff.store(true, Ordering::Release);
    }

    /// Wait until the armed post-handoff barrier is holding one rewrite.
    #[cfg(feature = "test-support")]
    pub async fn wait_for_held_rewrite_handoff_for_test(&self) {
        loop {
            let notified = self.handoff_pause_ready.notified();
            if self.handoff_paused.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Release the one rewrite held after its managed handoff.
    #[cfg(feature = "test-support")]
    pub fn release_held_rewrite_handoff_for_test(&self) {
        self.handoff_pause_release.notify_one();
    }

    /// Hold the next rewrite once its live-operation settlement barrier passed.
    ///
    /// The barrier is passive and sits after the attempt reconciled every live
    /// operation on its table — recovering or resetting what a released
    /// attempt left — and before managed planning reads the table. It never
    /// changes a reconciliation verdict, skips IO, plans, or settles: a held
    /// rewrite resumes into exactly the decisions it would have taken without
    /// the barrier. Tests use it to observe a successor's recovery as durable
    /// and then stop the worker before any new effect exists.
    #[cfg(feature = "test-support")]
    pub fn hold_after_next_rewrite_settlement_for_test(&self) {
        self.rewrite_settlement_paused
            .store(false, Ordering::Release);
        self.pause_after_next_rewrite_settlement
            .store(true, Ordering::Release);
    }

    /// Wait until the armed post-settlement rewrite barrier is holding one rewrite.
    #[cfg(feature = "test-support")]
    pub async fn wait_for_held_rewrite_settlement_for_test(&self) {
        loop {
            let notified = self.rewrite_settlement_pause_ready.notified();
            if self.rewrite_settlement_paused.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Release the one rewrite held after its live-operation settlement.
    #[cfg(feature = "test-support")]
    pub fn release_held_rewrite_settlement_for_test(&self) {
        self.rewrite_settlement_pause_release.notify_one();
    }

    /// Hold the next snapshot expiration that decided its terminal transition.
    ///
    /// The barrier is passive and sits immediately after the dispatch returned
    /// a decided terminal and before the worker reads shutdown, joins the
    /// claim heartbeat, or commits that transition. Holding there changes only
    /// fixture timing: it lets a test make a concurrent shutdown provably
    /// precede the worker's own settlement.
    #[cfg(feature = "test-support")]
    pub fn hold_after_next_terminal_decision_for_test(&self) {
        self.settlement_paused.store(false, Ordering::Release);
        self.pause_after_next_settlement
            .store(true, Ordering::Release);
    }

    /// Wait until the armed terminal-decision barrier is holding one dispatch.
    #[cfg(feature = "test-support")]
    pub async fn wait_for_held_terminal_decision_for_test(&self) {
        loop {
            let notified = self.settlement_pause_ready.notified();
            if self.settlement_paused.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Release the one dispatch held after its terminal decision.
    #[cfg(feature = "test-support")]
    pub fn release_held_terminal_decision_for_test(&self) {
        self.settlement_pause_release.notify_one();
    }

    /// Wait until successful tasks have been completed by `expected` distinct workers.
    ///
    /// Callers own any timeout because the task count and role topology are
    /// fixture-specific. The wait uses the same pre-registered notification
    /// pattern as [`Self::wait_for_at_least`], so a completion cannot be lost
    /// between the identity check and sleeping.
    pub async fn wait_for_distinct_workers_at_least(&self, expected: usize) {
        loop {
            let notified = self.ready.notified();
            if self
                .completed_workers()
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                >= expected
            {
                return;
            }
            notified.await;
        }
    }

    /// Wait until `expected` completed tasks use an exact strategy.
    ///
    /// The count advances only after the worker's terminal durable path
    /// returns, making this a causal publication gate for role-topology tests.
    pub async fn wait_for_strategy_at_least(&self, strategy: ForgeTaskStrategy, expected: usize) {
        loop {
            let notified = self.ready.notified();
            if self
                .completed_strategies()
                .into_iter()
                .filter(|completed| *completed == ForgeClaimStrategy::Known(strategy))
                .count()
                >= expected
            {
                return;
            }
            notified.await;
        }
    }

    /// Waits until the parent has processed the requested number of slot joins.
    /// Callers bound this diagnostic wait and cancel spawned work on timeout.
    pub async fn wait_for_joined_slots_for_test(&self, expected: usize) {
        loop {
            let notified = self.joined_slot_ready.notified();
            if self.joined_slots.load(Ordering::Acquire) >= expected {
                return;
            }
            notified.await;
        }
    }

    /// Holds the next fatal result immediately before durable telemetry observation.
    pub fn hold_before_fatal_observation_for_test(&self) {
        self.fatal_observation_paused
            .store(false, Ordering::Release);
        self.hold_next_fatal_observation
            .store(true, Ordering::Release);
    }

    /// Waits for the fatal observation gate; callers bound and cancel their work.
    pub async fn wait_for_fatal_observation_for_test(&self) {
        loop {
            let notified = self.fatal_observation_ready.notified();
            if self.fatal_observation_paused.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Releases fatal observation without changing its durable result or error.
    pub fn release_fatal_observation_for_test(&self) {
        self.fatal_observation_resume.notify_one();
    }

    /// Parks one fatal slot until the test permits its telemetry read to proceed.
    pub(super) async fn pause_fatal_observation_for_test(&self) {
        if self
            .hold_next_fatal_observation
            .swap(false, Ordering::AcqRel)
        {
            self.fatal_observation_paused.store(true, Ordering::Release);
            self.fatal_observation_ready.notify_waiters();
            self.fatal_observation_resume.notified().await;
        }
    }

    /// Hold supervised workers after a durable claim until `expected` roles participate.
    ///
    /// This is a test-support-only deterministic topology seam. It observes a
    /// claim that the production SQL path has already persisted, then delays
    /// only the test fixture's execution timing; it does not change claim
    /// fairness, ownership, task state, or publication behavior.
    #[cfg(feature = "test-support")]
    pub fn hold_after_claims_for_test(&self, expected: usize) {
        *self
            .claim_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(Arc::new(CompletionObserverClaimGate {
                expected,
                claimed: AtomicUsize::new(0),
                ready: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                released: AtomicBool::new(false),
            }));
    }

    /// Wait until the configured number of supervised workers have claimed work.
    ///
    /// # Panics
    ///
    /// Panics when no claim gate was configured by
    /// [`Self::hold_after_claims_for_test`].
    #[cfg(feature = "test-support")]
    pub async fn wait_for_claims_for_test(&self) {
        let gate = self
            .claim_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .expect("claim gate must be configured before waiting");
        loop {
            let notified = gate.ready.notified();
            if gate.claimed.load(Ordering::Acquire) >= gate.expected {
                return;
            }
            notified.await;
        }
    }

    /// Release every supervised worker paused by the configured claim gate.
    ///
    /// # Panics
    ///
    /// Panics when no claim gate was configured by
    /// [`Self::hold_after_claims_for_test`].
    #[cfg(feature = "test-support")]
    pub fn release_claims_for_test(&self) {
        let gate = self
            .claim_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .expect("claim gate must be configured before release");
        gate.released.store(true, Ordering::Release);
        gate.release.notify_waiters();
    }

    /// Make one supervised worker stop after it durably claims work.
    ///
    /// The persisted claim is deliberately not changed. Another real worker
    /// must reclaim it after the normal lease expiry, exercising production
    /// durable recovery instead of a test-only execution path.
    #[cfg(feature = "test-support")]
    pub fn abandon_next_claim_for_test(&self) {
        self.abandoned_claim.store(false, Ordering::Release);
        *self
            .abandoned_identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.abandon_next_claim.store(true, Ordering::Release);
    }

    /// Wait until a supervised worker has stopped after its durable claim.
    #[cfg(feature = "test-support")]
    pub async fn wait_for_abandoned_claim_for_test(&self) {
        while !self.abandoned_claim.load(Ordering::Acquire) {
            self.abandoned_ready.notified().await;
        }
    }

    /// Return the task, attempt, and owner identity of the stopped worker claim.
    ///
    /// # Panics
    ///
    /// Panics when the loss seam has not stopped a worker claim.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn abandoned_claim_identity_for_test(&self) -> (Uuid, Uuid, Uuid) {
        self.abandoned_identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .expect("abandoned worker claim identity must be recorded")
    }

    /// Record one successful production worker execution after its durable path returns.
    pub(crate) fn record(&self, worker: Uuid, task_id: Uuid, strategy: ForgeClaimStrategy) {
        self.completed_workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(worker);
        self.completed_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(task_id);
        self.completed_strategies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(strategy);
        self.completed.fetch_add(1, Ordering::AcqRel);
        self.ready.notify_waiters();
    }

    /// Record that one supervised execution path returned to its worker loop.
    pub(super) fn record_attempt(&self, error: Option<&ForgeError>) {
        if let Some(error) = error {
            self.returned_errors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(error.to_string());
            // Test-support only: the typed retention below is the sole place
            // an unsettled attempt's output paths are cloned, so a default
            // production build performs none of that work.
            #[cfg(feature = "test-support")]
            self.returned_unsettled
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(match error {
                    ForgeError::RewriteUnsettled {
                        possible_outputs, ..
                    } => Some(possible_outputs.clone()),
                    _ => None,
                });
        }
        self.attempts.fetch_add(1, Ordering::AcqRel);
        self.ready.notify_waiters();
    }

    /// Pause once after an armed supervised attempt of `task_id` has fully returned.
    ///
    /// When the barrier carries a table filter, an attempt whose task was not
    /// planned for that tenant table leaves the barrier armed and returns.
    #[cfg(feature = "test-support")]
    pub(super) async fn pause_after_attempt_for_test(&self, tenant: DataTenantId, table: &str) {
        if !self.pause_after_next_attempt.load(Ordering::Acquire) {
            return;
        }
        let filter = self
            .attempt_hold_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some((held_tenant, held_table)) = filter
            && (held_tenant != tenant || held_table != table)
        {
            return;
        }
        if !self.pause_after_next_attempt.swap(false, Ordering::AcqRel) {
            return;
        }
        self.attempt_paused.store(true, Ordering::Release);
        self.attempt_pause_ready.notify_waiters();
        self.attempt_pause_release.notified().await;
        self.attempt_paused.store(false, Ordering::Release);
    }

    /// Pause once after an armed rewrite passed its live-operation settlement.
    #[cfg(feature = "test-support")]
    pub(super) async fn pause_after_rewrite_settlement_for_test(&self) {
        if !self
            .pause_after_next_rewrite_settlement
            .swap(false, Ordering::AcqRel)
        {
            return;
        }
        self.rewrite_settlement_paused
            .store(true, Ordering::Release);
        self.rewrite_settlement_pause_ready.notify_waiters();
        self.rewrite_settlement_pause_release.notified().await;
        self.rewrite_settlement_paused
            .store(false, Ordering::Release);
    }

    /// Pause once after an armed managed rewrite handoff exists.
    #[cfg(feature = "test-support")]
    pub(super) async fn pause_after_handoff_for_test(&self) {
        if !self.pause_after_next_handoff.swap(false, Ordering::AcqRel) {
            return;
        }
        self.handoff_paused.store(true, Ordering::Release);
        self.handoff_pause_ready.notify_waiters();
        self.handoff_pause_release.notified().await;
        self.handoff_paused.store(false, Ordering::Release);
    }

    /// Pause once after an armed dispatch decided its terminal transition.
    #[cfg(feature = "test-support")]
    pub(super) async fn pause_after_terminal_decision_for_test(&self) {
        if !self
            .pause_after_next_settlement
            .swap(false, Ordering::AcqRel)
        {
            return;
        }
        self.settlement_paused.store(true, Ordering::Release);
        self.settlement_pause_ready.notify_waiters();
        self.settlement_pause_release.notified().await;
        self.settlement_paused.store(false, Ordering::Release);
    }

    /// Observe one persisted claim and pause until the test releases the barrier.
    ///
    /// The claim itself is already durable when this runs, so the pause changes
    /// only the fixture's execution timing, never claim fairness, ownership,
    /// task state, or publication behavior.
    #[cfg(feature = "test-support")]
    pub(super) async fn pause_after_claim_for_test(&self) {
        let gate = self
            .claim_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(gate) = gate else {
            return;
        };
        let claimed = gate.claimed.fetch_add(1, Ordering::AcqRel) + 1;
        if claimed >= gate.expected {
            gate.ready.notify_waiters();
        }
        loop {
            let notified = gate.release.notified();
            if gate.released.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Consume the one-shot abandoned-claim seam after the durable claim is visible.
    #[cfg(feature = "test-support")]
    pub(super) fn abandon_claim_for_test(&self, claim: &ForgeTaskClaim, owner: Uuid) -> bool {
        if self.abandon_next_claim.swap(false, Ordering::AcqRel) {
            let attempt = claim
                .attempt_id
                .expect("persisted abandoned Forge claim must carry an attempt");
            *self
                .abandoned_identity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some((claim.task_id, attempt, owner));
            self.abandoned_claim.store(true, Ordering::Release);
            self.abandoned_ready.notify_waiters();
            true
        } else {
            false
        }
    }

    /// Pause a unit-test waiter after notification registration and before its read.
    #[cfg(test)]
    pub(super) async fn pause_after_registration_for_test(&self) {
        let gate = self
            .registration_gate
            .lock()
            .expect("completion-observer registration gate lock must not be poisoned")
            .clone();
        if let Some(gate) = gate {
            gate.registered.wait().await;
            gate.release.wait().await;
        }
    }

    /// Install deterministic barriers for one unit-test registration race.
    #[cfg(test)]
    pub(super) fn install_registration_gate_for_test(
        &self,
        registered: Arc<tokio::sync::Barrier>,
        release: Arc<tokio::sync::Barrier>,
    ) {
        *self
            .registration_gate
            .lock()
            .expect("completion-observer registration gate lock must not be poisoned") =
            Some(CompletionObserverRegistrationGate {
                registered,
                release,
            });
    }
}
