//! The batched queue writer of acknowledged Verifier executions.
//!
//! Every queued execution, a caller's submission, a scheduled or group
//! candidate or a reserved pull-request execution, is submitted through
//! [`vala_verify::VerificationEngine::submit_history`], which stages its
//! input's history on the Scribe outbox with its [`Queued`] admission; once
//! Scribe acknowledges every frame, and only then, `SubmissionQueue` stages it
//! here as [`Acknowledged`] work without waiting. No execution is runnable
//! before that acknowledgement. The generic [`Outbox`]
//! owns the bounded queue, per-lane batching, retry with backoff, and
//! shutdown; [`SubmissionSink`] is its one durable write. Each tenant's work
//! is spread over [`SubmissionSink::LANES`] lanes that commit concurrently;
//! every submission under one idempotency key shares a lane, and every
//! scheduled and group candidate of a tenant shares lane 0, so their
//! retries, conflicts, and source transitions are decided in arrival order. Each write is one tenant transaction: submissions resolve
//! each distinct target through [`VerifierCardCache::resolve`], the one read
//! route every Verifier execution shares, and are accepted through
//! [`VerifierExecutionQueue::accept_submissions`]; candidates are admitted
//! with their frozen identities through
//! [`VerifierExecutionQueue::accept_scheduled`] and
//! [`VerifierExecutionQueue::accept_grouped`], which move the expected
//! cursor or consume the selected pending activity in the same transaction.
//! A scheduled occurrence that was already decided and whose execution has
//! left the queue is handed back to its producer, which looks it up in what was
//! published, and is never admitted again;
//! pull-request executions, reserved before their inputs were staged, are
//! made due with their acknowledged input selected through
//! [`VerifierExecutionQueue::activate_pull_requests`].
//! Replay, idempotency conflicts, and refusals are decided there, so a
//! repeated batch accepts nothing twice. The writer grants no authority: each
//! execution runs under the authority accepted or frozen with it. Losses
//! are counted in `outbox_events_lost_total{outbox="verifier_submissions"}`.
//! A commit that queued a new execution notifies [`SubmissionSink::accepted`],
//! which wakes this process's idle Verifier runner instead of leaving the
//! execution to its poll interval. A caller's submission carries an
//! [`AdmissionReply`] answered with its outcome only after that commit, so
//! acknowledgement follows recoverable admission; a submission lost before
//! it commits drops its reply unanswered.
//!
//! A batch whose commit PostgreSQL refused is written again. One whose commit
//! reply was lost may have been admitted, so its submissions are never
//! written or decided again: each keeps the [`Decision`] that commit carried.
//! The retry only looks for the executions those decisions need, answers the
//! ones it finds as first decided, replays and conflicts included, and drops
//! the reply of the rest, whose execution may still have run and been removed.
//! The batch's other work replays under its producers' own fences.
//!
//! The supplied input of a grouped, keyed submission is source activity only
//! once its execution is published, because a key's other attempts stage
//! inputs that never count. The writer publishes that version itself after
//! the commit, on the [`Confirmation`] slot the submission reserved.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use std::sync::Mutex;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;

use uuid::Uuid;
use vala_verify::{ClaimSettlement, Settled, VerificationQueue};
use wyrd_runtime::outbox::{LossReason, Outbox, OutboxLimits, OutboxSink, Reservation, count_lost};
use wyrd_server_outbox::{InputActivity, ScribeSink};
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::ExecutionId;
use wyrd_sql::queries::verification_settlement::Completion;
use wyrd_sql::queries::verifier_executions::{
    Admission, EnqueueOutcome, GroupActivity, PendingLifecycle, SubmissionOutcome,
    VerifierExecutionQueue,
};
use wyrd_sql::{SqlError, TenantConn, WyrdPostgres};

use super::cache::{Db, VerifierCardCache};
use super::control::service::staging_full;
#[cfg(any(test, feature = "test-support"))]
use super::fault::Hold;
use super::group_commit::CommitError;
use super::runner::{HostedLease, LateRelease, VerifierRunner, lifecycle_write};
use super::scheduler::InFlight;
#[cfg(feature = "bench")]
use super::telemetry::{record_admissions, withdraw_admissions};

/// One queued execution whose input Scribe acknowledged, or one refused
/// before it had any.
///
/// Constructed only by `SubmissionQueue::admit`, which the verification
/// engine calls once Scribe acknowledges the input or for a refused
/// submission that records none, so the queue writer admits nothing runnable
/// whose inputs are not durable.
#[derive(Debug)]
pub struct Acknowledged {
    /// The admission.
    queued: Queued,
    /// What a commit whose outcome may be unknown decided for this submission;
    /// `None` until one is sent, or once PostgreSQL proved it rolled back.
    decision: Mutex<Option<Arc<Decision>>>,
}

/// What one sent commit decided for a submission, which is never decided
/// again unless that commit is proven rolled back.
#[derive(Debug)]
struct Decision {
    /// The caller's answer once the decision is known to stand.
    outcome: SubmissionOutcome,
    /// The execution the same commit wrote that `outcome` names: finding it
    /// proves the commit. `None` when the decision wrote nothing and names
    /// only what was already committed, so it stands either way.
    needs: Option<ExecutionId>,
    /// The version that commit admitted this submission as, when it carries a
    /// [`Confirmation`]: the execution may move on before the commit is known,
    /// and only its admission confirms the input.
    admitted: Option<PendingLifecycle>,
}

impl Acknowledged {
    /// The acknowledged admission and its producer claim.
    #[must_use]
    pub const fn queued(&self) -> &Queued {
        &self.queued
    }

    /// Record what is known of this submission's commit.
    fn record(&self, decision: Option<Decision>) {
        *self
            .decision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = decision.map(Arc::new);
    }

    /// What an earlier commit, not proven rolled back, decided.
    fn decision(&self) -> Option<Arc<Decision>> {
        self.decision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Publish the version this submission was admitted as, once its commit is
    /// known, so Scribe's acknowledgement of it schedules the activity of the
    /// [`Confirmation`] it carries, if any.
    ///
    /// The lifecycle publisher may offer the same version, under the same
    /// batch identity, or already a later one; Scribe keeps one of each, and
    /// only this one makes the activity.
    fn confirm(&self, tenant: DataTenantId) {
        let decision = self.decision();
        let admitted = decision.as_ref().and_then(|sent| sent.admitted.as_ref());
        let (Some(admitted), Some(confirmation)) = (admitted, &self.queued.confirmation) else {
            return;
        };
        let activity = InputActivity::new(&confirmation.activity, 1);
        // An admission has no result, so it names no SYSTEM principal.
        if let Some((write, _acknowledged)) =
            lifecycle_write(tenant, None, admitted, None, Some(activity))
        {
            confirmation.slot.stage(tenant, write);
        }
    }
}

/// The verification engine's queue: the process submission outbox, and the
/// durable queue the process's [`VerifierRunner`] claims from and settles.
pub(crate) struct SubmissionQueue {
    /// The writer acknowledged executions are staged on.
    outbox: Arc<SubmissionOutbox>,
}

impl SubmissionQueue {
    /// The queue over `outbox`.
    pub(crate) const fn new(outbox: Arc<SubmissionOutbox>) -> Self {
        Self { outbox }
    }
}

impl VerificationQueue for SubmissionQueue {
    type Reservation = Reservation<SubmissionSink>;
    type Admission = Queued;
    type Lease = HostedLease;
    type Late<'a> = LateRelease<'a>;
    type Completion = Completion;
    type Error = CommitError;
    type Worker = VerifierRunner;

