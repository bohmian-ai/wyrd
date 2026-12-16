//! Forge owns background maintenance for Bifrost's staged and Iceberg data.
//!
//! A scheduler leases one tenant/table at a time, then runs reconciliation,
//! compaction, snapshot expiry, and orphan garbage collection under the same
//! fencing boundary. The stages use durable operation state and file metadata
//! to recover work after a process or catalog failure.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8};
use std::time::Duration;

use iceberg::Catalog;
use uuid::Uuid;

use leadership::ForgeLeadership;

mod clock;
pub(crate) mod compact;
pub(crate) mod error;
mod expiration;
pub(crate) mod expire;
mod expiry_gates;
mod expiry_policy;
mod gc;
mod identity;
mod leader;
mod leadership;
pub(crate) mod lease;
mod live_reconcile;
mod live_replace;
pub(crate) mod managed;
mod metrics;
pub(crate) mod orphan_gc;
mod path;
mod phase;
mod planner;
mod protection_roots;
pub(crate) mod publication;
mod scheduler;
pub(crate) mod scribe_promotion;
mod settings;
mod table_authority;
mod worker;

pub use clock::ForgeClock;
#[cfg(feature = "test-support")]
pub use clock::ForgeClockControl;
pub use compact::{ForgeConfig, ForgeObjectPages, ForgeObjectStore, ForgeObjects};
pub use error::ForgeError;
#[cfg(feature = "test-support")]
pub use leader::ForgeTrackView;
pub use leader::{
    DEFAULT_REPORT_TIMEOUT, ForgeCommitNotice, ForgeCompactionDispatch, ForgeCompactionOutcome,
    ForgeSchedule, ForgeTableKey,
};
pub use leadership::{
    ForgeHeldTerm, ForgeLeaderPeer, dispatch_from_wire, dispatch_to_wire, outcome_from_wire,
    outcome_to_wire, table_key_from_wire,
};
pub use managed::{
    ForgeManagedRewrite, ForgePlannedAttempt, ForgePlannedRewrite, ForgeRewriteEvidence,
    ForgeRewriteOutcome, ForgeTablePolicy, ForgeUnsettledOutput, RewriteHandoff,
};
pub use metrics::ForgeTelemetry;
pub use planner::{ForgePlanCandidate, PlannedForgeTask};
#[cfg(feature = "test-support")]
pub use scheduler::ForgeSchedulerTrigger;
pub(crate) use settings::COMPACTION_TYPE_PROPERTY;
pub use settings::{ForgeCompactionType, ForgeTableSettings};
#[cfg(feature = "test-support")]
pub use worker::{ForgeLifecycleEvent, ForgeWorkerCompletionObserver};
pub use worker::{ForgeWorker, ForgeWorkerConfig};

#[cfg(feature = "test-support")]
pub use expiry_gates::ExpiryTestControls;
#[cfg(feature = "test-support")]
pub use gc::cleanup_projection;
#[cfg(feature = "test-support")]
pub use lease::ForgeLease;
#[cfg(feature = "test-support")]
pub use live_reconcile::LiveReconciliationTestOutcome;
#[cfg(feature = "test-support")]
pub use orphan_gc::{OrphanGcReport, current_gc_gate_for_test};
#[cfg(feature = "test-support")]
pub use worker::ForgeRewriteEvidenceRecord;

/// Role is not routable and may still become ready.
const FORGE_ROLE_UNREADY: u8 = 0;
/// Role currently holds the authority it advertises.
const FORGE_ROLE_READY: u8 = 1;
/// Role is shutting down; readiness can never be republished.
const FORGE_ROLE_CLOSED: u8 = 2;

/// One process-owned readiness bit for a selected Forge role.
///
/// The server owns the bit and publishes it on `/readyz`; the Vala owner that
/// actually performs the role's work sets it. Keeping it a shared handle rather
/// than a return value means readiness reflects the loop's current state, not
/// the last value the server happened to poll. Cleared before, never after, the
/// failure that makes the role unusable, so routing closes ahead of authority
/// loss.
///
/// The state is a three-valued atomic rather than a boolean because shutdown
/// must close routing synchronously, ahead of cancellation, while the role's
/// loop is still running and may still be mid-`publish`. `closed` is terminal,
/// so the close cannot be undone by a later publish that raced it — the atomic,
/// not loop timing, is what keeps the bit down.
#[derive(Debug, Clone, Default)]
pub struct ForgeRoleReadiness(Arc<AtomicU8>);

