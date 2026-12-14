//! Exact `COUNT(DISTINCT)` combined with ordinary aggregate riders
//! (`SUM`, `COUNT(*)`, `COUNT(col)`, `AVG`, `MIN`, `MAX`) for `oracle/fused/`.
//!
//! Architecture:
//! - Every selected row—including repeated `(group, distinct_key)` pairs and
//!   rows whose `distinct_key` is SQL `NULL`—updates the group's ordinary rider
//!   accumulators and registers the group in the radix partition so groups with
//!   only `NULL` distinct keys are always preserved with distinct count `0`.
//! - Non-null `(group_key, distinct_val)` pairs enter an isolated per-distinct
//!   [`DistinctWorkerStream`] with 1-register consecutive-run dedup and
//!   SWWC burst staging routed by `PartitionPlan::partition_for_hash(group_hash)`,
//!   landing in the exact same radix partition as the group's rider rows.
//! - Supports both `Single` and `Partial -> Final` execution (including `AVG`
//!   riders), multiple independent `COUNT(DISTINCT)` domains, integer/string/
//!   binary and dictionary-encoded keys, full [`TrackedReservation`] memory
//!   accounting with clean release on OOM/drop, and optional
//!   [`FUSED_DISTINCT_RIDER_ROWS_METRIC`] diagnostics.