    /// Reserve one outbox slot.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`] when the outbox's
    /// reserved share is full.
    fn reserve(&self) -> Result<Reservation<SubmissionSink>, WyrdError> {
        self.outbox.reserve(1).map_err(staging_full)
    }

    /// Stage `queued` on its reserved slot for the tenant's next batch.
    fn admit(reserved: Reservation<SubmissionSink>, tenant: DataTenantId, queued: Queued) {
        let decision = Mutex::default();
        reserved.stage(tenant, Acknowledged { queued, decision });
    }

    /// Settle the claimed execution in one tenant transaction fenced by its
    /// lease token.
    ///
    /// # Errors
    /// Returns [`CommitError`] when the transaction, or the group commit
    /// holding the completion, fails.
    ///
    /// # Panics
    /// As [`HostedLease::settle`].
    async fn settle(
        lease: &mut HostedLease,
        settlement: &ClaimSettlement<Completion>,
    ) -> Result<Settled, CommitError> {
        lease.settle(settlement).await
    }

    /// Drive `runner` through the shared claim loop.
    ///
    /// # Panics
    /// As [`VerifierRunner::run_claims`].
    async fn run_claims(&self, runner: &Arc<VerifierRunner>, stop: CancellationToken) {
        runner.run_claims(stop).await;
    }

    /// Renew `runner`'s leases on the PostgreSQL clock, publish the lifecycle
    /// versions the queue committed, and remove the settled jobs it no longer
    /// needs.
    ///
    /// # Panics
    /// As [`VerifierRunner::run_renewals`].
    async fn run_renewals(&self, runner: &VerifierRunner, stop: CancellationToken) {
        runner.run_renewals(stop).await;
    }

    /// Release the late claim in one tenant transaction fenced by its lease
    /// token.
    ///
    /// # Errors
    /// As [`Self::settle`].
    ///
    /// # Panics
    /// As [`LateRelease::settle`].
    async fn release(late: Self::Late<'_>) -> Result<Settled, CommitError> {
        late.settle().await
    }
}

/// Wyrd pool connections the queue writer holds at once across every
/// tenant, and the lanes of each tenant; one busy tenant may use all of them.
const SUBMISSION_WRITER_CONNECTIONS: usize = 4;

/// Most acknowledged submissions the process holds unqueued at once. A
/// submission reserves its slot here before its inputs are staged, so the
/// Scribe acknowledgement never hands off into a full outbox.
const SUBMISSION_CAPACITY: usize = 16_384;

/// The process outbox of acknowledged submissions: the generic outbox over
/// [`SubmissionSink`].
pub type SubmissionOutbox = Outbox<SubmissionSink>;

/// One queued execution staged with its input record: the admission its
/// acknowledgement authorizes and, for a scheduled or group candidate, the
/// producer's in-flight claim on its source, held until the admission is
/// written or lost.
#[derive(Debug, Clone)]
pub struct Queued {
    /// The execution to admit.
    pub admission: Admission,
    /// The producer's claim on the candidate's due occurrence or group, which
    /// also hands a replayed occurrence back to it;
    /// `None` for a submission.
    pub claim: Option<Arc<InFlight>>,
    /// Where a caller's submission, or the pull-request delivery awaiting
    /// its reserved execution, learns its committed outcome; `None` for a
    /// scheduled or group candidate, which no caller awaits.
    pub reply: Option<AdmissionReply>,
    /// The source activity a keyed submission's input makes once its
    /// execution is published; `None` for every other execution, whose input
    /// needs no confirming or makes none.
    pub confirmation: Option<Confirmation>,
}

/// The group source activity of one keyed submission's supplied input, with
/// the Scribe slot its confirming lifecycle version is published on, reserved
/// before the input was staged.
#[derive(Debug, Clone)]
pub struct Confirmation {
    /// The activity.
    pub(crate) activity: GroupActivity,
    /// The slot.
    pub(crate) slot: Arc<Reservation<ScribeSink>>,
}

/// The one-shot answer to a caller awaiting its submission's durable
/// admission.
///
/// Clones share one sender, so the Scribe write holding the staged input and
/// the acknowledged queue item answer the same caller. The caller sees the
/// committed [`SubmissionOutcome`], or a closed channel once every holder of
/// an unwritten submission is dropped, or its admission stays unknown.
#[derive(Debug, Clone)]
pub struct AdmissionReply(Arc<Mutex<Option<oneshot::Sender<SubmissionOutcome>>>>);

impl AdmissionReply {
    /// A reply and the receiver its caller awaits.
    #[must_use]
    pub fn channel() -> (Self, oneshot::Receiver<SubmissionOutcome>) {
        let (sender, receiver) = oneshot::channel();
        (Self(Arc::new(Mutex::new(Some(sender)))), receiver)
    }

    /// Answer the caller with its committed outcome; a later answer, or one
    /// to a caller that stopped waiting, is ignored.
    fn send(&self, outcome: SubmissionOutcome) {
        let sender = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(sender) = sender {
            let _gone = sender.send(outcome);
        }
    }

    /// Close the caller's channel unanswered, because whether its submission
    /// was admitted cannot be told.
    fn abandon(&self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

/// Queue destination of the outbox: one tenant's submissions, one
/// transaction.
pub struct SubmissionSink {
    /// Wyrd Postgres owner each tenant write opens its transaction through.
    postgres: WyrdPostgres,
    /// The durable execution queue the submissions are accepted into.
    queue: VerifierExecutionQueue,
    /// The process's verification target resolution, shared with direct
    /// verify and the runner through [`Self::verifier_cards`].
    verifier_cards: Arc<VerifierCardCache>,
    /// Notified once per commit that queued at least one new execution; it
    /// stores a single notification while no claim loop waits.
    accepted: Arc<Notify>,
    /// Test-only hold of the next committed batch before anyone is answered.
    #[cfg(any(test, feature = "test-support"))]
    answers: Mutex<Option<Hold>>,
    /// Test-only loss of the reply of the next committed candidate batch.
    #[cfg(any(test, feature = "test-support"))]
    lose_reply: AtomicBool,
    /// Test-only loss of the reply of the next committed submission batch.
    #[cfg(any(test, feature = "test-support"))]
    lose_submission_reply: AtomicBool,
}

impl SubmissionSink {
    /// Start the process submission outbox over `postgres`.
    ///
    /// # Panics
    /// Panics when called outside a Tokio runtime, because the writer task is
    /// spawned immediately.
    #[must_use]
    pub fn outbox(postgres: WyrdPostgres) -> Arc<SubmissionOutbox> {
        Outbox::new(
            Self {
                postgres,
                queue: VerifierExecutionQueue::default(),
                verifier_cards: Arc::default(),
                accepted: Arc::new(Notify::new()),
                #[cfg(any(test, feature = "test-support"))]
                answers: Mutex::default(),
                #[cfg(any(test, feature = "test-support"))]
                lose_reply: AtomicBool::default(),
                #[cfg(any(test, feature = "test-support"))]
                lose_submission_reply: AtomicBool::default(),
            },
            SUBMISSION_WRITER_CONNECTIONS,
            OutboxLimits {
                items: SUBMISSION_CAPACITY,
                // Each submission is bounded by the verification input
                // limits, so the item limit bounds this outbox's memory.
                bytes: usize::MAX,
            },
        )
    }

    /// Hold the next batch after its transaction commits and before any of its
    /// callers is answered, until the returned [`Hold`] is released.
    #[cfg(any(test, feature = "test-support"))]
    pub fn hold_next_answers(&self) -> Hold {
        let hold = Hold::default();
        *self
            .answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hold.clone());
        hold
    }

    /// Report the next batch holding a scheduled or group candidate as failed
    /// once its transaction committed, as a lost commit reply does, so the
    /// outbox offers it again.
    #[cfg(any(test, feature = "test-support"))]
    pub fn lose_next_candidate_reply(&self) {
        self.lose_reply.store(true, Ordering::SeqCst);
    }

    /// Whether [`Self::lose_next_candidate_reply`] is still armed.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn loses_candidate_reply(&self) -> bool {
        self.lose_reply.load(Ordering::SeqCst)
    }

