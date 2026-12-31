//! Group commit of what running Verifier claims write to their queue rows.
//!
//! A claim that completes, selects its next progress, or reconciles an
//! unknown selection queues that write and waits for the reply. A fixed set
//! of [`FLUSHERS`] flush tasks each take everything queued, up to [`BATCH`]
//! writes, and apply each tenant's writes of one kind in one statement and
//! one tenant transaction; whatever a write depends on, Scribe acknowledged
//! before it was queued. Under load one transaction serves many claims; an
//! idle process serves a lone claim at once. A queued write is taken by the
//! next free flush task, so none waits for another to arrive, and claims
//! hold at most [`FLUSHERS`] app-pool connections here whatever the tenant
//! count, leaving the rest of the shared pool to Bifrost and the gateway.
//!
//! A flush that fails answers each of its writes with the failure; the claim
//! retries under its lease with backoff and joins a later batch, so a failed
//! group never fans out into one transaction per claim. A write the closed
//! queue refuses, at shutdown, was never sent, so its claim writes alone. One
//! whose flush task took it and ended without answering may have applied: a
//! selection reports [`CommitError::Unanswered`] and its claim reconciles
//! before any other write, while a completion, which replays, writes alone.
//!
//! The publisher clears acknowledged lifecycle versions here too, so many
//! clears share one transaction. An unanswered or failed clear leaves its
//! version pending or cleared; the next sweep finds which.

use std::sync::Arc;
use std::time::Instant;

use tokio::sync::{mpsc, oneshot};
use wyrd_spec::DataTenantId;
use wyrd_sql::queries::verification_settlement::Completion;
use wyrd_sql::queries::verifier_executions::{
    ExecutionLease, ObservedProgress, ProgressAdvance, PublishedLifecycle, Settlement,
    VerifierExecutionQueue,
};
use wyrd_sql::{SqlError, TenantConn, WyrdPostgres};

use crate::telemetry::record_commit;

/// Flush tasks in the process, and so the most app-pool connections
/// group commit holds at once.
///
/// More than one lets the next batch gather and start while another commits;
/// the bound keeps group commit a fixed share of the pool every server
/// capability draws from.
const FLUSHERS: usize = 4;

/// Most queued writes one flush task takes at once, bounding one turn's work.
const BATCH: usize = 512;

/// Why one claim's write was not applied, or not known to be.
///
/// The claim logs it and retries while its lease holds.
#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    /// The claim's own transaction failed.
    #[error(transparent)]
    Sql(#[from] SqlError),
    /// The batch that held the write failed; every write in it shares the
    /// one failure.
    #[error("the batched write failed: {0}")]
    Batch(#[source] Arc<SqlError>),
    /// The flush task that held the write ended without answering, so whether
    /// the write applied is unknown.
    #[error("the batched write was not answered")]
    Unanswered,
}

/// One kind of write a claim makes to its queue row, applied to many rows of
/// one tenant by one statement.
pub(super) trait Grouped: Sized + Send + Sync + 'static {
    /// The answer to one write.
    type Answer: Send;

    /// The statement's name in traces.
    const OPERATION: &'static str;

    /// `waiting` among the writes its kind queues.
    fn queue(waiting: Waiting<Self>) -> Write;

    /// Apply `writes` in one statement and answer each, in order.
    ///
    /// # Errors
    /// Returns the database error when the statement fails.
    fn apply(
        queue: &VerifierExecutionQueue,
        conn: &mut TenantConn<'_>,
        writes: &[Self],
    ) -> impl Future<Output = Result<Vec<Self::Answer>, sqlx::Error>> + Send;

    /// How `answer` settled an execution; `None` for a kind that settles none.
    fn settlement(_answer: &Self::Answer) -> Option<Settlement> {
        None
    }
}

impl Grouped for Completion {
    type Answer = Settlement;

    const OPERATION: &'static str = "verification.executions.complete_many";

    /// Among the completions.
    fn queue(waiting: Waiting<Self>) -> Write {
        Write::Complete(waiting)
    }

    /// See [`Completion::settle_many`].
    ///
    /// # Errors
    /// As [`Completion::settle_many`].
    async fn apply(
        _: &VerifierExecutionQueue,
        conn: &mut TenantConn<'_>,
        writes: &[Self],
    ) -> Result<Vec<Settlement>, sqlx::Error> {
        Self::settle_many(conn, writes).await
    }

