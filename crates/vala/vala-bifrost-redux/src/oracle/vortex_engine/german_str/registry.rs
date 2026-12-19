//! Query-scoped borrowed dictionary registration and frozen merge ownership.

use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex};

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::VarBinViewArray;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};

use super::{
    BYTE_HASHER_SEED, BorrowedDict, CompressedOnPairDict, DictHandle, MAX_DICT_SLOT,
    MAX_FP128_DICT_SLOT,
};
use crate::storage::{CachedDecodedVarBinView, DecodedOnPairCache};

/// Point-in-time snapshot of execution-scoped dictionary ownership lifecycle
/// events captured inside a [`DictLifecycleScope`].
#[cfg(any(test, feature = "test-support"))]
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

#[cfg(any(test, feature = "test-support"))]
static DICT_LIFECYCLE_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(any(test, feature = "test-support"))]
static DICT_LIFECYCLE_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
#[cfg(any(test, feature = "test-support"))]
static DICT_PART_ACQ: AtomicU64 = AtomicU64::new(0);
#[cfg(any(test, feature = "test-support"))]
static DICT_PART_REL: AtomicU64 = AtomicU64::new(0);
#[cfg(any(test, feature = "test-support"))]
static DICT_PART_EXIT_REL: AtomicU64 = AtomicU64::new(0);
#[cfg(any(test, feature = "test-support"))]
static DICT_PART_ACTIVE: AtomicUsize = AtomicUsize::new(0);
#[cfg(any(test, feature = "test-support"))]
static DICT_PART_PEAK: AtomicUsize = AtomicUsize::new(0);
#[cfg(any(test, feature = "test-support"))]
static DICT_EXEC_ACQ: AtomicU64 = AtomicU64::new(0);
#[cfg(any(test, feature = "test-support"))]
static DICT_EXEC_DESTROY: AtomicU64 = AtomicU64::new(0);
#[cfg(any(test, feature = "test-support"))]
static DICT_EXEC_ACTIVE: AtomicUsize = AtomicUsize::new(0);
#[cfg(any(test, feature = "test-support"))]
static DICT_AGG_RENDERS: AtomicU64 = AtomicU64::new(0);
#[cfg(any(test, feature = "test-support"))]
static DICT_AGG_RENDERS_RELEASED: AtomicU64 = AtomicU64::new(0);
#[cfg(any(test, feature = "test-support"))]
static DICT_AGG_RENDERS_VALID: AtomicU64 = AtomicU64::new(0);
#[cfg(any(test, feature = "test-support"))]
static DICT_WARM_REUSES: AtomicU64 = AtomicU64::new(0);
#[cfg(any(test, feature = "test-support"))]
static DICT_RESIDENT_INSERTS: AtomicU64 = AtomicU64::new(0);
#[cfg(any(test, feature = "test-support"))]
static DICT_LAST_RESIDENT_ID: AtomicUsize = AtomicUsize::new(0);
/// Governed derived dictionary table lookups served from a resident table,
/// counted while a lifecycle observer is active.
#[cfg(any(test, feature = "test-support"))]
static DICT_DERIVED_HITS: AtomicU64 = AtomicU64::new(0);
/// Governed derived dictionary table builds by the elected single-flight
/// leader, counted while a lifecycle observer is active.
#[cfg(any(test, feature = "test-support"))]
static DICT_DERIVED_BUILDS: AtomicU64 = AtomicU64::new(0);
/// Front-coded restart blocks resolved for single codes, counted while a
/// lifecycle observer is active.
#[cfg(any(test, feature = "test-support"))]
static DICT_RESTART_BLOCKS: AtomicU64 = AtomicU64::new(0);

