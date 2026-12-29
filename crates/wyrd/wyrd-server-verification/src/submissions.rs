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
use wyrd_sql::queries::verifier_executions::{
    Admission, Completion, EnqueueOutcome, GroupActivity, PendingLifecycle, SubmissionOutcome,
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

    /// Renew `runner`'s leases on the PostgreSQL clock, and publish the
    /// lifecycle versions the queue committed.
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
        grouped.sort_by_key(|admission| admission.binding_id);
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
        for admission in &grouped {
            let accepted = self.queue.accept_grouped(&mut conn, admission).await;
            admitted.push(accepted.map_err(SqlError::Query)?.outcome);
        }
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
            .chain(grouped.iter().map(|admission| admission.execution_id));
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