#[cfg(test)]
use std::cell::Cell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryBuilder, BinaryViewArray, BinaryViewBuilder, Date32Array,
    Date64Array, Float32Array, Float64Array, Int8Array, Int16Array, Int32Array, Int64Array,
    LargeBinaryArray, LargeBinaryBuilder, LargeStringArray, LargeStringBuilder, ListBuilder,
    PrimitiveArray, RecordBatch, StringArray, StringBuilder, StringViewArray, StringViewBuilder,
    TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow::datatypes::{
    DataType, Date32Type, Date64Type, Field, Int8Type, Int16Type, Int32Type, Int64Type, Schema,
    SchemaRef, TimeUnit, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use datafusion::physical_plan::metrics::Count;
use tokio_util::sync::CancellationToken;
use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
use vortex::mask::Mask;

use crate::oracle::hash_partition::{
    PartitionPlan, SUB_SPLIT_STEP_BITS, SubSplitFilter, T1_DEFAULT_BYTES,
};
use crate::oracle::vortex_engine::vector::resolve_arrow_dict_entry;
use crate::storage::CachedDecodedVarBinView;
use crate::storage::file_cache::{FlatDict, RetainedFlatDict};

use super::memory::{
    CancelOnDropGuard, FusedReservation, MergePhaseGrant, OwnerRegionShare,
    estimate_flat_tag_table_bytes,
};
pub(crate) use super::merge::DistinctTopKSpec;
use super::merge::owner_runs::{
    DictOwnerRunCache, DictOwnerRuns, OWNER_RUN_PARTITIONS, OWNER_RUN_SUB_BUCKETS, OwnerRunKey,
};
use super::merge::table::MergeTable;
use super::merge::{
    ArenaStr, BYTE_HASHER_SEED, BoundedTopKHeap, ByteArena, DistinctTopKOrderBy, FusedGroupKey,
    GroupReservations, IngestReservationPool, Int32GroupKey, Int64GroupKey, MergeGroupKey,
    MergedGroup, NULL_KEY_HASH, PartitionMergeContext, RiderChunk, RiderKind, RiderState,
    TrackedReservation, flat_tag_table_next_growth_peak, merge_partition, merged_groups_bytes,
    mix_u64, release_rider_list, table_hash, vec_growth_bytes_for,
};
use super::spec::AggregateOutputMode;

/// Test-only helper deriving an immutable [`OwnerRegionShare`] via
/// [`acquire_distinct_merge_grant`] and releasing the probe grant so test
/// [`TrackedReservation`]s do not double-charge.
#[cfg(test)]
fn test_owner_share(pool: &Arc<dyn MemoryPool>, active_owners: usize) -> OwnerRegionShare {
    let mut grant = acquire_distinct_merge_grant(pool, "test_owner_share", active_owners, None)
        .expect("test owner share grant");
    let share = grant.owner_share();
    grant.release_grant();
    share
}

/// Pinned DataFusion `MetricValue::Count` name for selected rows consumed by
/// fused `COUNT(DISTINCT)` + rider state when work diagnostics are enabled.
pub(crate) const FUSED_DISTINCT_RIDER_ROWS_METRIC: &str = "fused_distinct_rider_rows";

/// Gives fanout fixtures a real capacity boundary below their distinct count.
#[cfg(test)]
pub(super) fn bounded_test_share(pool: &Arc<dyn MemoryPool>, bytes: usize) -> OwnerRegionShare {
    let share = test_owner_share(pool, 1);
    share.remaining(share.bytes().saturating_sub(bytes))
}

/// SWWC burst width per distinct radix partition.
const DISTINCT_SWWC_BURST: usize = 4;

/// Each exhausted route exposes one independent leaf per child prefix.
pub const OWNER_CHILDREN: usize = 1 << SUB_SPLIT_STEP_BITS;

/// Acquires a [`MergePhaseGrant`] for a distinct merge phase, capping working
/// set admission to at most half of currently available finite pool headroom
/// (and `requested_working_bytes`, when provided) without double-deducting
/// bytes already reserved on `pool`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if pool admission fails.
fn acquire_distinct_merge_grant(
    pool: &Arc<dyn MemoryPool>,
    name: impl Into<String>,
    active_owners: usize,
    requested_working_bytes: Option<usize>,
) -> DataFusionResult<MergePhaseGrant> {
    let effective_requested = match pool.memory_limit() {
        datafusion::execution::memory_pool::MemoryLimit::Finite(limit) => {
            let half_avail = limit.saturating_sub(pool.reserved()) / 2;
            Some(requested_working_bytes.map_or(half_avail, |req| req.min(half_avail)))
        }
        datafusion::execution::memory_pool::MemoryLimit::Infinite
        | datafusion::execution::memory_pool::MemoryLimit::Unknown => requested_working_bytes,
    };
    MergePhaseGrant::acquire(pool, name, active_owners, 0, effective_requested)
}

/// Admits the outer partition index and each row before constructing either.
///
/// # Errors
/// Returns a query pool refusal while worker directories are still owned.
fn merge_directory<T>(
    parts: usize,
    columns: usize,
    charge: &mut TrackedReservation,
    row: impl Fn() -> Vec<T>,
) -> DataFusionResult<Vec<Vec<T>>> {
    let bytes = parts.saturating_mul(size_of::<Vec<T>>() + columns.saturating_mul(size_of::<T>()));
    charge.try_grow_to(charge.reserved().saturating_add(bytes))?;
    Ok((0..parts).map(|_| row()).collect())
}

/// Admits an exact-size scheduling directory without geometric growth slack.
///
/// # Errors
/// Returns the pool refusal before allocating the backing.
fn schedule_vec<T>(charge: &mut TrackedReservation, capacity: usize) -> DataFusionResult<Vec<T>> {
    charge.try_grow_to(
        charge
            .reserved()
            .saturating_add(capacity.saturating_mul(size_of::<T>())),
    )?;
    Ok(Vec::with_capacity(capacity))
}

/// Returns `true` when `err` is the sibling cancellation sentinel emitted after
/// another worker triggered an internal abort.
#[inline]
fn is_internal_cancel_error(err: &DataFusionError) -> bool {
    matches!(err, DataFusionError::Execution(msg) if msg == "query cancelled")
}

/// Collects parallel worker outputs while prioritizing any root-cause error
/// (such as [`DataFusionError::ResourcesExhausted`]) over sibling cancellation
/// errors triggered during abort fanout.
///
/// # Errors
///
/// Returns the first non-cancellation worker error if any worker failed with
/// one, otherwise returns the cancellation error.
pub(super) fn collect_worker_results_prefer_root_cause<T>(
    results: impl Iterator<Item = DataFusionResult<T>>,
    mut retain: impl FnMut(T),
) -> DataFusionResult<()> {
    let mut first_cancel_err: Option<DataFusionError> = None;
    let mut first_root_err: Option<DataFusionError> = None;
    for res in results {
        match res {
            Ok(out) => {
                if first_root_err.is_none() && first_cancel_err.is_none() {
                    retain(out);
                }
            }
            Err(err) => {
                if is_internal_cancel_error(&err) {
                    if first_cancel_err.is_none() {
                        first_cancel_err = Some(err);
                    }
                } else if first_root_err.is_none() {
                    first_root_err = Some(err);
                }
            }
        }
    }
    if let Some(err) = first_root_err.or(first_cancel_err) {
        return Err(err);
    }
    Ok(())
}

/// Maximum runtime partition count backed inline on the stack by
/// [`InlineOrHeap`] so ordinary `8..=64`-partition tiles perform zero per-tile
/// heap allocations; wider fanouts (`128..=2,048`) use heap storage.
const SWWC_STACK_PARTITIONS: usize = 64;

/// Stack-backed fixed-length array for runtime partition fanouts
/// `<= SWWC_STACK_PARTITIONS`, falling back to heap `Vec<T>` for wider fanouts.
enum InlineOrHeap<T: Copy, const N: usize> {
    /// Stack-resident buffer for `len <= N`.
    Inline { data: [T; N], len: usize },
    /// Heap-resident buffer for `len > N`.
    Heap(Vec<T>),
}

impl<T: Copy, const N: usize> InlineOrHeap<T, N> {
    /// Takes admitted wide storage or initializes an inline tile.
    fn take(storage: &mut Vec<T>, len: usize, fill: T) -> Self {
        if len <= N {
            Self::new(len, fill)
        } else {
            Self::Heap(std::mem::take(storage))
        }
    }

    /// Returns wide storage after a successful flush.
    fn recycle(self, storage: &mut Vec<T>) {
        if let Self::Heap(buf) = self {
            *storage = buf;
        }
    }

    /// Creates a new buffer of length `len` initialized with `fill`.
    #[inline]
    #[must_use]
    fn new(len: usize, fill: T) -> Self {
        if len <= N {
            Self::Inline {
                data: [fill; N],
                len,
            }
        } else {
            Self::Heap(vec![fill; len])
        }
    }
}

impl<T: Copy, const N: usize> std::ops::Deref for InlineOrHeap<T, N> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        match self {
            Self::Inline { data, len } => &data[..*len],
            Self::Heap(v) => v.as_slice(),
        }
    }
}

