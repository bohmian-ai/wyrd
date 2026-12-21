//! Execution-scoped dictionary ownership lifecycle counters for tests and
//! test-support consumers.
//!
//! Storage and execution both report dictionary borrower, execution-owned
//! handle, resident-table, derived-table, and restart-block events here. The
//! counters record only while a [`DictLifecycleScope`] is active, so every
//! `record_*` call is a single relaxed load otherwise.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};

/// Point-in-time snapshot of execution-scoped dictionary ownership lifecycle
/// events captured inside a [`DictLifecycleScope`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DictLifecycleSnapshot {
    /// Total part-scoped dictionary borrower bindings acquired.
    pub part_borrower_acquisitions: u64,
    /// Total part-scoped dictionary borrower bindings released.
    pub part_borrower_releases: u64,
    /// Total part-exit dictionary borrower releases (part switch or unbind).
    pub part_exit_releases: u64,
    /// Currently live part-scoped dictionary borrowers.
    pub active_part_borrowers: usize,
    /// Peak concurrent live part-scoped dictionary borrowers observed.
    pub peak_active_part_borrowers: usize,
    /// Total execution-owned dictionary handles registered across registries.
    pub execution_dict_acquisitions: u64,
    /// Total execution-owned dictionary handles destroyed.
    pub execution_dict_destructions: u64,
    /// Currently live execution-owned dictionary handles.
    pub active_execution_dicts: usize,
    /// Total aggregate render passes observed.
    pub aggregate_renders: u64,
    /// Aggregate renders observed while all part readers had released borrowers.
    pub aggregate_renders_with_part_readers_released: u64,
    /// Aggregate renders observed with valid execution-owned dictionaries.
    pub aggregate_renders_with_valid_dicts: u64,
    /// Total warm resident dictionary table hits served without reopening/rebuilding.
    pub warm_resident_reuses: u64,
    /// Total cold resident dictionary table insertions into the shared store.
    pub resident_table_inserts: u64,
    /// Pointer identity of the most recently observed resident dictionary table.
    pub last_resident_table_id: usize,
    /// Governed derived dictionary tables served resident.
    pub derived_table_hits: u64,
    /// Governed derived dictionary tables built by an elected leader.
    pub derived_table_builds: u64,
    /// Front-coded restart blocks resolved for single codes.
    pub restart_block_resolutions: u64,
}

static DICT_LIFECYCLE_ACTIVE: AtomicBool = AtomicBool::new(false);
static DICT_LIFECYCLE_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static DICT_PART_ACQ: AtomicU64 = AtomicU64::new(0);
static DICT_PART_REL: AtomicU64 = AtomicU64::new(0);
static DICT_PART_EXIT_REL: AtomicU64 = AtomicU64::new(0);
static DICT_PART_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static DICT_PART_PEAK: AtomicUsize = AtomicUsize::new(0);
static DICT_EXEC_ACQ: AtomicU64 = AtomicU64::new(0);
static DICT_EXEC_DESTROY: AtomicU64 = AtomicU64::new(0);
static DICT_EXEC_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static DICT_AGG_RENDERS: AtomicU64 = AtomicU64::new(0);
static DICT_AGG_RENDERS_RELEASED: AtomicU64 = AtomicU64::new(0);
static DICT_AGG_RENDERS_VALID: AtomicU64 = AtomicU64::new(0);
static DICT_WARM_REUSES: AtomicU64 = AtomicU64::new(0);
static DICT_RESIDENT_INSERTS: AtomicU64 = AtomicU64::new(0);
static DICT_LAST_RESIDENT_ID: AtomicUsize = AtomicUsize::new(0);
/// Governed derived dictionary table lookups served from a resident table,
/// counted while a lifecycle observer is active.
static DICT_DERIVED_HITS: AtomicU64 = AtomicU64::new(0);
/// Governed derived dictionary table builds by the elected single-flight
/// leader, counted while a lifecycle observer is active.
static DICT_DERIVED_BUILDS: AtomicU64 = AtomicU64::new(0);
/// Front-coded restart blocks resolved for single codes, counted while a
/// lifecycle observer is active.
static DICT_RESTART_BLOCKS: AtomicU64 = AtomicU64::new(0);