    /// Report the next batch that queued a caller's submission as failed once its
    /// transaction committed, as a connection lost during the commit does. A
    /// [`Hold`] armed by [`Self::hold_next_answers`] is waited at first.
    #[cfg(any(test, feature = "test-support"))]
    pub fn lose_next_submission_reply(&self) {
        self.lose_submission_reply.store(true, Ordering::SeqCst);
    }

    /// Whether [`Self::lose_next_submission_reply`] is still armed.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn loses_submission_reply(&self) -> bool {
        self.lose_submission_reply.load(Ordering::SeqCst)
    }

    /// Wait at a [`Hold`] armed by [`Self::hold_next_answers`], disarming it.
    #[cfg(any(test, feature = "test-support"))]
    async fn wait_answers(&self) {
        let armed = self
            .answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(hold) = armed {
            hold.wait().await;
        }
    }

    /// The signal notified after each commit that queued a new execution,
    /// which the Verifier runner's claim loop waits on while idle.
    #[must_use]
    pub fn accepted(&self) -> Arc<Notify> {
        Arc::clone(&self.accepted)
    }

    /// The lane of one queued execution. A keyed submission's lane is the
    /// hash of its (subject, actor, key), so every request under one key is
    /// decided in arrival order; an unkeyed one has no order to keep and
    /// hashes its execution ID. Scheduled and group candidates share lane 0,
    /// so a tenant's background admissions are admitted in arrival order and
    /// batched together, with one writer moving their cursors and pending
    /// rows at a time.
    pub(crate) fn admission_lane(admission: &Admission) -> u64 {
        let Admission::Submitted(submission) = admission else {
            return 0;
        };
        let mut hasher = DefaultHasher::new();
        match &submission.key {
            Some(key) => {
                let attribution = submission.authority.attribution();
                (
                    attribution.sub_principal_id,
                    attribution.act_principal_id,
                    &key.key,
                )
                    .hash(&mut hasher);
            }
            None => submission.execution_id.hash(&mut hasher),
        }
        hasher.finish()
    }

    /// The current lifecycle version of each of `ids` the queue holds, by
    /// execution, in one statement; nothing is read for none.
    ///
    /// # Errors
    /// Returns the database error when the read fails.
    async fn current(
        &self,
        conn: &mut TenantConn<'_>,
        ids: &[ExecutionId],
    ) -> Result<HashMap<ExecutionId, PendingLifecycle>, SqlError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let current = self.queue.current_lifecycles(conn, ids).await;
        let rows = current.map_err(SqlError::Query)?.rows;
        Ok(rows
            .into_iter()
            .map(|row| (row.execution_id, row))
            .collect())
    }

    /// Confirm and answer each of `items`, whose commit reply was lost, as it
    /// was first decided, when that decision needs no execution or one the
    /// queue holds, and abandon the rest: a missing execution may have been
    /// admitted, finished and removed, so nothing is written again nor called
    /// refused.
    fn answer_unresolved(
        tenant: DataTenantId,
        current: &HashMap<ExecutionId, PendingLifecycle>,
        items: &[(&Acknowledged, Arc<Decision>)],
    ) {
        for (item, decision) in items {
            let reply = item.queued().reply.as_ref();
            if let Some(id) = decision.needs.filter(|id| !current.contains_key(id)) {
                if let Some(reply) = reply {
                    reply.abandon();
                }
                count_lost::<Self>(1, LossReason::Rejected);
                tracing::warn!(%tenant, execution_id = %id, "a submission's commit reply was lost and the execution it was decided by is not queued; its admission is unknown");
                continue;
            }
            item.confirm(tenant);
            if let Some(reply) = reply {
                reply.send(decision.outcome);
            }
        }
    }

    /// The target resolution this writer refuses submissions through, which
    /// the process shares as `VerificationState::verifier_cards`.
    #[must_use]
    pub fn verifier_cards(&self) -> Arc<VerifierCardCache> {
        Arc::clone(&self.verifier_cards)
    }
}

impl OutboxSink for SubmissionSink {
    /// One queued execution, staged once Scribe acknowledged its input
    /// record and written into its tenant's execution queue.
    type Item = Acknowledged;
    /// The Postgres failure of one tenant batch; the outbox retries the
    /// batch, which writes no submission whose commit may have succeeded.
    type Error = SqlError;
    /// The outbox name in logs, metrics, and `Debug` output.
    const NAME: &'static str = "verifier_submissions";

    /// Wyrd pool connections the writer holds per tenant at once.
    const LANES: usize = SUBMISSION_WRITER_CONNECTIONS;

    /// See [`Self::admission_lane`].
    fn lane(item: &Acknowledged) -> u64 {
        Self::admission_lane(&item.queued().admission)
    }

