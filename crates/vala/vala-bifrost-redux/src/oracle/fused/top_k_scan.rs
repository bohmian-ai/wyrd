//! General 2-phase late-materialization Top-K scan operator ([`VortexTopKScanExec`])
//! and Option-A per-part / per-granule ZoneWalk pruning for `oracle/fused/`.
//!
//! Replaces `[GlobalLimitExec(skip, fetch)] -> [ProjectionExec] -> [SortPreservingMergeExec(fetch = Some(K))] -> SortExec(fetch = Some(K))`
//! over optional `CoalescePartitionsExec` over `DataSourceExec(VortexSource)`
//! when `skip + fetch <= MAX_TOP_K_SCAN_FETCH` and all sort expressions are simple
//! comparable [`Column`] references:
//!
//! 1. **Phase 1 (narrow `[sort_cols..., #row_idx]` scan with Option-A per-part bounds):**
//!    Work-steals across `W = target_partitions` workers over the original
//!    `FileScanConfig` morsels (preserving `vortex_predicate` and
//!    `VortexAccessPlan`), maintaining a bounded per-worker max-heap
//!    (`<= skip + fetch`) tracked against DataFusion's `MemoryPool`.
//!    - Because Bifrost emits independently sorted immutable Vortex parts
//!      (Option A) whose leading-key ranges may overlap across parts,
//!      ZoneWalk and granule pruning use each part's own [`PartSortEvidence`]
//!      and [`PreparedFileIndex`] exact bounds and NEVER assume globally
//!      disjoint parts.
//!    - A granule or remaining suffix is pruned ONLY when its exact best
//!      possible leading-key value is strictly worse (`Ordering::Greater`)
//!      than the full heap's worst entry, preserving secondary sort ties,
//!      null order, floating-point `NaN` semantics, and dictionary row
//!      occurrences.
//!    - Inexact (`exact == false`) or missing/stale sort metadata declines
//!      ZoneWalk cleanly to an ordinary unpruned scan.
//!    - `LIMIT 0` short-circuits immediately with zero rows gathered.
//! 2. **Phase 2 (late materialization of `<= fetch` winning rows after `OFFSET`):**
//!    Slices the sorted `[0..skip + fetch]` winners to `[skip..]` (at most
//!    `fetch` rows), drops all non-winning file handles, groups winning
//!    `(file_idx, row_idx)` pairs by unique physical file, sorts `row_idx`
//!    strictly ascending, reuses Phase 1's retained per-winning-file
//!    `Arc<VortexFile>` handle (for footer pre-admission with zero redundant
//!    footer reads), attaches
//!    `VortexAccessPlan::default().with_selection(Selection::IncludeByIndex(...))`,
//!    executes one coalesced gather scan per winning file without redundant
//!    batch concatenation, releases all Phase-1 file handles immediately when
//!    Phase 2 finishes, and emits the single winning batch directly when already
//!    in exact rank order or interleaves into exact Top-K output order. When
//!    `work_diagnostics_enabled()` is `true`, records the exact number of
//!    gathered payload rows under [`TOPK_PAYLOAD_ROWS_GATHERED_METRIC`].

use std::any::Any;
use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BinaryHeap, HashMap};
use std::fmt::{Debug, Display, Formatter};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use arrow::array::{
    Array, ArrayRef, BinaryBuilder, BinaryViewBuilder, BooleanBuilder, Date32Builder,
    Date64Builder, Float32Builder, Float64Builder, Int8Builder, Int16Builder, Int32Builder,
    Int64Builder, LargeBinaryBuilder, LargeStringBuilder, StringBuilder, StringViewBuilder,
    TimestampMicrosecondBuilder, TimestampMillisecondBuilder, TimestampNanosecondBuilder,
    TimestampSecondBuilder, UInt8Builder, UInt16Builder, UInt32Builder, UInt64Builder,
};
#[cfg(test)]
use arrow::compute::concat_batches;
use arrow::compute::{SortOptions, interleave_record_batch};
use arrow::datatypes::{DataType, SchemaRef, TimeUnit};
use arrow::record_batch::RecordBatch;
use datafusion::common::ScalarValue;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::config::ConfigOptions;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::{FileOpener, FileScanConfig, FileSource};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::cache::cache_manager::FileMetadata;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::logical_expr::Operator;
use datafusion::physical_expr::expressions::{
    BinaryExpr, Column, DynamicFilterPhysicalExpr, IsNullExpr, Literal,
};
use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
use datafusion::physical_expr::{
    EquivalenceProperties, LexOrdering, PhysicalExpr, PhysicalSortExpr,
};
use datafusion::physical_plan::metrics::{
    Count, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet,
};
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    execution_plan::{Boundedness, EmissionType},
};
use futures_util::StreamExt as _;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::{Slice, VarBinViewArray};
use vortex::array::validity::Validity;
use vortex::array::{
    ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _, VortexSessionExecute as _,
};
use vortex::buffer::Buffer;
use vortex::encodings::fastlanes::{
    BitPackedArrayExt as _, FL_CHUNK_SIZE, FastLanesChunkUnpack, FoRArraySlotsExt as _,
    PreparedPrimitive, PrimitiveTileScratch, TileValidity,
};
use vortex::mask::Mask;
use vortex::scan::selection::Selection;
use vortex::scan::strict_sorted_buffer::StrictSortedBuffer;
use vortex::session::VortexSession;
use vortex_datafusion::{CachedVortexMetadata, VortexAccessPlan, VortexSource};

use super::memory::{
    CancelOnDropGuard, FusedReservation, RetainedBatchStream, abort_and_drain_join_set,
};
use super::work_diagnostics_enabled;
use crate::oracle::profile::{
    BYTES_READ_METRIC, DECODE_NS_METRIC, FILES_OPENED_METRIC, GENERIC_DECODE_SPANS_METRIC,
    SCAN_SCHEDULE_NS_METRIC, SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC,
};
use crate::oracle::vortex_engine::dict_eval::COMPACT_NULL_ID;
use crate::oracle::vortex_engine::morsel::{MorselScheduler, file_scanned_bytes};
use crate::oracle::vortex_engine::vector::{
    DecodedSegment, DictCodes, DictValuesCache, VortexColumn, peel_scan_batch, read_arrow_bytes,
    read_f64_col_row, read_i64_col_row, read_u64_col_row, resolve_u64_segment,
};
use crate::storage::file_cache::{
    ChargedEntry, FlatDict, GranuleStats, PreparedFileIndex, RetainedFlatDict, StatScalar,
    UncachedFlatDictReservation,
};
use crate::storage::{CachedDecodedVarBinView, DecodedOnPairCache};

/// Maximum `skip + fetch` eligible for 2-phase late-materialization [`VortexTopKScanExec`].
pub(crate) const MAX_TOP_K_SCAN_FETCH: usize = 10_000;

/// Pinned DataFusion `MetricValue::Count` name for exact payload rows gathered
/// in Phase 2 (`Selection::IncludeByIndex`) when work diagnostics are enabled.
pub(crate) const TOPK_PAYLOAD_ROWS_GATHERED_METRIC: &str = "topk_payload_rows_gathered";

/// DataFusion `MetricValue::Count` name for the exact `Selection::IncludeByIndex`
/// selected-row count inspected at the Phase 2 Vortex `FileOpener::open`
/// boundary when work diagnostics are enabled.
const TOPK_PHASE2_SELECTED_ROWS_METRIC: &str = "topk_phase2_selected_rows";

/// DataFusion `MetricValue::Count` name for Phase 1 granules pruned by Option-A
/// ZoneWalk when work diagnostics are enabled.
const TOPK_GRANULES_PRUNED_METRIC: &str = "topk_granules_pruned";

/// DataFusion `MetricValue::Count` name for Phase 1 granules/morsels claimed
/// by workers when work diagnostics are enabled.
const TOPK_GRANULES_CLAIMED_METRIC: &str = "topk_granules_claimed";

/// Column name used for the synthetic `row_index()` column in Phase 1 scans.
const ROW_INDEX_COL_NAME: &str = "__vortex_top_k_row_idx";

/// Row interval between cooperative cancellation checks inside CPU loops.
const CANCEL_POLL_ROW_MASK: usize = 0x3ff;

/// Checks `cancel` and returns a cancellation execution error if triggered.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `cancel` is cancelled.
#[inline]
pub(super) fn check_cancelled(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    Ok(())
}

/// Estimates the auxiliary heap bytes materialized by
/// [`PreparedPrimitive::try_new`] (descriptor struct, conjoined validity
/// bitmasks, per-chunk block metadata, and any materialized RLE child buffers)
/// given a [`Validity`] ancestor.
pub(super) fn prepared_primitive_aux_bytes<T: FastLanesChunkUnpack>(
    array: &VortexArrayRef,
    ancestor: &Validity,
) -> usize {
    let ancestor_nullable = !matches!(ancestor, Validity::NonNullable | Validity::AllValid);
    prepared_primitive_aux_bytes_inner::<T>(array, ancestor_nullable)
}

/// Estimates the auxiliary heap bytes materialized by
/// [`PreparedPrimitive::try_new`] given an outer [`Mask`].
fn prepared_primitive_aux_bytes_from_mask<T: FastLanesChunkUnpack>(
    array: &VortexArrayRef,
    validity: &Mask,
) -> usize {
    let ancestor_nullable = !matches!(validity, Mask::AllTrue(_));
    prepared_primitive_aux_bytes_inner::<T>(array, ancestor_nullable)
}

/// Shared implementation estimating auxiliary heap bytes allocated by
/// [`PreparedPrimitive::try_new`], including validity masks, per-chunk offsets,
/// `BitPacked` transient block offsets and materialized patch buffers, and RLE
/// child buffers.
fn prepared_primitive_aux_bytes_inner<T: FastLanesChunkUnpack>(
    array: &VortexArrayRef,
    ancestor_nullable: bool,
) -> usize {
    let len = array.len();
    let mask_bytes = len.div_ceil(8);
    let mut bytes = size_of::<PreparedPrimitive<T>>();
    if ancestor_nullable {
        bytes = bytes.saturating_add(mask_bytes);
    }
    if array.dtype().is_nullable() {
        bytes = bytes.saturating_add(mask_bytes);
    }
    let num_chunks = len.div_ceil(FL_CHUNK_SIZE);
    let chunk_meta_bytes = num_chunks
        .saturating_add(1)
        .saturating_mul(size_of::<u64>());
    bytes = bytes.saturating_add(chunk_meta_bytes);
    let mut inner = array.clone();
    loop {
        if let Some(sliced) = inner.as_opt::<Slice>() {
            inner = sliced.child().clone();
        } else if let Some(for_arr) = inner.as_opt::<vortex::encodings::fastlanes::FoR>() {
            inner = for_arr.encoded().clone();
        } else {
            break;
        }
    }
    if let Some(bp) = inner.as_opt::<vortex::encodings::fastlanes::BitPacked>() {
        // Account for transient decoded block offsets + widened u64 offsets +
        // per-block bit widths inside `PreparedBitWidths::try_new`, plus
        // materialized patch indices (`u64`) and values (`T`).
        let bp_blocks = inner.len().div_ceil(FL_CHUNK_SIZE);
        let bp_meta_bytes = bp_blocks.saturating_mul(size_of::<u64>().saturating_mul(2) + 1);
        bytes = bytes.saturating_add(bp_meta_bytes);
        if let Some(patches) = bp.patches() {
            let patch_bytes = patches
                .num_patches()
                .saturating_mul(size_of::<u64>().saturating_add(size_of::<T>()));
            bytes = bytes.saturating_add(patch_bytes);
        }
    }
    if inner
        .as_opt::<vortex::encodings::fastlanes::RLE>()
        .is_some()
    {
        let rle_child_bytes = inner
            .len()
            .saturating_mul(size_of::<T>().saturating_add(size_of::<u16>()))
            .saturating_add(
                inner
                    .len()
                    .div_ceil(FL_CHUNK_SIZE)
                    .saturating_add(1)
                    .saturating_mul(size_of::<u64>()),
            );
        bytes = bytes.saturating_add(rle_child_bytes);
    }
    bytes
}

/// RAII cleanup guard removing an in-flight entry and signaling waiters on drop.
struct ProbeFlightGuard<'a> {
    /// Owning cache mutex.
    cache: &'a Mutex<ProbeDictCacheState>,
    /// Dictionary source key being decoded.
    key: VortexArrayRef,
    /// Gate to signal on drop.
    gate: Arc<crate::storage::SingleFlightGate>,
}

/// Removes the in-flight entry from [`SharedProbeDictCache`] and wakes all
/// waiting peer workers on scope exit (both success and error paths).
impl Drop for ProbeFlightGuard<'_> {
    /// Cleans up the in-flight gate registration and signals waiting workers.
    fn drop(&mut self) {
        {
            let mut guard = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.in_flight.retain(|(src, g)| {
                !(VortexArrayRef::ptr_eq(src, &self.key) && Arc::ptr_eq(g, &self.gate))
            });
        }
        self.gate.complete();
    }
}

/// Precomputed O(1) integer-code classification bounds for a byte-sorted,
/// non-null string/binary dictionary against the current full-heap bound.
#[derive(Clone, Copy, Debug)]
enum OrderedCodeCutoff {
    /// Every non-null dictionary code is strictly worse than the bound (`Ordering::Greater`).
    RejectAll,
    /// Every non-null dictionary code is strictly better than the bound (`Ordering::Less`).
    AcceptAll,
    /// ASC ordering against a byte bound: codes `< first_eq` are strictly
    /// better, `first_eq..first_gt` tie, and `>= first_gt` are strictly worse.
    Asc {
        /// First dictionary code whose value is `>= bound`.
        first_eq: usize,
        /// First dictionary code whose value is `> bound`.
        first_gt: usize,
    },
    /// DESC ordering against a byte bound: codes `< first_ge` are strictly
    /// worse, `first_ge..first_gt` tie, and `>= first_gt` are strictly better.
    Desc {
        /// First dictionary code whose value is `>= bound`.
        first_ge: usize,
        /// First dictionary code whose value is `> bound`.
        first_gt: usize,
    },
}

impl OrderedCodeCutoff {
    /// Classifies dictionary `code` against the current heap primary bound in O(1).
    #[inline]
    const fn classify(self, code: usize) -> Ordering {
        match self {
            Self::RejectAll => Ordering::Greater,
            Self::AcceptAll => Ordering::Less,
            Self::Asc { first_eq, first_gt } => {
                if code >= first_gt {
                    Ordering::Greater
                } else if code < first_eq {
                    Ordering::Less
                } else {
                    Ordering::Equal
                }
            }
            Self::Desc { first_ge, first_gt } => {
                if code < first_ge {
                    Ordering::Greater
                } else if code >= first_gt {
                    Ordering::Less
                } else {
                    Ordering::Equal
                }
            }
        }
    }
}

/// Fixed power-of-two capacity for the process-wide immutable dictionary
/// byte-sortedness metadata table. Allocated once at initialization with zero
/// dynamic table growth on insert; each slot holds only a lightweight owner key
/// (`[u8; 32]` digest or `Weak` owner handle) and a shared single-flight
/// `OnceLock<bool>` — zero dictionary payload memory is retained.
const IMMUTABLE_SORTEDNESS_CACHE_CAPACITY: usize = 4096;

/// Process-wide test counter of actual adjacent-entry dictionary sortedness
/// proofs executed across all queries and segments.
#[cfg(test)]
static SORTEDNESS_PROOF_RUNS: AtomicUsize = AtomicUsize::new(0);

/// Returns the cumulative count of adjacent-entry dictionary sortedness proofs
/// executed in this process (used by work-budget tests to verify warm repeats
/// and secondary string keys execute zero additional proofs).
#[cfg(test)]
fn global_sortedness_proof_runs() -> usize {
    SORTEDNESS_PROOF_RUNS.load(AtomicOrdering::Relaxed)
}

/// Lookup key for [`ImmutableDictSortednessCache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SortednessLookupKey {
    /// Tenant-qualified 32-byte BLAKE3 digest from [`DecodedOnPairCache`].
    CacheDigest([u8; 32]),
    /// Address of a live [`ChargedEntry<FlatDict>`], validated against ABA
    /// reuse via [`SortednessOwnerGuard::CachedFlatDict`].
    CachedFlatDictPtr(usize),
    /// Address of a live [`UncachedFlatDictReservation`], validated against
    /// ABA reuse via [`SortednessOwnerGuard::UncachedFlatDict`].
    UncachedFlatDictPtr(usize),
    /// Address of a live [`CachedDecodedVarBinView`], validated against ABA
    /// reuse via [`SortednessOwnerGuard::DecodedVarBinView`].
    DecodedVarBinViewPtr(usize),
}

impl SortednessLookupKey {
    /// Returns the fixed-table slot index in `0..IMMUTABLE_SORTEDNESS_CACHE_CAPACITY`.
    #[inline]
    fn slot_index(self) -> usize {
        let mut hasher = DefaultHasher::new();
        self.hash(&mut hasher);
        usize::try_from(hasher.finish()).unwrap_or(0) & (IMMUTABLE_SORTEDNESS_CACHE_CAPACITY - 1)
    }
}

/// Weak liveness guard paired with a cached sortedness proof so pointer-keyed
/// entries never suffer ABA aliasing and never pin dictionary payload memory.
enum SortednessOwnerGuard {
    /// Content/origin digest — self-authenticating without a weak handle.
    Digest,
    /// Weak handle to the cached [`FlatDict`] owner.
    CachedFlatDict(Weak<ChargedEntry<FlatDict>>),
    /// Weak handle to the uncached [`FlatDict`] reservation owner.
    UncachedFlatDict(Weak<UncachedFlatDictReservation>),
    /// Weak handle to the shared [`CachedDecodedVarBinView`] owner.
    DecodedVarBinView(Weak<CachedDecodedVarBinView>),
}

impl SortednessOwnerGuard {
    /// Returns `true` while the guarded immutable owner is still alive.
    #[inline]
    fn is_alive(&self) -> bool {
        match self {
            Self::Digest => true,
            Self::CachedFlatDict(w) => w.strong_count() > 0,
            Self::UncachedFlatDict(w) => w.strong_count() > 0,
            Self::DecodedVarBinView(w) => w.strong_count() > 0,
        }
    }
}

/// Lightweight immutable dictionary owner handle carried by [`RetiringProbeDict`]
/// without taking an additional strong reference to dictionary payload bytes.
enum SortednessOwnerHandle {
    /// Tenant-qualified 32-byte BLAKE3 digest from [`DecodedOnPairCache`].
    CacheDigest([u8; 32]),
    /// Weak handle and address of a [`ChargedEntry<FlatDict>`] kept alive by
    /// [`RetiringProbeDict::values`].
    CachedFlatDict {
        /// Stable address of the `ChargedEntry<FlatDict>` allocation.
        ptr: usize,
        /// Weak liveness token preventing ABA aliasing.
        weak: Weak<ChargedEntry<FlatDict>>,
    },
    /// Weak handle and address of an [`UncachedFlatDictReservation`] kept alive
    /// by [`RetiringProbeDict::values`].
    UncachedFlatDict {
        /// Stable address of the `UncachedFlatDictReservation` allocation.
        ptr: usize,
        /// Weak liveness token preventing ABA aliasing.
        weak: Weak<UncachedFlatDictReservation>,
    },
    /// Weak handle and address of a shared [`CachedDecodedVarBinView`] kept
    /// alive by [`RetiringProbeDict::values`].
    DecodedVarBinView {
        /// Stable address of the `CachedDecodedVarBinView` allocation.
        ptr: usize,
        /// Weak liveness token preventing ABA aliasing.
        weak: Weak<CachedDecodedVarBinView>,
    },
}

impl SortednessOwnerHandle {
    /// Returns the lookup key for this owner handle.
    #[inline]
    const fn lookup_key(&self) -> SortednessLookupKey {
        match self {
            Self::CacheDigest(digest) => SortednessLookupKey::CacheDigest(*digest),
            Self::CachedFlatDict { ptr, .. } => SortednessLookupKey::CachedFlatDictPtr(*ptr),
            Self::UncachedFlatDict { ptr, .. } => SortednessLookupKey::UncachedFlatDictPtr(*ptr),
            Self::DecodedVarBinView { ptr, .. } => SortednessLookupKey::DecodedVarBinViewPtr(*ptr),
        }
    }

    /// Clones a [`SortednessOwnerGuard`] for storage in a cache slot.
    fn to_guard(&self) -> SortednessOwnerGuard {
        match self {
            Self::CacheDigest(_) => SortednessOwnerGuard::Digest,
            Self::CachedFlatDict { weak, .. } => SortednessOwnerGuard::CachedFlatDict(weak.clone()),
            Self::UncachedFlatDict { weak, .. } => {
                SortednessOwnerGuard::UncachedFlatDict(weak.clone())
            }
            Self::DecodedVarBinView { weak, .. } => {
                SortednessOwnerGuard::DecodedVarBinView(weak.clone())
            }
        }
    }

    /// Returns `true` when `guard` refers to the exact same live owner as `self`.
    fn matches_guard(&self, guard: &SortednessOwnerGuard) -> bool {
        match (self, guard) {
            (Self::CacheDigest(_), SortednessOwnerGuard::Digest) => true,
            (Self::CachedFlatDict { weak, .. }, SortednessOwnerGuard::CachedFlatDict(slot_w)) => {
                weak.upgrade()
                    .zip(slot_w.upgrade())
                    .is_some_and(|(a, b)| Arc::ptr_eq(&a, &b))
            }
            (
                Self::UncachedFlatDict { weak, .. },
                SortednessOwnerGuard::UncachedFlatDict(slot_w),
            ) => weak
                .upgrade()
                .zip(slot_w.upgrade())
                .is_some_and(|(a, b)| Arc::ptr_eq(&a, &b)),
            (
                Self::DecodedVarBinView { weak, .. },
                SortednessOwnerGuard::DecodedVarBinView(slot_w),
            ) => weak
                .upgrade()
                .zip(slot_w.upgrade())
                .is_some_and(|(a, b)| Arc::ptr_eq(&a, &b)),
            _ => false,
        }
    }
}

/// Fixed-table slot pairing an immutable dictionary owner guard with a
/// single-flight [`OnceLock<bool>`] sortedness proof cell.
struct SortednessSlot {
    /// Lookup key stored in this slot.
    key: SortednessLookupKey,
    /// Liveness guard verifying pointer-keyed entries still point to the same
    /// immutable dictionary owner.
    guard: SortednessOwnerGuard,
    /// Single-flight proof cell shared by concurrent cold workers and later
    /// warm executions so the adjacent-entry scan runs at most once per owner.
    proof: Arc<OnceLock<bool>>,
}

/// Fixed-capacity pre-sized open-addressed metadata cache mapping immutable
/// dictionary owners to their single-flight [`OnceLock<bool>`] byte-sortedness
/// proof cell.
///
/// Survives both `retire_span()` across segments and repeated warm queries
/// without pinning dictionary payload bytes or performing dynamic table growth.
/// Collisions probe linearly so live and in-flight proof cells are never
/// overwritten by a colliding key.
struct ImmutableDictSortednessCache {
    /// Pre-sized open-addressed slot table (never resized after initialization;
    /// once a slot becomes `Some`, it is only overwritten in-place so `None`
    /// remains a sound end-of-probe sentinel).
    slots: Mutex<Box<[Option<SortednessSlot>]>>,
}

impl ImmutableDictSortednessCache {
    /// Creates the pre-sized fixed-capacity immutable sortedness metadata table.
    fn new() -> Self {
        let mut slots = Vec::with_capacity(IMMUTABLE_SORTEDNESS_CACHE_CAPACITY);
        slots.resize_with(IMMUTABLE_SORTEDNESS_CACHE_CAPACITY, || None);
        Self {
            slots: Mutex::new(slots.into_boxed_slice()),
        }
    }

    /// Returns the shared single-flight [`OnceLock<bool>`] proof cell for
    /// immutable `owner` using open-addressed linear probing in the pre-sized
    /// slot table.
    ///
    /// Probes for an existing live matching key first; otherwise reuses the
    /// first empty or expired-`Weak` slot, or (only if the probe sequence is
    /// completely full) evicts a completed (`proof.get().is_some()`) slot.
    /// Never overwrites an in-flight (`proof.get().is_none()`) slot.
    fn get_or_create_cell(&self, owner: &SortednessOwnerHandle) -> Arc<OnceLock<bool>> {
        let key = owner.lookup_key();
        let base = key.slot_index();
        let mask = IMMUTABLE_SORTEDNESS_CACHE_CAPACITY - 1;
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut first_reusable: Option<usize> = None;
        let mut first_completed: Option<usize> = None;
        for step in 0..IMMUTABLE_SORTEDNESS_CACHE_CAPACITY {
            let idx = (base + step) & mask;
            match &slots[idx] {
                Some(slot) if slot.key == key && owner.matches_guard(&slot.guard) => {
                    return Arc::clone(&slot.proof);
                }
                Some(slot) if !slot.guard.is_alive() => {
                    first_reusable.get_or_insert(idx);
                }
                Some(slot) => {
                    if slot.proof.get().is_some() {
                        first_completed.get_or_insert(idx);
                    }
                }
                None => {
                    first_reusable.get_or_insert(idx);
                    break;
                }
            }
        }
        let proof = Arc::new(OnceLock::new());
        if let Some(target) = first_reusable.or(first_completed) {
            slots[target] = Some(SortednessSlot {
                key,
                guard: owner.to_guard(),
                proof: Arc::clone(&proof),
            });
        }
        proof
    }
}

/// Returns the process-wide pre-sized immutable dictionary sortedness cache.
fn immutable_sortedness_cache() -> &'static ImmutableDictSortednessCache {
    static CACHE: OnceLock<ImmutableDictSortednessCache> = OnceLock::new();
    CACHE.get_or_init(ImmutableDictSortednessCache::new)
}

/// Decoded string dictionary entry whose backing memory and [`MemoryReservation`]
/// retire automatically when the last active span consumer drops its [`Arc`].
pub(super) struct RetiringProbeDict {
    /// Decoded `VarBinView` dictionary values.
    values: Arc<CachedDecodedVarBinView>,
    /// Pre-executed validity mask for dictionary entries.
    validity: Mask,
    /// Optional immutable owner key used to share sortedness proofs across
    /// spans and warm queries without pinning dictionary payload bytes.
    sortedness_owner: Option<SortednessOwnerHandle>,
    /// Lazily populated single-flight byte-sortedness proof for primary string
    /// Top-K cutoffs. Never computed eagerly during dictionary decode so
    /// secondary string keys and non-primary probes pay zero sortedness work.
    is_non_null_byte_sorted: OnceLock<bool>,
    /// Count of `bytes_opt` dictionary byte reads performed on this handle
    /// (used by work-budget tests to prove rejected rows perform zero byte reads).
    #[cfg(test)]
    bytes_opt_calls: AtomicUsize,
    /// Dedicated reservation released immediately when this entry is dropped.
    _reservation: MemoryReservation,
}

impl RetiringProbeDict {
    /// Returns the borrowed byte slice at dictionary code `idx`, or `None` for `NULL`.
    #[inline]
    fn bytes_opt(&self, idx: usize) -> Option<&[u8]> {
        #[cfg(test)]
        {
            self.bytes_opt_calls.fetch_add(1, AtomicOrdering::Relaxed);
        }
        if !self.validity.value(idx) {
            return None;
        }
        Some(self.values.bytes_at(idx))
    }

    /// Returns the cumulative number of [`Self::bytes_opt`] calls on this handle.
    #[cfg(test)]
    #[inline]
    fn bytes_opt_calls(&self) -> usize {
        self.bytes_opt_calls.load(AtomicOrdering::Relaxed)
    }

    /// Binary search returning the first index in `0..self.validity.len()` for
    /// which `pred(bytes)` is `false`, assuming non-null byte-sorted entries.
    fn partition_point_bytes(&self, pred: impl Fn(&[u8]) -> bool) -> usize {
        let mut lo = 0_usize;
        let mut hi = self.validity.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if pred(self.values.bytes_at(mid)) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Computes an O(1) integer-code [`OrderedCodeCutoff`] against `worst` for
    /// a dictionary proven `self.is_non_null_byte_sorted`.
    fn ordered_code_cutoff(&self, worst: &SortVal, opts: SortOptions) -> OrderedCodeCutoff {
        match worst {
            SortVal::Null => {
                if opts.nulls_first {
                    OrderedCodeCutoff::RejectAll
                } else {
                    OrderedCodeCutoff::AcceptAll
                }
            }
            SortVal::Bytes(bound) => {
                let first_ge = self.partition_point_bytes(|b| b < bound.as_slice());
                let first_gt = self.partition_point_bytes(|b| b <= bound.as_slice());
                if opts.descending {
                    OrderedCodeCutoff::Desc { first_ge, first_gt }
                } else {
                    OrderedCodeCutoff::Asc {
                        first_eq: first_ge,
                        first_gt,
                    }
                }
            }
            _ => OrderedCodeCutoff::AcceptAll,
        }
    }
}

/// Interior state of [`SharedProbeDictCache`].
struct ProbeDictCacheState {
    /// Weakly held active decoded dictionaries keyed by source array pointer.
    active: Vec<(VortexArrayRef, Weak<RetiringProbeDict>)>,
    /// Single-flight gates for dictionaries currently being decoded.
    in_flight: Vec<(VortexArrayRef, Arc<crate::storage::SingleFlightGate>)>,
}

/// Query-scoped, span-retiring shared dictionary probe cache.
///
/// Shares decoded string dictionary preparation across concurrent workers via
/// single-flight deduplication while holding only [`Weak`] references so every
/// decoded dictionary (and its [`MemoryReservation`]) retires automatically
/// once its last active span/morsel consumer finishes.
pub(super) struct SharedProbeDictCache {
    /// Task memory pool charging uncached dictionary decodes and validity masks.
    pool: Arc<dyn MemoryPool>,
    /// Optional node-wide decoded `OnPair` cache.
    onpair_cache: Option<Arc<DecodedOnPairCache>>,
    /// Optional query/worker cancellation token polled during single-flight waits.
    cancellation: Option<CancellationToken>,
    /// Weak active-entry table and single-flight gates.
    inner: Mutex<ProbeDictCacheState>,
}

impl SharedProbeDictCache {
    /// Creates a new query-scoped span-retiring dictionary probe cache.
    pub(super) fn new(
        pool: &Arc<dyn MemoryPool>,
        onpair_cache: Option<Arc<DecodedOnPairCache>>,
        cancellation: Option<CancellationToken>,
    ) -> Self {
        Self {
            pool: Arc::clone(pool),
            onpair_cache,
            cancellation,
            inner: Mutex::new(ProbeDictCacheState {
                active: Vec::new(),
                in_flight: Vec::new(),
            }),
        }
    }

    /// Returns a live [`Arc<RetiringProbeDict>`] for `source_values`, decoding
    /// once under single-flight coordination and pre-admitting memory against
    /// [`Self::pool`] before allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, Vortex decoding failure,
    /// lock poisoning, or memory-pool exhaustion.
    pub(super) fn get_or_decode_str(
        &self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Arc<RetiringProbeDict>> {
        /// Single-flight coordination outcome.
        enum Role {
            /// Reused live decoded dictionary from another active consumer.
            Hit(Arc<RetiringProbeDict>),
            /// Peer worker is decoding this dictionary; wait on its gate.
            Wait(Arc<crate::storage::SingleFlightGate>),
            /// Caller owns decoding and publishing this dictionary.
            Lead(Arc<crate::storage::SingleFlightGate>),
        }

        loop {
            let role = {
                let mut guard = self.inner.lock().map_err(|_| {
                    DataFusionError::Execution("SharedProbeDictCache lock poisoned".to_owned())
                })?;
                guard.active.retain(|(_, w)| w.strong_count() > 0);
                if let Some(existing) = guard.active.iter().find_map(|(src, w)| {
                    VortexArrayRef::ptr_eq(src, source_values)
                        .then(|| w.upgrade())
                        .flatten()
                }) {
                    Role::Hit(existing)
                } else if let Some((_, gate)) = guard
                    .in_flight
                    .iter()
                    .find(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
                {
                    Role::Wait(Arc::clone(gate))
                } else {
                    check_cancelled(self.cancellation.as_ref())?;
                    let gate = Arc::new(crate::storage::SingleFlightGate::new());
                    guard
                        .in_flight
                        .push((source_values.clone(), Arc::clone(&gate)));
                    Role::Lead(gate)
                }
            };

            match role {
                Role::Hit(entry) => return Ok(entry),
                Role::Wait(gate) => gate
                    .wait(self.cancellation.as_ref())
                    .map_err(|_| DataFusionError::Execution("query cancelled".to_owned()))?,
                Role::Lead(gate) => {
                    let _guard = ProbeFlightGuard {
                        cache: &self.inner,
                        key: source_values.clone(),
                        gate,
                    };
                    let reservation =
                        MemoryConsumer::new("VortexProbeDict[span_retiring]").register(&self.pool);
                    let validity_est = if source_values.dtype().is_nullable() {
                        source_values.len().div_ceil(8)
                    } else {
                        0
                    };
                    let retained_opt =
                        crate::storage::file_cache::extract_retained_flat_dict(source_values);
                    let (values, sortedness_owner) = if let Some(retained) = retained_opt {
                        reservation.try_grow(validity_est)?;
                        let owner = match &retained {
                            RetainedFlatDict::Cached(entry) => {
                                Some(SortednessOwnerHandle::CachedFlatDict {
                                    ptr: Arc::as_ptr(entry) as usize,
                                    weak: Arc::downgrade(entry),
                                })
                            }
                            RetainedFlatDict::Uncached(entry) => {
                                Some(SortednessOwnerHandle::UncachedFlatDict {
                                    ptr: Arc::as_ptr(entry) as usize,
                                    weak: Arc::downgrade(entry),
                                })
                            }
                            RetainedFlatDict::CachedNullable(_)
                            | RetainedFlatDict::UncachedNullable(_) => None,
                        };
                        (
                            Arc::new(CachedDecodedVarBinView::from_retained_flat_dict(retained)),
                            owner,
                        )
                    } else {
                        // Pre-admit conservative decoded upper bound BEFORE invoking
                        // cache fallback or Vortex decoding (16 B/entry views +
                        // up to 8x FSST/string expansion + validity mask), then
                        // reconcile to exact retained bytes below.
                        let est_bytes = source_values
                            .len()
                            .saturating_mul(16)
                            .saturating_add(
                                usize::try_from(source_values.nbytes())
                                    .unwrap_or(usize::MAX)
                                    .saturating_mul(8),
                            )
                            .saturating_add(validity_est);
                        reservation.try_grow(est_bytes)?;
                        let decoded_view = if let Some(cache) = &self.onpair_cache {
                            cache.get_or_decode_varbinview_with_context(
                                source_values,
                                ctx,
                                None,
                                self.cancellation.as_ref(),
                            )?
                        } else {
                            let decoded = source_values
                                .clone()
                                .execute::<VarBinViewArray>(ctx)
                                .map_err(|e| DataFusionError::External(Box::new(e)))?;
                            Arc::new(CachedDecodedVarBinView::new_uncached(decoded))
                        };
                        let owner = match decoded_view.retained_flat_dict() {
                            Some(RetainedFlatDict::Cached(entry)) => {
                                Some(SortednessOwnerHandle::CachedFlatDict {
                                    ptr: Arc::as_ptr(entry) as usize,
                                    weak: Arc::downgrade(entry),
                                })
                            }
                            Some(RetainedFlatDict::Uncached(entry)) => {
                                Some(SortednessOwnerHandle::UncachedFlatDict {
                                    ptr: Arc::as_ptr(entry) as usize,
                                    weak: Arc::downgrade(entry),
                                })
                            }
                            Some(
                                RetainedFlatDict::CachedNullable(_)
                                | RetainedFlatDict::UncachedNullable(_),
                            ) => None,
                            None => {
                                if let Some(digest) = decoded_view.cache_key_digest() {
                                    Some(SortednessOwnerHandle::CacheDigest(digest))
                                } else if decoded_view.is_cache_charged() {
                                    Some(SortednessOwnerHandle::DecodedVarBinView {
                                        ptr: Arc::as_ptr(&decoded_view) as usize,
                                        weak: Arc::downgrade(&decoded_view),
                                    })
                                } else {
                                    None
                                }
                            }
                        };
                        (decoded_view, owner)
                    };

                    let validity = values.validity_mask(ctx)?;
                    let validity_bytes = match validity {
                        Mask::Values(_) => validity.len().div_ceil(8),
                        Mask::AllTrue(_) | Mask::AllFalse(_) => 0,
                    };
                    let exact_bytes = if values.is_cache_charged() {
                        validity_bytes
                    } else {
                        values.retained_bytes().saturating_add(validity_bytes)
                    };
                    reservation.try_resize(exact_bytes)?;

                    let entry = Arc::new(RetiringProbeDict {
                        values,
                        validity,
                        sortedness_owner,
                        is_non_null_byte_sorted: OnceLock::new(),
                        #[cfg(test)]
                        bytes_opt_calls: AtomicUsize::new(0),
                        _reservation: reservation,
                    });
                    {
                        let mut guard = self.inner.lock().map_err(|_| {
                            DataFusionError::Execution(
                                "SharedProbeDictCache lock poisoned".to_owned(),
                            )
                        })?;
                        guard.active.retain(|(_, w)| w.strong_count() > 0);
                        guard
                            .active
                            .push((source_values.clone(), Arc::downgrade(&entry)));
                    }
                    return Ok(entry);
                }
            }
        }
    }
}

/// Per-worker span-scoped dictionary probe resolver.
///
/// Holds strong [`Arc<RetiringProbeDict>`] references and pre-admitted
/// primitive dictionaries ONLY for the currently active segment/span. Calling
/// [`Self::retire_span`] at the end of a span drops those span-scoped handles
/// immediately so unused decoded dictionaries and primitive caches are
/// released rather than pinned for the entire query. The optional worker-local
/// [`DictThresholdVerdictCache`] retains its active source array reference and
/// admitted per-code buffer across segments for O(1) reuse and releases them
/// when this resolver is dropped.
pub(super) struct SpanProbeDictResolver {
    /// Query-scoped weak dictionary cache shared across workers.
    shared: Arc<SharedProbeDictCache>,
    /// Strong handles to string dictionaries touched during the active span.
    str_entries: Vec<(VortexArrayRef, Arc<RetiringProbeDict>)>,
    /// Primitive dictionary cache (used strictly for numeric dicts, never strings).
    prim_cache: DictValuesCache,
    /// Primitive dictionary source arrays already pre-admitted in this span.
    prim_seen: Vec<VortexArrayRef>,
    /// Reservation pre-admitting primitive dictionary decodes in this span.
    prim_cache_res: MemoryReservation,
    /// Worker-local string/binary Top-K code verdict cache; `None` only while
    /// a segment ingest has temporarily taken ownership of it.
    verdicts: Option<DictThresholdVerdictCache>,
    /// Count of string dictionaries decoded and registered by this resolver.
    #[cfg(test)]
    string_registrations: usize,
    /// Count of rows rejected in O(1) via sorted-dictionary integer-code cutoff.
    #[cfg(test)]
    sorted_cutoff_rejections: usize,
    /// Count of adjacent-entry sortedness proofs executed by this resolver for
    /// primary string dictionaries.
    #[cfg(test)]
    sortedness_proof_runs: usize,
    /// Count of sortedness proofs executed for secondary string keys (always 0).
    #[cfg(test)]
    secondary_sortedness_proof_runs: usize,
    /// Count of dictionary byte reads performed for rows rejected by
    /// `OrderedCodeCutoff` (always 0).
    #[cfg(test)]
    rejected_row_byte_reads: usize,
}

/// Worker-local, threshold-versioned rejection cache for dictionary-encoded
/// string/binary primary `ORDER BY ... LIMIT K` keys.
///
/// Each dictionary (keyed by the identity of its values array, which the cache
/// keeps alive) owns one `u32` per code recording the generation at which that
/// code was proven strictly worse than the full heap's worst primary key.
/// `current_gen` advances whenever the heap's worst primary key changes, so a code is
/// skipped in O(1) with no dictionary lookup, comparison, or byte copy until
/// the bound moves. Dictionary code order is never assumed to be lexical.
///
/// Generation `0` is the "never judged" value; `current_gen` therefore starts
/// at `1` and wraps back to `1` after clearing every entry. The per-code
/// tables and outer entry vector are pre-admitted against the memory pool
/// before allocation, reused across segments, and released when the cache is
/// dropped.
struct DictThresholdVerdictCache {
    /// `(values array identity, per-code rejected generation)` per dictionary.
    entries: Vec<(VortexArrayRef, Vec<u32>)>,
    /// Generation stamped onto newly rejected codes; never `0`.
    current_gen: u32,
    /// Pool reservation charging the per-code tables.
    reservation: MemoryReservation,
    /// Total rows skipped by an O(1) cached verdict.
    cache_rejections: usize,
    /// Count of per-dictionary verdict tables ever registered.
    #[cfg(test)]
    registrations: usize,
}

impl DictThresholdVerdictCache {
    /// Creates an empty cache charging `pool` under `label`.
    fn new(pool: &Arc<dyn MemoryPool>, label: &'static str) -> Self {
        Self {
            entries: Vec::new(),
            current_gen: 1,
            reservation: MemoryConsumer::new(label).register(pool),
            cache_rejections: 0,
            #[cfg(test)]
            registrations: 0,
        }
    }

    /// Total heap bytes currently allocated by the outer `entries` vector and
    /// all inner per-code verdict tables.
    fn total_allocated_bytes(&self) -> usize {
        let outer = self
            .entries
            .capacity()
            .saturating_mul(size_of::<(VortexArrayRef, Vec<u32>)>());
        let inner: usize = self
            .entries
            .iter()
            .map(|(_, t)| t.capacity().saturating_mul(size_of::<u32>()))
            .sum();
        outer.saturating_add(inner)
    }

    /// Returns the table index for dictionary `values`, reusing the admitted
    /// per-code verdict buffer across segments and dictionaries so subsequent
    /// segments sharing the same dictionary perform zero allocation or zeroing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the pool cannot admit
    /// the outer vector backing plus `4 * values.len()` bytes; callers fall
    /// back to scalar comparison.
    fn entry_index(&mut self, values: &VortexArrayRef) -> DataFusionResult<usize> {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|(src, _)| VortexArrayRef::ptr_eq(src, values))
        {
            return Ok(pos);
        }
        let dict_len = values.len();
        let outer_bytes = self
            .entries
            .capacity()
            .saturating_mul(size_of::<(VortexArrayRef, Vec<u32>)>());
        if let Some((slot_src, slot_table)) = self.entries.first_mut() {
            let target_inner_cap = slot_table.capacity().max(dict_len);
            let target_bytes =
                outer_bytes.saturating_add(target_inner_cap.saturating_mul(size_of::<u32>()));
            self.reservation.try_resize(target_bytes)?;
            slot_table.clear();
            if slot_table.capacity() < dict_len {
                slot_table.reserve_exact(dict_len);
            }
            slot_table.resize(dict_len, 0);
            *slot_src = values.clone();
            let exact = self.total_allocated_bytes();
            if let Err(err) = self.reservation.try_resize(exact) {
                self.entries.clear();
                self.entries.shrink_to_fit();
                self.reservation.resize(0);
                return Err(err);
            }
            #[cfg(test)]
            {
                self.registrations += 1;
            }
            return Ok(0);
        }
        let needed_bytes = size_of::<(VortexArrayRef, Vec<u32>)>()
            .saturating_add(dict_len.saturating_mul(size_of::<u32>()));
        self.reservation.try_resize(needed_bytes)?;
        self.entries.reserve_exact(1);
        let table = vec![0_u32; dict_len];
        self.entries.push((values.clone(), table));
        let exact = self.total_allocated_bytes();
        if let Err(err) = self.reservation.try_resize(exact) {
            self.entries.clear();
            self.entries.shrink_to_fit();
            self.reservation.resize(0);
            return Err(err);
        }
        #[cfg(test)]
        {
            self.registrations += 1;
        }
        Ok(0)
    }

    /// Returns `true` when `code` of table `entry` was rejected under the
    /// current bound.
    ///
    /// # Panics
    ///
    /// Panics if `entry` was not returned by [`Self::entry_index`] on this
    /// cache (`entry >= self.entries.len()`).
    #[inline]
    fn is_rejected(&self, entry: usize, code: usize) -> bool {
        self.entries[entry].1.get(code) == Some(&self.current_gen)
    }

    /// Records that `code` of table `entry` is strictly worse than the current
    /// full-heap bound.
    ///
    /// # Panics
    ///
    /// Panics if `entry >= self.entries.len()`; see [`Self::is_rejected`].
    #[inline]
    fn reject(&mut self, entry: usize, code: usize) {
        let generation = self.current_gen;
        if let Some(slot) = self.entries[entry].1.get_mut(code) {
            *slot = generation;
        }
    }

    /// Invalidates every cached verdict because the heap's worst primary key changed.
    /// Wraps safely by clearing all tables when the counter is exhausted.
    fn bound_changed(&mut self) {
        if self.current_gen == u32::MAX {
            for (_, table) in &mut self.entries {
                table.fill(0);
            }
            self.current_gen = 1;
        } else {
            self.current_gen += 1;
        }
    }
}

impl SpanProbeDictResolver {
    /// Creates a new span-scoped probe resolver backed by `shared` and `pool`.
    pub(super) fn new(
        shared: Arc<SharedProbeDictCache>,
        pool: &Arc<dyn MemoryPool>,
        label: &'static str,
    ) -> Self {
        Self {
            shared,
            str_entries: Vec::new(),
            prim_cache: DictValuesCache::default(),
            prim_seen: Vec::new(),
            prim_cache_res: MemoryConsumer::new(label).register(pool),
            verdicts: Some(DictThresholdVerdictCache::new(pool, label)),
            #[cfg(test)]
            string_registrations: 0,
            #[cfg(test)]
            sorted_cutoff_rejections: 0,
            #[cfg(test)]
            sortedness_proof_runs: 0,
            #[cfg(test)]
            secondary_sortedness_proof_runs: 0,
            #[cfg(test)]
            rejected_row_byte_reads: 0,
        }
    }

    /// Number of adjacent-entry sortedness proofs executed by this resolver.
    #[cfg(test)]
    fn sortedness_proof_runs(&self) -> usize {
        self.sortedness_proof_runs
    }

    /// Number of sortedness proofs executed for secondary string keys (always 0).
    #[cfg(test)]
    fn secondary_sortedness_proof_runs(&self) -> usize {
        self.secondary_sortedness_proof_runs
    }

    /// Number of dictionary byte reads performed for rows rejected by
    /// [`OrderedCodeCutoff`] (always 0).
    #[cfg(test)]
    fn rejected_row_byte_reads(&self) -> usize {
        self.rejected_row_byte_reads
    }

    /// Resolves whether primary string dictionary `dict` is all-valid and
    /// sorted in non-decreasing byte order, caching the proof single-flight
    /// once per immutable dictionary owner across concurrent workers, spans,
    /// and warm queries without pinning dictionary payload memory.
    ///
    /// Called exclusively by the primary string-key Top-K path so secondary
    /// string keys never pay sortedness proof comparisons.
    fn is_primary_dict_non_null_byte_sorted(&mut self, dict: &RetiringProbeDict) -> bool {
        if let Some(&cached) = dict.is_non_null_byte_sorted.get() {
            return cached;
        }
        if !matches!(dict.validity, Mask::AllTrue(_)) {
            return *dict.is_non_null_byte_sorted.get_or_init(|| false);
        }
        let prove_once = || {
            #[cfg(test)]
            {
                SORTEDNESS_PROOF_RUNS.fetch_add(1, AtomicOrdering::Relaxed);
                self.sortedness_proof_runs += 1;
            }
            (0..dict.validity.len().saturating_sub(1))
                .all(|i| dict.values.bytes_at(i) <= dict.values.bytes_at(i + 1))
        };
        let is_sorted = if let Some(owner) = &dict.sortedness_owner {
            let cell = immutable_sortedness_cache().get_or_create_cell(owner);
            *cell.get_or_init(prove_once)
        } else {
            *dict.is_non_null_byte_sorted.get_or_init(prove_once)
        };
        let _ = dict.is_non_null_byte_sorted.set(is_sorted);
        is_sorted
    }

    /// Number of string dictionaries decoded and registered by this resolver.
    #[cfg(test)]
    fn string_cache_registrations(&self) -> usize {
        self.string_registrations
    }

    /// Number of per-dictionary verdict tables ever registered.
    #[cfg(test)]
    fn verdict_entries(&self) -> usize {
        self.verdicts.as_ref().map_or(0, |v| v.registrations)
    }

    /// Total rows skipped in O(1) by cached per-code Top-K verdicts or
    /// sorted-dictionary integer-code cutoffs.
    #[cfg(test)]
    fn verdict_cache_rejections(&self) -> usize {
        self.verdicts
            .as_ref()
            .map_or(0, |v| v.cache_rejections)
            .saturating_add(self.sorted_cutoff_rejections)
    }

    /// Number of rows rejected in O(1) via sorted-dictionary integer-code cutoff.
    #[cfg(test)]
    fn sorted_cutoff_rejections(&self) -> usize {
        self.sorted_cutoff_rejections
    }

    /// Retires span-scoped decoded dictionary handles while retaining admitted
    /// per-code verdict buffer storage for O(1) reuse across subsequent
    /// segments sharing the same dictionary (released on drop).
    pub(super) fn retire_span(&mut self) {
        self.str_entries.clear();
        self.prim_seen.clear();
        self.prim_cache.clear();
        self.prim_cache_res.resize(0);
    }

    /// Looks up or decodes string dictionary `source_values` and returns a
    /// shared handle that outlives later `&mut self` borrows.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if decoding, cancellation, or memory
    /// reservation fails.
    fn get_str_dict_shared(
        &mut self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Arc<RetiringProbeDict>> {
        self.get_str_dict(source_values, ctx)?;
        self.str_entries
            .iter()
            .find(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
            .map(|(_, dict)| Arc::clone(dict))
            .ok_or_else(|| {
                DataFusionError::Execution("string dictionary handle missing after decode".into())
            })
    }

    /// Looks up or decodes string dictionary `source_values` for the current span.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if decoding, cancellation, or memory reservation fails.
    fn get_str_dict(
        &mut self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<&RetiringProbeDict> {
        if let Some(pos) = self
            .str_entries
            .iter()
            .position(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
        {
            return Ok(self.str_entries[pos].1.as_ref());
        }
        let dict = self.shared.get_or_decode_str(source_values, ctx)?;
        self.str_entries.push((source_values.clone(), dict));
        #[cfg(test)]
        {
            self.string_registrations += 1;
        }
        Ok(self
            .str_entries
            .last()
            .expect("entry pushed immediately above")
            .1
            .as_ref())
    }

    /// Pre-admits primitive dictionary storage before decoding `col` if it is a
    /// [`VortexColumn::Dict`] not yet admitted in the active span.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving memory fails.
    fn pre_admit_prim_dict_if_needed(&mut self, col: &VortexColumn) -> DataFusionResult<()> {
        if let VortexColumn::Dict { values, .. } = col
            && !self
                .prim_seen
                .iter()
                .any(|src| VortexArrayRef::ptr_eq(src, values))
        {
            let elem_width = match values.dtype() {
                vortex::dtype::DType::Primitive(p, _) => p.byte_width(),
                _ => size_of::<u64>(),
            };
            let est_bytes = values
                .len()
                .saturating_mul(elem_width)
                .saturating_add(values.len().div_ceil(8));
            self.prim_cache_res.try_grow(est_bytes)?;
            self.prim_seen.push(values.clone());
        }
        Ok(())
    }

    /// Reads row `row` of signed integer/temporal column `col`, pre-admitting
    /// any primitive dictionary before decoding.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if decoding or memory reservation fails.
    #[inline]
    pub(super) fn read_i64(
        &mut self,
        col: &VortexColumn,
        row: usize,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<i64>> {
        self.pre_admit_prim_dict_if_needed(col)?;
        read_i64_col_row(col, row, &mut self.prim_cache, ctx)
    }

    /// Reads row `row` of unsigned integer column `col`, pre-admitting any
    /// primitive dictionary before decoding.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if decoding or memory reservation fails.
    #[inline]
    pub(super) fn read_u64(
        &mut self,
        col: &VortexColumn,
        row: usize,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<u64>> {
        self.pre_admit_prim_dict_if_needed(col)?;
        read_u64_col_row(col, row, &mut self.prim_cache, ctx)
    }

    /// Reads row `row` of floating-point column `col`, pre-admitting any
    /// primitive dictionary before decoding.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if decoding or memory reservation fails.
    #[inline]
    pub(super) fn read_f64(
        &mut self,
        col: &VortexColumn,
        row: usize,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<f64>> {
        self.pre_admit_prim_dict_if_needed(col)?;
        read_f64_col_row(col, row, &mut self.prim_cache, ctx)
    }

    /// Borrows the optional UTF-8/binary bytes at `row` of `col` and passes
    /// them to `f` without allocating per-code lazy tables or arena copies.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if dictionary decoding, cancellation, or
    /// memory reservation fails.
    #[inline]
    pub(super) fn with_str_bytes<R>(
        &mut self,
        col: &VortexColumn,
        row: usize,
        ctx: &mut ExecutionCtx,
        f: impl FnOnce(Option<&[u8]>) -> R,
    ) -> DataFusionResult<R> {
        match col {
            VortexColumn::ArrowFallback { array, offset, .. } => {
                Ok(f(read_arrow_bytes(array.as_ref(), *offset + row)))
            }
            VortexColumn::Constant { scalar, .. } => {
                if scalar.is_null() {
                    return Ok(f(None));
                }
                if let Some(s) = scalar.as_utf8_opt().and_then(|u| u.value()) {
                    return Ok(f(Some(s.as_bytes())));
                }
                if let Some(b) = scalar.as_binary_opt().and_then(|b| b.value()) {
                    return Ok(f(Some(b.as_slice())));
                }
                Ok(f(None))
            }
            VortexColumn::Dict {
                codes,
                codes_validity,
                values,
                compacted,
                offset,
                ..
            } => {
                let idx = *offset + row;
                if !codes_validity.value(idx) {
                    return Ok(f(None));
                }
                let code = codes.read_at(idx, ctx)?;
                if let Some(comp) = compacted {
                    let cid = comp.remap[code];
                    if cid == COMPACT_NULL_ID {
                        return Ok(f(None));
                    }
                    #[cfg(test)]
                    let proofs_before = global_sortedness_proof_runs();
                    let dict = self.get_str_dict(&comp.unique_values, ctx)?;
                    let res = f(dict.bytes_opt(cid as usize));
                    #[cfg(test)]
                    {
                        self.secondary_sortedness_proof_runs +=
                            global_sortedness_proof_runs().saturating_sub(proofs_before);
                    }
                    return Ok(res);
                }
                #[cfg(test)]
                let proofs_before = global_sortedness_proof_runs();
                let dict = self.get_str_dict(values, ctx)?;
                let res = f(dict.bytes_opt(code));
                #[cfg(test)]
                {
                    self.secondary_sortedness_proof_runs +=
                        global_sortedness_proof_runs().saturating_sub(proofs_before);
                }
                Ok(res)
            }
            VortexColumn::OnPair { array, offset, .. } => {
                #[cfg(test)]
                let proofs_before = global_sortedness_proof_runs();
                let dict = self.get_str_dict(array, ctx)?;
                let res = f(dict.bytes_opt(*offset + row));
                #[cfg(test)]
                {
                    self.secondary_sortedness_proof_runs +=
                        global_sortedness_proof_runs().saturating_sub(proofs_before);
                }
                Ok(res)
            }
            VortexColumn::Primitive { .. }
            | VortexColumn::PackedPrimitive { .. }
            | VortexColumn::RunEnd { .. } => Ok(f(None)),
        }
    }
}

/// Supported owned sort-key value for `<= skip + fetch` Top-K heap entries and
/// exact granule bound comparisons.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SortVal {
    /// SQL `NULL`.
    Null,
    /// Signed 64-bit integer (covers `Int8`/`16`/`32`/`64`, `Date32`/`64`, `Timestamp`).
    I64(i64),
    /// Unsigned 64-bit integer (covers `UInt8`/`16`/`32`/`64`).
    U64(u64),
    /// IEEE-754 float64 using `total_cmp` (covers `Float32`/`Float64`).
    F64(f64),
    /// Boolean (`false < true`).
    Bool(bool),
    /// Owned UTF-8 / binary bytes.
    Bytes(Vec<u8>),
}

impl SortVal {
    /// Converts a [`StatScalar`] from [`PreparedFileIndex`] into a [`SortVal`]
    /// matching `dt`, returning `None` if the representation is incompatible.
    #[must_use]
    pub(crate) fn from_stat_scalar(scalar: &StatScalar, dt: &DataType) -> Option<Self> {
        match (scalar, dt) {
            (
                StatScalar::I64(v),
                DataType::Int8
                | DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::Date32
                | DataType::Date64
                | DataType::Timestamp(_, _),
            ) => Some(Self::I64(*v)),
            (
                StatScalar::U64(v),
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64,
            ) => Some(Self::U64(*v)),
            (
                StatScalar::I64(v),
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64,
            ) if *v >= 0 => Some(Self::U64((*v).cast_unsigned())),
            (StatScalar::F64(v), DataType::Float32 | DataType::Float64) => Some(Self::F64(*v)),
            (StatScalar::Bool(v), DataType::Boolean) => Some(Self::Bool(*v)),
            (
                StatScalar::Bytes(b),
                DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
                | DataType::Binary
                | DataType::LargeBinary
                | DataType::BinaryView,
            ) => Some(Self::Bytes(b.clone())),
            _ => None,
        }
    }

    /// Estimates heap bytes owned by this sort value.
    #[inline]
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Bytes(v) => v.capacity(),
            _ => 0,
        }
    }

    /// Compares `self` and `other` under SQL `SortOptions` (`descending`, `nulls_first`).
    #[inline]
    #[must_use]
    pub(crate) fn cmp_with(&self, other: &Self, opts: SortOptions) -> Ordering {
        match (self, other) {
            (Self::Null, Self::Null) => Ordering::Equal,
            (Self::Null, _) => {
                if opts.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (_, Self::Null) => {
                if opts.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (a, b) => {
                let raw = match (a, b) {
                    (Self::I64(x), Self::I64(y)) => x.cmp(y),
                    (Self::U64(x), Self::U64(y)) => x.cmp(y),
                    (Self::F64(x), Self::F64(y)) => x.total_cmp(y),
                    (Self::Bool(x), Self::Bool(y)) => x.cmp(y),
                    (Self::Bytes(x), Self::Bytes(y)) => x.cmp(y),
                    _ => Ordering::Equal,
                };
                if opts.descending { raw.reverse() } else { raw }
            }
        }
    }
}

/// Returns `true` when `dt` is supported by [`SortVal`] comparison and direct emission.
#[must_use]
pub(crate) fn is_supported_sort_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float32
            | DataType::Float64
            | DataType::Boolean
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
            | DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    )
}

/// One resolved sort column stamped on an individual Option-A immutable Vortex part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PartSortColumn {
    /// Stable Iceberg field ID matching `PreparedColumnStats::col_id`.
    pub(crate) field_id: u32,
    /// `true` for `DESC`, `false` for `ASC`.
    pub(crate) descending: bool,
    /// `true` for `NULLS FIRST`, `false` for `NULLS LAST`.
    pub(crate) nulls_first: bool,
}

/// Shared handle to a [`PreparedFileIndex`] retained by [`PartSortEvidence`].
///
/// Production scan plans always retain [`Self::Charged`], sharing the cache's
/// `Arc<ChargedEntry<PreparedFileIndex>>` by reference with zero deep copies
/// of column or granule statistics and keeping the entry's
/// `OracleMetadataResources` charge alive across cache eviction until the final
/// scan borrower drops.
#[derive(Debug, Clone)]
pub(crate) enum SharedPreparedFileIndex {
    /// Pool-charged cache entry whose reservation survives cache eviction while
    /// any scan plan or morsel retains a handle.
    Charged(Arc<ChargedEntry<PreparedFileIndex>>),
    /// Standalone uncharged index constructed directly by unit tests without a
    /// backing [`crate::storage::file_cache::ImmutableFileCache`].
    #[cfg(test)]
    Uncharged(Arc<PreparedFileIndex>),
}

impl SharedPreparedFileIndex {
    /// Wraps a pool-charged [`ChargedEntry<PreparedFileIndex>`] handle by
    /// reference without cloning its contents.
    #[must_use]
    pub(crate) const fn from_charged(entry: Arc<ChargedEntry<PreparedFileIndex>>) -> Self {
        Self::Charged(entry)
    }

    /// Wraps a standalone uncharged [`PreparedFileIndex`] for unit tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_uncharged(index: PreparedFileIndex) -> Self {
        Self::Uncharged(Arc::new(index))
    }

    /// Returns a shared reference to the underlying [`PreparedFileIndex`].
    #[inline]
    #[must_use]
    pub(crate) fn as_index(&self) -> &PreparedFileIndex {
        match self {
            Self::Charged(entry) => entry.value(),
            #[cfg(test)]
            Self::Uncharged(index) => index.as_ref(),
        }
    }
}

impl AsRef<PreparedFileIndex> for SharedPreparedFileIndex {
    /// Returns a shared reference to the underlying [`PreparedFileIndex`].
    #[inline]
    fn as_ref(&self) -> &PreparedFileIndex {
        self.as_index()
    }
}

impl std::ops::Deref for SharedPreparedFileIndex {
    /// Dereferences directly to the shared [`PreparedFileIndex`].
    type Target = PreparedFileIndex;

    /// Returns a shared reference to the underlying [`PreparedFileIndex`].
    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_index()
    }
}

/// Per-part sort metadata and prepared granule index attached to a single
/// physical Vortex file (Option A: sibling parts may overlap in leading-key
/// range and may carry different sort orders).
#[derive(Debug, Clone)]
pub(crate) struct PartSortEvidence {
    /// Ordered sort columns stamped on this specific part (`empty` means unsorted).
    pub(crate) sort_columns: Vec<PartSortColumn>,
    /// Shared prepared file and per-granule statistics index for this part, if available.
    pub(crate) prepared_index: Option<SharedPreparedFileIndex>,
}

impl PartSortEvidence {
    /// Builds [`PartSortEvidence`] from an Iceberg [`iceberg::spec::SortOrder`]
    /// and optional shared [`PreparedFileIndex`].
    ///
    /// Only identity-transformed sort fields with positive Iceberg field IDs
    /// are retained; non-identity transforms stop the prefix so derived
    /// bucket/truncate orders are never mistaken for raw column sort orders.
    #[must_use]
    pub(crate) fn from_iceberg_sort_order(
        order: &iceberg::spec::SortOrder,
        prepared_index: Option<SharedPreparedFileIndex>,
    ) -> Self {
        let mut sort_columns = Vec::with_capacity(order.fields.len());
        for field in &order.fields {
            if field.transform != iceberg::spec::Transform::Identity {
                break;
            }
            let Ok(field_id) = u32::try_from(field.source_id) else {
                break;
            };
            sort_columns.push(PartSortColumn {
                field_id,
                descending: matches!(field.direction, iceberg::spec::SortDirection::Descending),
                nulls_first: matches!(field.null_order, iceberg::spec::NullOrder::First),
            });
        }
        Self {
            sort_columns,
            prepared_index,
        }
    }
}

/// Direction in which a sorted part's granules are visited during ZoneWalk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalkDirection {
    /// Part sort order matches query order; walk granules `0..len`.
    Forward,
    /// Part sort order is the exact inverse of query order; walk granules `(0..len).rev()`.
    Reverse,
}

/// Reason a part declines ZoneWalk and falls back to an ordinary unpruned scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ZoneWalkDeclineReason {
    /// The part carries no stamped sort order metadata.
    MissingSortMetadata,
    /// The part's leading sort column does not match the query's leading sort key.
    SortKeyMismatch,
    /// The part's null order is neither identical to nor the exact inverse of the query's.
    NullOrderMismatch,
    /// No [`PreparedFileIndex`] or column stats exist for the leading sort key.
    MissingPreparedIndex,
    /// File or granule statistics have `exact == false`.
    InexactStatistics,
    /// The prepared column carries no per-granule bounds.
    EmptyGranules,
    /// The leading sort key's Arrow type is unsupported by [`SortVal`].
    UnsupportedSortType,
}

/// Result of evaluating Option-A ZoneWalk eligibility for one physical part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ZoneWalkEligibility {
    /// Part is eligible for monotone per-granule ZoneWalk in `direction`.
    Eligible {
        /// Granule traversal direction aligned with the query's leading sort order.
        direction: WalkDirection,
    },
    /// Part must decline ZoneWalk and scan normally.
    Declined(ZoneWalkDeclineReason),
}

/// Evaluates whether a single immutable part's stamped sort order and
/// [`PreparedFileIndex`] legally support Option-A per-granule ZoneWalk for
/// `leading_field_id` under `leading_opts`.
///
/// Never assumes global disjointness across sibling parts; each part is
/// validated strictly from its own metadata and exact granule statistics.
#[must_use]
pub(crate) fn evaluate_part_zone_walk(
    evidence: &PartSortEvidence,
    leading_field_id: u32,
    leading_dt: &DataType,
    leading_opts: SortOptions,
) -> ZoneWalkEligibility {
    if !is_supported_sort_type(leading_dt) {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::UnsupportedSortType);
    }
    let Some(leading) = evidence.sort_columns.first() else {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingSortMetadata);
    };
    if leading.field_id != leading_field_id {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::SortKeyMismatch);
    }
    let direction = if leading.descending == leading_opts.descending
        && leading.nulls_first == leading_opts.nulls_first
    {
        WalkDirection::Forward
    } else if leading.descending != leading_opts.descending
        && leading.nulls_first != leading_opts.nulls_first
    {
        WalkDirection::Reverse
    } else {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::NullOrderMismatch);
    };
    let Some(index) = &evidence.prepared_index else {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingPreparedIndex);
    };
    let Some(col_stats) = index
        .columns
        .iter()
        .find(|col| col.col_id == leading_field_id)
    else {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingPreparedIndex);
    };
    if col_stats.granules.is_empty() {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::EmptyGranules);
    }
    if !col_stats.file_stats.exact || col_stats.granules.iter().any(|g| !g.exact) {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::InexactStatistics);
    }
    ZoneWalkEligibility::Eligible { direction }
}

/// Computes the best (smallest under `opts`) possible leading-key [`SortVal`]
/// that any row inside `granule` could hold, or `None` if exact bounds cannot
/// be proved.
///
/// Accounts for `exact`, `null_count`, `non_null`, `NULLS FIRST`/`NULLS LAST`,
/// and IEEE-754 `NaN` ordering in both `ASC` (`-NaN < -inf`) and `DESC`
/// (`+NaN > +inf`) modes under `total_cmp`.
#[must_use]
pub(crate) fn granule_best_possible_value(
    granule: &GranuleStats,
    dt: &DataType,
    opts: SortOptions,
) -> Option<SortVal> {
    if !granule.exact {
        return None;
    }
    if matches!(dt, DataType::Float32 | DataType::Float64) && granule.nan_count != Some(0) {
        return None;
    }
    let may_have_nulls = match granule.null_count {
        Some(0) => false,
        Some(_) | None => true,
    };
    if may_have_nulls && opts.nulls_first {
        return Some(SortVal::Null);
    }
    if granule.non_null == Some(0) {
        return Some(SortVal::Null);
    }
    let raw_bound = if opts.descending {
        granule.max.as_ref()?
    } else {
        granule.min.as_ref()?
    };
    SortVal::from_stat_scalar(raw_bound, dt)
}

/// Returns `true` ONLY when `granule`'s exact leading-key bounds strictly
/// exclude every row that could beat or tie `worst_primary` under `opts`.
///
/// Requires `best_possible.cmp_with(worst_primary, opts) == Ordering::Greater`
/// so equal leading keys with better secondary sort keys (or tie-breakers) are
/// NEVER pruned.
#[must_use]
pub(crate) fn can_prune_granule(
    granule: &GranuleStats,
    dt: &DataType,
    worst_primary: &SortVal,
    opts: SortOptions,
) -> bool {
    let Some(best_possible) = granule_best_possible_value(granule, dt, opts) else {
        return false;
    };
    best_possible.cmp_with(worst_primary, opts) == Ordering::Greater
}

/// One scheduled granule in an Option-A multi-part ZoneWalk plan.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlannedGranule {
    /// Index of the owning part in the caller's parts slice.
    pub(crate) part_idx: usize,
    /// Index of the granule within the part's [`PreparedColumnStats::granules`],
    /// or `0` for an unindexed/declined whole-part scan.
    pub(crate) granule_idx: usize,
    /// Half-open row range `[start, end)` within the part, when indexed.
    pub(crate) row_range: Option<(u64, u64)>,
    /// Exact best possible leading-key value in this granule, or `None` when
    /// the part declined ZoneWalk and must be scanned unconditionally.
    pub(crate) best_possible: Option<SortVal>,
    /// `true` when this granule came from an eligible sorted part.
    pub(crate) eligible_sorted: bool,
}

/// Plans Option-A cross-part granule visit order using each part's own
/// [`PartSortEvidence`].
///
/// Eligible sorted parts contribute their per-granule entries ordered by
/// `best_possible` under `leading_opts` across ALL parts (handling overlapping
/// leading-key ranges cleanly). Parts that decline ZoneWalk are retained as
/// unconditional whole-part entries (`eligible_sorted == false`) ahead of the
/// ordered prunable suffix so an early-stop ordered walk never skips a
/// declined part.
#[must_use]
pub(crate) fn plan_option_a_granule_order(
    parts: &[PartSortEvidence],
    leading_field_id: u32,
    leading_dt: &DataType,
    leading_opts: SortOptions,
) -> Vec<PlannedGranule> {
    let mut eligible_granules = Vec::new();
    let mut declined_parts = Vec::new();

    for (part_idx, part) in parts.iter().enumerate() {
        match evaluate_part_zone_walk(part, leading_field_id, leading_dt, leading_opts) {
            ZoneWalkEligibility::Eligible { direction } => {
                let Some(index) = &part.prepared_index else {
                    declined_parts.push(PlannedGranule {
                        part_idx,
                        granule_idx: 0,
                        row_range: None,
                        best_possible: None,
                        eligible_sorted: false,
                    });
                    continue;
                };
                let Some(col_stats) = index
                    .columns
                    .iter()
                    .find(|col| col.col_id == leading_field_id)
                else {
                    declined_parts.push(PlannedGranule {
                        part_idx,
                        granule_idx: 0,
                        row_range: None,
                        best_possible: None,
                        eligible_sorted: false,
                    });
                    continue;
                };
                let indices: Vec<usize> = match direction {
                    WalkDirection::Forward => (0..col_stats.granules.len()).collect(),
                    WalkDirection::Reverse => (0..col_stats.granules.len()).rev().collect(),
                };
                for g_idx in indices {
                    let granule = &col_stats.granules[g_idx];
                    eligible_granules.push(PlannedGranule {
                        part_idx,
                        granule_idx: g_idx,
                        row_range: Some(granule.row_range),
                        best_possible: granule_best_possible_value(
                            granule,
                            leading_dt,
                            leading_opts,
                        ),
                        eligible_sorted: true,
                    });
                }
            }
            ZoneWalkEligibility::Declined(_) => {
                declined_parts.push(PlannedGranule {
                    part_idx,
                    granule_idx: 0,
                    row_range: None,
                    best_possible: None,
                    eligible_sorted: false,
                });
            }
        }
    }

    eligible_granules.sort_by(|a, b| match (&a.best_possible, &b.best_possible) {
        (Some(va), Some(vb)) => va
            .cmp_with(vb, leading_opts)
            .then_with(|| (a.part_idx, a.granule_idx).cmp(&(b.part_idx, b.granule_idx))),
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (None, None) => (a.part_idx, a.granule_idx).cmp(&(b.part_idx, b.granule_idx)),
    });

    if declined_parts.is_empty() {
        eligible_granules
    } else {
        declined_parts.extend(eligible_granules);
        declined_parts
    }
}

/// One candidate row inside a bounded Top-K max-heap (`heap.peek()` is the worst).
#[derive(Clone)]
struct HeapEntry {
    /// Sort-key values aligned with `sort_options`.
    keys: Vec<SortVal>,
    /// Shared sort options for ordering comparisons.
    options: Arc<[SortOptions]>,
    /// Index into `unique_files` identifying the physical Vortex file.
    file_idx: u32,
    /// File-relative physical row index (`vortex_datafusion::row_index()`).
    row_idx: u64,
}

impl HeapEntry {
    /// Estimates heap bytes owned by this entry.
    fn heap_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<SortVal>())
            .saturating_add(self.keys.iter().map(SortVal::heap_bytes).sum::<usize>())
    }

    /// Compares `self` and `other` in exact SQL output order, breaking ties
    /// deterministically by `(file_idx, row_idx)`.
    #[inline]
    fn cmp_order(&self, other: &Self) -> Ordering {
        for ((a, b), &opts) in self
            .keys
            .iter()
            .zip(other.keys.iter())
            .zip(self.options.iter())
        {
            let ord = a.cmp_with(b, opts);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        (self.file_idx, self.row_idx).cmp(&(other.file_idx, other.row_idx))
    }
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_order(other) == Ordering::Equal
    }
}

impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_order(other)
    }
}

/// One Phase 1 work morsel paired with its deduplicated physical `file_idx`
/// and optional per-granule [`GranuleStats`] for Option-A ZoneWalk pruning.
#[derive(Clone)]
struct TopKMorsel {
    /// File group index in `FileScanConfig::file_groups`.
    group_idx: usize,
    /// Original `PartitionedFile` (preserving `range`, `VortexAccessPlan`, and optional `PartSortEvidence`).
    file: PartitionedFile,
    /// Deduplicated index into `unique_files` for Phase 2 late materialization.
    file_idx: u32,
    /// Exact granule statistics when this morsel represents one scheduled
    /// Option-A ZoneWalk granule slice.
    granule_stats: Option<GranuleStats>,
    /// `true` when this morsel belongs to the monotonically ordered Option-A
    /// ZoneWalk suffix (exact `best_possible` bound present), allowing
    /// early-stop termination of all subsequent claims once pruned.
    ordered_prunable: bool,
    /// Number of underlying granules coalesced into this morsel (for exact
    /// pruned-granule diagnostics).
    granule_count: usize,
}

/// Immutable specification for [`VortexTopKScanExec`].
#[derive(Clone)]
struct TopKScanSpec {
    /// Original full-projection [`FileScanConfig`] (also exposed to `OracleQueryScanStats`).
    file_scan_config: FileScanConfig,
    /// Narrow Phase 1 [`VortexSource`] projecting `[narrow_cols..., #row_idx]`.
    phase1_source: VortexSource,
    /// Narrow Phase 1 [`FileScanConfig`].
    phase1_config: FileScanConfig,
    /// Predicate-free Phase 2 [`VortexSource`] projected strictly to required output columns.
    phase2_source: VortexSource,
    /// Phase 2 [`FileScanConfig`] matching `phase2_source`.
    phase2_config: FileScanConfig,
    /// Optional column index remapping from `phase2_source` columns to `output_schema`
    /// when a `ProjectionExec` was folded in (handles aliases, reordering, or duplicates).
    phase2_col_remap: Option<Vec<usize>>,
    /// Source file column names of variable-length or nested columns projected
    /// in Phase 2, used to query exact `UncompressedSizeInBytes` footer bounds
    /// before materializing Phase-2 payload batches.
    phase2_varlen_col_names: Arc<[String]>,
    /// Exact projected output schema matching the replaced operator root.
    output_schema: SchemaRef,
    /// Original sort expressions over `scan_schema` (for display/debugging).
    sort_exprs: LexOrdering,
    /// Leading prefix of `sort_exprs` preserved in `output_schema` coordinates.
    output_ordering: Option<LexOrdering>,
    /// Per-sort-key `SortOptions`.
    sort_options: Arc<[SortOptions]>,
    /// For each sort expression `i`, index into Phase 1's `narrow_cols`.
    sort_narrow_indices: Vec<usize>,
    /// Data types of each Phase 1 narrow column (`0..narrow_cols.len()`).
    narrow_types: Vec<DataType>,
    /// Optional Iceberg field ID of the leading sort column for Option-A ZoneWalk.
    leading_field_id: Option<u32>,
    /// Column name of the leading sort column in the Vortex file schema (used
    /// to read per-granule `Zoned` layout bounds when `PartSortEvidence` is absent).
    leading_col_name: String,
    /// When `Some`, maps each `output_schema` column `c` to its index in `sort_exprs`
    /// so Phase 2 can be skipped completely.
    direct_emit_map: Option<Vec<usize>>,
    /// Number of leading sorted rows to skip (`OFFSET`).
    skip: usize,
    /// Maximum number of rows to return (`LIMIT`, including `0`).
    fetch: usize,
}

impl TopKScanSpec {
    /// Total rows retained by the Phase 1 Top-K heaps (`skip + fetch`).
    #[inline]
    const fn heap_limit(&self) -> usize {
        self.skip.saturating_add(self.fetch)
    }
}

/// General 2-phase late-materialization Top-K scan operator over Vortex files.
pub(crate) struct VortexTopKScanExec {
    /// Immutable operator specification.
    spec: Arc<TopKScanSpec>,
    /// DataFusion physical plan properties (1 partition by default, exact preserved ordering).
    properties: Arc<PlanProperties>,
    /// Per-execution metrics registry (populated with work diagnostics ONLY when opted in).
    metrics: ExecutionPlanMetricsSet,
    /// Optional unexecuted original child subtree retained ONLY when fused on a
    /// distributed Oracle worker so `datafusion-distributed`'s pre-order
    /// `MetricsCollector` and leader `rewrite_distributed_plan_with_metrics`
    /// observe the exact node count of the serialized stage plan.
    metric_topology_child: Option<Arc<dyn ExecutionPlan>>,
    /// Test-only signal flipped to `true` immediately upon entering Phase 2
    /// late materialization (after Phase 1 completes), enabling strict
    /// Phase-2-only barrier and cancellation-park verification.
    #[cfg(test)]
    phase2_started: Arc<AtomicBool>,
}

impl VortexTopKScanExec {
    /// Retains the original unexecuted child subtree solely to preserve the
    /// pre-order node count for `datafusion-distributed` stage metric folding.
    #[must_use]
    pub(crate) fn with_metric_topology_child(mut self, child: Arc<dyn ExecutionPlan>) -> Self {
        self.metric_topology_child = Some(child);
        self
    }

    /// Sets the declared output partition count (used on distributed workers
    /// when replacing a multi-partition `SortExec(preserve_partitioning=true)`).
    /// Partition 0 executes the Top-K scan across the worker's files; partitions
    /// `1..partition_count` emit an empty sorted batch.
    #[must_use]
    pub(crate) fn with_output_partitions(mut self, partition_count: usize) -> Self {
        let count = partition_count.max(1);
        if self.properties.partitioning.partition_count() != count {
            let mut props = (*self.properties).clone();
            props.partitioning = Partitioning::UnknownPartitioning(count);
            self.properties = Arc::new(props);
        }
        self
    }

    /// Returns the underlying Phase 1 [`VortexSource`] for physical-plan cache
    /// inspection.
    #[inline]
    #[must_use]
    pub(crate) fn phase1_vortex_source(&self) -> &VortexSource {
        &self.spec.phase1_source
    }

    /// Returns the underlying Phase 2 [`VortexSource`] for attempt-context binding.
    #[inline]
    #[must_use]
    pub(crate) fn phase2_vortex_source(&self) -> &VortexSource {
        &self.spec.phase2_source
    }

    /// Rebinds all embedded [`VortexSource`] handles (Phase 1, Phase 2, and
    /// stats `FileScanConfig`) for a fresh query execution with a fresh metrics
    /// registry.
    #[must_use]
    pub(crate) fn rebind_vortex_sources(
        &self,
        rebind: impl Fn(&VortexSource) -> Arc<VortexSource>,
    ) -> Arc<Self> {
        let mut spec = (*self.spec).clone();
        let bound_p1 = rebind(&spec.phase1_source);
        spec.phase1_source = (*bound_p1).clone();
        spec.phase1_config.file_source = Arc::clone(&bound_p1) as Arc<dyn FileSource>;
        let bound_p2 = rebind(&spec.phase2_source);
        spec.phase2_source = (*bound_p2).clone();
        spec.phase2_config.file_source = bound_p2 as Arc<dyn FileSource>;
        if let Some(orig) = (spec.file_scan_config.file_source().as_ref() as &dyn Any)
            .downcast_ref::<VortexSource>()
        {
            spec.file_scan_config.file_source = rebind(orig) as Arc<dyn FileSource>;
        }
        Arc::new(Self {
            spec: Arc::new(spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
            #[cfg(test)]
            phase2_started: Arc::clone(&self.phase2_started),
        })
    }

    /// Attempts to construct a [`VortexTopKScanExec`] replacing `SortExec(fetch)`
    /// (plus optional `OFFSET` and optional folded `ProjectionExec`) over a
    /// Vortex-backed `FileScanConfig`.
    ///
    /// Supports `LIMIT 0` (emitting an empty batch with zero rows gathered),
    /// `OFFSET` (`skip`), and late payload materialization whenever at least
    /// one non-sort payload column exists (including `output_col_count == sort_exprs.len() + 1`,
    /// such as 3 output columns `(key, secondary, id)` with 2 sort columns).
    ///
    /// Returns `None` when `skip + fetch > MAX_TOP_K_SCAN_FETCH`,
    /// `table_partition_cols` is non-empty, `sort_exprs` is empty, any sort
    /// expression is not a simple comparable [`Column`], or Phase 1/2
    /// projection pushdown is rejected.
    #[must_use]
    pub(crate) fn try_new(
        sort_exprs: LexOrdering,
        skip: usize,
        fetch: usize,
        file_scan_config: FileScanConfig,
        vortex_source: VortexSource,
        scan_schema: SchemaRef,
        output_projection: Option<(SchemaRef, Vec<usize>)>,
    ) -> Option<Self> {
        let heap_limit = skip.checked_add(fetch)?;
        if heap_limit > MAX_TOP_K_SCAN_FETCH {
            return None;
        }
        if !file_scan_config.table_partition_cols().is_empty() {
            return None;
        }
        if sort_exprs.is_empty() {
            return None;
        }

        let has_folded_projection = output_projection.is_some();
        let (output_schema, output_col_indices) =
            if let Some((out_schema, indices)) = output_projection {
                if out_schema.fields().len() != indices.len() || indices.is_empty() {
                    return None;
                }
                for (out_pos, &scan_idx) in indices.iter().enumerate() {
                    let scan_field = scan_schema.fields().get(scan_idx)?;
                    if out_schema.field(out_pos).data_type() != scan_field.data_type() {
                        return None;
                    }
                }
                (out_schema, indices)
            } else {
                let indices = (0..scan_schema.fields().len()).collect();
                (Arc::clone(&scan_schema), indices)
            };

        // Map each sort expression to its column index in `scan_schema` and
        // deduplicate narrow Phase 1 columns.
        let mut narrow_scan_cols: Vec<usize> = Vec::with_capacity(sort_exprs.len());
        let mut narrow_types: Vec<DataType> = Vec::with_capacity(sort_exprs.len());
        let mut sort_narrow_indices: Vec<usize> = Vec::with_capacity(sort_exprs.len());
        let mut sort_options: Vec<SortOptions> = Vec::with_capacity(sort_exprs.len());
        let mut sort_scan_indices: Vec<usize> = Vec::with_capacity(sort_exprs.len());

        for se in &sort_exprs {
            let col = (se.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            let scan_idx = col.index();
            let field = scan_schema.fields().get(scan_idx)?;
            let dt = field.data_type();
            if !is_supported_sort_type(dt) {
                return None;
            }
            let narrow_idx = if let Some(pos) = narrow_scan_cols.iter().position(|&c| c == scan_idx)
            {
                pos
            } else {
                let pos = narrow_scan_cols.len();
                narrow_scan_cols.push(scan_idx);
                narrow_types.push(dt.clone());
                pos
            };
            sort_narrow_indices.push(narrow_idx);
            sort_options.push(se.options);
            sort_scan_indices.push(scan_idx);
        }

        let leading_field_id = scan_schema
            .fields()
            .get(sort_scan_indices[0])
            .and_then(|f| f.metadata().get("PARQUET:field_id"))
            .and_then(|raw| raw.parse::<u32>().ok());
        let leading_col_name = scan_schema.field(sort_scan_indices[0]).name().clone();

        // Check if every projected output column is covered by a sort key (skip Phase 2!).
        let mut direct_map = Vec::with_capacity(output_col_indices.len());
        let mut can_skip_phase2 = true;
        for &scan_idx in &output_col_indices {
            if let Some(sort_pos) = sort_scan_indices.iter().position(|&s| s == scan_idx) {
                direct_map.push(sort_pos);
            } else {
                can_skip_phase2 = false;
                break;
            }
        }
        let direct_emit_map = can_skip_phase2.then_some(direct_map);

        // Build Phase 1 narrow projection: `[sort_cols...]` when direct-emitting
        // (Phase 2 is skipped so row indices are never needed), or
        // `[sort_cols..., row_index()]` when Phase 2 late materialization runs.
        let mut proj_exprs: Vec<ProjectionExpr> =
            Vec::with_capacity(narrow_scan_cols.len() + usize::from(direct_emit_map.is_none()));
        for &scan_idx in &narrow_scan_cols {
            let field = scan_schema.field(scan_idx);
            proj_exprs.push(ProjectionExpr::new(
                Arc::new(Column::new(field.name(), scan_idx)),
                field.name().clone(),
            ));
        }
        if direct_emit_map.is_none() {
            proj_exprs.push(ProjectionExpr::new(
                vortex_datafusion::row_index(),
                ROW_INDEX_COL_NAME,
            ));
        }
        let narrow_proj = ProjectionExprs::from(proj_exprs);
        let phase1_file_source = vortex_source.try_pushdown_projection(&narrow_proj).ok()??;
        let phase1_source = phase1_file_source.downcast_ref::<VortexSource>()?.clone();

        let mut phase1_config = file_scan_config.clone();
        phase1_config.file_source = Arc::new(phase1_source.clone());

        // Build predicate-free Phase 2 source projected strictly to the output columns.
        let base_phase2_source = vortex_source.without_predicates();
        let is_varlen_or_nested = |dt: &DataType| {
            matches!(
                dt,
                DataType::Utf8
                    | DataType::LargeUtf8
                    | DataType::Utf8View
                    | DataType::Binary
                    | DataType::LargeBinary
                    | DataType::BinaryView
            ) || (!matches!(dt, DataType::Boolean | DataType::FixedSizeBinary(_))
                && dt.primitive_width().is_none())
        };
        let (phase2_source, phase2_config, phase2_col_remap, phase2_varlen_col_names) =
            if has_folded_projection && direct_emit_map.is_none() {
                let mut unique_out_scan_cols: Vec<usize> =
                    Vec::with_capacity(output_col_indices.len());
                let mut remap: Vec<usize> = Vec::with_capacity(output_col_indices.len());
                for &scan_idx in &output_col_indices {
                    let pos = if let Some(existing) =
                        unique_out_scan_cols.iter().position(|&c| c == scan_idx)
                    {
                        existing
                    } else {
                        let p = unique_out_scan_cols.len();
                        unique_out_scan_cols.push(scan_idx);
                        p
                    };
                    remap.push(pos);
                }
                let varlen_names: Vec<String> = unique_out_scan_cols
                    .iter()
                    .filter_map(|&scan_idx| {
                        let field = scan_schema.field(scan_idx);
                        is_varlen_or_nested(field.data_type()).then(|| field.name().clone())
                    })
                    .collect();
                let p2_exprs: Vec<ProjectionExpr> = unique_out_scan_cols
                    .iter()
                    .map(|&scan_idx| {
                        let field = scan_schema.field(scan_idx);
                        ProjectionExpr::new(
                            Arc::new(Column::new(field.name(), scan_idx)),
                            field.name().clone(),
                        )
                    })
                    .collect();
                let p2_proj = ProjectionExprs::from(p2_exprs);
                let p2_file_source = base_phase2_source
                    .try_pushdown_projection(&p2_proj)
                    .ok()??;
                let p2_source = p2_file_source.downcast_ref::<VortexSource>()?.clone();
                let mut p2_config = file_scan_config.clone();
                p2_config.file_source = Arc::new(p2_source.clone());
                (
                    p2_source,
                    p2_config,
                    Some(remap),
                    Arc::<[String]>::from(varlen_names),
                )
            } else {
                let varlen_names: Vec<String> = output_schema
                    .fields()
                    .iter()
                    .filter(|field| is_varlen_or_nested(field.data_type()))
                    .map(|field| field.name().clone())
                    .collect();
                let mut p2_config = file_scan_config.clone();
                p2_config.file_source = Arc::new(base_phase2_source.clone());
                (
                    base_phase2_source,
                    p2_config,
                    None,
                    Arc::<[String]>::from(varlen_names),
                )
            };

        // Preserve only the leading prefix of `sort_exprs` still present in `output_schema`.
        let output_ordering = if has_folded_projection {
            let mut remapped_sort = Vec::with_capacity(sort_exprs.len());
            for (se, &scan_idx) in sort_exprs.iter().zip(&sort_scan_indices) {
                if let Some(out_pos) = output_col_indices.iter().position(|&c| c == scan_idx) {
                    let out_name = output_schema.field(out_pos).name();
                    remapped_sort.push(PhysicalSortExpr::new(
                        Arc::new(Column::new(out_name, out_pos)),
                        se.options,
                    ));
                } else {
                    break;
                }
            }
            LexOrdering::new(remapped_sort)
        } else {
            Some(sort_exprs.clone())
        };

        let eq_props = match &output_ordering {
            Some(ord) => {
                EquivalenceProperties::new_with_orderings(Arc::clone(&output_schema), [ord.clone()])
            }
            None => EquivalenceProperties::new(Arc::clone(&output_schema)),
        };
        let properties = Arc::new(PlanProperties::new(
            eq_props,
            Partitioning::UnknownPartitioning(1),
            EmissionType::Final,
            Boundedness::Bounded,
        ));

        let spec = Arc::new(TopKScanSpec {
            file_scan_config,
            phase1_source,
            phase1_config,
            phase2_source,
            phase2_config,
            phase2_col_remap,
            phase2_varlen_col_names,
            output_schema,
            sort_exprs,
            output_ordering,
            sort_options: Arc::from(sort_options),
            sort_narrow_indices,
            narrow_types,
            leading_field_id,
            leading_col_name,
            direct_emit_map,
            skip,
            fetch,
        });

        Some(Self {
            spec,
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: None,
            #[cfg(test)]
            phase2_started: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Returns a handle to the test-only Phase 2 entry signal so tests can
    /// arm Phase-2-specific overlap barriers and park gates strictly after
    /// Phase 1 finishes.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn phase2_started_signal(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.phase2_started)
    }

    /// Returns the underlying [`FileScanConfig`] so `OracleQueryScanStats`
    /// captures scan telemetry identically to `DataSourceExec`.
    #[must_use]
    pub(crate) fn file_scan_config(&self) -> &FileScanConfig {
        &self.spec.file_scan_config
    }

    /// Returns `true` when all output columns are covered by the sort keys and
    /// Phase 2 late materialization is skipped completely.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn skips_phase2(&self) -> bool {
        self.spec.direct_emit_map.is_some()
    }

    /// Executes Phase 1 (parallel narrow Top-K scan with `heap_limit = skip + fetch`)
    /// and Phase 2 (late materialization of `[skip..skip + fetch]` winning rows,
    /// skipped when `fetch == 0` or `direct_emit_map` covers all projected columns).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if object-store resolution, Vortex scan
    /// execution, memory reservation, or Phase 2 batch interleaving fails.
    async fn run_top_k(
        spec: Arc<TopKScanSpec>,
        context: Arc<TaskContext>,
        metrics: ExecutionPlanMetricsSet,
        #[cfg(test)] phase2_started: Arc<AtomicBool>,
    ) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
        let diag_enabled = work_diagnostics_enabled();
        let payload_rows_metric = diag_enabled
            .then(|| MetricBuilder::new(&metrics).counter(TOPK_PAYLOAD_ROWS_GATHERED_METRIC, 0));
        let phase2_selected_rows_metric = diag_enabled
            .then(|| MetricBuilder::new(&metrics).counter(TOPK_PHASE2_SELECTED_ROWS_METRIC, 0));
        let granules_pruned_metric = diag_enabled
            .then(|| MetricBuilder::new(&metrics).counter(TOPK_GRANULES_PRUNED_METRIC, 0));
        let granules_claimed_metric = diag_enabled
            .then(|| MetricBuilder::new(&metrics).counter(TOPK_GRANULES_CLAIMED_METRIC, 0));
        let substrate = TopKSubstrateMetrics {
            files_opened: MetricBuilder::new(&metrics).counter(FILES_OPENED_METRIC, 0),
            scans_built: MetricBuilder::new(&metrics).counter(SCANS_BUILT_METRIC, 0),
            segments_scanned: MetricBuilder::new(&metrics).counter(SEGMENTS_SCANNED_METRIC, 0),
            bytes_read: MetricBuilder::new(&metrics).counter(BYTES_READ_METRIC, 0),
            scan_schedule_ns: diag_enabled
                .then(|| MetricBuilder::new(&metrics).counter(SCAN_SCHEDULE_NS_METRIC, 0)),
            decode_ns: diag_enabled
                .then(|| MetricBuilder::new(&metrics).counter(DECODE_NS_METRIC, 0)),
        };
        if diag_enabled {
            let _ = MetricBuilder::new(&metrics).counter(GENERIC_DECODE_SPANS_METRIC, 0);
        }

        // `LIMIT 0`: zero files opened, zero payload rows gathered.
        if spec.fetch == 0 {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }

        let pool = context.memory_pool();
        let attempt_cancel = crate::oracle::bindings::bindings_for_task(&context)
            .ok()
            .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()));
        let worker_cancel = attempt_cancel
            .as_ref()
            .map_or_else(CancellationToken::new, CancellationToken::child_token);
        let _worker_cancel_guard = CancelOnDropGuard(worker_cancel.clone());
        let phase2_cancel = attempt_cancel
            .as_ref()
            .map_or_else(CancellationToken::new, CancellationToken::child_token);
        let _phase2_cancel_guard = CancelOnDropGuard(phase2_cancel.clone());
        crate::oracle::vortex_scan::bind_source_attempt_context(
            &spec.phase1_source,
            Some(worker_cancel.clone()),
            Some(Arc::clone(pool)),
        );
        crate::oracle::vortex_scan::bind_source_attempt_context(
            &spec.phase2_source,
            Some(phase2_cancel.clone()),
            Some(Arc::clone(pool)),
        );
        let decoded_onpair_cache = context
            .session_config()
            .get_extension::<DecodedOnPairCache>();
        let object_store = context
            .runtime_env()
            .object_store(&spec.file_scan_config.object_store_url)?;
        let target_partitions = context.session_config().target_partitions().max(1);

        // Pre-admit scheduling morsel vectors and deduplication tables against
        // `FusedReservation` BEFORE allocating or populating them.
        let schedule_start = substrate
            .scan_schedule_ns
            .as_ref()
            .map(|_| std::time::Instant::now());
        let (total_raw_files, raw_sched_bytes) =
            estimate_raw_schedule_bytes(&spec.file_scan_config);
        if total_raw_files == 0 {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }
        let mut sched_res = FusedReservation::new("VortexTopKScanExec[morsel_schedule]", pool);
        sched_res.sync_exact(raw_sched_bytes)?;

        // Deduplicate physical files across file_groups/ranges for Phase 2 and share one
        // query-scoped `ScanCache` per physical file across its Phase 1 morsels.
        // Coalesce repartitioned contiguous `0..size` byte-range slices back into
        // unsliced `PartitionedFile`s (`range: None`) so Option-A ZoneWalk and
        // `Zoned` granule pruning unlock on repartitioned scans without widening
        // any partial genuine byte-range subsets.
        let coalesced_files = coalesce_full_file_ranges(&spec.file_scan_config.file_groups);
        let mut unique_files: Vec<PartitionedFile> = Vec::with_capacity(coalesced_files.len());
        let mut file_caches: Vec<vortex::layout::scan::v2::ScanCache> =
            Vec::with_capacity(coalesced_files.len());
        let mut path_to_idx: HashMap<String, u32> = HashMap::with_capacity(coalesced_files.len());
        let mut raw_morsels: Vec<TopKMorsel> = Vec::with_capacity(coalesced_files.len());
        for (group_idx, mut morsel_file) in coalesced_files {
            let loc = morsel_file.object_meta.location.to_string();
            let file_idx = if let Some(&idx) = path_to_idx.get(&loc) {
                idx
            } else {
                let idx = u32::try_from(unique_files.len())
                    .map_err(|_| DataFusionError::Execution("file count exceeds u32".to_owned()))?;
                let mut clean = morsel_file.clone();
                clean.range = None;
                let _ = std::mem::take(&mut clean.extensions);
                unique_files.push(clean);
                file_caches.push(vortex::layout::scan::v2::ScanCache::with_retained_bytes(0));
                path_to_idx.insert(loc, idx);
                idx
            };
            morsel_file
                .extensions
                .insert(file_caches[file_idx as usize].clone());
            raw_morsels.push(TopKMorsel {
                group_idx,
                file: morsel_file,
                file_idx,
                granule_stats: None,
                ordered_prunable: false,
                granule_count: 1,
            });
        }

        if raw_morsels.is_empty() {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }

        // Option-A ZoneWalk: when the leading sort column has a known Iceberg
        // field ID and at least one unsliced part carries `PartSortEvidence`
        // with a `PreparedFileIndex`, order eligible granules by best leading
        // bound and slice each granule via `VortexAccessPlan::with_row_range`.
        // Outside ZoneWalk, split coarse `PartitionedFile`s via `MorselScheduler`
        // so a single large file runs in parallel across `target_partitions`.
        let mut opened_files: Vec<Option<Arc<vortex::file::VortexFile>>> =
            vec![None; unique_files.len()];
        let opened_file_flags: Arc<Vec<AtomicBool>> = Arc::new(
            (0..unique_files.len())
                .map(|_| AtomicBool::new(false))
                .collect(),
        );
        let unique_files_owned_bytes: usize = unique_files
            .iter()
            .map(partitioned_file_owned_bytes)
            .fold(0_usize, usize::saturating_add);
        let unique_files_bytes = unique_files
            .capacity()
            .saturating_mul(size_of::<PartitionedFile>())
            .saturating_add(unique_files_owned_bytes);
        let mut retained_file_handles_bytes = unique_files_bytes
            .saturating_add(
                opened_files
                    .capacity()
                    .saturating_mul(size_of::<Option<Arc<vortex::file::VortexFile>>>()),
            )
            .saturating_add(
                opened_file_flags
                    .capacity()
                    .saturating_mul(size_of::<AtomicBool>()),
            );
        let (scheduled_morsels, scheduled_owned_bytes): (Vec<TopKMorsel>, usize) =
            if let Some(leading_field_id) = spec.leading_field_id
                && raw_morsels.iter().any(|m| {
                    m.file.range.is_none()
                        && m.file.extensions.get::<VortexAccessPlan>().is_none()
                        && m.file
                            .extensions
                            .get::<PartSortEvidence>()
                            .is_some_and(|ev| ev.prepared_index.is_some())
                })
            {
                let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
                let primary_opts = spec.sort_options[0];
                let (est_planned_granules, est_expanded_owned_bytes) =
                    raw_morsels
                        .iter()
                        .fold((0_usize, 0_usize), |(granules, owned), m| {
                            let count = if m.file.range.is_none()
                                && m.file.extensions.get::<VortexAccessPlan>().is_none()
                                && let Some(ev) = m.file.extensions.get::<PartSortEvidence>()
                                && let Some(idx) = &ev.prepared_index
                                && let Some(col) =
                                    idx.columns.iter().find(|c| c.col_id == leading_field_id)
                            {
                                col.granules.len().max(1)
                            } else {
                                1
                            };
                            let file_owned = partitioned_file_owned_bytes(&m.file);
                            (
                                granules.saturating_add(count),
                                owned.saturating_add(count.saturating_mul(file_owned)),
                            )
                        });
                let zone_walk_transient_bytes = raw_morsels
                    .len()
                    .saturating_mul(size_of::<PartSortEvidence>())
                    .saturating_add(est_planned_granules.saturating_mul(
                        size_of::<PlannedGranule>().saturating_add(size_of::<TopKMorsel>()),
                    ))
                    .saturating_add(est_expanded_owned_bytes);
                sched_res.sync_exact(raw_sched_bytes.saturating_add(zone_walk_transient_bytes))?;
                let parts: Vec<PartSortEvidence> = raw_morsels
                    .iter()
                    .map(|m| {
                        if m.file.range.is_none()
                            && m.file.extensions.get::<VortexAccessPlan>().is_none()
                            && let Some(ev) = m.file.extensions.get::<PartSortEvidence>()
                        {
                            ev.clone()
                        } else {
                            PartSortEvidence {
                                sort_columns: Vec::new(),
                                prepared_index: None,
                            }
                        }
                    })
                    .collect();
                let planned =
                    plan_option_a_granule_order(&parts, leading_field_id, primary_dt, primary_opts);
                let planned_owned_bytes: usize = planned
                    .iter()
                    .map(|pg| partitioned_file_owned_bytes(&raw_morsels[pg.part_idx].file))
                    .fold(0_usize, usize::saturating_add);
                let actual_expanded_bytes = planned
                    .len()
                    .saturating_mul(size_of::<TopKMorsel>())
                    .saturating_add(planned_owned_bytes);
                sched_res.sync_exact(
                    raw_sched_bytes
                        .saturating_add(
                            parts
                                .capacity()
                                .saturating_mul(size_of::<PartSortEvidence>()),
                        )
                        .saturating_add(
                            planned
                                .capacity()
                                .saturating_mul(size_of::<PlannedGranule>()),
                        )
                        .saturating_add(actual_expanded_bytes),
                )?;
                let mut expanded = Vec::with_capacity(planned.len());
                let mut expanded_owned_bytes = 0_usize;
                for pg in planned {
                    let base = &raw_morsels[pg.part_idx];
                    if pg.eligible_sorted
                        && let Some((start, end)) = pg.row_range
                    {
                        if start >= end {
                            continue;
                        }
                        let granule_stats = parts[pg.part_idx]
                            .prepared_index
                            .as_ref()
                            .and_then(|idx| {
                                idx.columns
                                    .iter()
                                    .find(|col| col.col_id == leading_field_id)
                            })
                            .and_then(|col| col.granules.get(pg.granule_idx))
                            .cloned();
                        let ordered_prunable =
                            pg.best_possible.is_some() && granule_stats.is_some();
                        let mut file = base.file.clone();
                        file.extensions
                            .insert(VortexAccessPlan::default().with_row_range(start..end));
                        expanded_owned_bytes = expanded_owned_bytes
                            .saturating_add(partitioned_file_owned_bytes(&file));
                        expanded.push(TopKMorsel {
                            group_idx: base.group_idx,
                            file,
                            file_idx: base.file_idx,
                            granule_stats,
                            ordered_prunable,
                            granule_count: 1,
                        });
                    } else {
                        expanded_owned_bytes = expanded_owned_bytes
                            .saturating_add(partitioned_file_owned_bytes(&base.file));
                        expanded.push(base.clone());
                    }
                }
                (expanded, expanded_owned_bytes)
            } else {
                let scheduler = MorselScheduler::try_new_reserved(
                    &spec.file_scan_config,
                    target_partitions,
                    0,
                    &mut sched_res,
                )?;
                let scheduler_bytes =
                    MorselScheduler::estimated_bytes(&spec.file_scan_config, target_partitions);
                let live_base_bytes = raw_sched_bytes.saturating_add(scheduler_bytes);
                let max_morsel_owned_bytes = raw_morsels
                    .iter()
                    .map(|m| partitioned_file_owned_bytes(&m.file))
                    .max()
                    .unwrap_or(0);
                let (split_morsels, split_owned_bytes) = expand_split_morsels(
                    &scheduler,
                    &path_to_idx,
                    live_base_bytes,
                    max_morsel_owned_bytes,
                    &mut sched_res,
                )?;
                drop(scheduler);
                let caller_live_bytes = raw_sched_bytes
                    .saturating_add(
                        split_morsels
                            .capacity()
                            .saturating_mul(size_of::<TopKMorsel>()),
                    )
                    .saturating_add(split_owned_bytes);
                let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
                let primary_opts = spec.sort_options[0];
                let has_predicate = spec.phase1_source.predicate().is_some();
                if let Some((zoned_morsels, zoned_owned_bytes, pre_pruned_granules)) =
                    try_expand_zoned_granule_morsels(
                        &raw_morsels,
                        spec.phase1_source.vortex_session(),
                        &object_store,
                        &spec.leading_col_name,
                        primary_dt,
                        primary_opts,
                        spec.heap_limit(),
                        has_predicate,
                        caller_live_bytes,
                        &mut sched_res,
                        Some(&mut opened_files),
                        &worker_cancel,
                    )
                    .await?
                {
                    if pre_pruned_granules > 0
                        && let Some(counter) = &granules_pruned_metric
                    {
                        counter.add(pre_pruned_granules);
                    }
                    drop(split_morsels);
                    (zoned_morsels, zoned_owned_bytes)
                } else {
                    (split_morsels, split_owned_bytes)
                }
            };
        drop(raw_morsels);
        drop(file_caches);
        drop(path_to_idx);
        let opened_files_retained_bytes: usize = opened_files
            .iter()
            .flatten()
            .map(|vxf| retained_vortex_file_bytes(vxf))
            .fold(0_usize, usize::saturating_add);
        let morsels_sched_bytes = scheduled_morsels
            .capacity()
            .saturating_mul(size_of::<TopKMorsel>())
            .saturating_add(scheduled_owned_bytes);
        let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
        let worker_headroom_bytes = spec
            .heap_limit()
            .saturating_add(1)
            .saturating_mul(std::mem::size_of::<HeapEntry>())
            .saturating_add(TopKPrimaryScratch::required_bytes_for_data_type(primary_dt))
            .saturating_mul(target_partitions.saturating_add(1));
        if opened_files_retained_bytes > 0
            && sched_res
                .sync_exact(
                    retained_file_handles_bytes
                        .saturating_add(opened_files_retained_bytes)
                        .saturating_add(morsels_sched_bytes)
                        .saturating_add(worker_headroom_bytes),
                )
                .is_ok()
        {
            retained_file_handles_bytes =
                retained_file_handles_bytes.saturating_add(opened_files_retained_bytes);
            sched_res
                .sync_exact(retained_file_handles_bytes.saturating_add(morsels_sched_bytes))?;
        } else {
            // Tight Phase-1 memory ceiling: drop optional retained `VortexFile`
            // footers so Phase-1 workers retain full heap + tile scratch headroom.
            opened_files.fill(None);
            sched_res
                .sync_exact(retained_file_handles_bytes.saturating_add(morsels_sched_bytes))?;
        }
        if let (Some(start), Some(counter)) = (schedule_start, substrate.scan_schedule_ns.as_ref())
        {
            counter.add(usize::try_from(start.elapsed().as_nanos()).unwrap_or(usize::MAX));
        }

        if scheduled_morsels.is_empty() {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }

        let enable_cross_worker = target_partitions > 1 && spec.phase1_source.predicate().is_some();
        let (phase1_scan, shared_bound) = build_phase1_scan_and_shared_bound(
            &spec,
            if enable_cross_worker {
                target_partitions.saturating_add(1)
            } else {
                0
            },
            &worker_cancel,
            pool,
        );
        let shared_dicts = Arc::new(SharedProbeDictCache::new(
            pool,
            decoded_onpair_cache,
            Some(worker_cancel.clone()),
        ));
        let needed_cols: Arc<[usize]> = if spec.direct_emit_map.is_some() {
            Arc::from((0..spec.narrow_types.len()).collect::<Vec<_>>())
        } else {
            Arc::from((0..=spec.narrow_types.len()).collect::<Vec<_>>())
        };

        // Pre-admit the global merge heap BEFORE running startup or spawning
        // Phase 1 workers so an early OOM failure never leaves detached workers
        // running.
        let heap_limit = spec.heap_limit();
        let mut global_res = FusedReservation::new("VortexTopKScanExec[global_heap]", pool);
        let initial_global_backing = heap_limit
            .saturating_add(1)
            .saturating_mul(std::mem::size_of::<HeapEntry>());
        global_res.sync_exact(initial_global_backing)?;
        let mut global_heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(heap_limit + 1);
        let mut global_bytes = 0usize;

        let prepared_tiles_metric = work_diagnostics_enabled()
            .then(|| MetricBuilder::new(&metrics).counter("prepared_tiles_consumed", 0));

        let mut total_granules_claimed = 0usize;
        let mut remaining_morsels = scheduled_morsels;
        let mut remaining_owned_bytes = scheduled_owned_bytes;

        // Startup 1-granule bound-establishment width policy: when ordered zone
        // stats lead the walk and multiple workers would be spawned, run one
        // bounded granule first to establish a tight initial Top-K bound and
        // prune strictly worse tail granules BEFORE widening to parallel
        // workers.
        let use_startup_bound = target_partitions > 1
            && remaining_morsels.len() > 1
            && remaining_morsels[0].ordered_prunable;
        if use_startup_bound {
            let tail_count = remaining_morsels.len().saturating_sub(1);
            sched_res.sync_exact(
                retained_file_handles_bytes
                    .saturating_add(
                        remaining_morsels
                            .capacity()
                            .saturating_mul(size_of::<TopKMorsel>()),
                    )
                    .saturating_add(tail_count.saturating_mul(size_of::<TopKMorsel>()))
                    .saturating_add(size_of::<std::sync::Mutex<Option<TopKMorsel>>>())
                    .saturating_add(remaining_owned_bytes),
            )?;
            let mut iter = remaining_morsels.into_iter();
            let first_morsel = iter.next().expect("remaining_morsels.len() > 1");
            let mut tail_morsels: Vec<TopKMorsel> = iter.collect();
            sched_res.sync_exact(
                retained_file_handles_bytes
                    .saturating_add(
                        tail_morsels
                            .capacity()
                            .saturating_mul(size_of::<TopKMorsel>()),
                    )
                    .saturating_add(size_of::<std::sync::Mutex<Option<TopKMorsel>>>())
                    .saturating_add(remaining_owned_bytes),
            )?;

            let startup_morsels = Arc::new(vec![std::sync::Mutex::new(Some(first_morsel))]);
            let startup_cursor = Arc::new(AtomicUsize::new(0));
            let startup_stop = Arc::new(AtomicBool::new(false));
            let (startup_entries, startup_bytes, startup_res) = run_phase1_worker(
                Arc::clone(&spec),
                Arc::clone(&phase1_scan),
                0,
                startup_morsels,
                startup_cursor,
                startup_stop,
                Arc::clone(&object_store),
                Arc::clone(&needed_cols),
                Arc::clone(pool),
                Arc::clone(&shared_dicts),
                Arc::clone(&shared_bound),
                granules_pruned_metric.clone(),
                prepared_tiles_metric.clone(),
                Arc::clone(&opened_file_flags),
                substrate.clone(),
                worker_cancel.clone(),
            )
            .await?;
            total_granules_claimed = total_granules_claimed.saturating_add(1);
            merge_worker_entries_into_global_heap(
                startup_entries,
                startup_bytes,
                startup_res,
                heap_limit,
                &mut global_heap,
                &mut global_bytes,
                &mut global_res,
                &shared_bound,
            )?;

            if let Some(first_pruned_idx) = tail_morsels.iter().position(|m| {
                m.ordered_prunable
                    && can_prune_morsel_by_bounds(m, &spec, &global_heap, &shared_bound)
            }) {
                let pruned_tail: usize = tail_morsels[first_pruned_idx..]
                    .iter()
                    .map(|m| m.granule_count)
                    .sum();
                if let Some(counter) = &granules_pruned_metric {
                    counter.add(pruned_tail);
                }
                tail_morsels.truncate(first_pruned_idx);
            }
            remaining_morsels = tail_morsels;
            remaining_owned_bytes = morsels_owned_bytes(&remaining_morsels);
            sched_res.sync_exact(
                retained_file_handles_bytes
                    .saturating_add(
                        remaining_morsels
                            .capacity()
                            .saturating_mul(size_of::<TopKMorsel>()),
                    )
                    .saturating_add(remaining_owned_bytes),
            )?;
        }

        if !remaining_morsels.is_empty() {
            let morsel_count = remaining_morsels.len();
            sched_res.sync_exact(
                retained_file_handles_bytes
                    .saturating_add(
                        remaining_morsels
                            .capacity()
                            .saturating_mul(size_of::<TopKMorsel>()),
                    )
                    .saturating_add(
                        morsel_count
                            .saturating_mul(size_of::<std::sync::Mutex<Option<TopKMorsel>>>()),
                    )
                    .saturating_add(remaining_owned_bytes),
            )?;
            let morsels: Vec<std::sync::Mutex<Option<TopKMorsel>>> = remaining_morsels
                .into_iter()
                .map(|m| std::sync::Mutex::new(Some(m)))
                .collect();
            sched_res.sync_exact(
                retained_file_handles_bytes
                    .saturating_add(
                        morsels
                            .capacity()
                            .saturating_mul(size_of::<std::sync::Mutex<Option<TopKMorsel>>>()),
                    )
                    .saturating_add(remaining_owned_bytes),
            )?;
            let worker_count = target_partitions.min(morsel_count);
            let morsels = Arc::new(morsels);
            let cursor = Arc::new(AtomicUsize::new(0));
            let stop_claiming = Arc::new(AtomicBool::new(false));

            // Structured cancellation: on early error or query cancellation, the
            // merge cleanup below cancels `worker_cancel`, aborts, and drains all
            // sibling Phase 1 workers.
            let mut join_set = tokio::task::JoinSet::new();
            for worker_slot in 1..=worker_count {
                let spec_w = Arc::clone(&spec);
                let scan_w = Arc::clone(&phase1_scan);
                let morsels_w = Arc::clone(&morsels);
                let cursor_w = Arc::clone(&cursor);
                let stop_w = Arc::clone(&stop_claiming);
                let store_w = Arc::clone(&object_store);
                let needed_w = Arc::clone(&needed_cols);
                let pool_w = Arc::clone(pool);
                let shared_dicts_w = Arc::clone(&shared_dicts);
                let bound_w = Arc::clone(&shared_bound);
                let pruned_w = granules_pruned_metric.clone();
                let prepared_w = prepared_tiles_metric.clone();
                let opened_flags_w = Arc::clone(&opened_file_flags);
                let substrate_w = substrate.clone();
                let cancel_w = worker_cancel.clone();
                join_set.spawn(async move {
                    run_phase1_worker(
                        spec_w,
                        scan_w,
                        worker_slot,
                        morsels_w,
                        cursor_w,
                        stop_w,
                        store_w,
                        needed_w,
                        pool_w,
                        shared_dicts_w,
                        bound_w,
                        pruned_w,
                        prepared_w,
                        opened_flags_w,
                        substrate_w,
                        cancel_w,
                    )
                    .await
                });
            }

            // Merge per-worker bounded heaps into one global Top-K heap sized to `skip + fetch`.
            // Ownership of each moved entry's key allocation transfers from `worker_res`
            // to `global_res` one entry at a time so moving winners never double-charges.
            let merge_result: DataFusionResult<()> = async {
                while let Some(joined) = join_set.join_next().await {
                    let (worker_entries, worker_heap_bytes, worker_res) =
                        joined.map_err(|e| {
                            DataFusionError::Execution(format!("top-k worker join error: {e}"))
                        })??;
                    merge_worker_entries_into_global_heap(
                        worker_entries,
                        worker_heap_bytes,
                        worker_res,
                        heap_limit,
                        &mut global_heap,
                        &mut global_bytes,
                        &mut global_res,
                        &shared_bound,
                    )?;
                }
                Ok(())
            }
            .await;
            if let Err(err) = merge_result {
                worker_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(err);
            }

            let claimed_parallel = cursor.load(AtomicOrdering::Acquire).min(morsel_count);
            total_granules_claimed = total_granules_claimed.saturating_add(claimed_parallel);
            if stop_claiming.load(AtomicOrdering::Acquire) {
                let tail_skipped: usize = morsels[claimed_parallel..]
                    .iter()
                    .filter_map(|slot| {
                        slot.lock()
                            .ok()
                            .and_then(|g| g.as_ref().map(|m| m.granule_count))
                    })
                    .sum();
                if tail_skipped > 0
                    && let Some(counter) = &granules_pruned_metric
                {
                    counter.add(tail_skipped);
                }
            }
        }

        if let Some(counter) = &granules_claimed_metric {
            counter.add(total_granules_claimed);
        }
        // Phase 1 morsel slots are dropped; keep `unique_files`, `opened_files`,
        // and `opened_file_flags` charged until Phase 2 compacts to winning files
        // (or direct-emit drops them).
        sched_res.sync_exact(retained_file_handles_bytes)?;

        let all_winners = global_heap.into_sorted_vec();
        let winners_total = global_bytes.saturating_add(
            all_winners
                .capacity()
                .saturating_mul(std::mem::size_of::<HeapEntry>()),
        );
        global_res.sync_exact(winners_total)?;

        if all_winners.len() <= spec.skip {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }
        let winners = &all_winners[spec.skip..];
        if winners.is_empty() {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }

        // Skip Phase 2 when projected_cols ⊆ sort_cols!
        if let Some(direct_map) = &spec.direct_emit_map {
            drop(opened_files);
            drop(opened_file_flags);
            drop(unique_files);
            drop(sched_res);
            let mut emit_res = FusedReservation::new("VortexTopKScanExec[direct_emit]", pool);
            let est_bytes = estimate_direct_emit_bytes(winners, direct_map, &spec.output_schema);
            emit_res.sync_exact(est_bytes)?;
            let batch = emit_direct_from_winners(winners, direct_map, &spec.output_schema)?;
            emit_res.sync_exact(batch.get_array_memory_size())?;
            drop(all_winners);
            drop(global_res);
            return Ok((batch, Some(emit_res)));
        }

        // Phase 2: pre-admit and sort winning `(file_idx, row_idx, rank_pos)`
        // requests by `(file_idx, row_idx)`, group by touched physical file,
        // and gather ONLY the `<= fetch` winning rows in `[skip..skip + fetch]`
        // concurrently (bounded by `target_partitions`).
        #[cfg(test)]
        phase2_started.store(true, AtomicOrdering::Release);
        check_cancelled(Some(&phase2_cancel))?;
        let winners_len = winners.len();
        let mut phase2_res = FusedReservation::new("VortexTopKScanExec[phase2_fetch]", pool);
        let requests_bytes = winners_len.saturating_mul(size_of::<(u32, u64, usize)>());
        phase2_res.sync_exact(requests_bytes)?;
        let mut requests: Vec<(u32, u64, usize)> = Vec::with_capacity(winners_len);
        for (rank_pos, entry) in winners.iter().enumerate() {
            requests.push((entry.file_idx, entry.row_idx, rank_pos));
        }
        drop(all_winners);
        drop(global_res);
        requests.sort_unstable_by_key(|&(file_idx, row_idx, _)| (file_idx, row_idx));

        // Count distinct touched files in one zero-allocation pass so we can
        // pre-admit `file_tasks` and all per-file `row_ranks` buffers BEFORE
        // allocating them.
        let mut num_files = 0usize;
        let mut scan_pos = 0usize;
        while scan_pos < requests.len() {
            let file_idx = requests[scan_pos].0;
            num_files += 1;
            while scan_pos < requests.len() && requests[scan_pos].0 == file_idx {
                scan_pos += 1;
            }
        }
        let file_tasks_vec_bytes = num_files.saturating_mul(size_of::<Phase2FileTask>());
        let all_row_ranks_bytes = winners_len.saturating_mul(size_of::<(u64, usize)>());
        let tasks_bytes = file_tasks_vec_bytes.saturating_add(all_row_ranks_bytes);
        phase2_res.sync_exact(requests_bytes.saturating_add(tasks_bytes))?;

        // Pre-admit compacted winning-handle vectors on `sched_res` BEFORE
        // allocating them while originals are still live, then drop originals
        // and shrink `sched_res` to exact winning-file bytes.
        let compaction_vecs_bytes = unique_files
            .len()
            .saturating_mul(size_of::<Option<PartitionedFile>>())
            .saturating_add(
                num_files.saturating_mul(
                    size_of::<PartitionedFile>()
                        .saturating_add(size_of::<Option<Arc<vortex::file::VortexFile>>>())
                        .saturating_add(size_of::<AtomicBool>()),
                ),
            );
        sched_res.sync_exact(retained_file_handles_bytes.saturating_add(compaction_vecs_bytes))?;

        let mut file_tasks: Vec<Phase2FileTask> = Vec::with_capacity(num_files);
        let mut winning_files: Vec<PartitionedFile> = Vec::with_capacity(num_files);
        let mut winning_opened: Vec<Option<Arc<vortex::file::VortexFile>>> =
            Vec::with_capacity(num_files);
        let mut winning_flags: Vec<AtomicBool> = Vec::with_capacity(num_files);
        let mut unique_files_opt: Vec<Option<PartitionedFile>> =
            unique_files.into_iter().map(Some).collect();
        let mut req_pos = 0usize;
        while req_pos < requests.len() {
            let file_idx = requests[req_pos].0;
            let start = req_pos;
            while req_pos < requests.len() && requests[req_pos].0 == file_idx {
                req_pos += 1;
            }
            let win_idx = winning_files.len();
            let f_idx = file_idx as usize;
            winning_files.push(
                unique_files_opt[f_idx]
                    .take()
                    .expect("distinct winning file_idx"),
            );
            winning_opened.push(opened_files[f_idx].take());
            winning_flags.push(AtomicBool::new(
                opened_file_flags[f_idx].load(AtomicOrdering::Acquire),
            ));
            let mut row_ranks = Vec::with_capacity(req_pos - start);
            for &(_, row_idx, rank_pos) in &requests[start..req_pos] {
                row_ranks.push((row_idx, rank_pos));
            }
            file_tasks.push(Phase2FileTask { win_idx, row_ranks });
        }
        // Immediately drop all non-winning files' handles and `VortexFile`
        // footers before Phase 2 starts, then bind `sched_res` (synced to exact
        // winning-file retained bytes) into `Phase2FileHandles` so handles
        // always drop BEFORE the reservation.
        drop(unique_files_opt);
        drop(opened_files);
        drop(opened_file_flags);
        let winning_handles_bytes = winning_files
            .capacity()
            .saturating_mul(size_of::<PartitionedFile>())
            .saturating_add(
                winning_files
                    .iter()
                    .map(partitioned_file_owned_bytes)
                    .fold(0_usize, usize::saturating_add),
            )
            .saturating_add(
                winning_opened
                    .capacity()
                    .saturating_mul(size_of::<Option<Arc<vortex::file::VortexFile>>>()),
            )
            .saturating_add(
                winning_opened
                    .iter()
                    .flatten()
                    .map(|vxf| retained_vortex_file_bytes(vxf))
                    .fold(0_usize, usize::saturating_add),
            )
            .saturating_add(
                winning_flags
                    .capacity()
                    .saturating_mul(size_of::<AtomicBool>()),
            );
        sched_res.sync_exact(winning_handles_bytes)?;
        let phase2_handles = Arc::new(Phase2FileHandles {
            winning_files,
            opened_files: winning_opened,
            opened_file_flags: winning_flags,
            _reservation: Arc::new(sched_res),
        });

        let fetched_vec_bytes = num_files.saturating_mul(size_of::<RecordBatch>());
        let interleave_bytes = winners_len.saturating_mul(size_of::<(usize, usize)>());
        let gather_concurrency = target_partitions.min(file_tasks.len()).max(1);
        let retain_requests_for_serial_retry = gather_concurrency > 1;
        let active_requests_bytes = if retain_requests_for_serial_retry {
            requests_bytes
        } else {
            drop(requests);
            requests = Vec::new();
            0
        };
        let mut retained_bytes = tasks_bytes
            .saturating_add(fetched_vec_bytes)
            .saturating_add(interleave_bytes)
            .saturating_add(active_requests_bytes);
        phase2_res.sync_exact(retained_bytes)?;

        let opener = spec.phase2_source.create_file_opener(
            Arc::clone(&object_store),
            &spec.phase2_config,
            0,
        )?;
        let phase2_vortex_session = spec.phase2_source.vortex_session().clone();

        let mut fetched_batches: Vec<RecordBatch> = Vec::with_capacity(num_files);
        let mut fetched_vec_cap_bytes = fetched_batches
            .capacity()
            .saturating_mul(size_of::<RecordBatch>());
        if fetched_vec_cap_bytes != fetched_vec_bytes {
            retained_bytes = retained_bytes
                .saturating_sub(fetched_vec_bytes)
                .saturating_add(fetched_vec_cap_bytes);
            phase2_res.sync_exact(retained_bytes)?;
        }
        let mut interleave_idx: Vec<(usize, usize)> = vec![(0, 0); winners_len];

        let mut total_payload_rows_gathered = 0usize;
        let mut worker_reservations: Vec<FusedReservation> = Vec::new();
        if gather_concurrency == 1 {
            for task in file_tasks {
                let rank_bytes = task
                    .row_ranks
                    .capacity()
                    .saturating_mul(size_of::<(u64, usize)>());
                let win_idx = task.win_idx;
                let p2_file = &phase2_handles.winning_files[win_idx];
                if !phase2_handles.opened_file_flags[win_idx].swap(true, AtomicOrdering::AcqRel) {
                    substrate.files_opened.add(1);
                }
                substrate.scans_built.add(1);
                substrate.bytes_read.add(file_scanned_bytes(p2_file));
                let fetched = fetch_phase2_file(
                    &opener,
                    &object_store,
                    &phase2_vortex_session,
                    p2_file,
                    phase2_handles.opened_files[win_idx].as_ref(),
                    task.row_ranks,
                    &spec.output_schema,
                    spec.phase2_col_remap.as_deref(),
                    &spec.phase2_varlen_col_names,
                    phase2_selected_rows_metric.as_ref(),
                    &substrate.files_opened,
                    &mut phase2_res,
                    retained_bytes,
                    &phase2_cancel,
                )
                .await?;
                let Phase2FetchedFile {
                    batches: file_batches,
                    row_ranks,
                    batch_bytes,
                    batches_vec_bytes: file_batches_vec_bytes,
                } = fetched;
                let needed_batches = fetched_batches.len().saturating_add(file_batches.len());
                if needed_batches > fetched_batches.capacity() {
                    let target_cap =
                        needed_batches.max(fetched_batches.capacity().saturating_mul(2));
                    let new_vec_bytes = target_cap.saturating_mul(size_of::<RecordBatch>());
                    let next_retained = retained_bytes
                        .saturating_sub(fetched_vec_cap_bytes)
                        .saturating_add(new_vec_bytes)
                        .saturating_add(batch_bytes)
                        .saturating_add(file_batches_vec_bytes);
                    phase2_res.sync_exact(next_retained)?;
                    fetched_batches.reserve(needed_batches.saturating_sub(fetched_batches.len()));
                    let actual_vec_bytes = fetched_batches
                        .capacity()
                        .saturating_mul(size_of::<RecordBatch>());
                    retained_bytes = retained_bytes
                        .saturating_sub(fetched_vec_cap_bytes)
                        .saturating_add(actual_vec_bytes);
                    fetched_vec_cap_bytes = actual_vec_bytes;
                }
                let mut rank_offset = 0usize;
                for batch in file_batches {
                    let n = batch.num_rows();
                    let batch_idx = fetched_batches.len();
                    for local_row in 0..n {
                        let rank_pos = row_ranks[rank_offset + local_row].1;
                        interleave_idx[rank_pos] = (batch_idx, local_row);
                    }
                    rank_offset = rank_offset.saturating_add(n);
                    total_payload_rows_gathered = total_payload_rows_gathered.saturating_add(n);
                    fetched_batches.push(batch);
                }
                drop(row_ranks);
                retained_bytes = retained_bytes
                    .saturating_sub(rank_bytes)
                    .saturating_add(batch_bytes);
                phase2_res.sync_exact(retained_bytes)?;
            }
            retained_bytes = retained_bytes.saturating_sub(file_tasks_vec_bytes);
            phase2_res.sync_exact(retained_bytes)?;
        } else {
            let shared_slots_bytes =
                num_files.saturating_mul(size_of::<std::sync::Mutex<Option<Phase2FileTask>>>());
            let worker_res_vec_bytes =
                gather_concurrency.saturating_mul(size_of::<FusedReservation>());
            phase2_res.sync_exact(
                retained_bytes
                    .saturating_add(shared_slots_bytes)
                    .saturating_add(worker_res_vec_bytes),
            )?;
            worker_reservations.reserve_exact(gather_concurrency);
            let mut slots = Vec::with_capacity(num_files);
            for task in file_tasks {
                slots.push(std::sync::Mutex::new(Some(task)));
            }
            // Ownership of `file_tasks` moved into `slots`; adjust coordinator
            // charge from `file_tasks_vec_bytes` to `shared_slots_bytes` +
            // `worker_res_vec_bytes`.
            retained_bytes = retained_bytes
                .saturating_sub(file_tasks_vec_bytes)
                .saturating_add(shared_slots_bytes)
                .saturating_add(worker_res_vec_bytes);
            phase2_res.sync_exact(retained_bytes)?;

            let shared_tasks: Arc<Vec<std::sync::Mutex<Option<Phase2FileTask>>>> = Arc::new(slots);
            let p2_cursor = Arc::new(AtomicUsize::new(0));
            let mut p2_join_set = tokio::task::JoinSet::new();
            for _ in 0..gather_concurrency {
                let opener_w = Arc::clone(&opener);
                let store_w = Arc::clone(&object_store);
                let vx_session_w = phase2_vortex_session.clone();
                let handles_w = Arc::clone(&phase2_handles);
                let tasks_w = Arc::clone(&shared_tasks);
                let cursor_w = Arc::clone(&p2_cursor);
                let schema_w = Arc::clone(&spec.output_schema);
                let remap_w = spec.phase2_col_remap.clone();
                let varlen_cols_w = Arc::clone(&spec.phase2_varlen_col_names);
                let selected_metric_w = phase2_selected_rows_metric.clone();
                let substrate_w = substrate.clone();
                let pool_w = Arc::clone(pool);
                let cancel_w = phase2_cancel.clone();
                p2_join_set.spawn(async move {
                    run_phase2_gather_worker(
                        opener_w,
                        store_w,
                        vx_session_w,
                        handles_w,
                        tasks_w,
                        cursor_w,
                        schema_w,
                        remap_w,
                        varlen_cols_w,
                        selected_metric_w,
                        substrate_w,
                        pool_w,
                        cancel_w,
                    )
                    .await
                });
            }

            // Retain each worker's `FusedReservation` inside `worker_reservations`
            // so fetched batch payloads stay continuously charged with zero gap
            // and zero 2x double-charging until `fetched_batches` drops.
            let gather_result: DataFusionResult<()> = async {
                while let Some(joined) = p2_join_set.join_next().await {
                    let (worker_batches, mut worker_retained_bytes, mut worker_res) = joined
                        .map_err(|e| {
                            DataFusionError::Execution(format!(
                                "top-k phase2 gather worker join error: {e}"
                            ))
                        })??;
                    for (file_batches, row_ranks) in worker_batches {
                        let rank_bytes = row_ranks
                            .capacity()
                            .saturating_mul(size_of::<(u64, usize)>());
                        let file_batches_vec_bytes = file_batches
                            .capacity()
                            .saturating_mul(size_of::<RecordBatch>());
                        let needed_batches =
                            fetched_batches.len().saturating_add(file_batches.len());
                        if needed_batches > fetched_batches.capacity() {
                            let target_cap =
                                needed_batches.max(fetched_batches.capacity().saturating_mul(2));
                            let new_vec_bytes = target_cap.saturating_mul(size_of::<RecordBatch>());
                            phase2_res.sync_exact(
                                retained_bytes
                                    .saturating_sub(fetched_vec_cap_bytes)
                                    .saturating_add(new_vec_bytes),
                            )?;
                            fetched_batches
                                .reserve(needed_batches.saturating_sub(fetched_batches.len()));
                            let actual_vec_bytes = fetched_batches
                                .capacity()
                                .saturating_mul(size_of::<RecordBatch>());
                            retained_bytes = retained_bytes
                                .saturating_sub(fetched_vec_cap_bytes)
                                .saturating_add(actual_vec_bytes);
                            fetched_vec_cap_bytes = actual_vec_bytes;
                        }
                        let mut rank_offset = 0usize;
                        for batch in file_batches {
                            let n = batch.num_rows();
                            let batch_idx = fetched_batches.len();
                            for local_row in 0..n {
                                let rank_pos = row_ranks[rank_offset + local_row].1;
                                interleave_idx[rank_pos] = (batch_idx, local_row);
                            }
                            rank_offset = rank_offset.saturating_add(n);
                            total_payload_rows_gathered =
                                total_payload_rows_gathered.saturating_add(n);
                            fetched_batches.push(batch);
                        }
                        drop(row_ranks);
                        worker_retained_bytes = worker_retained_bytes
                            .saturating_sub(rank_bytes)
                            .saturating_sub(file_batches_vec_bytes);
                        retained_bytes = retained_bytes.saturating_sub(rank_bytes);
                        phase2_res.sync_exact(retained_bytes)?;
                    }
                    // `worker_batches` container is now dropped; shrink `worker_res`
                    // to the exact retained payload bytes of its fetched batches.
                    worker_res.sync_exact(worker_retained_bytes)?;
                    worker_reservations.push(worker_res);
                }
                Ok(())
            }
            .await;
            if let Err(err) = gather_result {
                phase2_cancel.cancel();
                abort_and_drain_join_set(&mut p2_join_set).await;
                let can_retry_serial =
                    matches!(
                        err,
                        DataFusionError::ResourcesExhausted(ref msg)
                            if !msg.contains("lacks exact UncompressedSizeInBytes")
                    ) && attempt_cancel.as_ref().is_none_or(|t| !t.is_cancelled());
                if !can_retry_serial {
                    return Err(err);
                }
                // Concurrent whole-file Phase-2 footer pre-admission exceeded
                // the query memory ceiling across `gather_concurrency` parallel
                // files (e.g. wide `SELECT *` touching many large files). Drop
                // all parallel state and retry serially (one file pre-admitted
                // and shrunk to actual selected-row bytes at a time) under the
                // exact same strict `UncompressedSizeInBytes` upper bound.
                drop(shared_tasks);
                fetched_batches.clear();
                worker_reservations.clear();
                total_payload_rows_gathered = 0;
                interleave_idx.fill((0, 0));

                let serial_cancel = attempt_cancel
                    .as_ref()
                    .map_or_else(CancellationToken::new, CancellationToken::child_token);
                let _serial_cancel_guard = CancelOnDropGuard(serial_cancel.clone());
                crate::oracle::vortex_scan::bind_source_attempt_context(
                    &spec.phase2_source,
                    Some(serial_cancel.clone()),
                    Some(Arc::clone(pool)),
                );

                retained_bytes = tasks_bytes
                    .saturating_add(fetched_vec_cap_bytes)
                    .saturating_add(interleave_bytes)
                    .saturating_add(active_requests_bytes);
                phase2_res.sync_exact(retained_bytes)?;
                let mut serial_tasks: Vec<Phase2FileTask> = Vec::with_capacity(num_files);
                let mut s_pos = 0usize;
                let mut win_idx = 0usize;
                while s_pos < requests.len() {
                    let file_idx = requests[s_pos].0;
                    let start = s_pos;
                    while s_pos < requests.len() && requests[s_pos].0 == file_idx {
                        s_pos += 1;
                    }
                    let mut row_ranks = Vec::with_capacity(s_pos - start);
                    for &(_, row_idx, rank_pos) in &requests[start..s_pos] {
                        row_ranks.push((row_idx, rank_pos));
                    }
                    serial_tasks.push(Phase2FileTask { win_idx, row_ranks });
                    win_idx = win_idx.saturating_add(1);
                }
                drop(requests);
                retained_bytes = retained_bytes.saturating_sub(active_requests_bytes);
                phase2_res.sync_exact(retained_bytes)?;

                for task in serial_tasks {
                    let rank_bytes =
                        task.row_ranks
                            .capacity()
                            .saturating_mul(size_of::<(u64, usize)>());
                    let win_idx = task.win_idx;
                    let p2_file = &phase2_handles.winning_files[win_idx];
                    if !phase2_handles.opened_file_flags[win_idx].swap(true, AtomicOrdering::AcqRel)
                    {
                        substrate.files_opened.add(1);
                    }
                    substrate.scans_built.add(1);
                    substrate.bytes_read.add(file_scanned_bytes(p2_file));
                    let fetched = fetch_phase2_file(
                        &opener,
                        &object_store,
                        &phase2_vortex_session,
                        p2_file,
                        phase2_handles.opened_files[win_idx].as_ref(),
                        task.row_ranks,
                        &spec.output_schema,
                        spec.phase2_col_remap.as_deref(),
                        &spec.phase2_varlen_col_names,
                        phase2_selected_rows_metric.as_ref(),
                        &substrate.files_opened,
                        &mut phase2_res,
                        retained_bytes,
                        &serial_cancel,
                    )
                    .await?;
                    let Phase2FetchedFile {
                        batches: file_batches,
                        row_ranks,
                        batch_bytes,
                        batches_vec_bytes: file_batches_vec_bytes,
                    } = fetched;
                    let needed_batches = fetched_batches.len().saturating_add(file_batches.len());
                    if needed_batches > fetched_batches.capacity() {
                        let target_cap =
                            needed_batches.max(fetched_batches.capacity().saturating_mul(2));
                        let new_vec_bytes = target_cap.saturating_mul(size_of::<RecordBatch>());
                        phase2_res.sync_exact(
                            retained_bytes
                                .saturating_sub(fetched_vec_cap_bytes)
                                .saturating_add(new_vec_bytes)
                                .saturating_add(batch_bytes)
                                .saturating_add(file_batches_vec_bytes),
                        )?;
                        fetched_batches
                            .reserve(needed_batches.saturating_sub(fetched_batches.len()));
                        let actual_vec_bytes = fetched_batches
                            .capacity()
                            .saturating_mul(size_of::<RecordBatch>());
                        retained_bytes = retained_bytes
                            .saturating_sub(fetched_vec_cap_bytes)
                            .saturating_add(actual_vec_bytes);
                        fetched_vec_cap_bytes = actual_vec_bytes;
                    }
                    let mut rank_offset = 0usize;
                    for batch in file_batches {
                        let n = batch.num_rows();
                        let batch_idx = fetched_batches.len();
                        for local_row in 0..n {
                            let rank_pos = row_ranks[rank_offset + local_row].1;
                            interleave_idx[rank_pos] = (batch_idx, local_row);
                        }
                        rank_offset = rank_offset.saturating_add(n);
                        total_payload_rows_gathered = total_payload_rows_gathered.saturating_add(n);
                        fetched_batches.push(batch);
                    }
                    drop(row_ranks);
                    retained_bytes = retained_bytes
                        .saturating_sub(rank_bytes)
                        .saturating_add(batch_bytes);
                    phase2_res.sync_exact(retained_bytes)?;
                }
                retained_bytes = retained_bytes.saturating_sub(file_tasks_vec_bytes);
                phase2_res.sync_exact(retained_bytes)?;
            } else {
                drop(shared_tasks);
                drop(requests);
                retained_bytes = retained_bytes
                    .saturating_sub(shared_slots_bytes)
                    .saturating_sub(active_requests_bytes);
                phase2_res.sync_exact(retained_bytes)?;
            }
        }
        drop(phase2_handles);

        if let Some(counter) = payload_rows_metric {
            counter.add(total_payload_rows_gathered);
        }

        // Fast path: when all winners came from a single batch already in exact
        // output rank order, avoid `interleave_record_batch` copy and 2x peak memory.
        let single_identity = fetched_batches.len() == 1
            && interleave_idx
                .iter()
                .enumerate()
                .all(|(i, &(b, r))| b == 0 && r == i);
        if single_identity {
            let interleaved = fetched_batches.pop().expect("single fetched batch");
            drop(fetched_batches);
            drop(interleave_idx);
            let result = if let Some(remap) = &spec.phase2_col_remap {
                let cols: Vec<ArrayRef> = remap
                    .iter()
                    .map(|&idx| Arc::clone(interleaved.column(idx)))
                    .collect();
                RecordBatch::try_new(Arc::clone(&spec.output_schema), cols)
                    .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?
            } else {
                interleaved
            };
            if let Some(mut out_res) = worker_reservations.pop() {
                drop(worker_reservations);
                drop(phase2_res);
                out_res.sync_exact(result.get_array_memory_size())?;
                return Ok((result, Some(out_res)));
            }
            phase2_res.sync_exact(result.get_array_memory_size())?;
            return Ok((result, Some(phase2_res)));
        }

        // Pre-charge peak memory for `batch_refs` and interleaved output
        // alongside `fetched_batches` (whose bytes are held in `phase2_res`
        // for `gather_concurrency == 1` or in `worker_reservations` for
        // `gather_concurrency > 1`).
        let total_fetched_bytes: usize = fetched_batches
            .iter()
            .map(RecordBatch::get_array_memory_size)
            .sum();
        let batch_refs_bytes = fetched_batches
            .len()
            .saturating_mul(size_of::<&RecordBatch>());
        phase2_res.sync_exact(
            retained_bytes
                .saturating_add(total_fetched_bytes)
                .saturating_add(batch_refs_bytes),
        )?;
        let batch_refs: Vec<&RecordBatch> = fetched_batches.iter().collect();
        let interleaved = interleave_record_batch(&batch_refs, &interleave_idx)?;
        drop(fetched_batches);
        drop(worker_reservations);
        drop(interleave_idx);
        let result = if let Some(remap) = &spec.phase2_col_remap {
            let cols: Vec<ArrayRef> = remap
                .iter()
                .map(|&idx| Arc::clone(interleaved.column(idx)))
                .collect();
            RecordBatch::try_new(Arc::clone(&spec.output_schema), cols)
                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?
        } else {
            interleaved
        };
        phase2_res.sync_exact(result.get_array_memory_size())?;
        Ok((result, Some(phase2_res)))
    }
}

/// Computes the exact total payload byte length for a variable-length sort-key
/// column across `winners`.
fn exact_sort_varlen_bytes(winners: &[HeapEntry], sort_pos: usize) -> usize {
    winners
        .iter()
        .map(|w| match &w.keys[sort_pos] {
            SortVal::Bytes(b) => b.len(),
            _ => 0,
        })
        .sum()
}

/// Computes the exact out-of-line payload bytes (`len > 12`) for `Utf8View` /
/// `BinaryView` builders across `winners`.
fn exact_sort_view_out_of_line_bytes(winners: &[HeapEntry], sort_pos: usize) -> usize {
    winners
        .iter()
        .map(|w| match &w.keys[sort_pos] {
            SortVal::Bytes(b) if b.len() > 12 => b.len(),
            _ => 0,
        })
        .sum()
}

/// Computes the exact fixed out-of-line block size (at least 16 KiB when
/// non-empty) used to pre-admit and configure Arrow byte-view builders.
pub(super) fn view_builder_ool_block_bytes(out_of_line_bytes: usize) -> usize {
    if out_of_line_bytes == 0 {
        0
    } else {
        out_of_line_bytes.next_power_of_two().max(16 * 1024)
    }
}

/// Estimates exact per-column Arrow output builder bytes for direct emission
/// from `winners` before allocating the builders (including repeated projected
/// columns, offsets, validity bitmaps, and view buffers).
fn estimate_direct_emit_bytes(
    winners: &[HeapEntry],
    direct_map: &[usize],
    output_schema: &SchemaRef,
) -> usize {
    let n = winners.len();
    let validity_bytes = n.div_ceil(8);
    let mut total = 0usize;
    for (col_idx, &sort_pos) in direct_map.iter().enumerate() {
        let dt = output_schema.field(col_idx).data_type();
        let col_bytes = match dt {
            DataType::Utf8 | DataType::Binary => {
                let data_bytes = exact_sort_varlen_bytes(winners, sort_pos);
                let offsets = n.saturating_add(1).saturating_mul(size_of::<i32>());
                data_bytes
                    .saturating_add(offsets)
                    .saturating_add(validity_bytes)
            }
            DataType::LargeUtf8 | DataType::LargeBinary => {
                let data_bytes = exact_sort_varlen_bytes(winners, sort_pos);
                let offsets = n.saturating_add(1).saturating_mul(size_of::<i64>());
                data_bytes
                    .saturating_add(offsets)
                    .saturating_add(validity_bytes)
            }
            DataType::Utf8View | DataType::BinaryView => {
                let ool = exact_sort_view_out_of_line_bytes(winners, sort_pos);
                let ool_block = view_builder_ool_block_bytes(ool);
                n.saturating_mul(16)
                    .saturating_add(ool_block)
                    .saturating_add(validity_bytes)
            }
            DataType::Boolean => validity_bytes.saturating_mul(2),
            other => {
                let width = other.primitive_width().unwrap_or(8);
                n.saturating_mul(width).saturating_add(validity_bytes)
            }
        };
        total = total.saturating_add(col_bytes);
    }
    total
}

/// Execution-scoped Phase 1 scan source + config carrying an optional pushed
/// [`DynamicFilterPhysicalExpr`] for live leading-key bound pruning.
struct Phase1ScanHandle {
    /// Phase 1 [`VortexSource`] (with optional dynamic leading-key bound filter).
    source: VortexSource,
    /// Phase 1 [`FileScanConfig`] referencing [`Self::source`].
    config: FileScanConfig,
}

/// Memory-governed per-worker partial-match staging state used while
/// [`SharedTopKBound`] is still unarmed (`!armed`).
struct CrossWorkerPartials {
    /// Per-worker fixed-width partial snapshots (`slots.len() == worker_slots`,
    /// each slot pre-sized to `heap_limit`).
    slots: Vec<Vec<SortVal>>,
    /// Pre-allocated selection scratch (`capacity >= worker_slots * heap_limit`)
    /// so cross-worker arming never allocates outside the query memory pool.
    combined: Vec<SortVal>,
    /// Query-pool reservation owning [`Self::slots`] and [`Self::combined`],
    /// released immediately once the bound is armed or dropped.
    _reservation: FusedReservation,
}

/// Monotonically tightening query-scoped Top-K leading-key bound shared across
/// all Phase 1 workers, optionally synchronized with a pushed
/// [`DynamicFilterPhysicalExpr`] so Vortex drops losing granules and rows
/// before decoding payload or filter columns.
struct SharedTopKBound {
    /// Leading sort column options (`descending`, `nulls_first`).
    primary_opts: SortOptions,
    /// Leading sort column Arrow [`DataType`] for exact [`ScalarValue`] conversion.
    primary_dt: DataType,
    /// Whether the leading sort column in the file schema is nullable.
    primary_nullable: bool,
    /// Target `skip + fetch` heap limit.
    heap_limit: usize,
    /// Whether `primary_dt` is a fixed-width scalar type eligible for governed
    /// cross-worker partial-match aggregation before any single worker hits `heap_limit`.
    track_cross_worker: bool,
    /// Lock-free flag set once [`Self::worst_primary`] has been armed with `K` matches.
    armed: AtomicBool,
    /// Optional leading sort column expression bound to the file schema +
    /// pushed [`DynamicFilterPhysicalExpr`] updated whenever the K-th bound tightens.
    dynamic_filter: Option<(Arc<dyn PhysicalExpr>, Arc<DynamicFilterPhysicalExpr>)>,
    /// Current tightest K-th winning leading-key bound (`None` until K matches found).
    worst_primary: Mutex<Option<SortVal>>,
    /// Governed per-worker fixed-width partial snapshots used only while `!armed`
    /// so `K` matches spread across concurrent workers immediately arm the global
    /// bound without allocating outside the query `MemoryPool`.
    worker_partials: Mutex<Option<CrossWorkerPartials>>,
}

impl SharedTopKBound {
    /// Returns the current tightest armed leading-key bound, if any.
    #[inline]
    fn current_worst(&self) -> Option<SortVal> {
        if !self.armed.load(AtomicOrdering::Acquire) {
            return None;
        }
        self.worst_primary.lock().ok().and_then(|g| g.clone())
    }

    /// Tightens [`Self::worst_primary`] monotonically with `candidate` under
    /// [`Self::primary_opts`] and updates any attached [`DynamicFilterPhysicalExpr`].
    fn tighten(&self, candidate: &SortVal) {
        if let Ok(mut guard) = self.worst_primary.lock() {
            let should_replace = match guard.as_ref() {
                None => true,
                Some(prev) => candidate.cmp_with(prev, self.primary_opts) == Ordering::Less,
            };
            if should_replace {
                *guard = Some(candidate.clone());
                self.armed.store(true, AtomicOrdering::Release);
                if let Some((col_expr, dyn_filter)) = &self.dynamic_filter
                    && let Some(expr) = build_dynamic_bound_expr(
                        col_expr,
                        candidate,
                        &self.primary_dt,
                        self.primary_opts,
                        self.primary_nullable,
                    )
                {
                    let _ = dyn_filter.update(expr);
                }
            }
        }
        if let Ok(mut partials) = self.worker_partials.lock() {
            *partials = None;
        }
    }

    /// Records a worker's fixed-width partial matches while the global bound is
    /// still unarmed (`!armed`), arming [`Self::worst_primary`] and the pushed
    /// [`DynamicFilterPhysicalExpr`] as soon as the combined count across all
    /// workers reaches [`Self::heap_limit`], then releasing the partial-tracking
    /// memory reservation immediately.
    fn report_worker_partial(&self, worker_slot: usize, heap: &BinaryHeap<HeapEntry>) {
        if !self.track_cross_worker || self.armed.load(AtomicOrdering::Acquire) || heap.is_empty() {
            return;
        }
        let kth_candidate = {
            let Ok(mut guard) = self.worker_partials.lock() else {
                return;
            };
            if self.armed.load(AtomicOrdering::Acquire) {
                *guard = None;
                return;
            }
            let Some(partials) = guard.as_mut() else {
                return;
            };
            if worker_slot >= partials.slots.len() {
                return;
            }
            let dst = &mut partials.slots[worker_slot];
            dst.clear();
            for entry in heap.iter().take(self.heap_limit) {
                dst.push(entry.keys[0].clone());
            }
            let total: usize = partials.slots.iter().map(Vec::len).sum();
            if total < self.heap_limit {
                return;
            }
            partials.combined.clear();
            for slot in &partials.slots {
                partials.combined.extend(slot.iter().cloned());
            }
            let opts = self.primary_opts;
            let kth_idx = self.heap_limit.saturating_sub(1);
            let (_, kth, _) = partials
                .combined
                .select_nth_unstable_by(kth_idx, |a, b| a.cmp_with(b, opts));
            let bound = kth.clone();
            // Drop staging buffers and release their MemoryPool reservation immediately.
            *guard = None;
            bound
        };
        self.tighten(&kth_candidate);
    }
}

/// Converts a non-null [`SortVal`] to an exact Arrow [`ScalarValue`] matching
/// `dt`, returning `None` for floating-point types (to preserve exact IEEE
/// `total_cmp` NaN ordering) or unsupported conversions.
fn sort_val_to_scalar(val: &SortVal, dt: &DataType) -> Option<ScalarValue> {
    match (val, dt) {
        (SortVal::I64(v), DataType::Int8) => Some(ScalarValue::Int8(Some(i8::try_from(*v).ok()?))),
        (SortVal::I64(v), DataType::Int16) => {
            Some(ScalarValue::Int16(Some(i16::try_from(*v).ok()?)))
        }
        (SortVal::I64(v), DataType::Int32) => {
            Some(ScalarValue::Int32(Some(i32::try_from(*v).ok()?)))
        }
        (SortVal::I64(v), DataType::Int64) => Some(ScalarValue::Int64(Some(*v))),
        (SortVal::I64(v), DataType::Date32) => {
            Some(ScalarValue::Date32(Some(i32::try_from(*v).ok()?)))
        }
        (SortVal::I64(v), DataType::Date64) => Some(ScalarValue::Date64(Some(*v))),
        (SortVal::I64(v), DataType::Timestamp(TimeUnit::Second, tz)) => {
            Some(ScalarValue::TimestampSecond(Some(*v), tz.clone()))
        }
        (SortVal::I64(v), DataType::Timestamp(TimeUnit::Millisecond, tz)) => {
            Some(ScalarValue::TimestampMillisecond(Some(*v), tz.clone()))
        }
        (SortVal::I64(v), DataType::Timestamp(TimeUnit::Microsecond, tz)) => {
            Some(ScalarValue::TimestampMicrosecond(Some(*v), tz.clone()))
        }
        (SortVal::I64(v), DataType::Timestamp(TimeUnit::Nanosecond, tz)) => {
            Some(ScalarValue::TimestampNanosecond(Some(*v), tz.clone()))
        }
        (SortVal::U64(v), DataType::UInt8) => {
            Some(ScalarValue::UInt8(Some(u8::try_from(*v).ok()?)))
        }
        (SortVal::U64(v), DataType::UInt16) => {
            Some(ScalarValue::UInt16(Some(u16::try_from(*v).ok()?)))
        }
        (SortVal::U64(v), DataType::UInt32) => {
            Some(ScalarValue::UInt32(Some(u32::try_from(*v).ok()?)))
        }
        (SortVal::U64(v), DataType::UInt64) => Some(ScalarValue::UInt64(Some(*v))),
        (SortVal::Bool(b), DataType::Boolean) => Some(ScalarValue::Boolean(Some(*b))),
        (SortVal::Bytes(b), DataType::Utf8) => {
            Some(ScalarValue::Utf8(Some(String::from_utf8(b.clone()).ok()?)))
        }
        (SortVal::Bytes(b), DataType::LargeUtf8) => Some(ScalarValue::LargeUtf8(Some(
            String::from_utf8(b.clone()).ok()?,
        ))),
        (SortVal::Bytes(b), DataType::Utf8View) => Some(ScalarValue::Utf8View(Some(
            String::from_utf8(b.clone()).ok()?,
        ))),
        (SortVal::Bytes(b), DataType::Binary) => Some(ScalarValue::Binary(Some(b.clone()))),
        (SortVal::Bytes(b), DataType::LargeBinary) => {
            Some(ScalarValue::LargeBinary(Some(b.clone())))
        }
        (SortVal::Bytes(b), DataType::BinaryView) => Some(ScalarValue::BinaryView(Some(b.clone()))),
        _ => None,
    }
}

/// Builds a non-strict leading-key bound expression (`<=` for ASC, `>=` for
/// DESC, plus `OR col IS NULL` when `NULLS FIRST` on a nullable column) so
/// equal boundary keys (`Ordering::Equal`) and NULL ordering are always
/// preserved exactly.
fn build_dynamic_bound_expr(
    col_expr: &Arc<dyn PhysicalExpr>,
    worst: &SortVal,
    dt: &DataType,
    opts: SortOptions,
    nullable: bool,
) -> Option<Arc<dyn PhysicalExpr>> {
    if matches!(worst, SortVal::Null) {
        return opts
            .nulls_first
            .then(|| Arc::new(IsNullExpr::new(Arc::clone(col_expr))) as Arc<dyn PhysicalExpr>);
    }
    let scalar = sort_val_to_scalar(worst, dt)?;
    let op = if opts.descending {
        Operator::GtEq
    } else {
        Operator::LtEq
    };
    let cmp: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::clone(col_expr),
        op,
        Arc::new(Literal::new(scalar)),
    ));
    if opts.nulls_first && nullable {
        Some(Arc::new(BinaryExpr::new(
            cmp,
            Operator::Or,
            Arc::new(IsNullExpr::new(Arc::clone(col_expr))),
        )))
    } else {
        Some(cmp)
    }
}

/// Builds the execution-scoped [`Phase1ScanHandle`] and [`SharedTopKBound`],
/// pushing a [`DynamicFilterPhysicalExpr`] on the leading sort column into a
/// local clone of `spec.phase1_source` so subsequent waves and granules prune
/// losing rows before decoding payload or filter columns while leaving
/// `spec.phase1_source` immutable and cache-safe.
fn build_phase1_scan_and_shared_bound(
    spec: &TopKScanSpec,
    worker_slots: usize,
    worker_cancel: &CancellationToken,
    pool: &Arc<dyn MemoryPool>,
) -> (Arc<Phase1ScanHandle>, Arc<SharedTopKBound>) {
    let primary_dt = spec.narrow_types[spec.sort_narrow_indices[0]].clone();
    let primary_opts = spec.sort_options[0];
    let file_schema = spec.phase1_config.file_schema();
    let (file_col_idx, primary_nullable) = file_schema
        .index_of(&spec.leading_col_name)
        .ok()
        .map_or((None, true), |idx| {
            (Some(idx), file_schema.field(idx).is_nullable())
        });

    let mut phase1_source = spec.phase1_source.clone();
    let mut phase1_config = spec.phase1_config.clone();
    let mut dynamic_filter = None;

    let supports_dynamic_bound = !matches!(primary_dt, DataType::Float32 | DataType::Float64);
    if supports_dynamic_bound && let Some(col_idx) = file_col_idx {
        let col_expr: Arc<dyn PhysicalExpr> =
            Arc::new(Column::new(&spec.leading_col_name, col_idx));
        let dyn_expr = Arc::new(DynamicFilterPhysicalExpr::new(
            vec![Arc::clone(&col_expr)],
            Arc::new(Literal::new(ScalarValue::Boolean(Some(true)))),
        ));
        if let Ok(prop) = FileSource::try_pushdown_filters(
            &phase1_source,
            vec![Arc::clone(&dyn_expr) as Arc<dyn PhysicalExpr>],
            &ConfigOptions::default(),
        ) && let Some(updated_node) = prop.updated_node
            && let Some(updated_vs) = updated_node.downcast_ref::<VortexSource>()
        {
            let bound_vs = Arc::new(updated_vs.clone());
            crate::oracle::vortex_scan::bind_source_attempt_context(
                &bound_vs,
                Some(worker_cancel.clone()),
                Some(Arc::clone(pool)),
            );
            phase1_source = (*bound_vs).clone();
            phase1_config.file_source = bound_vs as Arc<dyn FileSource>;
            dynamic_filter = Some((col_expr, dyn_expr));
        }
    }

    let fixed_width_primary = !matches!(
        primary_dt,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    );
    let heap_limit = spec.heap_limit();
    let (track_cross_worker, partials) =
        if fixed_width_primary && worker_slots > 0 && heap_limit > 0 {
            let total_entries = worker_slots.saturating_mul(heap_limit);
            let est_bytes = worker_slots
                .saturating_mul(size_of::<Vec<SortVal>>())
                .saturating_add(
                    total_entries
                        .saturating_mul(size_of::<SortVal>())
                        .saturating_mul(2),
                );
            let mut reservation =
                FusedReservation::new("VortexTopKScanExec[shared_bound_partials]", pool);
            if reservation.sync_exact(est_bytes).is_ok() {
                let slots: Vec<Vec<SortVal>> = (0..worker_slots)
                    .map(|_| Vec::with_capacity(heap_limit))
                    .collect();
                let combined = Vec::with_capacity(total_entries);
                let actual_bytes = slots
                    .capacity()
                    .saturating_mul(size_of::<Vec<SortVal>>())
                    .saturating_add(
                        slots
                            .iter()
                            .map(|s| s.capacity().saturating_mul(size_of::<SortVal>()))
                            .sum::<usize>(),
                    )
                    .saturating_add(combined.capacity().saturating_mul(size_of::<SortVal>()));
                let _ = reservation.sync_exact(actual_bytes);
                (
                    true,
                    Some(CrossWorkerPartials {
                        slots,
                        combined,
                        _reservation: reservation,
                    }),
                )
            } else {
                // Gracefully decline optional cross-worker arming under tight memory budgets.
                (false, None)
            }
        } else {
            (false, None)
        };

    let bound = Arc::new(SharedTopKBound {
        primary_opts,
        primary_dt,
        primary_nullable,
        heap_limit,
        track_cross_worker,
        armed: AtomicBool::new(false),
        dynamic_filter,
        worst_primary: Mutex::new(None),
        worker_partials: Mutex::new(partials),
    });
    let scan = Arc::new(Phase1ScanHandle {
        source: phase1_source,
        config: phase1_config,
    });
    (scan, bound)
}

/// Checks whether a morsel carrying per-granule [`GranuleStats`] or per-part
/// [`PartSortEvidence`] can be pruned against the tightest active worst
/// primary key without opening the file/granule.
fn can_prune_morsel_by_bounds(
    morsel: &TopKMorsel,
    spec: &TopKScanSpec,
    heap: &BinaryHeap<HeapEntry>,
    shared_bound: &SharedTopKBound,
) -> bool {
    let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
    let primary_opts = spec.sort_options[0];
    let local_worst = (heap.len() >= spec.heap_limit())
        .then(|| heap.peek().map(|w| w.keys[0].clone()))
        .flatten();
    let shared_worst = shared_bound.current_worst();
    let worst_primary = match (local_worst, shared_worst) {
        (Some(l), Some(s)) => {
            if l.cmp_with(&s, primary_opts) == Ordering::Less {
                l
            } else {
                s
            }
        }
        (Some(l), None) => l,
        (None, Some(s)) => s,
        (None, None) => return false,
    };

    if let Some(granule) = &morsel.granule_stats {
        return can_prune_granule(granule, primary_dt, &worst_primary, primary_opts);
    }
    let Some(leading_field_id) = spec.leading_field_id else {
        return false;
    };
    let Some(evidence) = morsel.file.extensions.get::<PartSortEvidence>() else {
        return false;
    };
    let Some(index) = &evidence.prepared_index else {
        return false;
    };
    let Some(col_stats) = index
        .columns
        .iter()
        .find(|col| col.col_id == leading_field_id)
    else {
        return false;
    };
    can_prune_granule(
        &col_stats.file_stats,
        primary_dt,
        &worst_primary,
        primary_opts,
    )
}

/// One touched physical file's Phase 2 late-materialization request, holding
/// winning `(row_idx, rank_pos)` pairs sorted strictly ascending by `row_idx`.
struct Phase2FileTask {
    /// Compact index into [`Phase2FileHandles`] (`0..num_files`) identifying
    /// the winning physical Vortex file.
    win_idx: usize,
    /// Winning `(row_idx, rank_pos)` pairs in strictly ascending `row_idx` order.
    row_ranks: Vec<(u64, usize)>,
}

/// Estimates the heap bytes retained by one opened [`vortex::file::VortexFile`]
/// (its footer, layout tree, and segment map via [`CachedVortexMetadata::memory_size`])
/// plus the per-file [`vortex::layout::scan::v2::ScanCache`] segment-range index.
fn retained_vortex_file_bytes(vxf: &vortex::file::VortexFile) -> usize {
    let meta = CachedVortexMetadata::new(vxf);
    let footer_bytes = FileMetadata::memory_size(&meta);
    let seg_ranges_bytes = vxf
        .footer()
        .segment_map()
        .len()
        .saturating_mul(size_of::<(u64, u64)>());
    size_of::<vortex::file::VortexFile>()
        .saturating_add(footer_bytes)
        .saturating_add(seg_ranges_bytes)
}

/// Retained per-winning-file handles carried from Phase 1 into Phase 2 and
/// bound to a shared [`FusedReservation`].
///
/// Field declaration order is significant: `winning_files`, `opened_files`,
/// and `opened_file_flags` MUST be declared before `_reservation` so every
/// retained handle is dropped BEFORE the memory reservation releases — even
/// when the outer execution future is dropped while spawned Phase-2 worker
/// tasks are still unwinding.
struct Phase2FileHandles {
    /// Winning physical Vortex files indexed by compact winning-file slot (`0..num_files`).
    winning_files: Vec<PartitionedFile>,
    /// Opened [`vortex::file::VortexFile`] handles retained from Phase 1
    /// scheduling, indexed by compact slot.
    opened_files: Vec<Option<Arc<vortex::file::VortexFile>>>,
    /// Per-winning-file atomic flags tracking whether each physical file has
    /// already been opened during this query execution.
    opened_file_flags: Vec<AtomicBool>,
    /// Shared memory reservation covering all retained handles above until the
    /// last owner (coordinator or spawned worker) drops.
    _reservation: Arc<FusedReservation>,
}

/// Type alias for one Phase 2 file's gathered non-empty batches paired with
/// its ascending `(row_idx, rank_pos)` locators.
type Phase2GatheredFile = (Vec<RecordBatch>, Vec<(u64, usize)>);

/// Result of fetching one winning physical file's selected rows in Phase 2.
struct Phase2FetchedFile {
    /// Non-empty Arrow batches yielded by the coalesced `Selection::IncludeByIndex` scan.
    batches: Vec<RecordBatch>,
    /// Strictly ascending `(row_idx, rank_pos)` locators returned for rank mapping.
    row_ranks: Vec<(u64, usize)>,
    /// Total Arrow array memory bytes across `batches`.
    batch_bytes: usize,
    /// Backing `Vec<RecordBatch>` capacity bytes charged until `batches` is drained.
    batches_vec_bytes: usize,
}

/// Type alias for one Phase 2 worker's gathered per-file results paired with
/// their retained byte count and [`FusedReservation`].
type Phase2WorkerOutput = (Vec<Phase2GatheredFile>, usize, FusedReservation);

/// Transfers bounded Phase 1 candidate entries from one worker's reservation
/// into `global_heap` without double-charging `MemoryPool`, tightening
/// `shared_bound` (and any pushed dynamic bound filter) once `global_heap`
/// reaches `heap_limit`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `global_res` or
/// `worker_res` fails to resize.
#[expect(
    clippy::too_many_arguments,
    reason = "Shared Phase 1 worker-to-global heap merge helper"
)]
fn merge_worker_entries_into_global_heap(
    worker_entries: Vec<HeapEntry>,
    mut worker_heap_bytes: usize,
    mut worker_res: FusedReservation,
    heap_limit: usize,
    global_heap: &mut BinaryHeap<HeapEntry>,
    global_bytes: &mut usize,
    global_res: &mut FusedReservation,
    shared_bound: &SharedTopKBound,
) -> DataFusionResult<()> {
    let worker_vec_backing = worker_entries
        .capacity()
        .saturating_mul(std::mem::size_of::<HeapEntry>());
    for entry in worker_entries {
        let entry_bytes = entry.heap_bytes();
        worker_heap_bytes = worker_heap_bytes.saturating_sub(entry_bytes);
        worker_res.sync_exact(worker_vec_backing.saturating_add(worker_heap_bytes))?;
        if global_heap.len() < heap_limit {
            let next_bytes = global_bytes.saturating_add(entry_bytes);
            let next_total = next_bytes.saturating_add(
                global_heap
                    .capacity()
                    .saturating_mul(std::mem::size_of::<HeapEntry>()),
            );
            global_res.sync_exact(next_total)?;
            *global_bytes = next_bytes;
            global_heap.push(entry);
        } else if let Some(worst) = global_heap.peek()
            && entry.cmp_order(worst) == Ordering::Less
        {
            let next_bytes = global_bytes
                .saturating_sub(worst.heap_bytes())
                .saturating_add(entry_bytes);
            let next_total = next_bytes.saturating_add(
                global_heap
                    .capacity()
                    .saturating_mul(std::mem::size_of::<HeapEntry>()),
            );
            global_res.sync_exact(next_total)?;
            let _ = global_heap.pop().expect("non-empty heap");
            *global_bytes = next_bytes;
            global_heap.push(entry);
        }
    }
    drop(worker_res);
    let global_total = global_bytes.saturating_add(
        global_heap
            .capacity()
            .saturating_mul(std::mem::size_of::<HeapEntry>()),
    );
    global_res.sync_exact(global_total)?;
    if global_heap.len() >= heap_limit
        && let Some(worst) = global_heap.peek()
    {
        shared_bound.tighten(&worst.keys[0]);
    }
    Ok(())
}

/// Estimates the SwissTable (`hashbrown`) backing allocation in bytes for a
/// [`HashMap`] sized to hold `len` entries without reallocation:
/// `max(8, ceil(len * 8 / 7).next_power_of_two()) * (size_of::<(K, V)>() + 1) + 16`.
#[inline]
const fn swiss_table_backing_bytes<K, V>(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let min_slots = len.saturating_mul(8).div_ceil(7);
    let pow2 = match min_slots.checked_next_power_of_two() {
        Some(v) => v,
        None => usize::MAX,
    };
    let buckets = if pow2 < 8 { 8 } else { pow2 };
    buckets
        .saturating_mul(size_of::<(K, V)>().saturating_add(1))
        .saturating_add(16)
}

/// Counts physical input files in `file_scan_config` and computes the initial
/// pre-admission byte footprint for `unique_files`, `file_caches`,
/// `raw_morsels`, and the `path_to_idx` SwissTable + location strings.
/// Estimates the owned heap bytes (excluding the inline `size_of::<PartitionedFile>()`
/// already accounted for by its enclosing `Vec` slot) retained by one
/// [`PartitionedFile`] clone: `ObjectMeta` strings (`location`, `e_tag`,
/// `version`), `partition_values` scalars, optional `ordering`, and the
/// `extensions` map backing table.
fn partitioned_file_owned_bytes(file: &PartitionedFile) -> usize {
    const EXT_ENTRY_BYTES: usize =
        size_of::<(std::any::TypeId, Arc<dyn Any + Send + Sync>)>().saturating_add(1);

    let path_bytes = file.object_meta.location.as_ref().len();
    let e_tag_bytes = file.object_meta.e_tag.as_ref().map_or(0, String::len);
    let version_bytes = file.object_meta.version.as_ref().map_or(0, String::len);
    let partition_bytes: usize = file
        .partition_values
        .iter()
        .map(datafusion::common::ScalarValue::size)
        .fold(0_usize, usize::saturating_add);
    let ordering_bytes = file
        .ordering
        .as_ref()
        .map_or(0, |o| o.len().saturating_mul(size_of::<PhysicalSortExpr>()));
    let ext_entries = file.extensions.len().saturating_add(1);
    let ext_buckets = ext_entries
        .checked_next_power_of_two()
        .unwrap_or(ext_entries)
        .max(4);
    let ext_map_bytes = ext_buckets.saturating_mul(EXT_ENTRY_BYTES);
    let access_plan_bytes = file
        .extensions
        .get::<VortexAccessPlan>()
        .and_then(VortexAccessPlan::row_ranges)
        .map_or(0, |ranges| {
            ranges
                .len()
                .saturating_mul(size_of::<std::ops::Range<u64>>())
        });

    path_bytes
        .saturating_add(e_tag_bytes)
        .saturating_add(version_bytes)
        .saturating_add(partition_bytes)
        .saturating_add(ordering_bytes)
        .saturating_add(ext_map_bytes)
        .saturating_add(access_plan_bytes)
}

/// Estimates heap bytes owned by one [`StatScalar`].
#[inline]
const fn stat_scalar_heap_bytes(scalar: &StatScalar) -> usize {
    match scalar {
        StatScalar::Bytes(v) => v.capacity(),
        _ => 0,
    }
}

/// Estimates heap bytes owned by one [`GranuleStats`]'s variable-length bounds.
#[inline]
fn granule_stats_heap_bytes(stats: &GranuleStats) -> usize {
    stats
        .min
        .as_ref()
        .map_or(0, stat_scalar_heap_bytes)
        .saturating_add(stats.max.as_ref().map_or(0, stat_scalar_heap_bytes))
}

/// Sums the owned heap bytes of all [`PartitionedFile`] clones and optional
/// [`GranuleStats`] variable-length bounds inside `morsels`.
fn morsels_owned_bytes(morsels: &[TopKMorsel]) -> usize {
    morsels
        .iter()
        .map(|m| {
            partitioned_file_owned_bytes(&m.file)
                .saturating_add(m.granule_stats.as_ref().map_or(0, granule_stats_heap_bytes))
        })
        .fold(0_usize, usize::saturating_add)
}

/// Counts raw file entries across `file_scan_config.file_groups` and estimates
/// the initial scheduling-table bytes (`TopKMorsel`, deduplicated
/// `PartitionedFile`, `ScanCache`, retained `VortexFile` slot, atomic open
/// flags, owned path/extension bytes, and path-dedup `HashMap` backing) so
/// Phase 1 pre-admits them on `sched_res` before allocation.
fn estimate_raw_schedule_bytes(file_scan_config: &FileScanConfig) -> (usize, usize) {
    let mut total_raw_files = 0usize;
    let mut total_loc_bytes = 0usize;
    let mut total_file_owned_bytes = 0usize;
    for group in &file_scan_config.file_groups {
        for file in group.iter() {
            total_raw_files = total_raw_files.saturating_add(1);
            total_loc_bytes =
                total_loc_bytes.saturating_add(file.object_meta.location.as_ref().len());
            total_file_owned_bytes =
                total_file_owned_bytes.saturating_add(partitioned_file_owned_bytes(file));
        }
    }
    let raw_sched_bytes = total_raw_files
        .saturating_mul(
            size_of::<TopKMorsel>()
                .saturating_add(size_of::<PartitionedFile>())
                .saturating_add(size_of::<vortex::layout::scan::v2::ScanCache>())
                .saturating_add(size_of::<Option<Arc<vortex::file::VortexFile>>>())
                .saturating_add(size_of::<AtomicBool>()),
        )
        .saturating_add(total_file_owned_bytes.saturating_mul(2))
        .saturating_add(swiss_table_backing_bytes::<String, u32>(total_raw_files))
        .saturating_add(total_loc_bytes);
    (total_raw_files, raw_sched_bytes)
}

/// Counts the expected number of leaf fields beneath `dtype` by recursing
/// through nested `DType::Struct` children.
fn expected_dtype_leaf_count(dtype: &vortex::dtype::DType) -> usize {
    match dtype {
        vortex::dtype::DType::Struct(fields, _) => fields
            .fields()
            .map(|child| expected_dtype_leaf_count(&child))
            .fold(0_usize, usize::saturating_add),
        _ => 1,
    }
}

/// Extracts a proven decoded-byte upper bound for `varlen_col_names` from a
/// Vortex [`Footer`]'s exact `UncompressedSizeInBytes` leaf statistics (plus
/// `wyrd.variant.v1` layout totals when a column carries no leaf stats).
///
/// Requires **every** projected column in `varlen_col_names` AND every leaf
/// beneath it to carry an exact (`Precision::Exact`) `UncompressedSizeInBytes`
/// statistic. Returns `Some(0)` when `varlen_col_names` is empty, `Some(bytes)`
/// only when all projected columns and leaves are covered by exact bounds, or
/// `None` if any projected column or leaf is missing or inexact so callers fail
/// closed before Phase-2 materialization.
fn footer_varlen_uncompressed_bytes(
    footer: &vortex::file::Footer,
    varlen_col_names: &[String],
) -> Option<usize> {
    if varlen_col_names.is_empty() {
        return Some(0);
    }
    let statistics = footer.statistics()?;
    let requested = vortex::array::stats::Stat::UncompressedSizeInBytes.aggregate_fn()?;
    let paths = statistics.paths();
    let struct_fields = footer.dtype().as_struct_fields_opt();

    let mut total = 0_u64;
    let mut all_covered = true;
    for col_name in varlen_col_names {
        let expected_leaves = struct_fields
            .as_ref()
            .and_then(|sf| sf.field(col_name.as_str()))
            .map_or(1, |dtype| expected_dtype_leaf_count(&dtype));

        let mut col_leaves_seen = 0_usize;
        let mut col_exact_leaves = 0_usize;
        for (idx, path) in paths.iter().enumerate() {
            let is_leaf = !paths.iter().any(|other| {
                other.parts().len() > path.parts().len() && other.parts().starts_with(path.parts())
            });
            if !is_leaf {
                continue;
            }
            let Some(top_name) = path.parts().first().and_then(|p| p.as_name()) else {
                continue;
            };
            if top_name != col_name.as_str() {
                continue;
            }
            col_leaves_seen = col_leaves_seen.saturating_add(1);
            let (aggregates, _) = statistics.get(idx);
            let exact_bytes = match aggregates.get(&requested) {
                vortex::array::stats::Precision::Exact(s) => {
                    s.as_primitive_opt().and_then(|p| p.typed_value::<u64>())
                }
                vortex::array::stats::Precision::Inexact(_)
                | vortex::array::stats::Precision::Absent => None,
            };
            if let Some(bytes) = exact_bytes {
                col_exact_leaves = col_exact_leaves.saturating_add(1);
                total = total.saturating_add(bytes);
            } else {
                all_covered = false;
                break;
            }
        }
        if !all_covered {
            break;
        }
        if col_leaves_seen == 0 || col_exact_leaves < expected_leaves {
            // Fail closed whenever any projected variable-length or nested
            // column (including Struct/List descendants) lacks complete
            // `Precision::Exact(UncompressedSizeInBytes)` across every leaf.
            all_covered = false;
            break;
        }
    }
    all_covered.then(|| usize::try_from(total).unwrap_or(usize::MAX))
}

/// Expands split morsels from `scheduler` while pre-admitting both `Vec`
/// growth and each cloned [`PartitionedFile`]'s owned heap bytes against
/// `sched_res` BEFORE `pop_pilot()` allocates the clone.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if admitting the next
/// morsel exceeds the query memory pool, or [`DataFusionError::Execution`] if
/// a split morsel references an unknown physical file path.
fn expand_split_morsels(
    scheduler: &MorselScheduler,
    path_to_idx: &std::collections::HashMap<String, u32>,
    live_base_bytes: usize,
    max_morsel_owned_bytes: usize,
    sched_res: &mut FusedReservation,
) -> DataFusionResult<(Vec<TopKMorsel>, usize)> {
    let mut split_morsels: Vec<TopKMorsel> = Vec::new();
    let mut split_owned_bytes = 0_usize;
    loop {
        let next_cap = if split_morsels.len() == split_morsels.capacity() {
            split_morsels.capacity().saturating_mul(2).max(16)
        } else {
            split_morsels.capacity()
        };
        sched_res.sync_exact(
            live_base_bytes
                .saturating_add(next_cap.saturating_mul(size_of::<TopKMorsel>()))
                .saturating_add(split_owned_bytes)
                .saturating_add(max_morsel_owned_bytes),
        )?;
        let Some(m) = scheduler.pop_pilot() else {
            break;
        };
        let loc = m.file.object_meta.location.to_string();
        let file_idx = *path_to_idx.get(&loc).ok_or_else(|| {
            DataFusionError::Execution(format!(
                "missing physical file index for split morsel {loc}"
            ))
        })?;
        split_owned_bytes = split_owned_bytes.saturating_add(partitioned_file_owned_bytes(&m.file));
        split_morsels.push(TopKMorsel {
            group_idx: m.group_idx,
            file: m.file,
            file_idx,
            granule_stats: None,
            ordered_prunable: false,
            granule_count: 1,
        });
    }
    Ok((split_morsels, split_owned_bytes))
}

/// Maximum concurrent Vortex file opens when reading per-granule `Zoned`
/// statistics for the leading sort column.
const ZONED_BOUND_READ_CONCURRENCY: usize = 16;

/// Canonicalizes a `Zoned` stats `min`/`max` column into `Vec<Option<StatScalar>>`,
/// unwrapping `DType::Extension` (e.g., `Timestamp`/`Date`) into its storage array.
fn extract_zoned_stat_scalars(
    arr: &VortexArrayRef,
    exec: &mut ExecutionCtx,
) -> Vec<Option<StatScalar>> {
    use vortex::array::arrays::bool::BoolArrayExt as _;
    use vortex::array::arrays::extension::ExtensionArrayExt as _;
    use vortex::array::arrays::{BoolArray, ExtensionArray, PrimitiveArray};
    use vortex::array::dtype::{DType, PType};

    let len = arr.len();
    match arr.dtype() {
        DType::Extension(_) => {
            let Ok(ext) = arr.clone().execute::<ExtensionArray>(exec) else {
                return vec![None; len];
            };
            extract_zoned_stat_scalars(ext.storage_array(), exec)
        }
        DType::Primitive(_, _) => {
            let Ok(prim) = arr.clone().execute::<PrimitiveArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = prim.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            let mut out = Vec::with_capacity(len);
            match prim.ptype() {
                PType::I8 => {
                    for (i, &v) in prim.as_slice::<i8>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::I16 => {
                    for (i, &v) in prim.as_slice::<i16>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::I32 => {
                    for (i, &v) in prim.as_slice::<i32>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::I64(i64::from(v))),
                        );
                    }
                }
                PType::I64 => {
                    for (i, &v) in prim.as_slice::<i64>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(StatScalar::I64(v)));
                    }
                }
                PType::U8 => {
                    for (i, &v) in prim.as_slice::<u8>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::U64(u64::from(v))),
                        );
                    }
                }
                PType::U16 => {
                    for (i, &v) in prim.as_slice::<u16>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::U64(u64::from(v))),
                        );
                    }
                }
                PType::U32 => {
                    for (i, &v) in prim.as_slice::<u32>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::U64(u64::from(v))),
                        );
                    }
                }
                PType::U64 => {
                    for (i, &v) in prim.as_slice::<u64>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(StatScalar::U64(v)));
                    }
                }
                PType::F16 => {
                    for (i, &v) in prim
                        .as_slice::<vortex::array::dtype::half::f16>()
                        .iter()
                        .enumerate()
                    {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::F64(f64::from(v))),
                        );
                    }
                }
                PType::F32 => {
                    for (i, &v) in prim.as_slice::<f32>().iter().enumerate() {
                        out.push(
                            (all_valid || mask.value(i)).then_some(StatScalar::F64(f64::from(v))),
                        );
                    }
                }
                PType::F64 => {
                    for (i, &v) in prim.as_slice::<f64>().iter().enumerate() {
                        out.push((all_valid || mask.value(i)).then_some(StatScalar::F64(v)));
                    }
                }
            }
            out
        }
        DType::Bool(_) => {
            let Ok(bool_arr) = arr.clone().execute::<BoolArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = bool_arr.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            let bits = bool_arr.to_bit_buffer();
            (0..len)
                .map(|i| (all_valid || mask.value(i)).then(|| StatScalar::Bool(bits.value(i))))
                .collect()
        }
        DType::Utf8(_) | DType::Binary(_) => {
            let Ok(vbv) = arr.clone().execute::<VarBinViewArray>(exec) else {
                return vec![None; len];
            };
            let Ok(mask) = vbv.validity().and_then(|v| v.execute_mask(len, exec)) else {
                return vec![None; len];
            };
            let all_valid = matches!(mask, Mask::AllTrue(_));
            (0..len)
                .map(|i| {
                    (all_valid || mask.value(i))
                        .then(|| StatScalar::Bytes(vbv.bytes_at(i).as_slice().to_vec()))
                })
                .collect()
        }
        _ => vec![None; len],
    }
}

/// Canonicalizes a boolean truncation flag column from a `Zoned` stats struct.
fn extract_zoned_bool_flags(arr: &VortexArrayRef, exec: &mut ExecutionCtx) -> Vec<bool> {
    use vortex::array::arrays::BoolArray;
    use vortex::array::arrays::bool::BoolArrayExt as _;

    let len = arr.len();
    let Ok(bool_arr) = arr.clone().execute::<BoolArray>(exec) else {
        return vec![true; len];
    };
    let Ok(mask) = bool_arr.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![true; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    let bits = bool_arr.to_bit_buffer();
    (0..len)
        .map(|i| (all_valid || mask.value(i)) && bits.value(i))
        .collect()
}

/// Canonicalizes an unsigned integer count column (`null_count` / `nan_count`)
/// from a `Zoned` stats struct.
fn extract_zoned_u64_counts(arr: &VortexArrayRef, exec: &mut ExecutionCtx) -> Vec<Option<u64>> {
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::dtype::PType;

    let len = arr.len();
    let Ok(prim) = arr.clone().execute::<PrimitiveArray>(exec) else {
        return vec![None; len];
    };
    let Ok(mask) = prim.validity().and_then(|v| v.execute_mask(len, exec)) else {
        return vec![None; len];
    };
    let all_valid = matches!(mask, Mask::AllTrue(_));
    let mut out = Vec::with_capacity(len);
    match prim.ptype() {
        PType::U8 => {
            for (i, &v) in prim.as_slice::<u8>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u64::from(v)));
            }
        }
        PType::U16 => {
            for (i, &v) in prim.as_slice::<u16>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u64::from(v)));
            }
        }
        PType::U32 => {
            for (i, &v) in prim.as_slice::<u32>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(u64::from(v)));
            }
        }
        PType::U64 => {
            for (i, &v) in prim.as_slice::<u64>().iter().enumerate() {
                out.push((all_valid || mask.value(i)).then_some(v));
            }
        }
        PType::I32 => {
            for (i, &v) in prim.as_slice::<i32>().iter().enumerate() {
                out.push(
                    (all_valid || mask.value(i))
                        .then(|| u64::try_from(v).ok())
                        .flatten(),
                );
            }
        }
        PType::I64 => {
            for (i, &v) in prim.as_slice::<i64>().iter().enumerate() {
                out.push(
                    (all_valid || mask.value(i))
                        .then(|| u64::try_from(v).ok())
                        .flatten(),
                );
            }
        }
        _ => out.resize(len, None),
    }
    out
}

/// One contiguous `Zoned` layout span inside a column's layout tree.
struct ZonedLayoutSpan {
    /// Cumulative file-relative starting row index of this `Zoned` span.
    row_offset: u64,
    /// Row count owned strictly by this `Zoned` span.
    row_count: u64,
    /// Number of zones recorded in this `Zoned` span's stats child.
    nzones: usize,
    /// Zone length (rows per full zone) in this `Zoned` span.
    zone_len: usize,
    /// Whether the underlying column dtype is nullable.
    col_nullable: bool,
    /// Whether the underlying column dtype is floating-point (`F16`/`F32`/`F64`).
    is_float_col: bool,
    /// Reference to the `Zoned` layout node.
    layout: vortex::layout::LayoutRef,
}

/// Opened Vortex file paired with its leading column layout and pre-counted
/// `Zoned` span count (discovered with zero `Vec<ZonedLayoutSpan>` allocation
/// so spans are pre-admitted on `sched_res` before materialization).
struct OpenedZonedColumnHeader {
    /// Opened Vortex file handle providing `segment_source` and retained for Phase 2.
    file: Arc<vortex::file::VortexFile>,
    /// Total row count of the file.
    row_count: u64,
    /// Root column layout for the leading sort column (empty file -> `None`).
    col_layout: Option<vortex::layout::LayoutRef>,
    /// Exact number of `ZonedLayoutSpan`s beneath `col_layout`.
    span_count: usize,
    /// Total number of zones across all `Zoned` spans beneath `col_layout`.
    total_nzones: usize,
}

/// Opened Vortex file paired with its materialized, pre-admitted contiguous
/// `Zoned` layout spans for the leading sort column.
struct OpenedZonedColumnPlan {
    /// Opened Vortex file handle providing `segment_source`.
    file: Arc<vortex::file::VortexFile>,
    /// Total row count of the file.
    row_count: u64,
    /// Ordered, contiguous `Zoned` spans covering `0..row_count`.
    spans: Vec<ZonedLayoutSpan>,
}

/// Collects every `Zoned` layout span beneath `layout` in exact row order with
/// cumulative file-relative row offsets into pre-reserved `out` via the
/// canonical [`crate::vortex::evidence::visit_zoned_spans`] walker.
///
/// Returns `false` if ANY branch lacks `Zoned` coverage or fails to match
/// `layout.row_count()` contiguously so callers decline expansion instead of
/// dropping chunks or extending bounds past a chunk boundary.
fn collect_zoned_spans(layout: &vortex::layout::LayoutRef, out: &mut Vec<ZonedLayoutSpan>) -> bool {
    use vortex::array::dtype::{DType, PType};

    crate::vortex::evidence::visit_zoned_spans(layout, |span| {
        let col_nullable = span.layout.dtype().is_nullable();
        let is_float_col = matches!(
            span.layout.dtype(),
            DType::Primitive(PType::F16 | PType::F32 | PType::F64, _)
        );
        out.push(ZonedLayoutSpan {
            row_offset: span.row_offset,
            row_count: span.row_count,
            nzones: span.nzones,
            zone_len: span.zone_len,
            col_nullable,
            is_float_col,
            layout: span.layout.clone(),
        });
        true
    })
}

/// Opens one unsliced Vortex file and counts its `Zoned` layout spans for
/// `leading_col_name` with zero `Vec<ZonedLayoutSpan>` or stats-array
/// allocation so callers can pre-admit span storage on `sched_res` first.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
async fn open_primary_col_zoned_header(
    session: &VortexSession,
    object_store: &Arc<dyn datafusion::object_store::ObjectStore>,
    file: &PartitionedFile,
    leading_col_name: &str,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<OpenedZonedColumnHeader>> {
    check_cancelled(Some(cancel))?;
    let open_fut =
        crate::oracle::vortex_scan::open_session_vortex_file(session, object_store, file);
    let opened = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = open_fut => match res {
            Ok(f) => f,
            Err(_) => return Ok(None),
        },
    };

    let opened = Arc::new(opened);
    let row_count = opened.row_count();
    if row_count == 0 {
        return Ok(Some(OpenedZonedColumnHeader {
            file: opened,
            row_count: 0,
            col_layout: None,
            span_count: 0,
            total_nzones: 0,
        }));
    }
    let Some(struct_fields) = opened.footer().dtype().as_struct_fields_opt() else {
        return Ok(None);
    };
    let Some(col_idx) = struct_fields.find(leading_col_name) else {
        return Ok(None);
    };
    // In Vortex `StructLayout`, slot 0 is reserved for optional struct validity
    // and field `col_idx` always occupies slot `col_idx + 1`.
    let Ok(Some(col_layout)) = opened.footer().layout().slot(col_idx + 1) else {
        return Ok(None);
    };
    if col_layout.row_count() != row_count {
        return Ok(None);
    }

    let Some((span_count, total_nzones)) = crate::vortex::evidence::count_zoned_spans(&col_layout)
    else {
        return Ok(None);
    };

    Ok(Some(OpenedZonedColumnHeader {
        file: opened,
        row_count,
        col_layout: Some(col_layout),
        span_count,
        total_nzones,
    }))
}

/// Materializes an [`OpenedZonedColumnHeader`] into an [`OpenedZonedColumnPlan`]
/// after the caller has pre-admitted `header.span_count * size_of::<ZonedLayoutSpan>()`
/// against `sched_res`.
fn materialize_zoned_column_plan(header: OpenedZonedColumnHeader) -> Option<OpenedZonedColumnPlan> {
    let Some(col_layout) = header.col_layout else {
        return Some(OpenedZonedColumnPlan {
            file: header.file,
            row_count: 0,
            spans: Vec::new(),
        });
    };
    let mut spans = Vec::with_capacity(header.span_count);
    if !collect_zoned_spans(&col_layout, &mut spans) {
        return None;
    }
    let mut expected_cursor = 0_u64;
    for span in &spans {
        if span.row_offset != expected_cursor {
            return None;
        }
        expected_cursor = expected_cursor.saturating_add(span.row_count);
    }
    if expected_cursor != header.row_count {
        return None;
    }
    Some(OpenedZonedColumnPlan {
        file: header.file,
        row_count: header.row_count,
        spans,
    })
}

/// Test convenience helper that opens and materializes one file's zoned plan.
#[cfg(test)]
async fn open_primary_col_zoned_plan(
    session: &VortexSession,
    object_store: &Arc<dyn datafusion::object_store::ObjectStore>,
    file: &PartitionedFile,
    leading_col_name: &str,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<OpenedZonedColumnPlan>> {
    let header =
        open_primary_col_zoned_header(session, object_store, file, leading_col_name, cancel)
            .await?;
    Ok(header.and_then(materialize_zoned_column_plan))
}

/// Decodes every `Zoned` span in `plan` into contiguous file-relative
/// [`GranuleStats`] with chunk-local row clamping.
///
/// Returns `Ok(None)` if any span lacks readable stats or fails to cover
/// `0..plan.row_count` contiguously.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
async fn read_zoned_plan_granules(
    session: &VortexSession,
    plan: &OpenedZonedColumnPlan,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<Vec<GranuleStats>>> {
    use vortex::array::arrays::StructArray;
    use vortex::array::arrays::struct_::StructArrayExt as _;
    use vortex::layout::LayoutReaderContext;

    if plan.row_count == 0 {
        return Ok(Some(Vec::new()));
    }
    let total_nzones: usize = plan
        .spans
        .iter()
        .map(|s| s.nzones)
        .fold(0_usize, usize::saturating_add);
    let mut granules = Vec::with_capacity(total_nzones);

    for span in &plan.spans {
        check_cancelled(Some(cancel))?;
        let Ok(Some(stats_layout)) = span.layout.slot(1) else {
            return Ok(None);
        };
        let Ok(reader) = stats_layout.new_reader(
            Arc::from("topk_zoned_bounds"),
            plan.file.segment_source(),
            session,
            &LayoutReaderContext::default(),
        ) else {
            return Ok(None);
        };
        let Ok(expr) = vortex::expr::root().bind(stats_layout.dtype()) else {
            return Ok(None);
        };
        let Ok(eval_fut) = reader.projection_evaluation(
            &(0..span.nzones as u64),
            &expr,
            vortex::array::MaskFuture::ready(Mask::new_true(span.nzones)),
        ) else {
            return Ok(None);
        };
        let stats_arr = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            res = eval_fut => match res {
                Ok(a) => a,
                Err(_) => return Ok(None),
            },
        };
        let mut exec = session.create_execution_ctx();
        let Ok(stats) = stats_arr.execute::<StructArray>(&mut exec) else {
            return Ok(None);
        };
        let names = stats.names();
        let find_col = |prefixes: &[&str]| -> Option<usize> {
            names.iter().position(|n| {
                let s = n.as_ref();
                prefixes.iter().any(|p| s == *p || s.starts_with(p))
            })
        };
        let min_idx = find_col(&["min", "vortex.min", "vortex.bounded_min"]);
        let max_idx = find_col(&["max", "vortex.max", "vortex.bounded_max"]);
        if min_idx.is_none() && max_idx.is_none() {
            return Ok(None);
        }
        let min_trunc_idx = find_col(&["min_is_truncated"]);
        let max_trunc_idx = find_col(&["max_is_truncated"]);
        let null_idx = find_col(&["null_count", "vortex.null_count"]);
        let nan_idx = find_col(&["nan_count", "vortex.nan_count"]);

        let mins = min_idx.map(|i| extract_zoned_stat_scalars(stats.unmasked_field(i), &mut exec));
        let maxs = max_idx.map(|i| extract_zoned_stat_scalars(stats.unmasked_field(i), &mut exec));
        let min_truncs =
            min_trunc_idx.map(|i| extract_zoned_bool_flags(stats.unmasked_field(i), &mut exec));
        let max_truncs =
            max_trunc_idx.map(|i| extract_zoned_bool_flags(stats.unmasked_field(i), &mut exec));
        let nulls = null_idx.map(|i| extract_zoned_u64_counts(stats.unmasked_field(i), &mut exec));
        let nans = nan_idx.map(|i| extract_zoned_u64_counts(stats.unmasked_field(i), &mut exec));

        let mut mins_iter = mins.map(IntoIterator::into_iter);
        let mut maxs_iter = maxs.map(IntoIterator::into_iter);
        let mut chunk_covered = 0_u64;
        for z in 0..stats.len() {
            let local_start = (z as u64).saturating_mul(span.zone_len as u64);
            let local_end = local_start
                .saturating_add(span.zone_len as u64)
                .min(span.row_count);
            if local_start >= local_end {
                continue;
            }
            let zone_rows = local_end.saturating_sub(local_start);
            let start = span.row_offset.saturating_add(local_start);
            let end = span.row_offset.saturating_add(local_end);
            chunk_covered = local_end;

            let mut exact = true;
            let min = mins_iter.as_mut().and_then(Iterator::next).flatten();
            let max = maxs_iter.as_mut().and_then(Iterator::next).flatten();
            if min_truncs
                .as_ref()
                .and_then(|v| v.get(z).copied())
                .unwrap_or(false)
                || max_truncs
                    .as_ref()
                    .and_then(|v| v.get(z).copied())
                    .unwrap_or(false)
            {
                exact = false;
            }
            let null_count = match nulls.as_ref().and_then(|v| v.get(z).copied().flatten()) {
                Some(nc) => Some(nc),
                None if !span.col_nullable => Some(0),
                None => {
                    exact = false;
                    None
                }
            };
            let nan_count = match nans.as_ref().and_then(|v| v.get(z).copied().flatten()) {
                Some(nc) => Some(nc),
                None if !span.is_float_col => Some(0),
                None => {
                    exact = false;
                    None
                }
            };
            let non_null = null_count
                .map(|nc| u32::try_from(zone_rows.saturating_sub(nc)).unwrap_or(u32::MAX));
            granules.push(GranuleStats {
                row_range: (start, end),
                min,
                max,
                non_null,
                null_count: null_count.map(|nc| u32::try_from(nc).unwrap_or(u32::MAX)),
                nan_count: nan_count.map(|nc| u32::try_from(nc).unwrap_or(u32::MAX)),
                sum_i128: None,
                sum_overflow: false,
                dict_code_range: None,
                exact,
            });
        }
        if chunk_covered != span.row_count {
            return Ok(None);
        }
    }

    // Final exact contiguous coverage guard over `[0, plan.row_count)`.
    let mut cursor = 0_u64;
    for g in &granules {
        if g.row_range.0 != cursor || g.row_range.1 <= g.row_range.0 {
            return Ok(None);
        }
        cursor = g.row_range.1;
    }
    if cursor != plan.row_count {
        return Ok(None);
    }
    Ok(Some(granules))
}

/// Collapses repartitioned byte-range slices that contiguously and
/// non-overlappingly cover an entire physical file (`0..file.object_meta.size`)
/// with no [`VortexAccessPlan`] extension back into a single unsliced
/// [`PartitionedFile`] (`range: None`), returning `(group_idx, file)` pairs in
/// deterministic order.
///
/// Any file whose slices do not contiguously cover `0..size` (partial subsets,
/// gaps, overlaps, mismatched sizes or partition values, zero-byte files, or
/// any slice carrying a [`VortexAccessPlan`]) is left completely untouched with
/// its original ranged slices preserved verbatim. Already-unsliced files
/// (`range: None`) are preserved untouched.
#[must_use]
pub(crate) fn coalesce_full_file_ranges(
    file_groups: &[datafusion::datasource::physical_plan::FileGroup],
) -> Vec<(usize, PartitionedFile)> {
    /// Per-entry action decided after inspecting all slices for a physical path.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CoalesceAction {
        /// Keep the original `PartitionedFile` unchanged.
        KeepOriginal,
        /// Collapse all slices of this path into one unsliced `PartitionedFile`.
        CollapseToUnsliced,
        /// Drop this secondary slice because it was merged into `CollapseToUnsliced`.
        DropMerged,
    }

    let mut entries: Vec<(usize, &PartitionedFile)> = Vec::new();
    for (group_idx, group) in file_groups.iter().enumerate() {
        for file in group.files() {
            entries.push((group_idx, file));
        }
    }
    if entries.is_empty() {
        return Vec::new();
    }

    let mut by_path: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, (_, file)) in entries.iter().enumerate() {
        by_path
            .entry(file.object_meta.location.as_ref())
            .or_default()
            .push(idx);
    }

    let mut actions = vec![CoalesceAction::KeepOriginal; entries.len()];
    for indices in by_path.values() {
        let first = entries[indices[0]].1;
        let file_size = first.object_meta.size;
        let Ok(size_i64) = i64::try_from(file_size) else {
            continue;
        };
        if size_i64 <= 0 {
            continue;
        }
        let mut ranges: Vec<(i64, i64)> = Vec::with_capacity(indices.len());
        let mut eligible = true;
        for &entry_idx in indices {
            let file = entries[entry_idx].1;
            let Some(ref range) = file.range else {
                eligible = false;
                break;
            };
            if file.object_meta.size != file_size
                || file.partition_values != first.partition_values
                || file.extensions.get::<VortexAccessPlan>().is_some()
            {
                eligible = false;
                break;
            }
            ranges.push((range.start, range.end));
        }
        if !eligible {
            continue;
        }
        ranges.sort_unstable();
        let mut cursor = 0_i64;
        let mut contiguous = true;
        for (start, end) in ranges {
            if start != cursor || end <= start {
                contiguous = false;
                break;
            }
            cursor = end;
        }
        if contiguous && cursor == size_i64 {
            actions[indices[0]] = CoalesceAction::CollapseToUnsliced;
            for &entry_idx in &indices[1..] {
                actions[entry_idx] = CoalesceAction::DropMerged;
            }
        }
    }

    let mut out = Vec::with_capacity(entries.len());
    for ((group_idx, file), action) in entries.into_iter().zip(actions) {
        match action {
            CoalesceAction::KeepOriginal => out.push((group_idx, file.clone())),
            CoalesceAction::CollapseToUnsliced => {
                let mut unsliced = file.clone();
                unsliced.range = None;
                out.push((group_idx, unsliced));
            }
            CoalesceAction::DropMerged => {}
        }
    }
    out
}

/// Minimum average granules per file in the first rank-ordered wave for
/// filtered (or non-pre-pruned) `Zoned` Top-K scans.
///
/// Starting at `2` granules/file (~16K rows/file) lets filtered queries
/// (`Q23`–`Q26`) arm the K-th winning bound and push the dynamic bound filter
/// into subsequent waves immediately while geometric `4x` growth keeps total
/// `VortexAccessPlan` opens bounded at `O(files * log4(granules))`.
const MIN_GRANULES_PER_FILE_WAVE: usize = 2;

/// Geometric growth multiplier between consecutive rank-ordered waves so total
/// `VortexAccessPlan` opens stay bounded (`O(files * log(granules))`) even when
/// a selective predicate must scan through many waves.
const ZONED_WAVE_GROWTH_FACTOR: usize = 4;

/// Computes the exact provable pre-scan leading-key cutoff for an unfiltered
/// `ORDER BY col LIMIT heap_limit` query from exact per-granule `(min, max,
/// null_count, non_null)` statistics.
///
/// Returns `Ok(Some(cutoff))` when exact, NaN-free granules guarantee at least
/// `heap_limit` rows with leading key `<= cutoff` under `primary_opts`. Any
/// granule whose `best_possible` is strictly greater than `cutoff`
/// (`Ordering::Greater`) cannot contribute to the top `heap_limit` (not even
/// via ties, which compare `Ordering::Equal`) and may be dropped before opening
/// any scan.
///
/// Pre-admits all temporary bucket and sort scratch memory on `sched_res`
/// BEFORE allocating; returns `Err(())` on reservation failure so the caller
/// can fall back cleanly.
///
/// Caller MUST only invoke this when the Phase 1 scan has NO filter predicate
/// (`predicate.is_none()`).
fn compute_unfiltered_prescan_cutoff(
    prunable_granules: &[(SortVal, usize, usize, GranuleStats)],
    primary_dt: &DataType,
    primary_opts: SortOptions,
    heap_limit: usize,
    base_live_bytes: usize,
    sched_res: &mut FusedReservation,
) -> Result<Option<SortVal>, ()> {
    if heap_limit == 0 || prunable_granules.is_empty() {
        return Ok(None);
    }
    let is_float = matches!(primary_dt, DataType::Float32 | DataType::Float64);

    // Zero-allocation sizing pass for pre-admission.
    let mut bucket_count = 0_usize;
    let mut bucket_heap_bytes = 0_usize;
    for (_, _, _, g) in prunable_granules {
        if !g.exact || (is_float && g.nan_count != Some(0)) {
            continue;
        }
        let total_rows = g.row_range.1.saturating_sub(g.row_range.0);
        if total_rows == 0 {
            continue;
        }
        let (Some(nc), Some(nn)) = (g.null_count, g.non_null) else {
            continue;
        };
        if u64::from(nc).saturating_add(u64::from(nn)) > total_rows {
            continue;
        }
        if nc > 0 {
            bucket_count = bucket_count.saturating_add(1);
        }
        if nn > 0 {
            let raw_worst = if primary_opts.descending {
                g.min.as_ref()
            } else {
                g.max.as_ref()
            };
            if let Some(raw) = raw_worst
                && SortVal::from_stat_scalar(raw, primary_dt).is_some()
            {
                bucket_count = bucket_count.saturating_add(1);
                bucket_heap_bytes = bucket_heap_bytes.saturating_add(stat_scalar_heap_bytes(raw));
            }
        }
    }
    if bucket_count == 0 {
        return Ok(None);
    }

    let vec_bytes = bucket_count
        .saturating_mul(size_of::<(SortVal, u64)>())
        .saturating_add(bucket_heap_bytes);
    if sched_res
        .sync_exact(base_live_bytes.saturating_add(vec_bytes))
        .is_err()
    {
        return Err(());
    }

    let mut buckets: Vec<(SortVal, u64)> = Vec::with_capacity(bucket_count);
    for (_, _, _, g) in prunable_granules {
        if !g.exact || (is_float && g.nan_count != Some(0)) {
            continue;
        }
        let total_rows = g.row_range.1.saturating_sub(g.row_range.0);
        if total_rows == 0 {
            continue;
        }
        let (Some(nc), Some(nn)) = (g.null_count, g.non_null) else {
            continue;
        };
        if u64::from(nc).saturating_add(u64::from(nn)) > total_rows {
            continue;
        }
        if nc > 0 {
            buckets.push((SortVal::Null, u64::from(nc)));
        }
        if nn > 0 {
            let raw_worst = if primary_opts.descending {
                g.min.as_ref()
            } else {
                g.max.as_ref()
            };
            if let Some(worst) =
                raw_worst.and_then(|raw| SortVal::from_stat_scalar(raw, primary_dt))
            {
                buckets.push((worst, u64::from(nn)));
            }
        }
    }

    buckets.sort_unstable_by(|a, b| a.0.cmp_with(&b.0, primary_opts));

    let target = u64::try_from(heap_limit).unwrap_or(u64::MAX);
    let mut cum_rows = 0_u64;
    for (bound, count) in buckets {
        cum_rows = cum_rows.saturating_add(count);
        if cum_rows >= target {
            return Ok(Some(bound));
        }
    }
    Ok(None)
}

/// Sorts half-open `(start, end)` row ranges ascending and merges adjacent or
/// overlapping ranges into minimal disjoint `Range<u64>` spans.
fn coalesce_row_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<std::ops::Range<u64>> {
    ranges.sort_unstable_by_key(|&(start, end)| (start, end));
    let mut merged: Vec<std::ops::Range<u64>> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if start >= end {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && start <= last.end
        {
            if end > last.end {
                last.end = end;
            }
            continue;
        }
        merged.push(start..end);
    }
    merged
}

/// Attaches a [`VortexAccessPlan`] covering `ranges` onto `file`.
fn attach_row_ranges_plan(file: &mut PartitionedFile, mut ranges: Vec<std::ops::Range<u64>>) {
    let plan = if ranges.len() == 1 {
        VortexAccessPlan::default().with_row_range(ranges.pop().expect("single range"))
    } else {
        VortexAccessPlan::default().with_row_ranges(ranges)
    };
    file.extensions.insert(plan);
}

/// Merges a non-empty slice of exact prunable [`GranuleStats`] belonging to one
/// file-wave into a conservative aggregate [`GranuleStats`] whose
/// [`granule_best_possible_value`] equals the best (minimum under `opts`)
/// possible leading-key value across all constituent granules.
fn merge_wave_granule_stats(granules: &[&GranuleStats], dt: &DataType) -> Option<GranuleStats> {
    let first = *granules.first()?;
    let mut min_start = first.row_range.0;
    let mut max_end = first.row_range.1;
    let mut exact = first.exact;
    let mut null_count = first.null_count;
    let mut non_null = first.non_null;
    let mut nan_count = first.nan_count;
    let mut min_val: Option<StatScalar> = None;
    let mut max_val: Option<StatScalar> = None;
    let mut min_known = true;
    let mut max_known = true;
    let asc_opts = SortOptions {
        descending: false,
        nulls_first: false,
    };

    for (idx, &g) in granules.iter().enumerate() {
        if idx > 0 {
            min_start = min_start.min(g.row_range.0);
            max_end = max_end.max(g.row_range.1);
            exact &= g.exact;
            null_count = match (null_count, g.null_count) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                _ => None,
            };
            non_null = match (non_null, g.non_null) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                _ => None,
            };
            nan_count = match (nan_count, g.nan_count) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                _ => None,
            };
        }
        if g.non_null != Some(0) {
            if min_known {
                match (&min_val, &g.min) {
                    (None, Some(cand)) => min_val = Some(cand.clone()),
                    (Some(cur), Some(cand)) => {
                        match (
                            SortVal::from_stat_scalar(cur, dt),
                            SortVal::from_stat_scalar(cand, dt),
                        ) {
                            (Some(a), Some(b)) if b.cmp_with(&a, asc_opts) == Ordering::Less => {
                                min_val = Some(cand.clone());
                            }
                            (Some(_), Some(_)) => {}
                            _ => {
                                min_val = None;
                                min_known = false;
                            }
                        }
                    }
                    (_, None) => {
                        min_val = None;
                        min_known = false;
                    }
                }
            }
            if max_known {
                match (&max_val, &g.max) {
                    (None, Some(cand)) => max_val = Some(cand.clone()),
                    (Some(cur), Some(cand)) => {
                        match (
                            SortVal::from_stat_scalar(cur, dt),
                            SortVal::from_stat_scalar(cand, dt),
                        ) {
                            (Some(a), Some(b)) if b.cmp_with(&a, asc_opts) == Ordering::Greater => {
                                max_val = Some(cand.clone());
                            }
                            (Some(_), Some(_)) => {}
                            _ => {
                                max_val = None;
                                max_known = false;
                            }
                        }
                    }
                    (_, None) => {
                        max_val = None;
                        max_known = false;
                    }
                }
            }
        }
    }

    Some(GranuleStats {
        row_range: (min_start, max_end),
        min: min_val,
        max: max_val,
        non_null,
        null_count,
        nan_count,
        sum_i128: None,
        sum_overflow: false,
        dict_code_range: None,
        exact,
    })
}

/// Attempts to expand unsliced Vortex files in `raw_morsels` into batched
/// per-file wave [`TopKMorsel`]s ordered by exact `Zoned` leading-column bounds
/// (`min` ASC or `max` DESC, preserving `NULLS FIRST`/`NULLS LAST`, `NaN`s, and
/// ties).
///
/// - When `!has_predicate`, computes the exact provable `heap_limit`-th row
///   `max_bound` (ASC) / `min_bound` (DESC) cutoff from exact per-granule
///   statistics, immediately drops every granule with `best_possible > cutoff`,
///   and coalesces surviving granules per file into ONE [`VortexAccessPlan`]
///   per surviving file.
/// - When `has_predicate` (or when the unfiltered pre-scan cutoff prunes zero
///   granules), groups globally rank-ordered granules into progressive
///   multi-granule waves per file (coalescing each file-wave's row ranges into
///   ONE [`VortexAccessPlan`]) so `opener.open_scan_batches` is called
///   `O(files * log(granules))` times instead of once per granule while
///   preserving strict monotonicity for early-stop pruning.
/// - Returns `Ok(None)` when `Zoned` bounds cannot prune any granule (all
///   granules share identical `best_possible` with no unprunable prefix) or
///   when `sched_res` cannot pre-admit the scheduling buffers, restoring
///   `sched_res` to `caller_live_bytes` for clean fallback to `split_morsels`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
#[expect(
    clippy::too_many_arguments,
    reason = "zoned granule expansion binds session, store, primary sort metadata, limit, predicate flag, reservation, and cancel token"
)]
async fn try_expand_zoned_granule_morsels(
    raw_morsels: &[TopKMorsel],
    session: &VortexSession,
    object_store: &Arc<dyn datafusion::object_store::ObjectStore>,
    leading_col_name: &str,
    primary_dt: &DataType,
    primary_opts: SortOptions,
    heap_limit: usize,
    has_predicate: bool,
    caller_live_bytes: usize,
    sched_res: &mut FusedReservation,
    mut opened_files: Option<&mut [Option<Arc<vortex::file::VortexFile>>]>,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<(Vec<TopKMorsel>, usize, usize)>> {
    /// Exact per-zone temporary decode vector overhead (`GranuleStats` plus
    /// `mins`, `maxs`, `min_truncs`, `max_truncs`, `nulls`, `nans` vectors)
    /// charged BEFORE decoding `Zoned` stats arrays.
    const PER_ZONE_DECODE_VEC_BYTES: usize = size_of::<GranuleStats>()
        + size_of::<Option<StatScalar>>() * 2
        + size_of::<bool>() * 2
        + size_of::<Option<u64>>() * 2;
    let per_zone_payload_est = if matches!(
        primary_dt,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    ) {
        384_usize
    } else {
        128_usize
    };
    let per_zone_decode_est_bytes = PER_ZONE_DECODE_VEC_BYTES.saturating_add(per_zone_payload_est);

    let mut unsliced_count = 0_usize;
    let mut unsliced_owned_bytes = 0_usize;
    for m in raw_morsels {
        if m.file.range.is_none() && m.file.extensions.get::<VortexAccessPlan>().is_none() {
            unsliced_count = unsliced_count.saturating_add(1);
            unsliced_owned_bytes =
                unsliced_owned_bytes.saturating_add(partitioned_file_owned_bytes(&m.file));
        }
    }
    if unsliced_count == 0 {
        return Ok(None);
    }

    // 1. Pre-admit `unsliced_files` clones and header table BEFORE cloning.
    let unsliced_vec_bytes = unsliced_count
        .saturating_mul(size_of::<(usize, PartitionedFile)>())
        .saturating_add(unsliced_owned_bytes);
    let opened_headers_vec_bytes =
        unsliced_count.saturating_mul(size_of::<(usize, Option<OpenedZonedColumnHeader>)>());
    if sched_res
        .sync_exact(
            caller_live_bytes
                .saturating_add(unsliced_vec_bytes)
                .saturating_add(opened_headers_vec_bytes),
        )
        .is_err()
    {
        return Ok(None);
    }

    let mut unsliced_files: Vec<(usize, PartitionedFile)> = Vec::with_capacity(unsliced_count);
    for (idx, m) in raw_morsels.iter().enumerate() {
        if m.file.range.is_none() && m.file.extensions.get::<VortexAccessPlan>().is_none() {
            unsliced_files.push((idx, m.file.clone()));
        }
    }

    // 2. Open files concurrently and count `Zoned` spans + `total_nzones`
    //    WITHOUT allocating `Vec<ZonedLayoutSpan>` or decoding stats arrays.
    let opened_results: Vec<(usize, DataFusionResult<Option<OpenedZonedColumnHeader>>)> =
        futures_util::stream::iter(unsliced_files)
            .map(|(idx, file)| async move {
                let res = open_primary_col_zoned_header(
                    session,
                    object_store,
                    &file,
                    leading_col_name,
                    cancel,
                )
                .await;
                (idx, res)
            })
            .buffer_unordered(ZONED_BOUND_READ_CONCURRENCY)
            .collect()
            .await;

    let mut opened_headers: Vec<(usize, OpenedZonedColumnHeader)> =
        Vec::with_capacity(unsliced_count);
    let mut total_nzones = 0_usize;
    let mut total_spans = 0_usize;
    for (idx, res) in opened_results {
        if let Some(header) = res? {
            if let Some(slot_map) = opened_files.as_deref_mut()
                && let Some(slot) = slot_map.get_mut(raw_morsels[idx].file_idx as usize)
            {
                *slot = Some(Arc::clone(&header.file));
            }
            total_spans = total_spans.saturating_add(header.span_count);
            total_nzones = total_nzones.saturating_add(header.total_nzones);
            opened_headers.push((idx, header));
        }
    }
    if total_nzones <= 1 {
        drop(opened_headers);
        let _ = sched_res.sync_exact(caller_live_bytes);
        return Ok(None);
    }

    // 3. Pre-admit `Vec<ZonedLayoutSpan>` materialization + decoded `Zoned`
    //    stats buffers + temporary decode vectors + `per_morsel_granules`
    //    BEFORE materializing any span vector or reading any stats segments.
    let headers_live_bytes = opened_headers
        .capacity()
        .saturating_mul(size_of::<(usize, OpenedZonedColumnHeader)>());
    let opened_plans_live_bytes = opened_headers
        .len()
        .saturating_mul(size_of::<(usize, OpenedZonedColumnPlan)>())
        .saturating_add(total_spans.saturating_mul(size_of::<ZonedLayoutSpan>()));
    let per_morsel_slot_bytes = raw_morsels
        .len()
        .saturating_mul(size_of::<Option<Vec<GranuleStats>>>());
    let stats_decode_est_bytes = total_nzones.saturating_mul(per_zone_decode_est_bytes);
    if sched_res
        .sync_exact(
            caller_live_bytes
                .saturating_add(headers_live_bytes)
                .saturating_add(opened_plans_live_bytes)
                .saturating_add(per_morsel_slot_bytes)
                .saturating_add(stats_decode_est_bytes),
        )
        .is_err()
    {
        drop(opened_headers);
        let _ = sched_res.sync_exact(caller_live_bytes);
        return Ok(None);
    }

    let mut opened_plans: Vec<(usize, OpenedZonedColumnPlan)> =
        Vec::with_capacity(opened_headers.len());
    for (idx, header) in opened_headers {
        if let Some(plan) = materialize_zoned_column_plan(header) {
            opened_plans.push((idx, plan));
        }
    }

    let decoded_results: Vec<(usize, DataFusionResult<Option<Vec<GranuleStats>>>)> =
        futures_util::stream::iter(opened_plans)
            .map(|(idx, plan)| async move {
                let res = read_zoned_plan_granules(session, &plan, cancel).await;
                (idx, res)
            })
            .buffer_unordered(ZONED_BOUND_READ_CONCURRENCY)
            .collect()
            .await;

    let mut per_morsel_granules: Vec<Option<Vec<GranuleStats>>> = vec![None; raw_morsels.len()];
    let mut granules_live_bytes = per_morsel_granules
        .capacity()
        .saturating_mul(size_of::<Option<Vec<GranuleStats>>>());
    let mut total_granules_decoded = 0_usize;
    let mut prunable_count = 0_usize;
    let mut unprunable_count = 0_usize;
    let mut prunable_best_heap_bytes = 0_usize;
    let mut prunable_stats_heap_bytes = 0_usize;
    for (idx, res) in decoded_results {
        if let Some(granules) = res? {
            granules_live_bytes = granules_live_bytes.saturating_add(
                granules
                    .capacity()
                    .saturating_mul(size_of::<GranuleStats>()),
            );
            for g in &granules {
                granules_live_bytes =
                    granules_live_bytes.saturating_add(granule_stats_heap_bytes(g));
            }
            total_granules_decoded = total_granules_decoded.saturating_add(granules.len());
            per_morsel_granules[idx] = Some(granules);
        }
    }

    // Count classification sizes and variable-length `SortVal` heap bytes BEFORE
    // allocating `unprunable_indices` and `prunable_granules`.
    for maybe_granules in &per_morsel_granules {
        let Some(granules) = maybe_granules else {
            unprunable_count = unprunable_count.saturating_add(1);
            continue;
        };
        for g in granules {
            if let Some(best) = granule_best_possible_value(g, primary_dt, primary_opts) {
                prunable_count = prunable_count.saturating_add(1);
                prunable_best_heap_bytes =
                    prunable_best_heap_bytes.saturating_add(best.heap_bytes());
                prunable_stats_heap_bytes =
                    prunable_stats_heap_bytes.saturating_add(granule_stats_heap_bytes(g));
            } else {
                unprunable_count = unprunable_count.saturating_add(1);
            }
        }
    }

    if prunable_count <= 1 || total_granules_decoded == 0 {
        drop(per_morsel_granules);
        let _ = sched_res.sync_exact(caller_live_bytes);
        return Ok(None);
    }

    // 4. Pre-admit `unprunable_indices` + `prunable_granules` + merge-sort
    //    scratch (`slice::sort_by` allocates at most `len / 2` elements) BEFORE
    //    allocating classification vectors.
    let unprunable_vec_bytes =
        unprunable_count.saturating_mul(size_of::<(usize, Option<(u64, u64)>)>());
    let prunable_vec_bytes = prunable_count
        .saturating_mul(size_of::<(SortVal, usize, usize, GranuleStats)>())
        .saturating_add(prunable_best_heap_bytes);
    let sort_scratch_bytes =
        (prunable_count / 2).saturating_mul(size_of::<(SortVal, usize, usize, GranuleStats)>());
    if sched_res
        .sync_exact(
            caller_live_bytes
                .saturating_add(granules_live_bytes)
                .saturating_add(unprunable_vec_bytes)
                .saturating_add(prunable_vec_bytes)
                .saturating_add(sort_scratch_bytes),
        )
        .is_err()
    {
        drop(per_morsel_granules);
        let _ = sched_res.sync_exact(caller_live_bytes);
        return Ok(None);
    }

    let mut unprunable_indices: Vec<(usize, Option<(u64, u64)>)> =
        Vec::with_capacity(unprunable_count);
    let mut prunable_granules: Vec<(SortVal, usize, usize, GranuleStats)> =
        Vec::with_capacity(prunable_count);

    for (m_idx, maybe_granules) in per_morsel_granules.into_iter().enumerate() {
        let Some(granules) = maybe_granules else {
            unprunable_indices.push((m_idx, None));
            continue;
        };
        for (g_idx, granule) in granules.into_iter().enumerate() {
            if let Some(best) = granule_best_possible_value(&granule, primary_dt, primary_opts) {
                prunable_granules.push((best, m_idx, g_idx, granule));
            } else {
                unprunable_indices.push((m_idx, Some(granule.row_range)));
            }
        }
    }

    prunable_granules.sort_by(|a, b| {
        a.0.cmp_with(&b.0, primary_opts)
            .then_with(|| (a.1, a.2).cmp(&(b.1, b.2)))
    });

    let transient_live_bytes = unprunable_indices
        .capacity()
        .saturating_mul(size_of::<(usize, Option<(u64, u64)>)>())
        .saturating_add(prunable_granules.capacity().saturating_mul(size_of::<(
            SortVal,
            usize,
            usize,
            GranuleStats,
        )>()))
        .saturating_add(prunable_best_heap_bytes)
        .saturating_add(prunable_stats_heap_bytes);

    // 4b. Unfiltered exact pre-scan cutoff: when `predicate.is_none()`, compute
    //     the provable `heap_limit`-th row upper bound and immediately drop
    //     every granule with `best_possible > cutoff` BEFORE scheduling.
    let mut pre_pruned_granules = 0_usize;
    if !has_predicate {
        let Ok(cutoff) = compute_unfiltered_prescan_cutoff(
            &prunable_granules,
            primary_dt,
            primary_opts,
            heap_limit,
            caller_live_bytes.saturating_add(transient_live_bytes),
            sched_res,
        ) else {
            drop(unprunable_indices);
            drop(prunable_granules);
            let _ = sched_res.sync_exact(caller_live_bytes);
            return Ok(None);
        };
        if let Some(ref cutoff_val) = cutoff {
            let keep_len = prunable_granules.partition_point(|(best, ..)| {
                best.cmp_with(cutoff_val, primary_opts) != Ordering::Greater
            });
            pre_pruned_granules = prunable_granules.len().saturating_sub(keep_len);
            prunable_granules.truncate(keep_len);
        }
    }

    // 4c. Zero-selectivity gate: if no granule was pre-pruned, there are no
    //     unprunable files, and every granule has the exact same `best_possible`
    //     bound, no granule can ever be pruned at runtime either. Fall back to
    //     `split_morsels` for full parallelism without startup-bound serialization.
    if pre_pruned_granules == 0
        && unprunable_indices.is_empty()
        && let (Some(first), Some(last)) = (prunable_granules.first(), prunable_granules.last())
        && first.0.cmp_with(&last.0, primary_opts) == Ordering::Equal
    {
        drop(unprunable_indices);
        drop(prunable_granules);
        let _ = sched_res.sync_exact(caller_live_bytes);
        return Ok(None);
    }

    // 5. Batch surviving granules into rank-ordered per-file waves so
    //    `open_scan_batches` is called once per surviving file (unfiltered with
    //    pre-scan pruning) or `O(files * log(granules))` times (filtered /
    //    unpruned) instead of once per granule.
    //    First compute an exact upper bound for pre-admission on `sched_res`.
    let raw_file_count = raw_morsels.len();
    let max_morsels_bound = unprunable_indices
        .len()
        .min(raw_file_count)
        .saturating_add(prunable_granules.len());
    let max_single_file_owned = raw_morsels
        .iter()
        .map(|m| partitioned_file_owned_bytes(&m.file))
        .max()
        .unwrap_or(0);
    let total_granules_remaining = unprunable_indices
        .len()
        .saturating_add(prunable_granules.len());

    // Pre-compute wave slice boundaries so we know the exact morsel count
    // before pre-admitting and allocating `expanded`.
    let mut wave_slices: Vec<(usize, usize)> = Vec::new();
    if !prunable_granules.is_empty() {
        if !has_predicate && pre_pruned_granules > 0 {
            // Unfiltered with provable pre-scan pruning: coalesce all surviving
            // granules per file into ONE `VortexAccessPlan` per surviving file.
            wave_slices.push((0, prunable_granules.len()));
        } else {
            let mut seen_files = vec![false; raw_file_count];
            let mut distinct_files = 0_usize;
            for &(_, m_idx, _, _) in &prunable_granules {
                if !seen_files[m_idx] {
                    seen_files[m_idx] = true;
                    distinct_files = distinct_files.saturating_add(1);
                }
            }
            let mut wave_granules = distinct_files
                .saturating_mul(MIN_GRANULES_PER_FILE_WAVE)
                .max(MIN_GRANULES_PER_FILE_WAVE);
            let mut offset = 0_usize;
            while offset < prunable_granules.len() {
                let end = offset
                    .saturating_add(wave_granules)
                    .min(prunable_granules.len());
                wave_slices.push((offset, end));
                offset = end;
                wave_granules = wave_granules.saturating_mul(ZONED_WAVE_GROWTH_FACTOR);
            }
        }
    }

    let est_morsel_count = unprunable_indices
        .len()
        .min(raw_file_count)
        .saturating_add(
            wave_slices
                .len()
                .saturating_mul(raw_file_count)
                .min(prunable_granules.len()),
        )
        .min(max_morsels_bound);
    let est_ranges_bytes = total_granules_remaining
        .saturating_mul(size_of::<(u64, u64)>().saturating_add(size_of::<std::ops::Range<u64>>()));
    let est_wave_scratch_bytes = raw_file_count
        .saturating_mul(size_of::<Option<usize>>().saturating_add(size_of::<Vec<usize>>()))
        .saturating_add(total_granules_remaining.saturating_mul(size_of::<usize>()));
    let est_expanded_bytes = est_morsel_count
        .saturating_mul(size_of::<TopKMorsel>().saturating_add(max_single_file_owned))
        .saturating_add(est_ranges_bytes)
        .saturating_add(prunable_stats_heap_bytes);

    if sched_res
        .sync_exact(
            caller_live_bytes
                .saturating_add(transient_live_bytes)
                .saturating_add(est_wave_scratch_bytes)
                .saturating_add(est_expanded_bytes),
        )
        .is_err()
    {
        drop(unprunable_indices);
        drop(prunable_granules);
        let _ = sched_res.sync_exact(caller_live_bytes);
        return Ok(None);
    }

    let mut expanded = Vec::with_capacity(est_morsel_count);
    let mut expanded_owned_bytes = 0_usize;

    // 5a. Coalesce unprunable granules per file (whole-file or merged ranges).
    if !unprunable_indices.is_empty() {
        /// Per-file accumulator for unprunable granules.
        enum UnprunableFileAccum {
            /// Entire file is unprunable (no `VortexAccessPlan` override).
            WholeFile,
            /// Subset of unprunable granule row ranges within the file.
            Ranges(Vec<(u64, u64)>),
        }

        let mut per_file: Vec<Option<UnprunableFileAccum>> =
            (0..raw_file_count).map(|_| None).collect();
        let mut file_order: Vec<usize> = Vec::new();
        for (m_idx, row_range) in unprunable_indices {
            if per_file[m_idx].is_none() {
                file_order.push(m_idx);
            }
            match (&mut per_file[m_idx], row_range) {
                (slot, None) => *slot = Some(UnprunableFileAccum::WholeFile),
                (Some(UnprunableFileAccum::WholeFile), Some(_)) => {}
                (Some(UnprunableFileAccum::Ranges(v)), Some(r)) => v.push(r),
                (slot @ None, Some(r)) => *slot = Some(UnprunableFileAccum::Ranges(vec![r])),
            }
        }
        for m_idx in file_order {
            let base = &raw_morsels[m_idx];
            let mut file = base.file.clone();
            let granule_count = match per_file[m_idx].take() {
                Some(UnprunableFileAccum::WholeFile) | None => 1,
                Some(UnprunableFileAccum::Ranges(raw_ranges)) => {
                    let count = raw_ranges.len();
                    let merged = coalesce_row_ranges(raw_ranges);
                    if merged.is_empty() {
                        continue;
                    }
                    attach_row_ranges_plan(&mut file, merged);
                    count
                }
            };
            expanded_owned_bytes =
                expanded_owned_bytes.saturating_add(partitioned_file_owned_bytes(&file));
            expanded.push(TopKMorsel {
                group_idx: base.group_idx,
                file,
                file_idx: base.file_idx,
                granule_stats: None,
                ordered_prunable: false,
                granule_count,
            });
        }
    }

    // 5b. Emit rank-ordered per-file wave morsels preserving global
    //     monotonicity of `best_possible` across all waves and within each wave.
    for (wave_start, wave_end) in wave_slices {
        let wave = &prunable_granules[wave_start..wave_end];
        let mut file_slot: Vec<Option<usize>> = vec![None; raw_file_count];
        let mut file_buckets: Vec<(usize, usize, Vec<usize>)> = Vec::new();
        for (local_idx, &(_, m_idx, _, _)) in wave.iter().enumerate() {
            if let Some(bucket_idx) = file_slot[m_idx] {
                file_buckets[bucket_idx].2.push(local_idx);
            } else {
                let bucket_idx = file_buckets.len();
                file_slot[m_idx] = Some(bucket_idx);
                // `local_idx` is the first granule for `m_idx` in this
                // `best`-sorted wave, so `wave[local_idx].0` is the exact
                // minimum `best_possible` for this file in this wave.
                file_buckets.push((m_idx, local_idx, vec![local_idx]));
            }
        }
        file_buckets.sort_by(|a, b| {
            wave[a.1]
                .0
                .cmp_with(&wave[b.1].0, primary_opts)
                .then_with(|| a.0.cmp(&b.0))
        });

        for (m_idx, _first_idx, local_indices) in file_buckets {
            let base = &raw_morsels[m_idx];
            let mut raw_ranges: Vec<(u64, u64)> = Vec::with_capacity(local_indices.len());
            let mut stat_refs: Vec<&GranuleStats> = Vec::with_capacity(local_indices.len());
            for &li in &local_indices {
                let g = &wave[li].3;
                raw_ranges.push(g.row_range);
                stat_refs.push(g);
            }
            let merged_ranges = coalesce_row_ranges(raw_ranges);
            if merged_ranges.is_empty() {
                continue;
            }
            let merged_stats = merge_wave_granule_stats(&stat_refs, primary_dt);
            let ordered_prunable = merged_stats.is_some();
            let stats_bytes = merged_stats.as_ref().map_or(0, granule_stats_heap_bytes);
            let mut file = base.file.clone();
            attach_row_ranges_plan(&mut file, merged_ranges);
            expanded_owned_bytes = expanded_owned_bytes
                .saturating_add(partitioned_file_owned_bytes(&file))
                .saturating_add(stats_bytes);
            expanded.push(TopKMorsel {
                group_idx: base.group_idx,
                file,
                file_idx: base.file_idx,
                granule_stats: merged_stats,
                ordered_prunable,
                granule_count: local_indices.len(),
            });
        }
    }

    Ok(Some((expanded, expanded_owned_bytes, pre_pruned_granules)))
}

/// Footer-derived uncompressed-size state for Phase 2 payload pre-admission.
enum Phase2FooterBound {
    /// Pre-open stage before touching object storage (uses physical file size
    /// floored by `64 B/value`).
    PreOpen,
    /// Proven exact uncompressed byte total for all projected variable-length
    /// and nested columns from the Vortex footer's `UncompressedSizeInBytes`
    /// metadata.
    UncompressedBytes(usize),
}

/// Estimates a decoded byte upper bound for one Phase 2 file gather over
/// `row_count` selected rows BEFORE materializing the batch.
///
/// Fixed-width columns are bounded by their exact per-row Arrow buffer widths
/// plus null validity bitmaps. Variable-length and nested columns reserve their
/// exact per-row structural buffers (offsets, views, validity) plus a payload
/// bound governed by `footer_bound`.
fn estimate_phase2_payload_bytes(
    output_schema: &SchemaRef,
    phase2_col_remap: Option<&[usize]>,
    row_count: usize,
    file_size_bytes: usize,
    footer_bound: Phase2FooterBound,
) -> usize {
    if row_count == 0 {
        return 0;
    }
    let validity_bytes = row_count.div_ceil(8);
    let mut seen_p2_cols: Vec<usize> = Vec::new();
    let mut fixed_and_overhead_bytes = 0usize;
    let mut varlen_or_nested_cols = 0usize;
    for (out_idx, field) in output_schema.fields().iter().enumerate() {
        if let Some(remap) = phase2_col_remap {
            let p2_idx = remap[out_idx];
            if seen_p2_cols.contains(&p2_idx) {
                continue;
            }
            seen_p2_cols.push(p2_idx);
        }
        let field_validity = if field.is_nullable() {
            validity_bytes
        } else {
            0
        };
        let col_overhead = match field.data_type() {
            DataType::Utf8 | DataType::Binary => {
                varlen_or_nested_cols = varlen_or_nested_cols.saturating_add(1);
                row_count
                    .saturating_add(1)
                    .saturating_mul(size_of::<i32>())
                    .saturating_add(field_validity)
            }
            DataType::LargeUtf8 | DataType::LargeBinary => {
                varlen_or_nested_cols = varlen_or_nested_cols.saturating_add(1);
                row_count
                    .saturating_add(1)
                    .saturating_mul(size_of::<i64>())
                    .saturating_add(field_validity)
            }
            DataType::Utf8View | DataType::BinaryView => {
                varlen_or_nested_cols = varlen_or_nested_cols.saturating_add(1);
                row_count.saturating_mul(16).saturating_add(field_validity)
            }
            DataType::Boolean => row_count.div_ceil(8).saturating_add(field_validity),
            DataType::FixedSizeBinary(w) => row_count
                .saturating_mul(usize::try_from(*w).unwrap_or(0))
                .saturating_add(field_validity),
            other => {
                if let Some(width) = other.primitive_width() {
                    row_count
                        .saturating_mul(width)
                        .saturating_add(field_validity)
                } else {
                    varlen_or_nested_cols = varlen_or_nested_cols.saturating_add(1);
                    row_count
                        .saturating_mul(size_of::<i64>())
                        .saturating_add(field_validity)
                }
            }
        };
        fixed_and_overhead_bytes = fixed_and_overhead_bytes.saturating_add(col_overhead);
    }
    let varlen_payload_bound = if varlen_or_nested_cols > 0 {
        let compressed_floor = varlen_or_nested_cols
            .saturating_mul(row_count)
            .saturating_mul(64);
        match footer_bound {
            Phase2FooterBound::UncompressedBytes(uncompressed_bytes) => {
                uncompressed_bytes.max(file_size_bytes)
            }
            Phase2FooterBound::PreOpen => file_size_bytes.max(compressed_floor),
        }
    } else {
        0
    };
    fixed_and_overhead_bytes.saturating_add(varlen_payload_bound)
}

/// Fetches the strictly ascending `row_ranks` rows from one touched physical
/// Vortex file via one coalesced `Selection::IncludeByIndex` scan, reusing any
/// Phase-1 retained [`vortex::file::VortexFile`] handle (for zero-IO footer
/// pre-admission) without intermediate batch concatenation.
///
/// When `opened_file` is `None` and variable-length/nested columns require
/// footer inspection, opens the footer locally via
/// [`crate::oracle::vortex_scan::open_session_footer`], increments
/// `files_opened_metric` immediately, and drops the fallback footer before
/// opening the payload scan stream.
///
/// Pre-admits transient selection buffers, `file_batches` vector backing, a
/// pre-open floor BEFORE any Phase-2 I/O, and a proven decoded payload upper
/// bound from the Vortex footer's `UncompressedSizeInBytes` metadata BEFORE
/// `opener.open(file)` / `stream.next()` materializes the projected batch.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if the file cannot be opened/read, if
/// `cancel` triggers, if memory reservation exceeds the pool limit, or if the
/// returned row count does not match `row_ranks.len()`.
#[expect(
    clippy::too_many_arguments,
    reason = "Phase 2 file gather receives store, session, retained file handle, schema, remap, varlen columns, metrics, reservation, and cancellation handles"
)]
async fn fetch_phase2_file(
    opener: &Arc<dyn FileOpener>,
    object_store: &Arc<dyn datafusion::object_store::ObjectStore>,
    vortex_session: &VortexSession,
    base_file: &PartitionedFile,
    opened_file: Option<&Arc<vortex::file::VortexFile>>,
    row_ranks: Vec<(u64, usize)>,
    output_schema: &SchemaRef,
    phase2_col_remap: Option<&[usize]>,
    phase2_varlen_col_names: &[String],
    phase2_selected_rows_metric: Option<&Count>,
    files_opened_metric: &Count,
    res: &mut FusedReservation,
    base_retained_bytes: usize,
    cancel: &CancellationToken,
) -> DataFusionResult<Phase2FetchedFile> {
    check_cancelled(Some(cancel))?;
    let sel_bytes = row_ranks.len().saturating_mul(size_of::<u64>());
    let file_size_bytes = usize::try_from(base_file.object_meta.size).unwrap_or(usize::MAX);
    let pre_open_est = estimate_phase2_payload_bytes(
        output_schema,
        phase2_col_remap,
        row_ranks.len(),
        file_size_bytes,
        Phase2FooterBound::PreOpen,
    );
    let with_sel_base = base_retained_bytes.saturating_add(sel_bytes);
    // Stage 1 pre-admission: refuse incompressible wide files and large row
    // counts BEFORE any Phase-2 object-store read.
    res.sync_exact(with_sel_base.saturating_add(pre_open_est))?;

    // Stage 2 pre-admission: when variable-length or nested columns are
    // projected, inspect the Vortex file footer's `UncompressedSizeInBytes`
    // metadata BEFORE calling `opener.open(file)` / `stream.next()` so highly
    // compressible wide payloads (tiny on-disk file, huge decoded strings) are
    // refused before payload materialization. Reuses Phase 1's retained
    // `VortexFile` handle whenever available to avoid redundant footer opens;
    // any fallback footer stays strictly local and is dropped immediately after
    // reading its stats.
    let est_payload_bytes = if !phase2_varlen_col_names.is_empty() && !row_ranks.is_empty() {
        let uncompressed_opt = if let Some(vxf) = opened_file {
            footer_varlen_uncompressed_bytes(vxf.footer(), phase2_varlen_col_names)
        } else {
            let open_footer_fut = crate::oracle::vortex_scan::open_session_footer(
                vortex_session,
                object_store,
                base_file,
            );
            let footer = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                opened = open_footer_fut => opened?,
            };
            // Record the fallback open immediately so `files_opened` stays
            // accurate even if a subsequent pre-admission or scan step fails.
            files_opened_metric.add(1);
            let uncompressed = footer_varlen_uncompressed_bytes(&footer, phase2_varlen_col_names);
            drop(footer);
            uncompressed
        };
        let Some(uncompressed_bytes) = uncompressed_opt else {
            return Err(DataFusionError::ResourcesExhausted(format!(
                "VortexTopKScanExec[phase2_fetch]: refusing Phase-2 payload materialization for {} because footer lacks exact UncompressedSizeInBytes statistics for all projected variable-length/nested columns ({phase2_varlen_col_names:?})",
                base_file.object_meta.location
            )));
        };
        let decoded_est = estimate_phase2_payload_bytes(
            output_schema,
            phase2_col_remap,
            row_ranks.len(),
            file_size_bytes,
            Phase2FooterBound::UncompressedBytes(uncompressed_bytes),
        )
        .max(pre_open_est);
        res.sync_exact(with_sel_base.saturating_add(decoded_est))?;
        decoded_est
    } else {
        pre_open_est
    };
    let mut sorted_indices: Vec<u64> = Vec::with_capacity(row_ranks.len());
    for &(r, _) in &row_ranks {
        sorted_indices.push(r);
    }
    let strict = StrictSortedBuffer::try_new(Buffer::from(sorted_indices))
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let selection = Selection::IncludeByIndex(strict);
    let mut file = base_file.clone();
    file.range = None;
    let _ = std::mem::take(&mut file.extensions);
    let file = file.with_extension(VortexAccessPlan::default().with_selection(selection));

    // Instrument the actual `Selection::IncludeByIndex` selected-row count
    // directly at the Vortex `FileOpener::open` read boundary.
    if let Some(counter) = phase2_selected_rows_metric
        && let Some(selected_rows) =
            file.extensions
                .get::<VortexAccessPlan>()
                .and_then(|plan| match plan.selection() {
                    Some(Selection::IncludeByIndex(indices)) => Some(indices.len()),
                    _ => None,
                })
    {
        counter.add(selected_rows);
    }

    let open_fut = opener.open(file)?;
    let mut stream = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = open_fut => res?,
    };
    let mut file_batches: Vec<RecordBatch> = Vec::new();
    let mut file_batches_bytes = 0usize;
    let mut total_rows = 0usize;
    loop {
        let next_batch = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            item = stream.next() => item,
        };
        let Some(batch) = next_batch else {
            break;
        };
        let b = batch?;
        let n = b.num_rows();
        if n > 0 {
            total_rows = total_rows.saturating_add(n);
            file_batches_bytes = file_batches_bytes.saturating_add(b.get_array_memory_size());
            let projected_cap = if file_batches.len() == file_batches.capacity() {
                file_batches.capacity().saturating_mul(2).max(4)
            } else {
                file_batches.capacity()
            };
            let projected_vec_bytes = projected_cap.saturating_mul(size_of::<RecordBatch>());
            res.sync_exact(
                with_sel_base
                    .saturating_add(file_batches_bytes.max(est_payload_bytes))
                    .saturating_add(projected_vec_bytes),
            )?;
            file_batches.push(b);
        }
    }
    drop(stream);
    if total_rows != row_ranks.len() {
        return Err(DataFusionError::Execution(format!(
            "VortexTopKScanExec Phase 2 row count mismatch: expected {}, got {total_rows}",
            row_ranks.len()
        )));
    }
    let file_batches_vec_bytes = file_batches
        .capacity()
        .saturating_mul(size_of::<RecordBatch>());
    res.sync_exact(
        base_retained_bytes
            .saturating_add(file_batches_bytes)
            .saturating_add(file_batches_vec_bytes),
    )?;
    Ok(Phase2FetchedFile {
        batches: file_batches,
        row_ranks,
        batch_bytes: file_batches_bytes,
        batches_vec_bytes: file_batches_vec_bytes,
    })
}

/// Executes one bounded Phase 2 concurrent winner-gather worker claiming
/// RowId-sorted per-file requests from `tasks` until exhausted.
///
/// Pre-admits per-worker rank-vector memory, transient selection/stream
/// buffers, estimated projected payload bytes, fetched batch arrays, and
/// output container backing against `pool` before allocating.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if any claimed file gather fails, if `cancel`
/// triggers, or if reserving fetched payload bytes exceeds `pool`.
#[expect(
    clippy::too_many_arguments,
    reason = "Phase 2 gather worker receives shared query-scoped handles"
)]
async fn run_phase2_gather_worker(
    opener: Arc<dyn FileOpener>,
    object_store: Arc<dyn datafusion::object_store::ObjectStore>,
    vortex_session: VortexSession,
    handles: Arc<Phase2FileHandles>,
    tasks: Arc<Vec<std::sync::Mutex<Option<Phase2FileTask>>>>,
    cursor: Arc<AtomicUsize>,
    output_schema: SchemaRef,
    phase2_col_remap: Option<Vec<usize>>,
    phase2_varlen_col_names: Arc<[String]>,
    phase2_selected_rows_metric: Option<Count>,
    substrate: TopKSubstrateMetrics,
    pool: Arc<dyn MemoryPool>,
    cancel: CancellationToken,
) -> DataFusionResult<Phase2WorkerOutput> {
    let mut worker_res = FusedReservation::new("VortexTopKScanExec[phase2_fetch]", &pool);
    let mut worker_batches: Vec<Phase2GatheredFile> = Vec::new();
    let mut worker_retained_bytes = 0usize;
    let mut w_files_opened = 0usize;
    let mut w_scans_built = 0usize;
    let mut w_bytes_read = 0usize;

    loop {
        check_cancelled(Some(&cancel))?;
        let idx = cursor.fetch_add(1, AtomicOrdering::Relaxed);
        let Some(slot) = tasks.get(idx) else {
            break;
        };
        let Some(task) = slot
            .lock()
            .map_err(|_| DataFusionError::Execution("phase2 gather slot lock poisoned".to_owned()))?
            .take()
        else {
            continue;
        };
        let rank_bytes = task
            .row_ranks
            .capacity()
            .saturating_mul(size_of::<(u64, usize)>());
        let worker_vec_bytes = worker_batches
            .capacity()
            .saturating_mul(size_of::<Phase2GatheredFile>());
        let in_flight_base = worker_vec_bytes
            .saturating_add(worker_retained_bytes)
            .saturating_add(rank_bytes);
        worker_res.sync_exact(in_flight_base)?;

        let win_idx = task.win_idx;
        let p2_file = &handles.winning_files[win_idx];
        if !handles.opened_file_flags[win_idx].swap(true, AtomicOrdering::AcqRel) {
            w_files_opened = w_files_opened.saturating_add(1);
        }
        w_scans_built = w_scans_built.saturating_add(1);
        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(p2_file));
        let fetched = fetch_phase2_file(
            &opener,
            &object_store,
            &vortex_session,
            p2_file,
            handles.opened_files[win_idx].as_ref(),
            task.row_ranks,
            &output_schema,
            phase2_col_remap.as_deref(),
            &phase2_varlen_col_names,
            phase2_selected_rows_metric.as_ref(),
            &substrate.files_opened,
            &mut worker_res,
            in_flight_base,
            &cancel,
        )
        .await?;
        let Phase2FetchedFile {
            batches: file_batches,
            row_ranks,
            batch_bytes,
            batches_vec_bytes: file_batches_vec_bytes,
        } = fetched;
        let next_retained = worker_retained_bytes
            .saturating_add(rank_bytes)
            .saturating_add(batch_bytes)
            .saturating_add(file_batches_vec_bytes);
        let projected_cap = if worker_batches.len() == worker_batches.capacity() {
            worker_batches.capacity().saturating_mul(2).max(4)
        } else {
            worker_batches.capacity()
        };
        let projected_vec_bytes = projected_cap.saturating_mul(size_of::<Phase2GatheredFile>());
        worker_res.sync_exact(next_retained.saturating_add(projected_vec_bytes))?;
        worker_retained_bytes = next_retained;
        worker_batches.push((file_batches, row_ranks));
        let actual_vec_bytes = worker_batches
            .capacity()
            .saturating_mul(size_of::<Phase2GatheredFile>());
        worker_res.sync_exact(worker_retained_bytes.saturating_add(actual_vec_bytes))?;
    }

    substrate.files_opened.add(w_files_opened);
    substrate.scans_built.add(w_scans_built);
    substrate.bytes_read.add(w_bytes_read);

    Ok((worker_batches, worker_retained_bytes, worker_res))
}

/// Substrate diagnostic counter handles emitted by [`VortexTopKScanExec`].
#[derive(Clone)]
struct TopKSubstrateMetrics {
    /// Storage files opened across Phase 1 and Phase 2 workers.
    files_opened: Count,
    /// Physical scans built across Phase 1 and Phase 2 workers.
    scans_built: Count,
    /// Column segments scanned across Phase 1 workers.
    segments_scanned: Count,
    /// Scheduled storage bytes scanned across Phase 1 and Phase 2 workers.
    bytes_read: Count,
    /// Nanoseconds spent scheduling scan morsels (allocated only when `work_diagnostics_enabled()`).
    scan_schedule_ns: Option<Count>,
    /// Nanoseconds spent decoding/scanning batches (allocated only when `work_diagnostics_enabled()`).
    decode_ns: Option<Count>,
}

/// Executes one Phase 1 work-stealing worker, returning its bounded Top-K
/// candidate entries, owned candidate-key heap bytes, and retained
/// [`FusedReservation`].
///
/// When `morsel.ordered_prunable` is `true` and the claimed granule's exact
/// min/max bound strictly exceeds the active Top-K threshold, sets
/// `stop_claiming` and terminates claiming immediately so sibling workers do
/// not claim remaining tail granules.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if opening or decoding a Vortex scan batch
/// fails, if `worker_cancel` is cancelled, or if reserving worker heap memory
/// exceeds the pool limit.
#[expect(
    clippy::too_many_arguments,
    reason = "Phase 1 worker receives shared query-scoped handles"
)]
async fn run_phase1_worker(
    spec: Arc<TopKScanSpec>,
    phase1_scan: Arc<Phase1ScanHandle>,
    worker_slot: usize,
    morsels: Arc<Vec<std::sync::Mutex<Option<TopKMorsel>>>>,
    cursor: Arc<AtomicUsize>,
    stop_claiming: Arc<AtomicBool>,
    object_store: Arc<dyn object_store::ObjectStore>,
    needed_cols: Arc<[usize]>,
    pool: Arc<dyn MemoryPool>,
    shared_dicts: Arc<SharedProbeDictCache>,
    shared_bound: Arc<SharedTopKBound>,
    granules_pruned_metric: Option<datafusion::physical_plan::metrics::Count>,
    prepared_tiles_metric: Option<datafusion::physical_plan::metrics::Count>,
    opened_file_flags: Arc<Vec<AtomicBool>>,
    substrate: TopKSubstrateMetrics,
    worker_cancel: CancellationToken,
) -> DataFusionResult<(Vec<HeapEntry>, usize, FusedReservation)> {
    let heap_limit = spec.heap_limit();
    let mut ctx = phase1_scan.source.vortex_session().create_execution_ctx();
    let mut resolver =
        SpanProbeDictResolver::new(shared_dicts, &pool, "VortexTopKScanExec[prim_dict_probe]");
    let mut tracked = FusedReservation::new("VortexTopKScanExec[phase1_worker]", &pool);
    let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
    let initial_worker_backing = heap_limit
        .saturating_add(1)
        .saturating_mul(std::mem::size_of::<HeapEntry>())
        .saturating_add(TopKPrimaryScratch::required_bytes_for_data_type(primary_dt));
    // Admit worker heap backing and boxed tile scratch BEFORE allocating.
    tracked.sync_exact(initial_worker_backing)?;
    let mut primary_tile_scratch = TopKPrimaryScratch::for_data_type(primary_dt);
    let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(heap_limit + 1);
    let mut heap_bytes = 0usize;
    let mut row_idx_buf: Vec<u64> = Vec::new();
    let mut row_idx_valid_buf: Vec<u8> = Vec::new();
    let mut w_files_opened = 0usize;
    let mut w_scans_built = 0usize;
    let mut w_segments_scanned = 0usize;
    let mut w_bytes_read = 0usize;
    let mut w_decode_ns = 0u64;
    let record_decode_ns = substrate.decode_ns.is_some();

    loop {
        check_cancelled(Some(&worker_cancel))?;
        if stop_claiming.load(AtomicOrdering::Acquire) {
            break;
        }
        let idx = cursor.fetch_add(1, AtomicOrdering::Relaxed);
        let Some(slot) = morsels.get(idx) else {
            break;
        };
        let Some(morsel) = slot
            .lock()
            .map_err(|_| DataFusionError::Execution("top-k morsel slot lock poisoned".to_owned()))?
            .take()
        else {
            continue;
        };
        if can_prune_morsel_by_bounds(&morsel, &spec, &heap, &shared_bound) {
            if let Some(counter) = &granules_pruned_metric {
                counter.add(morsel.granule_count);
            }
            if morsel.ordered_prunable {
                stop_claiming.store(true, AtomicOrdering::Release);
                break;
            }
            continue;
        }
        if !opened_file_flags[morsel.file_idx as usize].swap(true, AtomicOrdering::AcqRel) {
            w_files_opened = w_files_opened.saturating_add(1);
        }
        w_scans_built = w_scans_built.saturating_add(1);
        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
        let open_fut = phase1_scan.source.open_scan_batches(
            Arc::clone(&object_store),
            &phase1_scan.config,
            morsel.group_idx,
            morsel.file.clone(),
        )?;
        let mut stream = tokio::select! {
            biased;
            () = worker_cancel.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            res = open_fut => res?,
        };
        loop {
            let next_item = tokio::select! {
                biased;
                () = worker_cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                item = stream.next() => item,
            };
            let Some(item) = next_item else {
                break;
            };
            let batch = item?;
            let decode_start = record_decode_ns.then(std::time::Instant::now);
            let segs = peel_scan_batch(batch, &needed_cols, &mut ctx)?;
            for seg in &segs {
                if seg.len == 0 {
                    continue;
                }
                w_segments_scanned = w_segments_scanned.saturating_add(1);
                check_cancelled(Some(&worker_cancel))?;
                let (row_indices, row_idx_buf_bytes) = if spec.direct_emit_map.is_some() {
                    (None, 0_usize)
                } else {
                    let row_idx_col = seg.columns.last().expect("row_index column present");
                    let pre_row_idx_base = heap_bytes
                        .saturating_add(
                            heap.capacity()
                                .saturating_mul(std::mem::size_of::<HeapEntry>()),
                        )
                        .saturating_add(primary_tile_scratch.allocated_bytes());
                    let (ids, bytes) = extract_row_indices(
                        row_idx_col,
                        seg.len,
                        &mut row_idx_buf,
                        &mut row_idx_valid_buf,
                        &mut tracked,
                        pre_row_idx_base,
                        &mut resolver,
                        &mut ctx,
                    )?;
                    (Some(ids), bytes)
                };

                let seg_res = ingest_general_segment(
                    seg,
                    row_indices,
                    morsel.file_idx,
                    &spec,
                    &mut heap,
                    &mut heap_bytes,
                    row_idx_buf_bytes,
                    &mut tracked,
                    &mut primary_tile_scratch,
                    prepared_tiles_metric.as_ref(),
                    &mut resolver,
                    &mut ctx,
                    Some(&worker_cancel),
                );
                // Retire span-scoped decoded dictionaries immediately after this
                // segment finishes so dictionaries are never pinned for the query.
                resolver.retire_span();
                seg_res?;

                let total_bytes = heap_bytes
                    .saturating_add(
                        heap.capacity()
                            .saturating_mul(std::mem::size_of::<HeapEntry>()),
                    )
                    .saturating_add(primary_tile_scratch.allocated_bytes())
                    .saturating_add(row_idx_buf_bytes);
                tracked.sync(total_bytes)?;
                if heap.len() >= heap_limit
                    && let Some(worst) = heap.peek()
                {
                    shared_bound.tighten(&worst.keys[0]);
                } else {
                    shared_bound.report_worker_partial(worker_slot, &heap);
                }
            }
            if let Some(start) = decode_start {
                w_decode_ns = w_decode_ns
                    .saturating_add(u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX));
            }
        }
    }

    substrate.files_opened.add(w_files_opened);
    substrate.scans_built.add(w_scans_built);
    substrate.segments_scanned.add(w_segments_scanned);
    substrate.bytes_read.add(w_bytes_read);
    if let Some(counter) = &substrate.decode_ns {
        counter.add(usize::try_from(w_decode_ns).unwrap_or(usize::MAX));
    }

    resolver.retire_span();
    drop(row_idx_buf);
    drop(row_idx_valid_buf);
    drop(primary_tile_scratch);
    let entries = heap.into_vec();
    let retained_bytes = heap_bytes.saturating_add(
        entries
            .capacity()
            .saturating_mul(std::mem::size_of::<HeapEntry>()),
    );
    tracked.sync_exact(retained_bytes)?;
    Ok((entries, heap_bytes, tracked))
}

/// Reusable per-worker L1 tile scratch for the single active primary sort
/// column width (e.g. `EventTime` in Q23), allocated once per Phase 1 worker.
enum TopKPrimaryScratch {
    /// No integer/temporal tile scratch needed (e.g. string or float primary key).
    None,
    /// Signed 8-bit integer tile scratch.
    I8(Box<PrimitiveTileScratch<i8>>),
    /// Signed 16-bit integer tile scratch.
    I16(Box<PrimitiveTileScratch<i16>>),
    /// Signed 32-bit integer / `Date32` tile scratch.
    I32(Box<PrimitiveTileScratch<i32>>),
    /// Signed 64-bit integer / `Date64` / `Timestamp` tile scratch.
    I64(Box<PrimitiveTileScratch<i64>>),
    /// Unsigned 8-bit integer tile scratch.
    U8(Box<PrimitiveTileScratch<u8>>),
    /// Unsigned 16-bit integer tile scratch.
    U16(Box<PrimitiveTileScratch<u16>>),
    /// Unsigned 32-bit integer tile scratch.
    U32(Box<PrimitiveTileScratch<u32>>),
    /// Unsigned 64-bit integer tile scratch.
    U64(Box<PrimitiveTileScratch<u64>>),
}

impl TopKPrimaryScratch {
    /// Computes the exact heap bytes required by [`Self::for_data_type`]
    /// without allocating, so Phase 1 workers can pre-admit scratch against
    /// [`FusedReservation`] before allocation.
    fn required_bytes_for_data_type(dt: &DataType) -> usize {
        match dt {
            DataType::Int8 => size_of::<PrimitiveTileScratch<i8>>(),
            DataType::Int16 => size_of::<PrimitiveTileScratch<i16>>(),
            DataType::Int32 | DataType::Date32 => size_of::<PrimitiveTileScratch<i32>>(),
            DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => {
                size_of::<PrimitiveTileScratch<i64>>()
            }
            DataType::UInt8 => size_of::<PrimitiveTileScratch<u8>>(),
            DataType::UInt16 => size_of::<PrimitiveTileScratch<u16>>(),
            DataType::UInt32 => size_of::<PrimitiveTileScratch<u32>>(),
            DataType::UInt64 => size_of::<PrimitiveTileScratch<u64>>(),
            _ => 0,
        }
    }

    /// Pre-allocates the single tile scratch needed for primary sort type `dt`.
    fn for_data_type(dt: &DataType) -> Self {
        match dt {
            DataType::Int8 => Self::I8(Box::default()),
            DataType::Int16 => Self::I16(Box::default()),
            DataType::Int32 | DataType::Date32 => Self::I32(Box::default()),
            DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => {
                Self::I64(Box::default())
            }
            DataType::UInt8 => Self::U8(Box::default()),
            DataType::UInt16 => Self::U16(Box::default()),
            DataType::UInt32 => Self::U32(Box::default()),
            DataType::UInt64 => Self::U64(Box::default()),
            _ => Self::None,
        }
    }

    /// Returns heap bytes currently allocated by this tile scratch.
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::None => 0,
            Self::I8(_) => size_of::<PrimitiveTileScratch<i8>>(),
            Self::I16(_) => size_of::<PrimitiveTileScratch<i16>>(),
            Self::I32(_) => size_of::<PrimitiveTileScratch<i32>>(),
            Self::I64(_) => size_of::<PrimitiveTileScratch<i64>>(),
            Self::U8(_) => size_of::<PrimitiveTileScratch<u8>>(),
            Self::U16(_) => size_of::<PrimitiveTileScratch<u16>>(),
            Self::U32(_) => size_of::<PrimitiveTileScratch<u32>>(),
            Self::U64(_) => size_of::<PrimitiveTileScratch<u64>>(),
        }
    }
}

/// Maps a primitive integer primary sort key into [`SortVal`] and compares it
/// against a stored [`SortVal`] without duplicating signed vs unsigned loops.
trait PrimarySortInt: Copy {
    /// Converts this primitive integer into its canonical [`SortVal`].
    fn into_sort_val(self) -> SortVal;

    /// Compares this value against a non-null [`SortVal`].
    fn cmp_sort_val(self, other: &SortVal) -> Ordering;
}

macro_rules! impl_primary_sort_signed {
    ($($t:ty),+ $(,)?) => {
        $(
            impl PrimarySortInt for $t {
                #[inline]
                fn into_sort_val(self) -> SortVal {
                    SortVal::I64(i64::from(self))
                }

                #[inline]
                fn cmp_sort_val(self, other: &SortVal) -> Ordering {
                    match other {
                        SortVal::I64(y) => i64::from(self).cmp(y),
                        _ => Ordering::Equal,
                    }
                }
            }
        )+
    };
}

macro_rules! impl_primary_sort_unsigned {
    ($($t:ty),+ $(,)?) => {
        $(
            impl PrimarySortInt for $t {
                #[inline]
                fn into_sort_val(self) -> SortVal {
                    SortVal::U64(u64::from(self))
                }

                #[inline]
                fn cmp_sort_val(self, other: &SortVal) -> Ordering {
                    match other {
                        SortVal::U64(y) => u64::from(self).cmp(y),
                        _ => Ordering::Equal,
                    }
                }
            }
        )+
    };
}

impl_primary_sort_signed!(i8, i16, i32, i64);
impl_primary_sort_unsigned!(u8, u16, u32, u64);

/// Compares secondary sort columns `1..num_sort_cols` (and finally the
/// deterministic `(file_idx, row_idx)` tie-breaker) at row `r` against `worst`
/// by borrowing without allocating owned [`SortVal::Bytes`] or `Vec<SortVal>`.
///
/// Returns `Ok(true)` only when the complete tuple strictly improves `worst`
/// and must be materialized into the bounded heap.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading a secondary sort column fails.
#[inline]
fn tie_beats_worst(
    seg: &DecodedSegment,
    r: usize,
    row_pos: (u32, u64),
    spec: &TopKScanSpec,
    worst: &HeapEntry,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<bool> {
    for s_idx in 1..spec.sort_options.len() {
        let ni = spec.sort_narrow_indices[s_idx];
        let dt = &spec.narrow_types[ni];
        let ord = cmp_col_row_against_sort_val(
            &seg.columns[ni],
            dt,
            r,
            &worst.keys[s_idx],
            spec.sort_options[s_idx],
            resolver,
            ctx,
        )?;
        match ord {
            Ordering::Less => return Ok(true),
            Ordering::Greater => return Ok(false),
            Ordering::Equal => {}
        }
    }
    Ok(row_pos < (worst.file_idx, worst.row_idx))
}

/// Materializes candidate sort keys for winning row `r` (pre-admitting heap
/// bytes against `tracked` BEFORE allocation, preserving live
/// `extra_scratch_bytes`) and pushes the entry into `heap`.
///
/// Returns the entry evicted from a full heap, if any, so callers can detect
/// a tightened bound without cloning keys.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading a sort key or reserving memory fails.
#[expect(
    clippy::too_many_arguments,
    reason = "candidate admission updates bounded heap and memory reservation together"
)]
fn admit_candidate_row(
    seg: &DecodedSegment,
    r: usize,
    file_idx: u32,
    row_idx: u64,
    predecoded_primary: Option<SortVal>,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    extra_scratch_bytes: usize,
    tracked: &mut FusedReservation,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<HeapEntry>> {
    let heap_limit = spec.heap_limit();
    let num_sort_cols = spec.sort_options.len();
    let fixed_keys_bytes = num_sort_cols.saturating_mul(std::mem::size_of::<SortVal>());
    let base_bytes = heap_bytes
        .saturating_add(
            heap.capacity()
                .saturating_mul(std::mem::size_of::<HeapEntry>()),
        )
        .saturating_add(extra_scratch_bytes);
    let mut pending_bytes = fixed_keys_bytes;
    tracked.sync(base_bytes.saturating_add(pending_bytes))?;
    let mut keys = Vec::with_capacity(num_sort_cols);
    for s_idx in 0..num_sort_cols {
        let val = if s_idx == 0
            && let Some(primary) = predecoded_primary.clone()
        {
            primary
        } else {
            let ni = spec.sort_narrow_indices[s_idx];
            let dt = &spec.narrow_types[ni];
            read_sort_val(
                &seg.columns[ni],
                dt,
                r,
                resolver,
                ctx,
                tracked,
                base_bytes.saturating_add(pending_bytes),
            )?
        };
        pending_bytes = pending_bytes.saturating_add(val.heap_bytes());
        keys.push(val);
    }
    let candidate = HeapEntry {
        keys,
        options: Arc::clone(&spec.sort_options),
        file_idx,
        row_idx,
    };
    Ok(push_bounded_heap(heap, heap_bytes, candidate, heap_limit))
}

/// Evaluates one decoded primitive primary sort key `row_val` against the
/// bounded heap threshold, checking secondary tie-break columns by borrowing
/// via [`tie_beats_worst`] before admitting a winning row.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if tie-break reading or memory reservation fails.
#[inline]
#[expect(
    clippy::too_many_arguments,
    reason = "row admission updates bounded heap and memory reservation together"
)]
fn consider_primary_row<T: PrimarySortInt>(
    row_val: Option<T>,
    r: usize,
    file_idx: u32,
    row_idx: u64,
    seg: &DecodedSegment,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    extra_scratch_bytes: usize,
    tracked: &mut FusedReservation,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<()> {
    let heap_limit = spec.heap_limit();
    let primary_opts = spec.sort_options[0];
    if heap.len() >= heap_limit
        && let Some(worst) = heap.peek()
    {
        let ord = cmp_opt_against_sort_val(row_val, &worst.keys[0], primary_opts, |x, o| {
            x.cmp_sort_val(o)
        });
        if ord == Ordering::Greater {
            return Ok(());
        }
        if ord == Ordering::Equal
            && !tie_beats_worst(seg, r, (file_idx, row_idx), spec, worst, resolver, ctx)?
        {
            return Ok(());
        }
    }
    let primary_sv = row_val.map_or(SortVal::Null, PrimarySortInt::into_sort_val);
    admit_candidate_row(
        seg,
        r,
        file_idx,
        row_idx,
        Some(primary_sv),
        spec,
        heap,
        heap_bytes,
        extra_scratch_bytes,
        tracked,
        resolver,
        ctx,
    )
    .map(drop)
}

/// Attempts [`PreparedPrimitive<T>`] tile ingestion for a primitive or
/// `PackedPrimitive` integer/temporal primary sort column, returning `Ok(true)`
/// when handled or `Ok(false)` to fall back to generic per-row ingestion.
///
/// Pre-admits [`PreparedPrimitive<T>`] auxiliary buffers (RLE child buffers,
/// validity bitmaps, chunk offsets) against `tracked` BEFORE preparation.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if tile decoding, tie-break reading,
/// cancellation, or memory reservation fails.
#[expect(
    clippy::too_many_arguments,
    reason = "prepared-tile Top-K ingestion updates bounded heap and reservation together"
)]
fn try_ingest_prepared_primary<T: FastLanesChunkUnpack + PrimarySortInt>(
    array: &vortex::array::ArrayRef,
    validity: &Mask,
    offset: usize,
    seg_len: usize,
    seg: &DecodedSegment,
    row_indices: Option<&[u64]>,
    file_idx: u32,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    row_idx_buf_bytes: usize,
    tracked: &mut FusedReservation,
    tile_scratch: &mut PrimitiveTileScratch<T>,
    prepared_tiles_metric: Option<&datafusion::physical_plan::metrics::Count>,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<bool> {
    let sliced = if offset == 0 && seg_len == array.len() {
        array.clone()
    } else {
        array
            .slice(offset..offset + seg_len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    let aux_bytes = prepared_primitive_aux_bytes_from_mask::<T>(&sliced, validity);
    let extra_scratch_bytes = size_of::<PrimitiveTileScratch<T>>()
        .saturating_add(row_idx_buf_bytes)
        .saturating_add(aux_bytes);
    let pre_prep_bytes = heap_bytes
        .saturating_add(
            heap.capacity()
                .saturating_mul(std::mem::size_of::<HeapEntry>()),
        )
        .saturating_add(extra_scratch_bytes);
    tracked.sync(pre_prep_bytes)?;

    let Some(prepared) = PreparedPrimitive::<T>::try_new(sliced, &[], ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };

    let check_outer_mask = !matches!(validity, Mask::AllTrue(_));
    let all_outer_null = matches!(validity, Mask::AllFalse(_));
    let heap_limit = spec.heap_limit();
    let primary_opts = spec.sort_options[0];

    let mut tile_start = 0_usize;
    let mut candidates: [(u16, Option<T>); FL_CHUNK_SIZE] = [(0, None); FL_CHUNK_SIZE];
    while tile_start < seg_len {
        check_cancelled(cancel)?;
        let tile_end = (tile_start + FL_CHUNK_SIZE).min(seg_len);
        let worst_primary = (heap.len() >= heap_limit)
            .then(|| heap.peek().map(|w| &w.keys[0]))
            .flatten();
        let run_tile = || -> DataFusionResult<usize> {
            let tile = prepared
                .decode_tile(tile_start..tile_end, tile_scratch)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            if let Some(counter) = prepared_tiles_metric {
                counter.add(1);
            }

            let mut cand_len = 0_usize;
            for (local_r, &raw_v) in tile.values.iter().enumerate() {
                let r = tile_start + local_r;
                let is_valid = if all_outer_null {
                    false
                } else {
                    let tile_ok = match tile.validity {
                        TileValidity::AllNull => false,
                        TileValidity::AllValid => true,
                        TileValidity::Mask(m) => m[local_r],
                    };
                    tile_ok && (!check_outer_mask || validity.value(offset + r))
                };
                let val_opt = is_valid.then_some(raw_v);
                if let Some(worst_key) = worst_primary {
                    let ord = cmp_opt_against_sort_val(
                        val_opt,
                        worst_key,
                        primary_opts,
                        PrimarySortInt::cmp_sort_val,
                    );
                    if ord == Ordering::Greater {
                        continue;
                    }
                }
                candidates[cand_len] = (u16::try_from(local_r).unwrap_or(u16::MAX), val_opt);
                cand_len += 1;
            }
            Ok(cand_len)
        };
        #[cfg(test)]
        let cand_len = super::test_support::run_in_worker_hot_loop_scope(run_tile)?;
        #[cfg(not(test))]
        let cand_len = {
            let mut run_tile = run_tile;
            run_tile()?
        };

        for &(local_r_u16, val_opt) in &candidates[..cand_len] {
            let local_r = usize::from(local_r_u16);
            let r = tile_start + local_r;
            let row_idx = row_indices.map_or(r as u64, |ids| ids[r]);
            consider_primary_row(
                val_opt,
                r,
                file_idx,
                row_idx,
                seg,
                spec,
                heap,
                heap_bytes,
                extra_scratch_bytes,
                tracked,
                resolver,
                ctx,
            )?;
        }
        tile_start = tile_end;
    }
    Ok(true)
}

/// Tight register-loop ingestion for a contiguous slice of primitive integer or
/// temporal primary sort keys (used for Arrow fallback primary columns so
/// `DataType` dispatch and array downcasting happen ONCE per segment instead
/// of per row).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if tie-break reading, cancellation, or memory
/// reservation fails.
#[expect(
    clippy::too_many_arguments,
    reason = "segment slice ingestion updates bounded heap and reservation together"
)]
fn ingest_primary_slice<T: PrimarySortInt>(
    values: &[T],
    nulls: Option<&arrow::buffer::NullBuffer>,
    offset: usize,
    seg: &DecodedSegment,
    row_indices: Option<&[u64]>,
    file_idx: u32,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    extra_scratch_bytes: usize,
    tracked: &mut FusedReservation,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let slice = &values[offset..offset + seg.len];
    let heap_limit = spec.heap_limit();
    let primary_opts = spec.sort_options[0];
    let mut tile_start = 0_usize;
    let mut candidates = [0_u16; FL_CHUNK_SIZE];
    while tile_start < slice.len() {
        check_cancelled(cancel)?;
        let tile_end = (tile_start + FL_CHUNK_SIZE).min(slice.len());
        let worst_primary = (heap.len() >= heap_limit)
            .then(|| heap.peek().map(|w| &w.keys[0]))
            .flatten();
        let run_tile = || -> usize {
            let mut cand_len = 0_usize;
            for (local_r, &raw_v) in slice[tile_start..tile_end].iter().enumerate() {
                let r = tile_start + local_r;
                let row_val = nulls
                    .is_none_or(|nb| nb.is_valid(offset + r))
                    .then_some(raw_v);
                if let Some(worst_key) = worst_primary {
                    let ord = cmp_opt_against_sort_val(
                        row_val,
                        worst_key,
                        primary_opts,
                        PrimarySortInt::cmp_sort_val,
                    );
                    if ord == Ordering::Greater {
                        continue;
                    }
                }
                candidates[cand_len] = u16::try_from(local_r).unwrap_or(u16::MAX);
                cand_len += 1;
            }
            cand_len
        };
        #[cfg(test)]
        let cand_len = super::test_support::run_in_worker_hot_loop_scope(run_tile);
        #[cfg(not(test))]
        let cand_len = {
            let mut run_tile = run_tile;
            run_tile()
        };

        for &local_r_u16 in &candidates[..cand_len] {
            let r = tile_start + usize::from(local_r_u16);
            let row_val = nulls
                .is_none_or(|nb| nb.is_valid(offset + r))
                .then_some(slice[r]);
            consider_primary_row(
                row_val,
                r,
                file_idx,
                row_indices.map_or(r as u64, |ids| ids[r]),
                seg,
                spec,
                heap,
                heap_bytes,
                extra_scratch_bytes,
                tracked,
                resolver,
                ctx,
            )?;
        }
        tile_start = tile_end;
    }
    Ok(())
}

/// Dispatches an Arrow primitive primary column once per segment into a tight
/// register loop, returning `Ok(true)` if handled.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if tie-break reading, cancellation, or memory
/// reservation fails.
#[expect(
    clippy::too_many_arguments,
    reason = "segment slice dispatch forwards heap and reservation handles"
)]
fn try_ingest_arrow_primary_primitive(
    array: &dyn arrow::array::Array,
    dt: &DataType,
    offset: usize,
    seg: &DecodedSegment,
    row_indices: Option<&[u64]>,
    file_idx: u32,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    extra_scratch_bytes: usize,
    tracked: &mut FusedReservation,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<bool> {
    macro_rules! run_prim {
        ($arr_ty:ty) => {
            if let Some(a) = array.as_any().downcast_ref::<$arr_ty>() {
                ingest_primary_slice(
                    a.values().as_ref(),
                    a.nulls(),
                    offset,
                    seg,
                    row_indices,
                    file_idx,
                    spec,
                    heap,
                    heap_bytes,
                    extra_scratch_bytes,
                    tracked,
                    resolver,
                    ctx,
                    cancel,
                )?;
                return Ok(true);
            }
        };
    }

    match dt {
        DataType::Int8 => run_prim!(arrow::array::Int8Array),
        DataType::Int16 => run_prim!(arrow::array::Int16Array),
        DataType::Int32 => run_prim!(arrow::array::Int32Array),
        DataType::Int64 => run_prim!(arrow::array::Int64Array),
        DataType::Date32 => run_prim!(arrow::array::Date32Array),
        DataType::Date64 => run_prim!(arrow::array::Date64Array),
        DataType::Timestamp(TimeUnit::Second, _) => {
            run_prim!(arrow::array::TimestampSecondArray);
        }
        DataType::Timestamp(TimeUnit::Millisecond, _) => {
            run_prim!(arrow::array::TimestampMillisecondArray);
        }
        DataType::Timestamp(TimeUnit::Microsecond, _) => {
            run_prim!(arrow::array::TimestampMicrosecondArray);
        }
        DataType::Timestamp(TimeUnit::Nanosecond, _) => {
            run_prim!(arrow::array::TimestampNanosecondArray);
        }
        DataType::UInt8 => run_prim!(arrow::array::UInt8Array),
        DataType::UInt16 => run_prim!(arrow::array::UInt16Array),
        DataType::UInt32 => run_prim!(arrow::array::UInt32Array),
        DataType::UInt64 => run_prim!(arrow::array::UInt64Array),
        _ => {}
    }
    Ok(false)
}

/// General multi-column / primitive / string segment ingestion.
///
/// Prepares `PackedPrimitive` / `Primitive` integer/temporal primary sort
/// columns once per segment via [`PreparedPrimitive`] tiles so primary-key
/// comparisons run in registers without per-row scalar decoding. On
/// primary-key ties, compares secondary sort columns by borrowing via
/// [`tie_beats_worst`] BEFORE allocating owned candidate keys. Candidate key
/// buffers are admitted against `tracked` BEFORE allocation.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading or decoding a sort-key value fails,
/// on cancellation, or if memory reservation hits the pool limit.
#[expect(
    clippy::too_many_arguments,
    reason = "segment ingestion updates bounded heap and reservation together"
)]
fn ingest_general_segment(
    seg: &DecodedSegment,
    row_indices: Option<&[u64]>,
    file_idx: u32,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    row_idx_buf_bytes: usize,
    tracked: &mut FusedReservation,
    primary_tile_scratch: &mut TopKPrimaryScratch,
    prepared_tiles_metric: Option<&datafusion::physical_plan::metrics::Count>,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let heap_limit = spec.heap_limit();
    let primary_narrow = spec.sort_narrow_indices[0];
    let primary_dt = &spec.narrow_types[primary_narrow];
    let primary_opts = spec.sort_options[0];
    let extra_scratch_bytes = primary_tile_scratch
        .allocated_bytes()
        .saturating_add(row_idx_buf_bytes);

    // Fast path: prepare primitive / FastLanes-packed primary sort keys once per
    // segment (e.g. `EventTime` in Q23) via `PreparedPrimitive<T>` tiles instead
    // of per-row scalar decoding.
    let prepared_primary = match &seg.columns[primary_narrow] {
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            len,
        } => Some((array.clone(), validity, *offset, *len)),
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            len,
        } => Some((array.clone().into_array(), validity, *offset, *len)),
        _ => None,
    };
    if let Some((array, validity, offset, len)) = prepared_primary {
        let consumed = match primary_tile_scratch {
            TopKPrimaryScratch::I8(ts) => try_ingest_prepared_primary::<i8>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::I16(ts) => try_ingest_prepared_primary::<i16>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::I32(ts) => try_ingest_prepared_primary::<i32>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::I64(ts) => try_ingest_prepared_primary::<i64>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::U8(ts) => try_ingest_prepared_primary::<u8>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::U16(ts) => try_ingest_prepared_primary::<u16>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::U32(ts) => try_ingest_prepared_primary::<u32>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::U64(ts) => try_ingest_prepared_primary::<u64>(
                &array,
                validity,
                offset,
                len,
                seg,
                row_indices,
                file_idx,
                spec,
                heap,
                heap_bytes,
                row_idx_buf_bytes,
                tracked,
                ts,
                prepared_tiles_metric,
                resolver,
                ctx,
                cancel,
            )?,
            TopKPrimaryScratch::None => false,
        };
        if consumed {
            return Ok(());
        }
    }

    // Hoisted Arrow primitive fast path: downcast once per segment into a
    // contiguous `&[T]` slice instead of per-row `DataType` matching.
    if let VortexColumn::ArrowFallback { array, offset, .. } = &seg.columns[primary_narrow]
        && try_ingest_arrow_primary_primitive(
            array.as_ref(),
            primary_dt,
            *offset,
            seg,
            row_indices,
            file_idx,
            spec,
            heap,
            heap_bytes,
            extra_scratch_bytes,
            tracked,
            resolver,
            ctx,
            cancel,
        )?
    {
        return Ok(());
    }

    if try_ingest_dict_string_primary(
        seg,
        row_indices,
        file_idx,
        spec,
        heap,
        heap_bytes,
        extra_scratch_bytes,
        tracked,
        resolver,
        ctx,
        cancel,
    )? {
        return Ok(());
    }

    for r in 0..seg.len {
        let row_idx = row_indices.map_or(r as u64, |ids| ids[r]);
        if (r & CANCEL_POLL_ROW_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        if heap.len() >= heap_limit
            && let Some(worst) = heap.peek()
        {
            let ord = cmp_col_row_against_sort_val(
                &seg.columns[primary_narrow],
                primary_dt,
                r,
                &worst.keys[0],
                primary_opts,
                resolver,
                ctx,
            )?;
            if ord == Ordering::Greater {
                continue;
            }
            if ord == Ordering::Equal
                && !tie_beats_worst(seg, r, (file_idx, row_idx), spec, worst, resolver, ctx)?
            {
                continue;
            }
        }
        admit_candidate_row(
            seg,
            r,
            file_idx,
            row_idx,
            None,
            spec,
            heap,
            heap_bytes,
            extra_scratch_bytes,
            tracked,
            resolver,
            ctx,
        )?;
    }
    Ok(())
}

/// Dictionary-encoded string/binary primary-key segment ingestion backed by
/// the worker's [`DictThresholdVerdictCache`].
///
/// Every dictionary code is compared against the full heap's worst primary key
/// at most once per bound generation, by borrowing the dictionary bytes (no
/// copy). Codes strictly worse than the bound are rejected for all later rows
/// in O(1) without touching the dictionary. Equal-primary rows are decided by
/// [`tie_beats_worst`] and never cached; `NULL` codes and `NULL` dictionary
/// values follow the same `SortOptions` rules as the scalar path. Only winning
/// rows read and copy bytes, via [`admit_candidate_row`]. The bound generation
/// advances whenever admitting a row changes the heap's worst primary key.
///
/// Returns `Ok(false)` without consuming any row when the primary column is not
/// a string/binary [`VortexColumn::Dict`], when the cache is unavailable, or
/// when the pool cannot admit the per-code verdict table; the caller then runs
/// the scalar path.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, dictionary decode failure,
/// tie-break read failure, or memory reservation failure while admitting a
/// winner.
#[expect(
    clippy::too_many_arguments,
    reason = "segment ingestion updates bounded heap and reservation together"
)]
fn try_ingest_dict_string_primary(
    seg: &DecodedSegment,
    row_indices: Option<&[u64]>,
    file_idx: u32,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    extra_scratch_bytes: usize,
    tracked: &mut FusedReservation,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<bool> {
    let primary_narrow = spec.sort_narrow_indices[0];
    if !matches!(
        spec.narrow_types[primary_narrow],
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    ) {
        return Ok(false);
    }
    let VortexColumn::Dict {
        codes,
        codes_validity,
        values,
        compacted,
        offset,
        ..
    } = &seg.columns[primary_narrow]
    else {
        return Ok(false);
    };
    let (dict_src, remap) = match compacted {
        Some(comp) => (&comp.unique_values, Some(comp.remap.as_slice())),
        None => (values, None),
    };
    let dict_bytes = resolver.get_str_dict_shared(dict_src, ctx)?;
    if resolver.is_primary_dict_non_null_byte_sorted(&dict_bytes) {
        ingest_sorted_dict_string_rows(
            seg,
            row_indices,
            file_idx,
            spec,
            heap,
            heap_bytes,
            extra_scratch_bytes,
            tracked,
            resolver,
            ctx,
            cancel,
            &dict_bytes,
            (codes, codes_validity, *offset),
            remap,
        )?;
        return Ok(true);
    }
    let Some(mut cache) = resolver.verdicts.take() else {
        return Ok(false);
    };
    let outcome = ingest_dict_string_rows(
        seg,
        row_indices,
        file_idx,
        spec,
        heap,
        heap_bytes,
        extra_scratch_bytes,
        tracked,
        resolver,
        ctx,
        cancel,
        &mut cache,
        &dict_bytes,
        (codes, codes_validity, *offset),
        (dict_src, remap),
    );
    resolver.verdicts = Some(cache);
    outcome
}

/// Row loop for byte-sorted, non-null string/binary dictionaries using an O(1)
/// integer-code [`OrderedCodeCutoff`] recomputed via binary search only when
/// the full heap's primary bound moves — zero per-row byte comparisons and zero
/// verdict-table allocation.
///
/// # Errors
///
/// Same as [`try_ingest_dict_string_primary`], plus [`DataFusionError::Execution`]
/// on out-of-range dictionary codes.
#[expect(
    clippy::too_many_arguments,
    reason = "segment ingestion updates bounded heap and reservation together"
)]
fn ingest_sorted_dict_string_rows(
    seg: &DecodedSegment,
    row_indices: Option<&[u64]>,
    file_idx: u32,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    extra_scratch_bytes: usize,
    tracked: &mut FusedReservation,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
    dict_bytes: &RetiringProbeDict,
    code_col: (&DictCodes, &Mask, usize),
    remap: Option<&[u32]>,
) -> DataFusionResult<()> {
    let (codes, codes_validity, offset) = code_col;
    let dict_len = dict_bytes.validity.len();
    let heap_limit = spec.heap_limit();
    let primary_opts = spec.sort_options[0];
    let mut active_cutoff: Option<OrderedCodeCutoff> = (heap.len() >= heap_limit)
        .then(|| heap.peek())
        .flatten()
        .map(|w| dict_bytes.ordered_code_cutoff(&w.keys[0], primary_opts));

    for r in 0..seg.len {
        let row_idx = row_indices.map_or(r as u64, |ids| ids[r]);
        if (r & CANCEL_POLL_ROW_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        if heap.len() >= heap_limit
            && let Some(worst) = heap.peek()
        {
            let cutoff = *active_cutoff.get_or_insert_with(|| {
                dict_bytes.ordered_code_cutoff(&worst.keys[0], primary_opts)
            });
            let idx = offset + r;
            let dict_id = if codes_validity.value(idx) {
                let code = codes.read_at(idx, ctx)?;
                let id = match remap {
                    Some(map) => {
                        let cid = *map.get(code).ok_or_else(|| {
                            DataFusionError::Execution(format!(
                                "dictionary code {code} out of range for {}-entry compacted remap",
                                map.len()
                            ))
                        })?;
                        (cid != COMPACT_NULL_ID).then_some(cid as usize)
                    }
                    None => Some(code),
                };
                if let Some(id) = id
                    && id >= dict_len
                {
                    return Err(DataFusionError::Execution(format!(
                        "dictionary id {id} out of range for {dict_len}-entry dictionary"
                    )));
                }
                id
            } else {
                None
            };
            #[cfg(test)]
            let reads_before = dict_bytes.bytes_opt_calls();
            let ord = match dict_id {
                Some(id) => {
                    let ord = cutoff.classify(id);
                    if ord == Ordering::Greater {
                        #[cfg(test)]
                        {
                            resolver.sorted_cutoff_rejections += 1;
                            resolver.rejected_row_byte_reads +=
                                dict_bytes.bytes_opt_calls().saturating_sub(reads_before);
                        }
                        continue;
                    }
                    ord
                }
                None => {
                    cmp_opt_against_sort_val(None::<&[u8]>, &worst.keys[0], primary_opts, |_, _| {
                        Ordering::Equal
                    })
                }
            };
            if ord == Ordering::Greater {
                #[cfg(test)]
                {
                    resolver.rejected_row_byte_reads +=
                        dict_bytes.bytes_opt_calls().saturating_sub(reads_before);
                }
                continue;
            }
            if ord == Ordering::Equal
                && !tie_beats_worst(seg, r, (file_idx, row_idx), spec, worst, resolver, ctx)?
            {
                continue;
            }
        }
        let evicted = admit_candidate_row(
            seg,
            r,
            file_idx,
            row_idx,
            None,
            spec,
            heap,
            heap_bytes,
            extra_scratch_bytes,
            tracked,
            resolver,
            ctx,
        )?;
        if let Some(old_worst) = evicted
            && heap.peek().is_some_and(|w| w.keys[0] != old_worst.keys[0])
        {
            active_cutoff = heap
                .peek()
                .map(|w| dict_bytes.ordered_code_cutoff(&w.keys[0], primary_opts));
        }
    }
    Ok(())
}

/// Row loop of [`try_ingest_dict_string_primary`] over one segment, using
/// `cache` for per-code verdicts.
///
/// `code_col` is `(codes, codes_validity, offset)`; `dict` is the dictionary
/// values array plus the optional compacted raw-code remap.
///
/// # Errors
///
/// Same as [`try_ingest_dict_string_primary`], and additionally an
/// [`DataFusionError::Execution`] when a raw code is outside the compacted
/// remap or a resolved dictionary id is outside the dictionary (malformed input,
/// never treated as SQL `NULL`); returns `Ok(false)` only when the verdict table
/// cannot be admitted.
#[expect(
    clippy::too_many_arguments,
    reason = "segment ingestion updates bounded heap and reservation together"
)]
fn ingest_dict_string_rows(
    seg: &DecodedSegment,
    row_indices: Option<&[u64]>,
    file_idx: u32,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    extra_scratch_bytes: usize,
    tracked: &mut FusedReservation,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
    cache: &mut DictThresholdVerdictCache,
    dict_bytes: &RetiringProbeDict,
    code_col: (&DictCodes, &Mask, usize),
    dict: (&VortexArrayRef, Option<&[u32]>),
) -> DataFusionResult<bool> {
    let (codes, codes_validity, offset) = code_col;
    let (dict_src, remap) = dict;
    let Ok(entry) = cache.entry_index(dict_src) else {
        return Ok(false);
    };
    let dict_len = dict_src.len();
    let heap_limit = spec.heap_limit();
    let primary_opts = spec.sort_options[0];
    let compare_bytes = |opt: Option<&[u8]>, worst: &SortVal| {
        cmp_opt_against_sort_val(opt, worst, primary_opts, |x, o| match o {
            SortVal::Bytes(y) => x.cmp(y.as_slice()),
            _ => Ordering::Equal,
        })
    };

    for r in 0..seg.len {
        let row_idx = row_indices.map_or(r as u64, |ids| ids[r]);
        if (r & CANCEL_POLL_ROW_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        if heap.len() >= heap_limit
            && let Some(worst) = heap.peek()
        {
            let idx = offset + r;
            let dict_id = if codes_validity.value(idx) {
                let code = codes.read_at(idx, ctx)?;
                let id = match remap {
                    Some(map) => {
                        let cid = *map.get(code).ok_or_else(|| {
                            DataFusionError::Execution(format!(
                                "dictionary code {code} out of range for {}-entry compacted remap",
                                map.len()
                            ))
                        })?;
                        (cid != COMPACT_NULL_ID).then_some(cid as usize)
                    }
                    None => Some(code),
                };
                if let Some(id) = id
                    && id >= dict_len
                {
                    return Err(DataFusionError::Execution(format!(
                        "dictionary id {id} out of range for {dict_len}-entry dictionary"
                    )));
                }
                id
            } else {
                None
            };
            let ord = match dict_id {
                Some(id) => {
                    if cache.is_rejected(entry, id) {
                        cache.cache_rejections += 1;
                        continue;
                    }
                    let ord = compare_bytes(dict_bytes.bytes_opt(id), &worst.keys[0]);
                    if ord == Ordering::Greater {
                        cache.reject(entry, id);
                    }
                    ord
                }
                None => compare_bytes(None, &worst.keys[0]),
            };
            if ord == Ordering::Greater {
                continue;
            }
            if ord == Ordering::Equal
                && !tie_beats_worst(seg, r, (file_idx, row_idx), spec, worst, resolver, ctx)?
            {
                continue;
            }
        }
        let evicted = admit_candidate_row(
            seg,
            r,
            file_idx,
            row_idx,
            None,
            spec,
            heap,
            heap_bytes,
            extra_scratch_bytes,
            tracked,
            resolver,
            ctx,
        )?;
        if let Some(old_worst) = evicted
            && heap.peek().is_some_and(|w| w.keys[0] != old_worst.keys[0])
        {
            cache.bound_changed();
        }
    }
    Ok(true)
}

/// Compares an optional borrowed row value against a stored [`SortVal`] under
/// SQL `SortOptions` (`descending`, `nulls_first`).
#[inline]
fn cmp_opt_against_sort_val<T>(
    row_val: Option<T>,
    other: &SortVal,
    opts: SortOptions,
    cmp_non_null: impl FnOnce(T, &SortVal) -> Ordering,
) -> Ordering {
    match (row_val, other) {
        (None, SortVal::Null) => Ordering::Equal,
        (None, _) => {
            if opts.nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Some(_), SortVal::Null) => {
            if opts.nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (Some(v), other) => {
            let raw = cmp_non_null(v, other);
            if opts.descending { raw.reverse() } else { raw }
        }
    }
}

/// Compares a single row value in `col` against `other` under `opts` without
/// allocating owned [`SortVal::Bytes`] buffers.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails or `dt` is unsupported.
#[inline]
fn cmp_col_row_against_sort_val(
    col: &VortexColumn,
    dt: &DataType,
    row: usize,
    other: &SortVal,
    opts: SortOptions,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Ordering> {
    match dt {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Date32
        | DataType::Date64
        | DataType::Timestamp(_, _) => {
            let val = resolver.read_i64(col, row, ctx)?;
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::I64(y) => x.cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            let val = resolver.read_u64(col, row, ctx)?;
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::U64(y) => x.cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::Float32 | DataType::Float64 => {
            let val = resolver.read_f64(col, row, ctx)?;
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::F64(y) => x.total_cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::Boolean => {
            let val = match col {
                VortexColumn::ArrowFallback { array, offset, .. } => {
                    let idx = *offset + row;
                    if array.is_null(idx) {
                        None
                    } else {
                        let b = array
                            .as_any()
                            .downcast_ref::<arrow::array::BooleanArray>()
                            .ok_or_else(|| {
                                DataFusionError::Execution("expected BooleanArray".to_owned())
                            })?;
                        Some(b.value(idx))
                    }
                }
                VortexColumn::Constant { scalar, .. } => {
                    if scalar.is_null() {
                        None
                    } else {
                        scalar.as_bool_opt().and_then(|b| b.value())
                    }
                }
                _ => {
                    return Err(DataFusionError::Execution(
                        "unsupported Boolean column representation in VortexTopKScanExec"
                            .to_owned(),
                    ));
                }
            };
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::Bool(y) => x.cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => resolver.with_str_bytes(col, row, ctx, |opt| {
            cmp_opt_against_sort_val(opt, other, opts, |x, o| match o {
                SortVal::Bytes(y) => x.cmp(y.as_slice()),
                _ => Ordering::Equal,
            })
        }),
        other => Err(DataFusionError::Execution(format!(
            "unsupported sort key data type in VortexTopKScanExec: {other:?}"
        ))),
    }
}

/// Pushes `candidate` into bounded max-heap `heap` (`len <= heap_limit`), updating `heap_bytes`.
///
/// Returns the worst entry evicted to make room, or `None` when the heap was
/// not full or `candidate` did not beat the worst entry.
#[inline]
fn push_bounded_heap(
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    candidate: HeapEntry,
    heap_limit: usize,
) -> Option<HeapEntry> {
    if heap.len() < heap_limit {
        *heap_bytes = heap_bytes.saturating_add(candidate.heap_bytes());
        heap.push(candidate);
        None
    } else if let Some(worst) = heap.peek()
        && candidate.cmp_order(worst) == Ordering::Less
    {
        let evicted = heap.pop().expect("non-empty heap");
        *heap_bytes = heap_bytes
            .saturating_sub(evicted.heap_bytes())
            .saturating_add(candidate.heap_bytes());
        heap.push(candidate);
        Some(evicted)
    } else {
        None
    }
}

/// Borrows contiguous `u64` physical row indices directly when `col` is an
/// all-valid `u64` primitive slice, or pre-admits and reuses worker-owned
/// `buf` / `valid_buf` otherwise.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading a row index fails, produces `NULL`,
/// or reserving buffer capacity exceeds the memory pool.
#[expect(
    clippy::too_many_arguments,
    reason = "row-index extraction reuses worker-owned scratch buffers under reservation"
)]
fn extract_row_indices<'a>(
    col: &'a VortexColumn,
    len: usize,
    buf: &'a mut Vec<u64>,
    valid_buf: &mut Vec<u8>,
    tracked: &mut FusedReservation,
    base_bytes: usize,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<(&'a [u64], usize)> {
    if let VortexColumn::Primitive {
        array,
        validity,
        offset,
        ..
    } = col
        && array.ptype() == vortex::dtype::PType::U64
        && matches!(validity, Mask::AllTrue(_))
    {
        let live_buf_bytes = buf
            .capacity()
            .saturating_mul(size_of::<u64>())
            .saturating_add(valid_buf.capacity());
        return Ok((
            &array.as_slice::<u64>()[*offset..*offset + len],
            live_buf_bytes,
        ));
    }

    let is_packed = matches!(col, VortexColumn::PackedPrimitive { .. });
    let need_valid_cap = if is_packed { len } else { 0 };
    let target_buf_cap = buf.capacity().max(len);
    let target_valid_cap = valid_buf.capacity().max(need_valid_cap);
    // For PackedPrimitive, `resolve_u64_segment` materializes a transient
    // `PrimitiveArray` (`len * size_of::<u64>()`) simultaneously with `buf`.
    let transient_decode_bytes = if is_packed {
        len.saturating_mul(size_of::<u64>())
    } else {
        0
    };
    let buf_bytes = target_buf_cap
        .saturating_mul(size_of::<u64>())
        .saturating_add(target_valid_cap);
    tracked.sync(
        base_bytes
            .saturating_add(buf_bytes)
            .saturating_add(transient_decode_bytes),
    )?;

    buf.clear();
    if buf.capacity() < len {
        buf.reserve_exact(len.saturating_sub(buf.len()));
    }
    if is_packed {
        valid_buf.clear();
        if valid_buf.capacity() < len {
            valid_buf.reserve_exact(len.saturating_sub(valid_buf.len()));
        }
        let has_nulls =
            resolve_u64_segment(col, len, &mut resolver.prim_cache, ctx, buf, valid_buf)?;
        if has_nulls {
            return Err(DataFusionError::Execution(
                "row_index() produced NULL".to_owned(),
            ));
        }
    } else {
        for r in 0..len {
            let v = resolver.read_u64(col, r, ctx)?.ok_or_else(|| {
                DataFusionError::Execution("row_index() produced NULL".to_owned())
            })?;
            buf.push(v);
        }
    }
    let live_buf_bytes = buf
        .capacity()
        .saturating_mul(size_of::<u64>())
        .saturating_add(valid_buf.capacity());
    if transient_decode_bytes > 0 {
        tracked.sync_exact(base_bytes.saturating_add(live_buf_bytes))?;
    }
    Ok((buf.as_slice(), live_buf_bytes))
}

/// Reads a single row value from `col` as a [`SortVal`], admitting any owned
/// byte-buffer allocation against `tracked` BEFORE allocating.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails, `dt` is
/// unsupported, or memory reservation hits the pool limit.
fn read_sort_val(
    col: &VortexColumn,
    dt: &DataType,
    row: usize,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    tracked: &mut FusedReservation,
    base_bytes: usize,
) -> DataFusionResult<SortVal> {
    match dt {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Date32
        | DataType::Date64
        | DataType::Timestamp(_, _) => Ok(resolver
            .read_i64(col, row, ctx)?
            .map_or(SortVal::Null, SortVal::I64)),
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => Ok(resolver
            .read_u64(col, row, ctx)?
            .map_or(SortVal::Null, SortVal::U64)),
        DataType::Float32 | DataType::Float64 => Ok(resolver
            .read_f64(col, row, ctx)?
            .map_or(SortVal::Null, SortVal::F64)),
        DataType::Boolean => match col {
            VortexColumn::ArrowFallback { array, offset, .. } => {
                let idx = *offset + row;
                if array.is_null(idx) {
                    return Ok(SortVal::Null);
                }
                let b = array
                    .as_any()
                    .downcast_ref::<arrow::array::BooleanArray>()
                    .ok_or_else(|| {
                        DataFusionError::Execution("expected BooleanArray".to_owned())
                    })?;
                Ok(SortVal::Bool(b.value(idx)))
            }
            VortexColumn::Constant { scalar, .. } => {
                if scalar.is_null() {
                    Ok(SortVal::Null)
                } else {
                    Ok(scalar
                        .as_bool_opt()
                        .and_then(|b| b.value())
                        .map_or(SortVal::Null, SortVal::Bool))
                }
            }
            _ => Err(DataFusionError::Execution(
                "unsupported Boolean column representation in VortexTopKScanExec".to_owned(),
            )),
        },
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => resolver.with_str_bytes(col, row, ctx, |opt| {
            let Some(bytes) = opt else {
                return Ok(SortVal::Null);
            };
            if !bytes.is_empty() {
                tracked.sync(base_bytes.saturating_add(bytes.len()))?;
            }
            Ok(SortVal::Bytes(bytes.to_vec()))
        })?,
        other => Err(DataFusionError::Execution(format!(
            "unsupported sort key data type in VortexTopKScanExec: {other:?}"
        ))),
    }
}

/// Emits the final sorted [`RecordBatch`] directly from Phase 1 winners when
/// `projected_cols ⊆ sort_cols` (skipping Phase 2 completely).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if UTF-8 validation or `RecordBatch` construction fails.
fn emit_direct_from_winners(
    winners: &[HeapEntry],
    direct_map: &[usize],
    output_schema: &SchemaRef,
) -> DataFusionResult<RecordBatch> {
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(output_schema.fields().len());
    for (col_idx, &sort_pos) in direct_map.iter().enumerate() {
        let dt = output_schema.field(col_idx).data_type();
        columns.push(build_array_from_sort_vals(winners, sort_pos, dt)?);
    }
    RecordBatch::try_new(Arc::clone(output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Builds one Arrow column array from `winners[..].keys[sort_pos]`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if a UTF-8 sort value is invalid or `dt` is unsupported.
fn build_array_from_sort_vals(
    winners: &[HeapEntry],
    sort_pos: usize,
    dt: &DataType,
) -> DataFusionResult<ArrayRef> {
    let n = winners.len();
    macro_rules! emit_i64 {
        ($builder:expr, $conv:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::I64(v) => b.append_value($conv(*v)),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! emit_u64 {
        ($builder:expr, $conv:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::U64(v) => b.append_value($conv(*v)),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! emit_utf8 {
        ($builder:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::Bytes(bytes) => {
                        let s = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 sort value: {e}"))
                        })?;
                        b.append_value(s);
                    }
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! emit_bin {
        ($builder:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::Bytes(bytes) => b.append_value(bytes),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    match dt {
        DataType::Int8 => emit_i64!(Int8Builder::with_capacity(n), |v| i8::try_from(v)
            .unwrap_or(0)),
        DataType::Int16 => emit_i64!(Int16Builder::with_capacity(n), |v| i16::try_from(v)
            .unwrap_or(0)),
        DataType::Int32 => emit_i64!(Int32Builder::with_capacity(n), |v| i32::try_from(v)
            .unwrap_or(0)),
        DataType::Int64 => emit_i64!(Int64Builder::with_capacity(n), |v| v),
        DataType::Date32 => emit_i64!(Date32Builder::with_capacity(n), |v| i32::try_from(v)
            .unwrap_or(0)),
        DataType::Date64 => emit_i64!(Date64Builder::with_capacity(n), |v| v),
        DataType::UInt8 => emit_u64!(UInt8Builder::with_capacity(n), |v| u8::try_from(v)
            .unwrap_or(0)),
        DataType::UInt16 => emit_u64!(UInt16Builder::with_capacity(n), |v| u16::try_from(v)
            .unwrap_or(0)),
        DataType::UInt32 => emit_u64!(UInt32Builder::with_capacity(n), |v| u32::try_from(v)
            .unwrap_or(0)),
        DataType::UInt64 => emit_u64!(UInt64Builder::with_capacity(n), |v| v),
        DataType::Float32 => {
            let mut b = Float32Builder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::F64(v) => b.append_option(num_traits::ToPrimitive::to_f32(v)),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Float64 => {
            let mut b = Float64Builder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::F64(v) => b.append_value(*v),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Boolean => {
            let mut b = BooleanBuilder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::Bool(v) => b.append_value(*v),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Timestamp(TimeUnit::Second, tz) => {
            emit_i64!(
                TimestampSecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Timestamp(TimeUnit::Millisecond, tz) => {
            emit_i64!(
                TimestampMillisecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Timestamp(TimeUnit::Microsecond, tz) => {
            emit_i64!(
                TimestampMicrosecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => {
            emit_i64!(
                TimestampNanosecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Utf8 => {
            let data_bytes = exact_sort_varlen_bytes(winners, sort_pos);
            emit_utf8!(StringBuilder::with_capacity(n, data_bytes))
        }
        DataType::LargeUtf8 => {
            let data_bytes = exact_sort_varlen_bytes(winners, sort_pos);
            emit_utf8!(LargeStringBuilder::with_capacity(n, data_bytes))
        }
        DataType::Utf8View => {
            let ool_block =
                view_builder_ool_block_bytes(exact_sort_view_out_of_line_bytes(winners, sort_pos));
            let builder = if let Ok(bs) = u32::try_from(ool_block)
                && bs > 0
            {
                StringViewBuilder::with_capacity(n).with_fixed_block_size(bs)
            } else {
                StringViewBuilder::with_capacity(n)
            };
            emit_utf8!(builder)
        }
        DataType::Binary => {
            let data_bytes = exact_sort_varlen_bytes(winners, sort_pos);
            emit_bin!(BinaryBuilder::with_capacity(n, data_bytes))
        }
        DataType::LargeBinary => {
            let data_bytes = exact_sort_varlen_bytes(winners, sort_pos);
            emit_bin!(LargeBinaryBuilder::with_capacity(n, data_bytes))
        }
        DataType::BinaryView => {
            let ool_block =
                view_builder_ool_block_bytes(exact_sort_view_out_of_line_bytes(winners, sort_pos));
            let builder = if let Ok(bs) = u32::try_from(ool_block)
                && bs > 0
            {
                BinaryViewBuilder::with_capacity(n).with_fixed_block_size(bs)
            } else {
                BinaryViewBuilder::with_capacity(n)
            };
            emit_bin!(builder)
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported direct-emit sort data type: {other:?}"
        ))),
    }
}

impl Debug for VortexTopKScanExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VortexTopKScanExec")
            .field("skip", &self.spec.skip)
            .field("fetch", &self.spec.fetch)
            .field("sort_exprs", &self.spec.sort_exprs)
            .field("skip_phase2", &self.spec.direct_emit_map.is_some())
            .finish_non_exhaustive()
    }
}

impl DisplayAs for VortexTopKScanExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "VortexTopKScanExec: skip={}, fetch={}, sort=[{}], skip_phase2={}",
            self.spec.skip,
            self.spec.fetch,
            self.spec.sort_exprs,
            self.spec.direct_emit_map.is_some()
        )
    }
}

impl Display for VortexTopKScanExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.fmt_as(DisplayFormatType::Default, f)
    }
}

impl ExecutionPlan for VortexTopKScanExec {
    fn name(&self) -> &'static str {
        "VortexTopKScanExec"
    }

    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.spec.output_schema)
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        self.metric_topology_child.as_ref().into_iter().collect()
    }

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    fn apply_expressions(
        &self,
        f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> DataFusionResult<TreeNodeRecursion>,
    ) -> DataFusionResult<TreeNodeRecursion> {
        if let Some(ord) = &self.spec.output_ordering {
            for se in ord {
                if f(&se.expr)? == TreeNodeRecursion::Stop {
                    return Ok(TreeNodeRecursion::Stop);
                }
            }
        }
        Ok(TreeNodeRecursion::Continue)
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let metric_topology_child = match (self.metric_topology_child.is_some(), children.len()) {
            (false, 0) => None,
            (true, 1) => Some(children.into_iter().next().expect("length checked to be 1")),
            (expected_child, actual) => {
                let expected = usize::from(expected_child);
                return Err(DataFusionError::Plan(format!(
                    "VortexTopKScanExec expects {expected} children, got {actual}"
                )));
            }
        };
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child,
            #[cfg(test)]
            phase2_started: Arc::clone(&self.phase2_started),
        }))
    }

    fn reset_state(self: Arc<Self>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
            #[cfg(test)]
            phase2_started: Arc::new(AtomicBool::new(false)),
        }))
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DataFusionResult<SendableRecordBatchStream> {
        let partition_count = self.properties.partitioning.partition_count();
        if partition >= partition_count {
            return Err(DataFusionError::Execution(format!(
                "VortexTopKScanExec partition {partition} out of bounds for {partition_count} partitions"
            )));
        }
        let schema = Arc::clone(&self.spec.output_schema);
        if partition > 0 {
            return Ok(Box::pin(RetainedBatchStream::empty(schema)));
        }
        let spec = Arc::clone(&self.spec);
        let metrics = self.metrics.clone();
        #[cfg(test)]
        let phase2_started = Arc::clone(&self.phase2_started);
        let fut = async move {
            Self::run_top_k(
                spec,
                context,
                metrics,
                #[cfg(test)]
                phase2_started,
            )
            .await
        };
        Ok(Box::pin(RetainedBatchStream::from_single_optional(
            schema, fut,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{Field, Schema};
    use datafusion::datasource::memory::DataSourceExec;
    use datafusion::physical_plan::collect;
    use datafusion::physical_plan::metrics::MetricValue;
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::file::{OpenOptionsSessionExt as _, WriteOptionsSessionExt as _};
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex_datafusion::VortexFormat;

    use crate::storage::file_cache::PreparedColumnStats;

    fn make_granule(
        row_range: (u64, u64),
        min: Option<StatScalar>,
        max: Option<StatScalar>,
        non_null: Option<u32>,
        null_count: Option<u32>,
        exact: bool,
    ) -> GranuleStats {
        GranuleStats {
            row_range,
            min,
            max,
            non_null,
            null_count,
            nan_count: Some(0),
            sum_i128: None,
            sum_overflow: false,
            dict_code_range: None,
            exact,
        }
    }

    fn find_scan(plan: &Arc<dyn ExecutionPlan>) -> Option<(FileScanConfig, VortexSource)> {
        if let Some(dse) = plan.downcast_ref::<DataSourceExec>()
            && let Some(fsc) = dse.data_source().downcast_ref::<FileScanConfig>()
            && let Some(vs) = fsc.file_source().downcast_ref::<VortexSource>()
        {
            return Some((fsc.clone(), vs.clone()));
        }
        for child in plan.children() {
            if let Some(found) = find_scan(child) {
                return Some(found);
            }
        }
        None
    }

    /// Writes `batches` to separate Vortex files in an in-memory object store
    /// and returns a `SessionContext` with table `t` registered plus its
    /// underlying `(FileScanConfig, VortexSource, SchemaRef)`.
    async fn setup_vortex_scan_fixture(
        batches: &[RecordBatch],
        filter_sql: Option<&str>,
    ) -> (
        datafusion::prelude::SessionContext,
        FileScanConfig,
        VortexSource,
        SchemaRef,
    ) {
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::ObjectStore;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use url::Url;
        use vortex::arrow::ArrowSessionExt as _;

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let schema = batches[0].schema();
        for (idx, batch) in batches.iter().enumerate() {
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("data/part-{idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown writer");
        }

        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://topk/").expect("url"),
            Arc::clone(&store),
        );
        let config = SessionConfig::new().with_target_partitions(2);
        let ctx = SessionContext::new_with_config_rt(config, runtime);
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://topk/data/").expect("table url");
        let table_cfg = ListingTableConfig::new(table_url)
            .with_listing_options(opts)
            .with_schema(Arc::clone(&schema));
        let table = Arc::new(ListingTable::try_new(table_cfg).expect("listing table"));
        ctx.register_table("t", table).expect("register table");

        let sql = match filter_sql {
            Some(pred) => format!("SELECT * FROM t WHERE {pred}"),
            None => "SELECT * FROM t".to_owned(),
        };
        let plan = ctx
            .sql(&sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("physical plan");

        let (fsc, vs) = find_scan(&plan).expect("DataSourceExec(VortexSource) present");
        let scan_schema = plan.schema();
        (ctx, fsc, vs, scan_schema)
    }

    fn metric_count(plan: &dyn ExecutionPlan, name: &str) -> Option<usize> {
        let set = plan.metrics()?;
        let mut found = false;
        let mut total = 0usize;
        for m in set.iter() {
            if let MetricValue::Count {
                name: metric_name,
                count,
            } = m.value()
                && metric_name.as_ref() == name
            {
                found = true;
                total += count.value();
            }
        }
        found.then_some(total)
    }

    /// Required Acceptance 3.6:
    /// `(a,4,40),(a,3,30)` in earlier span and `(a,1,11),(a,2,20),(b,1,10)` in
    /// last span of a file sorted on leading key `key` alone, with a separate
    /// filtered-out `(a,0,99)` row. `ORDER BY key, secondary LIMIT 2 OFFSET 1`
    /// must return payload IDs `[20, 30]` in that order, and Phase 2 payload
    /// gather must touch only admitted locators (`<= skip + fetch`).
    #[tokio::test]
    async fn top_k_scan_required_acceptance_3_6_offset_and_late_gather_work() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8, false),
            Field::new("secondary", DataType::Int64, false),
            Field::new("id", DataType::Int64, false),
        ]));
        let span1 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["a", "a", "a"])),
                Arc::new(Int64Array::from(vec![0, 4, 3])),
                Arc::new(Int64Array::from(vec![99, 40, 30])),
            ],
        )
        .expect("span1");
        let span2 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["a", "a", "b"])),
                Arc::new(Int64Array::from(vec![1, 2, 1])),
                Arc::new(Int64Array::from(vec![11, 20, 10])),
            ],
        )
        .expect("span2");

        let (ctx, fsc, vs, scan_schema) =
            setup_vortex_scan_fixture(&[span1, span2], Some("secondary > 0")).await;

        let sort_exprs = LexOrdering::new(vec![
            PhysicalSortExpr::new(
                Arc::new(Column::new("key", 0)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
            PhysicalSortExpr::new(
                Arc::new(Column::new("secondary", 1)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
        ])
        .expect("lex ordering");

        // 3 output cols `(key, secondary, id)` with 2 sort cols must be accepted!
        let exec = Arc::new(
            VortexTopKScanExec::try_new(sort_exprs, 1, 2, fsc, vs, scan_schema, None)
                .expect("3-col projection with 2 sort cols and OFFSET must be accepted"),
        );
        assert!(!exec.skips_phase2());

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, ctx.task_ctx())
            .await
            .expect("collect top-k");
        let combined = concat_batches(&exec.schema(), &batches).expect("concat");
        assert_eq!(combined.num_rows(), 2);

        let ids = combined
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id col");
        assert_eq!(ids.values().as_ref(), &[20, 30]);

        let gathered = metric_count(exec.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC)
            .expect("work diagnostics enabled must record topk_payload_rows_gathered");
        assert_eq!(
            gathered, 2,
            "Phase 2 must gather only the 2 admitted output locators, never all 6 rows"
        );
        let selected_at_boundary = metric_count(exec.as_ref(), TOPK_PHASE2_SELECTED_ROWS_METRIC)
            .expect("work diagnostics enabled must record topk_phase2_selected_rows");
        assert_eq!(
            selected_at_boundary, 2,
            "Selection::IncludeByIndex at the Vortex read boundary must select exactly the 2 post-OFFSET winning rows"
        );
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// Verifies `LIMIT 0` gathers zero payload rows and emits an empty batch,
    /// and `OFFSET` past available rows gathers zero payload rows.
    #[tokio::test]
    async fn top_k_scan_limit_zero_and_offset_past_end() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8, false),
            Field::new("secondary", DataType::Int64, false),
            Field::new("id", DataType::Int64, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["a", "b"])),
                Arc::new(Int64Array::from(vec![1, 2])),
                Arc::new(Int64Array::from(vec![10, 20])),
            ],
        )
        .expect("batch");

        let (ctx, fsc, vs, scan_schema) = setup_vortex_scan_fixture(&[batch], None).await;
        let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("key", 0)),
            SortOptions::default(),
        )])
        .expect("lex ordering");

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;

        // LIMIT 0
        let exec_zero = Arc::new(
            VortexTopKScanExec::try_new(
                sort_exprs.clone(),
                0,
                0,
                fsc.clone(),
                vs.clone(),
                Arc::clone(&scan_schema),
                None,
            )
            .expect("LIMIT 0 must be accepted"),
        );
        let zero_batches = collect(
            Arc::clone(&exec_zero) as Arc<dyn ExecutionPlan>,
            ctx.task_ctx(),
        )
        .await
        .expect("collect limit 0");
        let zero_combined = concat_batches(&exec_zero.schema(), &zero_batches).expect("concat");
        assert_eq!(zero_combined.num_rows(), 0);
        assert_eq!(
            metric_count(exec_zero.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
            Some(0)
        );

        // OFFSET 10 LIMIT 2 over 2 rows
        let exec_skip = Arc::new(
            VortexTopKScanExec::try_new(sort_exprs, 10, 2, fsc, vs, scan_schema, None)
                .expect("OFFSET past end must be accepted"),
        );
        let skip_batches = collect(
            Arc::clone(&exec_skip) as Arc<dyn ExecutionPlan>,
            ctx.task_ctx(),
        )
        .await
        .expect("collect offset past end");
        let skip_combined = concat_batches(&exec_skip.schema(), &skip_batches).expect("concat");
        assert_eq!(skip_combined.num_rows(), 0);
        assert_eq!(
            metric_count(exec_skip.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
            Some(0)
        );
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// Proves Option-A overlapping parts pruning legality:
    /// - Cannot stop early / prune a second file or later granule whose best
    ///   leading key equals the heap worst (a better secondary key may exist!).
    /// - Can prune strictly worse exact granules.
    /// - Respects `NULLS FIRST` vs `NULLS LAST`, float `NaN` in `DESC`, and
    ///   declines whenever `exact == false` or sort metadata is missing/mismatched.
    #[test]
    fn option_a_overlapping_parts_pruning_null_order_and_inexact_decline() {
        let asc_nulls_last = SortOptions {
            descending: false,
            nulls_first: false,
        };
        let asc_nulls_first = SortOptions {
            descending: false,
            nulls_first: true,
        };
        let desc_nulls_last = SortOptions {
            descending: true,
            nulls_first: false,
        };

        // Part 0: sorted on col 1 ASC NULLS LAST, granule 0 = [a, a]
        let part0 = PartSortEvidence {
            sort_columns: vec![PartSortColumn {
                field_id: 1,
                descending: false,
                nulls_first: false,
            }],
            prepared_index: Some(SharedPreparedFileIndex::from_uncharged(PreparedFileIndex {
                row_count: 2,
                granule_rows: 8192,
                columns: vec![PreparedColumnStats {
                    col_id: 1,
                    file_stats: make_granule(
                        (0, 2),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(2),
                        Some(0),
                        true,
                    ),
                    granules: vec![make_granule(
                        (0, 2),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(2),
                        Some(0),
                        true,
                    )],
                }],
            })),
        };

        // Part 1: overlapping leading key! Granule 0 = [a, b], Granule 1 = [c, d].
        let g1_overlap = make_granule(
            (0, 3),
            Some(StatScalar::Bytes(b"a".to_vec())),
            Some(StatScalar::Bytes(b"b".to_vec())),
            Some(3),
            Some(0),
            true,
        );
        let g1_strictly_worse = make_granule(
            (3, 5),
            Some(StatScalar::Bytes(b"c".to_vec())),
            Some(StatScalar::Bytes(b"d".to_vec())),
            Some(2),
            Some(0),
            true,
        );
        let part1 = PartSortEvidence {
            sort_columns: vec![PartSortColumn {
                field_id: 1,
                descending: false,
                nulls_first: false,
            }],
            prepared_index: Some(SharedPreparedFileIndex::from_uncharged(PreparedFileIndex {
                row_count: 5,
                granule_rows: 8192,
                columns: vec![PreparedColumnStats {
                    col_id: 1,
                    file_stats: make_granule(
                        (0, 5),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(StatScalar::Bytes(b"d".to_vec())),
                        Some(5),
                        Some(0),
                        true,
                    ),
                    granules: vec![g1_overlap.clone(), g1_strictly_worse.clone()],
                }],
            })),
        };

        // Both overlapping parts are eligible and scheduled in best-bound order.
        let planned =
            plan_option_a_granule_order(&[part0, part1], 1, &DataType::Utf8, asc_nulls_last);
        assert_eq!(planned.len(), 3);
        assert_eq!(planned[0].part_idx, 0);
        assert_eq!(planned[1].part_idx, 1);
        assert_eq!(planned[1].granule_idx, 0);
        assert_eq!(planned[2].part_idx, 1);
        assert_eq!(planned[2].granule_idx, 1);

        // When heap worst leading key is "a":
        // - Overlapping granule [a, b] MUST NOT be pruned (secondary tie could win!).
        // - Strictly worse granule [c, d] CAN be pruned.
        let worst_a = SortVal::Bytes(b"a".to_vec());
        assert!(
            !can_prune_granule(&g1_overlap, &DataType::Utf8, &worst_a, asc_nulls_last),
            "overlapping granule with equal leading key must not be pruned"
        );
        assert!(
            can_prune_granule(
                &g1_strictly_worse,
                &DataType::Utf8,
                &worst_a,
                asc_nulls_last
            ),
            "strictly worse exact granule must be prunable"
        );

        // NULLS FIRST: granule with null_count > 0 or unknown null_count CANNOT be pruned when worst is non-null.
        let g_with_null = make_granule(
            (0, 2),
            Some(StatScalar::Bytes(b"z".to_vec())),
            Some(StatScalar::Bytes(b"z".to_vec())),
            Some(1),
            Some(1),
            true,
        );
        assert!(!can_prune_granule(
            &g_with_null,
            &DataType::Utf8,
            &worst_a,
            asc_nulls_first
        ));
        // Under NULLS LAST, the same granule's best non-null is "z" > "a", so it CAN be pruned.
        assert!(can_prune_granule(
            &g_with_null,
            &DataType::Utf8,
            &worst_a,
            asc_nulls_last
        ));

        // All-null granule under NULLS LAST is strictly worse than any non-null worst.
        let g_all_null = make_granule((0, 2), None, None, Some(0), Some(2), true);
        assert!(can_prune_granule(
            &g_all_null,
            &DataType::Utf8,
            &worst_a,
            asc_nulls_last
        ));
        assert!(!can_prune_granule(
            &g_all_null,
            &DataType::Utf8,
            &worst_a,
            asc_nulls_first
        ));

        // Inexact granule (`exact == false`) MUST NEVER be pruned and MUST decline ZoneWalk.
        let mut g_inexact = g1_strictly_worse;
        g_inexact.exact = false;
        assert!(!can_prune_granule(
            &g_inexact,
            &DataType::Utf8,
            &worst_a,
            asc_nulls_last
        ));
        let inexact_part = PartSortEvidence {
            sort_columns: vec![PartSortColumn {
                field_id: 1,
                descending: false,
                nulls_first: false,
            }],
            prepared_index: Some(SharedPreparedFileIndex::from_uncharged(PreparedFileIndex {
                row_count: 2,
                granule_rows: 8192,
                columns: vec![PreparedColumnStats {
                    col_id: 1,
                    file_stats: g_inexact.clone(),
                    granules: vec![g_inexact],
                }],
            })),
        };
        assert_eq!(
            evaluate_part_zone_walk(&inexact_part, 1, &DataType::Utf8, asc_nulls_last),
            ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::InexactStatistics)
        );

        // Missing sort metadata declines cleanly.
        let unsorted_part = PartSortEvidence {
            sort_columns: Vec::new(),
            prepared_index: None,
        };
        assert_eq!(
            evaluate_part_zone_walk(&unsorted_part, 1, &DataType::Utf8, asc_nulls_last),
            ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingSortMetadata)
        );

        // Null order mismatch (ASC NULLS LAST part vs ASC NULLS FIRST query) declines cleanly.
        let mismatched_null_part = PartSortEvidence {
            sort_columns: vec![PartSortColumn {
                field_id: 1,
                descending: false,
                nulls_first: false,
            }],
            prepared_index: None,
        };
        assert_eq!(
            evaluate_part_zone_walk(&mismatched_null_part, 1, &DataType::Utf8, asc_nulls_first),
            ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::NullOrderMismatch)
        );

        // Float DESC with unknown/nonzero NaN count must not prune against finite worst.
        let mut g_float_nan = make_granule(
            (0, 2),
            Some(StatScalar::F64(1.0)),
            Some(StatScalar::F64(2.0)),
            Some(2),
            Some(0),
            true,
        );
        g_float_nan.nan_count = Some(1);
        assert!(!can_prune_granule(
            &g_float_nan,
            &DataType::Float64,
            &SortVal::F64(10.0),
            desc_nulls_last
        ));
    }

    /// Proves dictionary-encoded Top-K counts row occurrences (NOT unique codes!).
    #[tokio::test]
    async fn top_k_scan_dictionary_counts_occurrences_not_unique_codes() {
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::ObjectStore;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use url::Url;

        // Build a Vortex DictArray where code 0 ("a") occurs 4 times and code 1 ("b") occurs 2 times.
        let dict_values = VarBinViewArray::from_iter_str(["a", "b"]).into_array();
        let codes = PrimitiveArray::from_iter([0u32, 0, 1, 0, 1, 0]).into_array();
        let dict_col = DictArray::try_new(codes, dict_values)
            .expect("dict array")
            .into_array();
        let ids = PrimitiveArray::from_iter([10i64, 20, 30, 40, 50, 60]).into_array();
        let struct_arr = StructArray::try_new(
            vortex::dtype::FieldNames::from(["key", "id"]),
            vec![dict_col, ids],
            6,
            Validity::NonNullable,
        )
        .expect("struct array")
        .into_array();

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let path = ObjPath::from("dict/part-0.vortex");
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .write(&mut writer, struct_arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown writer");

        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8View, false),
            Field::new("id", DataType::Int64, false),
        ]));
        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://dict/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://dict/dict/").expect("url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        let plan = ctx
            .sql("SELECT key, id FROM t")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let dse = plan
            .downcast_ref::<DataSourceExec>()
            .expect("DataSourceExec");
        let fsc = dse
            .data_source()
            .downcast_ref::<FileScanConfig>()
            .expect("FileScanConfig")
            .clone();
        let vs = fsc
            .file_source()
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone();

        let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("key", 0)),
            SortOptions::default(),
        )])
        .expect("sort");
        let exec = Arc::new(
            VortexTopKScanExec::try_new(sort_exprs, 0, 3, fsc, vs, plan.schema(), None)
                .expect("top-k scan"),
        );
        let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, ctx.task_ctx())
            .await
            .expect("collect");
        let combined = concat_batches(&exec.schema(), &batches).expect("concat");
        assert_eq!(combined.num_rows(), 3);
        let key_col = combined
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::StringViewArray>()
            .expect("utf8view");
        for row in 0..3 {
            assert_eq!(
                key_col.value(row),
                "a",
                "all 3 Top-K rows must be repeated occurrences of 'a'"
            );
        }
    }

    /// Proves Option-A per-granule ZoneWalk pruning actually activates on a
    /// real multi-granule persisted Vortex file while preserving a
    /// secondary-key winner in a later overlapping granule.
    #[tokio::test]
    async fn top_k_scan_zone_walk_prunes_strictly_worse_granules_while_preserving_secondary_winner()
    {
        let mut key_meta = std::collections::HashMap::new();
        key_meta.insert("PARQUET:field_id".to_owned(), "1".to_owned());
        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8, false).with_metadata(key_meta),
            Field::new("secondary", DataType::Int64, false),
            Field::new("id", DataType::Int64, false),
        ]));
        // 4 logical granules in one persisted file sorted on `key` ASC:
        //   G0 [0..2): ("a", 4, 40), ("a", 3, 30)
        //   G1 [2..5): ("a", 1, 11), ("a", 2, 20), ("b", 1, 10)  <- secondary winner in later granule!
        //   G2 [5..7): ("c", 1, 100), ("d", 1, 200)               <- strictly worse than "a" -> pruned!
        //   G3 [7..9): ("e", 1, 300), ("f", 1, 400)               <- strictly worse than "a" -> pruned!
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec![
                    "a", "a", "a", "a", "b", "c", "d", "e", "f",
                ])),
                Arc::new(Int64Array::from(vec![4, 3, 1, 2, 1, 1, 1, 1, 1])),
                Arc::new(Int64Array::from(vec![
                    40, 30, 11, 20, 10, 100, 200, 300, 400,
                ])),
            ],
        )
        .expect("multi-granule batch");

        let (ctx, mut fsc, vs, scan_schema) = setup_vortex_scan_fixture(&[batch], None).await;
        // Single worker ensures deterministic granule-by-granule ZoneWalk.
        let single_cfg = datafusion::prelude::SessionConfig::new().with_target_partitions(1);
        let single_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            single_cfg,
            Arc::clone(&ctx.runtime_env()),
        );

        let prepared_index = SharedPreparedFileIndex::from_uncharged(PreparedFileIndex {
            row_count: 9,
            granule_rows: 2,
            columns: vec![PreparedColumnStats {
                col_id: 1,
                file_stats: make_granule(
                    (0, 9),
                    Some(StatScalar::Bytes(b"a".to_vec())),
                    Some(StatScalar::Bytes(b"f".to_vec())),
                    Some(9),
                    Some(0),
                    true,
                ),
                granules: vec![
                    make_granule(
                        (0, 2),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(2),
                        Some(0),
                        true,
                    ),
                    make_granule(
                        (2, 5),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(StatScalar::Bytes(b"b".to_vec())),
                        Some(3),
                        Some(0),
                        true,
                    ),
                    make_granule(
                        (5, 7),
                        Some(StatScalar::Bytes(b"c".to_vec())),
                        Some(StatScalar::Bytes(b"d".to_vec())),
                        Some(2),
                        Some(0),
                        true,
                    ),
                    make_granule(
                        (7, 9),
                        Some(StatScalar::Bytes(b"e".to_vec())),
                        Some(StatScalar::Bytes(b"f".to_vec())),
                        Some(2),
                        Some(0),
                        true,
                    ),
                ],
            }],
        });
        let evidence = PartSortEvidence {
            sort_columns: vec![PartSortColumn {
                field_id: 1,
                descending: false,
                nulls_first: false,
            }],
            prepared_index: Some(prepared_index),
        };
        for group in &mut fsc.file_groups {
            let files: Vec<PartitionedFile> = group
                .iter()
                .map(|file| {
                    let mut cloned = file.clone();
                    cloned.range = None;
                    cloned.extensions.insert(evidence.clone());
                    cloned
                })
                .collect();
            *group = datafusion::datasource::physical_plan::FileGroup::new(files);
        }

        let sort_exprs = LexOrdering::new(vec![
            PhysicalSortExpr::new(
                Arc::new(Column::new("key", 0)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
            PhysicalSortExpr::new(
                Arc::new(Column::new("secondary", 1)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
        ])
        .expect("lex ordering");

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let exec = Arc::new(
            VortexTopKScanExec::try_new(sort_exprs, 1, 2, fsc, vs, scan_schema, None)
                .expect("top-k scan"),
        );
        let batches = collect(
            Arc::clone(&exec) as Arc<dyn ExecutionPlan>,
            single_ctx.task_ctx(),
        )
        .await
        .expect("collect top-k");
        let combined = concat_batches(&exec.schema(), &batches).expect("concat");
        assert_eq!(combined.num_rows(), 2);
        let ids = combined
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id col");
        assert_eq!(
            ids.values().as_ref(),
            &[20, 30],
            "secondary-key winner in later overlapping granule G1 must be preserved"
        );
        assert_eq!(
            metric_count(exec.as_ref(), TOPK_GRANULES_PRUNED_METRIC),
            Some(2),
            "strictly worse granules G2 and G3 must be pruned by Option-A ZoneWalk"
        );
        assert_eq!(single_ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// Proves that `VortexTopKScanExec` retains its output `FusedReservation`
    /// inside the returned stream until the stream is dropped (both Phase 2
    /// gather and direct-emit paths).
    #[tokio::test]
    async fn top_k_scan_retains_output_reservation_until_stream_drop() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8, false),
            Field::new("id", DataType::Int64, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec![
                    "alpha_payload",
                    "beta_payload",
                    "gamma_payload",
                ])),
                Arc::new(Int64Array::from(vec![10, 20, 30])),
            ],
        )
        .expect("batch");

        let (ctx, fsc, vs, scan_schema) = setup_vortex_scan_fixture(&[batch], None).await;
        let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("key", 0)),
            SortOptions::default(),
        )])
        .expect("sort");

        // Case 1: Phase 2 gather (output includes non-sort payload column `id`).
        let exec_p2 = Arc::new(
            VortexTopKScanExec::try_new(
                sort_exprs.clone(),
                0,
                2,
                fsc.clone(),
                vs.clone(),
                Arc::clone(&scan_schema),
                None,
            )
            .expect("p2 exec"),
        );
        let mut stream_p2 = exec_p2.execute(0, ctx.task_ctx()).expect("execute p2");
        let out_p2 = stream_p2.next().await.expect("batch").expect("ok batch");
        assert!(out_p2.get_array_memory_size() > 0);
        assert!(
            ctx.runtime_env().memory_pool.reserved() >= out_p2.get_array_memory_size(),
            "Phase 2 output Arrow buffers must remain charged while stream is alive"
        );
        drop(stream_p2);
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);

        // Case 2: Direct-emit (output projected strictly to sort key `key`).
        let direct_schema = Arc::new(Schema::new(vec![Field::new("key", DataType::Utf8, false)]));
        let exec_direct = Arc::new(
            VortexTopKScanExec::try_new(
                sort_exprs,
                0,
                2,
                fsc,
                vs,
                scan_schema,
                Some((direct_schema, vec![0])),
            )
            .expect("direct exec"),
        );
        assert!(exec_direct.skips_phase2());
        let mut stream_direct = exec_direct
            .execute(0, ctx.task_ctx())
            .expect("execute direct");
        let out_direct = stream_direct
            .next()
            .await
            .expect("batch")
            .expect("ok batch");
        assert!(out_direct.get_array_memory_size() > 0);
        assert!(
            ctx.runtime_env().memory_pool.reserved() >= out_direct.get_array_memory_size(),
            "Direct-emit output Arrow buffers must remain charged while stream is alive"
        );
        drop(stream_direct);
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// Proves `fuse_worker_vortex_plans` fuses `VortexTopKScanExec` on
    /// distributed workers while preserving exact pre-order node count for
    /// `datafusion-distributed` metric folding.
    #[tokio::test]
    async fn fuse_worker_vortex_plans_fuses_top_k_scan_preserving_metric_topology() {
        fn count_nodes(plan: &Arc<dyn ExecutionPlan>) -> usize {
            1 + plan.children().into_iter().map(count_nodes).sum::<usize>()
        }

        /// Returns `true` when `plan` or any descendant is a [`VortexTopKScanExec`].
        fn contains_top_k(plan: &Arc<dyn ExecutionPlan>) -> bool {
            if plan.downcast_ref::<VortexTopKScanExec>().is_some() {
                return true;
            }
            plan.children().into_iter().any(contains_top_k)
        }

        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8, false),
            Field::new("secondary", DataType::Int64, false),
            Field::new("id", DataType::Int64, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["b", "a", "a", "c"])),
                Arc::new(Int64Array::from(vec![1, 2, 1, 5])),
                Arc::new(Int64Array::from(vec![10, 20, 11, 30])),
            ],
        )
        .expect("batch");

        let (ctx, _, _, _) = setup_vortex_scan_fixture(&[batch], None).await;
        let baseline = ctx
            .sql("SELECT key, secondary, id FROM t ORDER BY key ASC, secondary ASC LIMIT 2")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let baseline_nodes = count_nodes(&baseline);

        let worker_fused = super::super::planner::fuse_worker_vortex_plans(Arc::clone(&baseline));
        assert!(
            contains_top_k(&worker_fused),
            "fuse_worker_vortex_plans must fuse VortexTopKScanExec on distributed workers"
        );
        assert_eq!(
            count_nodes(&worker_fused),
            baseline_nodes,
            "worker metric_topology_child must preserve exact pre-order node count"
        );

        let batches = collect(worker_fused, ctx.task_ctx())
            .await
            .expect("execute worker fused top-k");
        let combined = concat_batches(&schema, &batches).expect("concat");
        let ids = combined
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id col");
        assert_eq!(ids.values().as_ref(), &[11, 20]);
    }

    /// Proves the structural-advantage admission rule in
    /// `try_fuse_ordered_top_k_scan`: narrow unbounded ClickBench Q24/Q25/Q26
    /// shapes without deferred payload or exact pruning bounds decline
    /// [`VortexTopKScanExec`] (retaining vectorized `SortExec(fetch=K)` with
    /// exact ordered results), while wide Q23 (`SELECT *`) and genuinely
    /// deferred-payload queries admit [`VortexTopKScanExec`].
    #[tokio::test]
    async fn capability_admission_admits_q24_q25_q26_q23_and_deferred_payload() {
        /// Returns `true` when `plan` or any descendant is a [`VortexTopKScanExec`].
        fn contains_top_k(plan: &Arc<dyn ExecutionPlan>) -> bool {
            if plan.downcast_ref::<VortexTopKScanExec>().is_some() {
                return true;
            }
            plan.children().into_iter().any(contains_top_k)
        }

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, false),
            Field::new("url", DataType::Utf8, false),
            Field::new("payload1", DataType::Int64, false),
            Field::new("payload2", DataType::Int64, false),
            Field::new("keep", DataType::Boolean, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![30, 10, 20, 40])),
                Arc::new(StringArray::from(vec!["beta", "", "alpha", "gamma"])),
                Arc::new(StringArray::from(vec![
                    "https://google.com/1",
                    "https://example.com/2",
                    "https://google.com/3",
                    "https://google.com/4",
                ])),
                Arc::new(Int64Array::from(vec![100, 200, 300, 400])),
                Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
                Arc::new(arrow::array::BooleanArray::from(vec![
                    true, false, true, true,
                ])),
            ],
        )
        .expect("batch");

        let (ctx, _, _, _) = setup_vortex_scan_fixture(&[batch], None).await;

        // Narrow Q24/Q25/Q26 shapes without exact pruning bounds or deferred
        // payload must retain vectorized `SortExec(fetch=K)` AND execute with
        // exact ordered result parity.
        for (label, sql, expected_phrases) in [
            (
                "Q24",
                "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time LIMIT 2",
                vec!["alpha", "beta"],
            ),
            (
                "Q25",
                "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY search_phrase LIMIT 2",
                vec!["alpha", "beta"],
            ),
            (
                "Q26",
                "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time, search_phrase LIMIT 2",
                vec!["alpha", "beta"],
            ),
        ] {
            let plan = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = super::super::planner::fuse_vortex_plans(plan);
            assert!(
                !contains_top_k(&fused),
                "{label} unbounded narrow query without deferred payload must retain SortExec: {sql}"
            );
            let out_schema = fused.schema();
            let batches = collect(fused, ctx.task_ctx()).await.expect("collect");
            let combined = concat_batches(&out_schema, &batches).expect("concat");
            let phrases = combined
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("search_phrase");
            let got: Vec<&str> = (0..combined.num_rows()).map(|r| phrases.value(r)).collect();
            assert_eq!(
                got, expected_phrases,
                "{label} plan must preserve exact ordered result parity"
            );
        }

        // Wide Q23 (`SELECT *`) and genuinely deferred-payload query must admit VortexTopKScanExec.
        for (label, sql) in [
            (
                "Q23",
                "SELECT * FROM t WHERE url LIKE '%google%' ORDER BY event_time LIMIT 2",
            ),
            (
                "deferred_payload",
                "SELECT payload1 FROM t WHERE keep = true ORDER BY search_phrase ASC, event_time ASC LIMIT 2 OFFSET 1",
            ),
        ] {
            let plan = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = super::super::planner::fuse_vortex_plans(plan);
            assert!(
                contains_top_k(&fused),
                "{label} query with deferred payload must admit VortexTopKScanExec: {sql}"
            );
        }
    }

    /// Work-budget proof for dictionary Top-K admission over a multi-file,
    /// multi-dictionary table with tied sort keys, `NULL`s, empty strings, and
    /// `OFFSET`: deferred-payload Q24/Q25/Q26 and wide Q23 shapes are admitted
    /// into [`VortexTopKScanExec`], return results identical to the unfused
    /// `SortExec` plan, and late payload gathering stays bounded by the
    /// retained `OFFSET + LIMIT` candidates regardless of table size.
    #[tokio::test]
    async fn dictionary_topk_100m_rows_narrow_wide_and_ties() {
        use datafusion::execution::memory_pool::GreedyMemoryPool;

        /// Recursively locates the first [`VortexTopKScanExec`] node in `plan`.
        fn find_top_k(plan: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
            if plan.downcast_ref::<VortexTopKScanExec>().is_some() {
                return Some(Arc::clone(plan));
            }
            plan.children().into_iter().find_map(find_top_k)
        }

        const FILES: usize = 3;
        const ROWS: usize = 6_000;
        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("uniq", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, true),
            Field::new("url", DataType::Utf8, false),
            Field::new("payload", DataType::Int64, false),
        ]));
        let batches: Vec<RecordBatch> = (0..FILES)
            .map(|f| {
                let row = |i: usize| f * ROWS + i;
                let phrases: Vec<Option<String>> = (0..ROWS)
                    .map(|i| match (i * 7 + f * 3) % 11 {
                        0 => None,
                        1 => Some(String::new()),
                        k => Some(format!("phrase-{:02}", (k * (f + 2) + i % 13) % 40)),
                    })
                    .collect();
                RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![
                        Arc::new(Int64Array::from_iter_values(
                            (0..ROWS).map(|i| i64::try_from((row(i) * 31) % 211).expect("fits")),
                        )),
                        Arc::new(Int64Array::from_iter_values(
                            (0..ROWS).map(|i| i64::try_from(row(i)).expect("fits")),
                        )),
                        Arc::new(StringArray::from(phrases)),
                        Arc::new(StringArray::from_iter_values((0..ROWS).map(|i| {
                            if row(i) % 5 == 0 {
                                format!("https://google.com/{}", row(i))
                            } else {
                                format!("https://example.com/{}", row(i))
                            }
                        }))),
                        Arc::new(Int64Array::from_iter_values(
                            (0..ROWS).map(|i| i64::try_from(row(i) * 10).expect("fits")),
                        )),
                    ],
                )
                .expect("batch")
            })
            .collect();
        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let (ctx, fsc, vs, _) = setup_vortex_scan_fixture(&batches, None).await;

        for (label, sql, window) in [
            (
                "Q24_deferred",
                "SELECT search_phrase, payload FROM t WHERE search_phrase <> '' ORDER BY uniq LIMIT 10",
                10,
            ),
            (
                "Q25_deferred",
                "SELECT search_phrase, payload FROM t WHERE search_phrase <> '' ORDER BY search_phrase, uniq LIMIT 10",
                10,
            ),
            (
                "Q25_nulls_first_desc_offset",
                "SELECT search_phrase, payload FROM t ORDER BY search_phrase DESC NULLS FIRST, uniq ASC LIMIT 7 OFFSET 3",
                10,
            ),
            (
                "Q25_nulls_last_offset",
                "SELECT search_phrase, payload FROM t ORDER BY search_phrase ASC NULLS LAST, uniq ASC LIMIT 7 OFFSET 40",
                47,
            ),
            (
                "Q26_deferred",
                "SELECT search_phrase, payload FROM t WHERE search_phrase <> '' ORDER BY event_time, search_phrase, uniq LIMIT 10",
                10,
            ),
            (
                "Q26_offset",
                "SELECT search_phrase, payload FROM t WHERE search_phrase <> '' ORDER BY event_time, search_phrase, uniq LIMIT 10 OFFSET 5",
                15,
            ),
            (
                "Q23",
                "SELECT * FROM t WHERE url LIKE '%google%' ORDER BY event_time, uniq LIMIT 10 OFFSET 5",
                15,
            ),
        ] {
            let baseline = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let plan_for_fuse = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
            let top_k = find_top_k(&fused)
                .unwrap_or_else(|| panic!("{label} must admit VortexTopKScanExec: {sql}"));

            let expected = concat_batches(
                &baseline.schema(),
                &collect(baseline, ctx.task_ctx()).await.expect("baseline"),
            )
            .expect("concat baseline");
            let got = concat_batches(
                &fused.schema(),
                &collect(Arc::clone(&fused), ctx.task_ctx())
                    .await
                    .expect("fused"),
            )
            .expect("concat fused");
            assert_eq!(got, expected, "{label}: exact ordered parity with SortExec");

            let metrics = top_k
                .metrics()
                .unwrap_or_else(|| panic!("{label}: VortexTopKScanExec must publish metrics"));
            let gathered: usize = metrics
                .iter()
                .find(|m| m.value().name() == TOPK_PAYLOAD_ROWS_GATHERED_METRIC)
                .unwrap_or_else(|| {
                    panic!("{label}: {TOPK_PAYLOAD_ROWS_GATHERED_METRIC} metric must be present")
                })
                .value()
                .as_usize();
            assert!(
                gathered <= window,
                "{label}: payload gather {gathered} must stay within OFFSET+LIMIT {window}, not table size {}",
                FILES * ROWS
            );
            assert_eq!(
                ctx.runtime_env().memory_pool.reserved(),
                0,
                "{label}: pool must settle to 0 after execution"
            );
        }

        // Numeric primary-key Top-K (Q23 shape) WITH an actual string
        // dictionary column present in the segment must perform 0 string-cache
        // registrations and 0 verdict-table registrations, and settle the pool
        // to 0 on both success and tight-pool OOM.
        let num_sort = LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("event_time", 0)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        )])
        .expect("lex");
        let num_exec = VortexTopKScanExec::try_new(
            num_sort,
            0,
            10,
            fsc.clone(),
            vs.clone(),
            Arc::clone(&schema),
            None,
        )
        .expect("num try_new");
        let sorted_dict_vals = vortex::array::arrays::VarBinViewArray::from_iter_str(
            (0..64).map(|i| format!("dict-{i:03}")),
        )
        .into_array();
        let dict_codes_arr =
            vortex::array::arrays::PrimitiveArray::from_iter((0..2048_u32).map(|i| (i * 17) % 64));
        let num_seg = DecodedSegment {
            len: 2048,
            columns: vec![
                VortexColumn::Primitive {
                    array: vortex::array::arrays::PrimitiveArray::from_iter(
                        (0..2048_i64).map(|i| (i * 7919) % 50_000),
                    ),
                    validity: Mask::new_true(2048),
                    offset: 0,
                    len: 2048,
                },
                VortexColumn::Dict {
                    codes: DictCodes::Primitive(dict_codes_arr),
                    codes_validity: Mask::new_true(2048),
                    values: sorted_dict_vals.clone(),
                    compacted: None,
                    offset: 0,
                    len: 2048,
                },
            ],
        };
        let row_ids: Vec<u64> = (0..2048_u64).collect();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        {
            let mut tracked = FusedReservation::new("num_topk_with_str_dict", &pool);
            let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(11);
            let mut heap_bytes = 0usize;
            let shared_dicts = Arc::new(SharedProbeDictCache::new(&pool, None, None));
            let mut resolver =
                SpanProbeDictResolver::new(shared_dicts, &pool, "num_topk_with_str_dict");
            let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Int64);
            let mut vctx = num_exec
                .spec
                .phase1_source
                .vortex_session()
                .create_execution_ctx();
            ingest_general_segment(
                &num_seg,
                Some(&row_ids),
                0,
                &num_exec.spec,
                &mut heap,
                &mut heap_bytes,
                0,
                &mut tracked,
                &mut scratch,
                None,
                &mut resolver,
                &mut vctx,
                None,
            )
            .expect("numeric primary ingest with string dict present");
            resolver.retire_span();
            assert_eq!(resolver.string_cache_registrations(), 0);
            assert_eq!(resolver.verdict_entries(), 0);
            assert_eq!(heap.len(), 10);
        }
        assert_eq!(pool.reserved(), 0, "numeric Top-K success must settle pool");

        // Tight-pool OOM on numeric Top-K settles to 0.
        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
        {
            let mut tracked = FusedReservation::new("num_topk_oom", &tight);
            let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(11);
            let mut heap_bytes = 0usize;
            let shared_dicts = Arc::new(SharedProbeDictCache::new(&tight, None, None));
            let mut resolver = SpanProbeDictResolver::new(shared_dicts, &tight, "num_topk_oom");
            let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Int64);
            let mut vctx = num_exec
                .spec
                .phase1_source
                .vortex_session()
                .create_execution_ctx();
            let err = ingest_general_segment(
                &num_seg,
                Some(&row_ids),
                0,
                &num_exec.spec,
                &mut heap,
                &mut heap_bytes,
                0,
                &mut tracked,
                &mut scratch,
                None,
                &mut resolver,
                &mut vctx,
                None,
            )
            .expect_err("tight pool must reject Top-K admission");
            assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        }
        assert_eq!(tight.reserved(), 0, "tight-pool OOM must settle to 0");

        // Sorted non-null string dictionary primary-key Top-K uses O(1)
        // integer-code cutoff with zero verdict-table allocation.
        let str_sort = LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("search_phrase", 2)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        )])
        .expect("lex");
        let str_exec =
            VortexTopKScanExec::try_new(str_sort, 0, 10, fsc, vs, Arc::clone(&schema), None)
                .expect("str try_new");
        let str_seg = DecodedSegment {
            len: 2048,
            columns: vec![VortexColumn::Dict {
                codes: DictCodes::Primitive(vortex::array::arrays::PrimitiveArray::from_iter(
                    (0..2048_u32).map(|i| (i * 17) % 64),
                )),
                codes_validity: Mask::new_true(2048),
                values: sorted_dict_vals,
                compacted: None,
                offset: 0,
                len: 2048,
            }],
        };
        {
            let mut tracked = FusedReservation::new("sorted_dict_cutoff", &pool);
            let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(11);
            let mut heap_bytes = 0usize;
            let shared_dicts = Arc::new(SharedProbeDictCache::new(&pool, None, None));
            let mut resolver =
                SpanProbeDictResolver::new(shared_dicts, &pool, "sorted_dict_cutoff");
            let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
            let mut vctx = str_exec
                .spec
                .phase1_source
                .vortex_session()
                .create_execution_ctx();
            ingest_general_segment(
                &str_seg,
                Some(&row_ids),
                0,
                &str_exec.spec,
                &mut heap,
                &mut heap_bytes,
                0,
                &mut tracked,
                &mut scratch,
                None,
                &mut resolver,
                &mut vctx,
                None,
            )
            .expect("sorted dict cutoff ingest");
            resolver.retire_span();
            assert_eq!(
                resolver.verdict_entries(),
                0,
                "byte-sorted dictionary must use O(1) integer cutoff without verdict-table allocation"
            );
            assert!(
                resolver.sorted_cutoff_rejections() > 1500,
                "sorted cutoff must reject losing codes in O(1), got {}",
                resolver.sorted_cutoff_rejections()
            );
            assert_eq!(heap.len(), 10);
        }
        assert_eq!(pool.reserved(), 0, "sorted cutoff path must settle pool");
    }

    /// Work-budget contract proving:
    /// 1. Byte-sortedness proofs are cached ONCE per immutable dictionary owner
    ///    and survive `retire_span()` across segments AND across warm query
    ///    executions (`sortedness_proof_runs == unique_immutable_dicts`, `+0`
    ///    on subsequent segments and warm repeats).
    /// 2. Q26 shape (`ORDER BY event_time, search_phrase`) never computes
    ///    sortedness proofs for secondary string dictionaries
    ///    (`secondary_sortedness_proof_runs == 0`), and performs
    ///    `string_cache_registrations == 0` when numeric primary keys eliminate
    ///    rows.
    /// 3. Q25 sorted-dictionary cutoff rejects losing codes in O(1) with
    ///    `rejected_rows > 0`, `rejected_row_byte_reads == 0`,
    ///    `verdict_table_allocations == 0`, exact tie/NULL/OFFSET parity, and
    ///    `pool.reserved() == 0` on both success and tight-pool OOM.
    #[tokio::test]
    async fn topk_immutable_sortedness_cache_zero_secondary_proofs_and_zero_rejected_byte_reads() {
        use datafusion::execution::memory_pool::GreedyMemoryPool;

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, true),
            Field::new("payload", DataType::Int64, false),
        ]));
        let seed_batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![10, 20, 30, 40])),
                Arc::new(StringArray::from(vec![
                    Some("a"),
                    Some("b"),
                    None,
                    Some("c"),
                ])),
                Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
            ],
        )
        .expect("seed batch");
        let (_ctx, fsc, vs, _) = setup_vortex_scan_fixture(&[seed_batch], None).await;

        let onpair_cache = Arc::new(DecodedOnPairCache::new(16 * 1024 * 1024, None));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));

        // Build two distinct immutable sorted dictionaries backed by
        // `RetainedFlatDict` (the production immutable dictionary owner) so
        // sortedness proofs survive both `retire_span()` across segments AND
        // brand-new warm query executions.
        let make_immutable_sorted_dict = |prefix: &str, count: usize| -> VortexArrayRef {
            let mut offsets = Vec::with_capacity(count + 1);
            let mut bytes = Vec::new();
            offsets.push(0_u32);
            for i in 0..count {
                let s = format!("{prefix}-{i:04}");
                bytes.extend_from_slice(s.as_bytes());
                offsets.push(u32::try_from(bytes.len()).expect("offsets fit u32"));
            }
            let retained = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
                flat: FlatDict {
                    offsets: vortex::buffer::Buffer::<u32>::from(offsets),
                    bytes,
                    is_sorted: false,
                    empty_code: None,
                    is_binary: false,
                },
                reservation: None,
            }));
            crate::storage::file_cache::varbin_array_from_retained_flat_dict(
                retained,
                vortex::dtype::DType::Utf8(vortex::dtype::Nullability::NonNullable),
            )
        };
        let dict_a = make_immutable_sorted_dict("alpha", 128);
        let dict_b = make_immutable_sorted_dict("beta", 128);

        // -----------------------------------------------------------------
        // Part 1 & 3: Q25 sorted-dict cutoff across multiple segments with
        // `retire_span()` between every segment AND a warm repeat execution.
        // -----------------------------------------------------------------
        let q25_sort = LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("search_phrase", 1)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        )])
        .expect("q25 lex");
        let skip = 3_usize;
        let fetch = 7_usize;
        let q25_exec = VortexTopKScanExec::try_new(
            q25_sort,
            skip,
            fetch,
            fsc.clone(),
            vs.clone(),
            Arc::clone(&schema),
            None,
        )
        .expect("q25 try_new");

        let make_str_seg = |dict: &VortexArrayRef, base_code: u32, with_nulls: bool| {
            let len = 1024_usize;
            let codes = vortex::array::arrays::PrimitiveArray::from_iter(
                (0..len).map(|i| (base_code + u32::try_from((i * 19) % 128).expect("u32")) % 128),
            );
            let validity = if with_nulls {
                Mask::from_iter((0..len).map(|i| i % 37 != 0))
            } else {
                Mask::new_true(len)
            };
            DecodedSegment {
                len,
                columns: vec![VortexColumn::Dict {
                    codes: DictCodes::Primitive(codes),
                    codes_validity: validity,
                    values: dict.clone(),
                    compacted: None,
                    offset: 0,
                    len,
                }],
            }
        };

        let seg_a0 = make_str_seg(&dict_a, 0, true);
        let seg_a1 = make_str_seg(&dict_a, 11, false);
        let seg_b0 = make_str_seg(&dict_b, 5, true);
        let seg_b1 = make_str_seg(&dict_b, 23, false);
        let row_ids: Vec<u64> = (0..1024_u64).collect();

        // Compute exact reference Top-(skip+fetch) over all 4 segments.
        let mut expected_rows: Vec<(Option<String>, u32, u64)> = Vec::new();
        for (file_idx, (dict_prefix, base_code, with_nulls)) in [
            ("alpha", 0_u32, true),
            ("alpha", 11_u32, false),
            ("beta", 5_u32, true),
            ("beta", 23_u32, false),
        ]
        .into_iter()
        .enumerate()
        {
            for r in 0..1024_usize {
                let val = if with_nulls && r % 37 == 0 {
                    None
                } else {
                    let code = (base_code + u32::try_from((r * 19) % 128).expect("u32")) % 128;
                    Some(format!("{dict_prefix}-{code:04}"))
                };
                expected_rows.push((val, u32::try_from(file_idx).expect("u32"), r as u64));
            }
        }
        expected_rows.sort_by(|a, b| match (&a.0, &b.0) {
            (Some(x), Some(y)) => x.cmp(y).then_with(|| (a.1, a.2).cmp(&(b.1, b.2))),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => (a.1, a.2).cmp(&(b.1, b.2)),
        });
        let expected_window: Vec<Option<String>> = expected_rows
            .into_iter()
            .skip(skip)
            .take(fetch)
            .map(|(v, _, _)| v)
            .collect();

        let proofs_before_cold = global_sortedness_proof_runs();
        {
            let mut tracked = FusedReservation::new("q25_cold", &pool);
            let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(skip + fetch + 1);
            let mut heap_bytes = 0_usize;
            let shared_dicts = Arc::new(SharedProbeDictCache::new(
                &pool,
                Some(Arc::clone(&onpair_cache)),
                None,
            ));
            let mut resolver = SpanProbeDictResolver::new(shared_dicts, &pool, "q25_cold");
            let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
            let mut vctx = q25_exec
                .spec
                .phase1_source
                .vortex_session()
                .create_execution_ctx();

            for (file_idx, seg) in [&seg_a0, &seg_a1, &seg_b0, &seg_b1].into_iter().enumerate() {
                ingest_general_segment(
                    seg,
                    Some(&row_ids),
                    u32::try_from(file_idx).expect("u32"),
                    &q25_exec.spec,
                    &mut heap,
                    &mut heap_bytes,
                    0,
                    &mut tracked,
                    &mut scratch,
                    None,
                    &mut resolver,
                    &mut vctx,
                    None,
                )
                .expect("q25 cold segment ingest");
                // Retire span after EVERY segment to prove sortedness cache
                // survives span retirement.
                resolver.retire_span();
            }

            assert_eq!(
                resolver.sortedness_proof_runs(),
                2,
                "sortedness proof must run ONCE per unique immutable dictionary across 4 segments"
            );
            assert_eq!(
                global_sortedness_proof_runs() - proofs_before_cold,
                2,
                "global sortedness proof runs must equal unique_immutable_dicts (2)"
            );
            assert_eq!(
                resolver.verdict_entries(),
                0,
                "sorted-dict cutoff must perform 0 verdict_table_allocations"
            );
            assert_eq!(
                resolver.rejected_row_byte_reads(),
                0,
                "sorted-dict cutoff must perform 0 rejected_row_byte_reads"
            );
            assert!(
                resolver.sorted_cutoff_rejections() > 3500,
                "sorted-dict cutoff must reject losing rows in O(1), got {}",
                resolver.sorted_cutoff_rejections()
            );

            // Verify exact tie/NULL/OFFSET parity.
            let mut winners: Vec<HeapEntry> = heap.into_vec();
            winners.sort_by(HeapEntry::cmp_order);
            let got_window: Vec<Option<String>> = winners
                .into_iter()
                .skip(skip)
                .take(fetch)
                .map(|e| match &e.keys[0] {
                    SortVal::Bytes(b) => Some(String::from_utf8(b.clone()).expect("utf8")),
                    SortVal::Null => None,
                    other => panic!("unexpected primary key {other:?}"),
                })
                .collect();
            assert_eq!(
                got_window, expected_window,
                "Q25 sorted-dict cutoff must match exact tie/NULL/OFFSET order"
            );
        }
        assert_eq!(pool.reserved(), 0, "Q25 cold run must settle pool to 0");

        // Warm repeat execution: brand-new SharedProbeDictCache + resolver on
        // the same immutable dictionaries MUST execute +0 sortedness proofs!
        let proofs_before_warm = global_sortedness_proof_runs();
        {
            let mut tracked = FusedReservation::new("q25_warm", &pool);
            let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(skip + fetch + 1);
            let mut heap_bytes = 0_usize;
            let shared_dicts = Arc::new(SharedProbeDictCache::new(
                &pool,
                Some(Arc::clone(&onpair_cache)),
                None,
            ));
            let mut resolver = SpanProbeDictResolver::new(shared_dicts, &pool, "q25_warm");
            let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
            let mut vctx = q25_exec
                .spec
                .phase1_source
                .vortex_session()
                .create_execution_ctx();

            for (file_idx, seg) in [&seg_a0, &seg_a1, &seg_b0, &seg_b1].into_iter().enumerate() {
                ingest_general_segment(
                    seg,
                    Some(&row_ids),
                    u32::try_from(file_idx).expect("u32"),
                    &q25_exec.spec,
                    &mut heap,
                    &mut heap_bytes,
                    0,
                    &mut tracked,
                    &mut scratch,
                    None,
                    &mut resolver,
                    &mut vctx,
                    None,
                )
                .expect("q25 warm segment ingest");
                resolver.retire_span();
            }

            assert_eq!(
                resolver.sortedness_proof_runs(),
                0,
                "warm repeat execution must execute 0 additional sortedness proofs"
            );
            assert_eq!(
                global_sortedness_proof_runs() - proofs_before_warm,
                0,
                "warm repeat global sortedness proof delta must be 0"
            );
            assert_eq!(resolver.verdict_entries(), 0);
            assert_eq!(resolver.rejected_row_byte_reads(), 0);
            assert!(resolver.sorted_cutoff_rejections() > 3500);
        }
        assert_eq!(pool.reserved(), 0, "Q25 warm run must settle pool to 0");

        // Tight-pool OOM on Q25 sorted-dict path must fail with
        // ResourcesExhausted and settle the pool to 0.
        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
        {
            let mut tracked = FusedReservation::new("q25_tight_oom", &tight);
            let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(skip + fetch + 1);
            let mut heap_bytes = 0_usize;
            let shared_dicts = Arc::new(SharedProbeDictCache::new(&tight, None, None));
            let mut resolver = SpanProbeDictResolver::new(shared_dicts, &tight, "q25_tight_oom");
            let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
            let mut vctx = q25_exec
                .spec
                .phase1_source
                .vortex_session()
                .create_execution_ctx();
            let err = ingest_general_segment(
                &seg_a0,
                Some(&row_ids),
                0,
                &q25_exec.spec,
                &mut heap,
                &mut heap_bytes,
                0,
                &mut tracked,
                &mut scratch,
                None,
                &mut resolver,
                &mut vctx,
                None,
            )
            .expect_err("tight 64B pool must reject Q25 dict Top-K");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
        }
        assert_eq!(tight.reserved(), 0, "Q25 tight-pool OOM must settle to 0");

        // -----------------------------------------------------------------
        // Part 2: Q26 shape (`ORDER BY event_time, search_phrase`):
        // - When numeric primary key eliminates all rows of a segment on a full
        //   heap: `secondary_sortedness_proof_runs == 0`,
        //   `sortedness_proof_runs == 0`, `string_cache_registrations == 0`.
        // - Even when primary-key ties touch the secondary string dictionary:
        //   `secondary_sortedness_proof_runs == 0` and
        //   `sortedness_proof_runs == 0`, with exact tie/NULL/OFFSET parity.
        // -----------------------------------------------------------------
        let q26_sort = LexOrdering::new(vec![
            PhysicalSortExpr::new(
                Arc::new(Column::new("event_time", 0)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
            PhysicalSortExpr::new(
                Arc::new(Column::new("search_phrase", 1)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
        ])
        .expect("q26 lex");
        let q26_exec =
            VortexTopKScanExec::try_new(q26_sort, 2, 5, fsc, vs, Arc::clone(&schema), None)
                .expect("q26 try_new");

        // Brand-new immutable secondary string dictionary never seen before.
        let dict_q26_unused = vortex::array::arrays::VarBinArray::from_iter(
            (0..256).map(|i| Some(format!("q26-unused-{i:04}"))),
            vortex::dtype::DType::Utf8(vortex::dtype::Nullability::NonNullable),
        )
        .into_array();
        let dict_q26_ties = vortex::array::arrays::VarBinArray::from_iter(
            (0..64).map(|i| Some(format!("q26-tie-{i:04}"))),
            vortex::dtype::DType::Utf8(vortex::dtype::Nullability::NonNullable),
        )
        .into_array();

        let proofs_before_q26 = global_sortedness_proof_runs();
        {
            let mut tracked = FusedReservation::new("q26_primary_elim", &pool);
            let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(8);
            let mut heap_bytes = 0_usize;
            let shared_dicts = Arc::new(SharedProbeDictCache::new(
                &pool,
                Some(Arc::clone(&onpair_cache)),
                None,
            ));
            let mut resolver = SpanProbeDictResolver::new(shared_dicts, &pool, "q26_primary_elim");
            let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Int64);
            let mut vctx = q26_exec
                .spec
                .phase1_source
                .vortex_session()
                .create_execution_ctx();

            // Pre-fill heap with 7 tight numeric primary keys (event_time = 1..=7)
            // using a plain non-dict ArrowFallback secondary column so the
            // resolver has 0 string_cache_registrations before the eliminated segment.
            let seed_seg = DecodedSegment {
                len: 7,
                columns: vec![
                    VortexColumn::Primitive {
                        array: vortex::array::arrays::PrimitiveArray::from_iter(1_i64..=7_i64),
                        validity: Mask::new_true(7),
                        offset: 0,
                        len: 7,
                    },
                    VortexColumn::ArrowFallback {
                        array: Arc::new(StringArray::from(vec![
                            "s1", "s2", "s3", "s4", "s5", "s6", "s7",
                        ])),
                        offset: 0,
                        len: 7,
                    },
                ],
            };
            ingest_general_segment(
                &seed_seg,
                Some(&row_ids[..7]),
                0,
                &q26_exec.spec,
                &mut heap,
                &mut heap_bytes,
                0,
                &mut tracked,
                &mut scratch,
                None,
                &mut resolver,
                &mut vctx,
                None,
            )
            .expect("q26 seed ingest");

            // Segment whose numeric primary keys are ALL > 7: every row must be
            // eliminated by EventTime without ever touching dict_q26_unused!
            let eliminated_seg = DecodedSegment {
                len: 1024,
                columns: vec![
                    VortexColumn::Primitive {
                        array: vortex::array::arrays::PrimitiveArray::from_iter(100_i64..1124_i64),
                        validity: Mask::new_true(1024),
                        offset: 0,
                        len: 1024,
                    },
                    VortexColumn::Dict {
                        codes: DictCodes::Primitive(
                            vortex::array::arrays::PrimitiveArray::from_iter(
                                (0..1024_u32).map(|i| i % 256),
                            ),
                        ),
                        codes_validity: Mask::new_true(1024),
                        values: dict_q26_unused,
                        compacted: None,
                        offset: 0,
                        len: 1024,
                    },
                ],
            };
            ingest_general_segment(
                &eliminated_seg,
                Some(&row_ids),
                1,
                &q26_exec.spec,
                &mut heap,
                &mut heap_bytes,
                0,
                &mut tracked,
                &mut scratch,
                None,
                &mut resolver,
                &mut vctx,
                None,
            )
            .expect("q26 eliminated segment ingest");
            resolver.retire_span();

            assert_eq!(
                resolver.string_cache_registrations(),
                0,
                "Q26 segment eliminated by numeric primary key must perform 0 string_cache_registrations"
            );
            assert_eq!(
                resolver.secondary_sortedness_proof_runs(),
                0,
                "Q26 must perform 0 secondary_sortedness_proof_runs"
            );
            assert_eq!(
                resolver.sortedness_proof_runs(),
                0,
                "Q26 must perform 0 sortedness_proof_runs"
            );

            // Now ingest a segment with primary-key ties (event_time = 7) that
            // MUST resolve secondary string dictionary entries to break ties,
            // yet STILL perform 0 sortedness proofs on the secondary dictionary!
            let tie_seg = DecodedSegment {
                len: 64,
                columns: vec![
                    VortexColumn::Primitive {
                        array: vortex::array::arrays::PrimitiveArray::from_iter(
                            std::iter::repeat_n(7_i64, 64),
                        ),
                        validity: Mask::new_true(64),
                        offset: 0,
                        len: 64,
                    },
                    VortexColumn::Dict {
                        codes: DictCodes::Primitive(
                            vortex::array::arrays::PrimitiveArray::from_iter((0..64_u32).rev()),
                        ),
                        codes_validity: Mask::from_iter((0..64).map(|i| i % 16 != 0)),
                        values: dict_q26_ties,
                        compacted: None,
                        offset: 0,
                        len: 64,
                    },
                ],
            };
            ingest_general_segment(
                &tie_seg,
                Some(&row_ids[..64]),
                2,
                &q26_exec.spec,
                &mut heap,
                &mut heap_bytes,
                0,
                &mut tracked,
                &mut scratch,
                None,
                &mut resolver,
                &mut vctx,
                None,
            )
            .expect("q26 tie segment ingest");
            resolver.retire_span();

            assert_eq!(
                resolver.secondary_sortedness_proof_runs(),
                0,
                "Q26 secondary tie-break must perform 0 secondary_sortedness_proof_runs"
            );
            assert_eq!(
                resolver.sortedness_proof_runs(),
                0,
                "Q26 secondary tie-break must perform 0 sortedness_proof_runs"
            );
            assert_eq!(
                global_sortedness_proof_runs() - proofs_before_q26,
                0,
                "Q26 must add 0 global sortedness proof runs even on secondary string ties"
            );

            // Verify exact tie-break result: event_time 7 ties with "s7", and
            // "q26-tie-0000" < "s7", so it must replace (7, "s7") in the Top-7.
            let mut winners: Vec<HeapEntry> = heap.into_vec();
            winners.sort_by(HeapEntry::cmp_order);
            let got_tail: Vec<(i64, String)> = winners
                .into_iter()
                .skip(2)
                .take(5)
                .map(|e| {
                    let t = match e.keys[0] {
                        SortVal::I64(v) => v,
                        ref other => panic!("expected i64, got {other:?}"),
                    };
                    let s = match &e.keys[1] {
                        SortVal::Bytes(b) => String::from_utf8(b.clone()).expect("utf8"),
                        other => panic!("expected bytes, got {other:?}"),
                    };
                    (t, s)
                })
                .collect();
            assert_eq!(
                got_tail,
                vec![
                    (3, "s3".to_owned()),
                    (4, "s4".to_owned()),
                    (5, "s5".to_owned()),
                    (6, "s6".to_owned()),
                    (7, "q26-tie-0000".to_owned()),
                ],
                "Q26 secondary string tie-break must produce exact ordered OFFSET+LIMIT window"
            );
        }
        assert_eq!(pool.reserved(), 0, "Q26 test must settle pool to 0");

        // -----------------------------------------------------------------
        // Part 4: Concurrent 2-thread cold single-flight sortedness proof:
        // two workers racing on a brand-new immutable dictionary must execute
        // the sortedness proof EXACTLY ONCE (not twice).
        // -----------------------------------------------------------------
        let dict_race = make_immutable_sorted_dict("race", 4096);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let proofs_before_race = global_sortedness_proof_runs();
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let d = dict_race.clone();
                let b = Arc::clone(&barrier);
                let p = Arc::clone(&pool);
                let c = Arc::clone(&onpair_cache);
                std::thread::spawn(move || {
                    let shared = Arc::new(SharedProbeDictCache::new(&p, Some(c), None));
                    let mut resolver = SpanProbeDictResolver::new(shared, &p, "race_worker");
                    let session = vortex::session::VortexSession::empty();
                    let mut vctx = session.create_execution_ctx();
                    let entry = resolver
                        .get_str_dict_shared(&d, &mut vctx)
                        .expect("decode race dict");
                    b.wait();
                    let sorted = resolver.is_primary_dict_non_null_byte_sorted(&entry);
                    resolver.retire_span();
                    sorted
                })
            })
            .collect();
        for h in handles {
            assert!(
                h.join().expect("race worker thread"),
                "sorted race dictionary must prove sorted"
            );
        }
        assert_eq!(
            global_sortedness_proof_runs() - proofs_before_race,
            1,
            "two concurrent cold workers racing on one immutable dictionary must execute exactly 1 sortedness proof"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "concurrent cold proof must settle pool to 0"
        );

        // -----------------------------------------------------------------
        // Part 5: Hash-collision open-addressed linear probing (A -> B -> A):
        // two distinct immutable keys hashing to the same slot must NOT evict
        // each other, preserving both in-flight single-flight cells and warm
        // reuse across concurrent access.
        // -----------------------------------------------------------------
        let collision_cache = Arc::new(ImmutableDictSortednessCache::new());
        let mut digest_a = [0_u8; 32];
        digest_a[0] = 1;
        let target_slot = SortednessLookupKey::CacheDigest(digest_a).slot_index();
        let mut digest_b = [0_u8; 32];
        let mut nonce = 1_u64;
        loop {
            digest_b[..8].copy_from_slice(&nonce.to_le_bytes());
            if digest_b != digest_a
                && SortednessLookupKey::CacheDigest(digest_b).slot_index() == target_slot
            {
                break;
            }
            nonce += 1;
        }
        let owner_a = SortednessOwnerHandle::CacheDigest(digest_a);
        let owner_b = SortednessOwnerHandle::CacheDigest(digest_b);

        // Claim A (in-flight: cell_a.get().is_none()), then insert colliding B
        // and complete B; A's in-flight cell must still be returned for A.
        let cell_a_inflight = collision_cache.get_or_create_cell(&owner_a);
        assert!(cell_a_inflight.get().is_none());
        let cell_b = collision_cache.get_or_create_cell(&owner_b);
        assert!(!Arc::ptr_eq(&cell_a_inflight, &cell_b));
        assert!(!*cell_b.get_or_init(|| false));

        // Concurrent lookup of A while B is resident in the same probe cluster
        // must hit the exact same in-flight cell_a and complete it once.
        let barrier_col = Arc::new(std::sync::Barrier::new(2));
        let col_runs = Arc::new(AtomicUsize::new(0));
        let col_threads: Vec<_> = (0..2)
            .map(|_| {
                let cache = Arc::clone(&collision_cache);
                let b = Arc::clone(&barrier_col);
                let runs = Arc::clone(&col_runs);
                std::thread::spawn(move || {
                    let oa = SortednessOwnerHandle::CacheDigest(digest_a);
                    b.wait();
                    let cell = cache.get_or_create_cell(&oa);
                    *cell.get_or_init(|| {
                        runs.fetch_add(1, AtomicOrdering::Relaxed);
                        true
                    })
                })
            })
            .collect();
        for t in col_threads {
            assert!(t.join().expect("collision thread"));
        }
        assert_eq!(
            col_runs.load(AtomicOrdering::Relaxed),
            1,
            "colliding A -> B -> A concurrent lookup must execute A's proof exactly once"
        );
        // Warm A -> B -> A re-lookups return the exact same completed cells.
        assert!(Arc::ptr_eq(
            &cell_a_inflight,
            &collision_cache.get_or_create_cell(&owner_a)
        ));
        assert!(Arc::ptr_eq(
            &cell_b,
            &collision_cache.get_or_create_cell(&owner_b)
        ));
    }

    /// Proves that on primary-key ties in `ingest_general_segment`, secondary
    /// string columns are compared by borrowing BEFORE allocating owned
    /// candidate keys: huge losing tie strings never trigger candidate
    /// allocation or exceed a tight `GreedyMemoryPool`.
    #[tokio::test]
    async fn primary_tie_borrows_secondary_string_without_allocating_losing_candidates() {
        use crate::oracle::fused::test_support::PeakTrackingPool;

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, false),
            Field::new("payload", DataType::Int64, false),
        ]));
        let huge_loser = "z".repeat(32 * 1024);
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![42, 42, 42, 42, 42])),
                Arc::new(StringArray::from(vec![
                    "aa",
                    "ab",
                    huge_loser.as_str(),
                    huge_loser.as_str(),
                    "aa",
                ])),
                Arc::new(Int64Array::from(vec![1, 2, 3, 4, 5])),
            ],
        )
        .expect("batch");

        let (ctx, fsc, vs, _) = setup_vortex_scan_fixture(std::slice::from_ref(&batch), None).await;
        let sort_exprs = LexOrdering::new(vec![
            PhysicalSortExpr::new(
                Arc::new(Column::new("event_time", 0)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
            PhysicalSortExpr::new(
                Arc::new(Column::new("search_phrase", 1)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
        ])
        .expect("lex");
        let exec =
            VortexTopKScanExec::try_new(sort_exprs, 0, 2, fsc, vs, Arc::clone(&schema), None)
                .expect("try_new");

        // Tight pool: enough for `primary_tile_scratch` + 2 small winners ("aa", "aa")
        // + heap backing, strictly smaller than adding one 32 KiB `huge_loser` candidate!
        let mut primary_tile_scratch = TopKPrimaryScratch::for_data_type(&DataType::Int64);
        let pool_limit = primary_tile_scratch.allocated_bytes() + 4 * 1024;
        let peak_pool = Arc::new(PeakTrackingPool::new(Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(pool_limit),
        )));
        let tight_pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
            Arc::clone(&peak_pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>;
        let mut tracked = FusedReservation::new("tie_test", &tight_pool);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(3);
        let mut heap_bytes = 0usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(&tight_pool, None, None));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, &tight_pool, "tie_test_dict");
        let mut vctx = exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();

        let seg_init = DecodedSegment {
            len: 2,
            columns: vec![
                VortexColumn::ArrowFallback {
                    array: Arc::clone(batch.column(0)),
                    offset: 0,
                    len: 2,
                },
                VortexColumn::ArrowFallback {
                    array: Arc::clone(batch.column(1)),
                    offset: 0,
                    len: 2,
                },
            ],
        };
        ingest_general_segment(
            &seg_init,
            Some(&[0, 1]),
            0,
            &exec.spec,
            &mut heap,
            &mut heap_bytes,
            0,
            &mut tracked,
            &mut primary_tile_scratch,
            None,
            &mut resolver,
            &mut vctx,
            None,
        )
        .expect("initial K=2 rows");

        // Snapshot reservation grows and peak BEFORE processing the 32 KiB losing tie rows.
        let grows_after_winners = peak_pool.grow_calls();
        let peak_after_winners = peak_pool.peak_reserved();

        let seg_losers = DecodedSegment {
            len: 2,
            columns: vec![
                VortexColumn::ArrowFallback {
                    array: Arc::clone(batch.column(0)),
                    offset: 2,
                    len: 2,
                },
                VortexColumn::ArrowFallback {
                    array: Arc::clone(batch.column(1)),
                    offset: 2,
                    len: 2,
                },
            ],
        };
        ingest_general_segment(
            &seg_losers,
            Some(&[2, 3]),
            0,
            &exec.spec,
            &mut heap,
            &mut heap_bytes,
            0,
            &mut tracked,
            &mut primary_tile_scratch,
            None,
            &mut resolver,
            &mut vctx,
            None,
        )
        .expect(
            "losing 32 KiB primary-tie strings must be rejected by borrowing without allocation",
        );

        assert_eq!(
            peak_pool.grow_calls(),
            grows_after_winners,
            "losing primary-tie rows must trigger ZERO reservation grows or candidate allocations"
        );
        assert_eq!(
            peak_pool.peak_reserved(),
            peak_after_winners,
            "peak transient reservation must not increase during losing primary-tie rows"
        );

        let seg_final_winner = DecodedSegment {
            len: 1,
            columns: vec![
                VortexColumn::ArrowFallback {
                    array: Arc::clone(batch.column(0)),
                    offset: 4,
                    len: 1,
                },
                VortexColumn::ArrowFallback {
                    array: Arc::clone(batch.column(1)),
                    offset: 4,
                    len: 1,
                },
            ],
        };
        ingest_general_segment(
            &seg_final_winner,
            Some(&[4]),
            0,
            &exec.spec,
            &mut heap,
            &mut heap_bytes,
            0,
            &mut tracked,
            &mut primary_tile_scratch,
            None,
            &mut resolver,
            &mut vctx,
            None,
        )
        .expect("final winning primary-tie row");

        assert!(
            heap_bytes <= 256,
            "losing 32 KiB primary-tie strings must never be allocated into heap (heap_bytes={heap_bytes})"
        );
        resolver.retire_span();
        let mut winners: Vec<u64> = heap.into_iter().map(|e| e.row_idx).collect();
        winners.sort_unstable();
        assert_eq!(
            winners,
            vec![0, 4],
            "two winning ('42', 'aa') rows must beat ('42', 'ab') and huge losing ties"
        );
        drop(ctx);
    }

    /// Class B + Class C proof for wide Q23-style `SELECT * ORDER BY event_time LIMIT 3`:
    /// proves `PreparedPrimitive<i64>` tiles are consumed on compressed `EventTime`,
    /// `topk_payload_rows_gathered <= 3`, and output is identical across `W = 1, 2, 4`.
    #[tokio::test]
    async fn q23_wide_prepared_event_time_tiles_and_bounded_payload_gather() {
        /// Complete 5-column Q23 payload tuple `(event_time, url, p1, p2, p3)`.
        type Q23Row = (i64, String, i64, i64, i64);
        let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("url", DataType::Utf8, false),
            Field::new("p1", DataType::Int64, false),
            Field::new("p2", DataType::Int64, false),
            Field::new("p3", DataType::Int64, false),
        ]));
        let n_per_part = 1024_usize;
        let n_parts = 4_usize;
        let total_n = n_per_part * n_parts;
        let total_n_i64 = i64::try_from(total_n).expect("total_n fits in i64");
        let mut part_batches: Vec<RecordBatch> = Vec::with_capacity(n_parts);
        let mut expected_google_rows: Vec<Q23Row> = Vec::new();
        for part_idx in 0..n_parts {
            let start = i64::try_from(part_idx * n_per_part).expect("start fits");
            let end = start + i64::try_from(n_per_part).expect("len fits");
            let event_times: Vec<i64> = (start..end)
                .map(|i| 1_700_000_000_i64 + ((i * 7919) % 50_000))
                .collect();
            let urls: Vec<String> = (start..end)
                .map(|i| {
                    if i % 2 == 0 {
                        format!("https://google.com/q/{i}")
                    } else {
                        format!("https://example.com/q/{i}")
                    }
                })
                .collect();
            let p1: Vec<i64> = (start..end).collect();
            let p2: Vec<i64> = (start..end).map(|i| i * 2).collect();
            let p3: Vec<i64> = (start..end).map(|i| i * 3).collect();
            for offset in 0..n_per_part {
                if (start + i64::try_from(offset).expect("offset fits")) % 2 == 0 {
                    expected_google_rows.push((
                        event_times[offset],
                        urls[offset].clone(),
                        p1[offset],
                        p2[offset],
                        p3[offset],
                    ));
                }
            }
            part_batches.push(
                RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![
                        Arc::new(Int64Array::from(event_times)),
                        Arc::new(StringArray::from(urls)),
                        Arc::new(Int64Array::from(p1)),
                        Arc::new(Int64Array::from(p2)),
                        Arc::new(Int64Array::from(p3)),
                    ],
                )
                .expect("batch"),
            );
        }
        expected_google_rows.sort_by_key(|r| r.0);
        expected_google_rows.truncate(3);

        // 4 separate Vortex files so W = 1, 2, 4 genuinely spawns multiple workers.
        let (ctx, fsc, vs, _) = setup_vortex_scan_fixture(&part_batches, None).await;
        let sql = "SELECT * FROM t WHERE url LIKE '%google%' ORDER BY event_time ASC LIMIT 3";

        // Class B + C: verify identical COMPLETE payload rows and bounded gather across W = 1, 2, 4.
        let mut baseline_rows: Option<Vec<Q23Row>> = None;
        for width in [1_usize, 2, 4] {
            let state = ctx.state();
            let width_cfg = state.config().clone().with_target_partitions(width);
            let width_task_ctx = Arc::new(datafusion::execution::TaskContext::new(
                None,
                ctx.session_id(),
                width_cfg,
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                ctx.runtime_env(),
            ));
            let plan = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = super::super::planner::fuse_vortex_plans(plan);
            if width == 1 {
                let topk =
                    find_top_k_exec(&fused).expect("wide Q23 must fuse into VortexTopKScanExec");
                // Assert exact Phase 1 physical projected columns (only sort key +
                // synthetic row_index) and pushed predicate column (`url`), with
                // ZERO deferred payload columns (`p1`, `p2`, `p3`) in Phase 1.
                let pred_cols: Vec<String> = topk
                    .spec
                    .phase1_source
                    .predicate()
                    .map(|p| {
                        let mut cols: Vec<String> =
                            datafusion::physical_expr::utils::collect_columns(p)
                                .into_iter()
                                .map(|c| c.name().to_owned())
                                .collect();
                        cols.sort();
                        cols.dedup();
                        cols
                    })
                    .unwrap_or_default();
                assert_eq!(
                    pred_cols,
                    vec!["url".to_owned()],
                    "Q23 Phase 1 predicate must read only `url`"
                );
                let store = width_task_ctx
                    .runtime_env()
                    .object_store(&topk.spec.phase1_config.object_store_url)
                    .expect("store");
                let first_file = topk.spec.phase1_config.file_groups[0].files()[0].clone();
                let mut p1_stream = topk
                    .spec
                    .phase1_source
                    .open_scan_batches(store, &topk.spec.phase1_config, 0, first_file)
                    .expect("open phase1")
                    .await
                    .expect("phase1 stream");
                let first_batch = p1_stream
                    .next()
                    .await
                    .expect("phase1 batch")
                    .expect("phase1 batch ok");
                let phase1_fields: Vec<String> = match first_batch {
                    vortex_datafusion::VortexScanBatch::Vortex(arr) => arr
                        .dtype()
                        .as_struct_fields_opt()
                        .expect("struct dtype")
                        .names()
                        .iter()
                        .map(std::string::ToString::to_string)
                        .collect(),
                    vortex_datafusion::VortexScanBatch::Arrow(rb) => rb
                        .schema()
                        .fields()
                        .iter()
                        .map(|f| f.name().clone())
                        .collect(),
                };
                assert_eq!(
                    phase1_fields,
                    vec!["event_time".to_owned(), ROW_INDEX_COL_NAME.to_owned()],
                    "Q23 Phase 1 physical projection must contain ONLY sort key + row_index (zero deferred payload columns)"
                );
            }
            let batches = collect(Arc::clone(&fused), width_task_ctx)
                .await
                .expect("collect");
            let combined = concat_batches(&schema, &batches).expect("concat");

            let et = combined
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("event_time");
            let url_col = combined
                .column(1)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("url");
            let p1_col = combined
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("p1");
            let p2_col = combined
                .column(3)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("p2");
            let p3_col = combined
                .column(4)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("p3");
            let got_rows: Vec<Q23Row> = (0..combined.num_rows())
                .map(|r| {
                    (
                        et.value(r),
                        url_col.value(r).to_owned(),
                        p1_col.value(r),
                        p2_col.value(r),
                        p3_col.value(r),
                    )
                })
                .collect();
            assert_eq!(got_rows, expected_google_rows, "width={width}");
            if let Some(ref base) = baseline_rows {
                assert_eq!(
                    &got_rows, base,
                    "Q23 complete payload rows at W={width} must match W=1"
                );
            } else {
                baseline_rows = Some(got_rows);
            }

            let gathered: usize = fused.metrics().map_or(0, |ms| {
                ms.iter()
                    .filter(|m| m.value().name() == TOPK_PAYLOAD_ROWS_GATHERED_METRIC)
                    .map(|m| m.value().as_usize())
                    .sum()
            });
            assert!(
                gathered > 0 && gathered <= 3,
                "width={width}: Q23 late payload gather must report 0 < topk_payload_rows_gathered <= 3, got {gathered}"
            );
        }

        // Also prove prepared EventTime segment ingestion produces exact Top-3 winners.
        let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("event_time", 0)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        )])
        .expect("lex");
        let exec =
            VortexTopKScanExec::try_new(sort_exprs, 0, 3, fsc, vs, Arc::clone(&schema), None)
                .expect("try_new");
        let mut vctx = exec
            .spec
            .phase1_source
            .vortex_session()
            .create_execution_ctx();
        let prim_arr = vortex::array::arrays::PrimitiveArray::from_iter(
            (0..total_n_i64).map(|i| 1_700_000_000_i64 + ((i * 7919) % 50_000)),
        );
        let seg = DecodedSegment {
            len: total_n,
            columns: vec![VortexColumn::Primitive {
                array: prim_arr,
                validity: Mask::new_true(total_n),
                offset: 0,
                len: total_n,
            }],
        };
        let row_indices: Vec<u64> = (0..total_n as u64).collect();
        let pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(4 * 1024 * 1024),
        );
        let mut tracked = FusedReservation::new("q23_prepared_test", &pool);
        let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(4);
        let mut heap_bytes = 0usize;
        let shared_dicts = Arc::new(SharedProbeDictCache::new(&pool, None, None));
        let mut resolver = SpanProbeDictResolver::new(shared_dicts, &pool, "q23_prepared_dict");
        let mut primary_tile_scratch = TopKPrimaryScratch::for_data_type(&DataType::Int64);
        let prepared_counter = datafusion::physical_plan::metrics::Count::new();
        ingest_general_segment(
            &seg,
            Some(&row_indices),
            0,
            &exec.spec,
            &mut heap,
            &mut heap_bytes,
            0,
            &mut tracked,
            &mut primary_tile_scratch,
            Some(&prepared_counter),
            &mut resolver,
            &mut vctx,
            None,
        )
        .expect("prepared EventTime ingestion");
        resolver.retire_span();
        assert_eq!(
            resolver.string_cache_registrations(),
            0,
            "numeric primary-key Top-K must not register string dictionaries"
        );
        assert_eq!(
            resolver.verdict_entries(),
            0,
            "numeric primary-key Top-K must not register verdict tables"
        );
        assert_eq!(
            prepared_counter.value(),
            total_n.div_ceil(FL_CHUNK_SIZE),
            "4096-row Vortex EventTime segment must consume exactly 4 PreparedPrimitive<i64> tiles"
        );
        let mut got_keys: Vec<i64> = heap
            .into_iter()
            .map(|e| match e.keys[0] {
                SortVal::I64(v) => v,
                _ => panic!("expected I64 primary sort key"),
            })
            .collect();
        got_keys.sort_unstable();
        let mut expected_all_top3: Vec<i64> = (0..total_n_i64)
            .map(|i| 1_700_000_000_i64 + ((i * 7919) % 50_000))
            .collect();
        expected_all_top3.sort_unstable();
        expected_all_top3.truncate(3);
        assert_eq!(got_keys, expected_all_top3);
    }

    /// `(primary value, secondary key, (file, row))` of one reference row.
    type RefRow<'a> = (Option<&'a [u8]>, i64, (u32, u64));

    /// Reference `ORDER BY primary [opts], k ASC, (file, row)` comparison used to
    /// derive the exact expected Top-K without the code under test.
    fn reference_cmp(a: &RefRow<'_>, b: &RefRow<'_>, opts: SortOptions) -> Ordering {
        let primary = match (a.0, b.0) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) if opts.nulls_first => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) if opts.nulls_first => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(x), Some(y)) if opts.descending => y.cmp(x),
            (Some(x), Some(y)) => x.cmp(y),
        };
        primary.then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2))
    }

    /// Proves the per-dictionary threshold-versioned verdict cache keeps exact
    /// Top-K parity for string `ORDER BY ... LIMIT K` over shuffled and
    /// reverse-sorted (non-lexical) dictionary codes across several files, with
    /// NULL codes, NULL dictionary values, secondary-key ties, late better
    /// winners, every ASC/DESC x NULLS FIRST/LAST combination, rejects the vast
    /// majority of rows in O(1) without copying their bytes, falls back cleanly
    /// when the verdict table cannot be admitted, wraps its generation safely,
    /// and settles `MemoryPool::reserved()` to `0` on success and on OOM.
    #[tokio::test]
    async fn top_k_dict_string_threshold_verdict_cache_handles_unsorted_codes_and_ties() {
        use crate::oracle::fused::test_support::PeakTrackingPool;
        use datafusion::execution::memory_pool::GreedyMemoryPool;

        const DICT_LEN: usize = 2_000;
        const ROWS_PER_FILE: usize = 30_000;
        const FILES: u32 = 3;
        const K: usize = 10;

        /// Raw per-row inputs of one synthetic file segment.
        struct FileRows {
            /// Dictionary code of each row.
            codes: Vec<u32>,
            /// `false` where the row's code is SQL `NULL`.
            valid: Vec<bool>,
            /// Secondary sort key of each row.
            ks: Vec<i64>,
        }

        let schema = Arc::new(Schema::new(vec![
            Field::new("search_phrase", DataType::Utf8, true),
            Field::new("k", DataType::Int64, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["a"])),
                Arc::new(Int64Array::from(vec![0])),
            ],
        )
        .expect("batch");
        let (_ctx, fsc, vs, _) =
            setup_vortex_scan_fixture(std::slice::from_ref(&batch), None).await;

        // Per-file dictionaries: shuffled, reverse-lexical, differently shuffled.
        // Each ends with a NULL entry and an empty string.
        let base: Vec<String> = (0..DICT_LEN)
            .map(|j| format!("w{:05}", (j * 7919 + 17) % 100_003))
            .collect();
        let mut dicts: Vec<Vec<Option<String>>> = Vec::new();
        for f in 0..FILES {
            let mut vals: Vec<String> = base.clone();
            match f {
                0 => {}
                1 => vals.sort_by(|a, b| b.cmp(a)),
                _ => {
                    vals = (0..DICT_LEN)
                        .map(|j| base[(j * 31 + 7) % DICT_LEN].clone())
                        .collect();
                }
            }
            let mut d: Vec<Option<String>> = vals.into_iter().map(Some).collect();
            d.push(None);
            d.push(Some(String::new()));
            dicts.push(d);
        }
        let null_dict_code = DICT_LEN;

        // Row codes: pseudo-random, ~1% NULL code, ~1% NULL dictionary value,
        // and the lexical min/max of the last file injected at its very end.
        let mut files: Vec<FileRows> = Vec::new();
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        for f in 0..FILES {
            let dict = &dicts[f as usize];
            let (min_code, max_code) = {
                let nn = || {
                    dict.iter()
                        .enumerate()
                        .filter_map(|(i, v)| v.as_ref().map(|s| (i, s)))
                };
                (
                    nn().filter(|(_, s)| !s.is_empty())
                        .min_by_key(|(_, s)| (*s).clone())
                        .map(|(i, _)| i)
                        .expect("min"),
                    nn().max_by_key(|(_, s)| (*s).clone())
                        .map(|(i, _)| i)
                        .expect("max"),
                )
            };
            let mut rows = FileRows {
                codes: Vec::new(),
                valid: Vec::new(),
                ks: Vec::new(),
            };
            for i in 0..ROWS_PER_FILE {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let x = (state >> 33) as usize;
                let mut valid = !x.is_multiple_of(100);
                let mut code = if x.is_multiple_of(101) {
                    null_dict_code
                } else {
                    x % DICT_LEN
                };
                if f == FILES - 1 && i >= ROWS_PER_FILE - 4 {
                    valid = true;
                    code = if i % 2 == 0 { min_code } else { max_code };
                }
                rows.codes.push(u32::try_from(code).expect("code"));
                rows.valid.push(valid);
                rows.ks.push(i64::try_from(i % 7).expect("k"));
            }
            files.push(rows);
        }

        let value_of = |f: usize, i: usize| -> Option<&[u8]> {
            let rows = &files[f];
            if !rows.valid[i] {
                return None;
            }
            dicts[f][rows.codes[i] as usize]
                .as_deref()
                .map(str::as_bytes)
        };

        let build_segment = |f: usize| -> DecodedSegment {
            let rows = &files[f];
            let values =
                VarBinViewArray::from_iter_nullable_str(dicts[f].iter().map(Option::as_deref))
                    .into_array();
            DecodedSegment {
                len: ROWS_PER_FILE,
                columns: vec![
                    VortexColumn::Dict {
                        codes: DictCodes::Primitive(PrimitiveArray::from_iter(
                            rows.codes.iter().copied(),
                        )),
                        codes_validity: Mask::from_iter(rows.valid.iter().copied()),
                        values,
                        compacted: None,
                        offset: 0,
                        len: ROWS_PER_FILE,
                    },
                    VortexColumn::Primitive {
                        array: PrimitiveArray::from_iter(rows.ks.iter().copied()),
                        validity: Mask::new_true(ROWS_PER_FILE),
                        offset: 0,
                        len: ROWS_PER_FILE,
                    },
                ],
            }
        };

        let total_rows = ROWS_PER_FILE * FILES as usize;
        for descending in [false, true] {
            for nulls_first in [false, true] {
                let opts = SortOptions {
                    descending,
                    nulls_first,
                };
                let sort_exprs = LexOrdering::new(vec![
                    PhysicalSortExpr::new(Arc::new(Column::new("search_phrase", 0)), opts),
                    PhysicalSortExpr::new(
                        Arc::new(Column::new("k", 1)),
                        SortOptions {
                            descending: false,
                            nulls_first: false,
                        },
                    ),
                ])
                .expect("lex");
                let exec = VortexTopKScanExec::try_new(
                    sort_exprs,
                    0,
                    K,
                    fsc.clone(),
                    vs.clone(),
                    Arc::clone(&schema),
                    None,
                )
                .expect("try_new");

                let peak_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
                    64 * 1024 * 1024,
                ))));
                let pool: Arc<dyn MemoryPool> = Arc::clone(&peak_pool) as Arc<dyn MemoryPool>;
                let mut tracked = FusedReservation::new("dict_verdict_test", &pool);
                let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(K + 1);
                let mut heap_bytes = 0usize;
                let shared_dicts = Arc::new(SharedProbeDictCache::new(&pool, None, None));
                let mut resolver =
                    SpanProbeDictResolver::new(shared_dicts, &pool, "dict_verdict_test");
                let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
                let mut vctx = exec
                    .spec
                    .phase1_source
                    .vortex_session()
                    .create_execution_ctx();

                let mut rejections = 0usize;
                for f in 0..FILES {
                    let seg = build_segment(f as usize);
                    ingest_general_segment(
                        &seg,
                        None,
                        f,
                        &exec.spec,
                        &mut heap,
                        &mut heap_bytes,
                        0,
                        &mut tracked,
                        &mut scratch,
                        None,
                        &mut resolver,
                        &mut vctx,
                        None,
                    )
                    .expect("dict string ingestion");
                    resolver.retire_span();
                }
                rejections += resolver.verdict_cache_rejections();
                let mut got: Vec<(u32, u64)> =
                    heap.iter().map(|e| (e.file_idx, e.row_idx)).collect();
                got.sort_unstable();

                let mut all: Vec<RefRow<'_>> = Vec::with_capacity(total_rows);
                for (f, rows) in files.iter().enumerate() {
                    let file_idx = u32::try_from(f).expect("file index");
                    for (i, k) in rows.ks.iter().enumerate() {
                        all.push((value_of(f, i), *k, (file_idx, i as u64)));
                    }
                }
                all.sort_by(|a, b| reference_cmp(a, b, opts));
                let mut expected: Vec<(u32, u64)> = all.iter().take(K).map(|r| r.2).collect();
                expected.sort_unstable();
                assert_eq!(got, expected, "desc={descending} nulls_first={nulls_first}");

                assert!(
                    rejections >= total_rows * 8 / 10,
                    "desc={descending} nulls_first={nulls_first}: only {rejections}/{total_rows} rows hit O(1) cached rejection"
                );
                assert!(
                    heap_bytes <= K * 64,
                    "rejected codes must never be copied into the heap (heap_bytes={heap_bytes})"
                );

                drop(heap);
                drop(resolver);
                drop(tracked);
                assert_eq!(pool.reserved(), 0, "success must settle the pool");
            }
        }

        // Tight pool: heap admission fails cleanly and nothing stays reserved.
        let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("search_phrase", 0)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        )])
        .expect("lex");
        let exec = VortexTopKScanExec::try_new(
            sort_exprs,
            0,
            K,
            fsc.clone(),
            vs.clone(),
            Arc::clone(&schema),
            None,
        )
        .expect("try_new");
        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
        {
            let mut tracked = FusedReservation::new("dict_verdict_oom", &tight);
            let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::new();
            let mut heap_bytes = 0usize;
            let shared_dicts = Arc::new(SharedProbeDictCache::new(&tight, None, None));
            let mut resolver = SpanProbeDictResolver::new(shared_dicts, &tight, "dict_verdict_oom");
            let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
            let mut vctx = exec
                .spec
                .phase1_source
                .vortex_session()
                .create_execution_ctx();
            let seg = build_segment(0);
            let res = ingest_general_segment(
                &seg,
                None,
                0,
                &exec.spec,
                &mut heap,
                &mut heap_bytes,
                0,
                &mut tracked,
                &mut scratch,
                None,
                &mut resolver,
                &mut vctx,
                None,
            );
            assert!(
                matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
                "{res:?}"
            );
        }
        assert_eq!(tight.reserved(), 0, "OOM must settle the pool");

        // Malformed codes are execution errors, never SQL NULL.
        let oob_values = VarBinViewArray::from_iter_str(["a", "b"]).into_array();
        let oob_exec = VortexTopKScanExec::try_new(
            LexOrdering::new(vec![PhysicalSortExpr::new(
                Arc::new(Column::new("search_phrase", 0)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            )])
            .expect("lex"),
            0,
            K,
            fsc.clone(),
            vs.clone(),
            Arc::clone(&schema),
            None,
        )
        .expect("try_new");
        let oob_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024 * 1024));
        for (label, raw_codes, compacted) in [
            (
                "uncompacted id",
                vec![0_u32, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 7],
                None,
            ),
            (
                "raw code beyond remap",
                vec![0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 7],
                Some(vec![0_u32, 1]),
            ),
            (
                "remapped id beyond dictionary",
                vec![0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 2],
                Some(vec![0_u32, 1, 9]),
            ),
        ] {
            let n = raw_codes.len();
            let compacted =
                compacted.map(
                    |remap| crate::oracle::vortex_engine::dict_eval::CompactedDict {
                        remap: Arc::new(remap),
                        unique_values: oob_values.clone(),
                    },
                );
            let seg = DecodedSegment {
                len: n,
                columns: vec![VortexColumn::Dict {
                    codes: DictCodes::Primitive(PrimitiveArray::from_iter(raw_codes)),
                    codes_validity: Mask::new_true(n),
                    values: oob_values.clone(),
                    compacted,
                    offset: 0,
                    len: n,
                }],
            };
            let mut tracked = FusedReservation::new("dict_verdict_oob", &oob_pool);
            let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::new();
            let mut heap_bytes = 0usize;
            let shared_dicts = Arc::new(SharedProbeDictCache::new(&oob_pool, None, None));
            let mut resolver =
                SpanProbeDictResolver::new(shared_dicts, &oob_pool, "dict_verdict_oob");
            let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
            let mut vctx = oob_exec
                .spec
                .phase1_source
                .vortex_session()
                .create_execution_ctx();
            let res = ingest_general_segment(
                &seg,
                None,
                0,
                &oob_exec.spec,
                &mut heap,
                &mut heap_bytes,
                0,
                &mut tracked,
                &mut scratch,
                None,
                &mut resolver,
                &mut vctx,
                None,
            );
            assert!(
                matches!(&res, Err(DataFusionError::Execution(m)) if m.contains("out of range")),
                "{label}: {res:?}"
            );
        }
        assert_eq!(
            oob_pool.reserved(),
            0,
            "malformed-code errors must settle the pool"
        );

        // Verdict-table admission failure is a graceful scalar fallback.
        let mut cache = DictThresholdVerdictCache::new(&tight, "dict_verdict_fallback");
        let values = VarBinViewArray::from_iter_str(["a", "b"]).into_array();
        let small: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4));
        let mut starved = DictThresholdVerdictCache::new(&small, "dict_verdict_starved");
        assert!(starved.entry_index(&values).is_err());
        assert_eq!(small.reserved(), 0);

        // Generation wrap clears every table instead of aliasing stale verdicts.
        let idx = cache.entry_index(&values).expect("admit");
        cache.current_gen = u32::MAX;
        cache.reject(idx, 1);
        assert!(cache.is_rejected(idx, 1));
        cache.bound_changed();
        assert_eq!(cache.current_gen, 1);
        assert!(!cache.is_rejected(idx, 1));
        drop(cache);
        assert_eq!(tight.reserved(), 0);
    }

    /// Recursively finds the first [`VortexTopKScanExec`] inside `plan`.
    fn find_top_k_exec(plan: &Arc<dyn ExecutionPlan>) -> Option<&VortexTopKScanExec> {
        if let Some(e) = plan.downcast_ref::<VortexTopKScanExec>() {
            return Some(e);
        }
        plan.children().into_iter().find_map(find_top_k_exec)
    }

    /// Proves that `VortexTopKScanExec` fails cleanly under both Phase-1 and
    /// Phase-2 boundary OOM pools, and aborts/drains all workers under live
    /// in-flight cancellation with `ControlledObjectStore` (`Barrier` + park
    /// gate), settling `MemoryPool::reserved()` to `0` in every case.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn top_k_scan_live_boundary_oom_and_in_flight_cancellation_settle_to_zero() {
        use super::super::test_support::{ControlledObjectStore, PeakTrackingPool};
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("payload_a", DataType::Utf8, false),
            Field::new("payload_b", DataType::Utf8, false),
        ]));
        let big_payload = "x".repeat(4096);
        let mut part_batches = Vec::with_capacity(4);
        for part_idx in 0..4_i64 {
            // Interleave `event_time` across all 4 parts so top-K winners
            // span every part and exercise concurrent Phase 2 gather.
            let times: Vec<i64> = (0..32_i64).map(|r| r * 4 + part_idx).collect();
            let pa: Vec<&str> = vec![big_payload.as_str(); 32];
            let pb: Vec<&str> = vec![big_payload.as_str(); 32];
            part_batches.push(
                RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![
                        Arc::new(Int64Array::from(times)),
                        Arc::new(StringArray::from(pa)),
                        Arc::new(StringArray::from(pb)),
                    ],
                )
                .expect("batch"),
            );
        }

        let inner_store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        for (idx, batch) in part_batches.iter().enumerate() {
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = object_store::path::Path::from(format!("topk_ctrl/part-{idx}.vortex"));
            let mut writer =
                vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
                    .await
                    .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown");
        }

        // 1. Live boundary OOM:
        // - Phase 1 worker OOM: sort on 4 KiB `payload_a` with a pool large
        //   enough to admit global heap init (~1.4 KiB) and spawn workers, but
        //   too tight to hold 16 x 4 KiB string candidates in Phase 1 worker heaps.
        // - Phase 2 payload-gather OOM: sort on narrow `Int64` `event_time` with
        //   a pool that completes Phase 1 completely (narrow scan + heap) and
        //   fails specifically inside `VortexTopKScanExec[phase2_fetch]`.
        for (label, sql, target_partitions, pool_bytes, min_expected_peak, expected_consumer) in [
            (
                "phase1_worker_heap_growth",
                "SELECT event_time, payload_a, payload_b FROM t ORDER BY payload_a ASC LIMIT 16",
                1_usize,
                24 * 1024_usize,
                2 * 17 * size_of::<HeapEntry>() + 4096,
                "VortexTopKScanExec[phase1_worker]",
            ),
            (
                "phase2_payload_gather",
                "SELECT event_time, payload_a, payload_b FROM t ORDER BY event_time ASC LIMIT 16",
                2_usize,
                48 * 1024_usize,
                17 * size_of::<HeapEntry>() + 1,
                "VortexTopKScanExec[phase2_fetch]",
            ),
        ] {
            let peak_pool = Arc::new(PeakTrackingPool::new(Arc::new(
                datafusion::execution::memory_pool::GreedyMemoryPool::new(pool_bytes),
            )));
            let pool: Arc<dyn MemoryPool> = Arc::clone(&peak_pool) as Arc<dyn MemoryPool>;
            let runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build_arc()
                .expect("runtime");
            runtime.register_object_store(
                &url::Url::parse("memory://topk-oom/").expect("url"),
                Arc::clone(&inner_store),
            );
            let ctx = datafusion::prelude::SessionContext::new_with_config_rt(
                datafusion::prelude::SessionConfig::new().with_target_partitions(target_partitions),
                runtime,
            );
            let format = Arc::new(vortex_datafusion::VortexFormat::new(session.clone()));
            let opts = datafusion::datasource::listing::ListingOptions::new(format)
                .with_file_extension(".vortex");
            let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
                "memory://topk-oom/topk_ctrl/",
            )
            .expect("url");
            let table = Arc::new(
                datafusion::datasource::listing::ListingTable::try_new(
                    datafusion::datasource::listing::ListingTableConfig::new(table_url)
                        .with_listing_options(opts)
                        .with_schema(Arc::clone(&schema)),
                )
                .expect("table"),
            );
            ctx.register_table("t", table).expect("register");

            let plan = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = super::super::planner::fuse_vortex_plans(plan);
            assert!(
                find_top_k_exec(&fused).is_some(),
                "{label}: expected VortexTopKScanExec"
            );

            // For the Phase-2 boundary OOM case, swap in a Phase-2-only barrier
            // store across distinct winning files so concurrent Phase-2 gather
            // overlap (`peak_active >= 2`) is proven before OOM fires and
            // drains (`current_active == 0`).
            let p2_oom_controlled = (label == "phase2_payload_gather").then(|| {
                let controlled = Arc::new(ControlledObjectStore::with_overlap_barrier(
                    Arc::clone(&inner_store),
                    2,
                ));
                let signal = find_top_k_exec(&fused)
                    .expect("VortexTopKScanExec")
                    .phase2_started_signal();
                let wrapped = Arc::new(Phase2OnlyControlledStore::new(
                    Arc::clone(&inner_store),
                    Arc::clone(&controlled),
                    signal,
                    2,
                ));
                ctx.runtime_env().register_object_store(
                    &url::Url::parse("memory://topk-oom/").expect("url"),
                    wrapped as Arc<dyn object_store::ObjectStore>,
                );
                controlled
            });

            let res = collect(fused, ctx.task_ctx()).await;
            assert!(
                matches!(
                    res,
                    Err(DataFusionError::ResourcesExhausted(ref msg))
                        if msg.contains(expected_consumer)
                ),
                "{label}: expected ResourcesExhausted from {expected_consumer}, got {res:?}"
            );
            assert!(
                peak_pool.peak_reserved() >= min_expected_peak,
                "{label}: peak reservation ({}) must reach at least {min_expected_peak} (proving live worker heap growth / phase2 execution)",
                peak_pool.peak_reserved()
            );
            if let Some(controlled) = p2_oom_controlled {
                assert!(
                    controlled.peak_active() >= 2,
                    "{label}: concurrent Phase-2 gather must overlap >= 2 workers before OOM (peak={})",
                    controlled.peak_active()
                );
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
                while controlled.current_active() != 0 && tokio::time::Instant::now() < deadline {
                    tokio::task::yield_now().await;
                }
                assert_eq!(
                    controlled.current_active(),
                    0,
                    "{label}: all concurrent Phase-2 gather workers must drain after OOM"
                );
            }
            assert_eq!(
                pool.reserved(),
                0,
                "{label}: MemoryPool must settle to 0 after OOM failure"
            );
        }

        // 2. Live in-flight cancellation: 2 workers overlap at Barrier + park
        // inside ControlledObjectStore while holding live reservations, then
        // attempt CancellationToken fires and drains cleanly to 0.
        let park_ready = Arc::new(tokio::sync::Notify::new());
        let (_park_tx, park_rx) = tokio::sync::watch::channel(false);
        let controlled = Arc::new(
            ControlledObjectStore::with_overlap_barrier(Arc::clone(&inner_store), 2)
                .with_park_gate(2, Arc::clone(&park_ready), park_rx),
        );
        let cancel = CancellationToken::new();
        let mut grant = crate::oracle::bindings::OracleExecutionGrant::for_test(
            wyrd_spec::vala::api::QueryClass::Interactive,
        );
        grant.cancellation = cancel.clone();
        let pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
        );
        let bound_task_ctx = crate::oracle::bindings::bind_test_session(
            datafusion::prelude::SessionConfig::new().with_target_partitions(2),
            Arc::clone(&pool),
            grant,
        );
        // Register the raw store during planning so listing/metadata does not park,
        // then swap to `ControlledObjectStore` for execution.
        let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .build_arc()
            .expect("plan runtime");
        plan_runtime.register_object_store(
            &url::Url::parse("memory://topk-cancel/").expect("url"),
            Arc::clone(&inner_store),
        );
        let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(2),
            plan_runtime,
        );
        let format = Arc::new(vortex_datafusion::VortexFormat::new(session.clone()));
        let opts = datafusion::datasource::listing::ListingOptions::new(format)
            .with_file_extension(".vortex");
        let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
            "memory://topk-cancel/topk_ctrl/",
        )
        .expect("url");
        let table = Arc::new(
            datafusion::datasource::listing::ListingTable::try_new(
                datafusion::datasource::listing::ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        plan_ctx.register_table("t", table).expect("register");
        let plan = plan_ctx
            .sql("SELECT event_time, payload_a, payload_b FROM t ORDER BY event_time ASC LIMIT 8")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        assert!(
            find_top_k_exec(&fused).is_some(),
            "expected VortexTopKScanExec for live cancellation test"
        );

        bound_task_ctx.runtime_env().register_object_store(
            &url::Url::parse("memory://topk-cancel/").expect("url"),
            Arc::clone(&controlled) as Arc<dyn object_store::ObjectStore>,
        );

        let notified = park_ready.notified();
        let exec_handle = tokio::spawn(async move { collect(fused, bound_task_ctx).await });
        notified.await;

        assert!(
            controlled.peak_active() >= 2,
            "at least 2 Phase 1 workers must overlap concurrently at the barrier"
        );
        assert!(
            pool.reserved() > 0,
            "Phase 1 workers must hold live reservations before cancellation fires"
        );

        cancel.cancel();
        let res = exec_handle.await.expect("join exec handle");
        assert!(
            res.is_err(),
            "in-flight cancellation must abort VortexTopKScanExec"
        );
        // Allow any detached Vortex background I/O task a brief tick to finish
        // dropping its `ActiveWorkerGuard` after `JoinSet` cancellation drains.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
        while controlled.current_active() != 0 && tokio::time::Instant::now() < deadline {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            controlled.current_active(),
            0,
            "all Phase 1 worker I/O tasks must drain before returning"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "MemoryPool must settle to 0 after in-flight cancellation"
        );

        // 3. Live Phase-2 in-flight cancellation: Phase 1 completes normally,
        // then >=2 concurrent Phase-2 gather workers overlap at a Phase-2-only
        // Barrier + park gate while holding live `phase2_fetch` reservations,
        // then `CancellationToken` aborts and drains cleanly to 0.
        let p2_park_ready = Arc::new(tokio::sync::Notify::new());
        let (_p2_park_tx, p2_park_rx) = tokio::sync::watch::channel(false);
        let p2_controlled = Arc::new(
            ControlledObjectStore::with_overlap_barrier(Arc::clone(&inner_store), 2)
                .with_park_gate(2, Arc::clone(&p2_park_ready), p2_park_rx),
        );
        let p2_cancel = CancellationToken::new();
        let mut p2_grant = crate::oracle::bindings::OracleExecutionGrant::for_test(
            wyrd_spec::vala::api::QueryClass::Interactive,
        );
        p2_grant.cancellation = p2_cancel.clone();
        let p2_pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
        );
        let p2_bound_task_ctx = crate::oracle::bindings::bind_test_session(
            datafusion::prelude::SessionConfig::new().with_target_partitions(4),
            Arc::clone(&p2_pool),
            p2_grant,
        );
        let p2_plan = plan_ctx
            .sql("SELECT event_time, payload_a, payload_b FROM t ORDER BY event_time ASC LIMIT 8")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let p2_fused = super::super::planner::fuse_vortex_plans(p2_plan);
        let p2_signal = find_top_k_exec(&p2_fused)
            .expect("expected VortexTopKScanExec for Phase 2 cancellation test")
            .phase2_started_signal();
        let p2_store = Arc::new(Phase2OnlyControlledStore::new(
            Arc::clone(&inner_store),
            Arc::clone(&p2_controlled),
            p2_signal,
            2,
        ));
        p2_bound_task_ctx.runtime_env().register_object_store(
            &url::Url::parse("memory://topk-cancel/").expect("url"),
            p2_store as Arc<dyn object_store::ObjectStore>,
        );

        let p2_notified = p2_park_ready.notified();
        let p2_handle = tokio::spawn(async move { collect(p2_fused, p2_bound_task_ctx).await });
        p2_notified.await;

        assert!(
            p2_controlled.peak_active() >= 2,
            "at least 2 Phase 2 gather workers must overlap concurrently at the Phase-2 barrier"
        );
        assert!(
            p2_pool.reserved() > 0,
            "concurrent Phase 2 gather workers must hold live reservations before cancellation fires"
        );

        p2_cancel.cancel();
        let p2_res = p2_handle.await.expect("join p2 exec handle");
        assert!(
            p2_res.is_err(),
            "in-flight Phase 2 cancellation must abort VortexTopKScanExec"
        );
        let p2_deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
        while p2_controlled.current_active() != 0 && tokio::time::Instant::now() < p2_deadline {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            p2_controlled.current_active(),
            0,
            "all Phase 2 gather worker I/O tasks must drain before returning"
        );
        assert_eq!(
            p2_pool.reserved(),
            0,
            "MemoryPool must settle to 0 after Phase 2 in-flight cancellation"
        );
    }

    /// Proves that `SharedProbeDictCache` + `SpanProbeDictResolver` retires
    /// decoded string dictionaries and releases their `MemoryReservation`
    /// immediately on `retire_span()` instead of pinning them for the query.
    #[test]
    fn span_probe_dict_resolver_retires_decoded_dicts_after_span() {
        let pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(4 * 1024 * 1024),
        );
        let shared = Arc::new(SharedProbeDictCache::new(&pool, None, None));
        let mut resolver =
            SpanProbeDictResolver::new(Arc::clone(&shared), &pool, "test_probe_dict");
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let mut ctx = session.create_execution_ctx();

        let dict_vals: Vec<String> = (0..128)
            .map(|i| format!("dict_entry_{i:04}_{}", "a".repeat(64)))
            .collect();
        // Use `VarBinArray` (not `VarBinViewArray`) so `get_str_dict` genuinely
        // decodes into a newly allocated `VarBinViewArray` and charges it.
        let arr = vortex::array::arrays::VarBinArray::from_iter(
            dict_vals.iter().map(|s| Some(s.as_str())),
            vortex::dtype::DType::Utf8(vortex::dtype::Nullability::NonNullable),
        )
        .into_array();

        let entry = resolver.get_str_dict(&arr, &mut ctx).expect("decode dict");
        assert_eq!(
            entry.bytes_opt(0).expect("row 0").len(),
            "dict_entry_0000_".len() + 64
        );
        assert!(
            pool.reserved() > 0,
            "active span must charge decoded dictionary against MemoryPool"
        );

        resolver.retire_span();
        assert_eq!(
            pool.reserved(),
            0,
            "retire_span() must release decoded dictionary and settle MemoryPool to 0"
        );
    }

    /// Proves that the early-stop ordered ZoneWalk terminates claiming
    /// immediately at the first granule whose exact bound strictly exceeds the
    /// active Top-K threshold (`TOPK_GRANULES_CLAIMED_METRIC` strictly bounded
    /// rather than atomically claiming and skipping every tail granule).
    #[tokio::test]
    async fn top_k_scan_early_stop_ordered_zone_walk_bounds_claimed_granules() {
        let mut key_meta = std::collections::HashMap::new();
        key_meta.insert("PARQUET:field_id".to_owned(), "1".to_owned());
        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Int64, false).with_metadata(key_meta),
            Field::new("secondary", DataType::Int64, false),
            Field::new("id", DataType::Int64, false),
        ]));

        // 16 ordered granules of 2 rows each (32 rows total):
        // - G0 [0..2): (1, 40, 1004), (1, 30, 1003)
        // - G1 [2..4): (1, 10, 1001), (1, 20, 1002)  <- secondary tie winners
        // - G2..G15:   strictly worse keys 2..15      <- G2 triggers early stop; G3..G15 never claimed
        let mut keys = Vec::with_capacity(32);
        let mut secondaries = Vec::with_capacity(32);
        let mut ids = Vec::with_capacity(32);
        let mut granules = Vec::with_capacity(16);

        keys.extend_from_slice(&[1, 1, 1, 1]);
        secondaries.extend_from_slice(&[40, 30, 10, 20]);
        ids.extend_from_slice(&[1004, 1003, 1001, 1002]);
        granules.push(make_granule(
            (0, 2),
            Some(StatScalar::I64(1)),
            Some(StatScalar::I64(1)),
            Some(2),
            Some(0),
            true,
        ));
        granules.push(make_granule(
            (2, 4),
            Some(StatScalar::I64(1)),
            Some(StatScalar::I64(1)),
            Some(2),
            Some(0),
            true,
        ));
        for g in 2..16_u64 {
            let k = i64::try_from(g).expect("fits i64");
            keys.push(k);
            keys.push(k);
            secondaries.push(1);
            secondaries.push(2);
            ids.push(2000 + k * 10);
            ids.push(2001 + k * 10);
            granules.push(make_granule(
                (g * 2, g * 2 + 2),
                Some(StatScalar::I64(k)),
                Some(StatScalar::I64(k)),
                Some(2),
                Some(0),
                true,
            ));
        }

        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(keys)),
                Arc::new(Int64Array::from(secondaries)),
                Arc::new(Int64Array::from(ids)),
            ],
        )
        .expect("batch");

        let (ctx, mut fsc, vs, scan_schema) = setup_vortex_scan_fixture(&[batch], None).await;
        // Single worker exercises the worker early-stop loop directly without
        // the multi-worker startup pre-prune path.
        let single_cfg = datafusion::prelude::SessionConfig::new().with_target_partitions(1);
        let single_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            single_cfg,
            Arc::clone(&ctx.runtime_env()),
        );

        let prepared_index = SharedPreparedFileIndex::from_uncharged(PreparedFileIndex {
            row_count: 32,
            granule_rows: 2,
            columns: vec![PreparedColumnStats {
                col_id: 1,
                file_stats: make_granule(
                    (0, 32),
                    Some(StatScalar::I64(1)),
                    Some(StatScalar::I64(15)),
                    Some(32),
                    Some(0),
                    true,
                ),
                granules,
            }],
        });
        let evidence = PartSortEvidence {
            sort_columns: vec![PartSortColumn {
                field_id: 1,
                descending: false,
                nulls_first: false,
            }],
            prepared_index: Some(prepared_index),
        };
        for group in &mut fsc.file_groups {
            let files: Vec<PartitionedFile> = group
                .iter()
                .map(|file| {
                    let mut cloned = file.clone();
                    cloned.range = None;
                    cloned.extensions.insert(evidence.clone());
                    cloned
                })
                .collect();
            *group = datafusion::datasource::physical_plan::FileGroup::new(files);
        }

        let sort_exprs = LexOrdering::new(vec![
            PhysicalSortExpr::new(
                Arc::new(Column::new("key", 0)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
            PhysicalSortExpr::new(
                Arc::new(Column::new("secondary", 1)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
        ])
        .expect("lex ordering");

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let exec = Arc::new(
            VortexTopKScanExec::try_new(sort_exprs, 1, 2, fsc, vs, scan_schema, None)
                .expect("top-k scan"),
        );
        let batches = collect(
            Arc::clone(&exec) as Arc<dyn ExecutionPlan>,
            single_ctx.task_ctx(),
        )
        .await
        .expect("collect top-k");
        let combined = concat_batches(&exec.schema(), &batches).expect("concat");
        assert_eq!(combined.num_rows(), 2);
        let out_ids = combined
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id col");
        assert_eq!(out_ids.values().as_ref(), &[1002, 1003]);
        assert_eq!(
            metric_count(exec.as_ref(), TOPK_GRANULES_CLAIMED_METRIC),
            Some(3),
            "early-stop ordered walk must stop at G2 without claiming tail granules G3..G15"
        );
        assert_eq!(
            metric_count(exec.as_ref(), TOPK_GRANULES_PRUNED_METRIC),
            Some(14),
            "all 14 strictly worse granules G2..G15 must be accounted as pruned"
        );
        assert_eq!(single_ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// Test-only [`object_store::ObjectStore`] wrapper that serves the startup
    /// granule file (`part-0.vortex`) directly, routes the first read of each
    /// surviving parallel file (`part-1.vortex`, `part-2.vortex`) through
    /// [`super::super::test_support::ControlledObjectStore`] to prove live
    /// multi-worker overlap (`peak_active >= 2`) without second-read barrier
    /// re-entry races, and counts any reads against strictly worse tail files
    /// (`part-3..part-7`).
    struct StartupThenBarrierStore {
        /// Underlying in-memory store for `part-0` and tail inspection.
        inner: Arc<dyn object_store::ObjectStore>,
        /// Controlled overlap barrier store for surviving parallel granules.
        controlled: Arc<super::super::test_support::ControlledObjectStore>,
        /// Distinct surviving file paths that have already entered the barrier.
        barrier_files_entered: Mutex<std::collections::HashSet<String>>,
        /// Total reads observed on `part-0.vortex`.
        startup_reads: AtomicUsize,
        /// Total reads observed on strictly worse tail files (`part-3..`).
        tail_reads: AtomicUsize,
    }

    impl std::fmt::Debug for StartupThenBarrierStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("StartupThenBarrierStore")
                .finish_non_exhaustive()
        }
    }

    impl std::fmt::Display for StartupThenBarrierStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "StartupThenBarrierStore")
        }
    }

    impl StartupThenBarrierStore {
        /// Routes `location` to the appropriate underlying store and updates
        /// startup/tail read counters.
        fn route(&self, location: &object_store::path::Path) -> &dyn object_store::ObjectStore {
            let s = location.as_ref();
            if s.ends_with("part-0.vortex") {
                self.startup_reads.fetch_add(1, AtomicOrdering::SeqCst);
                self.inner.as_ref()
            } else if s.ends_with("part-1.vortex") || s.ends_with("part-2.vortex") {
                let first_read = self
                    .barrier_files_entered
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(s.to_owned());
                if first_read {
                    self.controlled.as_ref()
                } else {
                    self.inner.as_ref()
                }
            } else {
                self.tail_reads.fetch_add(1, AtomicOrdering::SeqCst);
                self.inner.as_ref()
            }
        }
    }

    /// Test-only [`object_store::ObjectStore`] wrapper that bypasses
    /// `controlled` completely during Phase 1 (`phase2_started == false`) and
    /// routes the first Phase-2 read of each distinct winning file through
    /// `controlled` (`phase2_started == true`) so overlap barriers and park
    /// gates are provably satisfied strictly inside concurrent Phase-2 gather
    /// without second-read barrier re-entry races.
    struct Phase2OnlyControlledStore {
        /// Underlying store serving Phase 1 and post-barrier reads.
        inner: Arc<dyn object_store::ObjectStore>,
        /// Controlled barrier/park store activated strictly during Phase 2.
        controlled: Arc<super::super::test_support::ControlledObjectStore>,
        /// Signal flipped to `true` immediately on Phase 2 entry.
        phase2_started: Arc<AtomicBool>,
        /// Maximum number of distinct winning files routed through `controlled`
        /// (matches `ControlledObjectStore`'s barrier width so extra workers
        /// never enter a second barrier generation).
        max_controlled_files: usize,
        /// Distinct winning file paths already routed to `controlled` in Phase 2.
        phase2_files_entered: Mutex<std::collections::HashSet<String>>,
    }

    impl Phase2OnlyControlledStore {
        /// Creates a new Phase-2-only controlled store wrapper routing at most
        /// `max_controlled_files` distinct winning files through `controlled`.
        fn new(
            inner: Arc<dyn object_store::ObjectStore>,
            controlled: Arc<super::super::test_support::ControlledObjectStore>,
            phase2_started: Arc<AtomicBool>,
            max_controlled_files: usize,
        ) -> Self {
            Self {
                inner,
                controlled,
                phase2_started,
                max_controlled_files,
                phase2_files_entered: Mutex::new(std::collections::HashSet::new()),
            }
        }

        /// Routes `location` to `controlled` ONLY on the first Phase-2 read of
        /// up to `max_controlled_files` distinct winning files, and to `inner`
        /// otherwise.
        fn route(&self, location: &object_store::path::Path) -> &dyn object_store::ObjectStore {
            if !self.phase2_started.load(AtomicOrdering::Acquire) {
                return self.inner.as_ref();
            }
            let mut entered = self
                .phase2_files_entered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let route_controlled = entered.len() < self.max_controlled_files
                && entered.insert(location.as_ref().to_owned());
            drop(entered);
            if route_controlled {
                self.controlled.as_ref()
            } else {
                self.inner.as_ref()
            }
        }
    }

    impl std::fmt::Debug for Phase2OnlyControlledStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Phase2OnlyControlledStore")
                .finish_non_exhaustive()
        }
    }

    impl std::fmt::Display for Phase2OnlyControlledStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "Phase2OnlyControlledStore")
        }
    }

    #[async_trait::async_trait]
    impl object_store::ObjectStore for Phase2OnlyControlledStore {
        async fn put_opts(
            &self,
            location: &object_store::path::Path,
            payload: object_store::PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &object_store::path::Path,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &object_store::path::Path,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            self.route(location).get_opts(location, options).await
        }

        async fn get_ranges(
            &self,
            location: &object_store::path::Path,
            ranges: &[std::ops::Range<u64>],
        ) -> object_store::Result<Vec<bytes::Bytes>> {
            self.route(location).get_ranges(location, ranges).await
        }

        fn delete_stream(
            &self,
            locations: futures_util::stream::BoxStream<
                'static,
                object_store::Result<object_store::path::Path>,
            >,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::path::Path>>
        {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&object_store::path::Path>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.inner.list(prefix)
        }

        fn list_with_offset(
            &self,
            prefix: Option<&object_store::path::Path>,
            offset: &object_store::path::Path,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.inner.list_with_offset(prefix, offset)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&object_store::path::Path>,
        ) -> object_store::Result<object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &object_store::path::Path,
            to: &object_store::path::Path,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    #[async_trait::async_trait]
    impl object_store::ObjectStore for StartupThenBarrierStore {
        async fn put_opts(
            &self,
            location: &object_store::path::Path,
            payload: object_store::PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &object_store::path::Path,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &object_store::path::Path,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            self.route(location).get_opts(location, options).await
        }

        async fn get_ranges(
            &self,
            location: &object_store::path::Path,
            ranges: &[std::ops::Range<u64>],
        ) -> object_store::Result<Vec<bytes::Bytes>> {
            self.route(location).get_ranges(location, ranges).await
        }

        fn delete_stream(
            &self,
            locations: futures_util::stream::BoxStream<
                'static,
                object_store::Result<object_store::path::Path>,
            >,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::path::Path>>
        {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&object_store::path::Path>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.inner.list(prefix)
        }

        fn list_with_offset(
            &self,
            prefix: Option<&object_store::path::Path>,
            offset: &object_store::path::Path,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.inner.list_with_offset(prefix, offset)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&object_store::path::Path>,
        ) -> object_store::Result<object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &object_store::path::Path,
            to: &object_store::path::Path,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    /// Proves the 1-granule startup bound-establishment width policy:
    /// - `part-0.vortex` runs alone first to establish `worst_primary = 1`,
    /// - strictly worse tail parts `part-3..part-7` are pruned BEFORE widening
    ///   (zero reads, zero claims),
    /// - surviving tied parts `part-1` and `part-2` widen to parallel workers
    ///   and prove genuine live concurrent overlap (`peak_active >= 2`) via
    ///   `ControlledObjectStore`'s `Barrier`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn top_k_scan_startup_bound_prunes_tail_before_widening_with_live_overlap() {
        use super::super::test_support::ControlledObjectStore;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;

        struct StartupPartFixture {
            keys: Vec<i64>,
            secondaries: Vec<i64>,
            ids: Vec<i64>,
            min_k: i64,
            max_k: i64,
        }

        let mut key_meta = std::collections::HashMap::new();
        key_meta.insert("PARQUET:field_id".to_owned(), "1".to_owned());
        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Int64, false).with_metadata(key_meta),
            Field::new("secondary", DataType::Int64, false),
            Field::new("id", DataType::Int64, false),
        ]));

        let part_data = [
            // part-0: establishes heap_limit=3 bound with primary key = 1
            StartupPartFixture {
                keys: vec![1, 1, 1, 1],
                secondaries: vec![40, 30, 50, 60],
                ids: vec![104, 103, 105, 106],
                min_k: 1,
                max_k: 1,
            },
            // part-1 & part-2: tied on primary key = 1 -> survive startup bound and overlap
            StartupPartFixture {
                keys: vec![1, 1],
                secondaries: vec![10, 25],
                ids: vec![101, 125],
                min_k: 1,
                max_k: 1,
            },
            StartupPartFixture {
                keys: vec![1, 1],
                secondaries: vec![20, 35],
                ids: vec![102, 135],
                min_k: 1,
                max_k: 1,
            },
            // part-3..part-7: strictly worse -> pruned BEFORE widening
            StartupPartFixture {
                keys: vec![10, 10],
                secondaries: vec![1, 2],
                ids: vec![301, 302],
                min_k: 10,
                max_k: 10,
            },
            StartupPartFixture {
                keys: vec![20, 20],
                secondaries: vec![1, 2],
                ids: vec![401, 402],
                min_k: 20,
                max_k: 20,
            },
            StartupPartFixture {
                keys: vec![30, 30],
                secondaries: vec![1, 2],
                ids: vec![501, 502],
                min_k: 30,
                max_k: 30,
            },
            StartupPartFixture {
                keys: vec![40, 40],
                secondaries: vec![1, 2],
                ids: vec![601, 602],
                min_k: 40,
                max_k: 40,
            },
            StartupPartFixture {
                keys: vec![50, 50],
                secondaries: vec![1, 2],
                ids: vec![701, 702],
                min_k: 50,
                max_k: 50,
            },
        ];

        let inner_store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        for (idx, part) in part_data.iter().enumerate() {
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(part.keys.clone())),
                    Arc::new(Int64Array::from(part.secondaries.clone())),
                    Arc::new(Int64Array::from(part.ids.clone())),
                ],
            )
            .expect("part batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = object_store::path::Path::from(format!("topk_startup/part-{idx}.vortex"));
            let mut writer =
                vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
                    .await
                    .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown");
        }

        let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .build_arc()
            .expect("plan runtime");
        plan_runtime.register_object_store(
            &url::Url::parse("memory://topk-startup/").expect("url"),
            Arc::clone(&inner_store),
        );
        let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(4),
            plan_runtime,
        );
        let format = Arc::new(vortex_datafusion::VortexFormat::new(session.clone()));
        let opts = datafusion::datasource::listing::ListingOptions::new(format)
            .with_file_extension(".vortex");
        let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
            "memory://topk-startup/topk_startup/",
        )
        .expect("url");
        let table = Arc::new(
            datafusion::datasource::listing::ListingTable::try_new(
                datafusion::datasource::listing::ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        plan_ctx.register_table("t", table).expect("register");
        let scan_plan = plan_ctx
            .sql("SELECT key, secondary, id FROM t")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let dse = scan_plan
            .downcast_ref::<datafusion::datasource::memory::DataSourceExec>()
            .expect("DataSourceExec");
        let mut fsc = dse
            .data_source()
            .downcast_ref::<FileScanConfig>()
            .expect("FileScanConfig")
            .clone();
        let vs = fsc
            .file_source()
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone();

        // Attach exact `PartSortEvidence` to each part by filename index.
        let mut all_files: Vec<PartitionedFile> = fsc
            .file_groups
            .iter()
            .flat_map(|g| g.iter().cloned())
            .collect();
        all_files.sort_by(|a, b| a.object_meta.location.cmp(&b.object_meta.location));
        for (idx, file) in all_files.iter_mut().enumerate() {
            let part = &part_data[idx];
            let nrows_u64 = u64::try_from(part.keys.len()).expect("fits u64");
            let nrows_u32 = u32::try_from(part.keys.len()).expect("fits u32");
            let g = make_granule(
                (0, nrows_u64),
                Some(StatScalar::I64(part.min_k)),
                Some(StatScalar::I64(part.max_k)),
                Some(nrows_u32),
                Some(0),
                true,
            );
            let evidence = PartSortEvidence {
                sort_columns: vec![PartSortColumn {
                    field_id: 1,
                    descending: false,
                    nulls_first: false,
                }],
                prepared_index: Some(SharedPreparedFileIndex::from_uncharged(PreparedFileIndex {
                    row_count: nrows_u64,
                    granule_rows: nrows_u32,
                    columns: vec![PreparedColumnStats {
                        col_id: 1,
                        file_stats: g.clone(),
                        granules: vec![g],
                    }],
                })),
            };
            file.range = None;
            file.extensions.insert(evidence);
        }
        fsc.file_groups = vec![datafusion::datasource::physical_plan::FileGroup::new(
            all_files,
        )];

        let controlled = Arc::new(ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&inner_store),
            2,
        ));
        let routing_store = Arc::new(StartupThenBarrierStore {
            inner: Arc::clone(&inner_store),
            controlled: Arc::clone(&controlled),
            barrier_files_entered: Mutex::new(std::collections::HashSet::new()),
            startup_reads: AtomicUsize::new(0),
            tail_reads: AtomicUsize::new(0),
        });
        let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .build_arc()
            .expect("exec runtime");
        exec_runtime.register_object_store(
            &url::Url::parse("memory://topk-startup/").expect("url"),
            Arc::clone(&routing_store) as Arc<dyn object_store::ObjectStore>,
        );
        let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(4),
            exec_runtime,
        );

        let sort_exprs = LexOrdering::new(vec![
            PhysicalSortExpr::new(
                Arc::new(Column::new("key", 0)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
            PhysicalSortExpr::new(
                Arc::new(Column::new("secondary", 1)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
        ])
        .expect("lex ordering");

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let exec = Arc::new(
            VortexTopKScanExec::try_new(sort_exprs, 0, 3, fsc, vs, Arc::clone(&schema), None)
                .expect("top-k scan"),
        );
        let batches = collect(
            Arc::clone(&exec) as Arc<dyn ExecutionPlan>,
            exec_ctx.task_ctx(),
        )
        .await
        .expect("collect top-k");
        let combined = concat_batches(&exec.schema(), &batches).expect("concat");
        assert_eq!(combined.num_rows(), 3);
        let out_ids = combined
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id col");
        assert_eq!(out_ids.values().as_ref(), &[101, 102, 125]);
        assert!(
            routing_store.startup_reads.load(AtomicOrdering::SeqCst) > 0,
            "startup granule part-0 must have been read first"
        );
        assert_eq!(
            routing_store.tail_reads.load(AtomicOrdering::SeqCst),
            0,
            "strictly worse tail parts part-3..part-7 must never be opened after startup bound"
        );
        assert!(
            controlled.peak_active() >= 2,
            "remaining surviving granules part-1 and part-2 must overlap concurrently at Barrier (peak={})",
            controlled.peak_active()
        );
        assert_eq!(controlled.current_active(), 0);
        assert_eq!(
            metric_count(exec.as_ref(), TOPK_GRANULES_CLAIMED_METRIC),
            Some(3),
            "only startup part-0 plus surviving part-1 and part-2 should be claimed"
        );
        assert_eq!(
            metric_count(exec.as_ref(), TOPK_GRANULES_PRUNED_METRIC),
            Some(5),
            "all 5 tail parts part-3..part-7 must be pruned before widening"
        );
        assert_eq!(exec_ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// Proves that concurrent RowId-sorted Phase-2 winner gather across
    /// multiple touched files preserves exact rank order + `OFFSET` when
    /// winning rows are scrambled across files and non-monotonic row indices.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn top_k_scan_concurrent_rowid_sorted_phase2_gather_preserves_rank_and_offset() {
        use super::super::test_support::ControlledObjectStore;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;

        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Int64, false),
            Field::new("secondary", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
            Field::new("id", DataType::Int64, false),
        ]));

        // 4 files x 20 rows = 80 rows. Within each file, row order is scrambled
        // so winning `row_idx` values are non-monotonic in rank order and
        // interleaved across all 4 files.
        let mut all_rows: Vec<(i64, i64, String, i64)> = Vec::with_capacity(80);
        let inner_store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

        for file_idx in 0..4_i64 {
            let mut ks = Vec::with_capacity(20);
            let mut secs = Vec::with_capacity(20);
            let mut payloads = Vec::with_capacity(20);
            let mut ids = Vec::with_capacity(20);
            for r in 0..20_i64 {
                // Non-monotonic key order inside each file, interleaving across files.
                let rev = 19 - r;
                let key = (rev * 7 + file_idx * 3) % 23;
                let sec = (r * 5 + file_idx) % 17;
                let id = file_idx * 1000 + r;
                let payload = format!("f{file_idx}_r{r}_k{key}_s{sec}");
                all_rows.push((key, sec, payload.clone(), id));
                ks.push(key);
                secs.push(sec);
                payloads.push(payload);
                ids.push(id);
            }
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(ks)),
                    Arc::new(Int64Array::from(secs)),
                    Arc::new(StringArray::from(payloads)),
                    Arc::new(Int64Array::from(ids)),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = object_store::path::Path::from(format!("topk_p2/part-{file_idx}.vortex"));
            let mut writer =
                vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
                    .await
                    .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown");
        }

        // Compute expected top rows for `ORDER BY key ASC, secondary DESC, id ASC OFFSET 3 LIMIT 12`.
        all_rows.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.3.cmp(&b.3))
        });
        let expected = &all_rows[3..15];

        let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .build_arc()
            .expect("plan runtime");
        plan_runtime.register_object_store(
            &url::Url::parse("memory://topk-p2/").expect("url"),
            Arc::clone(&inner_store),
        );
        let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(4),
            plan_runtime,
        );
        let format = Arc::new(vortex_datafusion::VortexFormat::new(session.clone()));
        let opts = datafusion::datasource::listing::ListingOptions::new(format)
            .with_file_extension(".vortex");
        let table_url =
            datafusion::datasource::listing::ListingTableUrl::parse("memory://topk-p2/topk_p2/")
                .expect("url");
        let table = Arc::new(
            datafusion::datasource::listing::ListingTable::try_new(
                datafusion::datasource::listing::ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        plan_ctx.register_table("t", table).expect("register");
        let plan = plan_ctx
            .sql("SELECT key, secondary, payload, id FROM t ORDER BY key ASC, secondary DESC, id ASC LIMIT 12 OFFSET 3")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
        let phase2_signal = topk_exec.phase2_started_signal();

        let controlled = Arc::new(ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&inner_store),
            2,
        ));
        let p2_only_store = Arc::new(Phase2OnlyControlledStore::new(
            Arc::clone(&inner_store),
            Arc::clone(&controlled),
            phase2_signal,
            2,
        ));
        let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .build_arc()
            .expect("exec runtime");
        exec_runtime.register_object_store(
            &url::Url::parse("memory://topk-p2/").expect("url"),
            p2_only_store as Arc<dyn object_store::ObjectStore>,
        );
        let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(4),
            exec_runtime,
        );

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let batches = collect(Arc::clone(&fused), exec_ctx.task_ctx())
            .await
            .expect("collect");
        let combined = concat_batches(&fused.schema(), &batches).expect("concat");
        assert_eq!(combined.num_rows(), expected.len());
        let out_keys = combined
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("key");
        let out_secs = combined
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("secondary");
        let out_payloads = combined
            .column(2)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("payload");
        let out_ids = combined
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id");

        for (i, (ek, es, ep, eid)) in expected.iter().enumerate() {
            assert_eq!(out_keys.value(i), *ek, "rank {i} key mismatch");
            assert_eq!(out_secs.value(i), *es, "rank {i} secondary mismatch");
            assert_eq!(
                out_payloads.value(i),
                ep.as_str(),
                "rank {i} payload mismatch"
            );
            assert_eq!(out_ids.value(i), *eid, "rank {i} id mismatch");
        }
        let topk = find_top_k_exec(&fused).expect("top-k exec");
        assert_eq!(
            metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
            Some(12),
            "only the 12 post-OFFSET winning payload rows may be gathered"
        );
        assert_eq!(
            metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
            Some(12),
            "Selection::IncludeByIndex at the Vortex read boundary must select exactly the 12 post-OFFSET winning rows"
        );
        assert!(
            controlled.peak_active() >= 2,
            "multi-file Top-K scan + gather must execute concurrently"
        );
        assert_eq!(controlled.current_active(), 0);
        assert_eq!(exec_ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// Proves that dropping an active [`VortexTopKScanExec`] stream while
    /// concurrent Phase-1 or Phase-2 workers are overlapped at a real `Barrier`
    /// and holding live `FusedReservation`s immediately cancels child worker
    /// tokens via `CancelOnDropGuard` (WITHOUT cancelling any external parent
    /// token), drains all workers, and settles the `MemoryPool` to 0 bytes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn top_k_scan_active_stream_drop_cancels_workers_and_settles_memory_to_zero() {
        use super::super::test_support::ControlledObjectStore;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("payload_a", DataType::Utf8, false),
            Field::new("payload_b", DataType::Utf8, false),
        ]));
        let big_payload = "z".repeat(1024);
        let inner_store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        for part_idx in 0..4_i64 {
            let times: Vec<i64> = (0..32_i64).map(|r| r * 4 + part_idx).collect();
            let pa: Vec<&str> = vec![big_payload.as_str(); 32];
            let pb: Vec<&str> = vec![big_payload.as_str(); 32];
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(times)),
                    Arc::new(StringArray::from(pa)),
                    Arc::new(StringArray::from(pb)),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = object_store::path::Path::from(format!("topk_drop/part-{part_idx}.vortex"));
            let mut writer =
                vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
                    .await
                    .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown");
        }

        let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .build_arc()
            .expect("plan runtime");
        plan_runtime.register_object_store(
            &url::Url::parse("memory://topk-drop/").expect("url"),
            Arc::clone(&inner_store),
        );
        let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(4),
            plan_runtime,
        );
        let format = Arc::new(vortex_datafusion::VortexFormat::new(session.clone()));
        let opts = datafusion::datasource::listing::ListingOptions::new(format)
            .with_file_extension(".vortex");
        let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
            "memory://topk-drop/topk_drop/",
        )
        .expect("url");
        let table = Arc::new(
            datafusion::datasource::listing::ListingTable::try_new(
                datafusion::datasource::listing::ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        plan_ctx.register_table("t", table).expect("register");

        // Case 1: Active stream drop during Phase 1 (NO external parent cancellation).
        {
            let plan = plan_ctx
                .sql("SELECT event_time, payload_a, payload_b FROM t ORDER BY event_time ASC LIMIT 8")
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = super::super::planner::fuse_vortex_plans(plan);
            assert!(
                find_top_k_exec(&fused).is_some(),
                "expected VortexTopKScanExec for Phase 1 active-stream-drop test"
            );

            let park_ready = Arc::new(tokio::sync::Notify::new());
            let (_park_tx, park_rx) = tokio::sync::watch::channel(false);
            let controlled = Arc::new(
                ControlledObjectStore::with_overlap_barrier(Arc::clone(&inner_store), 2)
                    .with_park_gate(2, Arc::clone(&park_ready), park_rx),
            );
            let pool: Arc<dyn MemoryPool> = Arc::new(
                datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
            );
            let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build_arc()
                .expect("exec runtime");
            exec_runtime.register_object_store(
                &url::Url::parse("memory://topk-drop/").expect("url"),
                Arc::clone(&controlled) as Arc<dyn object_store::ObjectStore>,
            );
            let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
                datafusion::prelude::SessionConfig::new().with_target_partitions(2),
                exec_runtime,
            );
            let task_ctx = exec_ctx.task_ctx();

            let notified = park_ready.notified();
            let (drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();
            let stream_task = tokio::spawn(async move {
                let mut stream = fused.execute(0, task_ctx).expect("execute");
                tokio::select! {
                    biased;
                    _ = drop_rx => {
                        drop(stream);
                    }
                    _ = stream.next() => {
                        panic!("Phase 1 stream must stay parked at barrier until dropped");
                    }
                }
            });

            notified.await;
            assert!(
                controlled.peak_active() >= 2,
                "at least 2 Phase 1 workers must overlap at the barrier"
            );
            assert!(
                pool.reserved() > 0,
                "Phase 1 workers must hold live reservations before active stream drop"
            );

            let _ = drop_tx.send(());
            stream_task.await.expect("join Phase 1 stream drop task");

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
            while (controlled.current_active() != 0 || pool.reserved() != 0)
                && tokio::time::Instant::now() < deadline
            {
                tokio::task::yield_now().await;
            }
            assert_eq!(
                controlled.current_active(),
                0,
                "all Phase 1 worker I/O tasks must drain after active stream drop"
            );
            assert_eq!(
                pool.reserved(),
                0,
                "MemoryPool must settle to 0 after Phase 1 active stream drop"
            );
        }

        // Case 2: Active stream drop during Phase 2 (NO external parent cancellation).
        {
            let plan = plan_ctx
                .sql("SELECT event_time, payload_a, payload_b FROM t ORDER BY event_time ASC LIMIT 8")
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = super::super::planner::fuse_vortex_plans(plan);
            let p2_signal = find_top_k_exec(&fused)
                .expect("expected VortexTopKScanExec for Phase 2 active-stream-drop test")
                .phase2_started_signal();

            let p2_park_ready = Arc::new(tokio::sync::Notify::new());
            let (_p2_park_tx, p2_park_rx) = tokio::sync::watch::channel(false);
            let p2_controlled = Arc::new(
                ControlledObjectStore::with_overlap_barrier(Arc::clone(&inner_store), 2)
                    .with_park_gate(2, Arc::clone(&p2_park_ready), p2_park_rx),
            );
            let p2_store = Arc::new(Phase2OnlyControlledStore::new(
                Arc::clone(&inner_store),
                Arc::clone(&p2_controlled),
                p2_signal,
                2,
            ));
            let p2_pool: Arc<dyn MemoryPool> = Arc::new(
                datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
            );
            let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&p2_pool))
                .build_arc()
                .expect("exec runtime");
            exec_runtime.register_object_store(
                &url::Url::parse("memory://topk-drop/").expect("url"),
                p2_store as Arc<dyn object_store::ObjectStore>,
            );
            let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
                datafusion::prelude::SessionConfig::new().with_target_partitions(4),
                exec_runtime,
            );
            let task_ctx = exec_ctx.task_ctx();

            let notified = p2_park_ready.notified();
            let (drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();
            let stream_task = tokio::spawn(async move {
                let mut stream = fused.execute(0, task_ctx).expect("execute");
                tokio::select! {
                    biased;
                    _ = drop_rx => {
                        drop(stream);
                    }
                    _ = stream.next() => {
                        panic!("Phase 2 stream must stay parked at barrier until dropped");
                    }
                }
            });

            notified.await;
            assert!(
                p2_controlled.peak_active() >= 2,
                "at least 2 Phase 2 workers must overlap at the barrier"
            );
            assert!(
                p2_pool.reserved() > 0,
                "Phase 2 workers must hold live reservations before active stream drop"
            );

            let _ = drop_tx.send(());
            stream_task.await.expect("join Phase 2 stream drop task");

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
            while (p2_controlled.current_active() != 0 || p2_pool.reserved() != 0)
                && tokio::time::Instant::now() < deadline
            {
                tokio::task::yield_now().await;
            }
            assert_eq!(
                p2_controlled.current_active(),
                0,
                "all Phase 2 worker I/O tasks must drain after active stream drop"
            );
            assert_eq!(
                p2_pool.reserved(),
                0,
                "MemoryPool must settle to 0 after Phase 2 active stream drop"
            );
        }
    }

    /// Proves that Phase 2 pre-admits the projected payload byte estimate
    /// BEFORE `FileOpener::open` / `stream.next()` materializes the projected
    /// batch: a tight `GreedyMemoryPool` that completes Phase 1 cleanly MUST
    /// return `ResourcesExhausted` from `VortexTopKScanExec[phase2_fetch]`
    /// with ZERO Phase-2 object-store reads and ZERO materialized payload rows,
    /// settling all reservations back to 0.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn top_k_scan_phase2_pre_materialization_oom_refuses_before_payload_read() {
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;

        /// Counting object-store wrapper that records every read issued after
        /// `phase2_started` flips to `true`.
        #[derive(Debug)]
        struct Phase2ReadCountingStore {
            /// Underlying in-memory store.
            inner: Arc<dyn object_store::ObjectStore>,
            /// Signal flipped to `true` upon entering Phase 2.
            phase2_started: Arc<AtomicBool>,
            /// Total `get_opts` / `get_ranges` calls observed during Phase 2.
            phase2_reads: Arc<AtomicUsize>,
        }

        impl std::fmt::Display for Phase2ReadCountingStore {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("Phase2ReadCountingStore")
            }
        }

        #[async_trait::async_trait]
        impl object_store::ObjectStore for Phase2ReadCountingStore {
            async fn put_opts(
                &self,
                location: &object_store::path::Path,
                payload: object_store::PutPayload,
                opts: object_store::PutOptions,
            ) -> object_store::Result<object_store::PutResult> {
                self.inner.put_opts(location, payload, opts).await
            }

            async fn put_multipart_opts(
                &self,
                location: &object_store::path::Path,
                opts: object_store::PutMultipartOptions,
            ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
                self.inner.put_multipart_opts(location, opts).await
            }

            async fn get_opts(
                &self,
                location: &object_store::path::Path,
                options: object_store::GetOptions,
            ) -> object_store::Result<object_store::GetResult> {
                if self.phase2_started.load(AtomicOrdering::Acquire) {
                    self.phase2_reads.fetch_add(1, AtomicOrdering::SeqCst);
                }
                self.inner.get_opts(location, options).await
            }

            async fn get_ranges(
                &self,
                location: &object_store::path::Path,
                ranges: &[std::ops::Range<u64>],
            ) -> object_store::Result<Vec<bytes::Bytes>> {
                if self.phase2_started.load(AtomicOrdering::Acquire) {
                    self.phase2_reads.fetch_add(1, AtomicOrdering::SeqCst);
                }
                self.inner.get_ranges(location, ranges).await
            }

            fn delete_stream(
                &self,
                locations: futures_util::stream::BoxStream<
                    'static,
                    object_store::Result<object_store::path::Path>,
                >,
            ) -> futures_util::stream::BoxStream<
                'static,
                object_store::Result<object_store::path::Path>,
            > {
                self.inner.delete_stream(locations)
            }

            fn list(
                &self,
                prefix: Option<&object_store::path::Path>,
            ) -> futures_util::stream::BoxStream<
                'static,
                object_store::Result<object_store::ObjectMeta>,
            > {
                self.inner.list(prefix)
            }

            async fn list_with_delimiter(
                &self,
                prefix: Option<&object_store::path::Path>,
            ) -> object_store::Result<object_store::ListResult> {
                self.inner.list_with_delimiter(prefix).await
            }

            async fn copy_opts(
                &self,
                from: &object_store::path::Path,
                to: &object_store::path::Path,
                options: object_store::CopyOptions,
            ) -> object_store::Result<()> {
                self.inner.copy_opts(from, to, options).await
            }
        }

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("payload_a", DataType::Utf8, false),
            Field::new("payload_b", DataType::Utf8, false),
            Field::new("payload_c", DataType::Utf8, false),
            Field::new("payload_d", DataType::Utf8, false),
            Field::new("payload_e", DataType::Utf8, false),
            Field::new("payload_f", DataType::Utf8, false),
        ]));
        let inner_store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let times: Vec<i64> = (0..256_i64).collect();
        let vals: Vec<&str> = vec!["payload_text_value"; 256];
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(times)),
                Arc::new(StringArray::from(vals.clone())),
                Arc::new(StringArray::from(vals.clone())),
                Arc::new(StringArray::from(vals.clone())),
                Arc::new(StringArray::from(vals.clone())),
                Arc::new(StringArray::from(vals.clone())),
                Arc::new(StringArray::from(vals)),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = object_store::path::Path::from("topk_p2_pre_oom/part-0.vortex");
        let mut writer =
            vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
                .await
                .expect("open writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");

        let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .build_arc()
            .expect("plan runtime");
        plan_runtime.register_object_store(
            &url::Url::parse("memory://topk-p2-pre-oom/").expect("url"),
            Arc::clone(&inner_store),
        );
        let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(1),
            plan_runtime,
        );
        let format = Arc::new(vortex_datafusion::VortexFormat::new(session));
        let opts = datafusion::datasource::listing::ListingOptions::new(format)
            .with_file_extension(".vortex");
        let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
            "memory://topk-p2-pre-oom/topk_p2_pre_oom/",
        )
        .expect("url");
        let table = Arc::new(
            datafusion::datasource::listing::ListingTable::try_new(
                datafusion::datasource::listing::ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        plan_ctx.register_table("t", table).expect("register");

        // LIMIT 200 over 1 file:
        // - Phase 1 scans only `event_time` (Int64) + row_idx (~49 KiB peak
        //   including tile scratch + global heap, then releases both before Phase 2).
        // - Phase 2 projected payload estimate for 200 rows x (Int64 + 6 Utf8 cols)
        //   is `200*8 + 6*(201*4 + 200*64) = 83,224` bytes (~81.3 KiB).
        // - A 64 KiB pool completes Phase 1 and Phase 2 task setup, then refuses
        //   inside `fetch_phase2_file` BEFORE opening the file or materializing.
        let plan = plan_ctx
            .sql("SELECT event_time, payload_a, payload_b, payload_c, payload_d, payload_e, payload_f FROM t ORDER BY event_time ASC LIMIT 200")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
        let phase2_signal = topk_exec.phase2_started_signal();
        let phase2_reads = Arc::new(AtomicUsize::new(0));
        let counting_store = Arc::new(Phase2ReadCountingStore {
            inner: Arc::clone(&inner_store),
            phase2_started: Arc::clone(&phase2_signal),
            phase2_reads: Arc::clone(&phase2_reads),
        });

        let pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(64 * 1024),
        );
        let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("exec runtime");
        exec_runtime.register_object_store(
            &url::Url::parse("memory://topk-p2-pre-oom/").expect("url"),
            counting_store as Arc<dyn object_store::ObjectStore>,
        );
        let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(1),
            exec_runtime,
        );

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
        assert!(
            matches!(
                res,
                Err(DataFusionError::ResourcesExhausted(ref msg))
                    if msg.contains("VortexTopKScanExec[phase2_fetch]")
            ),
            "expected ResourcesExhausted from VortexTopKScanExec[phase2_fetch], got {res:?}"
        );
        assert!(
            phase2_signal.load(AtomicOrdering::Acquire),
            "Phase 1 must complete and enter Phase 2 before pre-materialization OOM refusal"
        );
        assert_eq!(
            phase2_reads.load(AtomicOrdering::SeqCst),
            0,
            "Phase 2 pre-materialization OOM must refuse BEFORE Vortex issues any Phase-2 payload read"
        );
        let topk = find_top_k_exec(&fused).expect("top-k exec");
        assert_eq!(
            metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
            Some(0),
            "no Phase-2 Selection::IncludeByIndex open may occur after pre-materialization OOM"
        );
        assert_eq!(
            metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
            Some(0),
            "zero Phase-2 payload rows may be materialized after pre-materialization OOM"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "MemoryPool must settle to 0 after Phase-2 pre-materialization OOM"
        );
    }

    /// Verifies that the non-ZoneWalk scheduling path in `VortexTopKScanExec`
    /// pre-admits [`MorselScheduler`] via `try_new_reserved` and accounts for
    /// `path_to_idx` SwissTable bucket overhead against
    /// `VortexTopKScanExec[morsel_schedule]`, refusing BEFORE allocating
    /// `MorselScheduler` or issuing any object-store reads and settling to 0.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn top_k_scan_non_zone_walk_scheduling_pre_admission_oom_settles_to_zero() {
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("payload_a", DataType::Utf8, false),
            Field::new("payload_b", DataType::Utf8, false),
            Field::new("payload_c", DataType::Utf8, false),
            Field::new("payload_d", DataType::Utf8, false),
        ]));
        let inner_store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        for idx in 0..4_i64 {
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(vec![idx * 10, idx * 10 + 1])),
                    Arc::new(StringArray::from(vec!["a", "b"])),
                    Arc::new(StringArray::from(vec!["c", "d"])),
                    Arc::new(StringArray::from(vec!["e", "f"])),
                    Arc::new(StringArray::from(vec!["g", "h"])),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = object_store::path::Path::from(format!("topk_sched_oom/part-{idx}.vortex"));
            let mut writer =
                vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
                    .await
                    .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown");
        }

        let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .build_arc()
            .expect("plan runtime");
        plan_runtime.register_object_store(
            &url::Url::parse("memory://topk-sched-oom/").expect("url"),
            Arc::clone(&inner_store),
        );
        let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(4),
            plan_runtime,
        );
        let format = Arc::new(vortex_datafusion::VortexFormat::new(session));
        let opts = datafusion::datasource::listing::ListingOptions::new(format)
            .with_file_extension(".vortex");
        let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
            "memory://topk-sched-oom/topk_sched_oom/",
        )
        .expect("url");
        let table = Arc::new(
            datafusion::datasource::listing::ListingTable::try_new(
                datafusion::datasource::listing::ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        plan_ctx.register_table("t", table).expect("register");

        let plan = plan_ctx
            .sql("SELECT event_time, payload_a, payload_b, payload_c, payload_d FROM t ORDER BY event_time ASC LIMIT 2")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
        let cfg = topk_exec.file_scan_config();
        let (_, raw_sched_bytes) = estimate_raw_schedule_bytes(cfg);
        // Set pool ceiling to exactly `raw_sched_bytes` so initial file
        // deduplication succeeds while `MorselScheduler::try_new_reserved` on
        // the non-ZoneWalk path refuses before opening any file.
        let pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(raw_sched_bytes),
        );
        let controlled = Arc::new(
            crate::oracle::fused::test_support::ControlledObjectStore::with_overlap_barrier(
                Arc::clone(&inner_store),
                0,
            ),
        );
        let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("exec runtime");
        exec_runtime.register_object_store(
            &url::Url::parse("memory://topk-sched-oom/").expect("url"),
            Arc::clone(&controlled) as Arc<dyn object_store::ObjectStore>,
        );
        let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(4),
            exec_runtime,
        );

        let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
        assert!(
            matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
            "expected ResourcesExhausted on non-ZoneWalk scheduling pre-admission, got {res:?}"
        );
        assert_eq!(
            controlled.peak_active(),
            0,
            "non-ZoneWalk scheduling pre-admission OOM must refuse before opening any file"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "MemoryPool must settle to 0 after non-ZoneWalk scheduling pre-admission OOM"
        );
    }

    /// Proves that non-ZoneWalk morsel expansion pre-admits every materialized
    /// `PartitionedFile` clone's owned heap bytes (long path + large partition
    /// values) BEFORE `MorselScheduler::pop_pilot()` allocates it: under an
    /// independently calculated pool ceiling large enough for initial file
    /// setup AND `MorselScheduler::try_new_reserved` construction, expansion
    /// across many byte-range pilot morsels refuses specifically at the
    /// morsel-expansion boundary before opening any file and settles to 0.
    ///
    /// # Panics
    ///
    /// Panics if `MorselScheduler::try_new_reserved` fails to pass, if
    /// expansion fails to return `ResourcesExhausted`, if `peak_reserved` does
    /// not cross past scheduler construction into expansion, if any object
    /// store read occurs, or if `pool.reserved()` does not settle to zero.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn top_k_scan_expanded_schedule_long_path_partition_values_oom_refuses_at_expansion_boundary()
     {
        let file_schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("payload_a", DataType::Int64, false),
            Field::new("payload_b", DataType::Int64, false),
            Field::new("payload_c", DataType::Int64, false),
            Field::new("payload_d", DataType::Int64, false),
        ]));
        let inner_store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

        let long_dir = "d".repeat(20 * 1024);
        let full_path = format!("topk_exp_bound/{long_dir}/part-0.vortex");
        let path_len = full_path.len();
        let part_val_len = 16 * 1024_usize;

        // Build a single physical file carrying a >20 KiB path, a 16 KiB
        // `partition_values` scalar, and a 64 MiB byte size so
        // `MorselScheduler` constructs 1 segment (1 shared file) while
        // `pop_pilot()` expands it into many pilot morsels, each cloning
        // >36 KiB of owned `PartitionedFile` heap bytes.
        let mut pf = PartitionedFile::new(full_path, 64 * 1024 * 1024_u64);
        pf.partition_values
            .push(datafusion::common::ScalarValue::Utf8(Some(
                "v".repeat(part_val_len),
            )));
        let expanded_source =
            vortex_datafusion::VortexSource::new(Arc::clone(&file_schema).into(), session);
        let expanded_cfg = datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
            datafusion::execution::object_store::ObjectStoreUrl::parse("memory://topk-exp-bound/")
                .expect("object store url"),
            Arc::new(expanded_source.clone()),
        )
        .with_file_group(datafusion::datasource::physical_plan::FileGroup::new(vec![
            pf,
        ]))
        .build();
        let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("event_time", 0)),
            SortOptions::new(false, false),
        )])
        .expect("lex ordering");
        let expanded_exec: Arc<dyn ExecutionPlan> = Arc::new(
            VortexTopKScanExec::try_new(
                sort_exprs,
                0,
                2,
                expanded_cfg.clone(),
                expanded_source,
                Arc::clone(&file_schema),
                None,
            )
            .expect("VortexTopKScanExec with expanded file metadata"),
        );

        // Independently calculate a pool ceiling from the known long path +
        // partition value footprint (without calling `estimate_raw_schedule_bytes`):
        // - `unique_files` + `raw_morsels` + `path_to_idx` + `MorselScheduler`
        //   (1 shared file + 4 live worker seed clones) need ~8 copies of
        //   `unit_file_bytes` (~284 KiB).
        // - `10 * unit_file_bytes` (~369 KiB) comfortably passes scheduler
        //   construction while refusing during multi-morsel `pop_pilot()`
        //   expansion (which clones >36 KiB per pilot morsel across 16 morsels).
        let unit_file_bytes = path_len + part_val_len;
        let pool_limit = unit_file_bytes * 10;

        let (_, raw_sched_bytes) = estimate_raw_schedule_bytes(&expanded_cfg);
        let scheduler_bytes = MorselScheduler::estimated_bytes(&expanded_cfg, 4);
        let pre_expand_bytes = raw_sched_bytes + scheduler_bytes;
        assert!(
            pre_expand_bytes < pool_limit,
            "independent pool ceiling ({pool_limit}) must comfortably exceed raw_sched ({raw_sched_bytes}) + scheduler ({scheduler_bytes}) = {pre_expand_bytes}"
        );

        let peak_pool = Arc::new(crate::oracle::fused::test_support::PeakTrackingPool::new(
            Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
                pool_limit,
            )),
        ));
        let controlled = Arc::new(
            crate::oracle::fused::test_support::ControlledObjectStore::with_overlap_barrier(
                Arc::clone(&inner_store),
                0,
            ),
        );
        let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&peak_pool) as Arc<dyn MemoryPool>)
            .build_arc()
            .expect("exec runtime");
        exec_runtime.register_object_store(
            &url::Url::parse("memory://topk-exp-bound/").expect("url"),
            Arc::clone(&controlled) as Arc<dyn object_store::ObjectStore>,
        );
        let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(4),
            exec_runtime,
        );

        let res = collect(Arc::clone(&expanded_exec), exec_ctx.task_ctx()).await;
        assert!(
            matches!(
                res,
                Err(DataFusionError::ResourcesExhausted(ref msg))
                    if msg.contains("VortexTopKScanExec[morsel_schedule]")
            ),
            "expected ResourcesExhausted from VortexTopKScanExec[morsel_schedule] at morsel-expansion boundary, got {res:?}"
        );
        // Tight-at-first-expansion sub-case: prove directly via
        // `count_thread_allocations` that `expand_split_morsels` performs ZERO
        // heap allocations beyond the reservation refusal baseline when
        // pre-admission refuses right at `pre_expand_bytes + 1` (so moving
        // `pop_pilot()` ahead of `sync_exact` fails immediately).
        let direct_pool: Arc<dyn MemoryPool> =
            Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
                pre_expand_bytes.saturating_add(1),
            ));
        let mut direct_res =
            FusedReservation::new("VortexTopKScanExec[morsel_schedule]", &direct_pool);
        direct_res
            .sync_exact(raw_sched_bytes)
            .expect("raw_sched_bytes must fit");
        let direct_scheduler =
            MorselScheduler::try_new_reserved(&expanded_cfg, 4, 0, &mut direct_res)
                .expect("scheduler construction must fit");
        let mut direct_path_to_idx = std::collections::HashMap::new();
        let mut direct_max_owned = 0_usize;
        for fg in &expanded_cfg.file_groups {
            for f in fg.files() {
                direct_path_to_idx.insert(f.object_meta.location.to_string(), 0_u32);
                direct_max_owned = direct_max_owned.max(partitioned_file_owned_bytes(f));
            }
        }
        let (expand_err, expand_allocs) =
            crate::oracle::fused::test_support::count_thread_allocations(|| {
                expand_split_morsels(
                    &direct_scheduler,
                    &direct_path_to_idx,
                    pre_expand_bytes,
                    direct_max_owned,
                    &mut direct_res,
                )
            });
        assert!(
            matches!(expand_err, Err(DataFusionError::ResourcesExhausted(_))),
            "expand_split_morsels must refuse at pre_expand_bytes + 1, got {:?}",
            expand_err.err()
        );
        let ((), baseline_refusal_allocs) =
            crate::oracle::fused::test_support::count_thread_allocations(|| {
                let _ = direct_res.sync_exact(pre_expand_bytes.saturating_add(direct_max_owned));
            });
        assert_eq!(
            expand_allocs, baseline_refusal_allocs,
            "refused expand_split_morsels must perform zero allocations beyond the reservation error baseline (got {expand_allocs} vs baseline {baseline_refusal_allocs})"
        );
        drop(direct_res);
        assert_eq!(direct_pool.reserved(), 0, "direct_pool must settle to 0");
        assert!(
            peak_pool.peak_reserved() > pre_expand_bytes,
            "peak_reserved ({}) must exceed pre_expand_bytes ({pre_expand_bytes}), proving scheduler construction PASSED and refusal occurred during morsel expansion",
            peak_pool.peak_reserved()
        );
        assert!(
            peak_pool.peak_reserved() <= pool_limit,
            "peak_reserved ({}) must not exceed pool ceiling ({pool_limit})",
            peak_pool.peak_reserved()
        );
        assert_eq!(
            controlled.peak_active(),
            0,
            "morsel-expansion OOM must refuse before opening any file"
        );
        assert_eq!(
            peak_pool.reserved(),
            0,
            "MemoryPool must settle to 0 after morsel-expansion OOM"
        );
    }

    /// Verifies that Phase-2 pre-admission bounds wide variable-length payloads
    /// (8 KiB strings where a naive 64 B/value estimate would have fit) from
    /// physical file size BEFORE `FileOpener::open` / `stream.next()` reads or
    /// materializes payload data, returning `ResourcesExhausted` with
    /// `phase2_reads == 0`, `topk_phase2_selected_rows == Some(0)`, and
    /// `pool.reserved() == 0`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn top_k_scan_phase2_wide_payload_oom_refuses_before_materialization() {
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;

        /// Counting object-store wrapper that records every read issued after
        /// `phase2_started` flips to `true`.
        #[derive(Debug)]
        struct WidePhase2CountingStore {
            inner: Arc<dyn object_store::ObjectStore>,
            phase2_started: Arc<AtomicBool>,
            phase2_reads: Arc<AtomicUsize>,
        }

        impl std::fmt::Display for WidePhase2CountingStore {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("WidePhase2CountingStore")
            }
        }

        #[async_trait::async_trait]
        impl object_store::ObjectStore for WidePhase2CountingStore {
            async fn put_opts(
                &self,
                location: &object_store::path::Path,
                payload: object_store::PutPayload,
                opts: object_store::PutOptions,
            ) -> object_store::Result<object_store::PutResult> {
                self.inner.put_opts(location, payload, opts).await
            }

            async fn put_multipart_opts(
                &self,
                location: &object_store::path::Path,
                opts: object_store::PutMultipartOptions,
            ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
                self.inner.put_multipart_opts(location, opts).await
            }

            async fn get_opts(
                &self,
                location: &object_store::path::Path,
                options: object_store::GetOptions,
            ) -> object_store::Result<object_store::GetResult> {
                if self.phase2_started.load(AtomicOrdering::Acquire) {
                    self.phase2_reads.fetch_add(1, AtomicOrdering::SeqCst);
                }
                self.inner.get_opts(location, options).await
            }

            async fn get_ranges(
                &self,
                location: &object_store::path::Path,
                ranges: &[std::ops::Range<u64>],
            ) -> object_store::Result<Vec<bytes::Bytes>> {
                if self.phase2_started.load(AtomicOrdering::Acquire) {
                    self.phase2_reads.fetch_add(1, AtomicOrdering::SeqCst);
                }
                self.inner.get_ranges(location, ranges).await
            }

            fn delete_stream(
                &self,
                locations: futures_util::stream::BoxStream<
                    'static,
                    object_store::Result<object_store::path::Path>,
                >,
            ) -> futures_util::stream::BoxStream<
                'static,
                object_store::Result<object_store::path::Path>,
            > {
                self.inner.delete_stream(locations)
            }

            fn list(
                &self,
                prefix: Option<&object_store::path::Path>,
            ) -> futures_util::stream::BoxStream<
                'static,
                object_store::Result<object_store::ObjectMeta>,
            > {
                self.inner.list(prefix)
            }

            async fn list_with_delimiter(
                &self,
                prefix: Option<&object_store::path::Path>,
            ) -> object_store::Result<object_store::ListResult> {
                self.inner.list_with_delimiter(prefix).await
            }

            async fn copy_opts(
                &self,
                from: &object_store::path::Path,
                to: &object_store::path::Path,
                options: object_store::CopyOptions,
            ) -> object_store::Result<()> {
                self.inner.copy_opts(from, to, options).await
            }
        }

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("wide_a", DataType::Utf8, false),
            Field::new("pad_b", DataType::Int64, false),
            Field::new("pad_c", DataType::Int64, false),
            Field::new("pad_d", DataType::Int64, false),
        ]));
        let inner_store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

        // Generate 64 rows of distinct incompressible 8 KiB ASCII strings so
        // physical file size is ~512 KiB (~8 KiB/row) while a naive 64 B/value
        // estimate for LIMIT 16 would only reserve ~2 KiB.
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut wide_vals = Vec::with_capacity(64);
        for _ in 0..64 {
            let mut s = String::with_capacity(8192);
            for _ in 0..8192 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let ch = b'!' + (state % 90) as u8;
                s.push(ch as char);
            }
            wide_vals.push(s);
        }
        let times: Vec<i64> = (0..64_i64).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(times.clone())),
                Arc::new(StringArray::from(wide_vals)),
                Arc::new(Int64Array::from(times.clone())),
                Arc::new(Int64Array::from(times.clone())),
                Arc::new(Int64Array::from(times)),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = object_store::path::Path::from("topk_p2_wide_oom/part-0.vortex");
        let mut writer =
            vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
                .await
                .expect("open writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");

        let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .build_arc()
            .expect("plan runtime");
        plan_runtime.register_object_store(
            &url::Url::parse("memory://topk-p2-wide-oom/").expect("url"),
            Arc::clone(&inner_store),
        );
        let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(1),
            plan_runtime,
        );
        let format = Arc::new(vortex_datafusion::VortexFormat::new(session));
        let opts = datafusion::datasource::listing::ListingOptions::new(format)
            .with_file_extension(".vortex");
        let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
            "memory://topk-p2-wide-oom/topk_p2_wide_oom/",
        )
        .expect("url");
        let table = Arc::new(
            datafusion::datasource::listing::ListingTable::try_new(
                datafusion::datasource::listing::ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        plan_ctx.register_table("t", table).expect("register");

        // LIMIT 16 over 64 rows of 8 KiB strings:
        // - Phase 1 scans only `event_time` (Int64) + row_idx (< 64 KiB peak).
        // - Actual 16-row Phase 2 payload is > 128 KiB (`16 * 8 KiB`), whereas
        //   a naive 64 B/value estimate would have reserved < 2 KiB and allowed
        //   `stream.next()` to materialize > 128 KiB past the pool ceiling.
        // - A 128 KiB pool completes Phase 1, then refuses BEFORE Phase-2 open.
        let plan = plan_ctx
            .sql("SELECT event_time, wide_a, pad_b, pad_c, pad_d FROM t ORDER BY event_time ASC LIMIT 16")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
        let phase2_signal = topk_exec.phase2_started_signal();
        let phase2_reads = Arc::new(AtomicUsize::new(0));
        let counting_store = Arc::new(WidePhase2CountingStore {
            inner: Arc::clone(&inner_store),
            phase2_started: Arc::clone(&phase2_signal),
            phase2_reads: Arc::clone(&phase2_reads),
        });

        let pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(128 * 1024),
        );
        let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("exec runtime");
        exec_runtime.register_object_store(
            &url::Url::parse("memory://topk-p2-wide-oom/").expect("url"),
            counting_store as Arc<dyn object_store::ObjectStore>,
        );
        let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(1),
            exec_runtime,
        );

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
        assert!(
            matches!(
                res,
                Err(DataFusionError::ResourcesExhausted(ref msg))
                    if msg.contains("VortexTopKScanExec[phase2_fetch]")
            ),
            "expected ResourcesExhausted from VortexTopKScanExec[phase2_fetch], got {res:?}"
        );
        assert!(
            phase2_signal.load(AtomicOrdering::Acquire),
            "Phase 1 must complete and enter Phase 2 before wide-payload OOM refusal"
        );
        assert_eq!(
            phase2_reads.load(AtomicOrdering::SeqCst),
            0,
            "wide-payload Phase-2 pre-admission OOM must refuse BEFORE any Phase-2 object-store read"
        );
        let topk = find_top_k_exec(&fused).expect("top-k exec");
        assert_eq!(
            metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
            Some(0),
            "no Phase-2 Selection::IncludeByIndex open may occur after wide-payload OOM"
        );
        assert_eq!(
            metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
            Some(0),
            "zero Phase-2 payload rows may be materialized after wide-payload OOM"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "MemoryPool must settle to 0 after wide-payload Phase-2 OOM"
        );
    }

    /// Proves that `VortexTopKScanExec` Phase 2 pre-admits a proven **decoded**
    /// payload upper bound from the Vortex file footer's `UncompressedSizeInBytes`
    /// metadata BEFORE `opener.open(file)` / `stream.next()` materializes the
    /// batch — even when the physical compressed file on disk is tiny (64 rows
    /// of 64 KiB repeated `'A'` strings compressing to a few KiB on disk while
    /// expanding to 4 MiB decoded).
    ///
    /// # Panics
    ///
    /// Panics if the compressed file is not tiny, if Phase 2 fails to refuse
    /// with `ResourcesExhausted` before `Selection::IncludeByIndex` payload
    /// materialization, if `peak_reserved` exceeds the pool ceiling, or if
    /// `pool.reserved()` does not settle to zero.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn topk_phase2_highly_compressible_wide_payload_oom_refuses_before_materialization() {
        use arrow::array::{Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use object_store::ObjectStoreExt as _;
        use vortex::arrow::ArrowSessionExt as _;

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("wide_a", DataType::Utf8, false),
            Field::new("pad_b", DataType::Int64, false),
            Field::new("pad_c", DataType::Int64, false),
            Field::new("pad_d", DataType::Int64, false),
        ]));
        let inner_store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

        // 64 rows of 64 KiB repeated 'A' strings: compresses to a few KiB on
        // disk (far smaller than the 128 KiB pool), while decoded payload is
        // 4 MiB total (1 MiB for LIMIT 16).
        let wide_vals: Vec<String> = (0..64).map(|_| "A".repeat(64 * 1024)).collect();
        let times: Vec<i64> = (0..64_i64).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(times.clone())),
                Arc::new(StringArray::from(wide_vals)),
                Arc::new(Int64Array::from(times.clone())),
                Arc::new(Int64Array::from(times.clone())),
                Arc::new(Int64Array::from(times)),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = object_store::path::Path::from("topk_p2_compressible_oom/part-0.vortex");
        let mut writer =
            vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
                .await
                .expect("open writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");

        let meta = inner_store.head(&path).await.expect("head");
        let pool_limit = 128 * 1024_usize;
        assert!(
            meta.size < 96 * 1024,
            "highly compressible Vortex file must be far smaller than the 128 KiB pool (< 96 KiB vs 4 MiB decoded), got {} B",
            meta.size
        );

        let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .build_arc()
            .expect("plan runtime");
        plan_runtime.register_object_store(
            &url::Url::parse("memory://topk-p2-comp-oom/").expect("url"),
            Arc::clone(&inner_store),
        );
        let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(1),
            plan_runtime,
        );
        let format = Arc::new(vortex_datafusion::VortexFormat::new(session));
        let opts = datafusion::datasource::listing::ListingOptions::new(format)
            .with_file_extension(".vortex");
        let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
            "memory://topk-p2-comp-oom/topk_p2_compressible_oom/",
        )
        .expect("url");
        let table = Arc::new(
            datafusion::datasource::listing::ListingTable::try_new(
                datafusion::datasource::listing::ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        plan_ctx.register_table("t", table).expect("register");

        let plan = plan_ctx
            .sql("SELECT event_time, wide_a, pad_b, pad_c, pad_d FROM t ORDER BY event_time ASC LIMIT 16")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
        let phase2_signal = topk_exec.phase2_started_signal();

        let peak_pool = Arc::new(crate::oracle::fused::test_support::PeakTrackingPool::new(
            Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
                pool_limit,
            )),
        ));
        let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&peak_pool) as Arc<dyn MemoryPool>)
            .build_arc()
            .expect("exec runtime");
        exec_runtime.register_object_store(
            &url::Url::parse("memory://topk-p2-comp-oom/").expect("url"),
            Arc::clone(&inner_store),
        );
        let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(1),
            exec_runtime,
        );

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
        assert!(
            matches!(
                res,
                Err(DataFusionError::ResourcesExhausted(ref msg))
                    if msg.contains("VortexTopKScanExec[phase2_fetch]")
            ),
            "expected ResourcesExhausted from VortexTopKScanExec[phase2_fetch], got {res:?}"
        );
        assert!(
            phase2_signal.load(AtomicOrdering::Acquire),
            "Phase 1 must complete and enter Phase 2 before compressible wide-payload OOM refusal"
        );
        let topk = find_top_k_exec(&fused).expect("top-k exec");
        assert_eq!(
            metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
            Some(0),
            "no Phase-2 Selection::IncludeByIndex payload open may occur after decoded-bound OOM"
        );
        assert_eq!(
            metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
            Some(0),
            "zero Phase-2 payload rows may be materialized after decoded-bound OOM"
        );
        assert!(
            peak_pool.peak_reserved() <= pool_limit,
            "peak_reserved ({}) must not exceed budget ({pool_limit})",
            peak_pool.peak_reserved()
        );
        assert_eq!(
            peak_pool.reserved(),
            0,
            "MemoryPool must settle to 0 after compressible wide-payload Phase-2 OOM"
        );
    }

    /// Proves that `footer_varlen_uncompressed_bytes` and Phase-2 pre-admission
    /// fail closed when footer `UncompressedSizeInBytes` stats are **partial**
    /// (1 of 2 projected variable-length columns carries exact stats while the
    /// second lacks them), refusing BEFORE Phase-2 materialization with
    /// `topk_phase2_selected_rows == Some(0)` and `pool.reserved() == 0`.
    ///
    /// # Panics
    ///
    /// Panics if partial footer stats are accepted, if Phase-2 fails to refuse
    /// with `ResourcesExhausted` before opening payload rows, or if the pool
    /// does not settle to zero.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn topk_phase2_partial_footer_stats_refuses_before_materialization() {
        use arrow::array::{Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use vortex::array::aggregate_fn::fns::uncompressed_size_in_bytes::UncompressedSizeInBytes;
        use vortex::array::aggregate_fn::{AggregateFnVTableExt as _, EmptyOptions};
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::dtype::FieldPath;

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("wide_a", DataType::Utf8, false),
            Field::new("wide_b", DataType::Utf8, false),
            Field::new("pad_c", DataType::Int64, false),
            Field::new("pad_d", DataType::Int64, false),
        ]));
        let inner_store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

        let times: Vec<i64> = (0..32_i64).collect();
        let vals_a: Vec<String> = (0..32).map(|_| "A".repeat(4096)).collect();
        let vals_b: Vec<String> = (0..32).map(|_| "B".repeat(32 * 1024)).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(times.clone())),
                Arc::new(StringArray::from(vals_a)),
                Arc::new(StringArray::from(vals_b)),
                Arc::new(Int64Array::from(times.clone())),
                Arc::new(Int64Array::from(times)),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = object_store::path::Path::from("topk_p2_partial_stats/part-0.vortex");
        let mut writer =
            vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
                .await
                .expect("open writer");
        // Record `UncompressedSizeInBytes` ONLY for `wide_a`, omitting `wide_b`.
        session
            .write_options()
            .with_file_statistics(vec![])
            .with_field_file_statistics(
                FieldPath::from_name("wide_a"),
                vec![UncompressedSizeInBytes.bind(EmptyOptions)],
            )
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex with partial stats");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");

        // Direct unit check on the written footer: `wide_a` alone is covered,
        // while `[wide_a, wide_b]` MUST return `None` (no partial subtotal).
        let vf = session
            .open_options()
            .open_object_store(&inner_store, path.clone())
            .await
            .expect("open footer");
        assert!(
            footer_varlen_uncompressed_bytes(vf.footer(), &["wide_a".to_owned()]).is_some(),
            "covered column wide_a alone must report exact uncompressed bytes"
        );
        assert!(
            footer_varlen_uncompressed_bytes(
                vf.footer(),
                &["wide_a".to_owned(), "wide_b".to_owned()],
            )
            .is_none(),
            "partial footer stats (wide_b missing UncompressedSizeInBytes) must return None"
        );

        let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .build_arc()
            .expect("plan runtime");
        plan_runtime.register_object_store(
            &url::Url::parse("memory://topk-p2-partial/").expect("url"),
            Arc::clone(&inner_store),
        );
        let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(1),
            plan_runtime,
        );
        let format = Arc::new(vortex_datafusion::VortexFormat::new(session));
        let opts = datafusion::datasource::listing::ListingOptions::new(format)
            .with_file_extension(".vortex");
        let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
            "memory://topk-p2-partial/topk_p2_partial_stats/",
        )
        .expect("url");
        let table = Arc::new(
            datafusion::datasource::listing::ListingTable::try_new(
                datafusion::datasource::listing::ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        plan_ctx.register_table("t", table).expect("register");

        let plan = plan_ctx
            .sql("SELECT event_time, wide_a, wide_b, pad_c, pad_d FROM t ORDER BY event_time ASC LIMIT 8")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
        let phase2_signal = topk_exec.phase2_started_signal();

        // Even under a generous pool, partial stats must fail closed BEFORE
        // Phase-2 payload materialization.
        let pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
        );
        let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("exec runtime");
        exec_runtime.register_object_store(
            &url::Url::parse("memory://topk-p2-partial/").expect("url"),
            Arc::clone(&inner_store),
        );
        let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(1),
            exec_runtime,
        );

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
        assert!(
            matches!(
                res,
                Err(DataFusionError::ResourcesExhausted(ref msg))
                    if msg.contains("VortexTopKScanExec[phase2_fetch]")
            ),
            "expected ResourcesExhausted from VortexTopKScanExec[phase2_fetch] on partial footer stats, got {res:?}"
        );
        assert!(
            phase2_signal.load(AtomicOrdering::Acquire),
            "Phase 1 must complete and enter Phase 2 before partial-stats refusal"
        );
        let topk = find_top_k_exec(&fused).expect("top-k exec");
        assert_eq!(
            metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
            Some(0),
            "no Phase-2 Selection::IncludeByIndex open may occur on partial footer stats"
        );
        assert_eq!(
            metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
            Some(0),
            "zero Phase-2 payload rows may be materialized on partial footer stats"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "MemoryPool must settle to 0 after partial-stats Phase-2 refusal"
        );
    }

    /// Proves that `footer_varlen_uncompressed_bytes` and Phase-2 pre-admission
    /// fail closed when footer `UncompressedSizeInBytes` stats are **missing**
    /// altogether (never substituting an `8x` compressed-file heuristic),
    /// refusing BEFORE Phase-2 materialization with
    /// `topk_phase2_selected_rows == Some(0)` and `pool.reserved() == 0`.
    ///
    /// # Panics
    ///
    /// Panics if missing footer stats are accepted, if Phase-2 fails to refuse
    /// with `ResourcesExhausted` before opening payload rows, or if the pool
    /// does not settle to zero.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn topk_phase2_missing_footer_stats_refuses_before_materialization() {
        use arrow::array::{Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use vortex::arrow::ArrowSessionExt as _;

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("wide_a", DataType::Utf8, false),
            Field::new("pad_b", DataType::Int64, false),
            Field::new("pad_c", DataType::Int64, false),
            Field::new("pad_d", DataType::Int64, false),
        ]));
        let inner_store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

        let times: Vec<i64> = (0..32_i64).collect();
        let vals_a: Vec<String> = (0..32).map(|_| "A".repeat(32 * 1024)).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(times.clone())),
                Arc::new(StringArray::from(vals_a)),
                Arc::new(Int64Array::from(times.clone())),
                Arc::new(Int64Array::from(times.clone())),
                Arc::new(Int64Array::from(times)),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = object_store::path::Path::from("topk_p2_missing_stats/part-0.vortex");
        let mut writer =
            vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
                .await
                .expect("open writer");
        session
            .write_options()
            .with_file_statistics(vec![])
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex without stats");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");

        let vf = session
            .open_options()
            .open_object_store(&inner_store, path.clone())
            .await
            .expect("open footer");
        assert!(
            footer_varlen_uncompressed_bytes(vf.footer(), &["wide_a".to_owned()]).is_none(),
            "missing footer UncompressedSizeInBytes stats must return None"
        );

        let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .build_arc()
            .expect("plan runtime");
        plan_runtime.register_object_store(
            &url::Url::parse("memory://topk-p2-missing/").expect("url"),
            Arc::clone(&inner_store),
        );
        let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(1),
            plan_runtime,
        );
        let format = Arc::new(vortex_datafusion::VortexFormat::new(session));
        let opts = datafusion::datasource::listing::ListingOptions::new(format)
            .with_file_extension(".vortex");
        let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
            "memory://topk-p2-missing/topk_p2_missing_stats/",
        )
        .expect("url");
        let table = Arc::new(
            datafusion::datasource::listing::ListingTable::try_new(
                datafusion::datasource::listing::ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        plan_ctx.register_table("t", table).expect("register");

        let plan = plan_ctx
            .sql("SELECT event_time, wide_a, pad_b, pad_c, pad_d FROM t ORDER BY event_time ASC LIMIT 8")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
        let phase2_signal = topk_exec.phase2_started_signal();

        let pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
        );
        let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("exec runtime");
        exec_runtime.register_object_store(
            &url::Url::parse("memory://topk-p2-missing/").expect("url"),
            Arc::clone(&inner_store),
        );
        let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(1),
            exec_runtime,
        );

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
        assert!(
            matches!(
                res,
                Err(DataFusionError::ResourcesExhausted(ref msg))
                    if msg.contains("VortexTopKScanExec[phase2_fetch]")
            ),
            "expected ResourcesExhausted from VortexTopKScanExec[phase2_fetch] on missing footer stats, got {res:?}"
        );
        assert!(
            phase2_signal.load(AtomicOrdering::Acquire),
            "Phase 1 must complete and enter Phase 2 before missing-stats refusal"
        );
        let topk = find_top_k_exec(&fused).expect("top-k exec");
        assert_eq!(
            metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
            Some(0),
            "no Phase-2 Selection::IncludeByIndex open may occur on missing footer stats"
        );
        assert_eq!(
            metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
            Some(0),
            "zero Phase-2 payload rows may be materialized on missing footer stats"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "MemoryPool must settle to 0 after missing-stats Phase-2 refusal"
        );
    }

    /// Verifies that `footer_varlen_uncompressed_bytes` fails closed (`None`)
    /// for nested `List<Struct<...>>` / `Struct { nested_variant, wide_utf8 }`
    /// payloads when leaf `UncompressedSizeInBytes` statistics are absent or
    /// `Precision::Inexact`, preventing partial nested bounds from authorizing
    /// Phase-2 payload materialization.
    #[tokio::test]
    async fn topk_phase2_nested_struct_without_leaf_stats_refuses_before_materialization() {
        use arrow::array::StructArray;
        use arrow::datatypes::{Field, Fields};
        use vortex::VortexSessionDefault as _;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::dtype::FieldPath;
        use vortex::file::WriteOptionsSessionExt as _;

        let struct_fields = Fields::from(vec![
            Field::new("meta", DataType::Utf8, false),
            Field::new("wide_utf8", DataType::Utf8, false),
        ]);
        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("nested", DataType::Struct(struct_fields.clone()), false),
        ]));
        let n = 16_usize;
        let meta = Arc::new(StringArray::from(vec!["m"; n])) as ArrayRef;
        let wide = Arc::new(StringArray::from(vec!["A".repeat(4096); n])) as ArrayRef;
        let struct_arr =
            StructArray::try_new(struct_fields, vec![meta, wide], None).expect("struct");
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from_iter_values(
                    0..i64::try_from(n).expect("n"),
                )) as ArrayRef,
                Arc::new(struct_arr) as ArrayRef,
            ],
        )
        .expect("batch");

        let session = vortex::session::VortexSession::default();
        let vortex_arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("from_arrow");
        let uncompressed_stat = vortex::array::stats::Stat::UncompressedSizeInBytes
            .aggregate_fn()
            .expect("uncompressed_size aggregate_fn");
        let mut bytes = Vec::new();
        session
            .write_options()
            .with_file_statistics(vec![uncompressed_stat])
            .with_field_file_statistics(
                FieldPath::from_iter([
                    vortex::dtype::Field::from("nested"),
                    vortex::dtype::Field::from("wide_utf8"),
                ]),
                vec![],
            )
            .write(&mut bytes, vortex_arr.to_array_stream())
            .await
            .expect("write vortex");
        let vfile = session
            .open_options()
            .open_buffer(vortex::buffer::ByteBuffer::from(bytes))
            .expect("open vortex");
        assert!(
            vfile.footer().statistics().is_some(),
            "file must retain footer statistics on `event_time` and `nested.meta` so `footer.statistics()?` does not short-circuit before nested coverage validation"
        );
        let layout_fallback_bytes =
            crate::vortex::evidence::column_bytes(vfile.footer(), |n| n == "nested");
        assert!(
            layout_fallback_bytes > 0,
            "nested column must have positive partial `column_bytes` ({layout_fallback_bytes}) from `nested.meta` while `nested.wide_utf8` lacks stats"
        );
        let projected = vec!["nested".to_string()];
        assert_eq!(
            footer_varlen_uncompressed_bytes(vfile.footer(), &projected),
            None,
            "nested Struct<meta, wide_utf8> with partial leaf stats (`wide_utf8` missing) must fail closed (None)"
        );
    }

    /// Proves that `VortexTopKScanExec` reads exact per-granule `Zoned` bounds
    /// directly from Vortex files WITHOUT `PartSortEvidence`, orders granules
    /// by `min` (ASC) / `max` (DESC), prunes strictly worse granules beyond
    /// the K-th winning bound, and preserves exact results across ties and
    /// `NULLS FIRST` / `NULLS LAST`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn top_k_scan_zoned_bounds_order_prune_ties_and_nulls_exact() {
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::collect;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::ObjectStore;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use url::Url;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex_datafusion::VortexFormat;

        // 5 columns so `raw_out_indices.len() > sort_col_count + 1` (wide Q23 shape)
        // admits VortexTopKScanExec without requiring `PartSortEvidence`.
        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, true),
            Field::new("tie_key", DataType::Utf8, false),
            Field::new("p1", DataType::Utf8, false),
            Field::new("p2", DataType::Utf8, false),
            Field::new("p3", DataType::Int64, false),
        ]));

        // 4 files with intentionally out-of-order ranges + a tie across files 1 & 2
        // (event_time = 20 with tie_key = "z_high" in file 1 and "a_low" in file 2)
        // plus NULLs in file 3 so NULLS FIRST / NULLS LAST are both exercised.
        let part_rows: Vec<(Vec<Option<i64>>, Vec<&str>)> = vec![
            (vec![Some(100), Some(110), Some(120)], vec!["d", "e", "f"]),
            (vec![Some(10), Some(20), Some(25)], vec!["m", "z_high", "n"]),
            (vec![Some(20), Some(30), Some(40)], vec!["a_low", "p", "q"]),
            (vec![None, Some(200), Some(210)], vec!["null_row", "x", "y"]),
        ];

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        for (idx, (times, ties)) in part_rows.into_iter().enumerate() {
            let n = times.len();
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(times)),
                    Arc::new(StringArray::from(ties)),
                    Arc::new(StringArray::from(vec![format!("p1-{idx}"); n])),
                    Arc::new(StringArray::from(vec![format!("p2-{idx}"); n])),
                    Arc::new(Int64Array::from(vec![i64::try_from(idx).expect("idx"); n])),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("zoned_topk/part-{idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown writer");
        }

        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://topk-zoned/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url =
            ListingTableUrl::parse("memory://topk-zoned/zoned_topk/").expect("table url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;

        for (label, sql) in [
            (
                "asc_nulls_last_tie_at_k",
                "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time ASC NULLS LAST, tie_key ASC LIMIT 2",
            ),
            (
                "asc_nulls_first",
                "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time ASC NULLS FIRST, tie_key ASC LIMIT 2",
            ),
            (
                "desc_nulls_last",
                "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time DESC NULLS LAST, tie_key ASC LIMIT 2",
            ),
            (
                "desc_nulls_first",
                "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time DESC NULLS FIRST, tie_key ASC LIMIT 2",
            ),
        ] {
            let baseline = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let plan_for_fuse = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
            let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");

            let out_schema = fused.schema();
            let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
            let fused_batches = collect(Arc::clone(&fused), ctx.task_ctx())
                .await
                .expect("fused");
            let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
            let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
            assert_eq!(fused_cat, base_cat, "{label}: exact Top-K parity mismatch");

            let pruned = topk_exec
                .metrics()
                .and_then(|m| m.sum_by_name(TOPK_GRANULES_PRUNED_METRIC))
                .map_or(0, |v| v.as_usize());
            assert!(
                pruned > 0,
                "{label}: expected Zoned granule bound ordering + early stop to prune strictly worse granules, got pruned={pruned}"
            );
        }
    }

    /// Proves that direct-emit `Q26`-shaped queries (`SELECT search_phrase ...
    /// ORDER BY event_time, search_phrase LIMIT K`) skip `row_index()` projection
    /// and extraction in Phase 1 while returning exact Top-K results.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn top_k_scan_direct_emit_q26_skips_row_index_projection_and_extraction() {
        use datafusion::common::ScalarValue;
        use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};
        use datafusion::common::tree_node::{Transformed, TreeNode};
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::datasource::memory::DataSourceExec;
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::collect;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::ObjectStore;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use url::Url;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex_datafusion::VortexFormat;

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, false),
        ]));
        let batch0 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![30, 10, 20])),
                Arc::new(StringArray::from(vec!["beta", "", "zeta"])),
            ],
        )
        .expect("batch0");
        let batch1 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![20, 5, 40])),
                Arc::new(StringArray::from(vec!["alpha", "", "gamma"])),
            ],
        )
        .expect("batch1");

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        for (idx, batch) in [&batch0, &batch1].into_iter().enumerate() {
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("direct_emit_q26/part-{idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown writer");
        }

        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://topk-direct-q26/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url =
            ListingTableUrl::parse("memory://topk-direct-q26/direct_emit_q26/").expect("table url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        let sql = "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time ASC, search_phrase ASC LIMIT 2";
        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let bounds = [(10_i64, 30_i64), (5_i64, 40_i64)];
        let bounded_plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan")
            .transform_up(|node| {
                let Some(dse) = node.downcast_ref::<DataSourceExec>() else {
                    return Ok(Transformed::no(node));
                };
                let Some(fsc) = dse.data_source().downcast_ref::<FileScanConfig>() else {
                    return Ok(Transformed::no(node));
                };
                let mut next_cfg = fsc.clone();
                let mut i = 0_usize;
                next_cfg.file_groups = next_cfg
                    .file_groups
                    .into_iter()
                    .map(|group| {
                        let files = group
                            .into_inner()
                            .into_iter()
                            .map(|mut file| {
                                let (lo, hi) = bounds[i % bounds.len()];
                                i += 1;
                                file.statistics = Some(Arc::new(Statistics {
                                    num_rows: Precision::Exact(3),
                                    total_byte_size: Precision::Absent,
                                    column_statistics: vec![
                                        ColumnStatistics {
                                            null_count: Precision::Exact(0),
                                            min_value: Precision::Exact(ScalarValue::Int64(Some(
                                                lo,
                                            ))),
                                            max_value: Precision::Exact(ScalarValue::Int64(Some(
                                                hi,
                                            ))),
                                            ..ColumnStatistics::new_unknown()
                                        },
                                        ColumnStatistics::new_unknown(),
                                    ],
                                }));
                                file
                            })
                            .collect();
                        datafusion::datasource::physical_plan::FileGroup::new(files)
                    })
                    .collect();
                Ok(Transformed::yes(Arc::new(DataSourceExec::new(Arc::new(
                    next_cfg,
                )))))
            })
            .expect("transform")
            .data;

        let fused = super::super::planner::fuse_vortex_plans(bounded_plan);
        let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
        assert!(
            topk_exec.skips_phase2(),
            "Q26 output is covered by sort keys and must direct-emit (skip Phase 2)"
        );

        // Verify Phase 1 physical projection omits `ROW_INDEX_COL_NAME`.
        let first_file = topk_exec.spec.file_scan_config.file_groups[0].files()[0].clone();
        let mut p1_stream = topk_exec
            .spec
            .phase1_source
            .open_scan_batches(
                Arc::clone(&store),
                &topk_exec.spec.phase1_config,
                0,
                first_file,
            )
            .expect("open phase1")
            .await
            .expect("phase1 stream");
        let first_batch = p1_stream
            .next()
            .await
            .expect("phase1 batch")
            .expect("phase1 batch ok");
        let phase1_fields: Vec<String> = match first_batch {
            vortex_datafusion::VortexScanBatch::Vortex(arr) => arr
                .dtype()
                .as_struct_fields_opt()
                .expect("struct dtype")
                .names()
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            vortex_datafusion::VortexScanBatch::Arrow(rb) => rb
                .schema()
                .fields()
                .iter()
                .map(|f| f.name().clone())
                .collect(),
        };
        assert_eq!(
            phase1_fields,
            vec!["event_time".to_owned(), "search_phrase".to_owned()],
            "direct-emit Q26 Phase 1 projection must NOT include row_index()"
        );

        let out_schema = fused.schema();
        let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
        let fused_batches = collect(fused, ctx.task_ctx()).await.expect("fused");
        let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
        let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
        assert_eq!(fused_cat, base_cat, "Q26 direct-emit exact Top-K mismatch");
    }

    /// Proves multi-chunk `Chunked(Zoned, Zoned)` layouts traverse ALL chunks
    /// with cumulative row offsets and chunk-local row clamping (never dropping
    /// later chunks or extending a short chunk-final granule across chunk
    /// boundaries).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn top_k_scan_multi_chunk_zoned_covers_all_chunks_with_chunk_local_clamping() {
        use std::num::NonZeroUsize;

        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::collect;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use object_store::{ObjectStore, ObjectStoreExt as _};
        use url::Url;
        use vortex::array::stream::ArrayStreamAdapter;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex::layout::LayoutStrategy;
        use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
        use vortex::layout::layouts::struct_::writer::StructStrategy;
        use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};
        use vortex_datafusion::VortexFormat;

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("p1", DataType::Utf8, false),
            Field::new("p2", DataType::Utf8, false),
            Field::new("p3", DataType::Int64, false),
        ]));

        // Chunk 0 (5 rows, zone_len=4 -> zones [0..4), [4..5) short final granule).
        let chunk0 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![100, 110, 120, 130, 140])),
                Arc::new(StringArray::from(vec![
                    "c0-0", "c0-1", "c0-2", "c0-3", "c0-4",
                ])),
                Arc::new(StringArray::from(vec!["a", "b", "c", "d", "e"])),
                Arc::new(Int64Array::from(vec![0, 1, 2, 3, 4])),
            ],
        )
        .expect("chunk0");
        // Chunk 1 (5 rows, zone_len=4 -> zones [5..9), [9..10); winning rows 1 & 2 live here!).
        let chunk1 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![50, 1, 60, 2, 200])),
                Arc::new(StringArray::from(vec![
                    "c1-0", "win1", "c1-2", "win2", "c1-4",
                ])),
                Arc::new(StringArray::from(vec!["f", "g", "h", "i", "j"])),
                Arc::new(Int64Array::from(vec![5, 6, 7, 8, 9])),
            ],
        )
        .expect("chunk1");

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let v_chunk0 = session
            .arrow()
            .from_arrow_record_batch(chunk0.clone(), &chunk0.schema())
            .expect("chunk0 to vortex");
        let v_chunk1 = session
            .arrow()
            .from_arrow_record_batch(chunk1.clone(), &chunk1.schema())
            .expect("chunk1 to vortex");
        let dtype = v_chunk0.dtype().clone();

        // Build explicit `Struct(Chunked(Repartition(Zoned(block_size=4))))`
        // strategy so each streamed chunk becomes its own `Zoned` child inside
        // a `Chunked` parent with a short final granule `(4, 5)` in chunk 0.
        let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
        let chunked_flat: Arc<dyn LayoutStrategy> =
            Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
        let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
            chunked_flat,
            Arc::clone(&flat),
            ZonedLayoutOptions {
                block_size: NonZeroUsize::new(4).expect("nonzero"),
                ..ZonedLayoutOptions::default()
            },
        ));
        let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
            zoned,
            RepartitionWriterOptions {
                block_size_minimum: 0,
                block_len_multiple: 4,
                block_size_target: None,
                canonicalize: false,
            },
        ));
        let chunked_zoned: Arc<dyn LayoutStrategy> =
            Arc::new(ChunkedLayoutStrategy::new(repartition));
        let root_strategy: Arc<dyn LayoutStrategy> =
            Arc::new(StructStrategy::new(Arc::clone(&flat), chunked_zoned));

        let stream = ArrayStreamAdapter::new(
            dtype,
            futures_util::stream::iter([Ok(v_chunk0), Ok(v_chunk1)]),
        );
        let path = ObjPath::from("multi_chunk_zoned/part-0.vortex");
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .with_strategy(root_strategy)
            .write(&mut writer, stream)
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown writer");

        let meta = store.head(&path).await.expect("head");
        let pf = PartitionedFile::from(meta);
        let cancel = CancellationToken::new();
        let plan = open_primary_col_zoned_plan(&session, &store, &pf, "event_time", &cancel)
            .await
            .expect("open plan")
            .expect("multi-chunk zoned plan must be discovered");
        assert_eq!(
            plan.spans.len(),
            2,
            "expected both Chunked(Zoned) spans to be discovered"
        );
        let granules = read_zoned_plan_granules(&session, &plan, &cancel)
            .await
            .expect("read granules")
            .expect("granules must decode contiguously");
        let ranges: Vec<(u64, u64)> = granules.iter().map(|g| g.row_range).collect();
        assert_eq!(
            ranges,
            vec![(0, 4), (4, 5), (5, 9), (9, 10)],
            "chunk-final granule (4, 5) must clamp to chunk 0 and chunk 1 must start at offset 5"
        );

        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://topk-multichunk/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://topk-multichunk/multi_chunk_zoned/")
            .expect("table url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let sql = "SELECT event_time, p1, p2, p3 FROM t ORDER BY event_time ASC LIMIT 2";
        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let plan_for_fuse = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
        let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");

        let out_schema = fused.schema();
        let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
        let fused_batches = collect(Arc::clone(&fused), ctx.task_ctx())
            .await
            .expect("fused");
        let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
        let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
        assert_eq!(
            fused_cat, base_cat,
            "multi-chunk Zoned Top-K must include winning rows from chunk 1"
        );
        let pruned = topk_exec
            .metrics()
            .and_then(|m| m.sum_by_name(TOPK_GRANULES_PRUNED_METRIC))
            .map_or(0, |v| v.as_usize());
        assert!(
            pruned > 0,
            "multi-chunk Zoned Top-K must prune strictly worse granules from chunk 0 / chunk 1 tail, got pruned={pruned}"
        );
    }

    /// Proves that float `ASC` Top-K declines pruning for any granule with
    /// `nan_count != Some(0)` so negative `NaN` (`-NaN < -inf` under
    /// `total_cmp`) is NEVER skipped when `Zoned` min statistics omit NaNs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn top_k_scan_float_asc_never_prunes_negative_nan_granule() {
        use arrow::array::Float64Array;
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::collect;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::ObjectStore;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use url::Url;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex_datafusion::VortexFormat;

        // Unit-level bound check: ASC must also refuse pruning when `nan_count != Some(0)`.
        let mut g_nan = make_granule(
            (0, 3),
            Some(StatScalar::F64(100.0)),
            Some(StatScalar::F64(200.0)),
            Some(3),
            Some(0),
            true,
        );
        g_nan.nan_count = Some(1);
        let asc_nulls_last = SortOptions {
            descending: false,
            nulls_first: false,
        };
        assert!(
            !can_prune_granule(
                &g_nan,
                &DataType::Float64,
                &SortVal::F64(1.0),
                asc_nulls_last
            ),
            "float ASC granule with nan_count > 0 must NEVER be pruned (may hold -NaN)"
        );
        g_nan.nan_count = None;
        assert!(
            !can_prune_granule(
                &g_nan,
                &DataType::Float64,
                &SortVal::F64(1.0),
                asc_nulls_last
            ),
            "float ASC granule with unknown nan_count must NEVER be pruned"
        );

        // End-to-end check with negative NaN alongside large finite values in part-2.
        let neg_nan = f64::from_bits(0xFFF8_0000_0000_0000);
        assert!(neg_nan.is_nan() && neg_nan.is_sign_negative());
        let schema = Arc::new(Schema::new(vec![
            Field::new("score", DataType::Float64, false),
            Field::new("p1", DataType::Utf8, false),
            Field::new("p2", DataType::Utf8, false),
            Field::new("p3", DataType::Int64, false),
        ]));
        let parts = [
            vec![1.0_f64, 2.0, 3.0],
            vec![10.0_f64, 20.0, 30.0],
            vec![neg_nan, 100.0, 200.0],
        ];
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        for (idx, vals) in parts.into_iter().enumerate() {
            let n = vals.len();
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Float64Array::from(vals)),
                    Arc::new(StringArray::from(vec![format!("p1-{idx}"); n])),
                    Arc::new(StringArray::from(vec![format!("p2-{idx}"); n])),
                    Arc::new(Int64Array::from(vec![i64::try_from(idx).expect("idx"); n])),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("neg_nan_asc/part-{idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown writer");
        }

        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://topk-neg-nan/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url =
            ListingTableUrl::parse("memory://topk-neg-nan/neg_nan_asc/").expect("table url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        let sql = "SELECT score, p1, p2, p3 FROM t ORDER BY score ASC LIMIT 2";
        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let plan_for_fuse = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
        assert!(
            find_top_k_exec(&fused).is_some(),
            "expected VortexTopKScanExec for wide Float64 Top-K"
        );

        let out_schema = fused.schema();
        let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
        let fused_batches = collect(fused, ctx.task_ctx()).await.expect("fused");
        let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
        let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");

        let base_scores = base_cat
            .column(0)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("base f64");
        let fused_scores = fused_cat
            .column(0)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("fused f64");
        assert_eq!(fused_scores.len(), 2);
        assert!(
            fused_scores.value(0).is_nan() && fused_scores.value(0).is_sign_negative(),
            "negative NaN must win ASC Top-K, got {:?}",
            fused_scores.value(0)
        );
        assert_eq!(
            fused_scores.value(0).to_bits(),
            base_scores.value(0).to_bits(),
            "row 0 bit-level parity with baseline"
        );
        assert_eq!(
            fused_scores.value(1).to_bits(),
            base_scores.value(1).to_bits(),
            "row 1 bit-level parity with baseline"
        );
    }

    /// Verifies `coalesce_full_file_ranges` collapses contiguous `0..size`
    /// byte-range slices into ONE unsliced `PartitionedFile` (`range: None`)
    /// while preserving partial subsets, gapped ranges, overlapping ranges,
    /// files with `VortexAccessPlan`, and already-unsliced files untouched.
    #[test]
    fn coalesce_full_file_ranges_collapses_contiguous_and_preserves_partial_subsets() {
        use datafusion::datasource::listing::FileRange;
        use datafusion::datasource::physical_plan::FileGroup;

        let make_ranged = |path: &str, size: u64, start: i64, end: i64| {
            let mut pf = PartitionedFile::new(path, size);
            pf.range = Some(FileRange { start, end });
            pf
        };

        // 1. Contiguous 3-way split across multiple FileGroups -> collapses to 1 unsliced file.
        let full_a = make_ranged("full_a.vortex", 900, 0, 300);
        let full_b = make_ranged("full_a.vortex", 900, 300, 600);
        let full_c = make_ranged("full_a.vortex", 900, 600, 900);

        // 2. Partial genuine subset (`0..500` of `1000`) -> must NOT coalesce.
        let partial = make_ranged("partial.vortex", 1000, 0, 500);

        // 3. Gapped slices (`0..400` and `500..1000`) -> must NOT coalesce.
        let gap1 = make_ranged("gapped.vortex", 1000, 0, 400);
        let gap2 = make_ranged("gapped.vortex", 1000, 500, 1000);

        // 4. Overlapping slices (`0..600` and `400..1000`) -> must NOT coalesce.
        let ov1 = make_ranged("overlap.vortex", 1000, 0, 600);
        let ov2 = make_ranged("overlap.vortex", 1000, 400, 1000);

        // 5. Full range WITH a custom `VortexAccessPlan` -> must NOT coalesce.
        let mut with_plan = make_ranged("planned.vortex", 500, 0, 500);
        with_plan
            .extensions
            .insert(VortexAccessPlan::default().with_row_range(0..10));

        // 6. Already unsliced -> preserved untouched.
        let unsliced = PartitionedFile::new("already_unsliced.vortex", 700);

        let groups = vec![
            FileGroup::new(vec![full_a, partial, gap1, ov1]),
            FileGroup::new(vec![full_b, gap2, ov2, with_plan]),
            FileGroup::new(vec![full_c, unsliced]),
        ];

        let out = coalesce_full_file_ranges(&groups);
        let find_all = |name: &str| -> Vec<&PartitionedFile> {
            out.iter()
                .filter(|(_, f)| f.object_meta.location.as_ref() == name)
                .map(|(_, f)| f)
                .collect()
        };

        let full_out = find_all("full_a.vortex");
        assert_eq!(full_out.len(), 1, "contiguous 0..size must collapse to 1");
        assert!(
            full_out[0].range.is_none(),
            "collapsed file must have range: None"
        );

        let partial_out = find_all("partial.vortex");
        assert_eq!(partial_out.len(), 1);
        assert_eq!(partial_out[0].range, Some(FileRange { start: 0, end: 500 }));

        let gap_out = find_all("gapped.vortex");
        assert_eq!(gap_out.len(), 2, "gapped slices must remain separate");
        assert!(gap_out.iter().all(|f| f.range.is_some()));

        let ov_out = find_all("overlap.vortex");
        assert_eq!(ov_out.len(), 2, "overlapping slices must remain separate");
        assert!(ov_out.iter().all(|f| f.range.is_some()));

        let plan_out = find_all("planned.vortex");
        assert_eq!(plan_out.len(), 1);
        assert_eq!(plan_out[0].range, Some(FileRange { start: 0, end: 500 }));
        assert!(plan_out[0].extensions.get::<VortexAccessPlan>().is_some());

        let unsliced_out = find_all("already_unsliced.vortex");
        assert_eq!(unsliced_out.len(), 1);
        assert!(unsliced_out[0].range.is_none());
    }

    /// Verifies that a repartitioned `VortexTopKScanExec` whose `FileScanConfig`
    /// has contiguous `0..size` `FileRange` slices unlocks `Zoned` granule
    /// pruning (`topk_granules_pruned > 0`) and returns exact Top-K results.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repartitioned_vortex_top_k_scan_unlocks_zoned_granule_pruning() {
        use std::num::NonZeroUsize;

        use datafusion::datasource::listing::FileRange;
        use datafusion::datasource::object_store::ObjectStoreUrl;
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};
        use datafusion::physical_plan::collect;
        use datafusion::prelude::SessionConfig;
        use object_store::ObjectStoreExt as _;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjectPath;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{PrimitiveArray, StructArray};
        use vortex::array::validity::Validity;
        use vortex::dtype::FieldNames;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::layout::LayoutStrategy;
        use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
        use vortex::layout::layouts::struct_::writer::StructStrategy;
        use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};

        let session = crate::oracle::vortex_scan::oracle_vortex_session();
        // 8 zones x 512 rows = 4096 rows, ascending `ts` per zone.
        let mut ts_vals = Vec::with_capacity(4096);
        let mut payload_vals = Vec::with_capacity(4096);
        for zone in 0..8_i64 {
            for r in 0..512_i64 {
                ts_vals.push(zone * 10_000 + r);
                payload_vals.push(zone * 1_000 + r);
            }
        }
        let struct_arr = StructArray::try_new(
            FieldNames::from(["ts", "payload"]),
            vec![
                PrimitiveArray::from_iter(ts_vals).into_array(),
                PrimitiveArray::from_iter(payload_vals).into_array(),
            ],
            4096,
            Validity::NonNullable,
        )
        .expect("struct");

        let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
        let chunked_flat: Arc<dyn LayoutStrategy> =
            Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
        let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
            chunked_flat,
            Arc::clone(&flat),
            ZonedLayoutOptions {
                block_size: NonZeroUsize::new(512).expect("non-zero"),
                ..ZonedLayoutOptions::default()
            },
        ));
        let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
            zoned,
            RepartitionWriterOptions {
                block_size_minimum: 0,
                block_len_multiple: 512,
                block_size_target: None,
                canonicalize: false,
            },
        ));
        let root_strategy: Arc<dyn LayoutStrategy> =
            Arc::new(StructStrategy::new(Arc::clone(&flat), repartition));
        let mut raw = Vec::new();
        session
            .write_options()
            .with_strategy(root_strategy)
            .write(&mut raw, struct_arr.into_array().to_array_stream())
            .await
            .expect("write zoned vortex");

        let file_size = raw.len() as u64;
        let mid = i64::try_from(file_size / 2).expect("mid");
        let end = i64::try_from(file_size).expect("end");

        let store = Arc::new(InMemory::new());
        let path = "repart_topk/part-0.vortex";
        store
            .put(&ObjectPath::from(path), raw.into())
            .await
            .expect("put");

        let schema = Arc::new(arrow::datatypes::Schema::new(vec![
            arrow::datatypes::Field::new("ts", DataType::Int64, false),
            arrow::datatypes::Field::new("payload", DataType::Int64, false),
        ]));
        let vortex_source = VortexSource::new(Arc::clone(&schema).into(), session);

        // Simulate DataFusion `repartitioned(...)`: split 0..size across 2 FileGroups.
        let mut slice0 = PartitionedFile::new(path, file_size);
        slice0.range = Some(FileRange { start: 0, end: mid });
        let mut slice1 = PartitionedFile::new(path, file_size);
        slice1.range = Some(FileRange { start: mid, end });

        let fsc = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://repart-topk").expect("url"),
            Arc::new(vortex_source.clone()) as Arc<dyn FileSource>,
        )
        .with_file_groups(vec![
            FileGroup::new(vec![slice0]),
            FileGroup::new(vec![slice1]),
        ])
        .build();

        let ordering = LexOrdering::new(vec![PhysicalSortExpr {
            expr: Arc::new(Column::new("ts", 0)),
            options: SortOptions {
                descending: false,
                nulls_first: false,
            },
        }])
        .expect("ordering");

        let exec = Arc::new(
            VortexTopKScanExec::try_new(
                ordering,
                0,
                5,
                fsc,
                vortex_source,
                Arc::clone(&schema),
                None,
            )
            .expect("try_new"),
        );

        let runtime_env = Arc::new(RuntimeEnvBuilder::new().build().expect("runtime"));
        runtime_env.register_object_store(
            ObjectStoreUrl::parse("memory://repart-topk")
                .expect("url")
                .as_ref(),
            store,
        );
        let task_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(2))
                .with_runtime(runtime_env),
        );

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, task_ctx)
            .await
            .expect("collect");
        let cat = concat_batches(&schema, &batches).expect("concat");
        let ts_col = cat
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::Int64Array>()
            .expect("ts");
        assert_eq!(ts_col.values().as_ref(), &[0, 1, 2, 3, 4]);

        let metrics = exec.metrics().expect("metrics");
        let pruned = metrics
            .sum_by_name(TOPK_GRANULES_PRUNED_METRIC)
            .map_or(0, |v| v.as_usize());
        assert!(
            pruned > 0,
            "repartitioned 0..size VortexTopKScanExec must unlock Zoned granule pruning, got pruned={pruned}"
        );
    }

    /// Proves that unfiltered `ORDER BY col ASC/DESC LIMIT K` computes the exact
    /// pre-scan `max_bound` / `min_bound` cutoff, immediately drops all provably
    /// prunable granules before scheduling, coalesces surviving granules into
    /// ONE `VortexAccessPlan` per surviving file, and preserves exact ties and
    /// `NULLS FIRST` / `NULLS LAST` semantics.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zoned_unfiltered_prescan_cutoff_prunes_and_coalesces_per_file() {
        use std::num::NonZeroUsize;

        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::execution::memory_pool::UnboundedMemoryPool;
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::collect;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use object_store::{ObjectStore, ObjectStoreExt as _};
        use url::Url;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex::layout::LayoutStrategy;
        use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
        use vortex::layout::layouts::struct_::writer::StructStrategy;
        use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};
        use vortex_datafusion::VortexFormat;

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, true),
            Field::new("tie_key", DataType::Utf8, false),
            Field::new("p1", DataType::Utf8, false),
            Field::new("p2", DataType::Utf8, false),
            Field::new("p3", DataType::Int64, false),
        ]));

        // Build 2 files x 8 granules x 64 rows = 1,024 rows (16 granules total).
        // File 0:
        //   g0 [0..64):    [100..163]           (pruned ASC & DESC)
        //   g1 [64..128):  [10..73]             (survives ASC; has tie at 20 -> "z_tie")
        //   g2 [128..192): [500..563]           (pruned ASC)
        //   g3 [192..256): [20..83]             (survives ASC, non-adjacent to g1; has tie at 20 -> "a_tie")
        //   g4..g8:        [200..455]           (pruned ASC & DESC)
        // File 1:
        //   g0 [0..64):    [300..363]           (pruned ASC & DESC)
        //   g1 [64..128):  2 NULLs + [15..76]   (survives ASC + NULLS FIRST)
        //   g2..g7:        [400..499]           (pruned ASC & DESC)
        //   g7 [448..512): [600..663]           (survives DESC!)
        let mut f0_times: Vec<Option<i64>> = Vec::with_capacity(512);
        let mut f0_ties: Vec<String> = Vec::with_capacity(512);
        for g in 0..8_i64 {
            for r in 0..64_i64 {
                let val = match g {
                    0 => 100 + r,
                    1 => 10 + r,
                    2 => 500 + r,
                    3 => 20 + r,
                    _ => 200 + (g - 4) * 64 + r,
                };
                let tie = if g == 1 && val == 20 {
                    "z_tie".to_owned()
                } else if g == 3 && val == 20 {
                    "a_tie".to_owned()
                } else {
                    format!("f0-g{g}-r{r:02}")
                };
                f0_times.push(Some(val));
                f0_ties.push(tie);
            }
        }

        let mut f1_times: Vec<Option<i64>> = Vec::with_capacity(512);
        let mut f1_ties: Vec<String> = Vec::with_capacity(512);
        for g in 0..8_i64 {
            for r in 0..64_i64 {
                let val = match g {
                    0 => Some(300 + r),
                    1 if r < 2 => None,
                    1 => Some(15 + (r - 2)),
                    7 => Some(600 + r),
                    _ => Some(400 + (g - 2) * 20 + r / 4),
                };
                f1_times.push(val);
                f1_ties.push(format!("f1-g{g}-r{r:02}"));
            }
        }

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let mut raw_morsels = Vec::new();
        for (idx, (times, ties)) in [(f0_times, f0_ties), (f1_times, f1_ties)]
            .into_iter()
            .enumerate()
        {
            let n = times.len();
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(times)),
                    Arc::new(StringArray::from(ties)),
                    Arc::new(StringArray::from(vec![format!("p1-{idx}"); n])),
                    Arc::new(StringArray::from(vec![format!("p2-{idx}"); n])),
                    Arc::new(Int64Array::from(vec![i64::try_from(idx).expect("idx"); n])),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");

            let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
            let chunked_flat: Arc<dyn LayoutStrategy> =
                Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
            let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
                chunked_flat,
                Arc::clone(&flat),
                ZonedLayoutOptions {
                    block_size: NonZeroUsize::new(64).expect("nonzero"),
                    ..ZonedLayoutOptions::default()
                },
            ));
            let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
                zoned,
                RepartitionWriterOptions {
                    block_size_minimum: 0,
                    block_len_multiple: 64,
                    block_size_target: None,
                    canonicalize: false,
                },
            ));
            let root_strategy: Arc<dyn LayoutStrategy> =
                Arc::new(StructStrategy::new(Arc::clone(&flat), repartition));

            let path = ObjPath::from(format!("prescan_topk/part-{idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open writer");
            session
                .write_options()
                .with_strategy(root_strategy)
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown writer");

            let meta = store.head(&path).await.expect("head");
            raw_morsels.push(TopKMorsel {
                group_idx: 0,
                file: PartitionedFile::from(meta),
                file_idx: u32::try_from(idx).expect("file_idx"),
                granule_stats: None,
                ordered_prunable: false,
                granule_count: 1,
            });
        }

        let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
        let cancel = CancellationToken::new();

        // 1. Direct verification of ASC NULLS LAST pre-scan cutoff + per-file coalescing.
        let mut sched_res = FusedReservation::new("test_prescan_asc", &pool);
        let (asc_morsels, _owned, asc_pre_pruned) = try_expand_zoned_granule_morsels(
            &raw_morsels,
            &session,
            &store,
            "event_time",
            &DataType::Int64,
            SortOptions {
                descending: false,
                nulls_first: false,
            },
            5,
            false,
            0,
            &mut sched_res,
            None,
            &cancel,
        )
        .await
        .expect("expand asc")
        .expect("zoned asc morsels");
        // Only f0 g1 [64..128), f0 g3 [192..256), and f1 g1 [64..128) survive -> 13 pruned!
        assert_eq!(
            asc_pre_pruned, 13,
            "expected 13 of 16 granules pre-pruned by ASC max_bound cutoff"
        );
        // Surviving granules coalesce into ONE `VortexAccessPlan` per surviving file (2 total).
        assert_eq!(
            asc_morsels.len(),
            2,
            "expected surviving granules coalesced into 1 morsel per surviving file"
        );
        let f0_morsel = asc_morsels
            .iter()
            .find(|m| m.file_idx == 0)
            .expect("file 0 morsel");
        let f0_ranges = f0_morsel
            .file
            .extensions
            .get::<VortexAccessPlan>()
            .and_then(VortexAccessPlan::row_ranges)
            .expect("file 0 row ranges");
        assert_eq!(
            f0_ranges,
            &[64..128, 192..256],
            "file 0 single VortexAccessPlan must contain only surviving granules"
        );

        // 2. Direct verification of DESC NULLS LAST: only f1 g7 [448..512) survives!
        let mut sched_res_desc = FusedReservation::new("test_prescan_desc", &pool);
        let (desc_morsels, _owned, desc_pre_pruned) = try_expand_zoned_granule_morsels(
            &raw_morsels,
            &session,
            &store,
            "event_time",
            &DataType::Int64,
            SortOptions {
                descending: true,
                nulls_first: false,
            },
            5,
            false,
            0,
            &mut sched_res_desc,
            None,
            &cancel,
        )
        .await
        .expect("expand desc")
        .expect("zoned desc morsels");
        assert_eq!(desc_pre_pruned, 15, "only f1 g7 survives DESC cutoff=600");
        assert_eq!(desc_morsels.len(), 1, "only 1 file survives DESC");
        assert_eq!(desc_morsels[0].file_idx, 1);
        assert_eq!(
            desc_morsels[0]
                .file
                .extensions
                .get::<VortexAccessPlan>()
                .and_then(VortexAccessPlan::row_ranges),
            Some(std::slice::from_ref(&(448..512)))
        );

        // 3. Direct verification of ASC NULLS FIRST LIMIT 2: f1 g1 has 2 NULLs -> cutoff = Null!
        let mut sched_res_nf = FusedReservation::new("test_prescan_nf", &pool);
        let (nf_morsels, _owned, nf_pre_pruned) = try_expand_zoned_granule_morsels(
            &raw_morsels,
            &session,
            &store,
            "event_time",
            &DataType::Int64,
            SortOptions {
                descending: false,
                nulls_first: true,
            },
            2,
            false,
            0,
            &mut sched_res_nf,
            None,
            &cancel,
        )
        .await
        .expect("expand nf")
        .expect("zoned nf morsels");
        assert_eq!(
            nf_pre_pruned, 15,
            "all 15 non-null granules must be pre-pruned when 2 NULLs satisfy NULLS FIRST LIMIT 2"
        );
        assert_eq!(nf_morsels.len(), 1);
        assert_eq!(nf_morsels[0].file_idx, 1);

        // 4. End-to-end SQL parity across ASC/DESC and NULLS FIRST/LAST (including ties).
        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://topk-prescan/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url =
            ListingTableUrl::parse("memory://topk-prescan/prescan_topk/").expect("table url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        for (label, sql) in [
            (
                "asc_nulls_last_tie",
                "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time ASC NULLS LAST, tie_key ASC LIMIT 18",
            ),
            (
                "asc_nulls_first",
                "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time ASC NULLS FIRST, tie_key ASC LIMIT 5",
            ),
            (
                "desc_nulls_last",
                "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time DESC NULLS LAST, tie_key ASC LIMIT 5",
            ),
            (
                "desc_nulls_first",
                "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time DESC NULLS FIRST, tie_key ASC LIMIT 5",
            ),
        ] {
            let baseline = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let plan_for_fuse = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
            let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");

            let out_schema = fused.schema();
            let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
            let fused_batches = collect(Arc::clone(&fused), ctx.task_ctx())
                .await
                .expect("fused");
            let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
            let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
            assert_eq!(fused_cat, base_cat, "{label}: exact Top-K parity mismatch");

            let metrics = topk_exec.metrics().expect("metrics");
            let pruned = metrics
                .sum_by_name(TOPK_GRANULES_PRUNED_METRIC)
                .map_or(0, |v| v.as_usize());
            let claimed = metrics
                .sum_by_name(TOPK_GRANULES_CLAIMED_METRIC)
                .map_or(0, |v| v.as_usize());
            assert!(
                pruned >= 13,
                "{label}: expected >= 13 pruned granules, got {pruned}"
            );
            assert!(
                claimed <= 2,
                "{label}: expected at most 1 scan open per surviving file (<= 2), got claimed={claimed}"
            );
        }
    }

    /// Proves that filtered `ORDER BY col LIMIT K` (`predicate.is_some()`) does
    /// NOT apply the unfiltered `max_bound` pre-scan cutoff (preserving winning
    /// rows in late high-key granules) and batches granules into multi-granule
    /// per-file waves instead of emitting one `open_scan_batches` per granule.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zoned_filtered_top_k_skips_unfiltered_cutoff_and_batches_into_waves() {
        use std::num::NonZeroUsize;

        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::execution::memory_pool::UnboundedMemoryPool;
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::collect;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use object_store::{ObjectStore, ObjectStoreExt as _};
        use url::Url;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex::layout::LayoutStrategy;
        use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
        use vortex::layout::layouts::struct_::writer::StructStrategy;
        use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};
        use vortex_datafusion::VortexFormat;

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("tag", DataType::Utf8, false),
            Field::new("p1", DataType::Utf8, false),
            Field::new("p2", DataType::Utf8, false),
        ]));

        // 2 files x 40 granules x 16 rows = 1,280 rows (80 granules total).
        // Granules 0..39 have low event_time and tag="miss".
        // Only granule 39 (highest event_time!) has tag="hit" — an unfiltered
        // max_bound cutoff would wrongly drop granule 39!
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let mut raw_morsels = Vec::new();
        for file_idx in 0..2_i64 {
            let mut times = Vec::with_capacity(640);
            let mut tags = Vec::with_capacity(640);
            let mut p1s = Vec::with_capacity(640);
            let mut p2s = Vec::with_capacity(640);
            for g in 0..40_i64 {
                for r in 0..16_i64 {
                    if g == 39 {
                        times.push(100_000 + file_idx * 100 + r);
                        tags.push("hit".to_owned());
                    } else {
                        times.push(g * 100 + file_idx * 50 + r);
                        tags.push("miss".to_owned());
                    }
                    p1s.push(format!("p1-{file_idx}-{g}-{r}"));
                    p2s.push(format!("p2-{file_idx}-{g}-{r}"));
                }
            }
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(times)),
                    Arc::new(StringArray::from(tags)),
                    Arc::new(StringArray::from(p1s)),
                    Arc::new(StringArray::from(p2s)),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");

            let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
            let chunked_flat: Arc<dyn LayoutStrategy> =
                Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
            let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
                chunked_flat,
                Arc::clone(&flat),
                ZonedLayoutOptions {
                    block_size: NonZeroUsize::new(16).expect("nonzero"),
                    ..ZonedLayoutOptions::default()
                },
            ));
            let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
                zoned,
                RepartitionWriterOptions {
                    block_size_minimum: 0,
                    block_len_multiple: 16,
                    block_size_target: None,
                    canonicalize: false,
                },
            ));
            let root_strategy: Arc<dyn LayoutStrategy> =
                Arc::new(StructStrategy::new(Arc::clone(&flat), repartition));

            let path = ObjPath::from(format!("filtered_waves/part-{file_idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open writer");
            session
                .write_options()
                .with_strategy(root_strategy)
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown writer");

            let meta = store.head(&path).await.expect("head");
            raw_morsels.push(TopKMorsel {
                group_idx: 0,
                file: PartitionedFile::from(meta),
                file_idx: u32::try_from(file_idx).expect("file_idx"),
                granule_stats: None,
                ordered_prunable: false,
                granule_count: 1,
            });
        }

        // 1. Direct verification: `has_predicate = true` skips unfiltered cutoff
        //    (`pre_pruned == 0`), preserves all 80 granules, and batches them
        //    into far fewer than 80 per-file wave morsels with monotone bounds.
        let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
        let cancel = CancellationToken::new();
        let asc_opts = SortOptions {
            descending: false,
            nulls_first: false,
        };
        let mut sched_res = FusedReservation::new("test_filtered_waves", &pool);
        let (wave_morsels, _owned, pre_pruned) = try_expand_zoned_granule_morsels(
            &raw_morsels,
            &session,
            &store,
            "event_time",
            &DataType::Int64,
            asc_opts,
            5,
            true,
            0,
            &mut sched_res,
            None,
            &cancel,
        )
        .await
        .expect("expand filtered")
        .expect("filtered wave morsels");

        assert_eq!(
            pre_pruned, 0,
            "filtered query must NOT apply unfiltered max_bound pre-scan cutoff"
        );
        let total_covered_granules: usize = wave_morsels.iter().map(|m| m.granule_count).sum();
        assert_eq!(
            total_covered_granules, 80,
            "all 80 granules must be preserved in filtered waves"
        );
        assert!(
            wave_morsels.len() <= 6,
            "80 granules across 2 files must batch into <= 6 per-file wave morsels, got {}",
            wave_morsels.len()
        );
        // Verify strict monotonicity of wave `best_possible` bounds.
        let mut prev_best: Option<SortVal> = None;
        for m in &wave_morsels {
            assert!(
                m.ordered_prunable,
                "every wave morsel must be ordered_prunable"
            );
            let best = granule_best_possible_value(
                m.granule_stats.as_ref().expect("wave granule_stats"),
                &DataType::Int64,
                asc_opts,
            )
            .expect("wave best_possible");
            if let Some(ref pb) = prev_best {
                assert_ne!(
                    best.cmp_with(pb, asc_opts),
                    Ordering::Less,
                    "wave morsel best_possible must be monotonically non-decreasing"
                );
            }
            prev_best = Some(best);
        }

        // 2. End-to-end SQL execution with pushed filter `WHERE tag = 'hit'`.
        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://topk-filtered-waves/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://topk-filtered-waves/filtered_waves/")
            .expect("table url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let sql = "SELECT event_time, tag, p1, p2 FROM t WHERE tag = 'hit' ORDER BY event_time ASC LIMIT 5";
        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let plan_for_fuse = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
        let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");

        let out_schema = fused.schema();
        let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
        let fused_batches = collect(Arc::clone(&fused), ctx.task_ctx())
            .await
            .expect("fused");
        let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
        let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
        assert_eq!(
            fused_cat, base_cat,
            "filtered Top-K must return exact rows from late high-key granule 39"
        );
        assert_eq!(fused_cat.num_rows(), 5);

        let claimed = topk_exec
            .metrics()
            .and_then(|m| m.sum_by_name(TOPK_GRANULES_CLAIMED_METRIC))
            .map_or(0, |v| v.as_usize());
        assert!(
            claimed <= 6,
            "filtered 80-granule scan must open <= 6 per-file waves instead of 80 granules, got claimed={claimed}"
        );
    }

    /// Verifies filtered Top-K closure (`Q23`–`Q26` contract) across:
    /// - early waves with zero predicate matches followed by better winners in later files,
    /// - equal boundary leading keys (`Ordering::Equal` ties NEVER pruned),
    /// - `NULL` leading keys under both `NULLS FIRST` and `NULLS LAST`,
    /// - `OFFSET` + `LIMIT`,
    /// - multi-column `Q26`-shaped ordering (`ORDER BY event_time, search_phrase`),
    /// - and monotonic dynamic bound expression construction + cross-worker partial arming.
    #[tokio::test]
    async fn filtered_top_k_dynamic_bound_closure_waves_ties_nulls_and_multi_col() {
        use std::num::NonZeroUsize;

        use arrow::array::{Int64Array, StringViewArray};
        use arrow::datatypes::{Field, Schema};
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::physical_plan::collect;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use url::Url;
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::io::object_store::ObjectStoreWrite;
        use vortex::layout::LayoutStrategy;
        use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
        use vortex::layout::layouts::struct_::writer::StructStrategy;
        use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};
        use vortex_datafusion::VortexFormat;

        // 1. Direct verification of `build_dynamic_bound_expr`: ties (<=/>=),
        //    NULLS FIRST (OR IS NULL / IS NULL), NULLS LAST, and Float NaN skip.
        let col_expr: Arc<dyn PhysicalExpr> = Arc::new(Column::new("event_time", 0));
        let asc_nl = build_dynamic_bound_expr(
            &col_expr,
            &SortVal::I64(42),
            &DataType::Int64,
            SortOptions {
                descending: false,
                nulls_first: false,
            },
            true,
        )
        .expect("ASC NULLS LAST bound");
        assert!(format!("{asc_nl}").contains("<="), "got {asc_nl}");
        assert!(!format!("{asc_nl}").contains("IS NULL"), "got {asc_nl}");

        let asc_nf = build_dynamic_bound_expr(
            &col_expr,
            &SortVal::I64(42),
            &DataType::Int64,
            SortOptions {
                descending: false,
                nulls_first: true,
            },
            true,
        )
        .expect("ASC NULLS FIRST nullable bound");
        assert!(format!("{asc_nf}").contains("<="), "got {asc_nf}");
        assert!(format!("{asc_nf}").contains("IS NULL"), "got {asc_nf}");

        let null_nf = build_dynamic_bound_expr(
            &col_expr,
            &SortVal::Null,
            &DataType::Int64,
            SortOptions {
                descending: false,
                nulls_first: true,
            },
            true,
        )
        .expect("NULLS FIRST with Null bound must yield IS NULL");
        assert!(format!("{null_nf}").contains("IS NULL"), "got {null_nf}");

        assert!(
            build_dynamic_bound_expr(
                &col_expr,
                &SortVal::Null,
                &DataType::Int64,
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
                true,
            )
            .is_none(),
            "NULLS LAST with Null worst cannot prune"
        );
        assert!(
            build_dynamic_bound_expr(
                &col_expr,
                &SortVal::F64(1.0),
                &DataType::Float64,
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
                true,
            )
            .is_none(),
            "Float64 skips dynamic SQL bound to preserve total_cmp NaN semantics"
        );

        // 2. Direct verification of memory-governed cross-worker partial arming
        //    on `SharedTopKBound` (verifying both arming and pool release).
        let partials_pool: Arc<dyn MemoryPool> =
            Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
        let mut partials_res = FusedReservation::new("test_shared_bound_partials", &partials_pool);
        partials_res
            .sync_exact(16 * size_of::<SortVal>())
            .expect("reserve partials");
        let shared = SharedTopKBound {
            primary_opts: SortOptions {
                descending: false,
                nulls_first: false,
            },
            primary_dt: DataType::Int64,
            primary_nullable: true,
            heap_limit: 4,
            track_cross_worker: true,
            armed: AtomicBool::new(false),
            dynamic_filter: None,
            worst_primary: Mutex::new(None),
            worker_partials: Mutex::new(Some(CrossWorkerPartials {
                slots: vec![Vec::with_capacity(4), Vec::with_capacity(4)],
                combined: Vec::with_capacity(8),
                _reservation: partials_res,
            })),
        };
        let mut h0 = BinaryHeap::new();
        let mut h1 = BinaryHeap::new();
        let make_entry = |v: i64, r: u64| HeapEntry {
            keys: vec![SortVal::I64(v)],
            options: Arc::from([SortOptions {
                descending: false,
                nulls_first: false,
            }]),
            file_idx: 0,
            row_idx: r,
        };
        h0.push(make_entry(100, 1));
        h0.push(make_entry(300, 2));
        shared.report_worker_partial(0, &h0);
        assert!(
            shared.current_worst().is_none(),
            "2 < 4 matches must not arm bound yet"
        );
        h1.push(make_entry(200, 3));
        h1.push(make_entry(400, 4));
        shared.report_worker_partial(1, &h1);
        assert_eq!(
            shared.current_worst(),
            Some(SortVal::I64(400)),
            "combined 4 matches across 2 workers must immediately arm 4th bound"
        );
        assert_eq!(
            partials_pool.reserved(),
            0,
            "partial-tracking reservation must be released immediately after arming"
        );

        // 3. End-to-end multi-file Zoned Vortex test:
        //    - File 0: early granules have NO matches (`search_phrase = ""`), late
        //      granules have matches with ties at `event_time = 200` and NULLs.
        //    - File 1: overlaps File 0 and holds BETTER winners (`event_time = 50`,
        //      ties at `event_time = 200` with lexicographically smaller `search_phrase`).
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, true),
            Field::new("search_phrase", DataType::Utf8View, false),
            Field::new("p1", DataType::Int64, false),
            Field::new("p2", DataType::Int64, false),
        ]));

        let num_granules = 12usize;
        let granule_rows = 64usize;
        let total_rows = num_granules * granule_rows;
        for file_idx in 0usize..2 {
            let mut event_times: Vec<Option<i64>> = Vec::with_capacity(total_rows);
            let mut phrases: Vec<String> = Vec::with_capacity(total_rows);
            let mut p1s: Vec<i64> = Vec::with_capacity(total_rows);
            let mut p2s: Vec<i64> = Vec::with_capacity(total_rows);
            for g in 0..num_granules {
                for r in 0..granule_rows {
                    let gid = i64::try_from(g).expect("g");
                    let rid = i64::try_from(r).expect("r");
                    let (et, phrase) = if file_idx == 0 {
                        if g < 4 {
                            // Early wave: very small event_time, but predicate misses!
                            (Some(10 + gid * 5 + (rid % 3)), String::new())
                        } else if g == 4 && r < 2 {
                            (None, format!("null_f0_{r}"))
                        } else if g == 6 && r < 4 {
                            // Equal boundary ties at event_time = 200 with larger search_phrase.
                            (Some(200), format!("z_tie_{r}"))
                        } else {
                            (Some(500 + gid * 100 + rid), format!("late_f0_{g}_{r}"))
                        }
                    } else if g == 0 && r < 3 {
                        // Better winners in file 1!
                        (Some(50 + rid * 10), format!("early_f1_{r}"))
                    } else if g == 5 && r < 4 {
                        // Equal boundary ties at event_time = 200 with smaller search_phrase.
                        (Some(200), format!("a_tie_{r}"))
                    } else if g == 7 && r == 0 {
                        (None, "null_f1_0".to_owned())
                    } else {
                        (Some(600 + gid * 100 + rid), String::new())
                    };
                    event_times.push(et);
                    phrases.push(phrase);
                    p1s.push(gid * 1000 + rid);
                    p2s.push(i64::try_from(file_idx).expect("f") * 10_000 + rid);
                }
            }
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(event_times)),
                    Arc::new(StringViewArray::from(
                        phrases.iter().map(String::as_str).collect::<Vec<_>>(),
                    )),
                    Arc::new(Int64Array::from(p1s)),
                    Arc::new(Int64Array::from(p2s)),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
            let chunked_flat: Arc<dyn LayoutStrategy> =
                Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
            let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
                chunked_flat,
                Arc::clone(&flat),
                ZonedLayoutOptions {
                    block_size: NonZeroUsize::new(granule_rows).expect("nonzero"),
                    ..ZonedLayoutOptions::default()
                },
            ));
            let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
                zoned,
                RepartitionWriterOptions {
                    block_size_minimum: 0,
                    block_len_multiple: granule_rows,
                    block_size_target: None,
                    canonicalize: false,
                },
            ));
            let root_strategy: Arc<dyn LayoutStrategy> =
                Arc::new(StructStrategy::new(Arc::clone(&flat), repartition));
            let path = ObjPath::from(format!("e2_closure/part-{file_idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open writer");
            session
                .write_options()
                .with_strategy(root_strategy)
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown writer");
        }

        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://topk-e2-closure/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url =
            ListingTableUrl::parse("memory://topk-e2-closure/e2_closure/").expect("table url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        for (label, sql) in [
            (
                "q26_multi_col_ties_and_late_winners",
                "SELECT event_time, search_phrase, p1, p2 FROM t WHERE search_phrase <> '' ORDER BY event_time ASC NULLS LAST, search_phrase ASC LIMIT 6",
            ),
            (
                "q26_offset_across_tie_boundary",
                "SELECT event_time, search_phrase, p1, p2 FROM t WHERE search_phrase <> '' ORDER BY event_time ASC NULLS LAST, search_phrase ASC LIMIT 4 OFFSET 3",
            ),
            (
                "filtered_nulls_first",
                "SELECT event_time, search_phrase, p1, p2 FROM t WHERE search_phrase <> '' ORDER BY event_time ASC NULLS FIRST, search_phrase ASC LIMIT 5",
            ),
            (
                "filtered_desc_nulls_last",
                "SELECT event_time, search_phrase, p1, p2 FROM t WHERE search_phrase <> '' ORDER BY event_time DESC NULLS LAST, search_phrase DESC LIMIT 5",
            ),
        ] {
            let baseline = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let plan_for_fuse = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
            assert!(
                find_top_k_exec(&fused).is_some(),
                "{label}: expected VortexTopKScanExec"
            );
            let out_schema = fused.schema();
            let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
            let fused_batches = collect(fused, ctx.task_ctx()).await.expect("fused");
            let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
            let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
            assert_eq!(
                fused_cat, base_cat,
                "{label}: filtered Top-K parity mismatch"
            );
        }
    }

    /// Verifies that Phase 2 coalesces winner reads per winning file, reuses
    /// Phase-1 opened `VortexFile` handles and `ScanCache` with zero redundant
    /// file opens (`files_opened` never double-opens winning files and
    /// `scans_built` is minimal), projects zero payload columns in Phase 1,
    /// preserves exact tie/NULL/OFFSET SQL parity vs DataFusion (including the
    /// single-batch identity-order fast path), refuses tight-pool OOM cleanly,
    /// and settles `pool.reserved() == 0`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn topk_phase2_coalesces_winner_reads_and_reuses_open_files() {
        use arrow::array::{Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::file::WriteOptionsSessionExt as _;

        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, true),
            Field::new("tie_key", DataType::Int64, true),
            Field::new("payload_text", DataType::Utf8, false),
            Field::new("payload_id", DataType::Int64, false),
        ]));
        let store: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

        // Write 4 multi-granule Vortex files (256 rows each = 1024 rows total)
        // with deterministic ties, NULLs, and wide non-sort payload strings:
        // - file 0 has the earliest 4 distinct rows (0..4) in ascending row order
        //   plus ties at event_time=100 and NULLs.
        // - file 1 has ties at event_time=100 (interleaving with file 0) and mid keys.
        // - files 2 & 3 have higher keys plus NULLs and highest DESC keys.
        let num_files = 4usize;
        for file_idx in 0..4_i64 {
            let mut event_times: Vec<Option<i64>> = Vec::with_capacity(256);
            let mut tie_keys: Vec<Option<i64>> = Vec::with_capacity(256);
            let mut payloads: Vec<String> = Vec::with_capacity(256);
            let mut ids: Vec<i64> = Vec::with_capacity(256);

            for row in 0..256_i64 {
                let global_id = file_idx * 1000 + row;
                let (et, tk) = match (file_idx, row) {
                    // File 0 rows 0..4: strict ascending unique winners for single-batch identity path.
                    (0, 0..=3) => (Some(row * 10), Some(row)),
                    // Ties across file 0 and file 1 at event_time = 100.
                    (0, 10..=15) => (Some(100), Some(row * 2)),
                    (1, 10..=15) => (Some(100), Some(row * 2 + 1)),
                    // NULL event_time rows across files 0 and 2.
                    (0 | 2, 20..=21) => (None, Some(global_id)),
                    // High DESC winners across files 2 and 3.
                    (2, 240..=244) => (Some(900_000 + row * 2), Some(global_id)),
                    (3, 240..=244) => (Some(900_000 + row * 2 + 1), Some(global_id)),
                    _ => (Some(10_000 + file_idx * 1000 + row), Some(row % 17)),
                };
                event_times.push(et);
                tie_keys.push(tk);
                payloads.push(format!(
                    "wide-payload-f{file_idx}-r{row:03}-{}",
                    "x".repeat(128)
                ));
                ids.push(global_id);
            }

            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(event_times)),
                    Arc::new(Int64Array::from(tie_keys)),
                    Arc::new(StringArray::from(payloads)),
                    Arc::new(Int64Array::from(ids)),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = object_store::path::Path::from(format!("topk_j4/part-{file_idx}.vortex"));
            let mut writer =
                vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&store), &path)
                    .await
                    .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown");
        }

        let make_ctx = |pool: Arc<dyn MemoryPool>, target_partitions: usize| {
            let runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .with_memory_pool(pool)
                .build_arc()
                .expect("runtime");
            runtime.register_object_store(
                &url::Url::parse("memory://topk-j4/").expect("url"),
                Arc::clone(&store),
            );
            let ctx = datafusion::prelude::SessionContext::new_with_config_rt(
                datafusion::prelude::SessionConfig::new().with_target_partitions(target_partitions),
                runtime,
            );
            let format = Arc::new(vortex_datafusion::VortexFormat::new(session.clone()));
            let opts = datafusion::datasource::listing::ListingOptions::new(format)
                .with_file_extension(".vortex");
            let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
                "memory://topk-j4/topk_j4/",
            )
            .expect("url");
            let table = Arc::new(
                datafusion::datasource::listing::ListingTable::try_new(
                    datafusion::datasource::listing::ListingTableConfig::new(table_url)
                        .with_listing_options(opts)
                        .with_schema(Arc::clone(&schema)),
                )
                .expect("table"),
            );
            ctx.register_table("t", table).expect("register");
            ctx
        };

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;

        // 1. SQL parity across multi-file ties, NULLS FIRST/LAST, OFFSET, and
        //    single-file identity-order winners + metric assertions.
        for (label, sql, expected_limit, expected_sort_cols) in [
            (
                "multi_file_ties_and_offset",
                "SELECT event_time, tie_key, payload_text, payload_id FROM t ORDER BY event_time ASC NULLS LAST, tie_key ASC LIMIT 8 OFFSET 3",
                8_usize,
                2_usize,
            ),
            (
                "single_file_identity_fast_path",
                "SELECT event_time, tie_key, payload_text, payload_id FROM t ORDER BY event_time ASC NULLS LAST, tie_key ASC LIMIT 4",
                4_usize,
                2_usize,
            ),
            (
                "nulls_first_ties",
                "SELECT event_time, tie_key, payload_text, payload_id FROM t ORDER BY event_time ASC NULLS FIRST, tie_key ASC LIMIT 6",
                6_usize,
                2_usize,
            ),
            (
                "desc_nulls_last_offset",
                "SELECT event_time, tie_key, payload_text, payload_id FROM t ORDER BY event_time DESC NULLS LAST, tie_key DESC LIMIT 5 OFFSET 2",
                5_usize,
                2_usize,
            ),
        ] {
            let pool: Arc<dyn MemoryPool> = Arc::new(
                datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
            );
            let ctx = make_ctx(Arc::clone(&pool), 2);
            let baseline = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let plan_for_fuse = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
            let topk = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");

            // Phase 1 must project ONLY sort columns (zero payload columns).
            assert_eq!(
                topk.spec.narrow_types.len(),
                expected_sort_cols,
                "{label}: Phase 1 must project zero payload columns"
            );
            assert!(
                !topk.skips_phase2(),
                "{label}: wide payload query must use Phase 2 late gather"
            );

            let out_schema = fused.schema();
            let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
            let fused_batches = collect(Arc::clone(&fused), ctx.task_ctx())
                .await
                .expect("fused");
            let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
            let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
            assert_eq!(fused_cat, base_cat, "{label}: Top-K SQL parity mismatch");

            let gathered = metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC)
                .expect("payload rows gathered metric");
            assert!(
                gathered > 0 && gathered <= expected_limit,
                "{label}: Phase 2 must gather <= limit ({expected_limit}) rows, got {gathered}"
            );
            assert_eq!(
                metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
                Some(gathered),
                "{label}: Phase 2 selection count must match gathered rows"
            );

            let files_opened = metric_count(topk, FILES_OPENED_METRIC).expect("files_opened");
            assert!(
                files_opened > 0 && files_opened <= num_files,
                "{label}: files_opened ({files_opened}) must not double-open winning files (num_files={num_files})"
            );
            let scans_built = metric_count(topk, SCANS_BUILT_METRIC).expect("scans_built");
            assert!(
                scans_built <= num_files * 2,
                "{label}: scans_built ({scans_built}) must be minimal (<= 1 Phase-1 scan + 1 coalesced Phase-2 gather per file)"
            );
            assert_eq!(
                pool.reserved(),
                0,
                "{label}: MemoryPool must settle to 0 after execution"
            );
        }

        // 2. Tight-pool OOM refusal in Phase 2 settles cleanly to 0 with zero
        //    materialized payload rows.
        let tight_pool = Arc::new(crate::oracle::fused::test_support::PeakTrackingPool::new(
            Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
                16 * 1024,
            )),
        ));
        let tight_ctx = make_ctx(Arc::clone(&tight_pool) as Arc<dyn MemoryPool>, 2);
        let tight_plan = tight_ctx
            .sql("SELECT event_time, tie_key, payload_text, payload_id FROM t ORDER BY event_time ASC NULLS LAST, tie_key ASC LIMIT 8 OFFSET 3")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let tight_fused = super::super::planner::fuse_vortex_plans(tight_plan);
        let tight_res = collect(Arc::clone(&tight_fused), tight_ctx.task_ctx()).await;
        assert!(
            matches!(
                tight_res,
                Err(DataFusionError::ResourcesExhausted(ref msg))
                    if msg.contains("VortexTopKScanExec")
            ),
            "tight-pool query must refuse with ResourcesExhausted, got {tight_res:?}"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "MemoryPool must settle to 0 after tight-pool OOM refusal"
        );
    }
}