/// Scoped observer recording execution-local dictionary acquisition, borrower
/// release at part exit, aggregate rendering with part readers released, final
/// execution-owned destruction, and warm resident table reuse.
///
/// Serialized via an async mutex so concurrent tests never interleave counts.
/// Disables recording automatically on drop.
pub struct DictLifecycleScope {
    /// Exclusive guard preventing overlapping lifecycle observation scopes.
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

impl DictLifecycleScope {
    /// Acquires exclusive ownership of the dictionary lifecycle observer,
    /// resets all counters to zero, and activates recording.
    pub async fn enter() -> Self {
        let lock = DICT_LIFECYCLE_MUTEX.lock().await;
        DICT_PART_ACQ.store(0, AtomicOrdering::SeqCst);
        DICT_PART_REL.store(0, AtomicOrdering::SeqCst);
        DICT_PART_EXIT_REL.store(0, AtomicOrdering::SeqCst);
        DICT_PART_ACTIVE.store(0, AtomicOrdering::SeqCst);
        DICT_PART_PEAK.store(0, AtomicOrdering::SeqCst);
        DICT_EXEC_ACQ.store(0, AtomicOrdering::SeqCst);
        DICT_EXEC_DESTROY.store(0, AtomicOrdering::SeqCst);
        DICT_EXEC_ACTIVE.store(0, AtomicOrdering::SeqCst);
        DICT_AGG_RENDERS.store(0, AtomicOrdering::SeqCst);
        DICT_AGG_RENDERS_RELEASED.store(0, AtomicOrdering::SeqCst);
        DICT_AGG_RENDERS_VALID.store(0, AtomicOrdering::SeqCst);
        DICT_WARM_REUSES.store(0, AtomicOrdering::SeqCst);
        DICT_RESIDENT_INSERTS.store(0, AtomicOrdering::SeqCst);
        DICT_LAST_RESIDENT_ID.store(0, AtomicOrdering::SeqCst);
        DICT_DERIVED_HITS.store(0, AtomicOrdering::SeqCst);
        DICT_DERIVED_BUILDS.store(0, AtomicOrdering::SeqCst);
        DICT_RESTART_BLOCKS.store(0, AtomicOrdering::SeqCst);
        DICT_LIFECYCLE_ACTIVE.store(true, AtomicOrdering::SeqCst);
        Self { _lock: lock }
    }

    /// Resets cumulative event counters while preserving currently live active
    /// borrower and execution-dictionary counts (for separating cold vs warm
    /// passes within a single scope).
    pub fn reset_counters(&self) {
        let cur_part = DICT_PART_ACTIVE.load(AtomicOrdering::SeqCst);
        DICT_PART_ACQ.store(0, AtomicOrdering::SeqCst);
        DICT_PART_REL.store(0, AtomicOrdering::SeqCst);
        DICT_PART_EXIT_REL.store(0, AtomicOrdering::SeqCst);
        DICT_PART_PEAK.store(cur_part, AtomicOrdering::SeqCst);
        DICT_EXEC_ACQ.store(0, AtomicOrdering::SeqCst);
        DICT_EXEC_DESTROY.store(0, AtomicOrdering::SeqCst);
        DICT_AGG_RENDERS.store(0, AtomicOrdering::SeqCst);
        DICT_AGG_RENDERS_RELEASED.store(0, AtomicOrdering::SeqCst);
        DICT_AGG_RENDERS_VALID.store(0, AtomicOrdering::SeqCst);
        DICT_WARM_REUSES.store(0, AtomicOrdering::SeqCst);
        DICT_RESIDENT_INSERTS.store(0, AtomicOrdering::SeqCst);
        DICT_DERIVED_HITS.store(0, AtomicOrdering::SeqCst);
        DICT_DERIVED_BUILDS.store(0, AtomicOrdering::SeqCst);
        DICT_RESTART_BLOCKS.store(0, AtomicOrdering::SeqCst);
    }

