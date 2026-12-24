//! Supervision for Forge leadership, hinted promotion and the leader timer.

use std::sync::Arc;
#[cfg(feature = "test-support")]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "test-support")]
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::error::ForgeError;
use super::leadership::{ForgeHeldTerm, LEADER_HEARTBEAT};
use super::{Forge, ForgeRoleReadiness, ForgeWorker, ForgeWorkerConfig};
use bifrost_storage::catalog::TenantTableBinding;
use bifrost_storage::maintenance::StagingFileCommitted;

/// Test-tier control and observation for a supervised production scheduler loop.
///
/// The trigger only wakes the already-running [`Forge::run`] loop. It never
/// constructs a scheduler, claims work, or executes a planning pass itself.
#[derive(Clone, Default)]
#[cfg(feature = "test-support")]
pub struct ForgeSchedulerTrigger {
    /// Wakeup consumed by the production supervisor select loop.
    requested: Arc<Notify>,
    /// Wakeup consumed by the leader maintenance timer loop.
    maintenance: Arc<Notify>,
    /// Completed scheduler passes observed after their durable result returns.
    completed: Arc<AtomicUsize>,
    /// Wakeup for deterministic test waits on completed passes.
    completed_ready: Arc<Notify>,
    /// Optional stable scheduler owner shared across reconstructed test supervisors.
    #[cfg(feature = "test-support")]
    owner: Arc<std::sync::Mutex<Option<Uuid>>>,
}

#[cfg(feature = "test-support")]
impl ForgeSchedulerTrigger {
    /// Construct an idle control for one supervised Forge owner.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Construct a trigger whose real supervisor renews one stable test lease owner.
    ///
    /// This preserves production scheduling and supervision while allowing a
    /// restart fixture to reconstruct its Forge graph before the prior lease TTL.
    /// The scenario then owns every promotion sweep: the supervisor's
    /// heartbeats only renew the leader term, and debt is swept only on the
    /// passes [`Self::request_pass`] asks for.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn with_owner_for_test(owner: Uuid) -> Self {
        let trigger = Self::default();
        *trigger
            .owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(owner);
        trigger
    }

    /// Return the stable fixture owner selected for this supervised scheduler.
    #[cfg(feature = "test-support")]
    pub(super) fn owner_for_test(&self) -> Option<Uuid> {
        *self
            .owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Request one pass from the production scheduler loop.
    pub fn request_pass(&self) {
        self.requested.notify_one();
    }

    /// Request one leader maintenance pass from the production timer loop.
    ///
    /// The pass runs manifest rewrite, snapshot expiry and cleanup exactly as
    /// one timer tick does, and counts as one completed pass.
    pub fn request_maintenance(&self) {
        self.maintenance.notify_one();
    }

    /// Return the number of production scheduler passes that have returned.
    #[must_use]
    pub fn completed_passes(&self) -> usize {
        self.completed.load(Ordering::Acquire)
    }

    /// Wait until at least `expected` supervised passes have returned.
    ///
    /// The notification is registered before inspecting the atomic count, so
    /// a scheduler result racing this wait cannot be lost.
    pub async fn wait_for_passes_at_least(&self, expected: usize) {
        loop {
            let notified = self.completed_ready.notified();
            if self.completed_passes() >= expected {
                return;
            }
            notified.await;
        }
    }

    /// Wait for one request without exposing the scheduler loop to tests.
    async fn wait_for_request(&self) {
        self.requested.notified().await;
    }

    /// Wait for one maintenance request without exposing the timer loop.
    async fn wait_for_maintenance(&self) {
        self.maintenance.notified().await;
    }

    /// Record that the real supervised pass returned, including handled failures.
    fn record_completed_pass(&self) {
        self.completed.fetch_add(1, Ordering::AcqRel);
        self.completed_ready.notify_waiters();
    }
}

/// Why the renewal loop asks the supervisor for one promotion-debt sweep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForgeSweep {
    /// Production acquired a new term, so its debt is recovered at once.
    Acquired,
    /// A test-owned trigger requested one pass, recorded once it sweeps.
    Requested,
}