impl<T: Copy, const N: usize> std::ops::DerefMut for InlineOrHeap<T, N> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        match self {
            Self::Inline { data, len } => &mut data[..*len],
            Self::Heap(v) => v.as_mut_slice(),
        }
    }
}

/// Test-only counters for grouped distinct scatter hashing, sparse parallel
/// slot-delta folding, and batched [`DictMergeTable`] folding.
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct DistinctFoldTelemetrySnapshot {
    /// Total records routed by [`scatter_distinct_pairs_by_group_bits`].
    routed_records: usize,
    /// Group hash evaluations executed during the histogram pass of
    /// [`scatter_distinct_pairs_by_group_bits`].
    histogram_group_hash_evals: usize,
    /// Bytes zero-initialized for dense per-worker slot-delta arrays (always `0`).
    dense_slot_delta_initialized_bytes: usize,
    /// Slot entries scanned across dense per-worker slot-delta arrays (always `0`).
    dense_slot_delta_scan_visits: usize,
    /// Sparse `(slot, delta)` entries merged back from per-leaf parallel folds
    /// (`O(touched_slots)`).
    sparse_slot_delta_merged_entries: usize,
    /// Actual [`DictMergeTable`] group-table lookup invocations during distinct folding.
    dict_merge_table_fold_lookups: usize,
    /// Emitted group batches folded into [`DictMergeTable`] during distinct folding.
    dict_emitted_group_batches: usize,
    /// Input pair records entering first-stage SWWC ingest scatter.
    first_scatter_input_records: usize,
    /// Number of owner-table reallocations after fitting initialization (must be `0`).
    owner_table_growth_events: usize,
}

