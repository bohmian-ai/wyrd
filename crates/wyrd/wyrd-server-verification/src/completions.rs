//! Group commit of completed Verifier runs.
//!
//! A run that completes queues its completion and waits for the reply. A
//! fixed set of [`FLUSHERS`] flush tasks each take everything queued, up to
//! [`BATCH`] runs, and settle each tenant's share in one tenant transaction
//! through [`VerifierExecutionQueue::complete_many`]; each run's result was
//! acknowledged by Scribe before it queued its completion. Under
//! load one transaction settles many runs; an idle process settles a lone run
//! at once. A queued run is taken by the next free flush task, so no run waits
//! for another run to arrive, and settlement holds at most [`FLUSHERS`]
//! app-pool connections whatever the tenant count, leaving the rest of the
//! shared pool to Bifrost and the gateway.
//!
//! A flush that fails answers each of its runs with the failure; the runner
//! retries under its lease with backoff and the run joins a later batch, so
//! a failed group never fans out into one transaction per run. Only a run
//! whose flush task is gone — the queue closed at shutdown or the task
//! panicked — gets no reply and settles alone through the runner's single
//! settlement.

use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};
use wyrd_spec::DataTenantId;
use wyrd_sql::queries::verifier_executions::{Completion, Settlement, VerifierExecutionQueue};
use wyrd_sql::{SqlError, WyrdPostgres};

/// Flush tasks in the process, and so the most app-pool connections
/// settlement holds at once.
///
/// More than one lets the next batch gather and start while another commits;
/// the bound keeps settlement a fixed share of the pool every server
/// capability draws from.
const FLUSHERS: usize = 4;

/// Most queued runs one flush task takes at once, bounding one turn's work.
const BATCH: usize = 512;

/// Why one run's completion did not settle.
///
/// The runner logs it and retries the settlement while its lease holds.
#[derive(Debug, thiserror::Error)]
pub(super) enum SettleError {
    /// The run's own transaction failed.
    #[error(transparent)]
    Sql(#[from] SqlError),
    /// The batch that held the run failed; every run in it shares the one
    /// failure, and nothing was applied.
    #[error("the batched settlement failed: {0}")]
    Batch(#[source] Arc<SqlError>),
}

/// One run waiting for a flush to complete it.
struct Waiting {
    /// The run's tenant, whose transaction completes it.
    tenant: DataTenantId,
    /// The completion to apply.
    completion: Completion,
    /// Receives the settlement once the flush commits, or the failure of
    /// the flush that held the run.
    reply: oneshot::Sender<Result<Settled, Arc<SqlError>>>,
}

/// A committed flush's answer to one of its runs.
struct Settled {
    /// The run's settlement.
    settlement: Settlement,
    /// Duration of the shared batched statement, in microseconds.
    statement_us: u64,
    /// Runs the shared statement settled.
    batch: usize,
}

/// Handle every completing run queues its completion on.
///
/// Dropping it closes the queue; each flush task settles what is already
/// queued and then exits.
pub(super) struct Completions {
    /// Queue the flush tasks drain. Its length is bounded by the runner's
    /// execution slots, since each queued run holds one until it is answered.
    queue: mpsc::UnboundedSender<Waiting>,
    /// Test-only crash switch the flush tasks check after taking runs.
    #[cfg(any(test, feature = "test-support"))]
    crash: Arc<std::sync::OnceLock<super::CapabilityCrash>>,
}

/// One flush task's dependencies and its share of the queue.
struct Flusher {
    /// Wyrd Postgres owner that opens each tenant transaction.
    postgres: WyrdPostgres,
    /// Queue owning the batched completion statement.
    queue: VerifierExecutionQueue,
    /// The queue every flush task takes from; the task holding the lock waits
    /// for the next run and takes everything queued with it.
    waiting: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Waiting>>>,
    /// Test-only crash switch checked after taking runs.
    #[cfg(any(test, feature = "test-support"))]
    crash: Arc<std::sync::OnceLock<super::CapabilityCrash>>,
}

impl Completions {
    /// Start [`FLUSHERS`] flush tasks over `postgres` and `queue`.
    ///
    /// # Panics
    /// Panics when called outside a Tokio runtime, which spawning requires.
    pub(super) fn new(postgres: &WyrdPostgres, queue: VerifierExecutionQueue) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        let waiting = Arc::new(tokio::sync::Mutex::new(receiver));
        #[cfg(any(test, feature = "test-support"))]
        let crash = Arc::new(std::sync::OnceLock::new());
        for _ in 0..FLUSHERS {
            let flusher = Flusher {
                postgres: postgres.clone(),
                queue,
                waiting: Arc::clone(&waiting),
                #[cfg(any(test, feature = "test-support"))]
                crash: Arc::clone(&crash),
            };
            tokio::spawn(flusher.run());
        }
        Self {
            queue: sender,
            #[cfg(any(test, feature = "test-support"))]
            crash,
        }
    }

    /// Let `crash` panic a flush task after it takes queued runs. Only the
    /// first switch armed takes effect.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn arm_crash(&self, crash: super::CapabilityCrash) {
        let _ = self.crash.set(crash);
    }