/// Scoped observer recording execution-local dictionary acquisition, borrower
/// release at part exit, aggregate rendering with part readers released, final
/// execution-owned destruction, and warm resident table reuse.
///
/// Serialized via an async mutex so concurrent tests never interleave counts.
/// Disables recording automatically on drop.
#[cfg(any(test, feature = "test-support"))]
pub struct DictLifecycleScope {
    /// Exclusive guard preventing overlapping lifecycle observation scopes.
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

#[cfg(any(test, feature = "test-support"))]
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

#[cfg(any(test, feature = "test-support"))]
impl Drop for DictLifecycleScope {
    fn drop(&mut self) {
        DICT_LIFECYCLE_ACTIVE.store(false, AtomicOrdering::SeqCst);
    }
}

/// Records acquisition of a part-scoped dictionary borrower when a
/// [`DictLifecycleScope`] is active; returns `true` if counted.
#[cfg(any(test, feature = "test-support"))]
#[inline]
pub(crate) fn record_part_borrower_acquired() -> bool {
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
#[cfg(any(test, feature = "test-support"))]
#[inline]
pub(crate) fn record_part_borrower_released() {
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
#[cfg(any(test, feature = "test-support"))]
#[inline]
pub(crate) fn record_execution_dict_acquired() -> usize {
    if !DICT_LIFECYCLE_ACTIVE.load(AtomicOrdering::Acquire) {
        return 0;
    }
    DICT_EXEC_ACQ.fetch_add(1, AtomicOrdering::Relaxed);
    DICT_EXEC_ACTIVE.fetch_add(1, AtomicOrdering::AcqRel);
    1
}

/// Records destruction of `count` execution-owned dictionary handles previously
/// counted by [`record_execution_dict_acquired`].
#[cfg(any(test, feature = "test-support"))]
#[inline]
pub(crate) fn record_execution_dict_destroyed(count: usize) {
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
#[cfg(any(test, feature = "test-support"))]
#[inline]
pub(crate) fn record_aggregate_render(dicts_valid: bool) {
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
#[cfg(any(test, feature = "test-support"))]
#[inline]
pub(crate) fn record_warm_resident_reuse(table_id: usize) {
    if !DICT_LIFECYCLE_ACTIVE.load(AtomicOrdering::Acquire) {
        return;
    }
    DICT_WARM_REUSES.fetch_add(1, AtomicOrdering::Relaxed);
    DICT_LAST_RESIDENT_ID.store(table_id, AtomicOrdering::Release);
}

/// Records insertion of a newly built resident shared dictionary table
/// identified by `table_id`.
#[cfg(any(test, feature = "test-support"))]
#[inline]
pub(crate) fn record_resident_table_insert(table_id: usize) {
    if !DICT_LIFECYCLE_ACTIVE.load(AtomicOrdering::Acquire) {
        return;
    }
    DICT_RESIDENT_INSERTS.fetch_add(1, AtomicOrdering::Relaxed);
    DICT_LAST_RESIDENT_ID.store(table_id, AtomicOrdering::Release);
}

/// Records a governed derived dictionary table lookup served resident
/// (`hit`) or built by its elected leader.
#[cfg(any(test, feature = "test-support"))]
#[inline]
pub(crate) fn record_derived_table(hit: bool) {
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
#[cfg(test)]
#[inline]
pub(crate) fn record_restart_block_resolution() {
    if DICT_LIFECYCLE_ACTIVE.load(AtomicOrdering::Acquire) {
        DICT_RESTART_BLOCKS.fetch_add(1, AtomicOrdering::Relaxed);
    }
}

/// Compressed-dictionary consistency state tracked by [`SharedBorrowedDictRegistry`].
enum CompressedDictMode {
    /// Compressed `OnPair` mode disabled for this query.
    Disabled,
    /// Enabled; no dictionary registered yet.
    Unset,
    /// All registered dictionaries so far share this single `OnPair` dictionary.
    SingleCompressed(Arc<CompressedOnPairDict>),
    /// Mixed dictionaries detected (multiple distinct `OnPair` dicts, or
    /// compressed + decoded/arena strings); Phase 1 end reconciles compressed refs.
    Mixed,
}

/// Drop guard removing a completed/panicked single-flight leader gate and
/// notifying waiting followers.
struct FlightGateGuard<'a> {
    /// Owning registry mutex guarding the in-flight gate lists.
    registry: &'a Mutex<BorrowedDictRegistryState>,
    /// Dictionary array pointer key identifying this single-flight entry.
    key: VortexArrayRef,
    /// Shared completion gate signalled when this guard drops.
    gate: Arc<crate::storage::SingleFlightGate>,
    /// Whether this gate belongs to the compressed (`true`) or decoded (`false`) slot list.
    compressed: bool,
}

impl Drop for FlightGateGuard<'_> {
    fn drop(&mut self) {
        {
            let mut guard = self
                .registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let slots = if self.compressed {
                &mut guard.in_flight_compressed
            } else {
                &mut guard.in_flight_decoded
            };
            slots.retain(|(src, g)| {
                !(VortexArrayRef::ptr_eq(src, &self.key) && Arc::ptr_eq(g, &self.gate))
            });
        }
        self.gate.complete();
    }
}

/// Drop guard removing a completed/panicked per-slot `Fp128` single-flight
/// leader gate and notifying waiting followers.
struct Fp128FlightGateGuard<'a> {
    /// Owning registry mutex guarding `in_flight_fp128`.
    registry: &'a Mutex<BorrowedDictRegistryState>,
    /// Dictionary slot index identifying this single-flight entry.
    slot: u32,
    /// Shared completion gate signalled when this guard drops.
    gate: Arc<crate::storage::SingleFlightGate>,
}

impl Drop for Fp128FlightGateGuard<'_> {
    fn drop(&mut self) {
        {
            let mut guard = self
                .registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .in_flight_fp128
                .retain(|(s, g)| !(*s == self.slot && Arc::ptr_eq(g, &self.gate)));
        }
        self.gate.complete();
    }
}

/// Mutable Phase 1 registry collecting unique borrowed string dictionaries
/// behind a single [`MemoryReservation`].
///
/// Registration happens at most once per unique dictionary per file (never per
/// row), assigning a stable `dict_slot: u32` shared across all workers and
/// Phase 2 partitions.
pub(crate) struct SharedBorrowedDictRegistry {
    /// Lock-free fast-path flag allowing compressed `OnPair` dictionary registration.
    allow_compressed_fast: AtomicBool,
    /// Task memory pool backing the registry's shared [`MemoryReservation`].
    pool: Arc<dyn MemoryPool>,
    /// Optional node-wide LRU cache of immutable unpacked [`CompressedOnPairDict`]s.
    onpair_cache: Option<Arc<DecodedOnPairCache>>,
    /// Optional query-attempt cancellation token checked on single-flight waits
    /// and forwarded to [`DecodedOnPairCache`].
    cancellation: Option<CancellationToken>,
    /// Number of times a per-dictionary `Fp128` table was actually built on this
    /// registry (verifies single-flight deduplication under concurrent workers).
    #[cfg(test)]
    fp128_build_count: AtomicUsize,
    /// Mutex-protected dictionary table, single-flight gates, and reservation.
    inner: Mutex<BorrowedDictRegistryState>,
}

/// Charged per-entry 64-bit hash buffer for an uncached dictionary slot.
///
/// Retains its own [`MemoryReservation`] on the query [`MemoryPool`] until the
/// owning [`SharedBorrowedDictRegistry`] / [`SharedBorrowedDicts`] drops.
struct ChargedSlotHashes {
    /// Per-entry 64-bit semantic hashes computed with [`BYTE_HASHER_SEED`].
    hashes: Arc<[u64]>,
    /// Retained memory reservation covering `hashes.len() * size_of::<u64>()`.
    _reservation: MemoryReservation,
}

/// Borrowed or owned per-entry 64-bit semantic hashes for a decoded dictionary.
pub(crate) enum DictEntryHashes<'a> {
    /// Zero-copy slice borrowed from a cached [`crate::storage::RetainedFlatDict`].
    Borrowed(&'a [u64]),
    /// Charged query-scoped hash buffer owned by [`SharedBorrowedDictRegistry`].
    Owned(Arc<[u64]>),
}

impl DictEntryHashes<'_> {
    /// Returns the per-entry 64-bit semantic hashes indexed by dictionary code.
    #[inline]
    #[must_use]
    pub(crate) fn as_slice(&self) -> &[u64] {
        match self {
            Self::Borrowed(s) => s,
            Self::Owned(a) => a,
        }
    }
}

/// Interior mutable state of [`SharedBorrowedDictRegistry`].
struct BorrowedDictRegistryState {
    /// Registered `(optional_source_values, borrowed_dict)` entries indexed by `dict_slot`.
    ///
    /// `None` is used for owned constant entries and ad-hoc decoded segment arrays
    /// that are not deduplicated by [`VortexArrayRef::ptr_eq`].
    dicts: Vec<(Option<VortexArrayRef>, BorrowedDict)>,
    /// Deduplicated constant entries `(bytes, handle, semantic_hash)` registered
    /// via [`SharedBorrowedDictRegistry::register_constant`].
    constants: Vec<(Box<[u8]>, DictHandle, u64)>,
    /// Lazily populated charged per-entry hash buffers aligned with [`Self::dicts`]
    /// for uncached dictionaries whose `RetainedFlatDict::entry_hashes()` is `None`.
    slot_hashes: Vec<Option<ChargedSlotHashes>>,
    /// Lazily populated charged per-entry keyed 128-bit `Fp128` buffers aligned
    /// with [`Self::dicts`], computed once per dictionary for exact `Fp128`
    /// composite grouping.
    slot_fp128: Vec<Option<Arc<crate::storage::file_cache::FlatDictFp128Table>>>,
    /// Per-key single-flight gates for compressed `OnPair` unpacking so
    /// concurrent workers never redundantly unpack the same dictionary.
    in_flight_compressed: Vec<(VortexArrayRef, Arc<crate::storage::SingleFlightGate>)>,
    /// Per-key single-flight gates for full UTF-8 dictionary decoding so
    /// concurrent workers never redundantly decompress the same `OnPair` dict.
    in_flight_decoded: Vec<(VortexArrayRef, Arc<crate::storage::SingleFlightGate>)>,
    /// Per-slot single-flight gates for `Fp128` fingerprint table construction
    /// so concurrent workers hitting the same dictionary slot build strictly once.
    in_flight_fp128: Vec<(u32, Arc<crate::storage::SingleFlightGate>)>,
    /// Tracks whether compressed `OnPair` dictionaries remain uniform or mixed.
    mode: CompressedDictMode,
    /// `true` if at least one compressed `OnPair` dictionary was registered.
    any_compressed: bool,
    /// Single shared reservation accounting for all borrowed dictionary memory.
    reservation: MemoryReservation,
    /// Number of execution-owned dictionaries counted by [`DictLifecycleScope`].
    #[cfg(any(test, feature = "test-support"))]
    observed_dicts: usize,
    /// Optional RAII guard releasing session-level `hash_only_cols` and
    /// `hash_only_front_coded_keys` reservations when ingest completes.
    hash_only_guard: Option<crate::oracle::vortex_scan::HashOnlyColsGuard>,
}

impl SharedBorrowedDictRegistry {
    /// Creates an empty registry charging `pool` under a single shared reservation.
    ///
    /// When `allow_compressed_onpair` is `true`, `OnPair` string dictionaries
    /// sharing a single dictionary stay compressed (zero decompression) across
    /// Phase 1 and Phase 2; mixed dictionaries are automatically detected and
    /// reconciled at the Phase 1 -> Phase 2 boundary.
    #[cfg(test)]
    pub(crate) fn new(pool: &Arc<dyn MemoryPool>, allow_compressed_onpair: bool) -> Self {
        Self::with_onpair_cache(pool, allow_compressed_onpair, None)
    }