    /// Captures a consistent point-in-time [`DictLifecycleSnapshot`].
    #[must_use]
    pub fn snapshot(&self) -> DictLifecycleSnapshot {
        DictLifecycleSnapshot {
            part_borrower_acquisitions: DICT_PART_ACQ.load(AtomicOrdering::SeqCst),
            part_borrower_releases: DICT_PART_REL.load(AtomicOrdering::SeqCst),
            part_exit_releases: DICT_PART_EXIT_REL.load(AtomicOrdering::SeqCst),
            active_part_borrowers: DICT_PART_ACTIVE.load(AtomicOrdering::SeqCst),
            peak_active_part_borrowers: DICT_PART_PEAK.load(AtomicOrdering::SeqCst),
            execution_dict_acquisitions: DICT_EXEC_ACQ.load(AtomicOrdering::SeqCst),
            execution_dict_destructions: DICT_EXEC_DESTROY.load(AtomicOrdering::SeqCst),
            active_execution_dicts: DICT_EXEC_ACTIVE.load(AtomicOrdering::SeqCst),
            aggregate_renders: DICT_AGG_RENDERS.load(AtomicOrdering::SeqCst),
            aggregate_renders_with_part_readers_released: DICT_AGG_RENDERS_RELEASED
                .load(AtomicOrdering::SeqCst),
            aggregate_renders_with_valid_dicts: DICT_AGG_RENDERS_VALID.load(AtomicOrdering::SeqCst),
            warm_resident_reuses: DICT_WARM_REUSES.load(AtomicOrdering::SeqCst),
            resident_table_inserts: DICT_RESIDENT_INSERTS.load(AtomicOrdering::SeqCst),
            last_resident_table_id: DICT_LAST_RESIDENT_ID.load(AtomicOrdering::SeqCst),
            derived_table_hits: DICT_DERIVED_HITS.load(AtomicOrdering::SeqCst),
            derived_table_builds: DICT_DERIVED_BUILDS.load(AtomicOrdering::SeqCst),
            restart_block_resolutions: DICT_RESTART_BLOCKS.load(AtomicOrdering::SeqCst),
        }
    }
}

impl Drop for DictLifecycleScope {
    fn drop(&mut self) {
        DICT_LIFECYCLE_ACTIVE.store(false, AtomicOrdering::SeqCst);
    }
}

/// Records acquisition of a part-scoped dictionary borrower when a
/// [`DictLifecycleScope`] is active; returns `true` if counted.
#[inline]
pub fn record_part_borrower_acquired() -> bool {
    if !DICT_LIFECYCLE_ACTIVE.load(AtomicOrdering::Acquire) {
        return false;
    }
    DICT_PART_ACQ.fetch_add(1, AtomicOrdering::Relaxed);
    let now = DICT_PART_ACTIVE.fetch_add(1, AtomicOrdering::AcqRel) + 1;
    DICT_PART_PEAK.fetch_max(now, AtomicOrdering::AcqRel);
    true
}

/// Records release of a part-scoped dictionary borrower previously counted by
/// [`record_part_borrower_acquired`].
#[inline]
pub fn record_part_borrower_released() {
    let _ = DICT_PART_ACTIVE.try_update(AtomicOrdering::AcqRel, AtomicOrdering::Acquire, |v| {
        Some(v.saturating_sub(1))
    });
    if DICT_LIFECYCLE_ACTIVE.load(AtomicOrdering::Acquire) {
        DICT_PART_REL.fetch_add(1, AtomicOrdering::Relaxed);
        DICT_PART_EXIT_REL.fetch_add(1, AtomicOrdering::Relaxed);
    }
}

/// Records acquisition of an execution-owned dictionary handle when a
/// [`DictLifecycleScope`] is active; returns `1` if counted, `0` otherwise.
#[inline]
pub fn record_execution_dict_acquired() -> usize {
    if !DICT_LIFECYCLE_ACTIVE.load(AtomicOrdering::Acquire) {
        return 0;
    }
    DICT_EXEC_ACQ.fetch_add(1, AtomicOrdering::Relaxed);
    DICT_EXEC_ACTIVE.fetch_add(1, AtomicOrdering::AcqRel);
    1
}

/// Records destruction of `count` execution-owned dictionary handles previously
/// counted by [`record_execution_dict_acquired`].
#[inline]
pub fn record_execution_dict_destroyed(count: usize) {
    if count == 0 {
        return;
    }
    let _ = DICT_EXEC_ACTIVE.try_update(AtomicOrdering::AcqRel, AtomicOrdering::Acquire, |v| {
        Some(v.saturating_sub(count))
    });
    if DICT_LIFECYCLE_ACTIVE.load(AtomicOrdering::Acquire) {
        DICT_EXEC_DESTROY.fetch_add(
            u64::try_from(count).unwrap_or(u64::MAX),
            AtomicOrdering::Relaxed,
        );
    }
}

/// Records an aggregate render boundary, checking live `active_part_borrowers`
/// and whether execution-owned dictionaries remain valid during render.
#[inline]
pub fn record_aggregate_render(dicts_valid: bool) {
    if !DICT_LIFECYCLE_ACTIVE.load(AtomicOrdering::Acquire) {
        return;
    }
    DICT_AGG_RENDERS.fetch_add(1, AtomicOrdering::Relaxed);
    if DICT_PART_ACTIVE.load(AtomicOrdering::Acquire) == 0 {
        DICT_AGG_RENDERS_RELEASED.fetch_add(1, AtomicOrdering::Relaxed);
    }
    if dicts_valid {
        DICT_AGG_RENDERS_VALID.fetch_add(1, AtomicOrdering::Relaxed);
    }
}

/// Records a warm hit on a resident shared dictionary table identified by
/// `table_id`.
#[inline]
pub fn record_warm_resident_reuse(table_id: usize) {
    if !DICT_LIFECYCLE_ACTIVE.load(AtomicOrdering::Acquire) {
        return;
    }
    DICT_WARM_REUSES.fetch_add(1, AtomicOrdering::Relaxed);
    DICT_LAST_RESIDENT_ID.store(table_id, AtomicOrdering::Release);
}

/// Records insertion of a newly built resident shared dictionary table
/// identified by `table_id`.
#[inline]
pub fn record_resident_table_insert(table_id: usize) {
    if !DICT_LIFECYCLE_ACTIVE.load(AtomicOrdering::Acquire) {
        return;
    }
    DICT_RESIDENT_INSERTS.fetch_add(1, AtomicOrdering::Relaxed);
    DICT_LAST_RESIDENT_ID.store(table_id, AtomicOrdering::Release);
}

/// Records a governed derived dictionary table lookup served resident
/// (`hit`) or built by its elected leader.
#[inline]
pub fn record_derived_table(hit: bool) {
    if !DICT_LIFECYCLE_ACTIVE.load(AtomicOrdering::Acquire) {
        return;
    }
    let counter = if hit {
        &DICT_DERIVED_HITS
    } else {
        &DICT_DERIVED_BUILDS
    };
    counter.fetch_add(1, AtomicOrdering::Relaxed);
}

/// Records one front-coded restart block resolved for a single code.
#[inline]
pub fn record_restart_block_resolution() {
    if DICT_LIFECYCLE_ACTIVE.load(AtomicOrdering::Acquire) {
        DICT_RESTART_BLOCKS.fetch_add(1, AtomicOrdering::Relaxed);
    }
}