    /// Admit `items` into the tenant's queue in one transaction and commit
    /// it.
    ///
    /// Submissions are accepted after their targets resolve; scheduled and
    /// then group candidates are admitted, each in binding order, with their
    /// frozen identities, moving the expected cursor or consuming the
    /// selected pending activity; reserved
    /// pull-request executions are activated, and each awaiting delivery is
    /// answered accepted after the commit, a replay included. A replayed
    /// scheduled candidate is handed back through its producer's claim, with
    /// its live execution if the queue has one, without waiting. A refused or
    /// conflicting item is logged; a refused submission settled `errored` in
    /// the same transaction, so its status says why, and a conflicting one, or
    /// one naming a Card the tenant does not hold, wrote nothing. A submission
    /// left unresolved by an earlier attempt is answered as that attempt decided
    /// it, or abandoned and counted lost when the queue does not hold the
    /// execution that would prove it.
    /// When any execution was newly admitted, [`SubmissionSink::accepted`] is
    /// notified after the commit, a latency hint only: every runner finds
    /// committed work by polling the queue.
    ///
    /// # Errors
    /// Returns the connection, write, or commit failure; the outbox retries
    /// the batch, which replays every item that did commit. A submission is
    /// decided again only after a failure that proves the commit rolled back or
    /// was never sent.
    ///
    /// # Cancellation
    /// The outbox's shutdown deadline may drop this future mid-write.
    /// Cancelled before `commit` is sent, the transaction rolls back and no
    /// execution exists; cancelled while `commit` resolves, the executions
    /// may already be durable. Either way the outbox counts the batch lost.
    #[tracing::instrument(name = "verification.submissions", skip_all)]
    async fn write(
        &self,
        tenant: DataTenantId,
        _slice: Uuid,
        items: &[Acknowledged],
    ) -> Result<(), SqlError> {
        let mut submissions = Vec::new();
        let mut submitted = Vec::new();
        let mut unresolved = Vec::new();
        let mut scheduled = Vec::new();
        let mut grouped = Vec::new();
        let mut pull_requests = Vec::new();
        let mut pull_request_replies = Vec::new();
        for item in items {
            match &item.queued().admission {
                Admission::Submitted(submission) => {
                    if let Some(decision) = item.decision() {
                        unresolved.push((item, decision));
                        continue;
                    }
                    submissions.push(submission.clone());
                    submitted.push(item);
                }
                Admission::Scheduled(admission) => {
                    scheduled.push((admission, item.queued().claim.as_ref()));
                }
                Admission::Grouped(admission) => grouped.push(admission),
                Admission::PullRequest(admission) => {
                    pull_requests
                        .extend(admission.input.map(|input| (admission.execution_id, input)));
                    pull_request_replies.push(item.queued().reply.as_ref());
                }
            }
        }
        scheduled.sort_by_key(|(admission, _)| admission.binding_id);
        let mut conn = self.postgres.tenant_conn(tenant).await?;
        let mut refusals = HashMap::new();
        for submission in &submissions {
            let request = &submission.request;
            let pair = (
                request.verifier_card_uid.as_uuid(),
                request.card_uid.as_uuid(),
            );
            if refusals.contains_key(&pair) {
                continue;
            }
            if let Err(refusal) = self
                .verifier_cards
                .resolve(
                    Db::Conn(conn.transaction()),
                    tenant,
                    &request.verifier_card_uid,
                    &request.card_uid,
                )
                .await?
            {
                refusals.insert(pair, refusal);
            }
        }
        let outcomes = self
            .queue
            .accept_submissions(&mut conn, &submissions, &refusals)
            .await
            .map_err(SqlError::Query)?
            .outcome;
        let occurrences: Vec<_> = scheduled.iter().map(|(admission, _)| *admission).collect();
        let mut admitted = self
            .queue
            .accept_scheduled(&mut conn, &occurrences)
            .await
            .map_err(SqlError::Query)?
            .outcome;
        let selections = self.queue.accept_grouped(&mut conn, &grouped).await;
        admitted.extend(selections.map_err(SqlError::Query)?.outcome);
        let activated = self
            .queue
            .activate_pull_requests(&mut conn, &pull_requests)
            .await
            .map_err(SqlError::Query)?;
        // The executions this transaction wrote a row for.
        let written: HashSet<_> = submissions
            .iter()
            .zip(&outcomes)
            .filter(|(_, outcome)| {
                matches!(
                    outcome,
                    SubmissionOutcome::Accepted | SubmissionOutcome::Refused(_)
                )
            })
            .map(|(submission, _)| submission.execution_id)
            .collect();
        let read: Vec<_> = submissions
            .iter()
            .zip(&submitted)
            .filter(|(submission, item)| {
                item.queued().confirmation.is_some() && written.contains(&submission.execution_id)
            })
            .map(|(submission, _)| submission.execution_id)
            .chain(unresolved.iter().filter_map(|(_, decision)| decision.needs))
            .collect();
        let mut current = self.current(&mut conn, &read).await?;
        // Recorded before the commit is sent, so neither its lost reply nor an
        // unwinding write leaves a submission to be decided twice.
        for ((submission, item), outcome) in submissions.iter().zip(&submitted).zip(&outcomes) {
            let named = match outcome {
                SubmissionOutcome::Accepted | SubmissionOutcome::Refused(_) => {
                    Some(submission.execution_id)
                }
                SubmissionOutcome::Replayed(original)
                | SubmissionOutcome::Conflict { original } => Some(*original),
                SubmissionOutcome::TargetNotFound => None,
            };
            item.record(Some(Decision {
                outcome: *outcome,
                needs: named.filter(|id| written.contains(id)),
                admitted: current.remove(&submission.execution_id),
            }));
        }
        #[cfg(feature = "bench")]
        let queued: Vec<ExecutionId> = submissions
            .iter()
            .zip(&outcomes)
            .filter(|(_, outcome)| matches!(outcome, SubmissionOutcome::Accepted))
            .map(|(submission, _)| submission.execution_id)
            .chain(admitted.iter().filter_map(|outcome| match outcome {
                EnqueueOutcome::Enqueued(execution) => Some(*execution),
                _ => None,
            }))
            .chain(activated.iter().copied())
            .collect();
        #[cfg(feature = "bench")]
        record_admissions(queued.iter().copied());
        let committed = conn.commit().await;
        #[cfg(any(test, feature = "test-support"))]
        let committed = if committed.is_ok()
            && !written.is_empty()
            && self.lose_submission_reply.swap(false, Ordering::SeqCst)
        {
            self.wait_answers().await;
            let lost = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
            Err(SqlError::TxFailed(lost.into()))
        } else {
            committed
        };
        if let Err(error) = committed {
            if error.proves_rollback() {
                #[cfg(feature = "bench")]
                withdraw_admissions(queued);
                for item in &submitted {
                    item.record(None);
                }
            }
            return Err(error);
        }
        #[cfg(any(test, feature = "test-support"))]
        self.wait_answers().await;
        for item in &submitted {
            item.confirm(tenant);
        }
        Self::answer_unresolved(tenant, &current, &unresolved);
        #[cfg(any(test, feature = "test-support"))]
        if !admitted.is_empty() && self.lose_reply.swap(false, Ordering::SeqCst) {
            let lost = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
            return Err(SqlError::Query(lost.into()));
        }
        if outcomes
            .iter()
            .any(|outcome| matches!(outcome, SubmissionOutcome::Accepted))
            || admitted
                .iter()
                .any(|outcome| matches!(outcome, EnqueueOutcome::Enqueued(_)))
            || !activated.is_empty()
        {
            self.accepted.notify_one();
        }
        for ((submission, item), outcome) in submissions.iter().zip(submitted).zip(outcomes) {
            match &outcome {
                SubmissionOutcome::Accepted | SubmissionOutcome::Replayed(_) => {}
                SubmissionOutcome::Conflict { original } => tracing::info!(
                    %tenant,
                    execution_id = %submission.execution_id,
                    %original,
                    "submission conflicts with an earlier request under its idempotency key"
                ),
                SubmissionOutcome::Refused(refusal) => tracing::info!(
                    %tenant,
                    execution_id = %submission.execution_id,
                    code = %refusal.error().code,
                    "submission refused"
                ),
                SubmissionOutcome::TargetNotFound => tracing::info!(
                    %tenant,
                    execution_id = %submission.execution_id,
                    "submission names a Card the tenant does not hold"
                ),
            }
            if let Some(reply) = &item.queued().reply {
                reply.send(outcome);
            }
        }
        for reply in pull_request_replies.into_iter().flatten() {
            reply.send(SubmissionOutcome::Accepted);
        }
        let candidates = scheduled
            .iter()
            .map(|(admission, _)| admission.job.execution_id)
            .chain(grouped.iter().map(|admission| admission.job.execution_id));
        for (execution_id, outcome) in candidates.zip(&admitted) {
            if let EnqueueOutcome::Refused(refusal) = outcome {
                tracing::info!(
                    %tenant,
                    %execution_id,
                    code = %refusal.error().code,
                    "scheduled or group candidate refused at admission"
                );
            }
        }
        for ((admission, claim), outcome) in scheduled.iter().zip(&admitted) {
            let live = match outcome {
                EnqueueOutcome::AlreadyEnqueued(live) => Some(*live),
                EnqueueOutcome::Unresolved => None,
                EnqueueOutcome::Enqueued(_) | EnqueueOutcome::Refused(_) => continue,
            };
            if let Some(claim) = claim {
                claim.replayed(tenant, admission, live);
            }
        }
        Ok(())
    }
}