    /// Creates an empty registry charging `pool` under a single shared
    /// reservation, optionally backed by the node-wide [`DecodedOnPairCache`].
    pub(crate) fn with_onpair_cache(
        pool: &Arc<dyn MemoryPool>,
        allow_compressed_onpair: bool,
        onpair_cache: Option<Arc<DecodedOnPairCache>>,
    ) -> Self {
        let reservation = MemoryConsumer::new("VortexAggregateExec[shared_dicts]").register(pool);
        Self {
            allow_compressed_fast: AtomicBool::new(allow_compressed_onpair),
            pool: Arc::clone(pool),
            onpair_cache,
            cancellation: None,
            #[cfg(test)]
            fp128_build_count: AtomicUsize::new(0),
            inner: Mutex::new(BorrowedDictRegistryState {
                dicts: Vec::new(),
                constants: Vec::new(),
                slot_hashes: Vec::new(),
                slot_fp128: Vec::new(),
                in_flight_compressed: Vec::new(),
                in_flight_decoded: Vec::new(),
                in_flight_fp128: Vec::new(),
                mode: if allow_compressed_onpair {
                    CompressedDictMode::Unset
                } else {
                    CompressedDictMode::Disabled
                },
                any_compressed: false,
                reservation,
                #[cfg(any(test, feature = "test-support"))]
                observed_dicts: 0,
                hash_only_guard: None,
            }),
        }
    }

    /// Attaches the executing query attempt's [`CancellationToken`] so single-flight
    /// waiters abort promptly on cancellation without starting duplicate work.
    #[must_use]
    pub(crate) fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    /// Returns the optional query-attempt [`CancellationToken`] attached to this
    /// registry.
    #[inline]
    pub(crate) fn cancellation(&self) -> Option<&CancellationToken> {
        self.cancellation.as_ref()
    }

    /// Returns the optional node-wide [`DecodedOnPairCache`] backing this registry.
    #[inline]
    pub(crate) fn onpair_cache(&self) -> Option<&Arc<DecodedOnPairCache>> {
        self.onpair_cache.as_ref()
    }

    /// Returns the query [`MemoryPool`] backing this registry for temporary
    /// worker allocations (such as sparse dictionary `take()` buffers).
    #[inline]
    pub(crate) fn memory_pool(&self) -> &Arc<dyn MemoryPool> {
        &self.pool
    }

    /// Lock-free check for whether workers should attempt compressed `OnPair`
    /// registration before decoding to `VarBinViewArray`.
    #[inline]
    pub(crate) fn allow_compressed(&self) -> bool {
        self.allow_compressed_fast.load(AtomicOrdering::Relaxed)
    }

    /// Notes that a non-compressed string source (e.g. `ArrowFallback` or
    /// `Constant`) was observed during Phase 1 so any earlier compressed
    /// dictionaries are reconciled to UTF-8 at the end of Phase 1.
    pub(crate) fn mark_non_compressed_seen(&self) {
        if !self.allow_compressed_fast.load(AtomicOrdering::Relaxed) {
            return;
        }
        if let Ok(mut guard) = self.inner.lock() {
            match guard.mode {
                CompressedDictMode::Unset => {
                    guard.mode = CompressedDictMode::Disabled;
                    self.allow_compressed_fast
                        .store(false, AtomicOrdering::Relaxed);
                }
                CompressedDictMode::SingleCompressed(_) => {
                    guard.mode = CompressedDictMode::Mixed;
                    self.allow_compressed_fast
                        .store(false, AtomicOrdering::Relaxed);
                }
                CompressedDictMode::Disabled | CompressedDictMode::Mixed => {}
            }
        }
    }

    /// Returns `true` when `source_values` is already registered (either decoded
    /// or compressed) in this registry.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the registry mutex is poisoned.
    pub(crate) fn contains(&self, source_values: &VortexArrayRef) -> DataFusionResult<bool> {
        let guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        Ok(guard.dicts.iter().any(|(src, _)| {
            src.as_ref()
                .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
        }))
    }

    /// Looks up an already-registered decoded [`VarBinViewArray`] by
    /// [`VortexArrayRef::ptr_eq`] so `DictEvalCache` and workers never
    /// decompress the same `OnPair` dictionary twice.
    ///
    /// Looks up an already-decoded string dictionary and its registry slot by
    /// [`VortexArrayRef::ptr_eq`] without re-decoding or re-registering.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the registry mutex is poisoned
    /// or the slot index exceeds `u32::MAX`.
    pub(crate) fn get_decoded_with_slot(
        &self,
        source_values: &VortexArrayRef,
    ) -> DataFusionResult<Option<(u32, Arc<CachedDecodedVarBinView>)>> {
        let guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if let Some((pos, (_, BorrowedDict::Decoded(existing)))) =
            guard.dicts.iter().enumerate().find(|(_, (src, d))| {
                matches!(d, BorrowedDict::Decoded(_))
                    && src
                        .as_ref()
                        .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
            })
        {
            let slot = u32::try_from(pos).map_err(|_| {
                DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
            })?;
            return Ok(Some((slot, Arc::clone(existing))));
        }
        Ok(None)
    }

    /// Looks up an already-registered compressed `OnPair` dictionary by
    /// [`VortexArrayRef::ptr_eq`] without constructing a new [`CompressedOnPairDict`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the registry mutex is poisoned
    /// or the slot index overflows `u32`.
    pub(crate) fn get_compressed(
        &self,
        source_values: &VortexArrayRef,
    ) -> DataFusionResult<Option<(u32, Arc<CompressedOnPairDict>)>> {
        let guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if let Some((pos, (_, BorrowedDict::Compressed(existing)))) =
            guard.dicts.iter().enumerate().find(|(_, (src, d))| {
                matches!(d, BorrowedDict::Compressed(_))
                    && src
                        .as_ref()
                        .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
            })
        {
            let slot = u32::try_from(pos).map_err(|_| {
                DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
            })?;
            return Ok(Some((slot, Arc::clone(existing))));
        }
        Ok(None)
    }

    /// Attempts to register a compressed `OnPair` dictionary `comp`.
    ///
    /// Returns `Ok(Some((slot, registered_comp)))` if `comp` is accepted in
    /// single-dictionary compressed mode (reusing an already-registered `Arc` on
    /// hit so workers never retain duplicate uncharged copies), or `Ok(None)` if
    /// compressed mode is disabled or `comp` has a different `OnPair` dictionary
    /// than previously registered chunks (transitioning the registry to `Mixed`
    /// so the caller decodes normally).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving memory fails,
    /// or [`DataFusionError::Execution`] if the mutex is poisoned.
    pub(crate) fn try_register_compressed(
        &self,
        source_values: &VortexArrayRef,
        comp: &Arc<CompressedOnPairDict>,
    ) -> DataFusionResult<Option<(u32, Arc<CompressedOnPairDict>)>> {
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if let Some((pos, (_, BorrowedDict::Compressed(existing)))) =
            guard.dicts.iter().enumerate().find(|(_, (src, d))| {
                matches!(d, BorrowedDict::Compressed(_))
                    && src
                        .as_ref()
                        .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
            })
        {
            let slot = u32::try_from(pos).map_err(|_| {
                DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
            })?;
            return Ok(Some((slot, Arc::clone(existing))));
        }
        match &guard.mode {
            CompressedDictMode::Disabled | CompressedDictMode::Mixed => return Ok(None),
            CompressedDictMode::Unset => {
                guard.mode = CompressedDictMode::SingleCompressed(Arc::clone(comp));
            }
            CompressedDictMode::SingleCompressed(first) => {
                if !first.shares_dictionary_with(comp) {
                    guard.mode = CompressedDictMode::Mixed;
                    self.allow_compressed_fast
                        .store(false, AtomicOrdering::Relaxed);
                    return Ok(None);
                }
            }
        }
        let slot = guard.dicts.len();
        if slot > MAX_DICT_SLOT {
            return Err(DataFusionError::Execution(
                "shared dictionary count exceeds 31-bit GermanStr limit".to_owned(),
            ));
        }
        if !comp.is_cache_charged() {
            guard.reservation.try_grow(comp.allocated_bytes())?;
        }
        guard.any_compressed = true;
        guard.dicts.push((
            Some(source_values.clone()),
            BorrowedDict::Compressed(Arc::clone(comp)),
        ));
        #[cfg(any(test, feature = "test-support"))]
        {
            guard.observed_dicts = guard
                .observed_dicts
                .saturating_add(record_execution_dict_acquired());
        }
        guard.slot_hashes.push(None);
        guard.slot_fp128.push(None);
        guard
            .in_flight_compressed
            .retain(|(src, _)| !VortexArrayRef::ptr_eq(src, source_values));
        Ok(Some((
            u32::try_from(slot).expect("slot bounded by MAX_DICT_SLOT"),
            Arc::clone(comp),
        )))
    }

