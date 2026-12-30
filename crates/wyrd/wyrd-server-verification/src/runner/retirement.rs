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
    /// It is proven, but another writer held or changed its row.
    Deferred,
}

impl Reason {
    /// Every reason, in the order of [`Retained::held`].
    const ALL: [Self; 5] = [
        Self::Recent,
        Self::Unpublished,
        Self::Unproven,
        Self::Unavailable,
        Self::Deferred,
    ];

    /// The metric label.
    const fn label(self) -> &'static str {
        match self {
            Self::Recent => "recent",
            Self::Unpublished => "unpublished",
            Self::Unproven => "unproven",
            Self::Unavailable => "unavailable",
            Self::Deferred => "deferred",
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

/// One tenant's place in a sweep.
struct Turn {
    /// The tenant.
    tenant: DataTenantId,
    /// The last execution the sweep looks at.
    through: ExecutionId,
    /// The last execution read.
    after: Option<ExecutionId>,
    /// Most executions its next page reads.
    limit: u32,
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

    /// Look once at every job that had settled when its tenant was listed.
    ///
    /// Tenants are listed a page at a time between rounds of one page each, so
    /// a backlog delays any other tenant by one page a round. What settles
    /// after a tenant is listed waits for the next sweep, so arrivals cannot
    /// keep this one from ending.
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
        let mut before = None;
        let mut listed = false;
        let mut turns = VecDeque::new();
        loop {
            if !listed {
                let tenants = runner
                    .queue
                    .settled_tenants(&runner.operator, before, TENANTS)
                    .await?;
                listed = tenants.len() < TENANTS as usize;
                before = tenants.last().map(|last| last.tenant);
                turns.extend(tenants.into_iter().map(|found| Turn {
                    tenant: found.tenant,
                    through: found.through,
                    after: None,
                    limit: PAGE,
                }));
            }
            if turns.is_empty() {
                return missed.map_or(Ok(retained), Err);
            }
            for turn in std::mem::take(&mut turns) {
                let tenant = turn.tenant;
                match self.page(turn, &mut retained).await {
                    Ok(next) => turns.extend(next),
                    Err(error) => {
                        tracing::warn!(tenant_id = %tenant, %error, "settled jobs cannot be read or removed");
                        missed = Some(error);
                    }
                }
            }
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
            through,
            limit,
            ..
        } = turn;
        let SettledPage { system, jobs } = self.settled(&turn).await?;
        let free: Vec<_> = jobs
            .iter()
            .filter(|job| job.hold.is_none())
            .map(|job| &job.lifecycle)
            .collect();
        let (proven, refused) = match self.proven(tenant, system, &free).await {
            Ok(proven) => (proven, Reason::Unproven),
            Err(StateError::Busy) if limit > 1 => {
                return Ok(Some(Turn {
                    limit: limit / 2,
                    ..turn
                }));
            }
            Err(error) => {
                tracing::warn!(tenant_id = %tenant, %error, "settled jobs cannot be proven published");
                (Vec::new(), Reason::Unavailable)
            }
        };
        let told: HashSet<_> = proven.iter().map(|job| job.execution_id).collect();
        let deferred = if proven.is_empty() {
            Vec::new()
        } else {
            self.remove(tenant, &proven).await?
        };
        for SettledJob {
            lifecycle,
            age,
            hold,
        } in &jobs
        {
            let reason = match hold {
                Some(SettledHold::Recent) => Reason::Recent,
                Some(SettledHold::Unpublished) => Reason::Unpublished,
                None if !told.contains(&lifecycle.execution_id) => refused,
                None if deferred.contains(&lifecycle.execution_id) => Reason::Deferred,
                None => continue,
            };
            retained.count(reason, *age);
        }
        let next = jobs.last().filter(|_| jobs.len() == limit as usize);
        Ok(next.map(|last| Turn {
            tenant,
            through,
            after: Some(last.lifecycle.execution_id),
            limit: PAGE,
        }))
    }

    /// The page `turn` is due, in one statement whose connection
    /// is returned before anything else is read.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the read fails.
    async fn settled(&self, turn: &Turn) -> Result<SettledPage, SqlError> {
        let runner = self.runner;
        let mut conn = runner.postgres.tenant_conn(turn.tenant).await?;
        let page = runner
            .queue
            .settled_jobs(&mut conn, turn.after, turn.through, turn.limit)
            .await?;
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

    /// Remove each of `proven` its row still allows, in one transaction, and
    /// return those still queued that it left.
    ///
    /// # Errors
    /// Returns [`SqlError`] when it may not have been applied. The next sweep
    /// finds whatever is left.
    async fn remove(
        &self,
        tenant: DataTenantId,
        proven: &[PublishedLifecycle],
    ) -> Result<Vec<ExecutionId>, SqlError> {
        let runner = self.runner;
        let mut conn = runner.postgres.tenant_conn(tenant).await?;
        let removal = runner.queue.remove_settled(&mut conn, proven).await?;
        conn.commit().await?;
        tracing::debug!(tenant_id = %tenant, proven = proven.len(), removed = removal.removed.len(), "removed settled jobs");
        Ok(removal.deferred)
    }
}
