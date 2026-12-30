//! Removal of settled jobs from the queue once Bifrost answers for them.
//!
//! [`Retirement`] sweeps every tenant's settled jobs in bounded pages. Of a
//! page it reads which jobs nothing in the queue holds any longer, proves
//! those published through the reader that will serve them afterwards, and
//! removes the proven ones in a transaction that rechecks each row. No
//! transaction, lock or connection is held while Bifrost is read, and nothing
//! waits for it. A job it cannot prove stays, delays no later page and is
//! looked at again by the next sweep.
//!
//! A page costs at most two PostgreSQL statements around one Bifrost
//! statement, whoever produced its jobs and whomever they served: it is the
//! tenant's own maintenance, read as its SYSTEM principal on two tables.

use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use vala_verify::StateError;
use wyrd_server_foundation::metrics::{
    VERIFICATION_RETAINED_JOBS, VERIFICATION_RETAINED_OLDEST_SECONDS,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::PrincipalId;
use wyrd_spec::ids::ExecutionId;
use wyrd_sql::SqlError;
use wyrd_sql::queries::verifier_executions::{
    PendingLifecycle, PublishedLifecycle, SettledHold, SettledJob, SettledPage,
};

use super::VerifierRunner;
use super::publication::Turn;
use crate::history::HISTORY_TABLE;
use crate::hosted::blocks::as_admitted_operation;
use crate::published::{EXECUTIONS_TABLE, PublishedReader};

/// Most settled jobs one page reads, proves and removes.
const PAGE: u32 = 64;

/// Most tenants one discovery page lists, which then take turns.
const TENANTS: u32 = 64;

impl VerifierRunner {
    /// Remove settled jobs proven published until `stop` is cancelled.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime with time enabled.
    pub(crate) async fn run_retirement(&self, stop: CancellationToken) {
        let sweeps = Box::pin(Retirement { runner: self }.run());
        let _stopped = stop.run_until_cancelled(sweeps).await;
    }
}

/// Why a sweep left a settled job in the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    /// It settled less than five minutes ago.
    Recent,
    /// Its last version is not acknowledged as published.
    Unpublished,
    /// What is published of it is missing, unreadable or contradicts it.
    Unproven,
    /// Bifrost could not be asked about it.
    Unavailable,
}

impl Reason {
    /// Every reason, in the order of [`Retained::held`].
    const ALL: [Self; 4] = [
        Self::Recent,
        Self::Unpublished,
        Self::Unproven,
        Self::Unavailable,
    ];

    /// The metric label.
    const fn label(self) -> &'static str {
        match self {
            Self::Recent => "recent",
            Self::Unpublished => "unpublished",
            Self::Unproven => "unproven",
            Self::Unavailable => "unavailable",
        }
    }
}

/// The settled jobs one sweep left in the queue.
#[derive(Debug, Default)]
struct Retained {
    /// How many each reason held, and the age of the oldest.
    held: [(u32, Duration); Reason::ALL.len()],
}

impl Retained {
    /// Count a job that settled `age` ago and `reason` holds.
    fn count(&mut self, reason: Reason, age: Duration) {
        let (jobs, oldest) = &mut self.held[reason as usize];
        *jobs = jobs.saturating_add(1);
        *oldest = age.max(*oldest);
    }

    /// Publish both gauges of every reason, those holding none included.
    fn report(&self) {
        for (reason, (jobs, oldest)) in Reason::ALL.into_iter().zip(self.held) {
            let reason = reason.label();
            metrics::gauge!(VERIFICATION_RETAINED_JOBS, "reason" => reason).set(f64::from(jobs));
            metrics::gauge!(VERIFICATION_RETAINED_OLDEST_SECONDS, "reason" => reason)
                .set(oldest.as_secs_f64());
        }
    }
}

/// One process's sweep of settled jobs.
///
/// ponytail: every replica sweeps every tenant and a removal finds nothing
/// left to do; divide the tenants among replicas if that work ever shows.
struct Retirement<'a> {
    /// The runner whose queue, reads and memory it uses.
    runner: &'a VerifierRunner,
}