    /// The answer itself.
    fn settlement(answer: &Settlement) -> Option<Settlement> {
        Some(*answer)
    }
}

impl Grouped for ProgressAdvance {
    type Answer = bool;

    const OPERATION: &'static str = "verification.progress.select";

    /// Among the advances.
    fn queue(waiting: Waiting<Self>) -> Write {
        Write::Select(waiting)
    }

    /// See [`VerifierExecutionQueue::select_progress`].
    ///
    /// # Errors
    /// As [`VerifierExecutionQueue::select_progress`].
    async fn apply(
        queue: &VerifierExecutionQueue,
        conn: &mut TenantConn<'_>,
        writes: &[Self],
    ) -> Result<Vec<bool>, sqlx::Error> {
        queue.select_progress(conn, writes).await
    }
}

impl Grouped for ExecutionLease {
    type Answer = Option<ObservedProgress>;

    const OPERATION: &'static str = "verification.progress.observe";

    /// Among the reconciliations.
    fn queue(waiting: Waiting<Self>) -> Write {
        Write::Observe(waiting)
    }

    /// See [`VerifierExecutionQueue::observe_progress`].
    ///
    /// # Errors
    /// As [`VerifierExecutionQueue::observe_progress`].
    async fn apply(
        queue: &VerifierExecutionQueue,
        conn: &mut TenantConn<'_>,
        writes: &[Self],
    ) -> Result<Vec<Option<ObservedProgress>>, sqlx::Error> {
        queue.observe_progress(conn, writes).await
    }
}

impl Grouped for PublishedLifecycle {
    type Answer = bool;

    const OPERATION: &'static str = "verification.publication.clear";

    /// Among the clears.
    fn queue(waiting: Waiting<Self>) -> Write {
        Write::Clear(waiting)
    }

    /// See [`VerifierExecutionQueue::clear_publications`].
    ///
    /// # Errors
    /// As [`VerifierExecutionQueue::clear_publications`].
    async fn apply(
        queue: &VerifierExecutionQueue,
        conn: &mut TenantConn<'_>,
        writes: &[Self],
    ) -> Result<Vec<bool>, sqlx::Error> {
        queue.clear_publications(conn, writes).await
    }
}

/// One write waiting for a flush to apply it.
pub(super) struct Waiting<T: Grouped> {
    /// The write.
    write: T,
    /// When the execution the write completes was admitted; other kinds
    /// carry none.
    admitted: Option<Instant>,
    /// Receives the answer once the flush commits, or the failure of the
    /// flush that held the write.
    reply: oneshot::Sender<Result<Answered<T::Answer>, Arc<SqlError>>>,
}

/// A committed flush's answer to one of its writes.
struct Answered<A> {
    /// The answer.
    answer: A,
    /// Duration of the shared statement, in microseconds.
    statement_us: u64,
    /// Writes the shared statement applied.
    batch: usize,
}

/// One queued write of any kind.
pub(super) enum Write {
    /// A completion.
    Complete(Waiting<Completion>),
    /// An advance of selected progress.
    Select(Waiting<ProgressAdvance>),
    /// A reconciliation of an advance whose outcome is unknown.
    Observe(Waiting<ExecutionLease>),
    /// A clear of an acknowledged lifecycle version.
    Clear(Waiting<PublishedLifecycle>),
}

/// Handle every claim queues its writes on.
///
/// Dropping the last one closes the queue; each flush task applies what is
/// already queued and then exits.
#[derive(Clone)]
pub(super) struct GroupCommit {
    /// Queue the flush tasks drain, each write with its tenant. Its length is
    /// bounded by the runner's execution slots, since each claim holds one
    /// and queues one write of a kind at a time, and by the publisher's
    /// unacknowledged versions.
    queue: mpsc::UnboundedSender<(DataTenantId, Write)>,
    /// Applies the writes the closed queue refused.
    writer: Writer,
    /// Test-only crash switch the flush tasks check after taking writes.
    #[cfg(any(test, feature = "test-support"))]
    crash: Arc<std::sync::OnceLock<super::CapabilityCrash>>,
}

/// What applying a group takes.
#[derive(Clone)]
struct Writer {
    /// Wyrd Postgres owner that opens each tenant transaction.
    postgres: WyrdPostgres,
    /// Queue owning the batched statements.
    queue: VerifierExecutionQueue,
}