    /// Complete one run of `tenant` in a group commit with the other
    /// completing runs.
    ///
    /// The shared statement is recorded on the caller's span as a
    /// `complete_many` child carrying its duration and batch size, as the
    /// claim statement is, so every attempt's trace still covers settlement.
    ///
    /// Returns the committed settlement, or `None` when no flush task
    /// remains to take the run, so the caller settles it alone.
    ///
    /// # Errors
    /// Returns [`SettleError::Batch`] carrying the failure of the batch that
    /// held this run; nothing was applied, and the caller retries it through
    /// a later batch.
    pub(super) async fn complete(
        &self,
        tenant: DataTenantId,
        completion: Completion,
    ) -> Result<Option<Settlement>, SettleError> {
        let (reply, settled) = oneshot::channel();
        if self
            .queue
            .send(Waiting {
                tenant,
                completion,
                reply,
            })
            .is_err()
        {
            return Ok(None);
        }
        let Ok(settled) = settled.await else {
            return Ok(None);
        };
        let settled = settled.map_err(SettleError::Batch)?;
        drop(tracing::info_span!(
            "complete_many",
            operation = "verification.executions.complete_many",
            statement_us = settled.statement_us,
            batch = settled.batch,
        ));
        Ok(Some(settled.settlement))
    }
}

impl Flusher {
    /// Take everything queued, settle it one tenant transaction at a time,
    /// and repeat until the queue closes and empties.
    ///
    /// The lock is held only while waiting for and taking runs, so the other
    /// tasks flush meanwhile. A panic ends only this task; the runs it held
    /// get no reply and settle alone.
    ///
    /// # Panics
    /// Panics after taking queued runs when a test armed a completion flush
    /// crash through `CapabilityCrash::crash_next_completion_flush`.
    async fn run(self) {
        let mut batch = Vec::with_capacity(BATCH);
        loop {
            if self.waiting.lock().await.recv_many(&mut batch, BATCH).await == 0 {
                return;
            }
            #[cfg(any(test, feature = "test-support"))]
            if let Some(crash) = self.crash.get() {
                crash.check_completion_flush();
            }
            batch.sort_by_key(|waiting| waiting.tenant);
            while let Some(tenant) = batch.last().map(|waiting| waiting.tenant) {
                let first = batch.partition_point(|waiting| waiting.tenant < tenant);
                let runs = batch.split_off(first);
                self.flush(tenant, runs).await;
            }
        }
    }

    /// Settle one tenant's `runs` in one transaction and reply to each run.
    ///
    /// A failure is logged and answers every run with it, so each retries
    /// through a later batch.
    async fn flush(&self, tenant: DataTenantId, runs: Vec<Waiting>) {
        let (completions, replies): (Vec<_>, Vec<_>) = runs
            .into_iter()
            .map(|waiting| (waiting.completion, waiting.reply))
            .unzip();
        let batch = completions.len();
        match self.commit(tenant, &completions).await {
            Ok((settlements, statement_us)) => {
                for (reply, settlement) in replies.into_iter().zip(settlements) {
                    let _ = reply.send(Ok(Settled {
                        settlement,
                        statement_us,
                        batch,
                    }));
                }
            }
            Err(error) => {
                tracing::warn!(tenant_id = %tenant, runs = batch, %error, "a batched verification settlement failed; its runs retry in a later batch");
                let failure = Arc::new(error);
                for reply in replies {
                    let _ = reply.send(Err(failure.clone()));
                }
            }
        }
    }

    /// Complete `completions` in one tenant transaction and return the
    /// settlements with the batched statement's duration in microseconds.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the connection, statement, or commit fails.
    async fn commit(
        &self,
        tenant: DataTenantId,
        completions: &[Completion],
    ) -> Result<(Vec<Settlement>, u64), SqlError> {
        let mut conn = self.postgres.tenant_conn(tenant).await?;
        let started = std::time::Instant::now();
        let settlements = self.queue.complete_many(&mut conn, completions).await?;
        let statement_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        conn.commit().await?;
        Ok((settlements, statement_us))
    }
}