impl ForgeRoleReadiness {
    /// Creates a readiness bit no health surface observes.
    ///
    /// Used by fixtures and by any caller driving a Forge loop outside the
    /// server, so the loops need no optional readiness parameter.
    #[must_use]
    pub fn detached() -> Self {
        Self::default()
    }

    /// Publishes this role's current readiness.
    ///
    /// `true` promotes only an open, unready role; `false` demotes only a ready
    /// one. Either way a closed role stays closed, so a loop that publishes
    /// after shutdown began cannot reopen routing.
    pub fn publish(&self, ready: bool) {
        let (from, to) = if ready {
            (FORGE_ROLE_UNREADY, FORGE_ROLE_READY)
        } else {
            (FORGE_ROLE_READY, FORGE_ROLE_UNREADY)
        };
        let _ = self.0.compare_exchange(
            from,
            to,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        );
    }

    /// Closes this role's routing permanently.
    ///
    /// Called by the process shutdown owner before the shared Forge token is
    /// cancelled, so `/readyz` stops advertising the role before its loops are
    /// told to stop rather than after they happen to notice.
    pub fn close(&self) {
        self.0
            .store(FORGE_ROLE_CLOSED, std::sync::atomic::Ordering::Release);
    }

    /// Reads the currently published readiness.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire) == FORGE_ROLE_READY
    }
}

/// Construction-time dependency graph for one Forge maintenance handle.
pub struct ForgeBuildConfig {
    /// Forge capability issued by the one process resource composition.
    ///
    /// Every rewrite attempt draws a fresh `DataFusion` pool view from it, so
    /// rewrite memory is charged to the same shared Bifrost cap as every other
    /// role rather than to a Forge-local budget.
    pub resources: crate::resources::ForgeResources,
    /// Existing directory rewrite operators spill into, the data root's
    /// `forge-spill` child in production.
    pub spill_root: std::path::PathBuf,
    /// SQL handle used by tenant-scoped durable Forge transitions.
    pub vala: vala_sql::ValaPostgres,
    /// Cross-tenant operator pool used by discovery and Forge task claims.
    pub operator_pool: vala_sql::OperatorPool,
    /// Iceberg catalog used by maintenance operations.
    pub catalog: Arc<dyn Catalog>,
    /// Warehouse URI every Iceberg table location on this node starts with;
    /// Forge maps catalog paths to object keys against it.
    pub warehouse: String,
    /// Object-store capability used by rewrites and garbage collection.
    pub object_store: Arc<dyn ForgeObjectStore>,
    /// Bounded advisory Scribe wake-up inbox.
    pub hints: crate::maintenance::StagingFileInbox,
    /// Validated maintenance and rewrite limits.
    pub config: ForgeConfig,
    /// Delay between complete periodic maintenance ticks.
    pub maintenance_interval: Duration,
    /// Durable process identity that owns the singleton scheduler fence.
    ///
    /// A restarted process that reclaims the same identity reclaims its own
    /// live lease immediately instead of waiting out the lease TTL on standby,
    /// which would leave planning stalled for that whole TTL. The
    /// identity must never be shared by two live processes, the same
    /// invariant the worker's claim owner already relies on.
    pub scheduler_owner: Uuid,
    /// Concrete wall clock captured once by each Forge work batch.
    pub clock: ForgeClock,
    /// Optional test-only observer of successful supervised task completion.
    #[cfg(feature = "test-support")]
    pub completion_observer: Option<ForgeWorkerCompletionObserver>,
    /// Optional test-only trigger that wakes this owner’s supervised scheduler loop.
    #[cfg(feature = "test-support")]
    pub scheduler_trigger: Option<ForgeSchedulerTrigger>,
    /// Fixed-cardinality production telemetry injected by process composition.
    pub telemetry: Arc<ForgeTelemetry>,
}

/// The single stateful owner for all Forge maintenance workflows.
pub struct Forge {
    /// Immutable dependencies shared by narrow internal maintenance futures.
    core: Arc<ForgeCore>,
    /// Bounded inbox held only while receiving or draining advisory hints.
    hints: tokio::sync::Mutex<crate::maintenance::StagingFileInbox>,
    /// Rejects a second directly supervised scheduler loop.
    running: AtomicBool,
    /// This coordinator's leader term, its volatile schedule, and notice routing.
    leadership: ForgeLeadership,
}