/// One flush task's dependencies and its share of the queue.
struct Flusher {
    /// Applies each group.
    writer: Writer,
    /// The queue every flush task takes from; the task holding the lock waits
    /// for the next write and takes everything queued with it.
    waiting: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<(DataTenantId, Write)>>>,
    /// Test-only crash switch checked after taking writes.
    #[cfg(any(test, feature = "test-support"))]
    crash: Arc<std::sync::OnceLock<super::CapabilityCrash>>,
}

impl GroupCommit {
    /// Start [`FLUSHERS`] flush tasks over `postgres` and `queue`.
    ///
    /// # Panics
    /// Panics when called outside a Tokio runtime, which spawning requires.
    pub(super) fn new(postgres: &WyrdPostgres, queue: VerifierExecutionQueue) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        let waiting = Arc::new(tokio::sync::Mutex::new(receiver));
        let writer = Writer {
            postgres: postgres.clone(),
            queue,
        };
        #[cfg(any(test, feature = "test-support"))]
        let crash = Arc::new(std::sync::OnceLock::new());
        for _ in 0..FLUSHERS {
            let flusher = Flusher {
                writer: writer.clone(),
                waiting: Arc::clone(&waiting),
                #[cfg(any(test, feature = "test-support"))]
                crash: Arc::clone(&crash),
            };
            tokio::spawn(flusher.run());
        }
        Self {
            queue: sender,
            writer,
            #[cfg(any(test, feature = "test-support"))]
            crash,
        }
    }

    /// Let `crash` panic a flush task after it takes queued writes, or lose
    /// its replies. Only the first switch armed takes effect.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn arm_crash(&self, crash: super::CapabilityCrash) {
        let _ = self.crash.set(crash);
    }

    /// Complete one run of `tenant` in a group commit with the other
    /// completing runs. `admitted` is when the run was submitted, which a
    /// benchmark times its committed win from.
    ///
    /// The shared statement is recorded on the caller's span as a
    /// `complete_many` child carrying its duration and batch size, as the
    /// claim statement is, so every attempt's trace still covers settlement.
    ///
    /// Returns the committed settlement, or `None` when no flush task took or
    /// answered it, so the caller settles the run alone: settling again
    /// replays.
    ///
    /// # Errors
    /// Returns [`CommitError::Batch`] carrying the failure of the batch that
    /// held this run; nothing was applied, and the caller retries it through
    /// a later batch.
    pub(super) async fn complete(
        &self,
        tenant: DataTenantId,
        completion: Completion,
        admitted: Instant,
    ) -> Result<Option<Settlement>, CommitError> {
        let settled = match self.submit(tenant, completion, Some(admitted)).await {
            Ok(Some(settled)) => settled,
            Ok(None) | Err(CommitError::Unanswered) => return Ok(None),
            Err(error) => return Err(error),
        };
        drop(tracing::info_span!(
            "complete_many",
            operation = Completion::OPERATION,
            statement_us = settled.statement_us,
            batch = settled.batch,
        ));
        Ok(Some(settled.answer))
    }

    /// Apply the progress `write` of one execution of `tenant` in a group
    /// commit with the other claims' writes of its kind, or alone when the
    /// queue is closed and never took it.
    ///
    /// # Errors
    /// Returns [`CommitError`] when the transaction that held the write
    /// failed or its flush task did not answer. Whether it applied is then
    /// unknown, so the caller reconciles before it writes again.
    pub(super) async fn progress<T: Grouped + Copy>(
        &self,
        tenant: DataTenantId,
        write: T,
    ) -> Result<T::Answer, CommitError> {
        if let Some(answered) = self.submit(tenant, write, None).await? {
            return Ok(answered.answer);
        }
        let (mut answers, _) = self.writer.commit(tenant, &[write]).await?;
        Ok(answers
            .pop()
            .ok_or(SqlError::Query(sqlx::Error::RowNotFound))?)
    }

    /// Queue `write` and wait for the flush that takes it; `None` when the
    /// queue is closed, so the write was never sent.
    ///
    /// # Errors
    /// Returns [`CommitError::Batch`] when that flush failed, and
    /// [`CommitError::Unanswered`] when it ended without answering.
    async fn submit<T: Grouped>(
        &self,
        tenant: DataTenantId,
        write: T,
        admitted: Option<Instant>,
    ) -> Result<Option<Answered<T::Answer>>, CommitError> {
        let (reply, answered) = oneshot::channel();
        let write = T::queue(Waiting {
            write,
            admitted,
            reply,
        });
        if self.queue.send((tenant, write)).is_err() {
            return Ok(None);
        }
        match answered.await {
            Ok(answered) => answered.map(Some).map_err(CommitError::Batch),
            Err(_gone) => Err(CommitError::Unanswered),
        }
    }
}