    /// Single-flight lookup-or-build for a compressed `OnPair` dictionary.
    ///
    /// At most one concurrent worker unpacks `source_values` while peers wait on
    /// a per-key gate (never holding the registry mutex during `build`), then
    /// reuse the registered `Arc<CompressedOnPairDict>`.
    ///
    /// # Errors
    ///
    /// Returns any error produced by `build`, [`DataFusionError::ResourcesExhausted`]
    /// if reserving memory fails, or [`DataFusionError::Execution`] on lock poisoning.
    pub(crate) fn get_or_try_register_compressed(
        &self,
        source_values: &VortexArrayRef,
        build: impl FnOnce() -> DataFusionResult<Option<Arc<CompressedOnPairDict>>>,
    ) -> DataFusionResult<Option<(u32, Arc<CompressedOnPairDict>)>> {
        if !self.allow_compressed() {
            return Ok(None);
        }
        loop {
            /// Single-flight coordination outcome for compressed dictionary registration.
            enum FlightRole {
                /// Registry already resolved this key or compressed mode is disabled or mixed.
                Existing(Option<(u32, Arc<CompressedOnPairDict>)>),
                /// Another worker is currently building this key; wait on its gate.
                Wait(Arc<crate::storage::SingleFlightGate>),
                /// This caller owns building and registering the key and must signal the gate.
                Lead(Arc<crate::storage::SingleFlightGate>),
            }
            let role = {
                let mut guard = self.inner.lock().map_err(|_| {
                    DataFusionError::Execution(
                        "SharedBorrowedDictRegistry lock poisoned".to_owned(),
                    )
                })?;
                if let Some((pos, (_, BorrowedDict::Compressed(existing)))) =
                    guard.dicts.iter().enumerate().find(|(_, (src, d))| {
                        matches!(d, BorrowedDict::Compressed(_))
                            && src
                                .as_ref()
                                .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
                    })
                {
                    let slot = u32::try_from(pos).map_err(|_| {
                        DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
                    })?;
                    FlightRole::Existing(Some((slot, Arc::clone(existing))))
                } else if matches!(
                    guard.mode,
                    CompressedDictMode::Disabled | CompressedDictMode::Mixed
                ) {
                    FlightRole::Existing(None)
                } else if let Some((_, existing_gate)) = guard
                    .in_flight_compressed
                    .iter()
                    .find(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
                {
                    FlightRole::Wait(Arc::clone(existing_gate))
                } else {
                    if self
                        .cancellation
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution(
                            "dictionary preparation cancelled".to_owned(),
                        ));
                    }
                    let g = Arc::new(crate::storage::SingleFlightGate::new());
                    guard
                        .in_flight_compressed
                        .push((source_values.clone(), Arc::clone(&g)));
                    FlightRole::Lead(g)
                }
            };
            match role {
                FlightRole::Existing(res) => return Ok(res),
                FlightRole::Wait(gate) => {
                    gate.wait(self.cancellation.as_ref()).map_err(|_| {
                        DataFusionError::Execution("dictionary preparation cancelled".to_owned())
                    })?;
                }
                FlightRole::Lead(gate) => {
                    let _guard = FlightGateGuard {
                        registry: &self.inner,
                        key: source_values.clone(),
                        gate,
                        compressed: true,
                    };
                    if let Some(hit) = self.get_compressed(source_values)? {
                        return Ok(Some(hit));
                    }
                    if !self.allow_compressed() {
                        return Ok(None);
                    }
                    return match build()? {
                        Some(comp) => self.try_register_compressed(source_values, &comp),
                        None => Ok(None),
                    };
                }
            }
        }
    }