/// Immutable dependency graph shared by one Forge owner.
pub(crate) struct ForgeCore {
    /// Forge capability each rewrite attempt draws its governed pool from.
    resources: crate::resources::ForgeResources,
    /// Existing directory rewrite operators spill into.
    spill_root: std::path::PathBuf,
    /// Vala SQL handle used by tenant-scoped transitions.
    vala: vala_sql::ValaPostgres,
    /// Operator pool used by discovery and lease operations.
    operator_pool: vala_sql::OperatorPool,
    /// Iceberg catalog used to load tables and commit maintenance actions.
    catalog: Arc<dyn Catalog>,
    /// Warehouse URI every Iceberg table location on this node starts with.
    warehouse: String,
    /// Narrow object-store seam used by rewrite and garbage-collection IO.
    object_store: Arc<dyn ForgeObjectStore>,
    /// Validated maintenance and rewrite limits.
    config: ForgeConfig,
    /// Delay between periodic scheduler ticks.
    maintenance_interval: Duration,
    /// Wall clock shared by periodic and hinted maintenance batches.
    clock: ForgeClock,
    /// Optional observer notified only after a supervised worker returns success.
    #[cfg(feature = "test-support")]
    completion_observer: Option<ForgeWorkerCompletionObserver>,
    /// Optional trigger/observer retained only by test-built supervised schedulers.
    #[cfg(feature = "test-support")]
    scheduler_trigger: Option<ForgeSchedulerTrigger>,
    /// Fixed-cardinality operational metric handles registered at construction.
    telemetry: Arc<ForgeTelemetry>,
    /// Bounded table-scoped cache of pre-trained [`SharedOnPairParsers`]
    /// keyed by `(tenant, table_ident)` so every `BinPack` plan for a table
    /// shares byte-identical `OnPair` dictionaries across all output files.
    table_onpair_parsers: std::sync::Mutex<
        std::collections::HashMap<
            (wyrd_spec::DataTenantId, String),
            Arc<crate::vortex::SharedOnPairParsers>,
        >,
    >,
    /// Deterministic expiration boundaries used only by integration tests.
    #[cfg(feature = "test-support")]
    expiry_controls: expiry_gates::ExpiryTestControls,
    /// Owner-bound one-shot failure after maintenance evidence becomes Prepared.
    #[cfg(feature = "test-support")]
    fail_after_maintenance_prepared: AtomicBool,
}

/// Maximum per-table [`crate::vortex::SharedOnPairParsers`] entries retained by
/// one [`ForgeCore`] owner.
const MAX_TABLE_ONPAIR_PARSER_ENTRIES: usize = 64;

impl ForgeCore {
    /// Returns the cached table-scoped [`crate::vortex::SharedOnPairParsers`]
    /// for `(tenant, table_ident)`, if already trained.
    pub(crate) fn get_table_onpair_parsers(
        &self,
        tenant: wyrd_spec::DataTenantId,
        table_ident: &str,
    ) -> Option<Arc<crate::vortex::SharedOnPairParsers>> {
        let guard = self
            .table_onpair_parsers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(&(tenant, table_ident.to_owned())).cloned()
    }

    /// Inserts `parsers` for `(tenant, table_ident)` into the bounded
    /// table-scoped cache, returning the winning shared instance if a
    /// concurrent plan populated the entry first.
    pub(crate) fn insert_table_onpair_parsers(
        &self,
        tenant: wyrd_spec::DataTenantId,
        table_ident: String,
        parsers: Arc<crate::vortex::SharedOnPairParsers>,
    ) -> Arc<crate::vortex::SharedOnPairParsers> {
        let mut guard = self
            .table_onpair_parsers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (tenant, table_ident);
        if let Some(existing) = guard.get(&key) {
            return Arc::clone(existing);
        }
        if guard.len() >= MAX_TABLE_ONPAIR_PARSER_ENTRIES
            && let Some(evict_key) = guard.keys().next().cloned()
        {
            guard.remove(&evict_key);
        }
        guard.insert(key, Arc::clone(&parsers));
        parsers
    }
}