/// Clears one Forge role's readiness when its supervised loop stops.
///
/// Every exit — clean shutdown, construction failure, or an unwind — runs the
/// same clear, so no path can leave a stopped role advertising itself.
struct ForgeReadinessGuard(ForgeRoleReadiness);

impl Drop for ForgeReadinessGuard {
    fn drop(&mut self) {
        self.0.publish(false);
    }
}

/// The two facts a coordinator needs before it advertises itself.
///
/// The renewal loop and the supervisor each report only their own fact, so a
/// successful renewal cannot hide a failing debt read, nor the reverse.
///
/// Both loops are joined in [`Forge::run`]'s one task and never await between
/// checking the term, recording a fact and publishing, so those steps cannot
/// interleave. The atomics only keep that task's future `Send`; spawning
/// either loop separately would need a lock around each transition.
struct CoordinatorReadiness {
    /// Role bit `/readyz` observes.
    role: ForgeRoleReadiness,
    /// Whether the last election heartbeat reached its row.
    renewed: AtomicBool,
    /// Whether this replica owes no unread promotion debt: it stands by, or
    /// the last debt read of the term it holds succeeded. Each acquired term
    /// starts unread.
    debt_read: AtomicBool,
}

impl CoordinatorReadiness {
    /// Starts unready, before any heartbeat or debt read.
    fn new(role: ForgeRoleReadiness) -> Self {
        Self {
            role,
            renewed: AtomicBool::new(false),
            debt_read: AtomicBool::new(false),
        }
    }

    /// Records a heartbeat that acquired a new term, whose debt is unread.
    fn acquired(&self) {
        self.debt_read.store(false, Ordering::Release);
        self.renewed.store(true, Ordering::Release);
        self.publish();
    }

    /// Records a heartbeat that renewed the held term, leaving its debt read
    /// as it was.
    fn renewed(&self) {
        self.renewed.store(true, Ordering::Release);
        self.publish();
    }

    /// Records a heartbeat that found another live leader, so no debt is owed.
    fn standby(&self) {
        self.debt_read.store(true, Ordering::Release);
        self.renewed.store(true, Ordering::Release);
        self.publish();
    }

    /// Records a heartbeat that failed to reach the election row.
    fn renewal_failed(&self) {
        self.renewed.store(false, Ordering::Release);
        self.publish();
    }

    /// Records whether the held term's promotion debt was readable.
    fn set_debt_read(&self, debt_read: bool) {
        self.debt_read.store(debt_read, Ordering::Release);
        self.publish();
    }

    /// Advertises the role only while both facts hold.
    fn publish(&self) {
        self.role.publish(
            self.renewed.load(Ordering::Acquire) && self.debt_read.load(Ordering::Acquire),
        );
    }
}

