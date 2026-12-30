//! Publication of the lifecycle versions the queue commits.
//!
//! The queue's own trigger numbers every committed status change and marks it
//! pending. [`Publisher`] sweeps what is pending, joins each version with the
//! history it selects, stages it as its row of
//! `bifrost.verification.executions`, and clears the mark once Scribe
//! acknowledged exactly that version. Nothing waits for it: a claim settles
//! in PostgreSQL alone, and whatever publication loses is still pending for
//! the next sweep, here or after a restart, which offers the identical batch.
//!
//! A page costs one PostgreSQL statement and then at most one Bifrost
//! statement, and holds no transaction, lock or connection while it reads
//! Bifrost or waits for Scribe.

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::time::Instant;

use sha2::{Digest as _, Sha256};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_verify::{HistoryFrames as _, StateError};
use vala_verify_history::{
    Committed, End, EndReader, Ends, HistoryError, HistoryKey, Lifecycle, Pointer,
};
use wyrd_server_outbox::{InputActivity, ScribeTable, ScribeWrite};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, PrincipalId};
use wyrd_spec::ids::ExecutionId;
use wyrd_sql::SqlError;
use wyrd_sql::queries::verifier_executions::{PendingLifecycle, PendingPage, PublishedLifecycle};

use super::VerifierRunner;
use crate::control::service::CAPACITY_WAIT;
use crate::history::{HISTORY_TABLE, ScribeFrames, pointer};
use crate::results::ResultRun;

/// Most versions one page reads and publishes.
const PAGE: u32 = 64;

/// Most versions staged and not yet acknowledged. A Scribe outage stops the
/// sweep here and leaves the rest pending in PostgreSQL.
const UNACKNOWLEDGED: usize = 512;

/// Separates a lifecycle batch identity from every other digest.
const BATCH_DOMAIN: &[u8] = b"wyrd.verification.lifecycle.v1";

impl VerifierRunner {
    /// Publish committed lifecycle versions until `stop` is cancelled.
    ///
    /// A version staged and not yet cleared then is swept again by the next
    /// publisher.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled.
    pub(crate) async fn run_publication(&self, stop: CancellationToken) {
        let publisher = Publisher {
            runner: self,
            staged: HashSet::new(),
            clears: JoinSet::new(),
        };
        let _stopped = stop.run_until_cancelled(publisher.run()).await;
    }
}

/// One process's sweep of pending lifecycle versions.
///
/// ponytail: every replica sweeps every tenant and Scribe absorbs the
/// repeats; divide the tenants among replicas if that work ever shows.
struct Publisher<'a> {
    /// The runner whose queue, outbox and reads it uses.
    runner: &'a VerifierRunner,
    /// The versions staged and not yet settled, which a sweep passes over.
    staged: HashSet<(ExecutionId, i64)>,
    /// One task for each of [`Self::staged`], waiting for its
    /// acknowledgement and clearing it.
    clears: JoinSet<(ExecutionId, i64)>,
}

/// One tenant's place in a sweep of the queue.
pub(super) struct Turn {
    /// The tenant.
    pub(super) tenant: DataTenantId,
    /// The last execution read.
    pub(super) after: Option<ExecutionId>,
    /// Most executions its next page reads.
    pub(super) limit: u32,
}