    /// Single-flight lookup-or-unpack for a compressed `OnPair` dictionary,
    /// consulting the node-wide [`DecodedOnPairCache`] before unpacking.
    ///
    /// When [`DecodedOnPairCache`] already holds a canonical decoded
    /// [`VarBinViewArray`] for `source_values` (from a prior heterogeneous
    /// query), immediately switches the registry out of compressed mode and
    /// returns `Ok(None)` so workers use the cached decoded dictionary without
    /// triggering retroactive `redecode_dirty_workers` passes.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if unpacking `OnPair` buffers fails,
    /// reserving memory fails, or the registry mutex is poisoned.
    pub(crate) fn get_or_try_build_compressed(
        &self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<(u32, Arc<CompressedOnPairDict>)>> {
        if !self.allow_compressed() {
            return Ok(None);
        }
        if let Some(cache) = &self.onpair_cache
            && cache.peek_decoded(source_values)
        {
            self.mark_non_compressed_seen();
            return Ok(None);
        }
        self.get_or_try_register_compressed(source_values, || {
            if let Some(cache) = &self.onpair_cache {
                cache.get_or_try_build(source_values, ctx)
            } else {
                CompressedOnPairDict::try_new(source_values, ctx).map(|o| o.map(Arc::new))
            }
        })
    }

    /// Single-flight lookup-or-decode for a canonical UTF-8 `VarBinViewArray`
    /// dictionary, consulting the node-wide [`DecodedOnPairCache`] before
    /// decompressing `OnPair`/`FSST` arrays.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex decoding, memory reservation, or
    /// registry locking fails.
    pub(crate) fn get_or_decode_varbinview(
        &self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<(u32, Arc<CachedDecodedVarBinView>)> {
        self.get_or_register_decoded(source_values, || {
            if let Some(cache) = &self.onpair_cache {
                cache.get_or_decode_varbinview_with_context(
                    source_values,
                    ctx,
                    None,
                    self.cancellation.as_ref(),
                )
            } else if let Some(retained) =
                crate::storage::file_cache::extract_retained_flat_dict_any(source_values)
            {
                Ok(Arc::new(CachedDecodedVarBinView::from_retained_flat_dict(
                    retained,
                )))
            } else {
                let decoded = source_values
                    .clone()
                    .execute::<VarBinViewArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                Ok(Arc::new(CachedDecodedVarBinView::new_uncached(decoded)))
            }
        })
    }

    /// Single-flight lookup-or-decode for a UTF-8 [`CachedDecodedVarBinView`]
    /// dictionary.
    ///
    /// At most one concurrent worker decompresses `source_values` while peers
    /// wait on a cancellable per-key condition-variable gate (never holding the
    /// registry mutex during `decode`), then reuse the registered
    /// `(dict_slot, Arc<CachedDecodedVarBinView>)`.
    ///
    /// # Errors
    ///
    /// Returns any error produced by `decode`, [`DataFusionError::ResourcesExhausted`]
    /// if reserving memory fails, or [`DataFusionError::Execution`] on
    /// cancellation or lock poisoning.
    pub(crate) fn get_or_register_decoded(
        &self,
        source_values: &VortexArrayRef,
        decode: impl FnOnce() -> DataFusionResult<Arc<CachedDecodedVarBinView>>,
    ) -> DataFusionResult<(u32, Arc<CachedDecodedVarBinView>)> {
        let mut decode = Some(decode);
        loop {
            /// Single-flight coordination outcome for decoded dictionary registration.
            enum FlightRole {
                /// Registry already holds a decoded dictionary for this source array.
                Hit(u32, Arc<CachedDecodedVarBinView>),
                /// Another worker is currently decoding this key; wait on its gate.
                Wait(Arc<crate::storage::SingleFlightGate>),
                /// This caller owns decoding and registering the key and must signal the gate.
                Lead(Arc<crate::storage::SingleFlightGate>),
            }
            let role = {
                let mut guard = self.inner.lock().map_err(|_| {
                    DataFusionError::Execution(
                        "SharedBorrowedDictRegistry lock poisoned".to_owned(),
                    )
                })?;
                if let Some((pos, (_, BorrowedDict::Decoded(existing)))) =
                    guard.dicts.iter().enumerate().find(|(_, (src, d))| {
                        matches!(d, BorrowedDict::Decoded(_))
                            && src
                                .as_ref()
                                .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
                    })
                {
                    let slot = u32::try_from(pos).map_err(|_| {
                        DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
                    })?;
                    FlightRole::Hit(slot, Arc::clone(existing))
                } else if let Some((_, existing_gate)) = guard
                    .in_flight_decoded
                    .iter()
                    .find(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
                {
                    FlightRole::Wait(Arc::clone(existing_gate))
                } else {
                    if self
                        .cancellation
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution(
                            "dictionary preparation cancelled".to_owned(),
                        ));
                    }
                    let g = Arc::new(crate::storage::SingleFlightGate::new());
                    guard
                        .in_flight_decoded
                        .push((source_values.clone(), Arc::clone(&g)));
                    FlightRole::Lead(g)
                }
            };
            match role {
                FlightRole::Hit(slot, existing) => return Ok((slot, existing)),
                FlightRole::Wait(gate) => {
                    gate.wait(self.cancellation.as_ref()).map_err(|_| {
                        DataFusionError::Execution("dictionary preparation cancelled".to_owned())
                    })?;
                }
                FlightRole::Lead(gate) => {
                    let _guard = FlightGateGuard {
                        registry: &self.inner,
                        key: source_values.clone(),
                        gate,
                        compressed: false,
                    };
                    if let Some(hit) = self.get_decoded_with_slot(source_values)? {
                        return Ok(hit);
                    }
                    let decoded = decode
                        .take()
                        .expect("leader decode closure consumed at most once")(
                    )?;
                    return self.register(source_values, &decoded);
                }
            }
        }
    }

    /// Registers a decoded `(source_values, values)` dictionary if absent (by
    /// [`VortexArrayRef::ptr_eq`] among [`BorrowedDict::Decoded`] slots only)
    /// and returns `(dict_slot, registered_values)`.
    ///
    /// When `values` is already charged against [`crate::resources::OracleMetadataResources`] via
    /// [`DecodedOnPairCache`] (`values.is_cache_charged()`), skips charging the
    /// query [`MemoryPool`] so the allocation is accounted once across its full
    /// lifetime without double-charging.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving uncached
    /// `values.retained_bytes()` exceeds the query memory pool, or
    /// [`DataFusionError::Execution`] if the internal mutex is poisoned.
    pub(crate) fn register(
        &self,
        source_values: &VortexArrayRef,
        values: &Arc<CachedDecodedVarBinView>,
    ) -> DataFusionResult<(u32, Arc<CachedDecodedVarBinView>)> {
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if let Some((pos, (_, BorrowedDict::Decoded(existing)))) =
            guard.dicts.iter().enumerate().find(|(_, (src, d))| {
                matches!(d, BorrowedDict::Decoded(_))
                    && src
                        .as_ref()
                        .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
            })
        {
            let slot = u32::try_from(pos).map_err(|_| {
                DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
            })?;
            return Ok((slot, Arc::clone(existing)));
        }
        match guard.mode {
            CompressedDictMode::Unset => {
                guard.mode = CompressedDictMode::Disabled;
                self.allow_compressed_fast
                    .store(false, AtomicOrdering::Relaxed);
            }
            CompressedDictMode::SingleCompressed(_) => {
                guard.mode = CompressedDictMode::Mixed;
                self.allow_compressed_fast
                    .store(false, AtomicOrdering::Relaxed);
            }
            CompressedDictMode::Disabled | CompressedDictMode::Mixed => {}
        }
        let slot = guard.dicts.len();
        if slot > MAX_DICT_SLOT {
            return Err(DataFusionError::Execution(
                "shared dictionary count exceeds 31-bit GermanStr limit".to_owned(),
            ));
        }
        if u32::try_from(values.len()).is_err() {
            return Err(DataFusionError::Execution(
                "shared dictionary entry count exceeds 32-bit DictHandle code limit".to_owned(),
            ));
        }
        if !values.is_cache_charged() {
            guard.reservation.try_grow(values.retained_bytes())?;
        }
        guard.dicts.push((
            Some(source_values.clone()),
            BorrowedDict::Decoded(Arc::clone(values)),
        ));
        #[cfg(any(test, feature = "test-support"))]
        {
            guard.observed_dicts = guard
                .observed_dicts
                .saturating_add(record_execution_dict_acquired());
        }
        guard.slot_hashes.push(None);
        guard.slot_fp128.push(None);
        guard
            .in_flight_decoded
            .retain(|(src, _)| !VortexArrayRef::ptr_eq(src, source_values));
        Ok((
            u32::try_from(slot).expect("slot bounded by MAX_DICT_SLOT"),
            Arc::clone(values),
        ))
    }

    /// Reserves space for one additional slot across `dicts`, `slot_hashes`,
    /// and `slot_fp128`, pre-admitting peak reallocation overlap and reconciling
    /// the reservation with actual capacity growth.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool or
    /// allocator refuses the growth.
    fn reserve_slot_vectors_for_one(guard: &mut BorrowedDictRegistryState) -> DataFusionResult<()> {
        let cap_bytes = |g: &BorrowedDictRegistryState| -> usize {
            g.dicts
                .capacity()
                .saturating_mul(size_of::<(Option<VortexArrayRef>, BorrowedDict)>())
                .saturating_add(
                    g.slot_hashes
                        .capacity()
                        .saturating_mul(size_of::<Option<ChargedSlotHashes>>()),
                )
                .saturating_add(g.slot_fp128.capacity().saturating_mul(size_of::<
                    Option<Arc<crate::storage::file_cache::FlatDictFp128Table>>,
                >()))
        };
        let need_dicts_grow = guard.dicts.len() == guard.dicts.capacity();
        let need_hashes_grow = guard.slot_hashes.len() == guard.slot_hashes.capacity();
        let need_fp128_grow = guard.slot_fp128.len() == guard.slot_fp128.capacity();
        let old_bytes = cap_bytes(guard);
        let peak_growth = (if need_dicts_grow {
            guard
                .dicts
                .len()
                .saturating_add(1)
                .saturating_mul(size_of::<(Option<VortexArrayRef>, BorrowedDict)>())
        } else {
            0
        })
        .saturating_add(if need_hashes_grow {
            guard
                .slot_hashes
                .len()
                .saturating_add(1)
                .saturating_mul(size_of::<Option<ChargedSlotHashes>>())
        } else {
            0
        })
        .saturating_add(if need_fp128_grow {
            guard
                .slot_fp128
                .len()
                .saturating_add(1)
                .saturating_mul(size_of::<
                    Option<Arc<crate::storage::file_cache::FlatDictFp128Table>>,
                >())
        } else {
            0
        });
        if peak_growth > 0 {
            guard.reservation.try_grow(peak_growth)?;
        }
        let reserve_ok = (!need_dicts_grow || guard.dicts.try_reserve_exact(1).is_ok())
            && (!need_hashes_grow || guard.slot_hashes.try_reserve_exact(1).is_ok())
            && (!need_fp128_grow || guard.slot_fp128.try_reserve_exact(1).is_ok());
        if !reserve_ok {
            if peak_growth > 0 {
                let actual_delta = cap_bytes(guard).saturating_sub(old_bytes);
                let release = peak_growth.saturating_sub(actual_delta);
                if release > 0 {
                    guard
                        .reservation
                        .shrink(release.min(guard.reservation.size()));
                }
            }
            return Err(DataFusionError::ResourcesExhausted(
                "allocator refused growing SharedBorrowedDictRegistry slot vectors".to_owned(),
            ));
        }
        if peak_growth > 0 {
            let actual_delta = cap_bytes(guard).saturating_sub(old_bytes);
            if peak_growth > actual_delta {
                guard
                    .reservation
                    .shrink((peak_growth - actual_delta).min(guard.reservation.size()));
            } else if actual_delta > peak_growth {
                guard.reservation.try_grow(actual_delta - peak_growth)?;
            }
        }
        Ok(())
    }

    /// Registers a governed `16 B/code` front-coded fingerprint dictionary
    /// (deduplicated by `source_values` pointer or shared fingerprint table
    /// identity) for lazy survivor string resolution without expanding full
    /// `FlatDict` payloads.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the slot
    /// metadata exceeds the query memory pool, or [`DataFusionError::Execution`]
    /// if the dictionary slot or entry count exceeds `GermanStr` limits or the
    /// internal mutex is poisoned.
    pub(crate) fn register_front_coded_fingerprints(
        &self,
        source_values: &VortexArrayRef,
        entry: Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>,
        session: &vortex::session::VortexSession,
    ) -> DataFusionResult<u32> {
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if guard.hash_only_guard.is_none() {
            guard.hash_only_guard =
                Some(crate::oracle::vortex_scan::scoped_hash_only_guard_from_session(session));
        }
        if let Some((pos, _)) = guard.dicts.iter().enumerate().find(|(_, (src, d))| {
            matches!(
                d,
                BorrowedDict::FrontCodedFingerprints(existing)
                    if Arc::ptr_eq(&existing.table, &entry.table)
                        || src
                            .as_ref()
                            .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
            )
        }) {
            return u32::try_from(pos).map_err(|_| {
                DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
            });
        }
        let slot = guard.dicts.len();
        if slot > MAX_FP128_DICT_SLOT as usize {
            return Err(DataFusionError::Execution(
                "shared dictionary count exceeds 30-bit Fp128 GermanStr limit".to_owned(),
            ));
        }
        if u32::try_from(entry.table.len()).is_err() {
            return Err(DataFusionError::Execution(
                "front-coded fingerprint dictionary entry count exceeds u32".to_owned(),
            ));
        }
        Self::reserve_slot_vectors_for_one(&mut guard)?;
        guard.dicts.push((
            Some(source_values.clone()),
            BorrowedDict::FrontCodedFingerprints(entry),
        ));
        #[cfg(any(test, feature = "test-support"))]
        {
            guard.observed_dicts = guard
                .observed_dicts
                .saturating_add(record_execution_dict_acquired());
        }
        guard.slot_hashes.push(None);
        guard.slot_fp128.push(None);
        Ok(u32::try_from(slot).expect("slot bounded by MAX_FP128_DICT_SLOT"))
    }

    /// Registers an owned constant string/binary value (deduplicated by exact
    /// bytes) as a valid single-entry dictionary slot (`code = 0`) and returns
    /// `(DictHandle, semantic_hash)`.
    ///
    /// Constant bytes and backing dictionary storage are charged against this
    /// registry's shared [`MemoryReservation`] until the last consumer releases
    /// [`SharedBorrowedDicts`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving memory fails,
    /// or [`DataFusionError::Execution`] if the registry mutex is poisoned or
    /// the slot count exceeds [`MAX_DICT_SLOT`].
    pub(crate) fn register_constant(&self, bytes: &[u8]) -> DataFusionResult<(DictHandle, u64)> {
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if let Some((_, handle, hash)) = guard
            .constants
            .iter()
            .find(|(existing, _, _)| existing.as_ref() == bytes)
        {
            return Ok((*handle, *hash));
        }
        let slot = guard.dicts.len();
        if slot > MAX_DICT_SLOT {
            return Err(DataFusionError::Execution(
                "shared dictionary count exceeds 31-bit DictHandle slot limit".to_owned(),
            ));
        }
        match guard.mode {
            CompressedDictMode::Unset => {
                guard.mode = CompressedDictMode::Disabled;
                self.allow_compressed_fast
                    .store(false, AtomicOrdering::Relaxed);
            }
            CompressedDictMode::SingleCompressed(_) => {
                guard.mode = CompressedDictMode::Mixed;
                self.allow_compressed_fast
                    .store(false, AtomicOrdering::Relaxed);
            }
            CompressedDictMode::Disabled | CompressedDictMode::Mixed => {}
        }
        let vbv = VarBinViewArray::from_iter_bin([bytes]);
        let cached = Arc::new(CachedDecodedVarBinView::new_uncached(vbv));
        let charge = cached.retained_bytes().saturating_add(bytes.len());
        guard.reservation.try_grow(charge)?;
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let hash = hasher.hash_bytes(bytes);
        let slot_u32 = u32::try_from(slot).expect("slot bounded by MAX_DICT_SLOT");
        let handle = DictHandle::new(slot_u32, 0);
        guard.dicts.push((None, BorrowedDict::Decoded(cached)));
        #[cfg(any(test, feature = "test-support"))]
        {
            guard.observed_dicts = guard
                .observed_dicts
                .saturating_add(record_execution_dict_acquired());
        }
        guard.slot_hashes.push(None);
        guard.slot_fp128.push(None);
        guard
            .constants
            .push((bytes.to_vec().into_boxed_slice(), handle, hash));
        Ok((handle, hash))
    }

    /// Registers an owned decoded [`CachedDecodedVarBinView`] (for example a
    /// non-dictionary segment array in a composite key) without `ptr_eq`
    /// deduplication, charging its retained bytes on this registry's shared
    /// [`MemoryReservation`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving memory fails,
    /// or [`DataFusionError::Execution`] if the registry mutex is poisoned,
    /// `values.len()` exceeds `u32::MAX`, or the slot count exceeds
    /// [`MAX_DICT_SLOT`].
    pub(crate) fn register_owned_decoded(
        &self,
        values: Arc<CachedDecodedVarBinView>,
    ) -> DataFusionResult<u32> {
        if u32::try_from(values.len()).is_err() {
            return Err(DataFusionError::Execution(
                "shared dictionary entry count exceeds 32-bit DictHandle code limit".to_owned(),
            ));
        }
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        let slot = guard.dicts.len();
        if slot > MAX_DICT_SLOT {
            return Err(DataFusionError::Execution(
                "shared dictionary count exceeds 31-bit DictHandle slot limit".to_owned(),
            ));
        }
        match guard.mode {
            CompressedDictMode::Unset => {
                guard.mode = CompressedDictMode::Disabled;
                self.allow_compressed_fast
                    .store(false, AtomicOrdering::Relaxed);
            }
            CompressedDictMode::SingleCompressed(_) => {
                guard.mode = CompressedDictMode::Mixed;
                self.allow_compressed_fast
                    .store(false, AtomicOrdering::Relaxed);
            }
            CompressedDictMode::Disabled | CompressedDictMode::Mixed => {}
        }
        if !values.is_cache_charged() {
            guard.reservation.try_grow(values.retained_bytes())?;
        }
        guard.dicts.push((None, BorrowedDict::Decoded(values)));
        #[cfg(any(test, feature = "test-support"))]
        {
            guard.observed_dicts = guard
                .observed_dicts
                .saturating_add(record_execution_dict_acquired());
        }
        guard.slot_hashes.push(None);
        guard.slot_fp128.push(None);
        Ok(u32::try_from(slot).expect("slot bounded by MAX_DICT_SLOT"))
    }

    /// Returns per-entry 64-bit semantic hashes (seeded with [`BYTE_HASHER_SEED`])
    /// for decoded dictionary `slot`, borrowing cached [`crate::storage::RetainedFlatDict::entry_hashes`]
    /// when available or computing and charging a query-scoped hash buffer on
    /// [`Self::memory_pool`] for uncached dictionaries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the hash
    /// buffer exceeds the query memory pool, or [`DataFusionError::Execution`]
    /// if cancelled, lock-poisoned, or `slot` is out of bounds / non-decoded.
    pub(crate) fn entry_hashes_for_decoded<'a>(
        &self,
        slot: u32,
        values: &'a CachedDecodedVarBinView,
    ) -> DataFusionResult<DictEntryHashes<'a>> {
        if let Some(cached_hashes) = values
            .retained_flat_dict()
            .and_then(crate::storage::file_cache::RetainedFlatDict::entry_hashes)
        {
            return Ok(DictEntryHashes::Borrowed(cached_hashes));
        }
        let slot_idx = slot as usize;
        {
            let guard = self.inner.lock().map_err(|_| {
                DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
            })?;
            if let Some(Some(existing)) = guard.slot_hashes.get(slot_idx) {
                return Ok(DictEntryHashes::Owned(Arc::clone(&existing.hashes)));
            }
            if slot_idx >= guard.dicts.len() {
                return Err(DataFusionError::Execution(format!(
                    "shared dictionary slot {slot} out of bounds"
                )));
            }
        }
        if self
            .cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution(
                "dictionary hash computation cancelled".to_owned(),
            ));
        }
        let len = values.len();
        let hash_bytes = len.checked_mul(size_of::<u64>()).ok_or_else(|| {
            DataFusionError::Execution("dictionary hash buffer size overflow".to_owned())
        })?;
        let hash_res =
            MemoryConsumer::new("VortexAggregateExec[dict_entry_hashes]").register(&self.pool);
        hash_res.try_grow(hash_bytes)?;
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut buf = Vec::with_capacity(len);
        for idx in 0..len {
            if idx.trailing_zeros() >= 12
                && self
                    .cancellation
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution(
                    "dictionary hash computation cancelled".to_owned(),
                ));
            }
            buf.push(hasher.hash_bytes(values.bytes_at(idx)));
        }
        let hashes: Arc<[u64]> = Arc::from(buf.into_boxed_slice());
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if let Some(Some(existing)) = guard.slot_hashes.get(slot_idx) {
            return Ok(DictEntryHashes::Owned(Arc::clone(&existing.hashes)));
        }
        if slot_idx >= guard.slot_hashes.len() {
            return Err(DataFusionError::Execution(format!(
                "shared dictionary slot {slot} out of bounds"
            )));
        }
        guard.slot_hashes[slot_idx] = Some(ChargedSlotHashes {
            hashes: Arc::clone(&hashes),
            _reservation: hash_res,
        });
        Ok(DictEntryHashes::Owned(hashes))
    }

    /// Returns the number of per-dictionary `Fp128` table builds executed on
    /// this registry.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn fp128_build_count(&self) -> usize {
        self.fp128_build_count.load(AtomicOrdering::Relaxed)
    }

    /// Computes a query-pool-charged [`FlatDictFp128Table`] for a decoded
    /// dictionary without a cached retained table.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving or
    /// allocating the fingerprint table fails, or [`DataFusionError::Execution`]
    /// on overflow or cancellation.
    fn build_decoded_fp128_table(
        &self,
        values: &CachedDecodedVarBinView,
    ) -> DataFusionResult<Arc<crate::storage::file_cache::FlatDictFp128Table>> {
        if let Some(retained) = values.retained_flat_dict() {
            let table = retained.entry_fp128(&self.pool, self.cancellation.as_ref())?;
            #[cfg(test)]
            self.fp128_build_count.fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(table);
        }
        let len = values.len();
        let fp_bytes = len
            .checked_mul(size_of::<[u64; 2]>())
            .and_then(|b| b.checked_add(size_of::<Vec<[u64; 2]>>()))
            .ok_or_else(|| {
                DataFusionError::Execution("dictionary fp128 buffer size overflow".to_owned())
            })?;
        let fp_res =
            MemoryConsumer::new("VortexAggregateExec[dict_entry_fp128]").register(&self.pool);
        fp_res.try_grow(fp_bytes)?;
        let mut buf: Vec<[u64; 2]> = Vec::new();
        buf.try_reserve_exact(len).map_err(|_| {
            DataFusionError::ResourcesExhausted(
                "failed to allocate dictionary fp128 buffer".to_owned(),
            )
        })?;
        #[cfg(test)]
        self.fp128_build_count.fetch_add(1, AtomicOrdering::Relaxed);
        for idx in 0..len {
            if idx.trailing_zeros() >= 12
                && self
                    .cancellation
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution(
                    "dictionary fp128 computation cancelled".to_owned(),
                ));
            }
            buf.push(crate::oracle::vortex_scan::fp128_bytes(
                values.bytes_at(idx),
            ));
        }
        Ok(Arc::new(
            crate::storage::file_cache::FlatDictFp128Table::from_query_pool(buf, fp_bytes, fp_res),
        ))
    }

    /// Returns the memory-governed per-entry keyed 128-bit fingerprint table
    /// (`Arc<FlatDictFp128Table>`, `[lo, hi]` per code) for decoded dictionary
    /// `slot`.
    ///
    /// - When `values` is backed by a cache-resident [`crate::storage::RetainedFlatDict`]
    ///   (`Cached` or `CachedNullable`), reads or lazily builds the table
    ///   directly on the owning [`crate::storage::ImmutableFileCache`] entry
    ///   via single-flight coordination, charging the cache's unified byte
    ///   ceiling (with CLOCK eviction) and [`crate::resources::OracleMetadataResources`]
    ///   instead of [`Self::memory_pool`], and bypassing registry slot lookup.
    /// - When `values` is an uncached [`crate::storage::RetainedFlatDict`] or
    ///   a plain `VarBinViewArray`, validates that `slot` is in bounds and
    ///   computes the exact-capacity table once per query via per-slot
    ///   single-flight coordination and [`crate::oracle::vortex_scan::fp128_bytes`]
    ///   (zero 2× conversion copy peak), charging [`Self::memory_pool`] and
    ///   coupling the [`MemoryReservation`] inside the returned `Arc`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving or
    /// allocating the fingerprint table exceeds the governing cache ceiling or
    /// memory pool, or [`DataFusionError::Execution`] if cancelled,
    /// lock-poisoned, or `slot` is out of bounds on the uncached path.
    pub(crate) fn entry_fp128_for_decoded(
        &self,
        slot: u32,
        values: &CachedDecodedVarBinView,
    ) -> DataFusionResult<Arc<crate::storage::file_cache::FlatDictFp128Table>> {
        if let Some(retained) = values.retained_flat_dict()
            && retained.is_cached()
        {
            return retained.entry_fp128(&self.pool, self.cancellation.as_ref());
        }
        let slot_idx = slot as usize;
        loop {
            /// Per-slot single-flight coordination outcome for `Fp128` table construction.
            enum FlightRole {
                /// Registry already holds a cached `Fp128` table for `slot`.
                Hit(Arc<crate::storage::file_cache::FlatDictFp128Table>),
                /// Another worker is currently building `slot`; wait on its gate.
                Wait(Arc<crate::storage::SingleFlightGate>),
                /// This caller owns building and caching `slot` and must signal the gate.
                Lead(Arc<crate::storage::SingleFlightGate>),
            }
            let role = {
                let mut guard = self.inner.lock().map_err(|_| {
                    DataFusionError::Execution(
                        "SharedBorrowedDictRegistry lock poisoned".to_owned(),
                    )
                })?;
                if let Some(Some(existing)) = guard.slot_fp128.get(slot_idx) {
                    FlightRole::Hit(Arc::clone(existing))
                } else if slot_idx >= guard.dicts.len() {
                    return Err(DataFusionError::Execution(format!(
                        "shared dictionary slot {slot} out of bounds"
                    )));
                } else if let Some((_, existing_gate)) =
                    guard.in_flight_fp128.iter().find(|(s, _)| *s == slot)
                {
                    FlightRole::Wait(Arc::clone(existing_gate))
                } else {
                    if self
                        .cancellation
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution(
                            "dictionary fp128 computation cancelled".to_owned(),
                        ));
                    }
                    let g = Arc::new(crate::storage::SingleFlightGate::new());
                    guard.in_flight_fp128.push((slot, Arc::clone(&g)));
                    FlightRole::Lead(g)
                }
            };
            match role {
                FlightRole::Hit(fps) => return Ok(fps),
                FlightRole::Wait(gate) => {
                    gate.wait(self.cancellation.as_ref()).map_err(|_| {
                        DataFusionError::Execution(
                            "dictionary fp128 computation cancelled".to_owned(),
                        )
                    })?;
                }
                FlightRole::Lead(gate) => {
                    let _guard = Fp128FlightGateGuard {
                        registry: &self.inner,
                        slot,
                        gate,
                    };
                    let fps = self.build_decoded_fp128_table(values)?;
                    let mut guard = self.inner.lock().map_err(|_| {
                        DataFusionError::Execution(
                            "SharedBorrowedDictRegistry lock poisoned".to_owned(),
                        )
                    })?;
                    if slot_idx >= guard.slot_fp128.len() {
                        return Err(DataFusionError::Execution(format!(
                            "shared dictionary slot {slot} out of bounds"
                        )));
                    }
                    guard.slot_fp128[slot_idx] = Some(Arc::clone(&fps));
                    return Ok(fps);
                }
            }
        }
    }

    /// Returns a cloned snapshot of all currently registered dictionaries.
    ///
    /// Called only on worker dictionary-cache misses (a handful of times per
    /// file, never per row) so workers can resolve borrowed dictionary strings
    /// lock-free during Phase 1.
    pub(crate) fn snapshot(&self) -> Vec<BorrowedDict> {
        self.inner
            .lock()
            .map(|g| g.dicts.iter().map(|(_, v)| v.clone()).collect())
            .unwrap_or_default()
    }

    /// Freezes this registry into a lock-free [`SharedBorrowedDicts`] handle
    /// that retains the single [`MemoryReservation`] across all Phase 2 partitions.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the internal mutex is poisoned.
    pub(crate) fn freeze(self) -> DataFusionResult<Arc<SharedBorrowedDicts>> {
        let mut state = self.inner.into_inner().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        let mixed_compressed =
            state.any_compressed && matches!(state.mode, CompressedDictMode::Mixed);
        #[cfg(any(test, feature = "test-support"))]
        let observed_dicts = std::mem::take(&mut state.observed_dicts);
        let dicts = std::mem::take(&mut state.dicts)
            .into_iter()
            .map(|(_, v)| v)
            .collect();
        let slot_hashes = std::mem::take(&mut state.slot_hashes);
        let slot_fp128 = std::mem::take(&mut state.slot_fp128);
        let reservation = std::mem::replace(
            &mut state.reservation,
            MemoryConsumer::new("VortexAggregateExec[shared_dicts_empty]").register(&self.pool),
        );
        Ok(Arc::new(SharedBorrowedDicts {
            dicts,
            mixed_compressed,
            #[cfg(test)]
            any_compressed: state.any_compressed,
            #[cfg(any(test, feature = "test-support"))]
            observed_dicts,
            _slot_hashes: slot_hashes,
            _slot_fp128: slot_fp128,
            _reservation: reservation,
        }))
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for BorrowedDictRegistryState {
    fn drop(&mut self) {
        record_execution_dict_destroyed(self.observed_dicts);
    }
}

/// Lock-free Phase 2 holder of all zero-copy borrowed string dictionaries,
/// backed by a single [`MemoryReservation`].
pub struct SharedBorrowedDicts {
    /// Frozen borrowed dictionaries indexed by `dict_slot`.
    dicts: Vec<BorrowedDict>,
    /// `true` when ingest mixed compressed `OnPair` dictionaries with another
    /// dictionary or non-compressed strings, requiring reconciliation before merge.
    mixed_compressed: bool,
    /// `true` when at least one compressed `OnPair` dictionary was registered.
    #[cfg(test)]
    any_compressed: bool,
    /// Number of execution-owned dictionaries counted by [`DictLifecycleScope`].
    #[cfg(any(test, feature = "test-support"))]
    observed_dicts: usize,
    /// Retained charged hash buffers for uncached dictionaries, released when
    /// the last consumer drops [`SharedBorrowedDicts`].
    _slot_hashes: Vec<Option<ChargedSlotHashes>>,
    /// Retained charged keyed 128-bit `Fp128` buffers, released when the last
    /// consumer drops [`SharedBorrowedDicts`].
    _slot_fp128: Vec<Option<Arc<crate::storage::file_cache::FlatDictFp128Table>>>,
    /// Retained memory reservation released when `SharedBorrowedDicts` drops.
    _reservation: MemoryReservation,
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for SharedBorrowedDicts {
    fn drop(&mut self) {
        record_execution_dict_destroyed(self.observed_dicts);
    }
}

impl SharedBorrowedDicts {
    /// Returns the slice of borrowed dictionaries indexed by `dict_slot`.
    #[inline]
    pub(crate) fn as_slice(&self) -> &[BorrowedDict] {
        &self.dicts
    }

    /// Returns `true` when Phase 1 mixed compressed `OnPair` dictionaries with
    /// another dictionary or non-compressed strings, requiring reconciliation
    /// before Phase 2.
    #[inline]
    pub(crate) fn has_mixed_compressed(&self) -> bool {
        self.mixed_compressed
    }

    /// Returns `true` when at least one compressed `OnPair` dictionary was registered.
    #[cfg(test)]
    #[inline]
    pub(crate) fn has_any_compressed(&self) -> bool {
        self.any_compressed
    }

    /// Returns the number of registered shared dictionaries.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.dicts.len()
    }

    /// Returns `true` when zero shared dictionaries are registered.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.dicts.is_empty()
    }

    /// Returns pointer identities of every registered shared dictionary table.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn dict_identities(&self) -> Vec<usize> {
        self.dicts.iter().map(BorrowedDict::identity_addr).collect()
    }
}