impl Forge {
    /// Runs leader election, hinted promotion and the leader's maintenance
    /// timer until cancellation.
    ///
    /// Every coordinator contends for the one leader term on a heartbeat and
    /// promotes the Scribe hot objects its own hints name, through a private
    /// attempt executor. Term renewal is the only election path and runs in
    /// its own loop, so neither promotion, the debt sweep nor maintenance can
    /// delay it. Acquiring the term asks the supervisor for an immediate
    /// `file_list` promotion-debt sweep, and the term holder sweeps again on
    /// every heartbeat; under a test-owned trigger it sweeps only on the
    /// passes that trigger requests. A separate timer runs the leader's
    /// Iceberg maintenance pass. The term is resigned on stop, so a standby
    /// takes over at once.
    ///
    /// # Errors
    /// Returns [`ForgeError::AlreadyRunning`] for duplicate supervision or a
    /// construction error before the loop starts. Per-pass failures are logged
    /// and retried on the next pass.
    ///
    /// # Cancellation
    ///
    /// Cancellation interrupts idle waits, promotions and passes at their own
    /// durable boundaries; an interrupted attempt is recovered from its row.
    pub async fn run(
        self: &Arc<Self>,
        shutdown: CancellationToken,
        readiness: ForgeRoleReadiness,
    ) -> Result<(), ForgeError> {
        let _guard = self.acquire_run_guard()?;
        // Cleared whenever this loop stops for any reason, so routing closes
        // before the process finishes draining rather than after.
        let _readiness = ForgeReadinessGuard(readiness.clone());
        let readiness = CoordinatorReadiness::new(readiness);
        let executor = ForgeWorker::new(
            Arc::clone(self),
            ForgeWorkerConfig::default(),
            Uuid::now_v7(),
        )?;
        // A test that owns the trigger arranges its scenario first: every
        // loop waits one full period before its first tick, heartbeats only
        // renew the term, and debt is swept only on the passes it requests.
        #[cfg(feature = "test-support")]
        let quiet = self
            .core
            .scheduler_trigger
            .as_ref()
            .and_then(ForgeSchedulerTrigger::owner_for_test)
            .is_some();
        #[cfg(not(feature = "test-support"))]
        let quiet = false;
        let (sweeps, requested) = unbounded_channel();
        tokio::join!(
            self.renew(&shutdown, &readiness, &sweeps, quiet),
            self.supervise(&executor, &shutdown, &readiness, requested, quiet),
            self.maintain(&executor, &shutdown, quiet),
        );
        if let Err(error) = self.leadership.resign().await {
            tracing::warn!(error = %error, "Forge leader term was not resigned; it will expire");
        }
        Ok(())
    }