impl Flusher {
    /// Take everything queued, apply it one tenant and kind at a time, and
    /// repeat until the queue closes and empties.
    ///
    /// The lock is held only while waiting for and taking writes, so the
    /// other tasks flush meanwhile. A panic ends only this task, and the
    /// writes it held stay unanswered.
    ///
    /// # Panics
    /// Panics after taking a queued completion when a test armed a flush crash
    /// through `CapabilityCrash::crash_next_completion_flush`.
    async fn run(self) {
        let mut batch = Vec::with_capacity(BATCH);
        loop {
            if self.waiting.lock().await.recv_many(&mut batch, BATCH).await == 0 {
                return;
            }
            #[cfg(any(test, feature = "test-support"))]
            if let Some(crash) = self.crash.get()
                && batch
                    .iter()
                    .any(|(_, write)| matches!(write, Write::Complete(_)))
            {
                crash.check_completion_flush();
            }
            batch.sort_by_key(|(tenant, _)| *tenant);
            while let Some(tenant) = batch.last().map(|(tenant, _)| *tenant) {
                let first = batch.partition_point(|(other, _)| *other < tenant);
                let (mut advances, mut leases, mut completions, mut clears) =
                    (Vec::new(), Vec::new(), Vec::new(), Vec::new());
                for (_, write) in batch.drain(first..) {
                    match write {
                        Write::Select(waiting) => advances.push(waiting),
                        Write::Observe(waiting) => leases.push(waiting),
                        Write::Complete(waiting) => completions.push(waiting),
                        Write::Clear(waiting) => clears.push(waiting),
                    }
                }
                self.flush(tenant, advances).await;
                self.flush(tenant, leases).await;
                self.flush(tenant, completions).await;
                self.flush(tenant, clears).await;
            }
        }
    }

    /// Apply one tenant's `group` in one transaction and reply to each
    /// write; an empty group does nothing.
    ///
    /// A failure is logged and answers every write with it, so each retries
    /// through a later batch.
    async fn flush<T: Grouped>(&self, tenant: DataTenantId, group: Vec<Waiting<T>>) {
        if group.is_empty() {
            return;
        }
        let (writes, (admitted, replies)): (Vec<_>, (Vec<_>, Vec<_>)) = group
            .into_iter()
            .map(|waiting| (waiting.write, (waiting.admitted, waiting.reply)))
            .unzip();
        let batch = writes.len();
        match self.writer.commit(tenant, &writes).await {
            Ok((answers, statement_us)) => {
                for (admitted, answer) in admitted.into_iter().zip(&answers) {
                    if let (Some(admitted), Some(settlement)) = (admitted, T::settlement(answer)) {
                        record_commit(admitted, settlement);
                    }
                }
                #[cfg(any(test, feature = "test-support"))]
                if let Some(crash) = self.crash.get()
                    && ((T::OPERATION == ProgressAdvance::OPERATION
                        && crash.loses_selection_reply())
                        || (T::OPERATION == Completion::OPERATION
                            && crash.loses_completion_reply()))
                {
                    return;
                }
                for (reply, answer) in replies.into_iter().zip(answers) {
                    let _ = reply.send(Ok(Answered {
                        answer,
                        statement_us,
                        batch,
                    }));
                }
            }
            Err(error) => {
                tracing::warn!(tenant_id = %tenant, operation = T::OPERATION, writes = batch, %error, "a batched verification write failed; its claims retry in a later batch");
                let failure = Arc::new(error);
                for reply in replies {
                    let _ = reply.send(Err(Arc::clone(&failure)));
                }
            }
        }
    }
}

impl Writer {
    /// Apply `writes` in one tenant transaction and return the answers with
    /// the statement's duration in microseconds.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the connection, statement, or commit fails.
    async fn commit<T: Grouped>(
        &self,
        tenant: DataTenantId,
        writes: &[T],
    ) -> Result<(Vec<T::Answer>, u64), SqlError> {
        let mut conn = self.postgres.tenant_conn(tenant).await?;
        let started = Instant::now();
        let answers = T::apply(&self.queue, &mut conn, writes).await?;
        let statement_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        conn.commit().await?;
        Ok((answers, statement_us))
    }
}