impl Forge {
    /// Construct one Forge owner after validating its complete dependency graph.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::InvalidConfig`] when any Forge limit is unsafe,
    /// or the maintenance interval is zero.
    pub fn new(build: ForgeBuildConfig) -> Result<Self, ForgeError> {
        if build.maintenance_interval.is_zero() {
            return Err(ForgeError::InvalidConfig {
                detail: "Forge scheduler interval must be positive".to_owned(),
            });
        }
        build.config.validate()?;
        #[cfg(feature = "test-support")]
        let leader_owner = build
            .scheduler_trigger
            .as_ref()
            .and_then(ForgeSchedulerTrigger::owner_for_test)
            .unwrap_or(build.scheduler_owner);
        #[cfg(not(feature = "test-support"))]
        let leader_owner = build.scheduler_owner;
        let leadership = ForgeLeadership::new(
            vala_sql::queries::forge_leader::ForgeLeaderElection::new(build.operator_pool.clone()),
            leader_owner,
        );
        let core = ForgeCore {
            resources: build.resources,
            spill_root: build.spill_root,
            vala: build.vala,
            operator_pool: build.operator_pool,
            catalog: build.catalog,
            warehouse: build.warehouse,
            object_store: build.object_store,
            config: build.config,
            maintenance_interval: build.maintenance_interval,
            clock: build.clock,
            #[cfg(feature = "test-support")]
            completion_observer: build.completion_observer,
            #[cfg(feature = "test-support")]
            scheduler_trigger: build.scheduler_trigger,
            telemetry: build.telemetry,
            table_onpair_parsers: std::sync::Mutex::new(std::collections::HashMap::new()),
            #[cfg(feature = "test-support")]
            expiry_controls: expiry_gates::ExpiryTestControls::default(),
            #[cfg(feature = "test-support")]
            fail_after_maintenance_prepared: AtomicBool::new(false),
        };
        Ok(Self {
            core: Arc::new(core),
            hints: tokio::sync::Mutex::new(build.hints),
            running: AtomicBool::new(false),
            leadership,
        })
    }

    /// Publishes `peer` with every leader term this coordinator acquires.
    ///
    /// Without it the coordinator can lead only in-process: remote replicas
    /// find no route and drop their commit notices.
    #[must_use]
    pub fn with_leader_peer(mut self, peer: ForgeLeaderPeer) -> Self {
        self.leadership.set_peer(peer);
        self
    }

    /// Returns the leader term this coordinator holds, if any.
    #[must_use]
    pub fn held_leader_term(&self) -> Option<Arc<ForgeHeldTerm>> {
        self.leadership.held()
    }

    /// Applies one remote commit notice addressed to the term `fencing_token`.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::FenceLost`] when this coordinator does not hold
    /// that term, and clock errors.
    pub fn accept_commit_notice(
        &self,
        fencing_token: i64,
        notice: ForgeCommitNotice,
    ) -> Result<(), ForgeError> {
        self.leadership
            .accept(Some(fencing_token), notice, self.core.clock.now()?)
    }

    /// Answers one remote compactor pull addressed to the term `fencing_token`.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::FenceLost`] when this coordinator does not hold
    /// that term, and clock errors.
    pub fn serve_compaction_pull(
        &self,
        fencing_token: i64,
        limit: usize,
    ) -> Result<Vec<ForgeCompactionDispatch>, ForgeError> {
        self.leadership
            .serve_pull(Some(fencing_token), limit, self.core.clock.now()?)
    }

    /// Applies one remote compactor report addressed to the term `fencing_token`.
    ///
    /// Returns whether the report matched the table's current task.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::FenceLost`] when this coordinator does not hold
    /// that term, and clock errors.
    pub fn serve_compaction_report(
        &self,
        fencing_token: i64,
        key: &ForgeTableKey,
        task_id: Uuid,
        outcome: ForgeCompactionOutcome,
    ) -> Result<bool, ForgeError> {
        self.leadership.serve_report(
            Some(fencing_token),
            key,
            task_id,
            outcome,
            self.core.clock.now()?,
        )
    }

    /// Pulls at most `limit` table-level compaction tasks from the live leader.
    ///
    /// This is a compactor's pull: in-process when this replica holds the
    /// term, otherwise over the peer route to the elected leader. No live or
    /// reachable leader yields no work.
    ///
    /// # Errors
    ///
    /// Returns clock and SQL errors, and [`ForgeError::LeaderPeer`] for a
    /// transport failure, a refusal, or a malformed task.
    pub async fn pull_compaction(
        &self,
        limit: usize,
    ) -> Result<Vec<ForgeCompactionDispatch>, ForgeError> {
        self.leadership.pull(limit, self.core.clock.now()?).await
    }