    /// Renews or contends for the leader term on its own heartbeat until stop.
    ///
    /// This is the only caller of
    /// [`super::leadership::ForgeLeadership::heartbeat`], and it awaits
    /// nothing but the election row, so promotion, sweeps and maintenance can
    /// never delay renewal past the term. A renewal that fails or outlives the
    /// term revokes it and clears readiness. A successful one restores
    /// readiness only for a standby or for a term whose last debt read
    /// succeeded; a newly acquired term stays unready until its first one.
    ///
    /// Sweeps are handed to the supervisor without waiting: one for each
    /// production acquisition, so a new leader recovers promotion debt at
    /// once, and one for each test-requested pass, which the supervisor
    /// records as completed after it sweeps. `quiet` marks a test-owned
    /// trigger: the first renewal waits one period and acquisitions request
    /// no sweep.
    async fn renew(
        &self,
        shutdown: &CancellationToken,
        readiness: &CoordinatorReadiness,
        sweeps: &UnboundedSender<ForgeSweep>,
        quiet: bool,
    ) {
        let now = tokio::time::Instant::now();
        let mut heartbeat = tokio::time::interval_at(
            if quiet { now + LEADER_HEARTBEAT } else { now },
            LEADER_HEARTBEAT,
        );
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let sweep = tokio::select! {
                () = shutdown.cancelled() => break,
                _ = heartbeat.tick() => {
                    let acquired = self.renew_term(shutdown, readiness).await;
                    (acquired && !quiet).then_some(ForgeSweep::Acquired)
                }
                () = self.await_triggered_pass() => {
                    self.renew_term(shutdown, readiness).await;
                    Some(ForgeSweep::Requested)
                }
            };
            // A closed receiver means the supervisor stopped with the process.
            if let Some(sweep) = sweep {
                let _ = sweeps.send(sweep);
            }
        }
    }

    /// Runs one renewal or contention and records its outcome for readiness.
    ///
    /// A replica that finds another live leader is a healthy standby; one that
    /// acquires a term is unready until that term's promotion debt is read.
    /// Returns whether this call acquired a new term.
    async fn renew_term(
        &self,
        shutdown: &CancellationToken,
        readiness: &CoordinatorReadiness,
    ) -> bool {
        match self.leadership.heartbeat(shutdown).await {
            Ok(true) => {
                readiness.acquired();
                true
            }
            Ok(false) => {
                if self.leadership.held().is_some() {
                    readiness.renewed();
                } else {
                    readiness.standby();
                }
                false
            }
            Err(error) => {
                tracing::error!(error = %error, "Forge leader term renewal failed");
                // Cleared before the next renewal, so a coordinator whose
                // election row is unreachable stops being routed to at once.
                readiness.renewal_failed();
                false
            }
        }
    }

    /// Promotes hinted tables and sweeps promotion debt until stop.
    ///
    /// Production sweeps on every heartbeat after the first, and on every
    /// acquisition the renewal loop reports. Under a test-owned trigger
    /// (`quiet`) only the requested passes sweep.
    async fn supervise(
        &self,
        executor: &ForgeWorker,
        shutdown: &CancellationToken,
        readiness: &CoordinatorReadiness,
        mut requested: UnboundedReceiver<ForgeSweep>,
        quiet: bool,
    ) {
        let mut heartbeat = tokio::time::interval_at(
            tokio::time::Instant::now() + LEADER_HEARTBEAT,
            LEADER_HEARTBEAT,
        );
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut hints_open = true;
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                hint = self.receive_hint(), if hints_open => {
                    match hint {
                        Some(hint) => {
                            let (binding, _) = hint.into_parts();
                            self.promote_hinted(executor, binding, shutdown).await;
                        }
                        None => hints_open = false,
                    }
                }
                _ = heartbeat.tick(), if !quiet => self.run_pass(executor, shutdown, readiness).await,
                Some(sweep) = requested.recv() => {
                    self.run_pass(executor, shutdown, readiness).await;
                    #[cfg(feature = "test-support")]
                    if sweep == ForgeSweep::Requested {
                        self.record_completed_pass();
                    }
                    #[cfg(not(feature = "test-support"))]
                    let _ = sweep;
                }
            }
        }
    }

    /// Runs the leader maintenance timer until stop.
    ///
    /// Like `RisingWave`'s GC loop, the first tick fires at once. A replica
    /// without the term skips the tick. A test that owns this loop (`quiet`)
    /// drives every pass itself, so its timer waits one full interval.
    async fn maintain(&self, executor: &ForgeWorker, shutdown: &CancellationToken, quiet: bool) {
        let interval = self.core.maintenance_interval;
        let now = tokio::time::Instant::now();
        let mut ticker =
            tokio::time::interval_at(if quiet { now + interval } else { now }, interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                _ = ticker.tick() => {}
                () = self.await_triggered_maintenance() => {}
            }
            // Boxed: the pass nests every attempt future, and inlining it in
            // this loop's state machine overflows the server's layout depth.
            tracing::Instrument::instrument(
                Box::pin(self.run_maintenance(executor, shutdown)),
                tracing::info_span!("bifrost.forge.maintenance.pass", role = "server"),
            )
            .await;
            #[cfg(feature = "test-support")]
            self.record_completed_pass();
        }
    }

    /// Promotes what one hinted table owes on this coordinator.
    ///
    /// The commit notice reaches the leader from the executor after the
    /// Iceberg commit returns. A failure is logged; the leader's sweep of
    /// `file_list` debt retries it.
    async fn promote_hinted(
        &self,
        executor: &ForgeWorker,
        binding: TenantTableBinding,
        stop: &CancellationToken,
    ) {
        let promoted = match vala_sql::row_types::forge_tasks::ForgeTaskTableIdentity::new(
            bifrost_storage::catalog::BIFROST_CATALOG_NAME,
            binding.logical_namespace.clone(),
            binding.table_ref.name.clone(),
        ) {
            Ok(table) => {
                self.promote_table(executor, binding.tenant, &table, stop)
                    .await
            }
            Err(error) => Err(ForgeError::Sql(error)),
        };
        if let Err(error) = promoted {
            tracing::warn!(error = %error, table = %binding.table_ref.name, "hinted Forge promotion failed; the leader sweep retries it");
        }
    }

    /// Sweeps promotion debt under the held term, if any.
    ///
    /// A replica without the term owes no debt read, and the renewal loop
    /// alone records its standby. A failed debt read clears readiness until a
    /// later read succeeds or the term is lost; renewing the term alone does
    /// not restore it. A read whose term has ended says nothing about the
    /// debt of the term that follows, so its outcome is dropped.
    async fn run_pass(
        &self,
        executor: &ForgeWorker,
        shutdown: &CancellationToken,
        readiness: &CoordinatorReadiness,
    ) {
        let span = tracing::info_span!(
            "bifrost.forge.scheduler.pass",
            result = tracing::field::Empty,
            role = "server",
        );
        let Some(term) = self.leadership.held() else {
            span.record("result", "standby");
            return;
        };
        // ponytail: one indexed debt read per heartbeat; gate it on
        // acquisition plus a slower tick if the read ever shows up.
        let swept = tracing::Instrument::instrument(
            self.sweep_promotion_debt(executor, &term, shutdown, readiness),
            span.clone(),
        )
        .await;
        match swept {
            Ok(_) => {
                span.record("result", "succeeded");
            }
            Err(error) => {
                span.record("result", "failed");
                tracing::error!(error = %error, "Forge leader pass failed");
                if !term.is_revoked() {
                    readiness.set_debt_read(false);
                }
            }
        }
    }

    /// Promotes every table that still owes Scribe hot objects.
    ///
    /// This is the only durable read a new leader makes: Scribe's `file_list`
    /// is the hot-object authority, so a lost hint or a dead leader never
    /// strands a promotion. Ordinary compaction counts are not recovered.
    ///
    /// The sweep runs under `term`'s revocation, so a term lost mid-sweep
    /// stops it before the next table and at each promotion's durable
    /// boundary; each interrupted attempt is left to recovery from its own
    /// row.
    ///
    /// The debt read is recorded in `readiness` as soon as it returns, so slow
    /// promotions never hold a leader that can read its debt unready.
    ///
    /// Returns whether any table owed a promotion, whether this sweep ran it,
    /// left it to an attempt already active or queued, or failed it.
    ///
    /// # Errors
    ///
    /// Returns the debt read's SQL error; per-table failures are logged and
    /// left for the next sweep.
    async fn sweep_promotion_debt(
        &self,
        executor: &ForgeWorker,
        term: &ForgeHeldTerm,
        shutdown: &CancellationToken,
        readiness: &CoordinatorReadiness,
    ) -> Result<bool, ForgeError> {
        // ponytail: sequential sweep inside the supervisor loop; fan out over
        // the executor if promotion debt after failover ever delays hints.
        let tables =
            vala_sql::queries::forge_tasks::ForgeTasks::new(self.core.operator_pool.clone())
                .tables_owing_promotion()
                .await
                .map_err(ForgeError::Sql)?;
        if !term.is_revoked() {
            readiness.set_debt_read(true);
        }
        let stop = term.revocation();
        let mut owed = false;
        for (tenant, table) in tables {
            if stop.is_cancelled() {
                break;
            }
            match self.promote_table(executor, tenant, &table, stop).await {
                Ok(table_owed) => owed |= table_owed,
                Err(error) => {
                    owed = true;
                    let error = term.attribute(error, shutdown);
                    tracing::warn!(error = %error, table = %table.table, "Forge promotion sweep failed for one table");
                }
            }
        }
        Ok(owed)
    }
    /// Waits for the deterministic test trigger that requests one maintenance pass.
    ///
    /// Production has no such trigger, so the future never resolves there and
    /// the timer loop is driven only by its ticks and shutdown.
    async fn await_triggered_maintenance(&self) {
        #[cfg(feature = "test-support")]
        if let Some(trigger) = &self.core.scheduler_trigger {
            trigger.wait_for_maintenance().await;
            return;
        }
        std::future::pending::<()>().await;
    }

    /// Waits for the deterministic test trigger that requests one leader pass.
    ///
    /// Production has no such trigger, so the future never resolves there and
    /// the supervisor `select!` is driven only by ticks, hints, and shutdown.
    async fn await_triggered_pass(&self) {
        #[cfg(feature = "test-support")]
        if let Some(trigger) = &self.core.scheduler_trigger {
            trigger.wait_for_request().await;
            return;
        }
        std::future::pending::<()>().await;
    }

    /// Reports one completed pass to the deterministic test trigger, if any.
    ///
    /// Compiled only with `test-support`; production passes carry no trigger.
    #[cfg(feature = "test-support")]
    fn record_completed_pass(&self) {
        if let Some(trigger) = &self.core.scheduler_trigger {
            trigger.record_completed_pass();
        }
    }

    /// Receives one lossy wake-up while holding only the inbox mutex.
    async fn receive_hint(&self) -> Option<StagingFileCommitted> {
        self.hints.lock().await.recv().await
    }

    /// Acquires the process-local singleton supervision guard.
    ///
    /// # Errors
    /// Returns [`ForgeError::AlreadyRunning`] when this owner is already active.
    fn acquire_run_guard(&self) -> Result<ForgeRunGuard<'_>, ForgeError> {
        self.running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| ForgeError::AlreadyRunning)?;
        Ok(ForgeRunGuard {
            running: &self.running,
        })
    }
}