/// Total records routed across group-bit radix scatter calls.
#[cfg(test)]
static SCATTER_ROUTED_RECORDS: AtomicUsize = AtomicUsize::new(0);
/// Total group-hash evaluations in Pass 1 (histogram) of group-bit scatter.
#[cfg(test)]
static SCATTER_HISTOGRAM_GROUP_HASH_EVALS: AtomicUsize = AtomicUsize::new(0);
/// Total bytes zero-initialized for dense per-worker slot-delta arrays (always `0`).
#[cfg(test)]
static DENSE_SLOT_DELTA_INITIALIZED_BYTES: AtomicUsize = AtomicUsize::new(0);
/// Total slot entries scanned across dense per-worker slot-delta arrays (always `0`).
#[cfg(test)]
static DENSE_SLOT_DELTA_SCAN_VISITS: AtomicUsize = AtomicUsize::new(0);
/// Total sparse `(slot, delta)` entries merged back from per-leaf parallel folds.
#[cfg(test)]
static SPARSE_SLOT_DELTA_MERGED_ENTRIES: AtomicUsize = AtomicUsize::new(0);
/// Total [`DictMergeTable`] group-table lookup invocations during distinct folding.
#[cfg(test)]
static DICT_MERGE_TABLE_FOLD_LOOKUPS: AtomicUsize = AtomicUsize::new(0);
/// Total emitted group batches folded into [`DictMergeTable`] during distinct folding.
#[cfg(test)]
static DICT_EMITTED_GROUP_BATCHES: AtomicUsize = AtomicUsize::new(0);
/// Total input pair records entering first-stage SWWC ingest scatter.
#[cfg(test)]
static FIRST_SCATTER_INPUT_RECORDS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
thread_local! {
    /// Original source allocation and actual visits during single-run refinement.
    static SOURCE_RUN: std::cell::Cell<Option<(usize, usize)>> = const { std::cell::Cell::new(None) };
    /// Counts physical scratch constructions on the executing owner.
    static SCRATCH_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Counts ordinary work items acquired by this worker.
    static ORDINARY_FOLDS: Cell<usize> = const { Cell::new(0) };
    /// Counts owned byte copies at the point where the arena is materialized.
    static SCALAR_COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Checks that recursive passes scan the original pair storage.
///
/// # Panics
///
/// Panics when a monitored source has been physically relocated.
#[cfg(test)]
fn observe_source_run<T>(chunks: &[Vec<T>]) {
    if SOURCE_RUN.get().is_some() {
        assert_eq!(chunks.len(), 1);
        observe_source_slice(&chunks[0]);
    }
}

/// Records a monitored source visit at the point where its entries are read.
///
/// # Panics
///
/// Panics if a recursive fold has replaced the original storage.
#[cfg(test)]
fn observe_source_slice<T>(slice: &[T]) {
    if let Some((address, passes)) = SOURCE_RUN.get() {
        assert_eq!(slice.as_ptr().addr(), address);
        SOURCE_RUN.set(Some((address, passes + 1)));
    }
}

/// Total owner-table growth events after fitting initialization.
#[cfg(test)]
static OWNER_TABLE_GROWTH_EVENTS: AtomicUsize = AtomicUsize::new(0);

/// Resets all grouped distinct fold telemetry counters for deterministic test
/// phase assertions.
#[cfg(test)]
fn reset_distinct_fold_telemetry() {
    SCATTER_ROUTED_RECORDS.store(0, Ordering::SeqCst);
    SCATTER_HISTOGRAM_GROUP_HASH_EVALS.store(0, Ordering::SeqCst);
    DENSE_SLOT_DELTA_INITIALIZED_BYTES.store(0, Ordering::SeqCst);
    DENSE_SLOT_DELTA_SCAN_VISITS.store(0, Ordering::SeqCst);
    SPARSE_SLOT_DELTA_MERGED_ENTRIES.store(0, Ordering::SeqCst);
    DICT_MERGE_TABLE_FOLD_LOOKUPS.store(0, Ordering::SeqCst);
    DICT_EMITTED_GROUP_BATCHES.store(0, Ordering::SeqCst);
    FIRST_SCATTER_INPUT_RECORDS.store(0, Ordering::SeqCst);
    OWNER_TABLE_GROWTH_EVENTS.store(0, Ordering::SeqCst);
}

/// Captures a consistent snapshot of all grouped distinct fold telemetry
/// counters.
#[cfg(test)]
fn snapshot_distinct_fold_telemetry() -> DistinctFoldTelemetrySnapshot {
    DistinctFoldTelemetrySnapshot {
        routed_records: SCATTER_ROUTED_RECORDS.load(Ordering::SeqCst),
        histogram_group_hash_evals: SCATTER_HISTOGRAM_GROUP_HASH_EVALS.load(Ordering::SeqCst),
        dense_slot_delta_initialized_bytes: DENSE_SLOT_DELTA_INITIALIZED_BYTES
            .load(Ordering::SeqCst),
        dense_slot_delta_scan_visits: DENSE_SLOT_DELTA_SCAN_VISITS.load(Ordering::SeqCst),
        sparse_slot_delta_merged_entries: SPARSE_SLOT_DELTA_MERGED_ENTRIES.load(Ordering::SeqCst),
        dict_merge_table_fold_lookups: DICT_MERGE_TABLE_FOLD_LOOKUPS.load(Ordering::SeqCst),
        dict_emitted_group_batches: DICT_EMITTED_GROUP_BATCHES.load(Ordering::SeqCst),
        first_scatter_input_records: FIRST_SCATTER_INPUT_RECORDS.load(Ordering::SeqCst),
        owner_table_growth_events: OWNER_TABLE_GROWTH_EVENTS.load(Ordering::SeqCst),
    }
}

/// Number of slots in one worker's L2-resident direct-mapped [`LocalDedupFront`]
/// (power of two). Collisions overwrite the slot in `O(1)`; after
/// [`LOCAL_DEDUP_BYPASS_MISS_STREAK`] consecutive misses, the front enters
/// adaptive bypass mode to avoid L2/L3 cache thrashing on high-cardinality
/// streams and periodically re-probes every [`LOCAL_DEDUP_REPROBE_INTERVAL`]
/// pairs so skewed runs re-engage automatically.
const LOCAL_DEDUP_DIRECT_SLOTS: usize = 16_384;

/// Consecutive misses in [`LocalDedupFront`] before entering adaptive bypass
/// mode (zero table probes) on high-cardinality non-repeating streams.
const LOCAL_DEDUP_BYPASS_MISS_STREAK: u32 = 512;

/// Number of pairs skipped in [`LocalDedupFront`] bypass mode before re-opening
/// a [`LOCAL_DEDUP_REPROBE_WINDOW`]-pair probe window to detect returning skew.
const LOCAL_DEDUP_REPROBE_INTERVAL: u32 = 1_024;

/// Number of consecutive probes allowed when exiting a bypass interval so a
/// newly skewed working set can populate slots and hit before re-entering bypass.
const LOCAL_DEDUP_REPROBE_WINDOW: u32 = 64;

/// Maximum non-negative `i64` group key indexed directly by [`WorkerGroupTable`]'s
/// and [`LocalGroupCounts`]'s dense small-integer lookup arrays before falling
/// back to [`FlatTagTable`].
const DENSE_INT_GROUP_LIMIT: usize = 16_384;

/// Number of direct-mapped `(DictCodeRef -> local_slot)` cache entries in
/// [`DictLocalGroupCounts`] (power of two; `4,096 × 12 B = 48 KiB`, L2-resident)
/// eliminating repeated semantic string hashing and hash-table probing for
/// surviving pairs whose `(dict_id, code)` was already resolved.
const DICT_LOCAL_SLOT_CACHE_SLOTS: usize = 4_096;

/// Number of direct-mapped `(i64 -> local_slot)` cache entries in
/// [`LocalGroupCounts`] for sparse or negative integer group keys outside
/// `0..DENSE_INT_GROUP_LIMIT` (power of two; `1,024 × 16 B = 16 KiB`).
const SPARSE_INT_SLOT_CACHE_SLOTS: usize = 1_024;

/// Maximum unique strings cached in one worker's [`BoundedStringInterner`] for
/// non-dictionary `ArrowFallback` string/binary columns.
const STRING_INTERNER_MAX_ENTRIES: usize = 65_536;

mod aggregator;
mod bytes_and_values;
mod dict_fold;
mod dict_grouped;
mod dict_ingest;
mod dict_merge;
mod dict_stream;
mod global_dict;
mod group_counts;
mod grouped_ingest;
pub mod grouped_stream;
mod ingest_scratch;
mod key_ingest;
mod merge_fold;
mod merge_workers;
pub(in crate::oracle::fused) mod metrics;
mod output;
pub mod owner_fold;
mod partition;
pub mod registry;
mod schedule;
mod specification;
mod tile;
mod worker;

pub(crate) use aggregator::FusedDistinctAggregator;
use aggregator::{RetainedMergeGroups, RetainedMergeOutput};
use bytes_and_values::{
    downcast, extract_bytes_value, extract_f64_value, extract_group_key, extract_i32_value,
    extract_i64_value, extract_u64_value, update_rider_from_tile_col,
};
#[cfg(test)]
use bytes_and_values::{intern_owned_group_key, own_group_key};
pub(in crate::oracle::fused) use dict_fold::accumulate_vec_realloc_peak;
#[cfg(test)]
use dict_fold::dedup_dict_partition_counts;
use dict_fold::{
    DictCodeSlotEntry, DictDedupScratch, DictLocalGroupCounts, DictLocalGroupValues,
    DictOwnerFoldConfig, dedup_dict_partition_counts_reusing, flat_tag_table_insert_headroom,
    fold_dict_owner_region_subsplit, vec_realloc_peak_bytes_for,
};
use dict_grouped::{
    BorrowedCompositePart, CompositeInternState, DictBoundedTopKHeap, DictGroupCodeCache,
    DictMergedGroup, DictRiderChunk, DictTileRef, DictWorkerGroupTable, MergedGroupView,
    dict_merged_groups_bytes,
};
use dict_ingest::{CompositeExtractState, extract_composite_group_keys};
#[cfg(test)]
use dict_merge::{
    DictMergeContext, fold_dict_partition_into_table, merge_dict_partition, run_dict_grouped_merge,
};
use dict_merge::{
    DictMergeTable, GroupedMergeResources, GroupedMergeSpec, run_dict_grouped_merge_with_metrics,
};
pub(crate) use dict_stream::{DictDistinctPair, DictDistinctPartitionChunks};
use dict_stream::{
    DictDistinctSwwcStage, DictDistinctWorkerStream, PayloadStats, TypedDictDistinctStream,
    is_str_group_type,
};
use global_dict::{
    ARC_OWNER_RUN_VEC_INNER_BYTES, GlobalDictEntry, GlobalDictStream, GlobalDictSwwcStage,
    OwnerRunRef, ScatterBlockPolicy, append_blocks, append_scatter_burst_with_policy,
    block_list_bytes, count_owner_run_entries_for_partition, dedup_global_dict_with_owner_runs,
    dedup_global_mixed_bytes, hashset_owner_run_key_bytes, release_blocks,
};
#[cfg(test)]
use global_dict::{BLOCK_WRITES, reset_thread_scatter_metrics, snapshot_thread_scatter_metrics};
#[cfg(test)]
use global_dict::{GlobalDictDedupScratch, visit_owner_run_entries_for_partition};
#[cfg(test)]
pub(in crate::oracle::fused) use global_dict::{MergeRescatterScope, append_scatter_burst};
#[cfg(test)]
pub(crate) use global_dict::{owner_run_raw_visits, reset_owner_run_raw_visits};
#[cfg(test)]
use group_counts::owner_region_partial_retained_bytes_for_sizes;
#[cfg(test)]
use group_counts::owner_region_retained_bytes_for_sizes;
use group_counts::{
    LocalGroupCounts, dict_slot_cache_budget_bytes, max_fitting_owner_entries,
    owner_region_partial_leaf_retained_bytes_for_sizes, split_dict_owner_region_pair_cap,
    split_dict_owner_region_partial_pair_cap, split_owner_region_pair_cap,
    split_owner_region_partial_pair_cap,
};
#[cfg(test)]
use group_counts::{
    OWNER_REGION_DISTINCT_FOLDS, OWNER_REGION_DISTINCT_SOURCE_VISITS,
    OWNER_REGION_DISTINCT_SUBDIVISIONS, owner_region_distinct_metrics,
    reset_owner_region_distinct_metrics,
};
use grouped_ingest::{
    convert_int_merged_groups_admitted, extend_admitted_merged_groups, extend_dict_groups,
    fold_global_rider_tile,
};
#[cfg(test)]
use grouped_ingest::{
    int64_conversion_dst_allocs, push_partial_distinct_vals, reset_int64_conversion_dst_allocs,
};
use grouped_stream::{
    BoundedStringInterner, IngestBudget, try_intern_bytes, try_intern_bytes_with_hash,
};
pub(crate) use grouped_stream::{
    DistinctPair, DistinctSwwcStage, DistinctWorkerStream, combine_pair_hash,
};
use ingest_scratch::{BytesInterner, GroupedScratchKey, TileScratch, WorkerStringCaches};
use key_ingest::{
    extract_tile_i32_group_keys, extract_tile_i64_group_keys,
    ingest_int32_key_single_prim_distinct, ingest_int64_key_single_prim_distinct,
};
#[cfg(test)]
pub(crate) use key_ingest::{int_key_scalar_fallback_rows, reset_int_key_scalar_fallback_rows};
#[cfg(test)]
use merge_fold::LocalGroupValues;
#[cfg(test)]
use merge_fold::pair_hash;
pub(super) use merge_fold::push_admitted_vec_with;
use merge_fold::{
    DistinctPairBuckets, dedup_partition_counts, dedup_partition_values,
    fold_filtered_pairs_into_merge_table, fold_partition_into_merge_table,
};
#[cfg(any(test, feature = "test-support"))]
pub(crate) use merge_workers::GroupedMergeDiagnostics;
use merge_workers::MergeQueue;
#[cfg(test)]
use merge_workers::run_bounded_merge_workers_sync;
#[cfg(test)]
use merge_workers::{
    GlobalDistinctWorkItem, GlobalMergeWorkerOut, GroupedPartitionWork, merge_workers_to_retained,
    run_grouped_merge,
};
pub(crate) use merge_workers::{
    MergeParallelConfig, merge_workers_parallel, merge_workers_parallel_with_metrics,
};
pub(crate) use metrics::DistinctExecutionMetrics;
#[cfg(test)]
pub(crate) use metrics::DistinctMetricsSnapshot;
use output::{emit_dict_merged_batch, emit_merged_batch};
#[cfg(test)]
use output::{estimate_dict_merged_batch_bytes, estimate_merged_batch_bytes};
use owner_fold::{
    BoundedPairInsert, DistinctDedupScratch, DistinctOwnerFilter, OwnerFoldConfig,
    fill_owner_region, fold_owner_region_subsplit, fold_owner_region_subsplit_ctrl,
    join_owner_producer, run_parallel_owner_region_dedup,
};
#[cfg(test)]
pub(in crate::oracle::fused) use partition::GroupFoldScratch;
#[cfg(not(test))]
pub(super) use partition::GroupFoldScratch;
pub(crate) use partition::{DedupContext, DistinctPartitionChunks, MixedColumn};
use partition::{DictFoldScratch, PairScratch, PairSource};
pub(crate) use registry::DictComparisonScratch;
use registry::{CompositeIdentity, CompositePart, RetainedDict, composite_group_hash};
pub(crate) use registry::{
    DictCodeRef, DictRegistry, DistinctScalar, DistinctValKind, DistinctValue,
};
use schedule::{
    OwnerAssignment, ScheduledMergePlan, SizedPartitionWork, acquire_scheduled_merge_plan,
    assign_partitions_descending, run_assigned_merge_workers_sync,
};
#[cfg(test)]
pub(crate) use schedule::{estimate_dict_pair_region_bytes, estimate_typed_pair_region_bytes};
#[cfg(not(test))]
use schedule::{estimate_dict_pair_region_bytes, estimate_typed_pair_region_bytes};
use specification::{DictCodeCache, DistinctLayout, TypedDistinctStream};
pub(crate) use specification::{DistinctColSpec, FusedDistinctSpec, RiderColSpec};
pub(crate) use tile::TileColumn;
use tile::{ContiguousIntSlice, ContiguousU64Slice, DictCodeTile, tile_validity_is_valid};
#[cfg(test)]
pub(crate) use tile::{OwnedGroupKey, PartialDistinctGroup, PartialDistinctState};
use worker::{DistinctStreamSet, WorkerGroupTable, WorkerRiderCol};

#[cfg(test)]
struct GroupedMergePlan {
    /// One phase reservation shared by all work items.
    _grant: Arc<MergePhaseGrant>,
    /// Table and pair region after accounting for resident heaps.
    share: OwnerRegionShare,
    /// Initial entries for the worker heap.
    _heap_capacity: usize,
}

#[cfg(test)]
fn grouped_merge_grant<T>(
    pool: &Arc<dyn MemoryPool>,
    parts: &[(usize, usize, T)],
    cpu_budget: usize,
    group_bytes: impl Fn(usize) -> usize,
    (pair_bytes, retained_payload): (impl Fn(usize) -> usize, usize),
    heap: Option<(DistinctTopKSpec, usize)>,
) -> DataFusionResult<GroupedMergePlan> {
    let records = parts.iter().fold(0usize, |sum, (pairs, rows, _)| {
        sum.saturating_add(*pairs).saturating_add(*rows)
    });
    let width = cpu_budget.min(parts.len()).max(1);
    let expected = records.div_ceil(width).max(1);
    let working = group_bytes(expected)
        .max(pair_bytes(expected))
        .saturating_mul(2);
    let (entries, entry_bytes) = heap.map_or((0, 1), |(tk, bytes)| {
        (tk.keep_count().min(expected), bytes.saturating_mul(2))
    });
    let footprint = working
        .saturating_add(entries.saturating_mul(entry_bytes))
        .saturating_add(7)
        & !7;
    let grant = acquire_distinct_merge_grant(
        pool,
        "FusedDistinct::grouped_merge_grant",
        width,
        Some(
            footprint
                .saturating_mul(width)
                .saturating_add(retained_payload),
        ),
    )?;
    let owner = grant.owner_share();
    let heap_capacity =
        entries.min(owner.bytes().saturating_sub(working.min(owner.bytes() / 2)) / entry_bytes);
    let share = owner.remaining(heap_capacity * entry_bytes);
    Ok(GroupedMergePlan {
        _grant: Arc::new(grant),
        share,
        _heap_capacity: heap_capacity,
    })
}

#[cfg(test)]
mod composite_distinct_tests;
#[cfg(test)]
mod grouped_fold_tests;
#[cfg(test)]
mod owner_region_distinct_tests;
#[cfg(test)]
#[path = "../distinct_tests.rs"]
mod tests;