/// `count` submissions of one caller, keyed `key-{n % keys}` when `keys`
/// is set and unkeyed otherwise.
///
/// # Panics
/// Panics if a fresh `UUIDv7` is rejected as a Card UID or a request
/// fails to canonicalize.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn test_submissions(
    count: usize,
    keys: Option<usize>,
) -> Vec<wyrd_sql::queries::verifier_executions::Submission> {
    use std::collections::BTreeMap;
    use wyrd_runtime::AcceptedAuthority;
    use wyrd_runtime::permission::PermissionSet;
    use wyrd_runtime::principal::{Principal, PrincipalId, PrincipalKind};
    use wyrd_spec::ids::CardUid;
    use wyrd_spec::verification::execution::VerificationRequest;
    use wyrd_sql::queries::verifier_executions::Submission;

    let caller = Principal::new(
        PrincipalId::new(Uuid::now_v7()),
        PrincipalKind::Service,
        DataTenantId::new_v7(),
        PermissionSet::default(),
    );
    (0..count)
        .map(|position| {
            let request = VerificationRequest {
                verifier_card_uid: CardUid::from_uuid(Uuid::now_v7()).expect("v7 Card UID"),
                card_uid: CardUid::from_uuid(Uuid::now_v7()).expect("v7 Card UID"),
                run_id: None,
                group_id: None,
                inputs: BTreeMap::new(),
                execution_route_overrides: BTreeMap::new(),
                deployment_environment: None,
            };
            let key = keys.map(|keys| format!("key-{}", position % keys));
            Submission::new(
                AcceptedAuthority::new(&caller, &[]).expect("authority accepts"),
                request,
                None,
                key,
            )
            .expect("request canonicalizes")
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    //! How submissions are spread over the writer's lanes.

    use super::{test_submissions as submissions, *};

    /// Every submission under one (subject, actor, key) shares a lane, so
    /// its retries and conflicts are decided in arrival order, while distinct
    /// keys and unkeyed submissions spread over every lane.
    ///
    /// # Panics
    /// Panics when one key's submissions are split across lanes or either
    /// population misses a lane.
    #[test]
    fn one_keys_submissions_share_a_lane() {
        let lanes = SubmissionSink::LANES as u64;
        let mut homes: HashMap<String, u64> = HashMap::new();
        let mut keyed_lanes = HashSet::new();
        for submission in submissions(1_024, Some(63)) {
            let lane =
                SubmissionSink::admission_lane(&Admission::Submitted(submission.clone())) % lanes;
            let key = submission.key.as_ref().expect("keyed").key.clone();
            assert_eq!(*homes.entry(key).or_insert(lane), lane, "a key was split");
            keyed_lanes.insert(lane);
        }
        let unkeyed_lanes: HashSet<u64> = submissions(1_024, None)
            .iter()
            .map(|submission| {
                SubmissionSink::admission_lane(&Admission::Submitted(submission.clone())) % lanes
            })
            .collect();
        assert_eq!(keyed_lanes.len(), SubmissionSink::LANES);
        assert_eq!(unkeyed_lanes.len(), SubmissionSink::LANES);
    }
}

/// The writer over real queue rows, with every producer in one tenant batch.
#[cfg(test)]
mod pg_tests {
    use std::collections::BTreeMap;

    use chrono::{DateTime, Duration, SubsecRound, Utc};
    use serde_json::{Value, json};
    use sqlx::{AssertSqlSafe, PgPool};
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_runtime::principal::{Principal, PrincipalId, PrincipalKind};
    use wyrd_runtime::{AcceptedAuthority, PermissionSet};
    use wyrd_spec::auth::{Attribution, WorkloadFamily, WorkloadKind};
    use wyrd_spec::card::trigger::TriggerDuration;
    use wyrd_spec::card::verifier::{OWNER_OCCURRENCE_KEY, SourceText};
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::{
        BindingId, CardName, CardUid, GroupId, RepositoryId, SlotName, VerificationResultId,
    };
    use wyrd_spec::verification::execution::{
        PullRequestActivation, PullRequestRef, VerificationRequest,
    };
    use wyrd_spec::verification::{
        DriftWindow, GroupEndSettings, GroupSource, VerificationVerdict,
    };
    use wyrd_sql::queries::auth::{insert_service_account, provision_system_principal};
    use wyrd_sql::queries::verification::{BindingActivation, NewBinding, project_bindings};
    use wyrd_sql::queries::verifier_executions::{
        AcknowledgedInput, ExecutionAuthority, GroupSelection, PinnedGroup, Prepared,
        PullRequestAdmission, PullRequestCause, PullRequestPins, PullRequestTarget, Settlement,
        Submission, SubmittedInput,
    };

    use super::*;

    /// One tenant's Cards, bindings and principals, for work of every
    /// producer.
    struct Producers {
        /// The tenant.
        tenant: DataTenantId,
        /// The caller, who also owns every binding.
        owner: Principal,
        /// The owner's authority, exercised by the tenant's SYSTEM principal.
        background: ExecutionAuthority,
        /// A Verifier that can run.
        ready: CardUid,
        /// A Verifier stored under a retired contract, which nothing can run.
        retired: CardUid,
        /// The Service every submission, schedule and group judges.
        service: CardUid,
        /// Two daily schedules, one group and one pull request binding.
        bindings: [BindingId; 4],
        /// When both schedules are due.
        due: DateTime<Utc>,
    }

    impl Producers {
        /// Seed `tenant` and commit.
        ///
        /// # Panics
        /// Panics when a write fails.
        async fn seed(fixture: &PgFixture, tenant: DataTenantId) -> Self {
            let owner = Principal::new(
                PrincipalId::new(Uuid::now_v7()),
                PrincipalKind::Service,
                tenant,
                PermissionSet::default(),
            );
            let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant opens");
            let family = WorkloadFamily {
                kind: WorkloadKind::Service,
                name: CardName::new("svc").expect("a family name"),
            };
            insert_service_account(
                &mut conn,
                owner.id.as_uuid(),
                "service",
                Some(&family),
                "svc",
                None,
                Attribution::direct(owner.id),
            )
            .await
            .expect("the owner inserts");
            let system = provision_system_principal(&mut conn, Attribution::unresolved())
                .await
                .expect("SYSTEM provisions");
            let drift = json!({
                "inputs": {"samples": {"type": "samples", "features": ["latency"]}},
                "requirements": [{
                    "id": "drift", "statement": "latency keeps its distribution",
                    "check": {
                        "kind": "drift", "on": "inputs.samples", "method": "Custom",
                        "signal": {"kind": "Metric", "name": "latency"},
                        "condition": {"kind": "Statistical"},
                        "profile": {
                            "kind": "Custom", "metric_name": "latency",
                            "baseline_value": 1.0, "alert_threshold": 0.5
                        }
                    }
                }]
            });
            let ready = card(&mut conn, &owner, "Verifier", "ready", &drift).await;
            let nightly = card(&mut conn, &owner, "Verifier", "nightly", &drift).await;
            let decided = card(&mut conn, &owner, "Verifier", "decided", &drift).await;
            let judge = card(&mut conn, &owner, "Verifier", "judge", &drift).await;
            let retired = json!({"implementation": {"kind": "eval", "spec": {"tasks": {}}}});
            let retired = card(&mut conn, &owner, "Verifier", "retired", &retired).await;
            let service = card(&mut conn, &owner, "Service", "svc", &json!({})).await;
            let repository = card(&mut conn, &owner, "Repository", "app", &json!({})).await;
            let binding = |on: &CardUid, verifier: &CardUid, activation| NewBinding {
                subject_occurrence_key: OWNER_OCCURRENCE_KEY.to_owned(),
                card_uid: on.clone(),
                verifier_card_uid: verifier.clone(),
                trigger_digest: "sha256:trigger".to_owned(),
                reactions: vec!["sha256:pager".to_owned()],
                activation,
            };
            let daily = || BindingActivation::Schedule {
                cron: "0 2 * * *".to_owned(),
                tz: None,
            };
            let turns = GroupSource {
                reference: source(),
                subject_occurrence_key: OWNER_OCCURRENCE_KEY.to_owned(),
                card_uid: service.clone(),
                verifier_card_uid: ready.clone(),
            };
            let group = BindingActivation::GroupEnd(GroupEndSettings {
                after: TriggerDuration::parse("1h").expect("a duration"),
                sources: BTreeMap::from([(turns_slot(), turns)]),
                order_by: None,
            });
            let owned = [
                binding(&service, &nightly, daily()),
                binding(&service, &decided, daily()),
                binding(&service, &judge, group),
            ];
            let mut bindings = project_bindings(&mut conn, &service, &CardKind::Service, &owned)
                .await
                .expect("the Service binds");
            let review = [binding(&repository, &ready, BindingActivation::PullRequest)];
            bindings.extend(
                project_bindings(&mut conn, &repository, &CardKind::Repository, &review)
                    .await
                    .expect("the Repository binds"),
            );
            let due = Utc::now().trunc_subsecs(0) - Duration::hours(1);
            sqlx::query(
                "UPDATE wyrd.verification_bindings SET next_run_at = $1
                  WHERE activation = 'schedule'",
            )
            .bind(due)
            .execute(&mut **conn.transaction())
            .await
            .expect("the schedules come due");
            conn.commit().await.expect("the tenant commits");
            let authority = AcceptedAuthority::new(&owner, &[]).expect("representable");
            Self {
                tenant,
                background: ExecutionAuthority::background(authority, PrincipalId::new(system)),
                owner,
                ready,
                retired,
                service,
                bindings: bindings.try_into().expect("four bindings"),
                due,
            }
        }

        /// A caller's submission of `verifier` for `environment` under `key`.
        ///
        /// # Panics
        /// Panics when the request cannot be canonicalized.
        fn submission(&self, verifier: &CardUid, environment: &str, key: &str) -> Submission {
            let request = VerificationRequest {
                verifier_card_uid: verifier.clone(),
                card_uid: self.service.clone(),
                run_id: None,
                group_id: None,
                inputs: BTreeMap::new(),
                execution_route_overrides: BTreeMap::new(),
                deployment_environment: Some(environment.to_owned()),
            };
            let authority = AcceptedAuthority::new(&self.owner, &[]).expect("representable");
            let mut submission = Submission::new(authority, request, None, Some(key.to_owned()))
                .expect("the request canonicalizes");
            submission.input = Some(SubmittedInput::Acknowledged(acknowledged()));
            submission
        }

        /// The candidate for the due occurrence of `binding`.
        ///
        /// # Panics
        /// Panics when it cannot be prepared.
        async fn occurrence(
            &self,
            queue: &VerifierExecutionQueue,
            conn: &mut TenantConn<'_>,
            binding: BindingId,
        ) -> Admission {
            let day = Duration::days(1);
            let window = DriftWindow {
                start: self.due - day,
                end: self.due,
            };
            let mut candidate = queue
                .prepare_scheduled(
                    conn,
                    binding,
                    window,
                    &self.background,
                    self.due,
                    self.due + day,
                )
                .await
                .expect("the occurrence prepares")
                .expect("its Verifier is ready");
            candidate.job.input = Some(acknowledged());
            Admission::Scheduled(candidate)
        }

        /// The candidate for a new selection of the one group.
        ///
        /// # Panics
        /// Panics when it cannot be prepared.
        async fn selection(
            &self,
            queue: &VerifierExecutionQueue,
            conn: &mut TenantConn<'_>,
        ) -> Admission {
            let selected = GroupSelection {
                reference: source(),
                executions: vec![(ExecutionId::new_v7(), None)],
            };
            let pinned = PinnedGroup::new(
                self.bindings[2],
                GroupId::new("order-1").expect("a group ID"),
                BTreeMap::from([(turns_slot(), selected)]),
            )
            .expect("the selection pins");
            let prepared = queue
                .prepare_group(conn, self.bindings[2], &pinned, &self.background, None)
                .await
                .expect("the group prepares");
            let Prepared::Candidate(mut candidate) = prepared else {
                panic!("a new selection is a candidate");
            };
            candidate.job.input = Some(acknowledged());
            Admission::Grouped(candidate)
        }

        /// The activation of the one execution reserved for a new pull
        /// request.
        ///
        /// # Panics
        /// Panics when it cannot be reserved.
        async fn review(
            &self,
            queue: &VerifierExecutionQueue,
            conn: &mut TenantConn<'_>,
        ) -> Admission {
            let repository = RepositoryId::new("42").expect("a repository ID");
            let at = |name: &str, sha: &str| PullRequestRef {
                ref_name: name.to_owned(),
                sha: sha.repeat(40),
            };
            let pins = PullRequestPins {
                source: PullRequestActivation {
                    host: "github.com".to_owned(),
                    repository_id: repository.clone(),
                    number: 7,
                    base: at("main", "b"),
                    head: at("feature", "a"),
                    head_repository_id: Some(repository),
                },
                delivery_id: None,
                request_key: None,
                generation: Uuid::now_v7(),
                cause: PullRequestCause::Synchronize,
                title: "Add a feature".to_owned(),
                full_name: "acme/app".to_owned(),
            };
            let target = PullRequestTarget {
                binding_id: self.bindings[3],
                authority: Ok(self.background.clone()),
            };
            let (reserved, _) = queue
                .reserve_pull_request(conn, &pins, Utc::now(), &[target])
                .await
                .expect("the review reserves")
                .outcome;
            Admission::PullRequest(PullRequestAdmission {
                execution_id: reserved[0],
                attribution: self.background.attribution(),
                input: Some(acknowledged()),
            })
        }
    }

    /// Insert one active Card of `kind` named `name`.
    ///
    /// # Panics
    /// Panics when the insert fails.
    async fn card(
        conn: &mut TenantConn<'_>,
        owner: &Principal,
        kind: &str,
        name: &str,
        spec: &Value,
    ) -> CardUid {
        let uid = CardUid::from_uuid(Uuid::now_v7()).expect("a Card UID");
        sqlx::query(
            "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec,
                 spec_hash, status, sub_principal_id, act_principal_id)
             VALUES ($1, wyrd.current_tenant(), $2, $3, '1.0.0', $4, 'h', 'active', $5, $5)",
        )
        .bind(uid.as_uuid())
        .bind(kind)
        .bind(name)
        .bind(spec)
        .bind(owner.id.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("the Card inserts");
        uid
    }

    /// The group's one slot.
    ///
    /// # Panics
    /// Never: the literal is a slot name.
    fn turns_slot() -> SlotName {
        SlotName::new("turns").expect("a slot name")
    }

    /// The source the group's slot reads.
    ///
    /// # Panics
    /// Never: the literal is a source.
    fn source() -> SourceText {
        serde_json::from_value(json!("verifiers.ready.requirements.drift.outcome"))
            .expect("a source")
    }

    /// An input Scribe acknowledged.
    fn acknowledged() -> AcknowledgedInput {
        AcknowledgedInput {
            digest: [7; 32],
            admission_at: Utc::now().trunc_subsecs(6),
        }
    }

    /// `admission` as Scribe's acknowledgement stages it, and where its caller
    /// waits.
    fn staged(admission: Admission) -> (Acknowledged, oneshot::Receiver<SubmissionOutcome>) {
        let (reply, answer) = AdmissionReply::channel();
        let queued = Queued {
            admission,
            claim: None,
            reply: Some(reply),
            confirmation: None,
        };
        let decision = Mutex::default();
        (Acknowledged { queued, decision }, answer)
    }

    /// Every row `tenant`'s producers and queue hold.
    ///
    /// # Panics
    /// Panics when they cannot be read.
    async fn state(pool: &PgPool, tenant: DataTenantId) -> Vec<Value> {
        let mut rows = Vec::new();
        for table in [
            "verification_queue",
            "verification_submission_keys",
            "verification_group_selections",
            "verification_pr_members",
            "verification_bindings",
            "operator_dispatches",
        ] {
            let held: Vec<Value> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT to_jsonb(t) FROM wyrd.{table} t WHERE data_tenant_id = $1
                  ORDER BY to_jsonb(t)::text"
            )))
            .bind(tenant.as_uuid())
            .fetch_all(pool)
            .await
            .expect("the rows read");
            rows.extend(held);
        }
        rows
    }

    /// What completions caused in the open transaction: each job's end, group
    /// baseline and extracted source, and each dispatch but for its own
    /// identity and times.
    ///
    /// # Panics
    /// Panics when it cannot be read.
    async fn effects(conn: &mut TenantConn<'_>) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT jsonb_build_array('job', execution_id, status, result_id)
               FROM wyrd.verification_queue
             UNION ALL
             SELECT jsonb_build_array('baseline', execution_id, baseline_verdict,
                                      baseline_result_id)
               FROM wyrd.verification_group_selections WHERE baseline_verdict IS NOT NULL
             UNION ALL
             SELECT jsonb_build_array('extracted', execution_id)
               FROM wyrd.verification_pr_members WHERE source_extracted
             UNION ALL
             SELECT jsonb_build_array('dispatch', execution_id, operator_digest, origin,
                                      failure_context - 'dispatch_id' - 'completed_at')
               FROM wyrd.operator_dispatches
             ORDER BY 1",
        )
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("the effects read")
    }

    /// One tenant batch holds a caller's keyed submission, its replay, a
    /// conflicting and an unrunnable one, a due occurrence, one decided
    /// earlier whose job is gone, two selections of one group and a pull
    /// request review. A refused commit leaves nothing of any of them while
    /// another tenant's batch commits; written again, all of them commit
    /// together; and when that reply is lost, a third write changes nothing
    /// and answers each caller what was decided.
    ///
    /// The jobs then complete together, beside an attempt whose lease is
    /// stale. Rolled back after its effects, one at a time or as a batch, a
    /// completion leaves no winner, baseline, extracted source or dispatch;
    /// both ways have the same effects; and repeating either after a lost
    /// reply changes nothing, dispatch identities included.
    ///
    /// # Panics
    /// Panics when a batch commits in parts, an answer or job count differs,
    /// or a rolled back or repeated write leaves a trace.
    #[tokio::test]
    async fn one_tenant_batch_admits_and_completes_every_producer_together() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let pool = fixture.superuser_pool().expect("superuser pool");
        let other = fixture
            .seed_additional_tenant("mixed-other")
            .await
            .expect("second tenant seeds");
        let producers = Producers::seed(&fixture, fixture.data_tenant_id()).await;
        let neighbour = Producers::seed(&fixture, other).await;
        let tenant = producers.tenant;
        let outbox = SubmissionSink::outbox(fixture.wyrd_postgres().clone());
        let sink = outbox.sink();
        let queue = &sink.queue;

        let first = producers.submission(&producers.ready, "one", "key-1");
        let replay = producers.submission(&producers.ready, "one", "key-1");
        let conflict = producers.submission(&producers.ready, "two", "key-1");
        let refused = producers.submission(&producers.retired, "one", "key-2");
        let submitted = first.execution_id;
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant opens");
        let [nightly, decided, ..] = producers.bindings;
        let admissions = vec![
            Admission::Submitted(first),
            Admission::Submitted(replay),
            Admission::Submitted(conflict),
            Admission::Submitted(refused),
            producers.review(queue, &mut conn).await,
            producers.occurrence(queue, &mut conn, nightly).await,
            producers.occurrence(queue, &mut conn, decided).await,
            producers.selection(queue, &mut conn).await,
            producers.selection(queue, &mut conn).await,
        ];
        sqlx::query(
            "UPDATE wyrd.verification_bindings SET next_run_at = next_run_at + INTERVAL '1 day'
              WHERE binding_id = $1",
        )
        .bind(decided.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("the occurrence was decided");
        conn.commit().await.expect("the candidates commit");
        let ids: Vec<_> = admissions.iter().map(Admission::execution_id).collect();
        let (items, mut answers): (Vec<_>, Vec<_>) = admissions.into_iter().map(staged).unzip();
        let lone = neighbour.submission(&neighbour.ready, "one", "key-1");
        let (lone, _answer) = staged(Admission::Submitted(lone));

        sqlx::raw_sql(AssertSqlSafe(format!(
            "CREATE SEQUENCE public.commits;
             CREATE FUNCTION public.refuse_commit() RETURNS trigger LANGUAGE plpgsql
                 SECURITY DEFINER AS $$ BEGIN
                 IF NEW.data_tenant_id = '{}' AND nextval('public.commits') = 1 THEN
                     RAISE EXCEPTION 'injected commit refusal';
                 END IF; RETURN NULL; END $$;
             CREATE CONSTRAINT TRIGGER refuse_commit AFTER INSERT ON wyrd.verification_queue
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
                 EXECUTE FUNCTION public.refuse_commit()",
            tenant.as_uuid()
        )))
        .execute(&pool)
        .await
        .expect("the first commit will be refused");
        let before = state(&pool, tenant).await;
        let (failed, neighbouring) = tokio::join!(
            sink.write(tenant, Uuid::now_v7(), &items),
            sink.write(other, Uuid::now_v7(), std::slice::from_ref(&lone)),
        );
        failed.expect_err("the commit is refused");
        neighbouring.expect("another tenant's batch commits");
        assert_eq!(state(&pool, tenant).await, before, "nothing survives");

        sink.lose_next_submission_reply();
        sink.write(tenant, Uuid::now_v7(), &items)
            .await
            .expect_err("the commit's reply is lost");
        let admitted = state(&pool, tenant).await;
        let commits: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT xmin::text FROM (
                 SELECT xmin, data_tenant_id FROM wyrd.verification_queue
                 UNION ALL SELECT xmin, data_tenant_id FROM wyrd.verification_submission_keys
                 UNION ALL SELECT xmin, data_tenant_id FROM wyrd.verification_group_selections
                 UNION ALL SELECT xmin, data_tenant_id FROM wyrd.verification_bindings
                            WHERE last_execution_id IS NOT NULL AND activation <> 'pull_request'
             ) written WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_all(&pool)
        .await
        .expect("the commits read");
        assert_eq!(commits.len(), 1, "every producer in one commit");
        sink.write(tenant, Uuid::now_v7(), &items)
            .await
            .expect("the retry settles");
        assert_eq!(state(&pool, tenant).await, admitted, "nothing is repeated");

        let answers: Vec<_> = answers
            .iter_mut()
            .take(5)
            .map(oneshot::Receiver::try_recv)
            .collect();
        assert!(
            matches!(
                answers[..],
                [
                    Ok(SubmissionOutcome::Accepted),
                    Ok(SubmissionOutcome::Replayed(replayed)),
                    Ok(SubmissionOutcome::Conflict { original }),
                    Ok(SubmissionOutcome::Refused(_)),
                    Ok(SubmissionOutcome::Accepted),
                ] if replayed == submitted && original == submitted
            ),
            "{answers:?}"
        );
        let mut jobs: Vec<Uuid> = sqlx::query_scalar(
            "SELECT execution_id FROM wyrd.verification_queue WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_all(&pool)
        .await
        .expect("the jobs read");
        jobs.sort_unstable();
        let mut expected: Vec<_> = [0, 3, 4, 5, 7, 8].map(|at| ids[at].as_uuid()).into();
        expected.sort_unstable();
        assert_eq!(jobs, expected, "one job for each admitted or refused item");

        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant opens");
        let minutes = Duration::minutes(5);
        let claimed = queue
            .claim(&mut conn, minutes, minutes, 10)
            .await
            .expect("the jobs claim");
        conn.commit().await.expect("the claims commit");
        assert_eq!(claimed.len(), 5);
        let completion = |at: usize, verdict| Completion {
            lease: claimed
                .iter()
                .find(|claim| claim.lease.execution_id == ids[at])
                .expect("the job was claimed")
                .lease,
            result_id: VerificationResultId::new_v7(),
            verdict,
            summary: "verification".to_owned(),
            drift: None,
            pr_source_extracted: at == 4,
        };
        let mut stale = completion(0, VerificationVerdict::Failed);
        stale.lease.token = completion(5, VerificationVerdict::Failed).lease.token;
        let batch = [
            stale,
            completion(5, VerificationVerdict::Failed),
            completion(7, VerificationVerdict::Passed),
            completion(0, VerificationVerdict::Failed),
            completion(8, VerificationVerdict::Failed),
            completion(4, VerificationVerdict::Passed),
        ];
        let settle = async |conn: &mut TenantConn<'_>, together: bool| {
            if together {
                let settled = Completion::settle_many(conn, &batch).await;
                return settled.expect("the batch completes");
            }
            let mut settled = Vec::new();
            for one in &batch {
                settled.push(one.settle(conn).await.expect("it completes"));
            }
            settled
        };
        let running = state(&pool, tenant).await;
        let mut caused = Vec::new();
        for (together, commits) in [(false, false), (true, false), (true, true)] {
            let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant opens");
            let settled = settle(&mut conn, together).await;
            assert_eq!(settled[0], Settlement::StaleLease);
            assert_eq!(settled[1..], [Settlement::Applied; 5]);
            caused.push(effects(&mut conn).await);
            if commits {
                conn.commit().await.expect("the completions commit");
            } else {
                conn.rollback().await.expect("the completions roll back");
                assert_eq!(state(&pool, tenant).await, running, "nothing survives");
            }
        }
        assert_eq!(caused[0], caused[1], "a batch causes what each alone does");
        assert_eq!(caused[1], caused[2], "a retry causes what was rolled back");
        let of = |kind: &str| {
            let found = caused[2].iter().filter(|row| row[0] == kind);
            found.map(|row| row[1].clone()).collect::<Vec<_>>()
        };
        let mut dispatched = [json!(ids[5]), json!(ids[8])];
        dispatched.sort_by_key(Value::to_string);
        let mut dispatches = of("dispatch");
        dispatches.sort_by_key(Value::to_string);
        assert_eq!(dispatches, dispatched, "the failed schedule and the change");
        assert_eq!(of("baseline"), [json!(ids[8])], "the group's last verdict");
        assert_eq!(of("extracted"), [json!(ids[4])]);

        let completed = state(&pool, tenant).await;
        for together in [true, false] {
            let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant opens");
            let settled = settle(&mut conn, together).await;
            assert_eq!(settled[0], Settlement::StaleLease);
            assert_eq!(settled[1..], [Settlement::Replayed; 5]);
            conn.commit().await.expect("the repeat commits");
            assert_eq!(state(&pool, tenant).await, completed, "a repeat is inert");
        }
        assert_eq!(
            state(&pool, other).await.len(),
            6,
            "a job, its key, 4 bindings"
        );
    }
}