    /// Reports one pulled task's outcome to the live leader, by the same route.
    ///
    /// # Errors
    ///
    /// Returns clock and SQL errors, and [`ForgeError::LeaderPeer`] for a
    /// transport failure.
    pub async fn report_compaction(
        &self,
        dispatch: &ForgeCompactionDispatch,
        outcome: ForgeCompactionOutcome,
    ) -> Result<(), ForgeError> {
        self.leadership
            .report(dispatch, outcome, self.core.clock.now()?)
            .await
    }

    /// Returns this Forge clock for test-only fixture reconstruction.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn clock_for_test(&self) -> ForgeClock {
        self.core.clock.clone()
    }

    /// Returns deterministic controls for the expiry commit boundaries.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn expiry_controls_for_test(&self) -> ExpiryTestControls {
        self.core.expiry_controls.clone()
    }
}

#[cfg(test)]
/// Verifies that Forge can consume the owned fork's maintenance contract types.
mod iceberg_maintenance_contract_tests {
    use iceberg::io::FileIO;
    use iceberg::spec::TableMetadata;
    use iceberg::table::Table;
    use iceberg::transaction::{
        CleanupTraversalLimits, ExpiredFileSet, ManifestRewriteLimits, ManifestRewriteOutcome,
        ManifestRewriteResult, ManifestRewriteSelection, expired_files_between, rewrite_manifests,
    };
    use iceberg::{Catalog, Result};

    /// Type-checks both maintenance futures without performing metadata or catalog IO.
    async fn assert_owned_fork_function_signatures(
        catalog: &dyn Catalog,
        table: &Table,
        metadata: (&FileIO, &TableMetadata, &TableMetadata),
        rewrite: (ManifestRewriteSelection, ManifestRewriteLimits),
        cleanup_limits: CleanupTraversalLimits,
    ) {
        let (file_io, before, after) = metadata;
        let (rewrite_selection, rewrite_limits) = rewrite;
        let _: Result<ManifestRewriteResult> =
            rewrite_manifests(catalog, table, rewrite_selection, rewrite_limits).await;
        let _: Result<ExpiredFileSet> =
            expired_files_between(file_io, before, after, cleanup_limits).await;
    }

    /// Pins the narrow owned-fork types consumed by later Forge maintenance orchestration.
    #[test]
    fn owned_fork_maintenance_types_are_consumable() {
        let cleanup = CleanupTraversalLimits {
            max_items: 8,
            max_bytes: 1_024,
        };
        let rewrite = ManifestRewriteLimits {
            max_manifests: 2,
            max_entries: 8,
            max_bytes: 1_024,
        };
        let selection = ManifestRewriteSelection {
            manifest_paths: vec!["metadata/manifest.avro".to_owned()],
        };
        let expired = ExpiredFileSet::default();

        assert_eq!(cleanup.max_items, 8);
        assert_eq!(rewrite.max_manifests, 2);
        assert_eq!(selection.manifest_paths.len(), 1);
        assert!(expired.data_files.is_empty());
        assert_eq!(ManifestRewriteOutcome::NoOp, ManifestRewriteOutcome::NoOp);
        let _ = assert_owned_fork_function_signatures;
    }
}

/// Unit coverage for Forge's process-owned role readiness handle.
#[cfg(test)]
mod tests {
    use super::ForgeRoleReadiness;

    /// Closing a role's readiness is terminal for every later publish.
    ///
    /// Shutdown closes routing before it cancels the shared Forge token, so a
    /// role loop that is still running may publish afterwards. Neither value
    /// may reopen the bit, or `/readyz` would advertise a role the process is
    /// already tearing down.
    ///
    /// # Panics
    ///
    /// Panics when a closed handle reports ready again.
    #[test]
    fn role_readiness_close_is_terminal() {
        let readiness = ForgeRoleReadiness::detached();
        assert!(!readiness.is_ready(), "a fresh role is not ready");
        readiness.publish(true);
        assert!(readiness.is_ready(), "an open role publishes ready");

        readiness.close();
        assert!(!readiness.is_ready(), "closing clears routing");
        for republish in [false, true] {
            readiness.publish(republish);
            assert!(
                !readiness.is_ready(),
                "publish({republish}) after close must not reopen routing"
            );
        }
    }
}