/// RAII guard that releases one process-local scheduler supervision slot.
struct ForgeRunGuard<'owner> {
    /// Atomic flag owned by the enclosing Forge handle.
    running: &'owner AtomicBool,
}

impl Drop for ForgeRunGuard<'_> {
    /// Releases the supervision slot on every loop exit path.
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::{CoordinatorReadiness, ForgeRoleReadiness};

    /// A renewal never re-advertises a coordinator whose debt read failed.
    ///
    /// # Panics
    ///
    /// Panics when either failing fact leaves the role ready.
    #[test]
    fn renewal_does_not_hide_a_failed_debt_read() {
        let role = ForgeRoleReadiness::detached();
        let readiness = CoordinatorReadiness::new(role.clone());
        readiness.acquired();
        readiness.set_debt_read(true);
        assert!(role.is_ready());

        readiness.set_debt_read(false);
        readiness.renewed();
        assert!(!role.is_ready(), "a renewal hid the failed debt read");
        readiness.set_debt_read(true);
        assert!(role.is_ready());

        readiness.renewal_failed();
        readiness.set_debt_read(true);
        assert!(!role.is_ready(), "a debt read hid the failed renewal");
    }

    /// Each acquired term is unready until its own first debt read, while a
    /// standby, which owes no read, is ready at once.
    ///
    /// # Panics
    ///
    /// Panics when a term is ready before its debt read, or a standby is not
    /// ready.
    #[test]
    fn each_acquired_term_waits_for_its_first_debt_read() {
        let role = ForgeRoleReadiness::detached();
        let readiness = CoordinatorReadiness::new(role.clone());
        assert!(!role.is_ready(), "no heartbeat has succeeded yet");
        for term in ["initial", "reacquired"] {
            readiness.acquired();
            assert!(!role.is_ready(), "{term} term was ready before its read");
            readiness.renewed();
            assert!(!role.is_ready(), "a renewal stood in for {term} debt read");
            readiness.set_debt_read(true);
            assert!(role.is_ready(), "{term} term stayed unready");
        }

        readiness.set_debt_read(false);
        readiness.standby();
        assert!(role.is_ready(), "a healthy standby owes no debt read");
    }

    /// The production supervisor source contains no direct execution roots.
    #[test]
    fn direct_execution_roots_are_absent() {
        let source = include_str!("scheduler.rs");
        for forbidden in [
            concat!("run_hinted_", "batch"),
            concat!("run_periodic_", "tick"),
            concat!("run_one_live_", "replacement"),
            concat!("run_targeted_", "compaction"),
        ] {
            assert!(
                !source.contains(forbidden),
                "legacy direct root remains: {forbidden}"
            );
        }
    }
}