impl Retirement<'_> {
    /// Sweep every retirement interval, for as long as it is polled.
    async fn run(self) {
        let mut due = tokio::time::interval(self.runner.limits.retirement_interval);
        due.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            due.tick().await;
            match self.sweep().await {
                Ok(retained) => retained.report(),
                Err(error) => {
                    tracing::warn!(%error, "settled jobs were not all looked at; the last complete counts stand");
                }
            }
        }
    }

    /// Look at every settled job once, a page of each listed tenant in turn,
    /// so one tenant's backlog delays another's by one page.
    ///
    /// A tenant whose jobs cannot be read is left for the next sweep, which
    /// the rest of this one does not wait for.
    ///
    /// # Errors
    /// Returns the last [`SqlError`] that kept a tenant or job from being
    /// looked at.
    async fn sweep(&self) -> Result<Retained, SqlError> {
        let runner = self.runner;
        let mut retained = Retained::default();
        let mut missed = None;
        let mut after = None;
        loop {
            let tenants = runner
                .queue
                .queued_tenants(&runner.operator, after, TENANTS)
                .await?;
            let last = tenants.last().copied();
            let full = tenants.len() == TENANTS as usize;
            let mut turns: VecDeque<_> = tenants
                .into_iter()
                .map(|tenant| Turn {
                    tenant,
                    after: None,
                    limit: PAGE,
                })
                .collect();
            while let Some(turn) = turns.pop_front() {
                let tenant = turn.tenant;
                match self.page(turn, &mut retained).await {
                    Ok(next) => turns.extend(next),
                    Err(error) => {
                        tracing::warn!(tenant_id = %tenant, %error, "settled jobs cannot be read or removed");
                        missed = Some(error);
                    }
                }
            }
            if !full {
                return missed.map_or(Ok(retained), Err);
            }
            after = last;
        }
    }

    /// Remove what the page `turn` is due proves, count what it keeps in
    /// `retained`, and return the tenant's next turn, if it may have more.
    ///
    /// A page whose histories do not fit in memory now is read again half as
    /// long; a single job that does not fit is kept.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the page cannot be read or its removal may
    /// not have been applied.
    #[tracing::instrument(name = "verification.retirement", skip_all)]
    async fn page(&self, turn: Turn, retained: &mut Retained) -> Result<Option<Turn>, SqlError> {
        let Turn {
            tenant,
            after,
            limit,
        } = turn;
        let SettledPage { system, jobs } = self.settled(tenant, after, limit).await?;
        let free: Vec<_> = jobs
            .iter()
            .filter(|job| job.hold.is_none())
            .map(|job| &job.lifecycle)
            .collect();
        let (proven, refused) = match self.proven(tenant, system, &free).await {
            Ok(proven) => (proven, Reason::Unproven),
            Err(StateError::Busy) if limit > 1 => {
                return Ok(Some(Turn {
                    tenant,
                    after,
                    limit: limit / 2,
                }));
            }
            Err(error) => {
                tracing::warn!(tenant_id = %tenant, %error, "settled jobs cannot be proven published");
                (Vec::new(), Reason::Unavailable)
            }
        };
        let told: HashSet<_> = proven.iter().map(|job| job.execution_id).collect();
        for SettledJob {
            lifecycle,
            age,
            hold,
        } in &jobs
        {
            let reason = match hold {
                Some(SettledHold::Recent) => Reason::Recent,
                Some(SettledHold::Unpublished) => Reason::Unpublished,
                None if told.contains(&lifecycle.execution_id) => continue,
                None => refused,
            };
            retained.count(reason, *age);
        }
        if !proven.is_empty() {
            self.remove(tenant, &proven).await?;
        }
        let next = jobs.last().filter(|_| jobs.len() == limit as usize);
        Ok(next.map(|last| Turn {
            tenant,
            after: Some(last.lifecycle.execution_id),
            limit: PAGE,
        }))
    }

    /// One page of `tenant`'s settled jobs, in one statement whose connection
    /// is returned before anything else is read.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the read fails.
    async fn settled(
        &self,
        tenant: DataTenantId,
        after: Option<ExecutionId>,
        limit: u32,
    ) -> Result<SettledPage, SqlError> {
        let runner = self.runner;
        let mut conn = runner.postgres.tenant_conn(tenant).await?;
        let page = runner.queue.settled_jobs(&mut conn, after, limit).await?;
        conn.commit().await?;
        Ok(page)
    }

    /// Which of `jobs` are published whole, read as `system` in one
    /// statement; none when there is nothing to ask.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when pressure refuses the read or memory
    /// for it, and [`StateError::Unavailable`] when it cannot be made.
    async fn proven(
        &self,
        tenant: DataTenantId,
        system: Option<PrincipalId>,
        jobs: &[&PendingLifecycle],
    ) -> Result<Vec<PublishedLifecycle>, StateError> {
        if jobs.is_empty() {
            return Ok(Vec::new());
        }
        let runner = self.runner;
        let system = system.ok_or_else(|| {
            StateError::Unavailable("the tenant has no active SYSTEM principal".to_owned())
        })?;
        let query = runner
            .reading(tenant, system, None, [EXECUTIONS_TABLE, HISTORY_TABLE])
            .await
            .map_err(|error| StateError::Unavailable(error.to_string()))?;
        let reader = PublishedReader::new(&query, tenant, runner.state.resources.memory());
        as_admitted_operation(
            &runner.state,
            tenant,
            tokio::time::Instant::now(),
            reader.proven(jobs),
        )
        .await
        .map_err(|_paused| StateError::Busy)?
    }

    /// Remove each of `proven` its row still allows, in one transaction.
    ///
    /// # Errors
    /// Returns [`SqlError`] when it may not have been applied. The next sweep
    /// finds whatever is left.
    async fn remove(
        &self,
        tenant: DataTenantId,
        proven: &[PublishedLifecycle],
    ) -> Result<(), SqlError> {
        let runner = self.runner;
        let mut conn = runner.postgres.tenant_conn(tenant).await?;
        let removed = runner.queue.remove_settled(&mut conn, proven).await?;
        conn.commit().await?;
        tracing::debug!(tenant_id = %tenant, proven = proven.len(), removed = removed.len(), "removed settled jobs");
        Ok(())
    }
}