impl Publisher<'_> {
    /// Sweep every poll interval, for as long as it is polled.
    async fn run(mut self) {
        let mut due = tokio::time::interval(self.runner.limits.poll_interval);
        due.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                Some(settled) = self.clears.join_next() => self.settled(settled),
                _ = due.tick() => self.sweep().await,
            }
        }
    }

    /// Forget a version whose clear ended, however it did. Unless it was
    /// cleared, the next sweep finds it again.
    fn settled(&mut self, ended: Result<(ExecutionId, i64), tokio::task::JoinError>) {
        match ended {
            Ok(version) => {
                self.staged.remove(&version);
            }
            Err(error) => tracing::error!(%error, "a lifecycle clear did not end"),
        }
    }

    /// Read every tenant's pending versions once, a page of each in turn, so
    /// one tenant's backlog delays another's by one page.
    async fn sweep(&mut self) {
        let runner = self.runner;
        let tenants = match runner
            .queue
            .tenants_with_pending_publications(&runner.operator)
            .await
        {
            Ok(tenants) => tenants,
            Err(error) => {
                tracing::warn!(%error, "pending lifecycle versions cannot be listed");
                return;
            }
        };
        let mut turns: VecDeque<_> = tenants
            .into_iter()
            .map(|tenant| Turn {
                tenant,
                after: None,
                limit: PAGE,
            })
            .collect();
        while let Some(turn) = turns.pop_front() {
            while self.staged.len() + turn.limit as usize > UNACKNOWLEDGED {
                match self.clears.join_next().await {
                    Some(settled) => self.settled(settled),
                    // A task that did not end leaves its version behind.
                    None => self.staged.clear(),
                }
            }
            turns.extend(self.page(turn).await);
        }
    }

    /// Publish the page `turn` is due and return the tenant's next turn, if
    /// it may have more pending.
    ///
    /// A page whose histories do not fit in memory now is read again half as
    /// long; a single version that does not fit is left pending.
    #[tracing::instrument(name = "verification.publication", skip_all)]
    async fn page(&mut self, turn: Turn) -> Option<Turn> {
        let Turn {
            tenant,
            after,
            limit,
        } = turn;
        let PendingPage { system, mut rows } = match self.pending(tenant, after, limit).await {
            Ok(page) => page,
            Err(error) => {
                tracing::warn!(tenant_id = %tenant, %error, "pending lifecycle versions cannot be read");
                return None;
            }
        };
        let full = rows.len() == limit as usize;
        let next = rows.last().filter(|_| full).map(|last| Turn {
            tenant,
            after: Some(last.execution_id),
            limit: PAGE,
        });
        rows.retain(|row| !self.staged.contains(&(row.execution_id, row.version)));
        match self.ends(tenant, system, &rows).await {
            Ok(ends) => self.stage(tenant, system, &rows, &ends).await,
            Err(StateError::Busy) if limit > 1 => {
                return Some(Turn {
                    tenant,
                    after,
                    limit: limit / 2,
                });
            }
            Err(error) => {
                tracing::warn!(tenant_id = %tenant, %error, "the histories of pending lifecycle versions cannot be read");
            }
        }
        next
    }

    /// One page of `tenant`'s pending versions, in one statement whose
    /// connection is returned before anything else is read.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the read fails.
    async fn pending(
        &self,
        tenant: DataTenantId,
        after: Option<ExecutionId>,
        limit: u32,
    ) -> Result<PendingPage, SqlError> {
        let mut conn = self.runner.postgres.tenant_conn(tenant).await?;
        let page = self
            .runner
            .queue
            .pending_publications(&mut conn, after, limit)
            .await?;
        conn.commit().await?;
        Ok(page)
    }

    /// The verified end of every history `rows` select beyond their input,
    /// read as `system` in one statement; none when there is nothing to read.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when pressure refuses the read or memory
    /// for it, and [`StateError::Unavailable`] when it cannot be made.
    async fn ends(
        &self,
        tenant: DataTenantId,
        system: Option<PrincipalId>,
        rows: &[PendingLifecycle],
    ) -> Result<Ends, StateError> {
        let memory = self.runner.state.resources.memory();
        let selected: Vec<(HistoryKey, Pointer)> = rows
            .iter()
            .filter_map(|row| {
                let selected = row.selected.filter(|selected| selected.revision > 0)?;
                let key = HistoryKey {
                    tenant,
                    execution: row.execution_id,
                    admission_at: row.admission_at,
                };
                Some((key, pointer(selected)))
            })
            .collect();
        if selected.is_empty() {
            return Ok(EndReader::new(memory, &selected)?.finish());
        }
        let runner = self.runner;
        let system = system.ok_or_else(|| {
            StateError::Unavailable("the tenant has no active SYSTEM principal".to_owned())
        })?;
        let query = runner
            .reading(tenant, system, None, [HISTORY_TABLE])
            .await
            .map_err(|error| StateError::Unavailable(error.to_string()))?;
        let mut reader = EndReader::new(memory, &selected)?;
        let mut frames =
            ScribeFrames::ends(query, &selected, memory).admitted(&runner.state, tenant);
        while let Some(frame) = frames.next().await? {
            reader.take(frame);
        }
        Ok(reader.finish())
    }

    /// Stage each of `rows` that `ends` proves, as its own batch, and wait in
    /// the background for its acknowledgement. One that is not proven, or for
    /// which the outbox has no room, stays pending.
    ///
    /// Each reserves its own slot, so a page larger than everything the
    /// outbox can reserve is staged as acknowledgements free slots.
    async fn stage(
        &mut self,
        tenant: DataTenantId,
        system: Option<PrincipalId>,
        rows: &[PendingLifecycle],
        ends: &Ends,
    ) {
        let runner = self.runner;
        let writes: Vec<_> = rows
            .iter()
            .filter_map(|row| Some((row, lifecycle_write(tenant, system, row, Some(ends), None)?)))
            .collect();
        let deadline = Instant::now() + CAPACITY_WAIT;
        for (row, (write, acknowledged)) in writes {
            let Ok(slot) = runner.outbox.reserve_until(1, deadline).await else {
                return;
            };
            slot.stage(tenant, write);
            let published = PublishedLifecycle {
                execution_id: row.execution_id,
                version: row.version,
            };
            self.staged.insert((row.execution_id, row.version));
            let commits = runner.commits.clone();
            self.clears.spawn(async move {
                if acknowledged.await.is_ok()
                    && let Err(error) = commits.progress(tenant, published).await
                {
                    tracing::warn!(execution_id = %published.execution_id, %error, "a published lifecycle version is not cleared; it is published again");
                }
                (published.execution_id, published.version)
            });
        }
    }
}

/// The version `row` commits, not yet joined with the history it selects.
pub(crate) fn committed(row: &PendingLifecycle) -> Committed {
    Committed {
        execution: row.execution_id,
        version: row.version,
        status: row.status,
        selected: row.selected.map(pointer),
        error: row.error.clone(),
        result_id: row.result_id,
    }
}

/// The write of pending `row` for `tenant` with its acknowledgement, once
/// its selected history proves it; `None`, logged, when it does not. A
/// version that selects progress is proven by `ends`. It makes `activity`,
/// the input it confirms, once Scribe acknowledges it.
///
/// Every caller that offers a version offers the same row under the same
/// batch identity, so Scribe keeps one.
///
/// A result names `system`, which produced it for the submitter; every other
/// version names the pair the execution was submitted under.
pub(crate) fn lifecycle_write(
    tenant: DataTenantId,
    system: Option<PrincipalId>,
    row: &PendingLifecycle,
    ends: Option<&Ends>,
    activity: Option<InputActivity>,
) -> Option<(ScribeWrite, oneshot::Receiver<()>)> {
    let refused = |error: &dyn std::fmt::Display| {
        tracing::warn!(tenant_id = %tenant, execution_id = %row.execution_id, version = row.version, %error, "a lifecycle version cannot be published; it stays pending");
    };
    let missing = |revision| HistoryError::Missing { revision };
    let end = match row.selected.map(pointer) {
        None => None,
        Some(input) if input.revision == 0 => Some(End::admitted(input.digest)),
        Some(selected) => Some(
            ends.and_then(|ends| ends.get(row.execution_id).cloned())
                .unwrap_or_else(|| Err(missing(selected.revision)))
                .inspect_err(|error| refused(error))
                .ok()?,
        ),
    };
    let lifecycle = Lifecycle::committed(committed(row), end.as_ref())
        .inspect_err(|error| refused(error))
        .ok()?;
    let run = ResultRun {
        run_id: row.run_id.as_ref(),
        verifier_uid: &row.verifier_card_uid,
        verifier_version: &row.verifier_version,
        card_uid: &row.card_uid,
        subject: None,
        owner_card_uid: row.owner_card_uid.as_ref(),
        group_id: row.group_id.as_ref(),
        deployment_environment: row.deployment_environment.as_deref(),
        binding_id: row.binding_id,
        trigger: row.trigger.as_ref(),
        window: row.window.as_ref(),
    };
    // The row's own instants, not this attempt's, so a repeat is identical.
    let stored = run
        .lifecycle(
            &lifecycle,
            row.origin.clone().into(),
            row.admission_at,
            row.effective_at,
        )
        .inspect_err(|error| refused(error))
        .ok()?;
    let attribution = match (row.result_id, system) {
        (Some(_), Some(system)) => Attribution::new(row.attribution.sub_principal_id, system),
        _ => row.attribution,
    };
    let (sender, acknowledged) = oneshot::channel();
    let write = ScribeWrite::Fenced {
        table: ScribeTable::Executions,
        batch: batch(tenant, row.execution_id, row.version),
        row: stored,
        attribution,
        activity,
        acked: Mutex::new(Some(sender)),
    };
    Some((write, acknowledged))
}

/// The stable batch identity of one committed `version`, the same for every
/// attempt to publish it from any process.
fn batch(tenant: DataTenantId, execution: ExecutionId, version: i64) -> Uuid {
    let digest = Sha256::new()
        .chain_update(BATCH_DOMAIN)
        .chain_update(tenant.as_uuid().as_bytes())
        .chain_update(execution.as_uuid().as_bytes())
        .chain_update(version.to_be_bytes())
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}
