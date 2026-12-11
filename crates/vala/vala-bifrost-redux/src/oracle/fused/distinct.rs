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
//!   stack-resident SWWC burst staging routed by `group_hash & (DISTINCT_PARTITIONS - 1)`,
//!   landing in the exact same radix partition as the group's rider rows.
//! - Supports both `Single` and `Partial -> Final` execution (including `AVG`
//!   riders), multiple independent `COUNT(DISTINCT)` domains, integer/string/
//!   binary and dictionary-encoded keys, full [`TrackedReservation`] memory
//!   accounting with clean release on OOM/drop, and optional
//!   [`FUSED_DISTINCT_RIDER_ROWS_METRIC`] diagnostics.

#[cfg(test)]
use std::cell::Cell;
use std::collections::{BinaryHeap, HashSet};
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
use datafusion::physical_expr_common::binary_view_map::{FlatTagTable, prefetch_slice_element};
use datafusion::physical_plan::metrics::Count;
use tokio_util::sync::CancellationToken;
use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
use vortex::mask::Mask;

use crate::oracle::vortex_engine::vector::resolve_arrow_dict_entry;
use crate::storage::CachedDecodedVarBinView;
use crate::storage::file_cache::{FlatDict, RetainedFlatDict};

use super::memory::{
    CancelOnDropGuard, FusedReservation, abort_and_drain_join_set, estimate_flat_tag_table_bytes,
};
pub(crate) use super::merge::DistinctTopKSpec;
use super::merge::owner_runs::{
    DictOwnerRunCache, DictOwnerRuns, OWNER_RUN_PARTITIONS, OWNER_RUN_SUB_BUCKETS, OwnerRunKey,
};
use super::merge::table::MergeTable;
use super::merge::{
    ArenaStr, BYTE_HASHER_SEED, BoundedTopKHeap, ByteArena, DistinctTopKOrderBy, FusedGroupKey,
    IngestReservationPool, Int64GroupKey, MergeGroupKey, MergedGroup, NULL_KEY_HASH,
    NUM_PARTITIONS, PartitionMergeContext, RadixSplitSpec, RiderChunk, RiderKind, RiderState,
    ScatterAccounting, TrackedReservation, flat_tag_table_next_growth_peak, merge_partition,
    merged_groups_bytes, mix_u64, table_hash, vec_growth_bytes_for,
};
use super::spec::AggregateOutputMode;

/// Pinned DataFusion `MetricValue::Count` name for selected rows consumed by
/// fused `COUNT(DISTINCT)` + rider state when work diagnostics are enabled.
pub(crate) const FUSED_DISTINCT_RIDER_ROWS_METRIC: &str = "fused_distinct_rider_rows";

/// Number of ingest radix partitions (power of two).
pub(crate) const DISTINCT_PARTITIONS: usize = 32;

/// Fixed block capacity for zero-realloc chunked distinct streams.
const DISTINCT_BLOCK_CAP: usize = 8_192;

/// Stack-resident SWWC burst width per distinct radix partition (`32 × 4`).
const DISTINCT_SWWC_BURST: usize = 4;

/// Direct probe threshold before splitting a partition's distinct pairs into 64
/// L2-resident sub-buckets.
const DISTINCT_DIRECT_THRESHOLD: usize = 32_768;

/// Number of L2-resident sub-buckets for high-cardinality distinct dedup.
const DISTINCT_SUB_BUCKETS: usize = 64;

/// Minimum pair count in a single partition before deduplicating its 64
/// sub-buckets in parallel across worker threads.
pub(crate) const DISTINCT_PARALLEL_THRESHOLD: usize = 512_000;

/// Test-only counters for grouped distinct scatter hashing, sparse parallel
/// slot-delta folding, and batched [`DictMergeTable`] folding.
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct DistinctFoldTelemetrySnapshot {
    /// Total records routed by [`scatter_typed_distinct_by_bits`].
    routed_records: usize,
    /// Group hash evaluations executed during the histogram pass of
    /// [`scatter_typed_distinct_by_bits`].
    histogram_group_hash_evals: usize,
    /// Group hash evaluations executed during the copy/compaction pass of
    /// [`scatter_typed_distinct_by_bits`] (always `0`).
    copy_group_hash_evals: usize,
    /// Bytes zero-initialized for dense per-worker slot-delta arrays (always `0`).
    dense_slot_delta_initialized_bytes: usize,
    /// Slot entries scanned across dense per-worker slot-delta arrays (always `0`).
    dense_slot_delta_scan_visits: usize,
    /// Sparse `(slot, delta)` entries merged back from [`SparseSlotDeltas`]
    /// (`O(touched_slots)`).
    sparse_slot_delta_merged_entries: usize,
    /// Actual [`DictMergeTable`] group-table lookup invocations during distinct folding.
    dict_merge_table_fold_lookups: usize,
    /// Emitted group batches folded into [`DictMergeTable`] during distinct folding.
    dict_emitted_group_batches: usize,
    /// Input pair records entering first-stage SWWC ingest scatter.
    first_scatter_input_records: usize,
    /// Surviving pair records entering second-stage sub-bucket scatter.
    second_scatter_input_records: usize,
}

/// Total records routed across [`scatter_typed_distinct_by_bits`] calls.
#[cfg(test)]
static SCATTER_ROUTED_RECORDS: AtomicUsize = AtomicUsize::new(0);
/// Total group-hash evaluations in Pass 1 (histogram) of [`scatter_typed_distinct_by_bits`].
#[cfg(test)]
static SCATTER_HISTOGRAM_GROUP_HASH_EVALS: AtomicUsize = AtomicUsize::new(0);
/// Total group-hash evaluations in Pass 2 (copy/compaction) of [`scatter_typed_distinct_by_bits`].
#[cfg(test)]
static SCATTER_COPY_GROUP_HASH_EVALS: AtomicUsize = AtomicUsize::new(0);
/// Total bytes zero-initialized for dense per-worker slot-delta arrays (always `0`).
#[cfg(test)]
static DENSE_SLOT_DELTA_INITIALIZED_BYTES: AtomicUsize = AtomicUsize::new(0);
/// Total slot entries scanned across dense per-worker slot-delta arrays (always `0`).
#[cfg(test)]
static DENSE_SLOT_DELTA_SCAN_VISITS: AtomicUsize = AtomicUsize::new(0);
/// Total sparse `(slot, delta)` entries merged back from [`SparseSlotDeltas`].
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
/// Total surviving pair records entering second-stage sub-bucket scatter.
#[cfg(test)]
static SECOND_SCATTER_INPUT_RECORDS: AtomicUsize = AtomicUsize::new(0);

/// Resets all grouped distinct fold telemetry counters for deterministic test
/// phase assertions.
#[cfg(test)]
fn reset_distinct_fold_telemetry() {
    SCATTER_ROUTED_RECORDS.store(0, Ordering::SeqCst);
    SCATTER_HISTOGRAM_GROUP_HASH_EVALS.store(0, Ordering::SeqCst);
    SCATTER_COPY_GROUP_HASH_EVALS.store(0, Ordering::SeqCst);
    DENSE_SLOT_DELTA_INITIALIZED_BYTES.store(0, Ordering::SeqCst);
    DENSE_SLOT_DELTA_SCAN_VISITS.store(0, Ordering::SeqCst);
    SPARSE_SLOT_DELTA_MERGED_ENTRIES.store(0, Ordering::SeqCst);
    DICT_MERGE_TABLE_FOLD_LOOKUPS.store(0, Ordering::SeqCst);
    DICT_EMITTED_GROUP_BATCHES.store(0, Ordering::SeqCst);
    FIRST_SCATTER_INPUT_RECORDS.store(0, Ordering::SeqCst);
    SECOND_SCATTER_INPUT_RECORDS.store(0, Ordering::SeqCst);
}

/// Captures a consistent snapshot of all grouped distinct fold telemetry
/// counters.
#[cfg(test)]
fn snapshot_distinct_fold_telemetry() -> DistinctFoldTelemetrySnapshot {
    DistinctFoldTelemetrySnapshot {
        routed_records: SCATTER_ROUTED_RECORDS.load(Ordering::SeqCst),
        histogram_group_hash_evals: SCATTER_HISTOGRAM_GROUP_HASH_EVALS.load(Ordering::SeqCst),
        copy_group_hash_evals: SCATTER_COPY_GROUP_HASH_EVALS.load(Ordering::SeqCst),
        dense_slot_delta_initialized_bytes: DENSE_SLOT_DELTA_INITIALIZED_BYTES
            .load(Ordering::SeqCst),
        dense_slot_delta_scan_visits: DENSE_SLOT_DELTA_SCAN_VISITS.load(Ordering::SeqCst),
        sparse_slot_delta_merged_entries: SPARSE_SLOT_DELTA_MERGED_ENTRIES.load(Ordering::SeqCst),
        dict_merge_table_fold_lookups: DICT_MERGE_TABLE_FOLD_LOOKUPS.load(Ordering::SeqCst),
        dict_emitted_group_batches: DICT_EMITTED_GROUP_BATCHES.load(Ordering::SeqCst),
        first_scatter_input_records: FIRST_SCATTER_INPUT_RECORDS.load(Ordering::SeqCst),
        second_scatter_input_records: SECOND_SCATTER_INPUT_RECORDS.load(Ordering::SeqCst),
    }
}

/// Minimum pair count in a single grouped partition before skew-aware parallel
/// `pair_hash` sub-bucket work-stealing activates for that partition.
const HEAVY_PART_THRESHOLD: usize = 65_536;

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

/// Compact native distinct value trait eliminating enum tag padding in ingest
/// and merge buffers.
pub(crate) trait DistinctValue: Copy + Send + Sync + 'static {
    /// Zero/placeholder value used to initialize stack SWWC staging slots
    /// without `unsafe`.
    const ZERO: Self;

    /// Computes the 64-bit hash of `self` consistently with `hasher`.
    #[cfg(test)]
    fn hash_val(self, arena: &ByteArena, hasher: &LocalByteHasher) -> u64;

    /// Returns `true` when `self` and `other` represent the same distinct value.
    fn eq_val(self, other: Self, arena: &ByteArena) -> bool;

    /// Returns the extra heap bytes that [`Self::to_scalar`] will allocate
    /// so callers can pre-admit the payload BEFORE materializing owned bytes.
    #[inline]
    fn scalar_extra_heap_bytes(self, _arena: &ByteArena) -> usize {
        0
    }

    /// Materializes `self` into an owned [`DistinctScalar`] for `Partial`
    /// state emission and cross-partition handoff.
    fn to_scalar(self, arena: &ByteArena) -> DistinctScalar;
}

impl DistinctValue for i32 {
    const ZERO: Self = 0;

    #[cfg(test)]
    #[inline]
    fn hash_val(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        mix_u64(u64::from(self.cast_unsigned()))
    }

    #[inline]
    fn eq_val(self, other: Self, _arena: &ByteArena) -> bool {
        self == other
    }

    #[inline]
    fn to_scalar(self, _arena: &ByteArena) -> DistinctScalar {
        DistinctScalar::I32(self)
    }
}

impl DistinctValue for i64 {
    const ZERO: Self = 0;

    #[cfg(test)]
    #[inline]
    fn hash_val(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        mix_u64(self.cast_unsigned())
    }

    #[inline]
    fn eq_val(self, other: Self, _arena: &ByteArena) -> bool {
        self == other
    }

    #[inline]
    fn to_scalar(self, _arena: &ByteArena) -> DistinctScalar {
        DistinctScalar::I64(self)
    }
}

impl DistinctValue for u64 {
    const ZERO: Self = 0;

    #[cfg(test)]
    #[inline]
    fn hash_val(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        mix_u64(self)
    }

    #[inline]
    fn eq_val(self, other: Self, _arena: &ByteArena) -> bool {
        self == other
    }

    #[inline]
    fn to_scalar(self, _arena: &ByteArena) -> DistinctScalar {
        DistinctScalar::U64(self)
    }
}

impl DistinctValue for ArenaStr {
    const ZERO: Self = Self::ZERO;

    #[cfg(test)]
    #[inline]
    fn hash_val(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        self.hash
    }

    #[inline]
    fn eq_val(self, other: Self, arena: &ByteArena) -> bool {
        arena.eq_str(self, other)
    }

    #[inline]
    fn scalar_extra_heap_bytes(self, arena: &ByteArena) -> usize {
        arena.as_bytes(self).len()
    }

    #[inline]
    fn to_scalar(self, arena: &ByteArena) -> DistinctScalar {
        DistinctScalar::Bytes(arena.as_bytes(self).to_vec())
    }
}

/// Owned distinct value used for `Partial -> Final` state handoff and Arrow
/// `ListArray` partial emission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DistinctScalar {
    /// 32-bit signed integer value.
    I32(i32),
    /// 64-bit signed integer value.
    I64(i64),
    /// 64-bit unsigned integer value.
    U64(u64),
    /// UTF-8 or binary byte sequence.
    Bytes(Vec<u8>),
}

impl DistinctScalar {
    /// Estimates extra heap bytes owned by this scalar beyond `size_of::<Self>()`.
    #[inline]
    #[must_use]
    pub(crate) fn extra_heap_bytes(&self) -> usize {
        match self {
            Self::Bytes(v) => v.capacity(),
            Self::I32(_) | Self::I64(_) | Self::U64(_) => 0,
        }
    }
}

/// Physical value representation for a `COUNT(DISTINCT col)` input column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DistinctValKind {
    /// 32-bit signed integer (`Int8`, `Int16`, `Int32`, `UInt8`, `UInt16`, `Date32`).
    I32,
    /// 64-bit signed integer (`Int64`, `UInt32`, `Date64`, `Timestamp`).
    I64,
    /// 64-bit unsigned integer (`UInt64`).
    U64,
    /// UTF-8 or binary byte value stored in [`ByteArena`].
    Bytes,
}

impl DistinctValKind {
    /// Maps an Arrow [`DataType`] (including `Dictionary(_, value_type)`) to a
    /// [`DistinctValKind`], or `None` if unsupported.
    #[must_use]
    pub(crate) fn from_data_type(dt: &DataType) -> Option<Self> {
        let logical = match dt {
            DataType::Dictionary(_, val_type) => val_type.as_ref(),
            other => other,
        };
        match logical {
            DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView => Some(Self::Bytes),
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::UInt8
            | DataType::UInt16
            | DataType::Date32 => Some(Self::I32),
            DataType::Int64 | DataType::UInt32 | DataType::Date64 | DataType::Timestamp(_, _) => {
                Some(Self::I64)
            }
            DataType::UInt64 => Some(Self::U64),
            _ => None,
        }
    }
}

/// Bit width for per-worker local dictionary indices packed inside
/// [`DictCodeRef::dict_id`]. Allows up to `1,048,576` dictionaries per worker
/// and `4,094` workers while reserving `u32::MAX` as the SQL `NULL` sentinel.
const DICT_LOCAL_BITS: u32 = 20;

/// Bit mask extracting the per-worker local dictionary index from
/// [`DictCodeRef::dict_id`].
const DICT_LOCAL_MASK: u32 = (1u32 << DICT_LOCAL_BITS) - 1;

/// Maximum worker identifier representable inside [`DictCodeRef::dict_id`]
/// (`(1 << (32 - DICT_LOCAL_BITS)) - 2`, leaving `u32::MAX` for `NULL`).
const MAX_DICT_WORKER_ID: u32 = (1u32 << (32 - DICT_LOCAL_BITS)) - 2;

/// Compact 8-byte reference to an immutable dictionary-encoded string/binary
/// value inside a query-scoped [`DictRegistry`], eliminating per-value
/// [`ByteArena`] copies and shrinking scatter/dedup pair traffic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DictCodeRef {
    /// Packed `(worker_id << DICT_LOCAL_BITS) | local_idx`, or `u32::MAX` for SQL `NULL`.
    pub(crate) dict_id: u32,
    /// Dictionary entry index within the registered dictionary, or `u32::MAX` for SQL `NULL`.
    pub(crate) code: u32,
}

const _: () = assert!(size_of::<DictCodeRef>() == 8);

impl DictCodeRef {
    /// Sentinel representing SQL `NULL` (never collides with any registered dictionary).
    pub(crate) const NULL: Self = Self {
        dict_id: u32::MAX,
        code: u32::MAX,
    };

    /// Constructs a non-null [`DictCodeRef`] for `(dict_id, code)`.
    #[inline]
    #[must_use]
    pub(crate) const fn new(dict_id: u32, code: u32) -> Self {
        Self { dict_id, code }
    }

    /// Returns `true` when this reference represents SQL `NULL`.
    #[inline]
    #[must_use]
    pub(crate) const fn is_null(self) -> bool {
        self.dict_id == u32::MAX
    }
}

/// Immutable dictionary handle retained in a query-scoped [`DictRegistry`]
/// until merge and output batch emission complete.
enum RetainedDict {
    /// Borrower-pinned or uncached [`RetainedFlatDict`].
    Flat(RetainedFlatDict),
    /// Shared cached or uncached [`CachedDecodedVarBinView`].
    VarBinView(Arc<CachedDecodedVarBinView>),
}

impl RetainedDict {
    /// Resolves the raw bytes for `code` without allocating or copying.
    ///
    /// # Panics
    ///
    /// Panics if `code` is out of bounds for the underlying dictionary (all
    /// codes are bounds-checked at ingest).
    #[inline]
    fn get_bytes(&self, code: u32) -> &[u8] {
        match self {
            Self::Flat(f) => f
                .flat()
                .get_bytes(code)
                .expect("registered FlatDict code validated at ingest"),
            Self::VarBinView(v) => v.bytes_at(code as usize),
        }
    }

    /// Returns the canonical 64-bit hash for `code`, reusing precomputed
    /// [`RetainedFlatDict::entry_hashes`] in `O(1)` when available.
    #[inline]
    fn hash_code(&self, code: u32, hasher: &LocalByteHasher) -> u64 {
        match self {
            Self::Flat(f) => {
                if let Some(h) = f
                    .entry_hashes()
                    .and_then(|hs| hs.get(code as usize).copied())
                {
                    return h;
                }
                hasher.hash_bytes(
                    f.flat()
                        .get_bytes(code)
                        .expect("registered FlatDict code validated at ingest"),
                )
            }
            Self::VarBinView(v) => hasher.hash_bytes(v.bytes_at(code as usize)),
        }
    }

    /// Returns heap bytes of this dictionary that are NOT already charged
    /// against an external metadata cache and must therefore be governed by the
    /// query memory pool while retained.
    #[inline]
    fn uncharged_bytes(&self) -> usize {
        match self {
            Self::Flat(f) => {
                if f.is_charged() {
                    0
                } else {
                    f.flat().retained_bytes()
                }
            }
            Self::VarBinView(v) => {
                if v.is_cache_charged() {
                    0
                } else {
                    v.retained_bytes()
                }
            }
        }
    }

    /// Returns `true` when this handle points to the exact same [`FlatDict`].
    #[inline]
    fn ptr_eq_flat(&self, flat: &FlatDict) -> bool {
        match self {
            Self::Flat(f) => std::ptr::eq(f.flat(), flat),
            Self::VarBinView(_) => false,
        }
    }

    /// Returns `true` when this handle points to the exact same
    /// [`CachedDecodedVarBinView`].
    #[inline]
    fn ptr_eq_cached(&self, cached: &Arc<CachedDecodedVarBinView>) -> bool {
        match self {
            Self::VarBinView(v) => Arc::ptr_eq(v, cached),
            Self::Flat(_) => false,
        }
    }
}

/// Query-scoped registry retaining immutable [`RetainedFlatDict`] and
/// [`CachedDecodedVarBinView`] handles across workers so scattered
/// [`DictCodeRef`] entries can be deduplicated and emitted without copying
/// string bytes into [`ByteArena`].
pub(crate) struct DictRegistry {
    /// Starting worker id owned by `shards[0]` (`worker_id` during ingest,
    /// `0` after [`Self::combine`]).
    base_worker: u32,
    /// Per-worker dictionary handle tables (`len == 1` during ingest,
    /// `len == W` after `O(W)` [`Self::combine`]).
    shards: Vec<Vec<RetainedDict>>,
    /// Sum of [`RetainedDict::uncharged_bytes`] across all retained handles.
    uncharged_bytes: usize,
}

impl DictRegistry {
    /// Creates an empty single-worker [`DictRegistry`] tagged with `worker_id`
    /// with zero upfront heap allocation.
    #[must_use]
    pub(crate) fn for_worker(worker_id: u32) -> Self {
        Self {
            base_worker: worker_id,
            shards: Vec::new(),
            uncharged_bytes: 0,
        }
    }

    /// Combines multiple worker-local [`DictRegistry`] instances into one
    /// read-only multi-worker registry in `O(W)` time with zero copying or
    /// `dict_id` rewriting, pre-admitting the combined outer spine against
    /// `memory_pool` before allocation while old worker spines remain live.
    ///
    /// Skips outer-spine allocation completely when all worker registries are
    /// empty.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the
    /// combined outer spine exceeds `memory_pool`.
    ///
    /// # Panics
    ///
    /// Panics if a worker `base_worker` cannot fit in `usize`.
    pub(crate) fn try_combine(
        registries: Vec<Self>,
        memory_pool: &Arc<dyn MemoryPool>,
        ingest_pool: &IngestReservationPool,
    ) -> DataFusionResult<Self> {
        if registries.iter().all(|r| r.shards.is_empty()) {
            return Ok(Self::for_worker(0));
        }
        let max_worker = registries
            .iter()
            .filter(|r| !r.shards.is_empty())
            .map(|r| usize::try_from(r.base_worker).expect("worker id fits in usize"))
            .max()
            .unwrap_or(0);
        let new_outer_len = max_worker.saturating_add(1);
        let new_outer_bytes = new_outer_len.saturating_mul(size_of::<Vec<RetainedDict>>());
        let mut spine_res =
            TrackedReservation::new("FusedDistinct::dict_registry_combine", memory_pool);
        spine_res.try_grow_to(new_outer_bytes)?;

        let mut shards: Vec<Vec<RetainedDict>> = Vec::with_capacity(new_outer_len);
        shards.resize_with(new_outer_len, Vec::new);
        let mut uncharged_bytes = 0usize;
        let mut old_outer_bytes = 0usize;
        for mut reg in registries {
            old_outer_bytes = old_outer_bytes.saturating_add(
                reg.shards
                    .capacity()
                    .saturating_mul(size_of::<Vec<RetainedDict>>()),
            );
            uncharged_bytes = uncharged_bytes.saturating_add(reg.uncharged_bytes);
            if let Some(shard) = reg.shards.pop() {
                let idx = usize::try_from(reg.base_worker).expect("worker id fits in usize");
                shards[idx] = shard;
            }
            drop(reg.shards);
        }
        let actual_outer_bytes = shards
            .capacity()
            .saturating_mul(size_of::<Vec<RetainedDict>>());
        spine_res.sync_exact(actual_outer_bytes)?;
        ingest_pool.push_reservation(spine_res);
        ingest_pool.release(old_outer_bytes);
        Ok(Self {
            base_worker: 0,
            shards,
            uncharged_bytes,
        })
    }

    /// Registers `dict` in this worker's shard, reusing the last handle in
    /// `O(1)` if it points to the exact same [`FlatDict`], and pre-admitting
    /// any vector growth plus uncharged dictionary bytes via `budget`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `budget` refuses
    /// admission, or [`DataFusionError::Internal`] if worker/local dictionary
    /// capacity overflows [`DictCodeRef`] bit packing.
    fn register_flat(
        &mut self,
        dict: &RetainedFlatDict,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<u32> {
        if let Some(shard) = self.shards.first()
            && let Some(last) = shard.last()
            && last.ptr_eq_flat(dict.flat())
        {
            let local_idx = u32::try_from(shard.len() - 1).map_err(|_| {
                DataFusionError::Internal("dictionary registry index overflow".to_owned())
            })?;
            return Ok((self.base_worker << DICT_LOCAL_BITS) | local_idx);
        }
        if self.base_worker > MAX_DICT_WORKER_ID {
            return Err(DataFusionError::Internal(format!(
                "worker_id {} exceeds DictRegistry limit {MAX_DICT_WORKER_ID}",
                self.base_worker
            )));
        }
        let local_len = self.shards.first().map_or(0, Vec::len);
        let local_idx = u32::try_from(local_len).map_err(|_| {
            DataFusionError::Internal("dictionary registry index overflow".to_owned())
        })?;
        if local_idx > DICT_LOCAL_MASK {
            return Err(DataFusionError::Internal(format!(
                "worker registered more than {} dictionaries",
                DICT_LOCAL_MASK + 1
            )));
        }
        let handle = RetainedDict::Flat(dict.clone());
        let uncharged = handle.uncharged_bytes();
        let outer_growth = if self.shards.is_empty() {
            size_of::<Vec<RetainedDict>>()
        } else {
            0
        };
        let inner_growth = self
            .shards
            .first()
            .map_or(4 * size_of::<RetainedDict>(), |s| {
                vec_growth_bytes_for(s, 1)
            });
        budget.pre_admit(
            outer_growth
                .saturating_add(inner_growth)
                .saturating_add(uncharged),
        )?;
        if self.shards.is_empty() {
            self.shards.reserve_exact(1);
            self.shards.push(Vec::with_capacity(4));
        }
        self.shards[0].push(handle);
        self.uncharged_bytes = self.uncharged_bytes.saturating_add(uncharged);
        Ok((self.base_worker << DICT_LOCAL_BITS) | local_idx)
    }

    /// Registers `cached` in this worker's shard, reusing the last handle in
    /// `O(1)` if it points to the exact same [`CachedDecodedVarBinView`], and
    /// pre-admitting any vector growth plus uncharged bytes via `budget`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `budget` refuses
    /// admission, or [`DataFusionError::Internal`] if worker/local dictionary
    /// capacity overflows [`DictCodeRef`] bit packing.
    fn register_cached_vbv(
        &mut self,
        cached: &Arc<CachedDecodedVarBinView>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<u32> {
        if let Some(shard) = self.shards.first()
            && let Some(last) = shard.last()
            && last.ptr_eq_cached(cached)
        {
            let local_idx = u32::try_from(shard.len() - 1).map_err(|_| {
                DataFusionError::Internal("dictionary registry index overflow".to_owned())
            })?;
            return Ok((self.base_worker << DICT_LOCAL_BITS) | local_idx);
        }
        if self.base_worker > MAX_DICT_WORKER_ID {
            return Err(DataFusionError::Internal(format!(
                "worker_id {} exceeds DictRegistry limit {MAX_DICT_WORKER_ID}",
                self.base_worker
            )));
        }
        let local_len = self.shards.first().map_or(0, Vec::len);
        let local_idx = u32::try_from(local_len).map_err(|_| {
            DataFusionError::Internal("dictionary registry index overflow".to_owned())
        })?;
        if local_idx > DICT_LOCAL_MASK {
            return Err(DataFusionError::Internal(format!(
                "worker registered more than {} dictionaries",
                DICT_LOCAL_MASK + 1
            )));
        }
        let handle = RetainedDict::VarBinView(Arc::clone(cached));
        let uncharged = handle.uncharged_bytes();
        let outer_growth = if self.shards.is_empty() {
            size_of::<Vec<RetainedDict>>()
        } else {
            0
        };
        let inner_growth = self
            .shards
            .first()
            .map_or(4 * size_of::<RetainedDict>(), |s| {
                vec_growth_bytes_for(s, 1)
            });
        budget.pre_admit(
            outer_growth
                .saturating_add(inner_growth)
                .saturating_add(uncharged),
        )?;
        if self.shards.is_empty() {
            self.shards.reserve_exact(1);
            self.shards.push(Vec::with_capacity(4));
        }
        self.shards[0].push(handle);
        self.uncharged_bytes = self.uncharged_bytes.saturating_add(uncharged);
        Ok((self.base_worker << DICT_LOCAL_BITS) | local_idx)
    }

    /// Resolves the raw bytes for a non-null [`DictCodeRef`] without copying.
    ///
    /// # Panics
    ///
    /// Panics if `r` is `NULL` or out of bounds.
    #[inline]
    #[must_use]
    pub(crate) fn get_bytes(&self, r: DictCodeRef) -> &[u8] {
        debug_assert!(!r.is_null(), "get_bytes called on DictCodeRef::NULL");
        let worker = r.dict_id >> DICT_LOCAL_BITS;
        let local = (r.dict_id & DICT_LOCAL_MASK) as usize;
        let shard_idx = worker.saturating_sub(self.base_worker) as usize;
        self.shards[shard_idx][local].get_bytes(r.code)
    }

    /// Returns the canonical 64-bit hash for `r` (`NULL_KEY_HASH` for `NULL`),
    /// reusing precomputed dictionary entry hashes when available.
    #[inline]
    #[must_use]
    pub(crate) fn hash_ref(&self, r: DictCodeRef, hasher: &LocalByteHasher) -> u64 {
        if r.is_null() {
            return NULL_KEY_HASH;
        }
        let worker = r.dict_id >> DICT_LOCAL_BITS;
        let local = (r.dict_id & DICT_LOCAL_MASK) as usize;
        let shard_idx = worker.saturating_sub(self.base_worker) as usize;
        self.shards[shard_idx][local].hash_code(r.code, hasher)
    }

    /// Returns `true` when `a` and `b` represent the same SQL value (treating
    /// `NULL == NULL` for grouping), resolving bytes only on cross-dictionary
    /// or distinct-code comparisons.
    #[inline]
    #[must_use]
    pub(crate) fn eq_ref(&self, a: DictCodeRef, b: DictCodeRef) -> bool {
        if a == b {
            return true;
        }
        if a.is_null() || b.is_null() {
            return false;
        }
        self.get_bytes(a) == self.get_bytes(b)
    }

    /// Orders `a` against `b` using SQL `(descending, nulls_first)` semantics.
    #[inline]
    #[must_use]
    pub(crate) fn cmp_ref(
        &self,
        a: DictCodeRef,
        b: DictCodeRef,
        descending: bool,
        nulls_first: bool,
    ) -> std::cmp::Ordering {
        match (a.is_null(), b.is_null()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => {
                if nulls_first {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                }
            }
            (false, true) => {
                if nulls_first {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Less
                }
            }
            (false, false) => {
                if a == b {
                    return std::cmp::Ordering::Equal;
                }
                let ord = self.get_bytes(a).cmp(self.get_bytes(b));
                if descending { ord.reverse() } else { ord }
            }
        }
    }

    /// Estimates heap bytes governed by the query memory pool for this
    /// registry (handle spines plus uncharged dictionary payload bytes).
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let outer = self
            .shards
            .capacity()
            .saturating_mul(size_of::<Vec<RetainedDict>>());
        let inner: usize = self
            .shards
            .iter()
            .map(|s| s.capacity().saturating_mul(size_of::<RetainedDict>()))
            .sum();
        outer
            .saturating_add(inner)
            .saturating_add(self.uncharged_bytes)
    }
}

/// Compact 16-byte global `COUNT(DISTINCT str)` dictionary entry scattered into
/// radix partitions with zero [`ByteArena`] byte copying.
#[derive(Clone, Copy, Debug)]
struct GlobalDictEntry {
    /// Precomputed 64-bit hash of the dictionary entry's bytes.
    val_hash: u64,
    /// Immutable `(dict_id, code)` reference resolved only on hash match.
    code_ref: DictCodeRef,
}

const _: () = assert!(size_of::<GlobalDictEntry>() == 16);

impl GlobalDictEntry {
    /// Zero placeholder used to initialize stack SWWC staging slots.
    const ZERO: Self = Self {
        val_hash: 0,
        code_ref: DictCodeRef::NULL,
    };
}

/// Adaptive direct-mapped dedup front for 16-byte [`GlobalDictEntry`] streams.
/// Absorbs cross-slice duplicates in `O(1)` before scatter and enters adaptive
/// bypass mode on high-cardinality unique streams after
/// [`LOCAL_DEDUP_BYPASS_MISS_STREAK`] consecutive misses.
struct GlobalDictDedupFront {
    /// Lazily allocated direct-mapped slots (`val_hash == 0` means empty).
    slots: Vec<GlobalDictEntry>,
    /// Consecutive misses since last hit.
    miss_streak: u32,
    /// Remaining entries to skip probing while in adaptive bypass mode.
    bypass_remaining: u32,
    /// Duplicates absorbed before SWWC scatter.
    #[cfg(test)]
    hits: usize,
    /// Distinct slots populated at least once.
    #[cfg(test)]
    occupied: usize,
    /// Slot overwrites on collision.
    #[cfg(test)]
    evictions: usize,
    /// Entries that skipped probing due to adaptive bypass mode.
    #[cfg(test)]
    probes_skipped: usize,
}

impl GlobalDictDedupFront {
    /// Creates an empty [`GlobalDictDedupFront`] with zero upfront allocation.
    #[inline]
    #[must_use]
    const fn new() -> Self {
        Self {
            slots: Vec::new(),
            miss_streak: 0,
            bypass_remaining: 0,
            #[cfg(test)]
            hits: 0,
            #[cfg(test)]
            occupied: 0,
            #[cfg(test)]
            evictions: 0,
            #[cfg(test)]
            probes_skipped: 0,
        }
    }

    /// Probes or updates the direct-mapped slot for `entry`, resolving bytes
    /// from `dicts` only on hash match.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if lazy table allocation
    /// exceeds `budget`.
    #[inline]
    fn try_absorb(
        &mut self,
        entry: GlobalDictEntry,
        dicts: &DictRegistry,
        budget: &mut IngestBudget<'_>,
        pending_block_bytes: usize,
    ) -> DataFusionResult<bool> {
        if self.bypass_remaining > 0 {
            self.bypass_remaining -= 1;
            #[cfg(test)]
            {
                self.probes_skipped = self.probes_skipped.saturating_add(1);
            }
            if self.bypass_remaining == 0 {
                self.miss_streak = LOCAL_DEDUP_BYPASS_MISS_STREAK - LOCAL_DEDUP_REPROBE_WINDOW;
            }
            return Ok(false);
        }

        let nz_hash = if entry.val_hash == 0 {
            1
        } else {
            entry.val_hash
        };
        let slot_idx = usize::try_from(nz_hash & ((LOCAL_DEDUP_DIRECT_SLOTS - 1) as u64))
            .expect("direct dedup slot index fits in usize");

        if self.slots.is_empty() {
            let front_bytes = LOCAL_DEDUP_DIRECT_SLOTS.saturating_mul(size_of::<GlobalDictEntry>());
            if pending_block_bytes > 0 {
                budget.reservation.try_grow_to(
                    budget
                        .accounted
                        .saturating_add(front_bytes)
                        .saturating_add(pending_block_bytes),
                )?;
            }
            budget.pre_admit(front_bytes)?;
            self.slots = vec![GlobalDictEntry::ZERO; LOCAL_DEDUP_DIRECT_SLOTS];
            self.slots[slot_idx] = GlobalDictEntry {
                val_hash: nz_hash,
                code_ref: entry.code_ref,
            };
            self.miss_streak = 1;
            #[cfg(test)]
            {
                self.occupied = 1;
            }
            return Ok(false);
        }

        let slot = &mut self.slots[slot_idx];
        if slot.val_hash == nz_hash && dicts.eq_ref(slot.code_ref, entry.code_ref) {
            self.miss_streak = 0;
            #[cfg(test)]
            {
                self.hits = self.hits.saturating_add(1);
            }
            return Ok(true);
        }

        #[cfg(test)]
        {
            if slot.val_hash == 0 {
                self.occupied = self.occupied.saturating_add(1);
            } else {
                self.evictions = self.evictions.saturating_add(1);
            }
        }
        *slot = GlobalDictEntry {
            val_hash: nz_hash,
            code_ref: entry.code_ref,
        };
        self.miss_streak = self.miss_streak.saturating_add(1);
        if self.miss_streak >= LOCAL_DEDUP_BYPASS_MISS_STREAK {
            self.bypass_remaining = LOCAL_DEDUP_REPROBE_INTERVAL;
        }
        Ok(false)
    }

    /// Releases the direct-mapped table before merge begins.
    fn release(&mut self) {
        self.slots = Vec::new();
        self.miss_streak = 0;
        self.bypass_remaining = 0;
    }

    /// Returns heap bytes currently retained by this dedup front.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.slots
            .capacity()
            .saturating_mul(size_of::<GlobalDictEntry>())
    }
}

/// Exact heap bytes of `Arc<Vec<OwnerRunRef>>` inner allocation
/// (`strong + weak` counts plus `Vec<OwnerRunRef>` header).
const ARC_OWNER_RUN_VEC_INNER_BYTES: usize = size_of::<Vec<OwnerRunRef>>() + 2 * size_of::<usize>();

/// Estimates actual `hashbrown` backing bytes for a `HashSet<OwnerRunKey>` of
/// logical capacity `cap`:
/// `(cap * 8 / 7).next_power_of_two() * (size_of::<OwnerRunKey>() + 1) + 16`.
#[inline]
#[must_use]
fn hashset_owner_run_key_bytes(cap: usize) -> usize {
    if cap == 0 {
        return 0;
    }
    let buckets = cap.saturating_mul(8).div_ceil(7).max(4).next_power_of_two();
    buckets
        .saturating_mul(size_of::<OwnerRunKey>().saturating_add(1))
        .saturating_add(16)
}

/// Pair of a registered [`DictRegistry`] `dict_id` and its immutable prepared
/// [`DictOwnerRuns`].
type OwnerRunRef = (u32, Arc<DictOwnerRuns>);

/// Output of [`GlobalDictStream::finish`]: dynamic per-partition blocks plus
/// `O(1)`-admitted immutable owner runs.
type GlobalDictFinishParts = (
    [Vec<Vec<GlobalDictEntry>>; DISTINCT_PARTITIONS],
    Vec<OwnerRunRef>,
);

/// Optional callback invoked for each unique deduplicated byte slice in
/// `Partial` mode.
type UniqueBytesCallback<'a> = &'a mut dyn FnMut(&[u8]) -> DataFusionResult<()>;

/// Worker-local 32-partition stream of compact 16-byte [`GlobalDictEntry`]
/// items plus `O(1)`-admitted immutable [`DictOwnerRuns`] for zero-copy global
/// `COUNT(DISTINCT str)` full-dictionary domains.
struct GlobalDictStream {
    /// Adaptive dedup front absorbing cross-slice duplicates before scatter.
    dedup_front: GlobalDictDedupFront,
    /// Completed fixed-capacity blocks per radix partition.
    completed_parts: [Vec<Vec<GlobalDictEntry>>; DISTINCT_PARTITIONS],
    /// Active fixed-capacity block per radix partition.
    active_parts: [Vec<GlobalDictEntry>; DISTINCT_PARTITIONS],
    /// Pre-bucketed immutable dictionary-owner runs paired with their
    /// registered `dict_id` in [`DictRegistry`].
    owner_runs: Vec<(u32, Arc<DictOwnerRuns>)>,
    /// `O(1)` deduplication set of admitted [`OwnerRunKey`]s (deduplicates even
    /// across evicted-and-rebuilt runs of the same dictionary).
    owner_run_keys: HashSet<OwnerRunKey>,
    /// Running total of heap bytes in `completed_parts`.
    completed_bytes: usize,
    /// Total entries scattered into partition blocks.
    #[cfg(test)]
    scattered_entries: usize,
}

impl GlobalDictStream {
    /// Creates an empty [`GlobalDictStream`] with zero upfront allocation.
    #[must_use]
    fn new() -> Self {
        Self {
            dedup_front: GlobalDictDedupFront::new(),
            completed_parts: std::array::from_fn(|_| Vec::new()),
            active_parts: std::array::from_fn(|_| Vec::new()),
            owner_runs: Vec::new(),
            owner_run_keys: HashSet::new(),
            completed_bytes: 0,
            #[cfg(test)]
            scattered_entries: 0,
        }
    }

    /// Releases the worker-local dedup front before merge starts.
    fn release_dedup_front(&mut self) {
        self.dedup_front.release();
    }

    /// Admits one prepared [`DictOwnerRuns`] handle in `O(1)` without
    /// per-entry iteration or partition scatter, deduplicating by immutable
    /// [`OwnerRunKey`] in `O(1)` and pre-admitting handle-vector and key-set
    /// growth via `budget`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing the handle
    /// list or key set exceeds `budget`.
    fn try_push_owner_run(
        &mut self,
        dict_id: u32,
        run: Arc<DictOwnerRuns>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let key = run.key();
        if self.owner_run_keys.contains(&key) {
            return Ok(());
        }
        let vec_growth = vec_growth_bytes_for(&self.owner_runs, 1);
        // Pre-admit full 2x replacement peak during hashbrown rehash so
        // simultaneous old + new tables are strictly covered.
        let set_peak = if self.owner_run_keys.len() == self.owner_run_keys.capacity() {
            let next_cap = self.owner_run_keys.capacity().saturating_mul(2).max(8);
            hashset_owner_run_key_bytes(next_cap)
        } else {
            0
        };
        let total_growth = vec_growth.saturating_add(set_peak);
        if total_growth > 0 {
            budget.pre_admit(total_growth)?;
        }
        self.owner_run_keys.insert(key);
        self.owner_runs.push((dict_id, run));
        Ok(())
    }

    /// Appends a burst of 16-byte [`GlobalDictEntry`] items to partition
    /// `part_idx`, pre-admitting any newly rolled block via `budget`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    fn try_push_burst(
        &mut self,
        part_idx: usize,
        entries: &[GlobalDictEntry],
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let active = &mut self.active_parts[part_idx];
        if active.len().saturating_add(entries.len()) > active.capacity() {
            let new_cap = DISTINCT_BLOCK_CAP.max(entries.len());
            budget.pre_admit(new_cap.saturating_mul(size_of::<GlobalDictEntry>()))?;
            let fresh = Vec::with_capacity(new_cap);
            let prev = std::mem::replace(active, fresh);
            if !prev.is_empty() {
                self.completed_bytes = self
                    .completed_bytes
                    .saturating_add(prev.capacity().saturating_mul(size_of::<GlobalDictEntry>()));
                self.completed_parts[part_idx].push(prev);
            }
        }
        active.extend_from_slice(entries);
        #[cfg(test)]
        {
            self.scattered_entries = self.scattered_entries.saturating_add(entries.len());
        }
        Ok(())
    }

    /// Returns heap bytes currently retained across all partition blocks,
    /// owner-run handle list, key deduplication set, and the dedup front.
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        let active: usize = self
            .active_parts
            .iter()
            .map(|b| b.capacity().saturating_mul(size_of::<GlobalDictEntry>()))
            .sum();
        let run_handles = self
            .owner_runs
            .capacity()
            .saturating_mul(size_of::<OwnerRunRef>());
        let key_set_bytes = hashset_owner_run_key_bytes(self.owner_run_keys.capacity());
        self.completed_bytes
            .saturating_add(active)
            .saturating_add(run_handles)
            .saturating_add(key_set_bytes)
            .saturating_add(self.dedup_front.allocated_bytes())
    }

    /// Returns bytes currently retained by the worker-local owner-run handle
    /// list and deduplication key set (released upon cross-worker combination).
    #[inline]
    #[must_use]
    fn owner_run_tracking_bytes(&self) -> usize {
        self.owner_runs
            .capacity()
            .saturating_mul(size_of::<OwnerRunRef>())
            .saturating_add(hashset_owner_run_key_bytes(self.owner_run_keys.capacity()))
    }

    /// Finalizes all partitions and returns their dynamic block lists plus
    /// admitted immutable [`DictOwnerRuns`] handles for merge handoff.
    fn finish(mut self) -> GlobalDictFinishParts {
        for (p, active) in self.active_parts.into_iter().enumerate() {
            if !active.is_empty() {
                self.completed_parts[p].push(active);
            }
        }
        (self.completed_parts, self.owner_runs)
    }
}

/// Stack-resident 32-way SWWC burst stage for [`GlobalDictStream`].
struct GlobalDictSwwcStage {
    /// Per-partition staged entries (`32 × 4`).
    buf: [[GlobalDictEntry; DISTINCT_SWWC_BURST]; DISTINCT_PARTITIONS],
    /// Number of staged entries per partition.
    lens: [u8; DISTINCT_PARTITIONS],
}

impl GlobalDictSwwcStage {
    /// Creates an empty stack-resident [`GlobalDictSwwcStage`].
    #[inline]
    #[must_use]
    fn new() -> Self {
        Self {
            buf: [[GlobalDictEntry::ZERO; DISTINCT_SWWC_BURST]; DISTINCT_PARTITIONS],
            lens: [0; DISTINCT_PARTITIONS],
        }
    }

    /// Probes the stream's dedup front and stages surviving 16-byte entries
    /// into partition `val_hash & (DISTINCT_PARTITIONS - 1)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    fn try_push(
        &mut self,
        entry: GlobalDictEntry,
        dicts: &DictRegistry,
        stream: &mut GlobalDictStream,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let part_idx = usize::try_from(entry.val_hash & ((DISTINCT_PARTITIONS - 1) as u64))
            .expect("partition index fits in usize");
        let cur = usize::from(self.lens[part_idx]);
        let pending_block_bytes = if stream.active_parts[part_idx].len().saturating_add(cur + 1)
            > stream.active_parts[part_idx].capacity()
        {
            DISTINCT_BLOCK_CAP.saturating_mul(size_of::<GlobalDictEntry>())
        } else {
            0
        };
        if stream
            .dedup_front
            .try_absorb(entry, dicts, budget, pending_block_bytes)?
        {
            return Ok(());
        }
        self.buf[part_idx][cur] = entry;
        if cur + 1 == DISTINCT_SWWC_BURST {
            stream.try_push_burst(part_idx, &self.buf[part_idx], budget)?;
            self.lens[part_idx] = 0;
        } else {
            self.lens[part_idx] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
        Ok(())
    }

    /// Flushes all remaining staged bursts into `stream`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    fn try_flush(
        &mut self,
        stream: &mut GlobalDictStream,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        for part_idx in 0..DISTINCT_PARTITIONS {
            let len = usize::from(self.lens[part_idx]);
            if len > 0 {
                stream.try_push_burst(part_idx, &self.buf[part_idx][..len], budget)?;
                self.lens[part_idx] = 0;
            }
        }
        Ok(())
    }
}

/// Reusable scratch table deduplicating compact 16-byte [`GlobalDictEntry`]
/// items by `(val_hash, bytes)` resolving bytes from [`DictRegistry`] only on
/// hash match.
struct GlobalDictDedupScratch {
    /// Open-addressed fingerprint hash table mapping `val_hash -> seen index`.
    table: FlatTagTable<u32>,
    /// Unique entries retained for collision verification.
    seen: Vec<GlobalDictEntry>,
    /// Remaining insertions guaranteed not to grow `table`.
    headroom: usize,
}

impl GlobalDictDedupScratch {
    /// Creates an empty [`GlobalDictDedupScratch`].
    #[must_use]
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            seen: Vec::new(),
            headroom: 0,
        }
    }

    /// Estimates heap bytes required by [`Self::with_capacity`].
    fn estimate_capacity_bytes(init_cap: usize) -> usize {
        estimate_flat_tag_table_bytes(init_cap)
            .saturating_add(init_cap.saturating_mul(size_of::<GlobalDictEntry>()))
    }

    /// Creates a [`GlobalDictDedupScratch`] pre-sized for `init_cap` entries.
    fn with_capacity(init_cap: usize) -> Self {
        let table = FlatTagTable::with_capacity(init_cap);
        let headroom = flat_tag_table_insert_headroom(&table);
        Self {
            table,
            seen: Vec::with_capacity(init_cap),
            headroom,
        }
    }

    /// Clears all buffered entries while retaining capacities.
    fn reset(&mut self) {
        self.table.clear();
        self.seen.clear();
        self.headroom = flat_tag_table_insert_headroom(&self.table);
    }

    /// Estimates heap bytes currently retained by this scratch owner.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.table.allocation_size().saturating_add(
            self.seen
                .capacity()
                .saturating_mul(size_of::<GlobalDictEntry>()),
        )
    }

    /// Probes or inserts `entry`, pre-admitting any table or vector growth via
    /// `tracked` before mutating state, with an `O(1)` headroom fast path and
    /// exact byte equality verification via `dicts.eq_ref`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    fn try_insert(
        &mut self,
        entry: GlobalDictEntry,
        dicts: &DictRegistry,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<bool> {
        let h = entry.val_hash;
        let th = table_hash(h);
        if self.headroom > 0 && self.seen.len() < self.seen.capacity() {
            let next_idx = u32::try_from(self.seen.len()).expect("distinct count fits in u32");
            let seen_ref = &self.seen;
            let (_, inserted) = self.table.get_or_insert_with(
                th,
                |&idx| {
                    let existing = seen_ref[idx as usize];
                    existing.val_hash == h && dicts.eq_ref(existing.code_ref, entry.code_ref)
                },
                |&idx| table_hash(seen_ref[idx as usize].val_hash),
                || next_idx,
            );
            if inserted {
                self.seen.push(entry);
                self.headroom -= 1;
            }
            return Ok(inserted);
        }
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let vec_growth = vec_growth_bytes_for(&self.seen, 1);
        let total_peak = table_peak.saturating_add(vec_growth);
        let mut old_table_bytes = 0usize;
        if total_peak > 0 {
            let seen_ref = &self.seen;
            if self
                .table
                .find(th, |&idx| {
                    let existing = seen_ref[idx as usize];
                    existing.val_hash == h && dicts.eq_ref(existing.code_ref, entry.code_ref)
                })
                .is_some()
            {
                return Ok(false);
            }
            old_table_bytes = self.table.allocation_size();
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(total_peak),
            )?;
        }

        let next_idx = u32::try_from(self.seen.len()).expect("distinct count fits in u32");
        let seen_ref = &self.seen;
        let (_, inserted) = self.table.get_or_insert_with(
            th,
            |&idx| {
                let existing = seen_ref[idx as usize];
                existing.val_hash == h && dicts.eq_ref(existing.code_ref, entry.code_ref)
            },
            |&idx| table_hash(seen_ref[idx as usize].val_hash),
            || next_idx,
        );
        if inserted {
            self.seen.push(entry);
            if table_peak > 0 && old_table_bytes > 0 {
                tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))?;
            }
            self.headroom = flat_tag_table_insert_headroom(&self.table);
        }
        Ok(inserted)
    }
}

/// Scatters one partition's [`GlobalDictEntry`] chunks into 64 L2-resident
/// sub-buckets by `(val_hash >> 5) & 63`, draining `ingest_res` as input
/// chunks are consumed.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
fn scatter_global_dict_sub_buckets(
    mut chunks: Vec<Vec<GlobalDictEntry>>,
    total_entries: usize,
    tracked: &mut TrackedReservation,
    ingest_res: Option<&IngestReservationPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(Vec<Vec<GlobalDictEntry>>, usize)> {
    const SUB_BUCKET_SHIFT: u32 = DISTINCT_PARTITIONS.trailing_zeros();
    const SUB_BUCKET_MASK: u64 = (DISTINCT_SUB_BUCKETS - 1) as u64;

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let mut counts = [0usize; DISTINCT_SUB_BUCKETS];
    for chunk in &chunks {
        for (i, entry) in chunk.iter().enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let sb = usize::try_from((entry.val_hash >> SUB_BUCKET_SHIFT) & SUB_BUCKET_MASK)
                .expect("sub-bucket index fits in usize");
            counts[sb] += 1;
        }
    }
    let est_sb_bytes = total_entries.saturating_mul(size_of::<GlobalDictEntry>());
    tracked.sync_exact(est_sb_bytes)?;
    let mut sub_buckets: Vec<Vec<GlobalDictEntry>> =
        counts.iter().map(|&c| Vec::with_capacity(c)).collect();
    let sb_bytes: usize = sub_buckets
        .iter()
        .map(|b| b.capacity().saturating_mul(size_of::<GlobalDictEntry>()))
        .sum();
    tracked.sync_exact(sb_bytes)?;

    for chunk in chunks.drain(..) {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let freed = chunk
            .capacity()
            .saturating_mul(size_of::<GlobalDictEntry>());
        for (i, entry) in chunk.into_iter().enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let sb = usize::try_from((entry.val_hash >> SUB_BUCKET_SHIFT) & SUB_BUCKET_MASK)
                .expect("sub-bucket index fits in usize");
            sub_buckets[sb].push(entry);
        }
        if let Some(p1) = ingest_res {
            p1.release(freed);
        }
    }
    Ok((sub_buckets, sb_bytes))
}

/// Deduplicates one partition of compact 16-byte [`GlobalDictEntry`] chunks
/// directly against `dicts`, returning the exact unique count for
/// `Single`/`Final` mode without materializing any strings.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
fn dedup_global_dict_counts(
    mut chunks: Vec<Vec<GlobalDictEntry>>,
    dicts: &DictRegistry,
    ctx: &DedupContext<'_>,
) -> DataFusionResult<u64> {
    const PREFETCH_DIST: usize = 8;

    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_entries: usize = chunks.iter().map(Vec::len).sum();
    if total_entries == 0 {
        return Ok(0);
    }

    let mut tracked = TrackedReservation::new("FusedDistinct::global_dict_dedup", ctx.memory_pool);
    if total_entries <= DISTINCT_DIRECT_THRESHOLD {
        let init_cap = total_entries.min(16_384);
        tracked.sync_exact(GlobalDictDedupScratch::estimate_capacity_bytes(init_cap))?;
        let mut dedup = GlobalDictDedupScratch::with_capacity(init_cap);
        tracked.sync(dedup.allocated_bytes())?;
        let mut count = 0u64;
        for chunk in chunks.drain(..) {
            if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let freed = chunk
                .capacity()
                .saturating_mul(size_of::<GlobalDictEntry>());
            for (i, entry) in chunk.into_iter().enumerate() {
                if i.is_multiple_of(4_096)
                    && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if dedup.try_insert(entry, dicts, &mut tracked, 0)? {
                    count = count.saturating_add(1);
                }
            }
            if let Some(p1) = ctx.ingest_res {
                p1.release(freed);
            }
        }
        tracked.sync_exact(0)?;
        return Ok(count);
    }

    let (mut sub_buckets, sb_bytes) = scatter_global_dict_sub_buckets(
        chunks,
        total_entries,
        &mut tracked,
        ctx.ingest_res,
        ctx.cancel,
    )?;

    let mut remaining_sb_bytes = sb_bytes;
    let mut dedup = GlobalDictDedupScratch::new();
    let mut count = 0u64;

    for bucket in sub_buckets.drain(..) {
        if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let bucket_cap_bytes = bucket
            .capacity()
            .saturating_mul(size_of::<GlobalDictEntry>());
        if !bucket.is_empty() {
            dedup.reset();
            let prime = bucket.len().min(PREFETCH_DIST);
            for entry in &bucket[..prime] {
                dedup.table.prefetch(table_hash(entry.val_hash));
            }
            let mut prev_entry: Option<GlobalDictEntry> = None;
            for (i, &entry) in bucket.iter().enumerate() {
                if i.is_multiple_of(4_096)
                    && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if let Some(future) = bucket.get(i + PREFETCH_DIST) {
                    dedup.table.prefetch(table_hash(future.val_hash));
                    prefetch_slice_element(&bucket, i + PREFETCH_DIST);
                }
                if let Some(prev) = prev_entry
                    && prev.val_hash == entry.val_hash
                    && prev.code_ref == entry.code_ref
                {
                    continue;
                }
                prev_entry = Some(entry);
                if dedup.try_insert(entry, dicts, &mut tracked, remaining_sb_bytes)? {
                    count = count.saturating_add(1);
                }
            }
        }
        drop(bucket);
        remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
        tracked.sync(remaining_sb_bytes.saturating_add(dedup.allocated_bytes()))?;
    }
    tracked.sync_exact(0)?;
    Ok(count)
}

/// Deduplicates one partition of compact 16-byte [`GlobalDictEntry`] chunks
/// directly against `dicts`, invoking `on_unique_bytes` only for deduplicated
/// survivors in `Partial` mode.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
fn dedup_global_dict_values(
    mut chunks: Vec<Vec<GlobalDictEntry>>,
    dicts: &DictRegistry,
    ctx: &DedupContext<'_>,
    mut on_unique_bytes: impl FnMut(&[u8]) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    const PREFETCH_DIST: usize = 8;

    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_entries: usize = chunks.iter().map(Vec::len).sum();
    if total_entries == 0 {
        return Ok(());
    }

    let mut tracked = TrackedReservation::new("FusedDistinct::global_dict_dedup", ctx.memory_pool);
    if total_entries <= DISTINCT_DIRECT_THRESHOLD {
        let init_cap = total_entries.min(16_384);
        tracked.sync_exact(GlobalDictDedupScratch::estimate_capacity_bytes(init_cap))?;
        let mut dedup = GlobalDictDedupScratch::with_capacity(init_cap);
        tracked.sync(dedup.allocated_bytes())?;
        for chunk in chunks.drain(..) {
            if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let freed = chunk
                .capacity()
                .saturating_mul(size_of::<GlobalDictEntry>());
            for (i, entry) in chunk.into_iter().enumerate() {
                if i.is_multiple_of(4_096)
                    && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if dedup.try_insert(entry, dicts, &mut tracked, 0)? {
                    on_unique_bytes(dicts.get_bytes(entry.code_ref))?;
                }
            }
            if let Some(p1) = ctx.ingest_res {
                p1.release(freed);
            }
        }
        tracked.sync_exact(0)?;
        return Ok(());
    }

    let (mut sub_buckets, sb_bytes) = scatter_global_dict_sub_buckets(
        chunks,
        total_entries,
        &mut tracked,
        ctx.ingest_res,
        ctx.cancel,
    )?;

    let mut remaining_sb_bytes = sb_bytes;
    let mut dedup = GlobalDictDedupScratch::new();

    for bucket in sub_buckets.drain(..) {
        if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let bucket_cap_bytes = bucket
            .capacity()
            .saturating_mul(size_of::<GlobalDictEntry>());
        if !bucket.is_empty() {
            dedup.reset();
            let prime = bucket.len().min(PREFETCH_DIST);
            for entry in &bucket[..prime] {
                dedup.table.prefetch(table_hash(entry.val_hash));
            }
            for (i, &entry) in bucket.iter().enumerate() {
                if i.is_multiple_of(4_096)
                    && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if let Some(future) = bucket.get(i + PREFETCH_DIST) {
                    dedup.table.prefetch(table_hash(future.val_hash));
                    prefetch_slice_element(&bucket, i + PREFETCH_DIST);
                }
                if dedup.try_insert(entry, dicts, &mut tracked, remaining_sb_bytes)? {
                    on_unique_bytes(dicts.get_bytes(entry.code_ref))?;
                }
            }
        }
        drop(bucket);
        remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
        tracked.sync(remaining_sb_bytes.saturating_add(dedup.allocated_bytes()))?;
    }
    tracked.sync_exact(0)?;
    Ok(())
}

/// Tagged byte-slice reference used only when a single global
/// `COUNT(DISTINCT bytes)` partition receives both zero-copy dictionary entries
/// and [`ByteArena`]-backed non-dictionary entries.
#[derive(Clone, Copy)]
enum MixedGlobalByteEntry {
    /// Dictionary-backed entry resolved from [`DictRegistry`].
    Dict(GlobalDictEntry),
    /// Arena-backed entry resolved from [`ByteArena`].
    Arena(ArenaStr),
}

impl MixedGlobalByteEntry {
    /// Returns the precomputed 64-bit hash of this entry.
    #[inline]
    const fn val_hash(self) -> u64 {
        match self {
            Self::Dict(d) => d.val_hash,
            Self::Arena(a) => a.hash,
        }
    }

    /// Resolves the raw bytes from `dicts` or `arena`.
    #[inline]
    fn as_bytes<'a>(self, arena: &'a ByteArena, dicts: &'a DictRegistry) -> &'a [u8] {
        match self {
            Self::Dict(d) => dicts.get_bytes(d.code_ref),
            Self::Arena(a) => arena.as_bytes(a),
        }
    }
}

/// Deduplicates one partition `part_idx` of pre-bucketed immutable
/// [`DictOwnerRuns`] (optionally combined with dynamic [`GlobalDictEntry`]
/// chunks from uncached dictionaries) directly against `dicts` without
/// re-scattering cached runs, using batched bounds prefetching and exact
/// collision verification.
///
/// When `emit_bytes` is `Some`, invokes it for each unique survivor (`Partial`
/// mode); always returns the exact unique count for `part_idx`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
fn dedup_global_dict_with_owner_runs(
    part_idx: usize,
    owner_runs: &[OwnerRunRef],
    dict_chunks: Vec<Vec<GlobalDictEntry>>,
    dicts: &DictRegistry,
    ctx: &DedupContext<'_>,
    mut on_unique_bytes: Option<UniqueBytesCallback<'_>>,
) -> DataFusionResult<u64> {
    const BOUNDS_CHUNK: usize = 64;
    const RUN_PREFETCH_DIST: usize = 8;
    const ENTRY_PREFETCH_DIST: usize = 8;

    const _: () = assert!(OWNER_RUN_PARTITIONS == DISTINCT_PARTITIONS);
    const _: () = assert!(OWNER_RUN_SUB_BUCKETS == DISTINCT_SUB_BUCKETS);

    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let dyn_entries: usize = dict_chunks.iter().map(Vec::len).sum();
    if owner_runs.is_empty() && dyn_entries == 0 {
        return Ok(0);
    }

    let mut tracked =
        TrackedReservation::new("FusedDistinct::global_dict_owner_runs", ctx.memory_pool);
    let (mut dyn_sub_buckets, mut remaining_sb_bytes) = if dyn_entries > 0 {
        let (sbs, sb_bytes) = scatter_global_dict_sub_buckets(
            dict_chunks,
            dyn_entries,
            &mut tracked,
            ctx.ingest_res,
            ctx.cancel,
        )?;
        (Some(sbs), sb_bytes)
    } else {
        (None, 0usize)
    };

    let mut dedup = GlobalDictDedupScratch::new();
    let mut count = 0u64;
    let mut bounds_buf = [(0usize, 0usize); BOUNDS_CHUNK];

    for sb in 0..OWNER_RUN_SUB_BUCKETS {
        if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        dedup.reset();

        for run_chunk in owner_runs.chunks(BOUNDS_CHUNK) {
            for (dst, (_, run)) in bounds_buf.iter_mut().zip(run_chunk) {
                *dst = run.bucket_bounds(part_idx, sb);
            }
            let prefetch_run = |k: usize| {
                if let (Some((_, run)), Some(&(lo, hi))) = (run_chunk.get(k), bounds_buf.get(k))
                    && hi > lo
                {
                    prefetch_slice_element(run.slice(lo, hi), 0);
                }
            };
            for k in 0..RUN_PREFETCH_DIST.min(run_chunk.len()) {
                prefetch_run(k);
            }
            for (k, ((dict_id, run), &(lo, hi))) in run_chunk.iter().zip(&bounds_buf).enumerate() {
                prefetch_run(k + RUN_PREFETCH_DIST);
                if hi <= lo {
                    continue;
                }
                let entries = run.slice(lo, hi);
                let prime = entries.len().min(ENTRY_PREFETCH_DIST);
                for entry in &entries[..prime] {
                    dedup.table.prefetch(table_hash(entry.val_hash));
                }
                for (i, &run_entry) in entries.iter().enumerate() {
                    if i.is_multiple_of(4_096)
                        && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    if let Some(future) = entries.get(i + ENTRY_PREFETCH_DIST) {
                        dedup.table.prefetch(table_hash(future.val_hash));
                    }
                    let entry = GlobalDictEntry {
                        val_hash: run_entry.val_hash,
                        code_ref: DictCodeRef::new(*dict_id, run_entry.code),
                    };
                    if dedup.try_insert(entry, dicts, &mut tracked, remaining_sb_bytes)? {
                        count = count.saturating_add(1);
                        if let Some(cb) = on_unique_bytes.as_deref_mut() {
                            cb(dicts.get_bytes(entry.code_ref))?;
                        }
                    }
                }
            }
        }

        if let Some(ref mut sbs) = dyn_sub_buckets {
            let bucket = std::mem::take(&mut sbs[sb]);
            let bucket_cap_bytes = bucket
                .capacity()
                .saturating_mul(size_of::<GlobalDictEntry>());
            if !bucket.is_empty() {
                let prime = bucket.len().min(ENTRY_PREFETCH_DIST);
                for entry in &bucket[..prime] {
                    dedup.table.prefetch(table_hash(entry.val_hash));
                }
                for (i, &entry) in bucket.iter().enumerate() {
                    if i.is_multiple_of(4_096)
                        && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    if let Some(future) = bucket.get(i + ENTRY_PREFETCH_DIST) {
                        dedup.table.prefetch(table_hash(future.val_hash));
                        prefetch_slice_element(&bucket, i + ENTRY_PREFETCH_DIST);
                    }
                    if dedup.try_insert(entry, dicts, &mut tracked, remaining_sb_bytes)? {
                        count = count.saturating_add(1);
                        if let Some(cb) = on_unique_bytes.as_deref_mut() {
                            cb(dicts.get_bytes(entry.code_ref))?;
                        }
                    }
                }
            }
            drop(bucket);
            remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
            tracked.sync(remaining_sb_bytes.saturating_add(dedup.allocated_bytes()))?;
        }
    }

    tracked.sync_exact(0)?;
    Ok(count)
}

/// Deduplicates a rare mixed global `COUNT(DISTINCT bytes)` partition holding
/// dictionary-backed [`GlobalDictEntry`] chunks, prepared [`DictOwnerRuns`],
/// and arena-backed [`DistinctPair<(), ArenaStr>`] chunks.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
fn dedup_global_mixed_bytes(
    part_idx: usize,
    owner_runs: &[(u32, Arc<DictOwnerRuns>)],
    mut dict_chunks: Vec<Vec<GlobalDictEntry>>,
    mut arena_chunks: Vec<Vec<DistinctPair<(), ArenaStr>>>,
    dicts: &DictRegistry,
    ctx: &DedupContext<'_>,
    mut on_unique_bytes: impl FnMut(&[u8]) -> DataFusionResult<()>,
) -> DataFusionResult<u64> {
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let owner_run_total: usize = owner_runs
        .iter()
        .map(|(_, r)| r.partition(part_idx).len())
        .sum();
    let total = owner_run_total
        .saturating_add(dict_chunks.iter().map(Vec::len).sum::<usize>())
        .saturating_add(arena_chunks.iter().map(Vec::len).sum::<usize>());
    if total == 0 {
        return Ok(0);
    }

    let mut tracked = TrackedReservation::new("FusedDistinct::global_mixed_dedup", ctx.memory_pool);
    let init_cap = total.min(16_384);
    tracked.sync_exact(
        estimate_flat_tag_table_bytes(init_cap)
            .saturating_add(init_cap.saturating_mul(size_of::<MixedGlobalByteEntry>())),
    )?;
    let mut table = FlatTagTable::with_capacity(init_cap);
    let mut seen: Vec<MixedGlobalByteEntry> = Vec::with_capacity(init_cap);
    let mut count = 0u64;

    let mut insert_one = |entry: MixedGlobalByteEntry| -> DataFusionResult<bool> {
        let h = entry.val_hash();
        let th = table_hash(h);
        let table_peak = flat_tag_table_next_growth_peak(&table);
        let vec_growth = vec_growth_bytes_for(&seen, 1);
        let total_peak = table_peak.saturating_add(vec_growth);
        let mut old_table_bytes = 0usize;
        if total_peak > 0 {
            let bytes = entry.as_bytes(ctx.arena, dicts);
            let seen_ref = &seen;
            if table
                .find(th, |&idx| {
                    let existing = seen_ref[idx as usize];
                    existing.val_hash() == h && existing.as_bytes(ctx.arena, dicts) == bytes
                })
                .is_some()
            {
                return Ok(false);
            }
            old_table_bytes = table.allocation_size();
            let cur = table.allocation_size().saturating_add(
                seen.capacity()
                    .saturating_mul(size_of::<MixedGlobalByteEntry>()),
            );
            tracked.try_grow_to(cur.saturating_add(total_peak))?;
        }
        let bytes = entry.as_bytes(ctx.arena, dicts);
        let next_idx = u32::try_from(seen.len()).expect("distinct count fits in u32");
        let seen_ref = &seen;
        let (_, inserted) = table.get_or_insert_with(
            th,
            |&idx| {
                let existing = seen_ref[idx as usize];
                existing.val_hash() == h && existing.as_bytes(ctx.arena, dicts) == bytes
            },
            |&idx| table_hash(seen_ref[idx as usize].val_hash()),
            || next_idx,
        );
        if inserted {
            seen.push(entry);
            if table_peak > 0 && old_table_bytes > 0 {
                let cur = table.allocation_size().saturating_add(
                    seen.capacity()
                        .saturating_mul(size_of::<MixedGlobalByteEntry>()),
                );
                tracked.sync(cur)?;
            }
        }
        Ok(inserted)
    };

    for (dict_id, run) in owner_runs {
        if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        for (i, &run_entry) in run.partition(part_idx).iter().enumerate() {
            if i.is_multiple_of(4_096) && ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let d = GlobalDictEntry {
                val_hash: run_entry.val_hash,
                code_ref: DictCodeRef::new(*dict_id, run_entry.code),
            };
            if insert_one(MixedGlobalByteEntry::Dict(d))? {
                count = count.saturating_add(1);
                on_unique_bytes(dicts.get_bytes(d.code_ref))?;
            }
        }
    }
    for chunk in dict_chunks.drain(..) {
        if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let freed = chunk
            .capacity()
            .saturating_mul(size_of::<GlobalDictEntry>());
        for (i, d) in chunk.into_iter().enumerate() {
            if i.is_multiple_of(4_096) && ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let entry = MixedGlobalByteEntry::Dict(d);
            if insert_one(entry)? {
                count = count.saturating_add(1);
                on_unique_bytes(dicts.get_bytes(d.code_ref))?;
            }
        }
        if let Some(p1) = ctx.ingest_res {
            p1.release(freed);
        }
    }
    for chunk in arena_chunks.drain(..) {
        if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let freed = chunk
            .capacity()
            .saturating_mul(size_of::<DistinctPair<(), ArenaStr>>());
        for (i, p) in chunk.into_iter().enumerate() {
            if i.is_multiple_of(4_096) && ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let entry = MixedGlobalByteEntry::Arena(p.val);
            if insert_one(entry)? {
                count = count.saturating_add(1);
                on_unique_bytes(ctx.arena.as_bytes(p.val))?;
            }
        }
        if let Some(p1) = ctx.ingest_res {
            p1.release(freed);
        }
    }
    tracked.sync_exact(0)?;
    Ok(count)
}

/// Returns `true` when a group column of Arrow type `dt` is string or binary
/// (directly or dictionary-encoded) and eligible for zero-copy [`DictCodeRef`]
/// grouped distinct execution.
#[inline]
fn is_str_group_type(dt: &DataType) -> bool {
    let logical = match dt {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    };
    matches!(
        logical,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    )
}

/// Compact 24-byte `(DictCodeRef, V, pair_hash)` pair for dictionary-grouped
/// `COUNT(DISTINCT)` streams, halving scatter/dedup DRAM traffic relative to
/// 48-byte `DistinctPair<FusedGroupKey, i64>` with zero [`ByteArena`] copies.
#[derive(Clone, Copy, Debug)]
struct DictDistinctPair<V: DistinctValue> {
    /// Compact 8-byte dictionary group key (`DictCodeRef::NULL` = SQL `NULL`).
    key: DictCodeRef,
    /// Native distinct value (`i32`, `i64`, `u64`, or `ArenaStr`).
    val: V,
    /// Precomputed canonical 64-bit hash of `(key, val)`.
    pair_hash: u64,
}

const _: () = assert!(size_of::<DictDistinctPair<i64>>() == 24);
const _: () = assert!(size_of::<DictDistinctPair<i32>>() == 24);
const _: () = assert!(size_of::<DictDistinctPair<u64>>() == 24);

impl<V: DistinctValue> DictDistinctPair<V> {
    /// Zero placeholder used to initialize stack SWWC staging slots.
    const ZERO: Self = Self {
        key: DictCodeRef::NULL,
        val: V::ZERO,
        pair_hash: 0,
    };

    /// Constructs a [`DictDistinctPair`] from `(key, val, pair_hash)`.
    #[inline]
    #[must_use]
    const fn new(key: DictCodeRef, val: V, pair_hash: u64) -> Self {
        Self {
            key,
            val,
            pair_hash,
        }
    }
}

/// One slot inside a worker's direct-mapped [`DictLocalDedupFront`].
#[derive(Clone, Copy)]
struct DictDirectDedupSlot<V: DistinctValue> {
    /// Non-zero 64-bit mixed pair hash (`0` denotes empty slot).
    hash: u64,
    /// Resident 8-byte dictionary group key.
    key: DictCodeRef,
    /// Resident distinct value.
    val: V,
}

/// Adaptive L2-resident direct-mapped dedup front for [`DictDistinctPair<V>`]
/// streams. Resolves bytes from [`DictRegistry`] only on hash match.
struct DictLocalDedupFront<V: DistinctValue> {
    /// Lazily allocated direct-mapped slots (`0` or [`LOCAL_DEDUP_DIRECT_SLOTS`]).
    slots: Vec<DictDirectDedupSlot<V>>,
    /// Consecutive misses since last hit.
    miss_streak: u32,
    /// Remaining pairs to skip probing while in adaptive bypass mode.
    bypass_remaining: u32,
    /// Duplicates absorbed before SWWC scatter.
    #[cfg(test)]
    hits: usize,
    /// Distinct slots populated at least once.
    #[cfg(test)]
    occupied: usize,
    /// Slot overwrites on collision.
    #[cfg(test)]
    evictions: usize,
    /// Pairs that skipped probing due to adaptive bypass mode.
    #[cfg(test)]
    probes_skipped: usize,
}

impl<V: DistinctValue> DictLocalDedupFront<V> {
    /// Creates an empty [`DictLocalDedupFront`] with zero upfront allocation.
    #[inline]
    #[must_use]
    const fn new() -> Self {
        Self {
            slots: Vec::new(),
            miss_streak: 0,
            bypass_remaining: 0,
            #[cfg(test)]
            hits: 0,
            #[cfg(test)]
            occupied: 0,
            #[cfg(test)]
            evictions: 0,
            #[cfg(test)]
            probes_skipped: 0,
        }
    }

    /// Probes or updates the direct-mapped slot for `pair`, resolving bytes
    /// from `dicts` only on hash match.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if lazy allocation
    /// exceeds `budget`.
    #[inline]
    fn try_absorb(
        &mut self,
        pair: DictDistinctPair<V>,
        arena: &ByteArena,
        dicts: &DictRegistry,
        budget: &mut IngestBudget<'_>,
        pending_block_bytes: usize,
    ) -> DataFusionResult<bool> {
        if self.bypass_remaining > 0 {
            self.bypass_remaining -= 1;
            #[cfg(test)]
            {
                self.probes_skipped = self.probes_skipped.saturating_add(1);
            }
            if self.bypass_remaining == 0 {
                self.miss_streak = LOCAL_DEDUP_BYPASS_MISS_STREAK - LOCAL_DEDUP_REPROBE_WINDOW;
            }
            return Ok(false);
        }

        let nz_hash = if pair.pair_hash == 0 {
            1
        } else {
            pair.pair_hash
        };
        let slot_idx = usize::try_from(nz_hash & ((LOCAL_DEDUP_DIRECT_SLOTS - 1) as u64))
            .expect("direct dedup slot index fits in usize");

        if self.slots.is_empty() {
            let front_bytes =
                LOCAL_DEDUP_DIRECT_SLOTS.saturating_mul(size_of::<DictDirectDedupSlot<V>>());
            if pending_block_bytes > 0 {
                budget.reservation.try_grow_to(
                    budget
                        .accounted
                        .saturating_add(front_bytes)
                        .saturating_add(pending_block_bytes),
                )?;
            }
            budget.pre_admit(front_bytes)?;
            self.slots = vec![
                DictDirectDedupSlot {
                    hash: 0,
                    key: DictCodeRef::NULL,
                    val: V::ZERO,
                };
                LOCAL_DEDUP_DIRECT_SLOTS
            ];
            self.slots[slot_idx] = DictDirectDedupSlot {
                hash: nz_hash,
                key: pair.key,
                val: pair.val,
            };
            self.miss_streak = 1;
            #[cfg(test)]
            {
                self.occupied = 1;
            }
            return Ok(false);
        }

        let slot = &mut self.slots[slot_idx];
        if slot.hash == nz_hash
            && dicts.eq_ref(slot.key, pair.key)
            && slot.val.eq_val(pair.val, arena)
        {
            self.miss_streak = 0;
            #[cfg(test)]
            {
                self.hits = self.hits.saturating_add(1);
            }
            return Ok(true);
        }

        #[cfg(test)]
        {
            if slot.hash == 0 {
                self.occupied = self.occupied.saturating_add(1);
            } else {
                self.evictions = self.evictions.saturating_add(1);
            }
        }
        *slot = DictDirectDedupSlot {
            hash: nz_hash,
            key: pair.key,
            val: pair.val,
        };
        self.miss_streak = self.miss_streak.saturating_add(1);
        if self.miss_streak >= LOCAL_DEDUP_BYPASS_MISS_STREAK {
            self.bypass_remaining = LOCAL_DEDUP_REPROBE_INTERVAL;
        }
        Ok(false)
    }

    /// Drops all heap buffers retained by this dedup front before merge.
    fn release(&mut self) {
        self.slots = Vec::new();
        self.miss_streak = 0;
        self.bypass_remaining = 0;
    }

    /// Returns heap bytes currently retained by this dedup front.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.slots
            .capacity()
            .saturating_mul(size_of::<DictDirectDedupSlot<V>>())
    }
}

/// Worker-local 32-partition stream of compact [`DictDistinctPair<V>`] entries
/// for dictionary-grouped `COUNT(DISTINCT)` queries.
struct DictDistinctWorkerStream<V: DistinctValue> {
    /// 1-register consecutive-run deduplication register.
    last: Option<(DictCodeRef, V)>,
    /// Adaptive direct-mapped dedup front absorbing non-adjacent duplicates.
    dedup_front: DictLocalDedupFront<V>,
    /// Completed fixed-capacity blocks per radix partition.
    completed_parts: [Vec<Vec<DictDistinctPair<V>>>; DISTINCT_PARTITIONS],
    /// Active fixed-capacity block per radix partition.
    active_parts: [Vec<DictDistinctPair<V>>; DISTINCT_PARTITIONS],
    /// Running total of heap bytes in `completed_parts`.
    completed_bytes: usize,
    /// Total pairs scattered into partition blocks.
    #[cfg(test)]
    scattered_pairs: usize,
}

impl<V: DistinctValue> DictDistinctWorkerStream<V> {
    /// Creates an empty [`DictDistinctWorkerStream`].
    #[must_use]
    fn new() -> Self {
        Self {
            last: None,
            dedup_front: DictLocalDedupFront::new(),
            completed_parts: std::array::from_fn(|_| Vec::new()),
            active_parts: std::array::from_fn(|_| Vec::new()),
            completed_bytes: 0,
            #[cfg(test)]
            scattered_pairs: 0,
        }
    }

    /// Releases the worker-local dedup front before merge starts.
    fn release_dedup_front(&mut self) {
        self.dedup_front.release();
    }

    /// Returns `true` when this stream contains zero pairs across all partitions.
    #[must_use]
    fn is_empty(&self) -> bool {
        self.completed_bytes == 0 && self.active_parts.iter().all(Vec::is_empty)
    }

    /// Appends a burst of [`DictDistinctPair<V>`] entries to partition
    /// `part_idx`, pre-admitting any newly rolled block via `budget`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    fn try_push_burst(
        &mut self,
        part_idx: usize,
        pairs: &[DictDistinctPair<V>],
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let active = &mut self.active_parts[part_idx];
        if active.len().saturating_add(pairs.len()) > active.capacity() {
            let new_cap = DISTINCT_BLOCK_CAP.max(pairs.len());
            budget.pre_admit(new_cap.saturating_mul(size_of::<DictDistinctPair<V>>()))?;
            let fresh = Vec::with_capacity(new_cap);
            let prev = std::mem::replace(active, fresh);
            if !prev.is_empty() {
                self.completed_bytes = self.completed_bytes.saturating_add(
                    prev.capacity()
                        .saturating_mul(size_of::<DictDistinctPair<V>>()),
                );
                self.completed_parts[part_idx].push(prev);
            }
        }
        active.extend_from_slice(pairs);
        #[cfg(test)]
        {
            self.scattered_pairs = self.scattered_pairs.saturating_add(pairs.len());
        }
        Ok(())
    }

    /// Returns heap bytes currently retained across all partition blocks and
    /// the dedup front.
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        let active: usize = self
            .active_parts
            .iter()
            .map(|b| {
                b.capacity()
                    .saturating_mul(size_of::<DictDistinctPair<V>>())
            })
            .sum();
        self.completed_bytes
            .saturating_add(active)
            .saturating_add(self.dedup_front.allocated_bytes())
    }

    /// Finalizes all partitions and returns their block lists for merge handoff.
    fn finish(mut self) -> [Vec<Vec<DictDistinctPair<V>>>; DISTINCT_PARTITIONS] {
        for (p, active) in self.active_parts.into_iter().enumerate() {
            if !active.is_empty() {
                self.completed_parts[p].push(active);
            }
        }
        self.completed_parts
    }
}

/// Stack-resident 32-way SWWC burst stage for [`DictDistinctWorkerStream<V>`].
struct DictDistinctSwwcStage<V: DistinctValue> {
    /// Per-partition staged pairs (`32 × 4`).
    buf: [[DictDistinctPair<V>; DISTINCT_SWWC_BURST]; DISTINCT_PARTITIONS],
    /// Number of staged entries per partition.
    lens: [u8; DISTINCT_PARTITIONS],
    /// Staged 1-register consecutive-run cache committed back on `try_flush`.
    staged_last: Option<(DictCodeRef, V)>,
}

impl<V: DistinctValue> DictDistinctSwwcStage<V> {
    /// Creates a [`DictDistinctSwwcStage`] seeded with `stream.last`.
    #[inline]
    #[must_use]
    fn from_stream(stream: &DictDistinctWorkerStream<V>) -> Self {
        Self {
            buf: [[DictDistinctPair::ZERO; DISTINCT_SWWC_BURST]; DISTINCT_PARTITIONS],
            lens: [0; DISTINCT_PARTITIONS],
            staged_last: stream.last,
        }
    }

    /// Updates `staged_last` without mutating `stream.last` until `try_flush`.
    #[inline]
    fn set_staged_last(&mut self, last: Option<(DictCodeRef, V)>) {
        self.staged_last = last;
    }

    /// Deduplicates `(group_key, val)` against `staged_last` and the stream's
    /// dedup front, staging surviving pairs into partition `group_hash & 31`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    fn try_push(
        &mut self,
        group: (DictCodeRef, u64),
        value: (V, u64),
        arena: &ByteArena,
        dicts: &DictRegistry,
        stream: &mut DictDistinctWorkerStream<V>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let (gk, gh) = group;
        let (val, vh) = value;
        if let Some((lk, lv)) = self.staged_last
            && dicts.eq_ref(lk, gk)
            && lv.eq_val(val, arena)
        {
            return Ok(());
        }
        self.try_push_skip_last((gk, gh), (val, vh), arena, dicts, stream, budget)?;
        self.staged_last = Some((gk, val));
        Ok(())
    }

    /// Same as [`Self::try_push`] when the caller already verified consecutive
    /// inequality via `(code, val)` registers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    fn try_push_skip_last(
        &mut self,
        group: (DictCodeRef, u64),
        value: (V, u64),
        arena: &ByteArena,
        dicts: &DictRegistry,
        stream: &mut DictDistinctWorkerStream<V>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let (gk, gh) = group;
        let (val, vh) = value;
        let ph = combine_pair_hash(gh, vh);
        let pair = DictDistinctPair::new(gk, val, ph);
        let part_idx = usize::try_from(gh & ((DISTINCT_PARTITIONS - 1) as u64))
            .expect("partition index fits in usize");
        let cur = usize::from(self.lens[part_idx]);
        let pending_block_bytes = if stream.active_parts[part_idx].len().saturating_add(cur + 1)
            > stream.active_parts[part_idx].capacity()
        {
            DISTINCT_BLOCK_CAP.saturating_mul(size_of::<DictDistinctPair<V>>())
        } else {
            0
        };
        if stream
            .dedup_front
            .try_absorb(pair, arena, dicts, budget, pending_block_bytes)?
        {
            return Ok(());
        }
        self.buf[part_idx][cur] = pair;
        if cur + 1 == DISTINCT_SWWC_BURST {
            stream.try_push_burst(part_idx, &self.buf[part_idx], budget)?;
            self.lens[part_idx] = 0;
        } else {
            self.lens[part_idx] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
        Ok(())
    }

    /// Flushes all staged bursts into `stream` and commits `staged_last`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    fn try_flush(
        &mut self,
        stream: &mut DictDistinctWorkerStream<V>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        for part_idx in 0..DISTINCT_PARTITIONS {
            let len = usize::from(self.lens[part_idx]);
            if len > 0 {
                stream.try_push_burst(part_idx, &self.buf[part_idx][..len], budget)?;
                self.lens[part_idx] = 0;
            }
        }
        stream.last = self.staged_last;
        Ok(())
    }
}

/// Typed per-distinct-aggregate stream wrapper for [`DictCodeRef`] group keys.
enum TypedDictDistinctStream {
    /// 32-bit signed integer distinct stream.
    I32(DictDistinctWorkerStream<i32>),
    /// 64-bit signed integer distinct stream.
    I64(DictDistinctWorkerStream<i64>),
    /// 64-bit unsigned integer distinct stream.
    U64(DictDistinctWorkerStream<u64>),
    /// Arena-backed byte-slice distinct stream.
    Bytes(DictDistinctWorkerStream<ArenaStr>),
}

impl TypedDictDistinctStream {
    /// Creates an empty [`TypedDictDistinctStream`] for `val_kind`.
    #[must_use]
    fn new(val_kind: DistinctValKind) -> Self {
        match val_kind {
            DistinctValKind::I32 => Self::I32(DictDistinctWorkerStream::new()),
            DistinctValKind::I64 => Self::I64(DictDistinctWorkerStream::new()),
            DistinctValKind::U64 => Self::U64(DictDistinctWorkerStream::new()),
            DistinctValKind::Bytes => Self::Bytes(DictDistinctWorkerStream::new()),
        }
    }

    /// Releases the worker-local dedup front before merge.
    fn release_dedup_front(&mut self) {
        match self {
            Self::I32(s) => s.release_dedup_front(),
            Self::I64(s) => s.release_dedup_front(),
            Self::U64(s) => s.release_dedup_front(),
            Self::Bytes(s) => s.release_dedup_front(),
        }
    }

    /// Returns `true` when this stream contains zero pairs.
    #[must_use]
    fn is_empty(&self) -> bool {
        match self {
            Self::I32(s) => s.is_empty(),
            Self::I64(s) => s.is_empty(),
            Self::U64(s) => s.is_empty(),
            Self::Bytes(s) => s.is_empty(),
        }
    }

    /// Returns `true` when this stream's consecutive-run register is `None`.
    #[cfg(test)]
    fn last_is_none(&self) -> bool {
        match self {
            Self::I32(s) => s.last.is_none(),
            Self::I64(s) => s.last.is_none(),
            Self::U64(s) => s.last.is_none(),
            Self::Bytes(s) => s.last.is_none(),
        }
    }

    /// Returns total pairs scattered into partition blocks.
    #[cfg(test)]
    fn scattered_pairs(&self) -> usize {
        match self {
            Self::I32(s) => s.scattered_pairs,
            Self::I64(s) => s.scattered_pairs,
            Self::U64(s) => s.scattered_pairs,
            Self::Bytes(s) => s.scattered_pairs,
        }
    }

    /// Returns total duplicates absorbed by [`DictLocalDedupFront`].
    #[cfg(test)]
    fn dedup_front_hits(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.hits,
            Self::I64(s) => s.dedup_front.hits,
            Self::U64(s) => s.dedup_front.hits,
            Self::Bytes(s) => s.dedup_front.hits,
        }
    }

    /// Returns total pairs that bypassed [`DictLocalDedupFront`] probing.
    #[cfg(test)]
    fn dedup_front_probes_skipped(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.probes_skipped,
            Self::I64(s) => s.dedup_front.probes_skipped,
            Self::U64(s) => s.dedup_front.probes_skipped,
            Self::Bytes(s) => s.dedup_front.probes_skipped,
        }
    }

    /// Returns total direct-mapped slot evictions in [`DictLocalDedupFront`].
    #[cfg(test)]
    fn dedup_front_evictions(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.evictions,
            Self::I64(s) => s.dedup_front.evictions,
            Self::U64(s) => s.dedup_front.evictions,
            Self::Bytes(s) => s.dedup_front.evictions,
        }
    }

    /// Returns resident entry count in [`DictLocalDedupFront`].
    #[cfg(test)]
    fn dedup_front_len(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.occupied,
            Self::I64(s) => s.dedup_front.occupied,
            Self::U64(s) => s.dedup_front.occupied,
            Self::Bytes(s) => s.dedup_front.occupied,
        }
    }

    /// Returns slot capacity in [`DictLocalDedupFront`].
    #[cfg(test)]
    fn dedup_front_capacity(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.slots.len(),
            Self::I64(s) => s.dedup_front.slots.len(),
            Self::U64(s) => s.dedup_front.slots.len(),
            Self::Bytes(s) => s.dedup_front.slots.len(),
        }
    }

    /// Returns heap bytes currently retained by this stream.
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::I32(s) => s.allocated_bytes(),
            Self::I64(s) => s.allocated_bytes(),
            Self::U64(s) => s.allocated_bytes(),
            Self::Bytes(s) => s.allocated_bytes(),
        }
    }

    /// Finalizes all 32 partitions into [`DictDistinctPartitionChunks`].
    fn finish(self) -> [DictDistinctPartitionChunks; DISTINCT_PARTITIONS] {
        match self {
            Self::I32(s) => s.finish().map(DictDistinctPartitionChunks::I32),
            Self::I64(s) => s.finish().map(DictDistinctPartitionChunks::I64),
            Self::U64(s) => s.finish().map(DictDistinctPartitionChunks::U64),
            Self::Bytes(s) => s.finish().map(DictDistinctPartitionChunks::Bytes),
        }
    }
}

/// Partition-scoped chunks of [`DictDistinctPair<V>`] entries handed from
/// ingest to radix merge and deduplication.
enum DictDistinctPartitionChunks {
    /// 32-bit signed integer distinct pairs.
    I32(Vec<Vec<DictDistinctPair<i32>>>),
    /// 64-bit signed integer distinct pairs.
    I64(Vec<Vec<DictDistinctPair<i64>>>),
    /// 64-bit unsigned integer distinct pairs.
    U64(Vec<Vec<DictDistinctPair<u64>>>),
    /// Arena-backed byte-slice distinct pairs.
    Bytes(Vec<Vec<DictDistinctPair<ArenaStr>>>),
}

impl DictDistinctPartitionChunks {
    /// Returns total pairs across all chunks.
    #[must_use]
    fn total_pairs(&self) -> usize {
        match self {
            Self::I32(c) => c.iter().map(Vec::len).sum(),
            Self::I64(c) => c.iter().map(Vec::len).sum(),
            Self::U64(c) => c.iter().map(Vec::len).sum(),
            Self::Bytes(c) => c.iter().map(Vec::len).sum(),
        }
    }

    /// Estimates total heap bytes reserved across all chunks.
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::I32(c) => c
                .iter()
                .map(|b| {
                    b.capacity()
                        .saturating_mul(size_of::<DictDistinctPair<i32>>())
                })
                .sum(),
            Self::I64(c) => c
                .iter()
                .map(|b| {
                    b.capacity()
                        .saturating_mul(size_of::<DictDistinctPair<i64>>())
                })
                .sum(),
            Self::U64(c) => c
                .iter()
                .map(|b| {
                    b.capacity()
                        .saturating_mul(size_of::<DictDistinctPair<u64>>())
                })
                .sum(),
            Self::Bytes(c) => c
                .iter()
                .map(|b| {
                    b.capacity()
                        .saturating_mul(size_of::<DictDistinctPair<ArenaStr>>())
                })
                .sum(),
        }
    }

    /// Appends all blocks from `other` into `self`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on variant mismatch.
    fn extend_from(&mut self, other: Self) -> DataFusionResult<()> {
        match (self, other) {
            (Self::I32(dst), Self::I32(src)) => dst.extend(src),
            (Self::I64(dst), Self::I64(src)) => dst.extend(src),
            (Self::U64(dst), Self::U64(src)) => dst.extend(src),
            (Self::Bytes(dst), Self::Bytes(src)) => dst.extend(src),
            _ => {
                return Err(DataFusionError::Internal(
                    "mismatched DictDistinctPartitionChunks variants during combine".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// Splits blocks into up to `max_shards` roughly balanced shards for
    /// parallel heavy-partition scatter.
    fn split_into_shards(self, max_shards: usize) -> Vec<Self> {
        fn split_blocks<V: DistinctValue>(
            blocks: Vec<Vec<DictDistinctPair<V>>>,
            max_shards: usize,
        ) -> Vec<Vec<Vec<DictDistinctPair<V>>>> {
            let n = blocks.len();
            if n == 0 {
                return Vec::new();
            }
            let num_shards = max_shards.max(1).min(n);
            let mut shards: Vec<Vec<Vec<DictDistinctPair<V>>>> =
                (0..num_shards).map(|_| Vec::new()).collect();
            for (i, block) in blocks.into_iter().enumerate() {
                shards[i % num_shards].push(block);
            }
            shards
        }
        match self {
            Self::I32(c) => split_blocks(c, max_shards)
                .into_iter()
                .map(Self::I32)
                .collect(),
            Self::I64(c) => split_blocks(c, max_shards)
                .into_iter()
                .map(Self::I64)
                .collect(),
            Self::U64(c) => split_blocks(c, max_shards)
                .into_iter()
                .map(Self::U64)
                .collect(),
            Self::Bytes(c) => split_blocks(c, max_shards)
                .into_iter()
                .map(Self::Bytes)
                .collect(),
        }
    }

    /// Scatters all pairs in `self` into 64 `pair_hash` sub-buckets for heavy
    /// partition parallel work-stealing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on cancellation.
    fn scatter_into_sub_buckets_64(
        self,
        tracked: &mut TrackedReservation,
        ingest_res: Option<&IngestReservationPool>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<(DictScatteredShard64, usize)> {
        match self {
            Self::I32(chunks) => {
                let total = chunks.iter().map(Vec::len).sum();
                let (sb, bytes) = scatter_dict_pairs_into_sub_buckets(
                    chunks, total, tracked, ingest_res, cancel,
                )?;
                Ok((DictScatteredShard64::I32(sb), bytes))
            }
            Self::I64(chunks) => {
                let total = chunks.iter().map(Vec::len).sum();
                let (sb, bytes) = scatter_dict_pairs_into_sub_buckets(
                    chunks, total, tracked, ingest_res, cancel,
                )?;
                Ok((DictScatteredShard64::I64(sb), bytes))
            }
            Self::U64(chunks) => {
                let total = chunks.iter().map(Vec::len).sum();
                let (sb, bytes) = scatter_dict_pairs_into_sub_buckets(
                    chunks, total, tracked, ingest_res, cancel,
                )?;
                Ok((DictScatteredShard64::U64(sb), bytes))
            }
            Self::Bytes(chunks) => {
                let total = chunks.iter().map(Vec::len).sum();
                let (sb, bytes) = scatter_dict_pairs_into_sub_buckets(
                    chunks, total, tracked, ingest_res, cancel,
                )?;
                Ok((DictScatteredShard64::Bytes(sb), bytes))
            }
        }
    }
}

/// 64-way scattered sub-bucket arrays produced by one heavy-partition scatter
/// task for [`DictCodeRef`] group keys.
enum DictScatteredShard64 {
    /// 32-bit signed integer sub-buckets.
    I32(Vec<Vec<DictDistinctPair<i32>>>),
    /// 64-bit signed integer sub-buckets.
    I64(Vec<Vec<DictDistinctPair<i64>>>),
    /// 64-bit unsigned integer sub-buckets.
    U64(Vec<Vec<DictDistinctPair<u64>>>),
    /// Arena-backed byte-slice sub-buckets.
    Bytes(Vec<Vec<DictDistinctPair<ArenaStr>>>),
}

/// One scattered sub-bucket shard paired with its live reservation handle.
struct DictScatteredSubBucketShard<V: DistinctValue> {
    /// Pairs routed to this `pair_hash` sub-bucket.
    pairs: Vec<DictDistinctPair<V>>,
    /// Live reservation covering `pairs`.
    sb_res: SbReservation,
}

/// One disjoint `pair_hash` sub-bucket for heavy dictionary-grouped partition
/// work-stealing.
enum DictSubBucket {
    /// 32-bit signed integer sub-bucket shards.
    I32(Vec<DictScatteredSubBucketShard<i32>>),
    /// 64-bit signed integer sub-bucket shards.
    I64(Vec<DictScatteredSubBucketShard<i64>>),
    /// 64-bit unsigned integer sub-bucket shards.
    U64(Vec<DictScatteredSubBucketShard<u64>>),
    /// Arena-backed byte-slice sub-bucket shards.
    Bytes(Vec<DictScatteredSubBucketShard<ArenaStr>>),
}

/// Returns how many further entries `table` accepts before its next
/// reallocation, mirroring the growth threshold used by
/// `flat_tag_table_next_growth_peak`.
///
/// Lets a dedup scratch skip per-pair growth arithmetic: while the result is
/// positive and the pair vector has spare capacity, an insert cannot allocate
/// and needs no memory-pool admission.
#[inline]
fn flat_tag_table_insert_headroom(table: &FlatTagTable<u32>) -> usize {
    const GROUP_WIDTH: usize = 16;
    const BYTES_PER_SLOT: usize = size_of::<u8>() + size_of::<u32>();
    let cap = table.allocation_size().saturating_sub(GROUP_WIDTH) / BYTES_PER_SLOT;
    let growth_limit = cap.saturating_sub(cap >> 2);
    growth_limit.saturating_sub(table.len())
}

/// Reusable scratch table deduplicating [`DictDistinctPair<V>`] entries by
/// `(pair_hash, key, val)` resolving dictionary bytes from [`DictRegistry`]
/// only on hash match.
struct DictDedupScratch<V: DistinctValue> {
    /// Fingerprint table mapping `pair_hash -> seen index`.
    table: FlatTagTable<u32>,
    /// Unique pairs retained for exact equality verification.
    seen: Vec<DictDistinctPair<V>>,
    /// Inserts remaining before the table's next growth; `0` forces the
    /// admission-checked slow path in `try_insert_pair`.
    headroom: usize,
}

impl<V: DistinctValue> DictDedupScratch<V> {
    /// Creates an empty [`DictDedupScratch`].
    #[must_use]
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            seen: Vec::new(),
            headroom: 0,
        }
    }

    /// Estimates heap bytes required by [`Self::with_capacity`].
    fn estimate_capacity_bytes(init_cap: usize) -> usize {
        estimate_flat_tag_table_bytes(init_cap)
            .saturating_add(init_cap.saturating_mul(size_of::<DictDistinctPair<V>>()))
    }

    /// Creates a [`DictDedupScratch`] pre-sized for `init_cap` pairs.
    fn with_capacity(init_cap: usize) -> Self {
        Self {
            table: FlatTagTable::with_capacity(init_cap),
            seen: Vec::with_capacity(init_cap),
            headroom: 0,
        }
    }

    /// Clears all buffered entries while retaining capacities.
    fn reset(&mut self) {
        self.table.clear();
        self.seen.clear();
        self.headroom = flat_tag_table_insert_headroom(&self.table);
    }

    /// Returns heap bytes currently retained by this scratch owner.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.table.allocation_size().saturating_add(
            self.seen
                .capacity()
                .saturating_mul(size_of::<DictDistinctPair<V>>()),
        )
    }

    /// Probes or inserts `pair`, pre-admitting any growth via `tracked` before
    /// mutating state.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct pairs exceeds `u32::MAX`.
    #[inline]
    fn try_insert_pair(
        &mut self,
        pair: DictDistinctPair<V>,
        arena: &ByteArena,
        dicts: &DictRegistry,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<bool> {
        let h = pair.pair_hash;
        let th = table_hash(h);
        if self.headroom > 0 && self.seen.len() < self.seen.capacity() {
            let next_idx = u32::try_from(self.seen.len()).expect("distinct count fits in u32");
            let seen_ref = &self.seen;
            let (_, inserted) = self.table.get_or_insert_with(
                th,
                |&idx| {
                    let existing = seen_ref[idx as usize];
                    existing.pair_hash == h
                        && dicts.eq_ref(existing.key, pair.key)
                        && existing.val.eq_val(pair.val, arena)
                },
                |&idx| table_hash(seen_ref[idx as usize].pair_hash),
                || next_idx,
            );
            if inserted {
                self.seen.push(pair);
                self.headroom -= 1;
            }
            return Ok(inserted);
        }
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let vec_growth = vec_growth_bytes_for(&self.seen, 1);
        let total_peak = table_peak.saturating_add(vec_growth);
        let mut old_table_bytes = 0usize;
        if total_peak > 0 {
            let seen_ref = &self.seen;
            if self
                .table
                .find(th, |&idx| {
                    let existing = seen_ref[idx as usize];
                    existing.pair_hash == h
                        && dicts.eq_ref(existing.key, pair.key)
                        && existing.val.eq_val(pair.val, arena)
                })
                .is_some()
            {
                return Ok(false);
            }
            old_table_bytes = self.table.allocation_size();
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(total_peak),
            )?;
        }

        let next_idx = u32::try_from(self.seen.len()).expect("distinct count fits in u32");
        let seen_ref = &self.seen;
        let (_, inserted) = self.table.get_or_insert_with(
            th,
            |&idx| {
                let existing = seen_ref[idx as usize];
                existing.pair_hash == h
                    && dicts.eq_ref(existing.key, pair.key)
                    && existing.val.eq_val(pair.val, arena)
            },
            |&idx| table_hash(seen_ref[idx as usize].pair_hash),
            || next_idx,
        );
        if inserted {
            self.seen.push(pair);
            if table_peak > 0 && old_table_bytes > 0 {
                tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))?;
            }
            self.headroom = flat_tag_table_insert_headroom(&self.table);
        }
        Ok(inserted)
    }

    /// Appends one sub-bucket slice into the active dedup table with 8-entry
    /// prefetch and periodic cancellation polling.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on cancellation.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal sub-bucket dedup helper passing slice, arena, dicts, reservation, base bytes, cancel token, and callback"
    )]
    fn dedup_bucket_append_with(
        &mut self,
        bucket: &[DictDistinctPair<V>],
        arena: &ByteArena,
        dicts: &DictRegistry,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        initial_extra: usize,
        cancel: Option<&CancellationToken>,
        mut on_new_pair: impl FnMut(
            DictCodeRef,
            V,
            &mut TrackedReservation,
            usize,
        ) -> DataFusionResult<usize>,
    ) -> DataFusionResult<()> {
        const PREFETCH_DIST: usize = 8;

        let mut live_extra = initial_extra;
        let mut prev_alloc = base_bytes
            .saturating_add(live_extra)
            .saturating_add(self.allocated_bytes());
        tracked.try_grow_to(prev_alloc)?;

        let prime = bucket.len().min(PREFETCH_DIST);
        for entry in &bucket[..prime] {
            self.table.prefetch(table_hash(entry.pair_hash));
        }

        let mut prev_pair: Option<DictDistinctPair<V>> = None;
        for (i, &entry) in bucket.iter().enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if let Some(future) = bucket.get(i + PREFETCH_DIST) {
                self.table.prefetch(table_hash(future.pair_hash));
                prefetch_slice_element(bucket, i + PREFETCH_DIST);
            }
            if let Some(prev) = prev_pair
                && prev.pair_hash == entry.pair_hash
                && prev.key == entry.key
                && prev.val.eq_val(entry.val, arena)
            {
                continue;
            }
            prev_pair = Some(entry);
            let pair_base = base_bytes.saturating_add(live_extra);
            if self.try_insert_pair(entry, arena, dicts, tracked, pair_base)? {
                let base_plus_dedup = base_bytes.saturating_add(self.allocated_bytes());
                live_extra = on_new_pair(entry.key, entry.val, tracked, base_plus_dedup)?;
                let cur_alloc = base_plus_dedup.saturating_add(live_extra);
                if cur_alloc > prev_alloc {
                    prev_alloc = cur_alloc;
                    tracked.try_grow_to(cur_alloc)?;
                }
            }
        }
        Ok(())
    }
}

/// Direct-mapped cache entry mapping an immutable `(dict_id, code)` reference
/// to its resolved slot index inside [`DictLocalGroupCounts`].
#[derive(Clone, Copy)]
struct DictCodeSlotEntry {
    /// Cached immutable dictionary reference.
    key: DictCodeRef,
    /// Resolved local group slot index, or `u32::MAX` when empty.
    slot: u32,
}

impl DictCodeSlotEntry {
    /// Empty sentinel slot.
    const EMPTY: Self = Self {
        key: DictCodeRef::NULL,
        slot: u32::MAX,
    };
}

/// Computes the direct-mapped cache slot index for `key` within
/// [`DICT_LOCAL_SLOT_CACHE_SLOTS`] using fast integer mixing with zero string
/// hashing or dictionary lookup.
#[inline]
#[must_use]
const fn dict_code_slot_cache_index(key: DictCodeRef) -> usize {
    let mixed = key.code ^ key.dict_id.wrapping_mul(0x9E37_79B9);
    (mixed as usize) & (DICT_LOCAL_SLOT_CACHE_SLOTS - 1)
}

/// Partition-local accumulator batching unique distinct counts per
/// [`DictCodeRef`] group key before emitting into [`DictMergeTable`].
struct DictLocalGroupCounts {
    /// Open-addressed table mapping `group_hash -> dense group index`.
    table: FlatTagTable<u32>,
    /// Unique dictionary group keys.
    keys: Vec<DictCodeRef>,
    /// Cached 64-bit group hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Accumulated unique distinct counts parallel to `keys`.
    counts: Vec<u64>,
    /// 1-slot MRU cache `(last_key, last_slot)`.
    last: Option<(DictCodeRef, usize)>,
    /// Dedicated slot index for SQL `NULL` (`DictCodeRef::NULL`), avoiding
    /// hash-table lookup on repeated null groups.
    null_slot: Option<u32>,
    /// Lazily pre-admitted direct-mapped `(DictCodeRef -> local_slot)` cache
    /// so repeated surviving pairs for the same `(dict_id, code)` increment
    /// `counts[slot] += 1` directly without re-hashing or string comparison,
    /// while preserving exact cross-dictionary equality and collision safety.
    code_slot_cache: Vec<DictCodeSlotEntry>,
    /// Set to `true` when the memory pool refuses lazy cache admission so
    /// subsequent misses fall back cleanly to `table` without retrying.
    cache_failed: bool,
    /// Count of direct `(dict_id, code)` slot cache hits (test telemetry).
    #[cfg(test)]
    slot_cache_hits: usize,
}

impl DictLocalGroupCounts {
    /// Creates an empty [`DictLocalGroupCounts`].
    #[must_use]
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            counts: Vec::new(),
            last: None,
            null_slot: None,
            code_slot_cache: Vec::new(),
            cache_failed: false,
            #[cfg(test)]
            slot_cache_hits: 0,
        }
    }

    /// Releases the transient `(DictCodeRef -> local_slot)` lookup cache once
    /// sub-bucket accumulation finishes and before handing counts off to merge.
    fn release_cache(&mut self) {
        self.code_slot_cache = Vec::new();
    }

    /// Returns heap bytes currently retained by this accumulator.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(
                self.keys
                    .capacity()
                    .saturating_mul(size_of::<DictCodeRef>()),
            )
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.counts.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(
                self.code_slot_cache
                    .capacity()
                    .saturating_mul(size_of::<DictCodeSlotEntry>()),
            )
    }

    /// Increments the unique count for `key` by 1, checking the 1-register MRU
    /// slot, dedicated `NULL` slot, and direct-mapped `(dict_id, code)` slot
    /// cache before falling back to semantic hashing and [`FlatTagTable`]
    /// lookup. Pre-admits any growth against `tracked`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one partition exceeds `u32::MAX`.
    #[inline]
    fn try_add_one(
        &mut self,
        key: DictCodeRef,
        dicts: &DictRegistry,
        hasher: &LocalByteHasher,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        if let Some((lk, lslot)) = self.last
            && lk == key
        {
            self.counts[lslot] = self.counts[lslot].saturating_add(1);
            return Ok(());
        }
        if key.is_null() {
            if let Some(slot_u32) = self.null_slot {
                let slot = slot_u32 as usize;
                self.counts[slot] = self.counts[slot].saturating_add(1);
                self.last = Some((key, slot));
                #[cfg(test)]
                {
                    self.slot_cache_hits = self.slot_cache_hits.saturating_add(1);
                }
                return Ok(());
            }
        } else if !self.code_slot_cache.is_empty() {
            let cidx = dict_code_slot_cache_index(key);
            let cached = self.code_slot_cache[cidx];
            if cached.slot != u32::MAX && cached.key == key {
                let slot = cached.slot as usize;
                self.counts[slot] = self.counts[slot].saturating_add(1);
                self.last = Some((key, slot));
                #[cfg(test)]
                {
                    self.slot_cache_hits = self.slot_cache_hits.saturating_add(1);
                }
                return Ok(());
            }
        }
        let h = dicts.hash_ref(key, hasher);
        let th = table_hash(h);
        let keys_ref = &self.keys;
        let hashes_ref = &self.hashes;
        let slot = if let Some(&slot_u32) = self.table.find(th, |&idx| {
            let s = idx as usize;
            hashes_ref[s] == h && dicts.eq_ref(keys_ref[s], key)
        }) {
            let s = slot_u32 as usize;
            self.counts[s] = self.counts[s].saturating_add(1);
            s
        } else {
            let table_peak = flat_tag_table_next_growth_peak(&self.table);
            let vec_growth = vec_growth_bytes_for(&self.keys, 1)
                .saturating_add(vec_growth_bytes_for(&self.hashes, 1))
                .saturating_add(vec_growth_bytes_for(&self.counts, 1));
            let total_peak = table_peak.saturating_add(vec_growth);
            let old_table_bytes = if table_peak > 0 {
                self.table.allocation_size()
            } else {
                0
            };
            if total_peak > 0 {
                tracked.try_grow_to(
                    base_bytes
                        .saturating_add(self.allocated_bytes())
                        .saturating_add(total_peak),
                )?;
            }
            let next_idx = u32::try_from(self.keys.len()).expect("local group count fits in u32");
            let keys_ref = &self.keys;
            let hashes_ref = &self.hashes;
            let (&mut idx, inserted) = self.table.get_or_insert_with(
                th,
                |&s| {
                    let si = s as usize;
                    hashes_ref[si] == h && dicts.eq_ref(keys_ref[si], key)
                },
                |&s| table_hash(hashes_ref[s as usize]),
                || next_idx,
            );
            let s = idx as usize;
            if inserted {
                self.keys.push(key);
                self.hashes.push(h);
                self.counts.push(1);
                if old_table_bytes > 0 {
                    tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))?;
                }
            } else {
                self.counts[s] = self.counts[s].saturating_add(1);
            }
            s
        };
        let slot_u32 = u32::try_from(slot).expect("local group slot fits in u32");
        if key.is_null() {
            self.null_slot = Some(slot_u32);
        } else {
            if self.code_slot_cache.is_empty() && !self.cache_failed && self.keys.len() >= 2 {
                let cache_bytes =
                    DICT_LOCAL_SLOT_CACHE_SLOTS.saturating_mul(size_of::<DictCodeSlotEntry>());
                if tracked
                    .try_grow_to(
                        base_bytes
                            .saturating_add(self.allocated_bytes())
                            .saturating_add(cache_bytes),
                    )
                    .is_ok()
                {
                    let mut cache = vec![DictCodeSlotEntry::EMPTY; DICT_LOCAL_SLOT_CACHE_SLOTS];
                    for (existing_slot, &existing_key) in self.keys.iter().enumerate() {
                        if !existing_key.is_null() {
                            let idx = dict_code_slot_cache_index(existing_key);
                            cache[idx] = DictCodeSlotEntry {
                                key: existing_key,
                                slot: u32::try_from(existing_slot)
                                    .expect("local group slot fits in u32"),
                            };
                        }
                    }
                    self.code_slot_cache = cache;
                } else {
                    self.cache_failed = true;
                }
            }
            if !self.code_slot_cache.is_empty() {
                let cidx = dict_code_slot_cache_index(key);
                self.code_slot_cache[cidx] = DictCodeSlotEntry {
                    key,
                    slot: slot_u32,
                };
            }
        }
        self.last = Some((key, slot));
        Ok(())
    }

    /// Emits all accumulated `(key, hash, count)` entries into `on_group`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// errors from `on_group`.
    fn emit_into(
        self,
        cancel: Option<&CancellationToken>,
        mut on_group: impl FnMut(DictCodeRef, u64, u64) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        for (i, ((key, hash), count)) in self
            .keys
            .into_iter()
            .zip(self.hashes)
            .zip(self.counts)
            .enumerate()
        {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            on_group(key, hash, count)?;
        }
        Ok(())
    }
}

/// Partition-local accumulator batching deduplicated [`DistinctScalar`] lists
/// per [`DictCodeRef`] group key before emitting into [`DictMergeTable`] in
/// `Partial` mode.
struct DictLocalGroupValues {
    /// Open-addressed table mapping `group_hash -> dense group index`.
    table: FlatTagTable<u32>,
    /// Unique dictionary group keys.
    keys: Vec<DictCodeRef>,
    /// Cached 64-bit group hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Deduplicated scalar lists parallel to `keys`.
    values: Vec<Vec<DistinctScalar>>,
    /// Running heap bytes for inner `values` vectors and scalar payloads.
    inner_bytes: usize,
    /// 1-slot MRU cache `(last_key, last_slot)`.
    last: Option<(DictCodeRef, usize)>,
    /// Dedicated slot index for SQL `NULL` (`DictCodeRef::NULL`).
    null_slot: Option<u32>,
    /// Lazily pre-admitted direct-mapped `(DictCodeRef -> local_slot)` cache.
    code_slot_cache: Vec<DictCodeSlotEntry>,
    /// Set to `true` when the memory pool refuses lazy cache admission.
    cache_failed: bool,
}

impl DictLocalGroupValues {
    /// Creates an empty [`DictLocalGroupValues`].
    #[must_use]
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            values: Vec::new(),
            inner_bytes: 0,
            last: None,
            null_slot: None,
            code_slot_cache: Vec::new(),
            cache_failed: false,
        }
    }

    /// Releases the transient `(DictCodeRef -> local_slot)` lookup cache once
    /// accumulation finishes and before emitting into [`DictMergeTable`].
    fn release_cache(&mut self) {
        self.code_slot_cache = Vec::new();
    }

    /// Returns heap bytes currently retained by this accumulator.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(
                self.keys
                    .capacity()
                    .saturating_mul(size_of::<DictCodeRef>()),
            )
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(
                self.values
                    .capacity()
                    .saturating_mul(size_of::<Vec<DistinctScalar>>()),
            )
            .saturating_add(self.inner_bytes)
            .saturating_add(
                self.code_slot_cache
                    .capacity()
                    .saturating_mul(size_of::<DictCodeSlotEntry>()),
            )
    }

    /// Appends one deduplicated `(key, scalar)` into its local group bucket,
    /// pre-admitting table, vector, cache, and scalar payload growth against
    /// `tracked` before mutating state.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one partition exceeds
    /// `u32::MAX`.
    #[expect(
        clippy::too_many_arguments,
        reason = "dict-local partial group-value append passing key, payload size, builder, dicts, hasher, reservation, and base bytes"
    )]
    fn try_add_value(
        &mut self,
        key: DictCodeRef,
        payload_bytes: usize,
        build_scalar: impl FnOnce() -> DistinctScalar,
        dicts: &DictRegistry,
        hasher: &LocalByteHasher,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        let slot = if let Some((lk, lslot)) = self.last
            && lk == key
        {
            lslot
        } else if key.is_null()
            && let Some(slot_u32) = self.null_slot
        {
            let s = slot_u32 as usize;
            self.last = Some((key, s));
            s
        } else if !key.is_null() && !self.code_slot_cache.is_empty() && {
            let cidx = dict_code_slot_cache_index(key);
            let cached = self.code_slot_cache[cidx];
            cached.slot != u32::MAX && cached.key == key
        } {
            let cidx = dict_code_slot_cache_index(key);
            let s = self.code_slot_cache[cidx].slot as usize;
            self.last = Some((key, s));
            s
        } else {
            let h = dicts.hash_ref(key, hasher);
            let th = table_hash(h);
            let keys_ref = &self.keys;
            let hashes_ref = &self.hashes;
            let resolved = if let Some(&slot_u32) = self.table.find(th, |&idx| {
                let s = idx as usize;
                hashes_ref[s] == h && dicts.eq_ref(keys_ref[s], key)
            }) {
                slot_u32 as usize
            } else {
                let table_peak = flat_tag_table_next_growth_peak(&self.table);
                let vec_growth = vec_growth_bytes_for(&self.keys, 1)
                    .saturating_add(vec_growth_bytes_for(&self.hashes, 1))
                    .saturating_add(vec_growth_bytes_for(&self.values, 1));
                let total_peak = table_peak.saturating_add(vec_growth);
                let old_table_bytes = if table_peak > 0 {
                    self.table.allocation_size()
                } else {
                    0
                };
                if total_peak > 0 {
                    tracked.try_grow_to(
                        base_bytes
                            .saturating_add(self.allocated_bytes())
                            .saturating_add(total_peak),
                    )?;
                }
                let next_idx =
                    u32::try_from(self.keys.len()).expect("local group count fits in u32");
                let keys_ref = &self.keys;
                let hashes_ref = &self.hashes;
                let (&mut idx, inserted) = self.table.get_or_insert_with(
                    th,
                    |&s| {
                        let si = s as usize;
                        hashes_ref[si] == h && dicts.eq_ref(keys_ref[si], key)
                    },
                    |&s| table_hash(hashes_ref[s as usize]),
                    || next_idx,
                );
                if inserted {
                    self.keys.push(key);
                    self.hashes.push(h);
                    self.values.push(Vec::new());
                    if old_table_bytes > 0 {
                        tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))?;
                    }
                }
                idx as usize
            };
            let slot_u32 = u32::try_from(resolved).expect("local group slot fits in u32");
            if key.is_null() {
                self.null_slot = Some(slot_u32);
            } else {
                if self.code_slot_cache.is_empty() && !self.cache_failed && self.keys.len() >= 2 {
                    let cache_bytes =
                        DICT_LOCAL_SLOT_CACHE_SLOTS.saturating_mul(size_of::<DictCodeSlotEntry>());
                    if tracked
                        .try_grow_to(
                            base_bytes
                                .saturating_add(self.allocated_bytes())
                                .saturating_add(cache_bytes),
                        )
                        .is_ok()
                    {
                        let mut cache = vec![DictCodeSlotEntry::EMPTY; DICT_LOCAL_SLOT_CACHE_SLOTS];
                        for (existing_slot, &existing_key) in self.keys.iter().enumerate() {
                            if !existing_key.is_null() {
                                let idx = dict_code_slot_cache_index(existing_key);
                                cache[idx] = DictCodeSlotEntry {
                                    key: existing_key,
                                    slot: u32::try_from(existing_slot)
                                        .expect("local group slot fits in u32"),
                                };
                            }
                        }
                        self.code_slot_cache = cache;
                    } else {
                        self.cache_failed = true;
                    }
                }
                if !self.code_slot_cache.is_empty() {
                    let cidx = dict_code_slot_cache_index(key);
                    self.code_slot_cache[cidx] = DictCodeSlotEntry {
                        key,
                        slot: slot_u32,
                    };
                }
            }
            self.last = Some((key, resolved));
            resolved
        };
        let cur_alloc = self.allocated_bytes();
        let dst = &mut self.values[slot];
        let inner_growth = vec_growth_bytes_for(dst, 1);
        let need = inner_growth.saturating_add(payload_bytes);
        if need > 0 {
            tracked.try_grow_to(base_bytes.saturating_add(cur_alloc).saturating_add(need))?;
        }
        let scalar = build_scalar();
        let cap_before = dst.capacity();
        dst.push(scalar);
        let cap_delta = dst.capacity().saturating_sub(cap_before);
        self.inner_bytes = self
            .inner_bytes
            .saturating_add(cap_delta.saturating_mul(size_of::<DistinctScalar>()))
            .saturating_add(payload_bytes);
        Ok(())
    }

    /// Emits all accumulated `(key, hash, scalars)` group batches into
    /// `on_group`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// errors from `on_group`.
    fn emit_into(
        self,
        cancel: Option<&CancellationToken>,
        mut on_group: impl FnMut(DictCodeRef, u64, Vec<DistinctScalar>) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        for (i, ((key, hash), scalars)) in self
            .keys
            .into_iter()
            .zip(self.hashes)
            .zip(self.values)
            .enumerate()
        {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            on_group(key, hash, scalars)?;
        }
        Ok(())
    }
}

/// Scatters [`DictDistinctPair<V>`] chunks into 64 L2-resident sub-buckets by
/// `pair_hash` top bits (`pair_hash >> 58`), draining `ingest_res` as input
/// chunks are consumed.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
fn scatter_dict_pairs_into_sub_buckets<V: DistinctValue>(
    mut chunks: Vec<Vec<DictDistinctPair<V>>>,
    total_pairs: usize,
    tracked: &mut TrackedReservation,
    ingest_res: Option<&IngestReservationPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(Vec<Vec<DictDistinctPair<V>>>, usize)> {
    const SUB_BUCKET_SHIFT: u32 = 64 - DISTINCT_SUB_BUCKETS.trailing_zeros();

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let mut counts = [0usize; DISTINCT_SUB_BUCKETS];
    for chunk in &chunks {
        for (i, pair) in chunk.iter().enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let sb = usize::try_from(pair.pair_hash >> SUB_BUCKET_SHIFT)
                .expect("sub-bucket index fits in usize");
            counts[sb] += 1;
        }
    }
    let est_sb_bytes = total_pairs.saturating_mul(size_of::<DictDistinctPair<V>>());
    tracked.sync_exact(est_sb_bytes)?;
    let mut sub_buckets: Vec<Vec<DictDistinctPair<V>>> =
        counts.iter().map(|&c| Vec::with_capacity(c)).collect();
    let sb_bytes: usize = sub_buckets
        .iter()
        .map(|b| {
            b.capacity()
                .saturating_mul(size_of::<DictDistinctPair<V>>())
        })
        .sum();
    tracked.sync_exact(sb_bytes)?;

    for chunk in chunks.drain(..) {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let freed = chunk
            .capacity()
            .saturating_mul(size_of::<DictDistinctPair<V>>());
        for (i, pair) in chunk.into_iter().enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let sb = usize::try_from(pair.pair_hash >> SUB_BUCKET_SHIFT)
                .expect("sub-bucket index fits in usize");
            sub_buckets[sb].push(pair);
        }
        if let Some(p1) = ingest_res {
            p1.release(freed);
        }
    }
    Ok((sub_buckets, sb_bytes))
}

/// Deduplicates one partition of [`DictDistinctPair<V>`] chunks and emits
/// batched `(DictCodeRef, group_hash, delta)` counts into `on_unique_count`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
fn dedup_dict_partition_counts<V: DistinctValue>(
    mut chunks: Vec<Vec<DictDistinctPair<V>>>,
    dicts: &DictRegistry,
    ctx: &DedupContext<'_>,
    on_unique_count: impl FnMut(DictCodeRef, u64, u64) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    if total_pairs == 0 {
        return Ok(());
    }

    let mut tracked = TrackedReservation::new("FusedDistinct::dict_dedup", ctx.memory_pool);
    if total_pairs <= DISTINCT_DIRECT_THRESHOLD {
        let init_cap = total_pairs.min(16_384);
        tracked.sync_exact(DictDedupScratch::<V>::estimate_capacity_bytes(init_cap))?;
        let mut dedup = DictDedupScratch::with_capacity(init_cap);
        let mut local_counts = DictLocalGroupCounts::new();
        tracked.sync(dedup.allocated_bytes())?;

        for chunk in chunks.drain(..) {
            if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let freed = chunk
                .capacity()
                .saturating_mul(size_of::<DictDistinctPair<V>>());
            for (i, entry) in chunk.into_iter().enumerate() {
                if i.is_multiple_of(4_096)
                    && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let counts_bytes = local_counts.allocated_bytes();
                if dedup.try_insert_pair(entry, ctx.arena, dicts, &mut tracked, counts_bytes)? {
                    let dedup_bytes = dedup.allocated_bytes();
                    local_counts.try_add_one(
                        entry.key,
                        dicts,
                        ctx.hasher,
                        &mut tracked,
                        dedup_bytes,
                    )?;
                }
            }
            if let Some(p1) = ctx.ingest_res {
                p1.release(freed);
            }
        }
        drop(dedup);
        local_counts.release_cache();
        tracked.sync(local_counts.allocated_bytes())?;
        local_counts.emit_into(ctx.cancel, on_unique_count)?;
        tracked.sync_exact(0)?;
        return Ok(());
    }

    let (mut sub_buckets, sb_bytes) = scatter_dict_pairs_into_sub_buckets(
        chunks,
        total_pairs,
        &mut tracked,
        ctx.ingest_res,
        ctx.cancel,
    )?;

    let mut remaining_sb_bytes = sb_bytes;
    let mut dedup = DictDedupScratch::new();
    let mut local_counts = DictLocalGroupCounts::new();
    for bucket in sub_buckets.drain(..) {
        if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let bucket_cap_bytes = bucket
            .capacity()
            .saturating_mul(size_of::<DictDistinctPair<V>>());
        if !bucket.is_empty() {
            dedup.reset();
            dedup.dedup_bucket_append_with(
                &bucket,
                ctx.arena,
                dicts,
                &mut tracked,
                remaining_sb_bytes,
                local_counts.allocated_bytes(),
                ctx.cancel,
                |k, _v, tr, base_plus_dedup| {
                    local_counts.try_add_one(k, dicts, ctx.hasher, tr, base_plus_dedup)?;
                    Ok(local_counts.allocated_bytes())
                },
            )?;
        }
        drop(bucket);
        remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
        tracked.sync(
            remaining_sb_bytes
                .saturating_add(dedup.allocated_bytes())
                .saturating_add(local_counts.allocated_bytes()),
        )?;
    }
    drop(dedup);
    local_counts.release_cache();
    tracked.sync(local_counts.allocated_bytes())?;
    local_counts.emit_into(ctx.cancel, on_unique_count)?;
    tracked.sync_exact(0)?;
    Ok(())
}

/// Partitioned per-group rider chunk keyed by compact 8-byte [`DictCodeRef`].
struct DictRiderChunk {
    /// Group keys belonging to this radix partition.
    keys: Vec<DictCodeRef>,
    /// Precomputed 64-bit group hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Flat row-major per-group rider accumulator states (`keys.len() * num_riders`).
    riders: Vec<RiderState>,
    /// Number of ordinary rider accumulators per group.
    num_riders: usize,
}

impl DictRiderChunk {
    /// Creates an empty [`DictRiderChunk`] pre-sized for `cap` groups and
    /// `num_riders` ordinary rider accumulators per group.
    fn with_capacity(cap: usize, num_riders: usize) -> Self {
        Self {
            keys: Vec::with_capacity(cap),
            hashes: Vec::with_capacity(cap),
            riders: Vec::with_capacity(cap.saturating_mul(num_riders)),
            num_riders,
        }
    }

    /// Returns the number of groups in this chunk.
    #[inline]
    fn len(&self) -> usize {
        self.keys.len()
    }

    /// Returns `true` when this chunk contains zero groups.
    #[inline]
    fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Estimates heap bytes retained by this chunk in `O(1)`.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<DictCodeRef>())
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(
                self.riders
                    .capacity()
                    .saturating_mul(size_of::<RiderState>()),
            )
    }
}

/// Worker-local group presence and columnar rider accumulator table keyed by
/// compact 8-byte [`DictCodeRef`] with zero [`ByteArena`] copies.
struct DictWorkerGroupTable {
    /// Open-addressed hash table mapping `group_hash -> dense group slot`.
    table: FlatTagTable<u32>,
    /// Unique dictionary group keys observed by this worker.
    keys: Vec<DictCodeRef>,
    /// Cached 64-bit group hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Column-major per-group rider accumulators (`len == rider_kinds.len()`).
    rider_cols: Vec<WorkerRiderCol>,
    /// 1-slot MRU cache `(last_key, last_slot)`.
    last: Option<(DictCodeRef, usize)>,
}

impl DictWorkerGroupTable {
    /// Creates an empty [`DictWorkerGroupTable`] for `rider_kinds`.
    #[must_use]
    fn new(rider_kinds: &[RiderKind]) -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            rider_cols: rider_kinds.iter().map(WorkerRiderCol::for_kind).collect(),
            last: None,
        }
    }

    /// Returns the number of distinct groups observed by this worker.
    #[cfg(test)]
    #[inline]
    #[must_use]
    fn len(&self) -> usize {
        self.keys.len()
    }

    /// Returns `true` when no groups have been inserted.
    #[inline]
    #[must_use]
    fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Probes or inserts `(key, hash)`, pre-admitting any growth through
    /// `budget` before mutating state.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    fn try_probe_or_insert(
        &mut self,
        key: DictCodeRef,
        hash: u64,
        dicts: &DictRegistry,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<usize> {
        if let Some((last_k, last_slot)) = self.last
            && dicts.eq_ref(last_k, key)
        {
            return Ok(last_slot);
        }
        let th = table_hash(hash);
        let keys_ref = &self.keys;
        let hashes_ref = &self.hashes;
        if let Some(&existing) = self.table.find(th, |&slot| {
            let s = slot as usize;
            hashes_ref[s] == hash && dicts.eq_ref(keys_ref[s], key)
        }) {
            let slot = existing as usize;
            self.last = Some((key, slot));
            return Ok(slot);
        }
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let rider_growth: usize = self
            .rider_cols
            .iter()
            .map(WorkerRiderCol::growth_bytes_for_one)
            .sum();
        let vec_growth = vec_growth_bytes_for(&self.keys, 1)
            .saturating_add(vec_growth_bytes_for(&self.hashes, 1))
            .saturating_add(rider_growth);
        let old_table_bytes = if table_peak > 0 {
            self.table.allocation_size()
        } else {
            0
        };
        budget.pre_admit(table_peak.saturating_add(vec_growth))?;
        let next_idx = u32::try_from(self.keys.len()).expect("worker group count fits in u32");
        let keys_ref = &self.keys;
        let hashes_ref = &self.hashes;
        let (&mut idx, inserted) = self.table.get_or_insert_with(
            th,
            |&slot| {
                let s = slot as usize;
                hashes_ref[s] == hash && dicts.eq_ref(keys_ref[s], key)
            },
            |&slot| table_hash(hashes_ref[slot as usize]),
            || next_idx,
        );
        let slot = idx as usize;
        if inserted {
            self.keys.push(key);
            self.hashes.push(hash);
            for col in &mut self.rider_cols {
                col.push_empty();
            }
            if old_table_bytes > 0 {
                budget.release_transient(old_table_bytes);
            }
        }
        self.last = Some((key, slot));
        Ok(slot)
    }

    /// Folds an entire `num_rows` tile across all rider columns using resolved
    /// dense group `slots[..num_rows]`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if a required rider column is missing or
    /// has an unsupported physical type.
    fn update_riders_tile(
        &mut self,
        riders: &[RiderColSpec],
        cols: &[Option<TileColumn<'_>>],
        slots: &[usize],
        num_rows: usize,
    ) -> DataFusionResult<()> {
        for (col, spec) in self.rider_cols.iter_mut().zip(riders.iter()) {
            col.fold_tile(spec, cols, slots, num_rows)?;
        }
        Ok(())
    }

    /// Estimates heap bytes currently retained by this group table.
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        let rider_bytes: usize = self
            .rider_cols
            .iter()
            .map(WorkerRiderCol::allocated_bytes)
            .sum();
        self.table
            .allocation_size()
            .saturating_add(
                self.keys
                    .capacity()
                    .saturating_mul(size_of::<DictCodeRef>()),
            )
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(rider_bytes)
    }

    /// Partitions all worker groups into [`NUM_PARTITIONS`] compact
    /// [`DictRiderChunk`]s while preserving exact memory-pool accounting.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the
    /// partitioned chunks exceeds `memory_pool`.
    fn into_partitioned_rider_chunks(
        self,
        memory_pool: &Arc<dyn MemoryPool>,
        ingest_pool: &IngestReservationPool,
    ) -> DataFusionResult<[DictRiderChunk; NUM_PARTITIONS]> {
        let old_bytes = self.allocated_bytes();
        let num_riders = self.rider_cols.len();
        let mut counts = [0usize; NUM_PARTITIONS];
        for &h in &self.hashes {
            let p = usize::try_from(h & ((NUM_PARTITIONS - 1) as u64))
                .expect("partition index fits in usize");
            counts[p] += 1;
        }
        let total_groups = self.keys.len();
        let per_group_bytes = size_of::<DictCodeRef>()
            .saturating_add(size_of::<u64>())
            .saturating_add(num_riders.saturating_mul(size_of::<RiderState>()));
        let est_dst_bytes = total_groups.saturating_mul(per_group_bytes);
        let mut bridge = TrackedReservation::new("FusedDistinct::dict_rider_split", memory_pool);
        bridge.try_grow_to(est_dst_bytes)?;

        let mut parts: [DictRiderChunk; NUM_PARTITIONS] =
            std::array::from_fn(|p| DictRiderChunk::with_capacity(counts[p], num_riders));
        for (slot, (key, hash)) in self.keys.into_iter().zip(self.hashes).enumerate() {
            let p = usize::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
                .expect("partition index fits in usize");
            parts[p].keys.push(key);
            parts[p].hashes.push(hash);
            for col in &self.rider_cols {
                parts[p].riders.push(col.to_rider_state(slot));
            }
        }
        drop(self.table);
        drop(self.rider_cols);

        let actual_dst_bytes: usize = parts.iter().map(DictRiderChunk::allocated_bytes).sum();
        bridge.sync_exact(actual_dst_bytes)?;
        ingest_pool.push_reservation(bridge);
        ingest_pool.release(old_bytes);
        Ok(parts)
    }
}

/// Borrowed dictionary value backing carried by dictionary-encoded
/// [`TileColumn`]s so both [`RetainedFlatDict`] and shared
/// [`CachedDecodedVarBinView`] dictionaries flow through zero-copy
/// [`DictCodeRef`] grouping without byte interning.
#[derive(Clone, Copy)]
enum DictTileRef<'a> {
    /// Retained flat dictionary (`RetainedFlatDict`).
    Flat(&'a RetainedFlatDict),
    /// Shared cached or uncached decoded `VarBinViewArray` dictionary.
    VarBinView {
        /// Decoded `VarBinView` dictionary handle.
        dict: &'a Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: &'a Mask,
        /// Optional precomputed per-entry 64-bit hashes.
        entry_hashes: Option<&'a [u64]>,
    },
}

impl<'a> DictTileRef<'a> {
    /// Returns the number of entries in the dictionary value table.
    #[inline]
    fn len(&self) -> usize {
        match *self {
            Self::Flat(d) => d.flat().len(),
            Self::VarBinView { dict, .. } => dict.len(),
        }
    }

    /// Returns optional precomputed per-entry 64-bit hashes.
    #[inline]
    fn entry_hashes(&self) -> Option<&'a [u64]> {
        match *self {
            Self::Flat(d) => d.entry_hashes(),
            Self::VarBinView { entry_hashes, .. } => entry_hashes,
        }
    }

    /// Returns `true` when every dictionary entry is non-null.
    #[inline]
    fn all_values_valid(&self) -> bool {
        match *self {
            Self::Flat(_) => true,
            Self::VarBinView { validity, .. } => matches!(validity, Mask::AllTrue(_)),
        }
    }

    /// Returns `true` when entry `idx` is non-null.
    #[inline]
    fn is_value_valid(&self, idx: usize) -> bool {
        match *self {
            Self::Flat(_) => true,
            Self::VarBinView { validity, .. } => validity.value(idx),
        }
    }

    /// Returns the raw bytes for `code`, or `None` if `code` is out of bounds.
    #[inline]
    fn get_bytes(&self, code: u32) -> Option<&'a [u8]> {
        match *self {
            Self::Flat(d) => d.flat().get_bytes(code),
            Self::VarBinView { dict, .. } => {
                let idx = usize::try_from(code).ok()?;
                (idx < dict.len()).then(|| dict.bytes_at(idx))
            }
        }
    }

    /// Returns `true` if `retained` points to the exact same underlying dictionary.
    #[inline]
    fn matches_retained(&self, retained: &RetainedDict) -> bool {
        match *self {
            Self::Flat(d) => retained.ptr_eq_flat(d.flat()),
            Self::VarBinView { dict, .. } => retained.ptr_eq_cached(dict),
        }
    }

    /// Registers this dictionary into `registry` and returns its packed `dict_id`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Internal`] on registry overflow.
    fn register_in(
        &self,
        registry: &mut DictRegistry,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<u32> {
        match *self {
            Self::Flat(d) => registry.register_flat(d, budget),
            Self::VarBinView { dict, .. } => registry.register_cached_vbv(dict, budget),
        }
    }

    /// Clones an owned [`RetainedDict`] handle for caching in [`DictGroupCodeCache`].
    #[inline]
    fn to_retained(self) -> RetainedDict {
        match self {
            Self::Flat(d) => RetainedDict::Flat(d.clone()),
            Self::VarBinView { dict, .. } => RetainedDict::VarBinView(Arc::clone(dict)),
        }
    }
}

/// Per-worker dictionary code cache for [`DictCodeRef`] group keys: caches
/// `hash` (only when `entry_hashes` is absent) and `group_slot` per unique
/// code per slice with zero [`ByteArena`] copies.
#[derive(Default)]
struct DictGroupCodeCache {
    /// Currently bound dictionary handle (`Flat` or `VarBinView`).
    bound: Option<RetainedDict>,
    /// Registered `dict_id` of `bound` inside [`FusedDistinctAggregator::dict_registry`].
    bound_dict_id: u32,
    /// Per-code generation stamp (`seen_gen[code] == cur_gen` => already seen).
    seen_gen: Vec<u32>,
    /// Monotonic bind generation.
    cur_gen: u32,
    /// Cached 64-bit hashes per code (populated only when `entry_hashes` is `None`).
    cached_hash: Vec<u64>,
    /// Cached [`DictWorkerGroupTable`] slot per code (`UNRESOLVED_SLOT` = unresolved).
    cached_slot: Vec<u32>,
    /// Total dictionary slices bound by this cache.
    dict_binds: usize,
    /// Total inline hashes computed on uncached dictionary entries.
    hashes_computed: usize,
    /// Repeated code lookups served without recomputing/reprobing.
    #[cfg(test)]
    dedup_skips: usize,
}

impl DictGroupCodeCache {
    /// Sentinel in `cached_slot` indicating the group table slot is not yet resolved.
    const UNRESOLVED_SLOT: u32 = u32::MAX;

    /// Binds `dict` into `registry` and prepares per-code memoization arrays,
    /// returning the registered `dict_id`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Internal`] on registry overflow.
    fn try_bind_ref(
        &mut self,
        dict: DictTileRef<'_>,
        registry: &mut DictRegistry,
        need_slots: bool,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<u32> {
        let same_dict = self
            .bound
            .as_ref()
            .is_some_and(|cur| dict.matches_retained(cur));
        let len = dict.len();
        if same_dict {
            if need_slots && self.cached_slot.len() < len {
                let extra = len.saturating_sub(self.cached_slot.len());
                let growth = vec_growth_bytes_for(&self.cached_slot, extra);
                budget.pre_admit(growth)?;
                self.cached_slot.resize(len, Self::UNRESOLVED_SLOT);
            }
            return Ok(self.bound_dict_id);
        }
        let dict_id = dict.register_in(registry, budget)?;
        let need_hash_cache = dict.entry_hashes().is_none();
        let mut growth = 0usize;
        if self.seen_gen.len() < len {
            growth = growth.saturating_add(vec_growth_bytes_for(
                &self.seen_gen,
                len - self.seen_gen.len(),
            ));
        }
        if need_hash_cache && self.cached_hash.len() < len {
            growth = growth.saturating_add(vec_growth_bytes_for(
                &self.cached_hash,
                len - self.cached_hash.len(),
            ));
        }
        if need_slots && self.cached_slot.len() < len {
            growth = growth.saturating_add(vec_growth_bytes_for(
                &self.cached_slot,
                len - self.cached_slot.len(),
            ));
        }
        budget.pre_admit(growth)?;
        if self.seen_gen.len() < len {
            self.seen_gen.resize(len, 0);
        }
        if need_hash_cache && self.cached_hash.len() < len {
            self.cached_hash.resize(len, 0);
        }
        if need_slots && self.cached_slot.len() < len {
            self.cached_slot.resize(len, Self::UNRESOLVED_SLOT);
        }
        if self.cur_gen == u32::MAX {
            self.seen_gen.fill(0);
            self.cur_gen = 1;
        } else {
            self.cur_gen += 1;
        }
        self.bound = Some(dict.to_retained());
        self.bound_dict_id = dict_id;
        self.dict_binds = self.dict_binds.saturating_add(1);
        Ok(dict_id)
    }

    /// Resolves the canonical 64-bit hash for `code` in `O(1)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds.
    #[inline]
    fn resolve_hash_ref(
        &mut self,
        dict: DictTileRef<'_>,
        code: u32,
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<u64> {
        let len = dict.len();
        let idx = usize::try_from(code).map_err(|_| {
            DataFusionError::Internal(format!(
                "dictionary code {code} exceeds usize for dict len={len}"
            ))
        })?;
        if idx >= len {
            return Err(DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for dict len={len}"
            )));
        }
        let entry_hashes = dict.entry_hashes();
        if self.seen_gen[idx] == self.cur_gen {
            #[cfg(test)]
            {
                self.dedup_skips = self.dedup_skips.saturating_add(1);
            }
            if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
                return Ok(h);
            }
            return Ok(self.cached_hash[idx]);
        }
        let h = if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
            h
        } else {
            let bytes = dict.get_bytes(code).ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "dictionary code {code} out of bounds for dict len={len}"
                ))
            })?;
            self.hashes_computed = self.hashes_computed.saturating_add(1);
            let h = hasher.hash_bytes(bytes);
            self.cached_hash[idx] = h;
            h
        };
        if idx < self.cached_slot.len() {
            self.cached_slot[idx] = Self::UNRESOLVED_SLOT;
        }
        self.seen_gen[idx] = self.cur_gen;
        Ok(h)
    }

    /// Resolves `(DictCodeRef, group_hash, group_slot)` in `O(1)` using
    /// per-slice memoization so `groups` is probed at most once per unique
    /// dictionary code per slice.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds or
    /// [`DataFusionError::ResourcesExhausted`] on group table OOM.
    #[inline]
    #[expect(
        clippy::too_many_arguments,
        reason = "internal per-code memoization helper passing dict ref, id, code, group table, registry, hasher, and budget"
    )]
    fn resolve_with_slot_ref(
        &mut self,
        dict: DictTileRef<'_>,
        dict_id: u32,
        code: u32,
        groups: &mut DictWorkerGroupTable,
        dicts: &DictRegistry,
        hasher: &LocalByteHasher,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<(DictCodeRef, u64, usize)> {
        let len = dict.len();
        let idx = usize::try_from(code).map_err(|_| {
            DataFusionError::Internal(format!(
                "dictionary code {code} exceeds usize for dict len={len}"
            ))
        })?;
        if idx >= len {
            return Err(DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for dict len={len}"
            )));
        }
        let entry_hashes = dict.entry_hashes();
        let gk = DictCodeRef::new(dict_id, code);
        if self.seen_gen[idx] == self.cur_gen {
            let h = if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
                h
            } else {
                self.cached_hash[idx]
            };
            let slot_u32 = self.cached_slot[idx];
            if slot_u32 != Self::UNRESOLVED_SLOT {
                #[cfg(test)]
                {
                    self.dedup_skips = self.dedup_skips.saturating_add(1);
                }
                return Ok((gk, h, slot_u32 as usize));
            }
            let slot = groups.try_probe_or_insert(gk, h, dicts, budget)?;
            self.cached_slot[idx] = u32::try_from(slot).expect("worker group slot fits in u32");
            #[cfg(test)]
            {
                self.dedup_skips = self.dedup_skips.saturating_add(1);
            }
            return Ok((gk, h, slot));
        }
        let h = if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
            h
        } else {
            let bytes = dict.get_bytes(code).ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "dictionary code {code} out of bounds for dict len={len}"
                ))
            })?;
            self.hashes_computed = self.hashes_computed.saturating_add(1);
            let h = hasher.hash_bytes(bytes);
            self.cached_hash[idx] = h;
            h
        };
        let slot = groups.try_probe_or_insert(gk, h, dicts, budget)?;
        self.cached_slot[idx] = u32::try_from(slot).expect("worker group slot fits in u32");
        self.seen_gen[idx] = self.cur_gen;
        Ok((gk, h, slot))
    }

    /// Estimates heap bytes currently retained by this cache.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.seen_gen
            .capacity()
            .saturating_mul(size_of::<u32>())
            .saturating_add(self.cached_hash.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.cached_slot.capacity().saturating_mul(size_of::<u32>()))
    }
}

/// Merged group row keyed by compact 8-byte [`DictCodeRef`].
struct DictMergedGroup {
    /// Dictionary group key (`DictCodeRef::NULL` = SQL `NULL`).
    key: DictCodeRef,
    /// Exact unique distinct counts per distinct column (`Single`/`Final`).
    distinct_counts: Vec<u64>,
    /// Deduplicated distinct values per distinct column (`Partial`).
    distinct_values: Vec<Vec<DistinctScalar>>,
    /// Merged ordinary rider states.
    riders: Vec<RiderState>,
}

impl DictMergedGroup {
    /// Estimates heap bytes owned by this group beyond `size_of::<Self>()`.
    #[inline]
    fn extra_heap_bytes(&self) -> usize {
        let count_bytes = self
            .distinct_counts
            .capacity()
            .saturating_mul(size_of::<u64>());
        let rider_bytes = self
            .riders
            .capacity()
            .saturating_mul(size_of::<RiderState>());
        let val_outer = self
            .distinct_values
            .capacity()
            .saturating_mul(size_of::<Vec<DistinctScalar>>());
        let val_inner: usize = self
            .distinct_values
            .iter()
            .map(|vs| {
                vs.capacity()
                    .saturating_mul(size_of::<DistinctScalar>())
                    .saturating_add(
                        vs.iter()
                            .map(DistinctScalar::extra_heap_bytes)
                            .sum::<usize>(),
                    )
            })
            .sum();
        count_bytes
            .saturating_add(rider_bytes)
            .saturating_add(val_outer)
            .saturating_add(val_inner)
    }
}

/// Estimates total heap bytes owned by a `Vec<DictMergedGroup>`.
fn dict_merged_groups_bytes(groups: &[DictMergedGroup]) -> usize {
    groups
        .len()
        .saturating_mul(size_of::<DictMergedGroup>())
        .saturating_add(
            groups
                .iter()
                .map(DictMergedGroup::extra_heap_bytes)
                .sum::<usize>(),
        )
}

/// Common read-only view shared between [`MergedGroup<FusedGroupKey>`] and
/// [`DictMergedGroup`] for Arrow distinct/rider output batch emission.
trait MergedGroupView {
    /// Returns partial distinct values per distinct column.
    fn distinct_values(&self) -> &[Vec<DistinctScalar>];
    /// Returns merged ordinary rider states.
    fn riders(&self) -> &[RiderState];
}

impl MergedGroupView for MergedGroup<FusedGroupKey> {
    #[inline]
    fn distinct_values(&self) -> &[Vec<DistinctScalar>] {
        &self.distinct_values
    }

    #[inline]
    fn riders(&self) -> &[RiderState] {
        &self.riders
    }
}

impl MergedGroupView for DictMergedGroup {
    #[inline]
    fn distinct_values(&self) -> &[Vec<DistinctScalar>] {
        &self.distinct_values
    }

    #[inline]
    fn riders(&self) -> &[RiderState] {
        &self.riders
    }
}

/// Compares two optional SQL values using `(descending, nulls_first)`.
#[inline]
fn cmp_option_sql_local<T>(
    a: Option<T>,
    b: Option<T>,
    descending: bool,
    nulls_first: bool,
    cmp_some: impl FnOnce(T, T) -> std::cmp::Ordering,
) -> std::cmp::Ordering {
    match (a, b) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => {
            if nulls_first {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }
        }
        (Some(_), None) => {
            if nulls_first {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }
        }
        (Some(x), Some(y)) => {
            let ord = cmp_some(x, y);
            if descending { ord.reverse() } else { ord }
        }
    }
}

/// Compares two [`RiderState`] values using finalized SQL semantics with
/// `(descending, nulls_first)` ordering.
#[inline]
fn cmp_dict_rider_state_sql(
    a: &RiderState,
    b: &RiderState,
    descending: bool,
    nulls_first: bool,
) -> std::cmp::Ordering {
    match (a, b) {
        (RiderState::Count(va), RiderState::Count(vb)) => {
            let ord = va.cmp(vb);
            if descending { ord.reverse() } else { ord }
        }
        (
            RiderState::SumI64 {
                sum: sa,
                has_value: ha,
            },
            RiderState::SumI64 {
                sum: sb,
                has_value: hb,
            },
        ) => cmp_option_sql_local(
            ha.then_some(*sa),
            hb.then_some(*sb),
            descending,
            nulls_first,
            |x, y| x.cmp(&y),
        ),
        (
            RiderState::SumU64 {
                sum: sa,
                has_value: ha,
            },
            RiderState::SumU64 {
                sum: sb,
                has_value: hb,
            },
        ) => cmp_option_sql_local(
            ha.then_some(*sa),
            hb.then_some(*sb),
            descending,
            nulls_first,
            |x, y| x.cmp(&y),
        ),
        (
            RiderState::SumF64 {
                sum: sa,
                has_value: ha,
            },
            RiderState::SumF64 {
                sum: sb,
                has_value: hb,
            },
        ) => cmp_option_sql_local(
            ha.then_some(*sa),
            hb.then_some(*sb),
            descending,
            nulls_first,
            |x, y| x.total_cmp(&y),
        ),
        (RiderState::Avg { sum: sa, count: ca }, RiderState::Avg { sum: sb, count: cb }) => {
            cmp_option_sql_local(
                (*ca > 0).then(|| *sa / (*ca as f64)),
                (*cb > 0).then(|| *sb / (*cb as f64)),
                descending,
                nulls_first,
                |x, y| x.total_cmp(&y),
            )
        }
        (
            RiderState::MinI64 {
                value: va,
                has_value: ha,
            },
            RiderState::MinI64 {
                value: vb,
                has_value: hb,
            },
        )
        | (
            RiderState::MaxI64 {
                value: va,
                has_value: ha,
            },
            RiderState::MaxI64 {
                value: vb,
                has_value: hb,
            },
        ) => cmp_option_sql_local(
            ha.then_some(*va),
            hb.then_some(*vb),
            descending,
            nulls_first,
            |x, y| x.cmp(&y),
        ),
        (
            RiderState::MinU64 {
                value: va,
                has_value: ha,
            },
            RiderState::MinU64 {
                value: vb,
                has_value: hb,
            },
        )
        | (
            RiderState::MaxU64 {
                value: va,
                has_value: ha,
            },
            RiderState::MaxU64 {
                value: vb,
                has_value: hb,
            },
        ) => cmp_option_sql_local(
            ha.then_some(*va),
            hb.then_some(*vb),
            descending,
            nulls_first,
            |x, y| x.cmp(&y),
        ),
        (
            RiderState::MinF64 {
                value: va,
                has_value: ha,
            },
            RiderState::MinF64 {
                value: vb,
                has_value: hb,
            },
        )
        | (
            RiderState::MaxF64 {
                value: va,
                has_value: ha,
            },
            RiderState::MaxF64 {
                value: vb,
                has_value: hb,
            },
        ) => cmp_option_sql_local(
            ha.then_some(*va),
            hb.then_some(*vb),
            descending,
            nulls_first,
            |x, y| x.total_cmp(&y),
        ),
        _ => std::cmp::Ordering::Equal,
    }
}

/// Compares two [`DictMergedGroup`]s according to `spec` (`Less` means `a`
/// ranks earlier / better in final SQL output), resolving dictionary bytes
/// from `dicts` only on key tie-breaks.
#[inline]
fn cmp_dict_merged_group(
    a: &DictMergedGroup,
    b: &DictMergedGroup,
    spec: DistinctTopKSpec,
    dicts: &DictRegistry,
) -> std::cmp::Ordering {
    let primary = match spec.order_by {
        DistinctTopKOrderBy::DistinctCount(idx) => {
            let ca = a.distinct_counts.get(idx).copied().unwrap_or(0);
            let cb = b.distinct_counts.get(idx).copied().unwrap_or(0);
            let ord = ca.cmp(&cb);
            if spec.descending { ord.reverse() } else { ord }
        }
        DistinctTopKOrderBy::Rider(idx) => match (a.riders.get(idx), b.riders.get(idx)) {
            (Some(ra), Some(rb)) => {
                cmp_dict_rider_state_sql(ra, rb, spec.descending, spec.nulls_first)
            }
            _ => std::cmp::Ordering::Equal,
        },
    };
    if primary != std::cmp::Ordering::Equal {
        return primary;
    }
    let (key_desc, key_nulls_first) = spec.key_tie_break.unwrap_or((false, false));
    dicts.cmp_ref(a.key, b.key, key_desc, key_nulls_first)
}

/// Heap element wrapping [`DictMergedGroup`] so the worst current winner sits
/// at the top of the max-[`BinaryHeap`].
struct DictTopKHeapEntry<'a> {
    /// Candidate merged group.
    group: DictMergedGroup,
    /// Shared Top-K specification.
    spec: DistinctTopKSpec,
    /// Shared dictionary registry for key tie-breaks.
    dicts: &'a DictRegistry,
}

impl PartialEq for DictTopKHeapEntry<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for DictTopKHeapEntry<'_> {}

impl PartialOrd for DictTopKHeapEntry<'_> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DictTopKHeapEntry<'_> {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        cmp_dict_merged_group(&self.group, &other.group, self.spec, self.dicts)
    }
}

/// Bounded Top-K max-heap retaining at most `limit + offset` winning
/// [`DictMergedGroup`]s while tracking exact heap bytes.
struct DictBoundedTopKHeap<'a> {
    /// Top-K ordering and retention spec.
    spec: DistinctTopKSpec,
    /// Shared dictionary registry.
    dicts: &'a DictRegistry,
    /// Bounded max-heap of winning groups.
    heap: BinaryHeap<DictTopKHeapEntry<'a>>,
    /// Running extra heap bytes across resident groups.
    retained_extra_bytes: usize,
}

impl<'a> DictBoundedTopKHeap<'a> {
    /// Estimates initial container bytes for `spec.keep_count()`.
    #[inline]
    fn initial_container_bytes(spec: DistinctTopKSpec) -> usize {
        spec.keep_count()
            .min(16_384)
            .saturating_mul(size_of::<DictTopKHeapEntry<'static>>())
    }

    /// Creates a new [`DictBoundedTopKHeap`].
    fn new(spec: DistinctTopKSpec, dicts: &'a DictRegistry) -> Self {
        Self {
            spec,
            dicts,
            heap: BinaryHeap::with_capacity(spec.keep_count().min(16_384)),
            retained_extra_bytes: 0,
        }
    }

    /// Returns heap bytes currently retained by this Top-K heap.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.heap
            .capacity()
            .saturating_mul(size_of::<DictTopKHeapEntry<'a>>())
            .saturating_add(self.retained_extra_bytes)
    }

    /// Offers all `groups` into the bounded heap, pre-admitting any growth.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on cancellation.
    fn try_offer_all(
        &mut self,
        groups: Vec<DictMergedGroup>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let keep = self.spec.keep_count();
        if keep == 0 {
            return Ok(());
        }
        for (i, group) in groups.into_iter().enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let entry = DictTopKHeapEntry {
                group,
                spec: self.spec,
                dicts: self.dicts,
            };
            if self.heap.len() < keep {
                let extra = entry.group.extra_heap_bytes();
                let growth = if self.heap.len() == self.heap.capacity() {
                    self.heap
                        .capacity()
                        .max(8)
                        .saturating_mul(size_of::<DictTopKHeapEntry<'a>>())
                } else {
                    0
                };
                tracked.try_grow_to(
                    base_bytes
                        .saturating_add(self.allocated_bytes())
                        .saturating_add(growth)
                        .saturating_add(extra),
                )?;
                self.retained_extra_bytes = self.retained_extra_bytes.saturating_add(extra);
                self.heap.push(entry);
            } else if let Some(worst) = self.heap.peek()
                && entry < *worst
            {
                let new_extra = entry.group.extra_heap_bytes();
                if let Some(evicted) = self.heap.pop() {
                    let old_extra = evicted.group.extra_heap_bytes();
                    self.retained_extra_bytes = self
                        .retained_extra_bytes
                        .saturating_sub(old_extra)
                        .saturating_add(new_extra);
                }
                self.heap.push(entry);
            }
        }
        Ok(())
    }

    /// Consumes the heap and returns all retained `<= limit + offset` winning
    /// candidates in SQL output order without applying `offset` slicing (used
    /// by intermediate partition and per-worker heaps before final Top-K merge).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation.
    fn try_into_sorted_groups(
        self,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Vec<DictMergedGroup>> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let sorted = self.heap.into_sorted_vec();
        let mut out: Vec<DictMergedGroup> = sorted.into_iter().map(|e| e.group).collect();
        out.shrink_to_fit();
        Ok(out)
    }

    /// Consumes the final query-wide heap and returns the winning groups in
    /// SQL output order after applying `OFFSET` and `LIMIT`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation.
    fn try_into_final_groups(
        self,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Vec<DictMergedGroup>> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let sorted = self.heap.into_sorted_vec();
        let mut out: Vec<DictMergedGroup> = sorted
            .into_iter()
            .skip(self.spec.offset)
            .take(self.spec.limit)
            .map(|e| e.group)
            .collect();
        out.shrink_to_fit();
        Ok(out)
    }
}

/// Partition-local merge table combining [`DictRiderChunk`]s and deduplicated
/// distinct counts/values for [`DictCodeRef`] group keys.
struct DictMergeTable {
    /// Open-addressed hash table mapping `group_hash -> dense slot`.
    table: FlatTagTable<u32>,
    /// Unique dictionary group keys in this partition.
    keys: Vec<DictCodeRef>,
    /// Cached 64-bit group hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Flat row-major merged ordinary rider states (`keys.len() * num_riders`).
    riders: Vec<RiderState>,
    /// Flat row-major accumulated distinct counts (`keys.len() * num_distincts`).
    distinct_counts: Vec<u64>,
    /// Flat row-major accumulated distinct values (`keys.len() * num_distincts`),
    /// populated only in `Partial` mode.
    distinct_values: Vec<Vec<DistinctScalar>>,
    /// Number of distinct columns.
    num_distincts: usize,
    /// Number of ordinary riders.
    num_riders: usize,
    /// Whether `distinct_values` is populated (`Partial` mode).
    collect_values: bool,
    /// Running total of heap bytes inside inner `distinct_values` vectors and
    /// their [`DistinctScalar`] payloads, keeping [`Self::allocated_bytes`]
    /// `O(1)`.
    distinct_val_bytes: usize,
    /// Number of governed reservation growth calls triggered during
    /// [`Self::try_probe_or_insert`] (tests only; verifies logarithmic growth).
    #[cfg(test)]
    reservation_grows: usize,
    /// Number of actual group-table lookup invocations executed via
    /// [`Self::try_probe_or_insert`] (tests only).
    #[cfg(test)]
    group_table_lookups: usize,
}

impl DictMergeTable {
    /// Estimates heap bytes required by [`Self::with_capacity`].
    fn estimate_capacity_bytes(
        init_cap: usize,
        num_riders: usize,
        num_distincts: usize,
        collect_values: bool,
    ) -> usize {
        let table_est = estimate_flat_tag_table_bytes(init_cap);
        let key_bytes = init_cap.saturating_mul(size_of::<DictCodeRef>());
        let hash_bytes = init_cap.saturating_mul(size_of::<u64>());
        let rider_bytes = init_cap
            .saturating_mul(num_riders)
            .saturating_mul(size_of::<RiderState>());
        let distinct_count_bytes = init_cap
            .saturating_mul(num_distincts)
            .saturating_mul(size_of::<u64>());
        let distinct_val_bytes = if collect_values {
            init_cap
                .saturating_mul(num_distincts)
                .saturating_mul(size_of::<Vec<DistinctScalar>>())
        } else {
            0
        };
        table_est
            .saturating_add(key_bytes)
            .saturating_add(hash_bytes)
            .saturating_add(rider_bytes)
            .saturating_add(distinct_count_bytes)
            .saturating_add(distinct_val_bytes)
    }

    /// Creates a [`DictMergeTable`] pre-sized for `init_cap` groups with flat
    /// row-major rider and distinct-count storage.
    fn with_capacity(
        init_cap: usize,
        num_riders: usize,
        num_distincts: usize,
        collect_values: bool,
    ) -> Self {
        Self {
            table: FlatTagTable::with_capacity(init_cap),
            keys: Vec::with_capacity(init_cap),
            hashes: Vec::with_capacity(init_cap),
            riders: Vec::with_capacity(init_cap.saturating_mul(num_riders)),
            distinct_counts: Vec::with_capacity(init_cap.saturating_mul(num_distincts)),
            distinct_values: if collect_values {
                Vec::with_capacity(init_cap.saturating_mul(num_distincts))
            } else {
                Vec::new()
            },
            num_distincts,
            num_riders,
            collect_values,
            distinct_val_bytes: 0,
            #[cfg(test)]
            reservation_grows: 0,
            #[cfg(test)]
            group_table_lookups: 0,
        }
    }

    /// Returns the total number of actual [`DictMergeTable`] group-table
    /// lookups recorded on this table (tests only).
    #[cfg(test)]
    #[must_use]
    const fn group_table_lookups(&self) -> usize {
        self.group_table_lookups
    }

    /// Returns heap bytes currently retained by this merge table in `O(1)`.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(
                self.keys
                    .capacity()
                    .saturating_mul(size_of::<DictCodeRef>()),
            )
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(
                self.riders
                    .capacity()
                    .saturating_mul(size_of::<RiderState>()),
            )
            .saturating_add(
                self.distinct_counts
                    .capacity()
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(
                self.distinct_values
                    .capacity()
                    .saturating_mul(size_of::<Vec<DistinctScalar>>()),
            )
            .saturating_add(self.distinct_val_bytes)
    }

    /// Estimates `(table_peak, vec_growth)` if inserting one new group triggers
    /// [`FlatTagTable`] growth or geometric resizing of any flat storage vector.
    /// Returns `(0, 0)` on the steady-state fast path when spare capacity exists.
    #[inline]
    fn next_insert_peak_growth_bytes(&self) -> (usize, usize) {
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let mut vec_growth = vec_growth_bytes_for(&self.keys, 1)
            .saturating_add(vec_growth_bytes_for(&self.hashes, 1))
            .saturating_add(vec_growth_bytes_for(&self.riders, self.num_riders))
            .saturating_add(vec_growth_bytes_for(
                &self.distinct_counts,
                self.num_distincts,
            ));
        if self.collect_values {
            vec_growth = vec_growth.saturating_add(vec_growth_bytes_for(
                &self.distinct_values,
                self.num_distincts,
            ));
        }
        (table_peak, vec_growth)
    }

    /// Probes or inserts `(key, hash)`, pre-admitting any table/vector growth
    /// only when a geometric resize is actually required.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in a single partition exceeds
    /// `u32::MAX`.
    #[inline]
    fn try_probe_or_insert(
        &mut self,
        key: DictCodeRef,
        hash: u64,
        rider_kinds: &[RiderKind],
        dicts: &DictRegistry,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<usize> {
        #[cfg(test)]
        {
            self.group_table_lookups = self.group_table_lookups.saturating_add(1);
        }
        let th = table_hash(hash);
        let (table_peak, vec_growth) = self.next_insert_peak_growth_bytes();
        let total_peak = table_peak.saturating_add(vec_growth);
        let mut old_table_bytes = 0usize;
        if total_peak > 0 {
            let keys_ref = &self.keys;
            let hashes_ref = &self.hashes;
            if let Some(&slot_u32) = self.table.find(th, |&idx| {
                let s = idx as usize;
                hashes_ref[s] == hash && dicts.eq_ref(keys_ref[s], key)
            }) {
                return Ok(slot_u32 as usize);
            }
            old_table_bytes = self.table.allocation_size();
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(total_peak),
            )?;
            #[cfg(test)]
            {
                self.reservation_grows = self.reservation_grows.saturating_add(1);
            }
        }
        let next_idx = u32::try_from(self.keys.len()).expect("merge group count fits in u32");
        let keys_ref = &self.keys;
        let hashes_ref = &self.hashes;
        let (&mut idx, inserted) = self.table.get_or_insert_with(
            th,
            |&s| {
                let si = s as usize;
                hashes_ref[si] == hash && dicts.eq_ref(keys_ref[si], key)
            },
            |&s| table_hash(hashes_ref[s as usize]),
            || next_idx,
        );
        let slot = idx as usize;
        if inserted {
            self.keys.push(key);
            self.hashes.push(hash);
            for k in rider_kinds {
                self.riders.push(RiderState::for_kind(k));
            }
            for _ in 0..self.num_distincts {
                self.distinct_counts.push(0);
                if self.collect_values {
                    self.distinct_values.push(Vec::new());
                }
            }
            if table_peak > 0 && old_table_bytes > 0 {
                tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))?;
            }
        }
        Ok(slot)
    }

    /// Merges all groups from one [`DictRiderChunk`] into this table.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on cancellation.
    fn merge_rider_chunk(
        &mut self,
        chunk: &DictRiderChunk,
        rider_kinds: &[RiderKind],
        dicts: &DictRegistry,
        tracked: &mut TrackedReservation,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let num_riders = self.num_riders;
        for i in 0..chunk.len() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let slot = self.try_probe_or_insert(
                chunk.keys[i],
                chunk.hashes[i],
                rider_kinds,
                dicts,
                tracked,
                0,
            )?;
            let dst_base = slot * num_riders;
            let src_base = i * chunk.num_riders;
            for ri in 0..num_riders {
                self.riders[dst_base + ri].merge_from(&chunk.riders[src_base + ri]);
            }
        }
        Ok(())
    }

    /// Adds `delta` to group `slot`'s distinct count for `distinct_idx`.
    #[inline]
    fn add_distinct_count(&mut self, slot: usize, distinct_idx: usize, delta: u64) {
        let idx = slot * self.num_distincts + distinct_idx;
        self.distinct_counts[idx] = self.distinct_counts[idx].saturating_add(delta);
    }

    /// Appends one unique [`DistinctScalar`] into group `slot` for `Partial`
    /// mode, pre-admitting vector growth and scalar heap bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    fn try_add_distinct_value(
        &mut self,
        slot: usize,
        distinct_idx: usize,
        scalar: DistinctScalar,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        let idx = slot * self.num_distincts + distinct_idx;
        let extra = scalar.extra_heap_bytes();
        let cur_alloc = self.allocated_bytes();
        let vec = &mut self.distinct_values[idx];
        let growth = vec_growth_bytes_for(vec, 1);
        let delta = growth.saturating_add(extra);
        if delta > 0 {
            tracked.try_grow_to(base_bytes.saturating_add(cur_alloc).saturating_add(delta))?;
        }
        let cap_before = vec.capacity();
        vec.push(scalar);
        let cap_delta = vec.capacity().saturating_sub(cap_before);
        self.distinct_val_bytes = self
            .distinct_val_bytes
            .saturating_add(cap_delta.saturating_mul(size_of::<DistinctScalar>()))
            .saturating_add(extra);
        self.distinct_counts[idx] = self.distinct_counts[idx].saturating_add(1);
        Ok(())
    }

    /// Drains all merged groups from this table into a `Vec<DictMergedGroup>`,
    /// pre-admitting output container and per-group slice allocations before
    /// copying.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on cancellation.
    fn try_drain_groups(
        mut self,
        tracked: &mut TrackedReservation,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Vec<DictMergedGroup>> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let n = self.keys.len();
        let num_riders = self.num_riders;
        let num_distincts = self.num_distincts;
        let per_group_copy = size_of::<DictMergedGroup>()
            .saturating_add(num_riders.saturating_mul(size_of::<RiderState>()))
            .saturating_add(num_distincts.saturating_mul(size_of::<u64>()))
            .saturating_add(if self.collect_values {
                num_distincts.saturating_mul(size_of::<Vec<DistinctScalar>>())
            } else {
                0
            });
        let drain_peak = n.saturating_mul(per_group_copy);
        if drain_peak > 0 {
            tracked.try_grow_to(self.allocated_bytes().saturating_add(drain_peak))?;
        }
        let mut out = Vec::with_capacity(n);
        for slot in 0..n {
            if slot.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let r_start = slot * num_riders;
            let riders = self.riders[r_start..r_start + num_riders].to_vec();
            let d_start = slot * num_distincts;
            let distinct_counts = self.distinct_counts[d_start..d_start + num_distincts].to_vec();
            let distinct_values = if self.collect_values {
                self.distinct_values[d_start..d_start + num_distincts]
                    .iter_mut()
                    .map(std::mem::take)
                    .collect()
            } else {
                Vec::new()
            };
            out.push(DictMergedGroup {
                key: self.keys[slot],
                distinct_counts,
                distinct_values,
                riders,
            });
        }
        self.table = FlatTagTable::new();
        self.hashes = Vec::new();
        Ok(out)
    }
}

/// Deduplicates one partition of [`DictDistinctPair<V>`] chunks, batches
/// surviving unique pairs by [`DictCodeRef`] group key, and folds each group
/// batch into `table` with one [`DictMergeTable::try_probe_or_insert`] lookup
/// per emitted group batch rather than per surviving pair.
///
/// Retains exact collision verification (`dicts.eq_ref` + `val.eq_val`) and
/// L2-resident 64-sub-bucket subdivision for high-cardinality partitions.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
#[expect(
    clippy::too_many_arguments,
    reason = "batched dict fold passing chunks, distinct index, merge table, riders, dicts, dedup ctx, and table reservation"
)]
fn fold_dict_partition_into_table<V: DistinctValue>(
    mut chunks: Vec<Vec<DictDistinctPair<V>>>,
    d_idx: usize,
    table: &mut DictMergeTable,
    rider_kinds: &[RiderKind],
    collect_values: bool,
    dicts: &DictRegistry,
    ctx: &DedupContext<'_>,
    table_tracked: &mut TrackedReservation,
) -> DataFusionResult<()> {
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    if total_pairs == 0 {
        return Ok(());
    }

    #[cfg(test)]
    let lookups_before = table.group_table_lookups();

    if !collect_values {
        dedup_dict_partition_counts(chunks, dicts, ctx, |gk, gh, delta| {
            let slot = table.try_probe_or_insert(gk, gh, rider_kinds, dicts, table_tracked, 0)?;
            table.add_distinct_count(slot, d_idx, delta);
            #[cfg(test)]
            DICT_EMITTED_GROUP_BATCHES.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })?;
        #[cfg(test)]
        {
            let fold_lookups = table.group_table_lookups().saturating_sub(lookups_before);
            DICT_MERGE_TABLE_FOLD_LOOKUPS.fetch_add(fold_lookups, Ordering::Relaxed);
        }
        return Ok(());
    }

    let mut dedup_tracked = TrackedReservation::new("FusedDistinct::dict_dedup", ctx.memory_pool);
    let mut local_values = DictLocalGroupValues::new();
    if total_pairs <= DISTINCT_DIRECT_THRESHOLD {
        let init_cap = total_pairs.min(16_384);
        dedup_tracked.sync_exact(DictDedupScratch::<V>::estimate_capacity_bytes(init_cap))?;
        let mut dedup = DictDedupScratch::with_capacity(init_cap);
        dedup_tracked.sync(dedup.allocated_bytes())?;

        for chunk in chunks.drain(..) {
            if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let freed = chunk
                .capacity()
                .saturating_mul(size_of::<DictDistinctPair<V>>());
            for (i, entry) in chunk.into_iter().enumerate() {
                if i.is_multiple_of(4_096)
                    && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let values_bytes = local_values.allocated_bytes();
                if dedup.try_insert_pair(
                    entry,
                    ctx.arena,
                    dicts,
                    &mut dedup_tracked,
                    values_bytes,
                )? {
                    let dedup_bytes = dedup.allocated_bytes();
                    let payload = entry.val.scalar_extra_heap_bytes(ctx.arena);
                    local_values.try_add_value(
                        entry.key,
                        payload,
                        || entry.val.to_scalar(ctx.arena),
                        dicts,
                        ctx.hasher,
                        &mut dedup_tracked,
                        dedup_bytes,
                    )?;
                }
            }
            if let Some(p1) = ctx.ingest_res {
                p1.release(freed);
            }
        }
        drop(dedup);
    } else {
        let (mut sub_buckets, sb_bytes) = scatter_dict_pairs_into_sub_buckets(
            chunks,
            total_pairs,
            &mut dedup_tracked,
            ctx.ingest_res,
            ctx.cancel,
        )?;

        let mut remaining_sb_bytes = sb_bytes;
        let mut dedup = DictDedupScratch::new();
        for bucket in sub_buckets.drain(..) {
            if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let bucket_cap_bytes = bucket
                .capacity()
                .saturating_mul(size_of::<DictDistinctPair<V>>());
            if !bucket.is_empty() {
                dedup.reset();
                dedup.dedup_bucket_append_with(
                    &bucket,
                    ctx.arena,
                    dicts,
                    &mut dedup_tracked,
                    remaining_sb_bytes,
                    local_values.allocated_bytes(),
                    ctx.cancel,
                    |k, v, tr, base_plus_dedup| {
                        let payload = v.scalar_extra_heap_bytes(ctx.arena);
                        local_values.try_add_value(
                            k,
                            payload,
                            || v.to_scalar(ctx.arena),
                            dicts,
                            ctx.hasher,
                            tr,
                            base_plus_dedup,
                        )?;
                        Ok(local_values.allocated_bytes())
                    },
                )?;
            }
            drop(bucket);
            remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
            dedup_tracked.sync(
                remaining_sb_bytes
                    .saturating_add(dedup.allocated_bytes())
                    .saturating_add(local_values.allocated_bytes()),
            )?;
        }
        drop(dedup);
    }

    local_values.release_cache();
    dedup_tracked.sync(local_values.allocated_bytes())?;
    local_values.emit_into(ctx.cancel, |gk, gh, scalars| {
        let slot = table.try_probe_or_insert(gk, gh, rider_kinds, dicts, table_tracked, 0)?;
        #[cfg(test)]
        DICT_EMITTED_GROUP_BATCHES.fetch_add(1, Ordering::Relaxed);
        for scalar in scalars {
            let payload = scalar.extra_heap_bytes();
            if payload > 0 {
                dedup_tracked.shrink_up_to(payload);
            }
            table.try_add_distinct_value(slot, d_idx, scalar, table_tracked, 0)?;
        }
        Ok(())
    })?;
    dedup_tracked.sync_exact(0)?;
    #[cfg(test)]
    {
        let fold_lookups = table.group_table_lookups().saturating_sub(lookups_before);
        DICT_MERGE_TABLE_FOLD_LOOKUPS.fetch_add(fold_lookups, Ordering::Relaxed);
    }
    Ok(())
}

/// Merges one radix partition's [`DictRiderChunk`]s and
/// [`DictDistinctPartitionChunks`] into [`DictMergedGroup`]s (optionally
/// filtering through [`DictBoundedTopKHeap`]).
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
#[expect(
    clippy::too_many_arguments,
    reason = "internal partition merge helper passing rider/distinct chunks, metadata, dicts, arena, hasher, pool, ingest pool, and cancel token"
)]
fn merge_dict_partition(
    rider_chunks: Vec<DictRiderChunk>,
    distinct_chunks: Vec<(usize, DictDistinctPartitionChunks)>,
    rider_kinds: &[RiderKind],
    num_distincts: usize,
    mode: AggregateOutputMode,
    top_k: Option<DistinctTopKSpec>,
    arena: &ByteArena,
    dicts: &DictRegistry,
    hasher: &LocalByteHasher,
    memory_pool: &Arc<dyn MemoryPool>,
    ingest_res: Option<&IngestReservationPool>,
    max_dedup_threads: usize,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(Vec<DictMergedGroup>, Vec<TrackedReservation>)> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_rows: usize = rider_chunks.iter().map(DictRiderChunk::len).sum();
    let total_pairs: usize = distinct_chunks.iter().map(|(_, c)| c.total_pairs()).sum();
    let mut tracked = TrackedReservation::new("FusedDistinct::merge_dict_partition", memory_pool);
    if total_rows == 0 && total_pairs == 0 {
        return Ok((Vec::new(), vec![tracked]));
    }
    let collect_values = mode.is_partial();
    let effective_top_k = if collect_values { None } else { top_k };
    if effective_top_k.is_some_and(|tk| tk.limit == 0) {
        let freed: usize = rider_chunks
            .iter()
            .map(DictRiderChunk::allocated_bytes)
            .sum::<usize>()
            .saturating_add(
                distinct_chunks
                    .iter()
                    .map(|(_, c)| c.allocated_bytes())
                    .sum(),
            );
        drop(rider_chunks);
        drop(distinct_chunks);
        if let Some(ingest) = ingest_res {
            ingest.release(freed);
        }
        return Ok((Vec::new(), vec![tracked]));
    }

    let init_cap = total_rows.max(total_pairs.min(16_384)).clamp(16, 16_384);
    let est = DictMergeTable::estimate_capacity_bytes(
        init_cap,
        rider_kinds.len(),
        num_distincts,
        collect_values,
    );
    tracked.sync_exact(est)?;
    let mut table =
        DictMergeTable::with_capacity(init_cap, rider_kinds.len(), num_distincts, collect_values);
    tracked.sync_exact(table.allocated_bytes())?;

    for chunk in rider_chunks {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let freed = chunk.allocated_bytes();
        table.merge_rider_chunk(&chunk, rider_kinds, dicts, &mut tracked, cancel)?;
        drop(chunk);
        if let Some(ingest) = ingest_res {
            ingest.release(freed);
        }
    }

    let dedup_ctx = DedupContext {
        arena,
        hasher,
        memory_pool,
        ingest_res,
        max_dedup_threads,
        cancel,
        #[cfg(test)]
        workers_probe: None,
    };

    for (d_idx, chunks) in distinct_chunks {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        match chunks {
            DictDistinctPartitionChunks::I32(c) => {
                fold_dict_partition_into_table(
                    c,
                    d_idx,
                    &mut table,
                    rider_kinds,
                    collect_values,
                    dicts,
                    &dedup_ctx,
                    &mut tracked,
                )?;
            }
            DictDistinctPartitionChunks::I64(c) => {
                fold_dict_partition_into_table(
                    c,
                    d_idx,
                    &mut table,
                    rider_kinds,
                    collect_values,
                    dicts,
                    &dedup_ctx,
                    &mut tracked,
                )?;
            }
            DictDistinctPartitionChunks::U64(c) => {
                fold_dict_partition_into_table(
                    c,
                    d_idx,
                    &mut table,
                    rider_kinds,
                    collect_values,
                    dicts,
                    &dedup_ctx,
                    &mut tracked,
                )?;
            }
            DictDistinctPartitionChunks::Bytes(c) => {
                fold_dict_partition_into_table(
                    c,
                    d_idx,
                    &mut table,
                    rider_kinds,
                    collect_values,
                    dicts,
                    &dedup_ctx,
                    &mut tracked,
                )?;
            }
        }
    }

    let out = table.try_drain_groups(&mut tracked, cancel)?;
    let final_groups = if let Some(tk) = effective_top_k {
        let out_bytes = dict_merged_groups_bytes(&out);
        tracked.try_grow_to(
            out_bytes.saturating_add(DictBoundedTopKHeap::initial_container_bytes(tk)),
        )?;
        let mut heap = DictBoundedTopKHeap::new(tk, dicts);
        heap.try_offer_all(out, &mut tracked, out_bytes, cancel)?;
        heap.try_into_sorted_groups(cancel)?
    } else {
        out
    };
    tracked.sync_exact(dict_merged_groups_bytes(&final_groups))?;
    Ok((final_groups, vec![tracked]))
}

/// Deduplicated result payload for one heavy dictionary-grouped sub-bucket.
enum HeavyDictSubBucketPayload {
    /// Batched unique counts (`Single`/`Final`).
    Counts(DictLocalGroupCounts),
    /// Batched per-group deduplicated scalar lists (`Partial`).
    Values(DictLocalGroupValues),
}

/// Completed sub-bucket work result for a heavy dictionary-grouped partition.
struct HeavyDictSubBucketResult {
    /// Distinct column index.
    distinct_idx: usize,
    /// Deduplicated payload.
    payload: HeavyDictSubBucketPayload,
    /// Live reservation covering `payload`.
    reservation: TrackedReservation,
}

/// Heavy dictionary-grouped partition sub-bucket work item.
struct HeavyDictSubBucketWork {
    /// Index into `heavy_states`.
    heavy_idx: usize,
    /// Distinct column index.
    distinct_idx: usize,
    /// Disjoint `pair_hash` sub-bucket shards.
    bucket: DictSubBucket,
}

/// Shared synchronization state for one heavy dictionary-grouped partition.
struct HeavyDictPartitionState {
    /// Remaining sub-buckets not yet completed.
    remaining: AtomicUsize,
    /// Ordinary rider chunks moved into the final worker that finishes the last sub-bucket.
    riders: Mutex<Option<Vec<DictRiderChunk>>>,
    /// Completed sub-bucket results accumulated before final fold.
    results: Mutex<Vec<HeavyDictSubBucketResult>>,
}

/// Work item on the shared parallel dictionary-grouped merge queue.
enum DictGroupedMergeWorkItem {
    /// Normal partition merged end-to-end by one worker.
    Normal(
        Vec<DictRiderChunk>,
        Vec<(usize, DictDistinctPartitionChunks)>,
    ),
    /// One disjoint `pair_hash` sub-bucket from a heavy partition.
    HeavySubBucket(HeavyDictSubBucketWork),
}

/// Deduplicates one heavy [`DictSubBucket`] shard list for `V`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
fn dedup_heavy_dict_sub_bucket<V: DistinctValue>(
    shards: Vec<DictScatteredSubBucketShard<V>>,
    mode: AggregateOutputMode,
    arena: &ByteArena,
    dicts: &DictRegistry,
    hasher: &LocalByteHasher,
    memory_pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(HeavyDictSubBucketPayload, TrackedReservation)> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_pairs: usize = shards.iter().map(|s| s.pairs.len()).sum();
    let mut tracked = TrackedReservation::new("FusedDistinct::heavy_dict_sub_bucket", memory_pool);
    if total_pairs == 0 {
        for shard in shards {
            let freed = shard
                .pairs
                .capacity()
                .saturating_mul(size_of::<DictDistinctPair<V>>());
            drop(shard.pairs);
            release_scatter_shard_bytes(&shard.sb_res, freed)?;
        }
        let payload = if mode.is_partial() {
            HeavyDictSubBucketPayload::Values(DictLocalGroupValues::new())
        } else {
            HeavyDictSubBucketPayload::Counts(DictLocalGroupCounts::new())
        };
        return Ok((payload, tracked));
    }

    let init_cap = total_pairs.min(16_384);
    tracked.sync_exact(DictDedupScratch::<V>::estimate_capacity_bytes(init_cap))?;
    let mut dedup = DictDedupScratch::with_capacity(init_cap);
    tracked.sync(dedup.allocated_bytes())?;

    if mode.is_partial() {
        let mut local_values = DictLocalGroupValues::new();
        for shard in shards {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let freed = shard
                .pairs
                .capacity()
                .saturating_mul(size_of::<DictDistinctPair<V>>());
            dedup.dedup_bucket_append_with(
                &shard.pairs,
                arena,
                dicts,
                &mut tracked,
                0,
                local_values.allocated_bytes(),
                cancel,
                |k, v, tr, base_plus_dedup| {
                    let extra = v.scalar_extra_heap_bytes(arena);
                    local_values.try_add_value(
                        k,
                        extra,
                        || v.to_scalar(arena),
                        dicts,
                        hasher,
                        tr,
                        base_plus_dedup,
                    )?;
                    Ok(local_values.allocated_bytes())
                },
            )?;
            drop(shard.pairs);
            release_scatter_shard_bytes(&shard.sb_res, freed)?;
        }
        drop(dedup);
        local_values.release_cache();
        tracked.sync_exact(local_values.allocated_bytes())?;
        Ok((HeavyDictSubBucketPayload::Values(local_values), tracked))
    } else {
        let mut local_counts = DictLocalGroupCounts::new();
        for shard in shards {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let freed = shard
                .pairs
                .capacity()
                .saturating_mul(size_of::<DictDistinctPair<V>>());
            dedup.dedup_bucket_append_with(
                &shard.pairs,
                arena,
                dicts,
                &mut tracked,
                0,
                local_counts.allocated_bytes(),
                cancel,
                |k, _v, tr, base_plus_dedup| {
                    local_counts.try_add_one(k, dicts, hasher, tr, base_plus_dedup)?;
                    Ok(local_counts.allocated_bytes())
                },
            )?;
            drop(shard.pairs);
            release_scatter_shard_bytes(&shard.sb_res, freed)?;
        }
        drop(dedup);
        local_counts.release_cache();
        tracked.sync_exact(local_counts.allocated_bytes())?;
        Ok((HeavyDictSubBucketPayload::Counts(local_counts), tracked))
    }
}

/// Folds a heavy dictionary-grouped partition's rider chunks and completed
/// sub-bucket results into [`DictMergedGroup`] rows.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
#[expect(
    clippy::too_many_arguments,
    reason = "internal heavy partition fold helper passing riders, sub-bucket results, metadata, dicts, pool, ingest pool, and cancel token"
)]
fn fold_heavy_dict_partition(
    rider_chunks: Vec<DictRiderChunk>,
    sub_results: Vec<HeavyDictSubBucketResult>,
    rider_kinds: &[RiderKind],
    num_distincts: usize,
    mode: AggregateOutputMode,
    top_k: Option<DistinctTopKSpec>,
    dicts: &DictRegistry,
    memory_pool: &Arc<dyn MemoryPool>,
    ingest_res: Option<&IngestReservationPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(Vec<DictMergedGroup>, Vec<TrackedReservation>)> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let collect_values = mode.is_partial();
    let effective_top_k = if collect_values { None } else { top_k };
    let mut tracked =
        TrackedReservation::new("FusedDistinct::fold_heavy_dict_partition", memory_pool);
    if effective_top_k.is_some_and(|tk| tk.limit == 0) {
        let freed: usize = rider_chunks
            .iter()
            .map(DictRiderChunk::allocated_bytes)
            .sum();
        drop(rider_chunks);
        if let Some(ingest) = ingest_res {
            ingest.release(freed);
        }
        drop(sub_results);
        return Ok((Vec::new(), vec![tracked]));
    }

    let total_rider_rows: usize = rider_chunks.iter().map(DictRiderChunk::len).sum();
    let init_cap = total_rider_rows.clamp(16, 16_384);
    let est = DictMergeTable::estimate_capacity_bytes(
        init_cap,
        rider_kinds.len(),
        num_distincts,
        collect_values,
    );
    tracked.sync_exact(est)?;
    let mut table =
        DictMergeTable::with_capacity(init_cap, rider_kinds.len(), num_distincts, collect_values);
    tracked.sync_exact(table.allocated_bytes())?;

    for chunk in rider_chunks {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let freed = chunk.allocated_bytes();
        table.merge_rider_chunk(&chunk, rider_kinds, dicts, &mut tracked, cancel)?;
        drop(chunk);
        if let Some(ingest) = ingest_res {
            ingest.release(freed);
        }
    }

    #[cfg(test)]
    let lookups_before = table.group_table_lookups();

    for sub in sub_results {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let HeavyDictSubBucketResult {
            distinct_idx,
            payload,
            mut reservation,
        } = sub;
        match payload {
            HeavyDictSubBucketPayload::Counts(local_counts) => {
                local_counts.emit_into(cancel, |gk, gh, delta| {
                    let slot =
                        table.try_probe_or_insert(gk, gh, rider_kinds, dicts, &mut tracked, 0)?;
                    table.add_distinct_count(slot, distinct_idx, delta);
                    #[cfg(test)]
                    DICT_EMITTED_GROUP_BATCHES.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                })?;
                reservation.sync_exact(0)?;
            }
            HeavyDictSubBucketPayload::Values(local_values) => {
                local_values.emit_into(cancel, |gk, gh, scalars| {
                    let slot =
                        table.try_probe_or_insert(gk, gh, rider_kinds, dicts, &mut tracked, 0)?;
                    #[cfg(test)]
                    DICT_EMITTED_GROUP_BATCHES.fetch_add(1, Ordering::Relaxed);
                    for scalar in scalars {
                        let payload_bytes = scalar.extra_heap_bytes();
                        if payload_bytes > 0 {
                            reservation.shrink_up_to(payload_bytes);
                        }
                        table.try_add_distinct_value(
                            slot,
                            distinct_idx,
                            scalar,
                            &mut tracked,
                            0,
                        )?;
                    }
                    Ok(())
                })?;
                reservation.sync_exact(0)?;
            }
        }
    }
    #[cfg(test)]
    {
        let fold_lookups = table.group_table_lookups().saturating_sub(lookups_before);
        DICT_MERGE_TABLE_FOLD_LOOKUPS.fetch_add(fold_lookups, Ordering::Relaxed);
    }

    let out = table.try_drain_groups(&mut tracked, cancel)?;
    let final_groups = if let Some(tk) = effective_top_k {
        let out_bytes = dict_merged_groups_bytes(&out);
        tracked.try_grow_to(
            out_bytes.saturating_add(DictBoundedTopKHeap::initial_container_bytes(tk)),
        )?;
        let mut heap = DictBoundedTopKHeap::new(tk, dicts);
        heap.try_offer_all(out, &mut tracked, out_bytes, cancel)?;
        heap.try_into_sorted_groups(cancel)?
    } else {
        out
    };
    tracked.sync_exact(dict_merged_groups_bytes(&final_groups))?;
    Ok((final_groups, vec![tracked]))
}

/// Executes synchronous single-worker 32-partition merge for [`DictCodeRef`]
/// group keys.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on merge failure.
#[expect(
    clippy::too_many_arguments,
    reason = "internal single-worker dict grouped merge helper passing groups, streams, metadata, arena, dicts, hasher, pool, and ingest pool"
)]
fn run_single_dict_grouped_merge(
    groups: DictWorkerGroupTable,
    streams: Vec<TypedDictDistinctStream>,
    rider_kinds: &[RiderKind],
    num_distincts: usize,
    mode: AggregateOutputMode,
    effective_top_k: Option<DistinctTopKSpec>,
    arena: &ByteArena,
    dicts: &DictRegistry,
    hasher: &LocalByteHasher,
    memory_pool: &Arc<dyn MemoryPool>,
    ingest_pool: &IngestReservationPool,
) -> DataFusionResult<(Vec<DictMergedGroup>, Vec<TrackedReservation>)> {
    let mut part_riders: [Vec<DictRiderChunk>; NUM_PARTITIONS] =
        std::array::from_fn(|_| Vec::new());
    for (p, rc) in groups
        .into_partitioned_rider_chunks(memory_pool, ingest_pool)?
        .into_iter()
        .enumerate()
    {
        if !rc.is_empty() {
            part_riders[p].push(rc);
        }
    }

    let mut part_distincts: [Vec<(usize, DictDistinctPartitionChunks)>; NUM_PARTITIONS] =
        std::array::from_fn(|_| Vec::new());
    for (d_idx, stream) in streams.into_iter().enumerate() {
        for (p, chunks) in stream.finish().into_iter().enumerate() {
            if chunks.total_pairs() > 0 {
                part_distincts[p].push((d_idx, chunks));
            }
        }
    }

    if let Some(tk) = effective_top_k {
        let mut topk_res = TrackedReservation::new("FusedDistinct::dict_top_k", memory_pool);
        topk_res.try_grow_to(DictBoundedTopKHeap::initial_container_bytes(tk))?;
        let mut topk_heap = DictBoundedTopKHeap::new(tk, dicts);
        for (rc, dc) in part_riders.into_iter().zip(part_distincts) {
            let (merged, part_res) = merge_dict_partition(
                rc,
                dc,
                rider_kinds,
                num_distincts,
                mode,
                Some(tk),
                arena,
                dicts,
                hasher,
                memory_pool,
                Some(ingest_pool),
                1,
                None,
            )?;
            let heap_base = topk_heap.allocated_bytes();
            topk_heap.try_offer_all(merged, &mut topk_res, heap_base, None)?;
            drop(part_res);
            topk_res.sync(topk_heap.allocated_bytes())?;
        }
        let winners = topk_heap.try_into_final_groups(None)?;
        topk_res.sync_exact(dict_merged_groups_bytes(&winners))?;
        return Ok((winners, vec![topk_res]));
    }

    let mut all_groups = Vec::new();
    let mut all_res = Vec::new();
    let mut spine_res = TrackedReservation::new("FusedDistinct::dict_merge_spine", memory_pool);
    let mut spine_bytes = 0usize;
    for (rc, dc) in part_riders.into_iter().zip(part_distincts) {
        let (merged, part_res) = merge_dict_partition(
            rc,
            dc,
            rider_kinds,
            num_distincts,
            mode,
            None,
            arena,
            dicts,
            hasher,
            memory_pool,
            Some(ingest_pool),
            1,
            None,
        )?;
        if !merged.is_empty() {
            let growth = vec_growth_bytes_for(&all_groups, merged.len());
            if growth > 0 {
                spine_res.try_grow_to(spine_bytes.saturating_add(growth))?;
            }
            let cap_before = all_groups.capacity();
            all_groups.extend(merged);
            let cap_delta = all_groups.capacity().saturating_sub(cap_before);
            spine_bytes =
                spine_bytes.saturating_add(cap_delta.saturating_mul(size_of::<DictMergedGroup>()));
            all_res.extend(part_res);
        }
    }
    if spine_bytes > 0 {
        all_res.push(spine_res);
    }
    Ok((all_groups, all_res))
}

/// Pre-admits one [`DictScatteredSubBucketShard`] push against `assembly_res`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
fn admit_and_push_dict_shard<V: DistinctValue>(
    shards: &mut Vec<DictScatteredSubBucketShard<V>>,
    shard: DictScatteredSubBucketShard<V>,
    base_bytes: usize,
    shard_vec_bytes: &mut usize,
    assembly_res: &mut TrackedReservation,
) -> DataFusionResult<()> {
    let growth = vec_growth_bytes_for(shards, 1);
    if growth > 0 {
        assembly_res
            .try_grow_to(base_bytes.saturating_add(shard_vec_bytes.saturating_add(growth)))?;
    }
    let cap_before = shards.capacity();
    shards.push(shard);
    let cap_delta = shards.capacity().saturating_sub(cap_before);
    *shard_vec_bytes = shard_vec_bytes
        .saturating_add(cap_delta.saturating_mul(size_of::<DictScatteredSubBucketShard<V>>()));
    Ok(())
}

/// Executes parallel 32-partition grouped radix merge for [`DictCodeRef`]
/// group keys with LPT scheduling and skew-aware parallel `pair_hash`
/// sub-bucket work-stealing for heavy partitions.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or merge failure.
#[expect(
    clippy::too_many_arguments,
    reason = "internal parallel dict grouped merge helper passing partitioned inputs, metadata, Top-K, arena, dicts, pool, ingest pool, cpu budget, and cancel token"
)]
async fn run_parallel_dict_grouped_merge(
    part_riders: [Vec<DictRiderChunk>; NUM_PARTITIONS],
    part_distincts: [Vec<Option<DictDistinctPartitionChunks>>; NUM_PARTITIONS],
    rider_kinds: Arc<Vec<RiderKind>>,
    num_distincts: usize,
    mode: AggregateOutputMode,
    effective_top_k: Option<DistinctTopKSpec>,
    arena: Arc<ByteArena>,
    dicts: Arc<DictRegistry>,
    memory_pool: Arc<dyn MemoryPool>,
    ingest_pool: Arc<IngestReservationPool>,
    cpu_budget: usize,
    cancel: Option<&CancellationToken>,
    #[cfg(test)] heavy_threshold: usize,
    #[cfg(test)] skew_diag: Option<Arc<SkewMergeDiagnostics>>,
) -> DataFusionResult<(Vec<DictMergedGroup>, Vec<TrackedReservation>)> {
    type DictGroupedPartitionWork = (
        Vec<DictRiderChunk>,
        Vec<(usize, DictDistinctPartitionChunks)>,
    );

    #[cfg(not(test))]
    let heavy_threshold = HEAVY_PART_THRESHOLD;

    let mut sized_parts: Vec<(usize, usize, DictGroupedPartitionWork)> = part_riders
        .into_iter()
        .zip(part_distincts)
        .filter_map(|(rcs, dcs)| {
            let distinct_vec: Vec<(usize, DictDistinctPartitionChunks)> = dcs
                .into_iter()
                .enumerate()
                .filter_map(|(d_idx, opt)| opt.map(|c| (d_idx, c)))
                .collect();
            if rcs.is_empty() && distinct_vec.is_empty() {
                None
            } else {
                let part_pairs: usize = distinct_vec.iter().map(|(_, c)| c.total_pairs()).sum();
                let rider_rows: usize = rcs.iter().map(DictRiderChunk::len).sum();
                Some((part_pairs, rider_rows, (rcs, distinct_vec)))
            }
        })
        .collect();

    sized_parts.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let total_pairs: usize = sized_parts.iter().map(|(p, _, _)| *p).sum();
    let mut heavy_riders: Vec<Vec<DictRiderChunk>> = Vec::new();
    let mut scatter_groups: Vec<(usize, usize)> = Vec::new();
    let mut scatter_items: Vec<(usize, DictDistinctPartitionChunks)> = Vec::new();
    let mut normal_parts: Vec<DictGroupedPartitionWork> = Vec::new();

    for (part_pairs, _, (rcs, dcs)) in sized_parts {
        if is_heavy_grouped_partition(part_pairs, total_pairs, cpu_budget, heavy_threshold) {
            let heavy_idx = heavy_riders.len();
            heavy_riders.push(rcs);
            for (d_idx, chunks) in dcs {
                if chunks.total_pairs() > 0 {
                    let group_id = scatter_groups.len();
                    scatter_groups.push((heavy_idx, d_idx));
                    for shard in chunks.split_into_shards(cpu_budget) {
                        scatter_items.push((group_id, shard));
                    }
                }
            }
        } else {
            normal_parts.push((rcs, dcs));
        }
    }

    let mut work_items: Vec<DictGroupedMergeWorkItem> = Vec::new();
    let mut heavy_states: Vec<Arc<HeavyDictPartitionState>> = Vec::new();
    let mut assembly_res =
        TrackedReservation::new("FusedDistinct::heavy_dict_scatter_assembly", &memory_pool);

    if !scatter_items.is_empty() {
        let num_scatter_workers = cpu_budget.min(scatter_items.len()).max(1);
        let pool_sc = Arc::clone(&memory_pool);
        let ingest_sc = Arc::clone(&ingest_pool);
        let scatter_outputs: Vec<Vec<(usize, DictScatteredShard64, SbReservation)>> =
            run_bounded_merge_workers(
                scatter_items,
                num_scatter_workers,
                cancel,
                "heavy dict partition scatter",
                move |slots, next_idx, cancel_c| {
                    let mut local_out = Vec::new();
                    loop {
                        if cancel_c.is_cancelled() {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= slots.len() {
                            break;
                        }
                        let item_opt = {
                            let mut guard = slots[idx].lock().map_err(|_| {
                                DataFusionError::Execution(
                                    "heavy dict scatter slot lock poisoned".to_owned(),
                                )
                            })?;
                            guard.take()
                        };
                        let Some((group_id, shard)) = item_opt else {
                            continue;
                        };
                        let mut sb_tracked = TrackedReservation::new(
                            "FusedDistinct::heavy_dict_sub_buckets",
                            &pool_sc,
                        );
                        let (scattered, sb_bytes) = shard.scatter_into_sub_buckets_64(
                            &mut sb_tracked,
                            Some(&ingest_sc),
                            Some(&cancel_c),
                        )?;
                        let sb_res = Arc::new(Mutex::new((sb_tracked, sb_bytes)));
                        local_out.push((group_id, scattered, sb_res));
                    }
                    Ok(local_out)
                },
            )
            .await?;

        let mut grouped_buckets: Vec<Option<Vec<DictSubBucket>>> =
            (0..scatter_groups.len()).map(|_| None).collect();
        let mut outer_bucket_bytes = 0usize;
        let mut shard_vec_bytes = 0usize;

        for worker_out in scatter_outputs {
            for (group_id, scattered, sb_res) in worker_out {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let buckets = match &mut grouped_buckets[group_id] {
                    Some(existing) => existing,
                    slot @ None => {
                        let outer_bytes =
                            DISTINCT_SUB_BUCKETS.saturating_mul(size_of::<DictSubBucket>());
                        assembly_res.try_grow_to(
                            outer_bucket_bytes
                                .saturating_add(shard_vec_bytes)
                                .saturating_add(outer_bytes),
                        )?;
                        outer_bucket_bytes = outer_bucket_bytes.saturating_add(outer_bytes);
                        let empty = match &scattered {
                            DictScatteredShard64::I32(_) => (0..DISTINCT_SUB_BUCKETS)
                                .map(|_| DictSubBucket::I32(Vec::new()))
                                .collect(),
                            DictScatteredShard64::I64(_) => (0..DISTINCT_SUB_BUCKETS)
                                .map(|_| DictSubBucket::I64(Vec::new()))
                                .collect(),
                            DictScatteredShard64::U64(_) => (0..DISTINCT_SUB_BUCKETS)
                                .map(|_| DictSubBucket::U64(Vec::new()))
                                .collect(),
                            DictScatteredShard64::Bytes(_) => (0..DISTINCT_SUB_BUCKETS)
                                .map(|_| DictSubBucket::Bytes(Vec::new()))
                                .collect(),
                        };
                        slot.insert(empty)
                    }
                };
                match scattered {
                    DictScatteredShard64::I32(sbs) => {
                        for (sb_idx, pairs) in sbs.into_iter().enumerate() {
                            if pairs.is_empty() {
                                let freed = pairs
                                    .capacity()
                                    .saturating_mul(size_of::<DictDistinctPair<i32>>());
                                drop(pairs);
                                release_scatter_shard_bytes(&sb_res, freed)?;
                                continue;
                            }
                            if let DictSubBucket::I32(shards) = &mut buckets[sb_idx] {
                                admit_and_push_dict_shard(
                                    shards,
                                    DictScatteredSubBucketShard {
                                        pairs,
                                        sb_res: Arc::clone(&sb_res),
                                    },
                                    outer_bucket_bytes,
                                    &mut shard_vec_bytes,
                                    &mut assembly_res,
                                )?;
                            }
                        }
                    }
                    DictScatteredShard64::I64(sbs) => {
                        for (sb_idx, pairs) in sbs.into_iter().enumerate() {
                            if pairs.is_empty() {
                                let freed = pairs
                                    .capacity()
                                    .saturating_mul(size_of::<DictDistinctPair<i64>>());
                                drop(pairs);
                                release_scatter_shard_bytes(&sb_res, freed)?;
                                continue;
                            }
                            if let DictSubBucket::I64(shards) = &mut buckets[sb_idx] {
                                admit_and_push_dict_shard(
                                    shards,
                                    DictScatteredSubBucketShard {
                                        pairs,
                                        sb_res: Arc::clone(&sb_res),
                                    },
                                    outer_bucket_bytes,
                                    &mut shard_vec_bytes,
                                    &mut assembly_res,
                                )?;
                            }
                        }
                    }
                    DictScatteredShard64::U64(sbs) => {
                        for (sb_idx, pairs) in sbs.into_iter().enumerate() {
                            if pairs.is_empty() {
                                let freed = pairs
                                    .capacity()
                                    .saturating_mul(size_of::<DictDistinctPair<u64>>());
                                drop(pairs);
                                release_scatter_shard_bytes(&sb_res, freed)?;
                                continue;
                            }
                            if let DictSubBucket::U64(shards) = &mut buckets[sb_idx] {
                                admit_and_push_dict_shard(
                                    shards,
                                    DictScatteredSubBucketShard {
                                        pairs,
                                        sb_res: Arc::clone(&sb_res),
                                    },
                                    outer_bucket_bytes,
                                    &mut shard_vec_bytes,
                                    &mut assembly_res,
                                )?;
                            }
                        }
                    }
                    DictScatteredShard64::Bytes(sbs) => {
                        for (sb_idx, pairs) in sbs.into_iter().enumerate() {
                            if pairs.is_empty() {
                                let freed = pairs
                                    .capacity()
                                    .saturating_mul(size_of::<DictDistinctPair<ArenaStr>>());
                                drop(pairs);
                                release_scatter_shard_bytes(&sb_res, freed)?;
                                continue;
                            }
                            if let DictSubBucket::Bytes(shards) = &mut buckets[sb_idx] {
                                admit_and_push_dict_shard(
                                    shards,
                                    DictScatteredSubBucketShard {
                                        pairs,
                                        sb_res: Arc::clone(&sb_res),
                                    },
                                    outer_bucket_bytes,
                                    &mut shard_vec_bytes,
                                    &mut assembly_res,
                                )?;
                            }
                        }
                    }
                }
            }
        }

        let mut per_heavy_counts = vec![0usize; heavy_riders.len()];
        let mut heavy_work: Vec<HeavyDictSubBucketWork> = Vec::new();
        for (group_id, buckets_opt) in grouped_buckets.into_iter().enumerate() {
            let (heavy_idx, d_idx) = scatter_groups[group_id];
            if let Some(buckets) = buckets_opt {
                for bucket in buckets {
                    let is_empty = match &bucket {
                        DictSubBucket::I32(s) => s.is_empty(),
                        DictSubBucket::I64(s) => s.is_empty(),
                        DictSubBucket::U64(s) => s.is_empty(),
                        DictSubBucket::Bytes(s) => s.is_empty(),
                    };
                    if !is_empty {
                        per_heavy_counts[heavy_idx] += 1;
                        heavy_work.push(HeavyDictSubBucketWork {
                            heavy_idx,
                            distinct_idx: d_idx,
                            bucket,
                        });
                    }
                }
            }
        }

        for (rcs, cnt) in heavy_riders.into_iter().zip(per_heavy_counts) {
            if cnt == 0 {
                normal_parts.push((rcs, Vec::new()));
                heavy_states.push(Arc::new(HeavyDictPartitionState {
                    remaining: AtomicUsize::new(0),
                    riders: Mutex::new(None),
                    results: Mutex::new(Vec::new()),
                }));
            } else {
                #[cfg(test)]
                if let Some(diag) = &skew_diag {
                    diag.heavy_partitions.fetch_add(1, Ordering::Relaxed);
                }
                heavy_states.push(Arc::new(HeavyDictPartitionState {
                    remaining: AtomicUsize::new(cnt),
                    riders: Mutex::new(Some(rcs)),
                    results: Mutex::new(Vec::with_capacity(cnt)),
                }));
            }
        }

        #[cfg(test)]
        if let Some(diag) = &skew_diag {
            diag.heavy_sub_buckets_processed
                .fetch_add(heavy_work.len(), Ordering::Relaxed);
        }

        for hw in heavy_work {
            work_items.push(DictGroupedMergeWorkItem::HeavySubBucket(hw));
        }
    }

    for (rc, dc) in normal_parts {
        work_items.push(DictGroupedMergeWorkItem::Normal(rc, dc));
    }

    if work_items.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let num_merge_workers = cpu_budget.min(work_items.len()).max(1);
    let inner_dedup_threads = (cpu_budget / num_merge_workers).max(1);

    let arena_c = Arc::clone(&arena);
    let dicts_c = Arc::clone(&dicts);
    let pool_c = Arc::clone(&memory_pool);
    let ingest_c = Arc::clone(&ingest_pool);
    let rider_kinds_c = Arc::clone(&rider_kinds);
    let heavy_states_c = Arc::new(heavy_states);
    #[cfg(test)]
    let skew_diag_c = skew_diag.clone();

    let worker_outputs: Vec<(Vec<DictMergedGroup>, Vec<TrackedReservation>)> =
        run_bounded_merge_workers(
            work_items,
            num_merge_workers,
            cancel,
            "dict grouped distinct merge",
            move |slots, next_idx, cancel_c| {
                let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                let mut local_groups: Vec<DictMergedGroup> = Vec::new();
                let mut local_res: Vec<TrackedReservation> = Vec::new();
                let mut local_spine_res =
                    TrackedReservation::new("FusedDistinct::dict_worker_spine", &pool_c);
                let mut local_spine_bytes = 0usize;
                let mut topk_res = effective_top_k
                    .map(|_| TrackedReservation::new("FusedDistinct::dict_worker_top_k", &pool_c));
                if let (Some(tk), Some(res)) = (effective_top_k, topk_res.as_mut()) {
                    res.try_grow_to(DictBoundedTopKHeap::initial_container_bytes(tk))?;
                }
                let mut topk_heap =
                    effective_top_k.map(|tk| DictBoundedTopKHeap::new(tk, &dicts_c));
                #[cfg(test)]
                let mut touched_heavy = false;

                loop {
                    if cancel_c.is_cancelled() {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= slots.len() {
                        break;
                    }
                    let item_opt = {
                        let mut guard = slots[idx].lock().map_err(|_| {
                            DataFusionError::Execution(
                                "dict grouped merge slot lock poisoned".to_owned(),
                            )
                        })?;
                        guard.take()
                    };
                    let Some(item) = item_opt else {
                        continue;
                    };

                    let completed: Option<(Vec<DictMergedGroup>, Vec<TrackedReservation>)> =
                        match item {
                            DictGroupedMergeWorkItem::Normal(rc, dc) => Some(merge_dict_partition(
                                rc,
                                dc,
                                &rider_kinds_c,
                                num_distincts,
                                mode,
                                effective_top_k,
                                &arena_c,
                                &dicts_c,
                                &hasher,
                                &pool_c,
                                Some(&ingest_c),
                                inner_dedup_threads,
                                Some(&cancel_c),
                            )?),
                            DictGroupedMergeWorkItem::HeavySubBucket(hw) => {
                                #[cfg(test)]
                                if !touched_heavy {
                                    touched_heavy = true;
                                    if let Some(diag) = &skew_diag_c {
                                        diag.workers_that_processed_heavy
                                            .fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                                let (payload, reservation) = match hw.bucket {
                                    DictSubBucket::I32(shards) => dedup_heavy_dict_sub_bucket(
                                        shards,
                                        mode,
                                        &arena_c,
                                        &dicts_c,
                                        &hasher,
                                        &pool_c,
                                        Some(&cancel_c),
                                    )?,
                                    DictSubBucket::I64(shards) => dedup_heavy_dict_sub_bucket(
                                        shards,
                                        mode,
                                        &arena_c,
                                        &dicts_c,
                                        &hasher,
                                        &pool_c,
                                        Some(&cancel_c),
                                    )?,
                                    DictSubBucket::U64(shards) => dedup_heavy_dict_sub_bucket(
                                        shards,
                                        mode,
                                        &arena_c,
                                        &dicts_c,
                                        &hasher,
                                        &pool_c,
                                        Some(&cancel_c),
                                    )?,
                                    DictSubBucket::Bytes(shards) => dedup_heavy_dict_sub_bucket(
                                        shards,
                                        mode,
                                        &arena_c,
                                        &dicts_c,
                                        &hasher,
                                        &pool_c,
                                        Some(&cancel_c),
                                    )?,
                                };
                                let state = &heavy_states_c[hw.heavy_idx];
                                {
                                    let mut guard = state.results.lock().map_err(|_| {
                                        DataFusionError::Execution(
                                            "heavy dict partition results lock poisoned".to_owned(),
                                        )
                                    })?;
                                    guard.push(HeavyDictSubBucketResult {
                                        distinct_idx: hw.distinct_idx,
                                        payload,
                                        reservation,
                                    });
                                }
                                if state.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                                    let riders = state
                                        .riders
                                        .lock()
                                        .map_err(|_| {
                                            DataFusionError::Execution(
                                                "heavy dict partition riders lock poisoned"
                                                    .to_owned(),
                                            )
                                        })?
                                        .take()
                                        .unwrap_or_default();
                                    let sub_results = std::mem::take(
                                        &mut *state.results.lock().map_err(|_| {
                                            DataFusionError::Execution(
                                                "heavy dict partition results lock poisoned"
                                                    .to_owned(),
                                            )
                                        })?,
                                    );
                                    Some(fold_heavy_dict_partition(
                                        riders,
                                        sub_results,
                                        &rider_kinds_c,
                                        num_distincts,
                                        mode,
                                        effective_top_k,
                                        &dicts_c,
                                        &pool_c,
                                        Some(&ingest_c),
                                        Some(&cancel_c),
                                    )?)
                                } else {
                                    None
                                }
                            }
                        };

                    if let Some((merged_groups, part_res)) = completed {
                        if let (Some(heap), Some(res)) = (topk_heap.as_mut(), topk_res.as_mut()) {
                            let heap_base = heap.allocated_bytes();
                            heap.try_offer_all(merged_groups, res, heap_base, Some(&cancel_c))?;
                            drop(part_res);
                            res.sync(heap.allocated_bytes())?;
                        } else if !merged_groups.is_empty() {
                            let growth = vec_growth_bytes_for(&local_groups, merged_groups.len());
                            if growth > 0 {
                                local_spine_res
                                    .try_grow_to(local_spine_bytes.saturating_add(growth))?;
                            }
                            let cap_before = local_groups.capacity();
                            local_groups.extend(merged_groups);
                            let cap_delta = local_groups.capacity().saturating_sub(cap_before);
                            local_spine_bytes = local_spine_bytes.saturating_add(
                                cap_delta.saturating_mul(size_of::<DictMergedGroup>()),
                            );
                            local_res.extend(part_res);
                        }
                    }
                }

                if let (Some(heap), Some(mut res)) = (topk_heap, topk_res) {
                    let winners = heap.try_into_sorted_groups(Some(&cancel_c))?;
                    res.sync_exact(dict_merged_groups_bytes(&winners))?;
                    Ok((winners, vec![res]))
                } else {
                    if local_spine_bytes > 0 {
                        local_res.push(local_spine_res);
                    }
                    Ok((local_groups, local_res))
                }
            },
        )
        .await?;

    assembly_res.sync_exact(0)?;

    if let Some(tk) = effective_top_k {
        let mut final_res =
            TrackedReservation::new("FusedDistinct::dict_final_top_k", &memory_pool);
        final_res.try_grow_to(DictBoundedTopKHeap::initial_container_bytes(tk))?;
        let mut final_heap = DictBoundedTopKHeap::new(tk, &dicts);
        for (lg, w_res) in worker_outputs {
            let heap_base = final_heap.allocated_bytes();
            final_heap.try_offer_all(lg, &mut final_res, heap_base, cancel)?;
            drop(w_res);
            final_res.sync(final_heap.allocated_bytes())?;
        }
        let winners = final_heap.try_into_final_groups(cancel)?;
        final_res.sync_exact(dict_merged_groups_bytes(&winners))?;
        return Ok((winners, vec![final_res]));
    }

    let total_groups: usize = worker_outputs.iter().map(|(lg, _)| lg.len()).sum();
    let mut combined_spine_res =
        TrackedReservation::new("FusedDistinct::dict_combined_spine", &memory_pool);
    combined_spine_res.try_grow_to(total_groups.saturating_mul(size_of::<DictMergedGroup>()))?;
    let mut all_groups = Vec::with_capacity(total_groups);
    let mut group_reservations = Vec::new();
    for (lg, mut res) in worker_outputs {
        let dropped_spine = lg.capacity().saturating_mul(size_of::<DictMergedGroup>());
        all_groups.extend(lg);
        release_bytes_from_reservations(&mut res, dropped_spine)?;
        group_reservations.extend(res);
    }
    combined_spine_res.sync_exact(
        all_groups
            .capacity()
            .saturating_mul(size_of::<DictMergedGroup>()),
    )?;
    if combined_spine_res.reserved_bytes() > 0 {
        group_reservations.push(combined_spine_res);
    }
    Ok((all_groups, group_reservations))
}

/// Running pre-admission budget tracking exact capacity increases BEFORE
/// heap allocations (block rolls, dict tables, arena growth, group tables)
/// while retaining already-charged headroom across tiles.
struct IngestBudget<'a> {
    /// Underlying query-owned ingest reservation.
    reservation: &'a mut TrackedReservation,
    /// Running accounted heap bytes already committed or pre-admitted.
    accounted: usize,
}

impl<'a> IngestBudget<'a> {
    /// Creates an [`IngestBudget`] anchored at `current_allocated_bytes`.
    #[inline]
    fn new(reservation: &'a mut TrackedReservation, current_allocated_bytes: usize) -> Self {
        Self {
            reservation,
            accounted: current_allocated_bytes,
        }
    }

    /// Pre-admits `delta` additional heap bytes BEFORE the allocation occurs.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
    /// cannot admit `self.accounted + delta`.
    #[inline]
    fn pre_admit(&mut self, delta: usize) -> DataFusionResult<()> {
        if delta == 0 {
            return Ok(());
        }
        let needed = self.accounted.saturating_add(delta);
        self.reservation.try_grow_to(needed)?;
        self.accounted = needed;
        Ok(())
    }

    /// Releases `bytes` of transient replacement overlap (e.g. the old
    /// [`FlatTagTable`] backing buffer dropped after a resize) from
    /// `self.accounted` while retaining the already-reserved headroom on
    /// `self.reservation` (avoiding per-tile shrink/regrow thrash).
    #[inline]
    fn release_transient(&mut self, bytes: usize) {
        self.accounted = self.accounted.saturating_sub(bytes);
    }
}

/// Pre-admits any arena buffer growth required by `slice` and appends `slice`
/// into `arena`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot admit the buffer growth, if the full arena extent overflows `u64::MAX`,
/// or if a single slice length exceeds `u32::MAX`.
#[inline]
fn try_intern_bytes(
    arena: &mut ByteArena,
    slice: &[u8],
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<ArenaStr> {
    let growth = arena.growth_bytes_for(slice.len());
    budget.pre_admit(growth)?;
    arena.push_bytes(slice, hasher)
}

/// Pre-admits any arena buffer growth required by `slice` and appends `slice`
/// into `arena` using a precomputed 64-bit `hash` (for example from
/// [`RetainedFlatDict::entry_hashes`]).
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot admit the buffer growth, if the full arena extent overflows `u64::MAX`,
/// or if a single slice length exceeds `u32::MAX`.
#[inline]
fn try_intern_bytes_with_hash(
    arena: &mut ByteArena,
    slice: &[u8],
    hash: u64,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<ArenaStr> {
    let growth = arena.growth_bytes_for(slice.len());
    budget.pre_admit(growth)?;
    arena.push_bytes_with_hash(slice, hash)
}

/// Bounded worker-local content-addressed string interner for non-dictionary
/// `ArrowFallback` string/binary columns.
///
/// Probes resident [`ArenaStr`] handles by content hash and byte equality
/// BEFORE copying bytes into [`ByteArena`], ensuring repeated fallback strings
/// are copied at most once per unique value while staying strictly bounded and
/// pre-admitted against `ingest_reservation`.
#[derive(Default)]
struct BoundedStringInterner {
    /// Open-addressed hash table mapping `table_hash(str_hash)` to handle slot.
    table: FlatTagTable<u32>,
    /// Resident interned [`ArenaStr`] handles (bounded to [`STRING_INTERNER_MAX_ENTRIES`]).
    handles: Vec<ArenaStr>,
    /// Local per-worker count of byte hashes computed in [`Self::try_intern`].
    hashes_computed: usize,
    /// Count of fallback string lookups satisfied without copying into [`ByteArena`].
    #[cfg(test)]
    hits: usize,
}

impl BoundedStringInterner {
    /// Probes `slice` in this interner, returning the existing [`ArenaStr`]
    /// handle without copying bytes into `arena` on hit; on miss, pre-admits
    /// arena and interner table growth through `budget` before appending once.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `budget` refuses
    /// arena or interner table growth, or if the arena extent overflows.
    #[inline]
    fn try_intern(
        &mut self,
        slice: &[u8],
        arena: &mut ByteArena,
        hasher: &LocalByteHasher,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<ArenaStr> {
        let h = hasher.hash_bytes(slice);
        self.hashes_computed = self.hashes_computed.saturating_add(1);
        let th = table_hash(h);
        let handles_ref: &[ArenaStr] = &self.handles;
        if let Some(&slot) = self.table.find(th, |&slot| {
            let s = handles_ref[slot as usize];
            s.hash == h && s.len as usize == slice.len() && arena.as_bytes(s) == slice
        }) {
            #[cfg(test)]
            {
                self.hits = self.hits.saturating_add(1);
            }
            return Ok(self.handles[slot as usize]);
        }

        let arena_growth = arena.growth_bytes_for(slice.len());
        let will_cache = self.handles.len() < STRING_INTERNER_MAX_ENTRIES;
        let (table_peak, vec_growth, old_table_bytes) = if will_cache {
            let tp = flat_tag_table_next_growth_peak(&self.table);
            let vg = vec_growth_bytes_for(&self.handles, 1);
            let old = if tp > 0 {
                self.table.allocation_size()
            } else {
                0
            };
            (tp, vg, old)
        } else {
            (0, 0, 0)
        };
        budget.pre_admit(
            arena_growth
                .saturating_add(table_peak)
                .saturating_add(vec_growth),
        )?;
        let handle = arena.push_bytes_with_hash(slice, h)?;
        if will_cache {
            let next_idx = u32::try_from(self.handles.len())
                .expect("bounded string interner size fits in u32");
            let handles_ref: &[ArenaStr] = &self.handles;
            let (_, inserted) = self.table.get_or_insert_with(
                th,
                |&slot| {
                    let s = handles_ref[slot as usize];
                    s.hash == h && s.len as usize == slice.len() && arena.as_bytes(s) == slice
                },
                |&slot| table_hash(handles_ref[slot as usize].hash),
                || next_idx,
            );
            if inserted {
                self.handles.push(handle);
                if old_table_bytes > 0 {
                    budget.release_transient(old_table_bytes);
                }
            }
        }
        Ok(handle)
    }

    /// Estimates heap bytes retained by this interner's hash table and handle vector.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.table.allocation_size().saturating_add(
            self.handles
                .capacity()
                .saturating_mul(size_of::<ArenaStr>()),
        )
    }
}

/// Combines precomputed canonical 64-bit `(group_hash, val_hash)` into the
/// single 64-bit pair hash reused across local dedup, sub-bucket scatter,
/// and exact pair deduplication.
#[inline]
pub(crate) const fn combine_pair_hash(group_hash: u64, val_hash: u64) -> u64 {
    mix_u64(group_hash ^ val_hash.rotate_left(23).wrapping_add(0x9e37_79b9_7f4a_7c15))
}

/// One buffered `(group_key, distinct_val)` entry carrying its precomputed
/// canonical 64-bit `pair_hash` from ingestion through SWWC staging, partition
/// blocks, optional cache-local sub-bucket scatter, and exact deduplication.
///
/// Carrying `pair_hash` eliminates redundant pair-hash recomputations across
/// `scatter_into_dedup_sub_buckets` (both passes), `dedup_bucket_with`, direct
/// dedup loops, and `FlatTagTable` growth rehashes while keeping grouped
/// partition ownership strictly anchored on `group_hash`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DistinctPair<K: MergeGroupKey, V: DistinctValue> {
    /// Group key (`()` for global distinct).
    pub(crate) key: K,
    /// Distinct argument value.
    pub(crate) val: V,
    /// Precomputed canonical 64-bit hash of `(key, val)`.
    pub(crate) pair_hash: u64,
}

impl<K: MergeGroupKey, V: DistinctValue> DistinctPair<K, V> {
    /// Zero/placeholder entry used to initialize stack SWWC staging slots.
    const ZERO: Self = Self {
        key: K::ZERO,
        val: V::ZERO,
        pair_hash: 0,
    };

    /// Constructs a [`DistinctPair`] from `(key, val)` and its canonical
    /// precomputed `pair_hash`.
    #[inline]
    #[must_use]
    const fn new(key: K, val: V, pair_hash: u64) -> Self {
        Self {
            key,
            val,
            pair_hash,
        }
    }

    /// Constructs a [`DistinctPair`] by computing its canonical `pair_hash`
    /// from `(key, val)`.
    #[cfg(test)]
    #[inline]
    #[must_use]
    fn from_key_val(key: K, val: V, arena: &ByteArena, hasher: &LocalByteHasher) -> Self {
        Self {
            key,
            val,
            pair_hash: pair_hash(key, val, arena, hasher),
        }
    }
}

/// One slot inside a worker's fixed-size direct-mapped [`LocalDedupFront`].
#[derive(Clone, Copy)]
struct DirectDedupSlot<K: MergeGroupKey, V: DistinctValue> {
    /// Non-zero 64-bit mixed pair hash (`0` denotes an empty slot).
    hash: u64,
    /// Resident group key.
    key: K,
    /// Resident distinct value.
    val: V,
}

/// Fixed-size L2-resident direct-mapped worker-local deduplication cache
/// sitting ahead of SWWC scatter in [`DistinctWorkerStream`].
///
/// Lazily allocates [`LOCAL_DEDUP_DIRECT_SLOTS`] slots on the first miss
/// (strictly pre-admitted against `ingest_reservation`). Collisions overwrite
/// the slot in `O(1)`. After [`LOCAL_DEDUP_BYPASS_MISS_STREAK`] consecutive
/// misses, enters adaptive bypass mode for [`LOCAL_DEDUP_REPROBE_INTERVAL`]
/// pairs (skipping hashing and table probes completely) before re-opening a
/// [`LOCAL_DEDUP_REPROBE_WINDOW`]-pair probe window so skewed runs re-engage
/// automatically. Can only produce false negatives (never drops a distinct
/// pair), and downstream exact dedup removes any emitted duplicates.
struct LocalDedupFront<K: MergeGroupKey, V: DistinctValue> {
    /// Lazily allocated direct-mapped table (`0` or [`LOCAL_DEDUP_DIRECT_SLOTS`]).
    slots: Vec<DirectDedupSlot<K, V>>,
    /// Consecutive misses since the last hit (triggers bypass at
    /// [`LOCAL_DEDUP_BYPASS_MISS_STREAK`]).
    miss_streak: u32,
    /// Remaining pairs to skip probing while in adaptive bypass mode (`0` when active).
    bypass_remaining: u32,
    /// Number of non-adjacent duplicate pairs absorbed before SWWC scatter.
    #[cfg(test)]
    hits: usize,
    /// Number of distinct slots populated at least once.
    #[cfg(test)]
    occupied: usize,
    /// Number of direct-mapped slot overwrites on hash collision.
    #[cfg(test)]
    evictions: usize,
    /// Number of pairs that completely skipped hashing and probing because
    /// adaptive bypass mode was active.
    #[cfg(test)]
    probes_skipped: usize,
}

impl<K: MergeGroupKey, V: DistinctValue> LocalDedupFront<K, V> {
    /// Creates an empty [`LocalDedupFront`] with zero upfront heap allocation.
    #[inline]
    #[must_use]
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            miss_streak: 0,
            bypass_remaining: 0,
            #[cfg(test)]
            hits: 0,
            #[cfg(test)]
            occupied: 0,
            #[cfg(test)]
            evictions: 0,
            #[cfg(test)]
            probes_skipped: 0,
        }
    }

    /// Checks whether `(group_key, val)` is currently resident in its direct-mapped
    /// slot, lazily pre-admitting [`LOCAL_DEDUP_DIRECT_SLOTS`] plus any imminent
    /// `pending_block_bytes` against `budget` BEFORE allocating so a boundary OOM
    /// leaves both the front and downstream stream unallocated.
    ///
    /// When adaptive bypass mode is active (`bypass_remaining > 0`), skips
    /// pair hashing and table probing completely in `O(1)` and re-opens a
    /// [`LOCAL_DEDUP_REPROBE_WINDOW`]-pair probe window once the interval expires.
    ///
    /// - Returns `Ok(true)` if the pair is a duplicate absorbed by the front
    ///   (caller must skip SWWC scatter).
    /// - Returns `Ok(false)` on a bypass, miss, or collision after updating the
    ///   slot (caller must emit the pair to SWWC scatter).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if lazily allocating the
    /// direct-mapped table (plus any imminent downstream block roll) exceeds
    /// `budget`; `self` remains unchanged on refusal.
    ///
    /// # Panics
    ///
    /// Never panics because `LOCAL_DEDUP_DIRECT_SLOTS - 1` fits in `usize`.
    #[inline]
    fn try_absorb_with_reserve_hint(
        &mut self,
        pair: DistinctPair<K, V>,
        arena: &ByteArena,
        budget: Option<&mut IngestBudget<'_>>,
        pending_block_bytes: usize,
    ) -> DataFusionResult<bool> {
        if self.bypass_remaining > 0 {
            self.bypass_remaining -= 1;
            #[cfg(test)]
            {
                self.probes_skipped = self.probes_skipped.saturating_add(1);
            }
            if self.bypass_remaining == 0 {
                self.miss_streak = LOCAL_DEDUP_BYPASS_MISS_STREAK - LOCAL_DEDUP_REPROBE_WINDOW;
            }
            return Ok(false);
        }

        let group_key = pair.key;
        let val = pair.val;
        let ph = pair.pair_hash;
        let nz_hash = if ph == 0 { 1 } else { ph };
        let slot_idx = usize::try_from(nz_hash & ((LOCAL_DEDUP_DIRECT_SLOTS - 1) as u64))
            .expect("direct dedup slot index fits in usize");

        if self.slots.is_empty() {
            let front_bytes =
                LOCAL_DEDUP_DIRECT_SLOTS.saturating_mul(size_of::<DirectDedupSlot<K, V>>());
            if let Some(b) = budget {
                if pending_block_bytes > 0 {
                    // Verify imminent downstream block roll fits BEFORE allocating `self.slots`,
                    // without advancing `b.accounted` for the block until `try_push_burst`.
                    b.reservation.try_grow_to(
                        b.accounted
                            .saturating_add(front_bytes)
                            .saturating_add(pending_block_bytes),
                    )?;
                }
                b.pre_admit(front_bytes)?;
            }
            self.slots = vec![
                DirectDedupSlot {
                    hash: 0,
                    key: K::ZERO,
                    val: V::ZERO,
                };
                LOCAL_DEDUP_DIRECT_SLOTS
            ];
            self.slots[slot_idx] = DirectDedupSlot {
                hash: nz_hash,
                key: group_key,
                val,
            };
            self.miss_streak = 1;
            #[cfg(test)]
            {
                self.occupied = 1;
            }
            return Ok(false);
        }

        let slot = &mut self.slots[slot_idx];
        if slot.hash == nz_hash && slot.key.eq_key(group_key, arena) && slot.val.eq_val(val, arena)
        {
            self.miss_streak = 0;
            #[cfg(test)]
            {
                self.hits = self.hits.saturating_add(1);
            }
            return Ok(true);
        }

        #[cfg(test)]
        {
            if slot.hash == 0 {
                self.occupied = self.occupied.saturating_add(1);
            } else {
                self.evictions = self.evictions.saturating_add(1);
            }
        }
        *slot = DirectDedupSlot {
            hash: nz_hash,
            key: group_key,
            val,
        };
        self.miss_streak = self.miss_streak.saturating_add(1);
        if self.miss_streak >= LOCAL_DEDUP_BYPASS_MISS_STREAK {
            self.bypass_remaining = LOCAL_DEDUP_REPROBE_INTERVAL;
        }
        Ok(false)
    }

    /// Drops all heap buffers retained by this dedup front before merge starts.
    fn release(&mut self) {
        self.slots = Vec::new();
        self.miss_streak = 0;
        self.bypass_remaining = 0;
    }

    /// Estimates heap bytes currently retained by this dedup front.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.slots
            .capacity()
            .saturating_mul(size_of::<DirectDedupSlot<K, V>>())
    }
}

/// Stack-resident 32-way software write-combining (SWWC) staging buffer for
/// [`DistinctWorkerStream`], flushing [`DISTINCT_SWWC_BURST`]-entry bursts per
/// radix partition.
pub(crate) struct DistinctSwwcStage<K: MergeGroupKey, V: DistinctValue> {
    /// Per-partition staged [`DistinctPair<K, V>`] entries (`32 × 4`).
    buf: [[DistinctPair<K, V>; DISTINCT_SWWC_BURST]; DISTINCT_PARTITIONS],
    /// Number of staged entries in each partition (`0..DISTINCT_SWWC_BURST`).
    lens: [u8; DISTINCT_PARTITIONS],
    /// Staged 1-register consecutive-run cache committed back to
    /// `stream.last` only once `try_flush` succeeds.
    staged_last: Option<(K, V)>,
}

impl<K: MergeGroupKey, V: DistinctValue> DistinctSwwcStage<K, V> {
    /// Creates an empty stack-resident [`DistinctSwwcStage`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            buf: [[DistinctPair::ZERO; DISTINCT_SWWC_BURST]; DISTINCT_PARTITIONS],
            lens: [0; DISTINCT_PARTITIONS],
            staged_last: None,
        }
    }

    /// Creates a stack-resident [`DistinctSwwcStage`] seeded with `stream`'s
    /// current consecutive-run register so `stream.last` is not mutated until
    /// [`Self::try_flush`] succeeds.
    #[inline]
    #[must_use]
    fn from_stream(stream: &DistinctWorkerStream<K, V>) -> Self {
        Self {
            buf: [[DistinctPair::ZERO; DISTINCT_SWWC_BURST]; DISTINCT_PARTITIONS],
            lens: [0; DISTINCT_PARTITIONS],
            staged_last: stream.last,
        }
    }

    /// Deduplicates `(group_key, val)` against `stream`'s 1-register
    /// consecutive-run cache, staging surviving pairs (with their precomputed
    /// canonical `pair_hash`) into the partition's SWWC slot and flushing full
    /// bursts into `stream`.
    ///
    /// This consecutive-run filter runs exclusively on the isolated distinct
    /// stream and never affects co-occurring rider accumulators.
    ///
    /// # Panics
    ///
    /// Never panics because `DISTINCT_PARTITIONS` and `DISTINCT_SWWC_BURST`
    /// are compile-time constants fitting in `usize` and `u8`.
    #[cfg(test)]
    #[inline]
    pub(crate) fn push(
        &mut self,
        group_key: K,
        group_hash: u64,
        val: V,
        val_hash: u64,
        arena: &ByteArena,
        stream: &mut DistinctWorkerStream<K, V>,
    ) {
        #[cfg(test)]
        FIRST_SCATTER_INPUT_RECORDS.fetch_add(1, Ordering::Relaxed);
        if let Some((lk, lv)) = stream.last
            && lk.eq_key(group_key, arena)
            && lv.eq_val(val, arena)
        {
            return;
        }
        stream.last = Some((group_key, val));

        let part_hash = if stream.is_global {
            val_hash
        } else {
            group_hash
        };
        let ph = combine_pair_hash(group_hash, val_hash);
        let part_idx = usize::try_from(part_hash & ((DISTINCT_PARTITIONS - 1) as u64))
            .expect("partition index fits in usize");
        let cur = usize::from(self.lens[part_idx]);
        self.buf[part_idx][cur] = DistinctPair::new(group_key, val, ph);
        if cur + 1 == DISTINCT_SWWC_BURST {
            stream.push_burst(part_idx, &self.buf[part_idx]);
            self.lens[part_idx] = 0;
        } else {
            self.lens[part_idx] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }

    /// Deduplicates `(group_key, val)` against `stream`'s 1-register
    /// consecutive-run cache, staging surviving pairs into the partition's SWWC
    /// slot and pre-admitting any block roll through `budget` before allocation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if rolling a new
    /// 8,192-pair block exceeds the query memory pool.
    ///
    /// # Panics
    ///
    /// Never panics because `DISTINCT_PARTITIONS` and `DISTINCT_SWWC_BURST`
    /// are compile-time constants fitting in `usize` and `u8`.
    #[inline]
    fn try_push(
        &mut self,
        group: (K, u64),
        value: (V, u64),
        arena: &ByteArena,
        stream: &mut DistinctWorkerStream<K, V>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let (group_key, _) = group;
        let (val, _) = value;
        if let Some((lk, lv)) = self.staged_last
            && lk.eq_key(group_key, arena)
            && lv.eq_val(val, arena)
        {
            return Ok(());
        }
        self.try_push_skip_last(group, value, arena, stream, budget)?;
        self.staged_last = Some((group_key, val));
        Ok(())
    }

    /// Stages `(group_key, val)` into `stream`'s SWWC buffer after checking
    /// `LocalDedupFront`, skipping the 1-register consecutive-run comparison
    /// when the caller has already performed a cheaper integer-key adjacent
    /// check (e.g. `(dict_code, primitive_val)`). Callers must update
    /// [`Self::set_staged_last`] with the last pushed pair before
    /// [`Self::try_flush`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if rolling a new
    /// 8,192-pair block or lazily allocating `LocalDedupFront` exceeds the
    /// query memory pool.
    ///
    /// # Panics
    ///
    /// Never panics because `DISTINCT_PARTITIONS` and `DISTINCT_SWWC_BURST`
    /// are compile-time constants fitting in `usize` and `u8`.
    #[inline]
    fn try_push_skip_last(
        &mut self,
        group: (K, u64),
        value: (V, u64),
        arena: &ByteArena,
        stream: &mut DistinctWorkerStream<K, V>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let (group_key, group_hash) = group;
        let (val, val_hash) = value;
        let part_hash = if stream.is_global {
            val_hash
        } else {
            group_hash
        };
        let pair = DistinctPair::new(group_key, val, combine_pair_hash(group_hash, val_hash));
        let part_idx = usize::try_from(part_hash & ((DISTINCT_PARTITIONS - 1) as u64))
            .expect("partition index fits in usize");
        let cur = usize::from(self.lens[part_idx]);

        // Pre-check any imminent block roll BEFORE growing `dedup_front` so a
        // boundary OOM leaves both `dedup_front` and partition blocks unallocated.
        let active = &stream.active_parts[part_idx];
        let pending_block_bytes = if active.len().saturating_add(cur + 1) > active.capacity() {
            DISTINCT_BLOCK_CAP
                .max(cur + 1)
                .saturating_mul(size_of::<DistinctPair<K, V>>())
        } else {
            0
        };
        if stream.dedup_front.try_absorb_with_reserve_hint(
            pair,
            arena,
            Some(budget),
            pending_block_bytes,
        )? {
            return Ok(());
        }

        self.buf[part_idx][cur] = pair;
        if cur + 1 == DISTINCT_SWWC_BURST {
            stream.try_push_burst(part_idx, &self.buf[part_idx], Some(budget))?;
            self.lens[part_idx] = 0;
        } else {
            self.lens[part_idx] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
        Ok(())
    }

    /// Updates the staged 1-register consecutive-run cache prior to
    /// [`Self::try_flush`].
    #[inline]
    fn set_staged_last(&mut self, last: Option<(K, V)>) {
        if last.is_some() {
            self.staged_last = last;
        }
    }

    /// Flushes all partial-burst remainders into `stream`, pre-admitting any
    /// new block allocation through `budget` before allocating, and commits
    /// `self.staged_last` to `stream.last` only after all bursts succeed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if rolling a new
    /// 8,192-pair block exceeds the query memory pool.
    #[inline]
    fn try_flush(
        self,
        stream: &mut DistinctWorkerStream<K, V>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        for (p, &cnt) in self.lens.iter().enumerate() {
            let n = usize::from(cnt);
            if n > 0 {
                stream.try_push_burst(p, &self.buf[p][..n], Some(budget))?;
            }
        }
        stream.last = self.staged_last;
        Ok(())
    }

    /// Flushes all partial-burst remainders into `stream`.
    #[cfg(test)]
    #[inline]
    pub(crate) fn flush(self, stream: &mut DistinctWorkerStream<K, V>) {
        for (p, &cnt) in self.lens.iter().enumerate() {
            let n = usize::from(cnt);
            if n > 0 {
                let _ = stream.try_push_burst(p, &self.buf[p][..n], None);
            }
        }
    }
}

/// One worker's isolated `COUNT(DISTINCT)` stream for a single distinct
/// aggregate and concrete value type `V`, using a bounded L2-resident
/// [`LocalDedupFront`] ahead of fixed-capacity 8,192-entry radix blocks.
pub(crate) struct DistinctWorkerStream<K: MergeGroupKey, V: DistinctValue> {
    /// Whether this stream is for a global (`Empty` key) `COUNT(DISTINCT)`.
    is_global: bool,
    /// 1-register consecutive-run deduplication register.
    last: Option<(K, V)>,
    /// Bounded worker-local hash-dedup front absorbing non-adjacent duplicates
    /// before SWWC scatter.
    dedup_front: LocalDedupFront<K, V>,
    /// Completed fixed-capacity blocks per distinct partition.
    completed_parts: [Vec<Vec<DistinctPair<K, V>>>; DISTINCT_PARTITIONS],
    /// Active fixed-capacity block per distinct partition.
    active_parts: [Vec<DistinctPair<K, V>>; DISTINCT_PARTITIONS],
    /// Running total of heap bytes in `completed_parts` for `O(1)` accounting.
    completed_bytes: usize,
    /// Total pairs actually scattered into partition blocks after dedup front.
    #[cfg(test)]
    scattered_pairs: usize,
}

impl<K: MergeGroupKey, V: DistinctValue> DistinctWorkerStream<K, V> {
    /// Creates an empty isolated distinct stream.
    #[must_use]
    pub(crate) fn new(is_global: bool) -> Self {
        Self {
            is_global,
            last: None,
            dedup_front: LocalDedupFront::new(),
            completed_parts: std::array::from_fn(|_| Vec::new()),
            active_parts: std::array::from_fn(|_| Vec::new()),
            completed_bytes: 0,
            #[cfg(test)]
            scattered_pairs: 0,
        }
    }

    /// Releases the worker-local [`LocalDedupFront`] buffers before merge.
    fn release_dedup_front(&mut self) {
        self.dedup_front.release();
    }

    /// Appends a burst of `(K, V)` pairs to partition `part_idx`, pre-admitting
    /// any newly rolled fixed-capacity block through `budget` BEFORE allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if rolling a new block
    /// exceeds the query memory pool; `self` remains unchanged on refusal.
    #[inline]
    fn try_push_burst(
        &mut self,
        part_idx: usize,
        pairs: &[DistinctPair<K, V>],
        budget: Option<&mut IngestBudget<'_>>,
    ) -> DataFusionResult<()> {
        let active = &mut self.active_parts[part_idx];
        if active.len().saturating_add(pairs.len()) > active.capacity() {
            let new_cap = DISTINCT_BLOCK_CAP.max(pairs.len());
            if let Some(b) = budget {
                b.pre_admit(new_cap.saturating_mul(size_of::<DistinctPair<K, V>>()))?;
            }
            let fresh = Vec::with_capacity(new_cap);
            let prev = std::mem::replace(active, fresh);
            if !prev.is_empty() {
                self.completed_bytes = self.completed_bytes.saturating_add(
                    prev.capacity()
                        .saturating_mul(size_of::<DistinctPair<K, V>>()),
                );
                self.completed_parts[part_idx].push(prev);
            }
        }
        active.extend_from_slice(pairs);
        #[cfg(test)]
        {
            self.scattered_pairs = self.scattered_pairs.saturating_add(pairs.len());
        }
        Ok(())
    }

    /// Test-only unbudgeted burst append used by radix scatter unit tests.
    #[cfg(test)]
    #[inline]
    fn push_burst(&mut self, part_idx: usize, pairs: &[DistinctPair<K, V>]) {
        let _ = self.try_push_burst(part_idx, pairs, None);
    }

    /// Returns total heap bytes reserved across all `DISTINCT_PARTITIONS`
    /// partition block lists plus the bounded [`LocalDedupFront`].
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let active: usize = self
            .active_parts
            .iter()
            .map(|b| b.capacity().saturating_mul(size_of::<DistinctPair<K, V>>()))
            .sum();
        self.completed_bytes
            .saturating_add(active)
            .saturating_add(self.dedup_front.allocated_bytes())
    }

    /// Finalizes all partitions and returns their block lists for merge handoff.
    pub(crate) fn finish(mut self) -> [Vec<Vec<DistinctPair<K, V>>>; DISTINCT_PARTITIONS] {
        for (p, active) in self.active_parts.into_iter().enumerate() {
            if !active.is_empty() {
                self.completed_parts[p].push(active);
            }
        }
        self.completed_parts
    }
}

/// Shared immutable context for deduplicating one partition's distinct chunks.
pub(crate) struct DedupContext<'a> {
    /// Shared byte arena backing string/binary keys and distinct values.
    pub(crate) arena: &'a ByteArena,
    /// Fixed-seed byte hasher.
    pub(crate) hasher: &'a LocalByteHasher,
    /// Query-owned DataFusion memory pool.
    pub(crate) memory_pool: &'a Arc<dyn MemoryPool>,
    /// Optional ingest reservation pool drained as chunks are consumed.
    pub(crate) ingest_res: Option<&'a IngestReservationPool>,
    /// Maximum worker threads permitted for parallel 64-sub-bucket dedup.
    pub(crate) max_dedup_threads: usize,
    /// Optional query cancellation token checked across dedup granules.
    pub(crate) cancel: Option<&'a CancellationToken>,
    /// Optional per-call test counter recording parallel worker-thread fanout
    /// without process-wide global mutable state.
    #[cfg(test)]
    pub(crate) workers_probe: Option<&'a AtomicUsize>,
}

/// Partition-scoped chunks of [`DistinctPair<K, V>`] entries handed from
/// ingest to radix merge and deduplication.
pub(crate) enum DistinctPartitionChunks<K: MergeGroupKey> {
    /// 32-bit signed integer distinct pairs.
    I32(Vec<Vec<DistinctPair<K, i32>>>),
    /// 64-bit signed integer distinct pairs.
    I64(Vec<Vec<DistinctPair<K, i64>>>),
    /// 64-bit unsigned integer distinct pairs.
    U64(Vec<Vec<DistinctPair<K, u64>>>),
    /// Arena-backed byte-slice distinct pairs.
    Bytes(Vec<Vec<DistinctPair<K, ArenaStr>>>),
}

impl<K: MergeGroupKey> DistinctPartitionChunks<K> {
    /// Returns the total number of `(group_key, val)` pairs across all chunks.
    #[must_use]
    pub(crate) fn total_pairs(&self) -> usize {
        match self {
            Self::I32(chunks) => chunks.iter().map(Vec::len).sum(),
            Self::I64(chunks) => chunks.iter().map(Vec::len).sum(),
            Self::U64(chunks) => chunks.iter().map(Vec::len).sum(),
            Self::Bytes(chunks) => chunks.iter().map(Vec::len).sum(),
        }
    }

    /// Estimates total heap bytes reserved across all chunks.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::I32(chunks) => chunks
                .iter()
                .map(|c| {
                    c.capacity()
                        .saturating_mul(size_of::<DistinctPair<K, i32>>())
                })
                .sum(),
            Self::I64(chunks) => chunks
                .iter()
                .map(|c| {
                    c.capacity()
                        .saturating_mul(size_of::<DistinctPair<K, i64>>())
                })
                .sum(),
            Self::U64(chunks) => chunks
                .iter()
                .map(|c| {
                    c.capacity()
                        .saturating_mul(size_of::<DistinctPair<K, u64>>())
                })
                .sum(),
            Self::Bytes(chunks) => chunks
                .iter()
                .map(|c| {
                    c.capacity()
                        .saturating_mul(size_of::<DistinctPair<K, ArenaStr>>())
                })
                .sum(),
        }
    }

    /// Scatters all pairs in `self` into `spec.num_buckets` power-of-two radix
    /// sub-buckets by `(group_hash >> spec.shift) & (num_buckets - 1)`,
    /// releasing drained ingest chunks through `accounting` and polling
    /// `cancel` at bounded intervals.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if sub-bucket allocation
    /// exceeds `accounting.tracked`, or [`DataFusionError::Execution`] on
    /// cancellation.
    pub(crate) fn scatter_by_group_bits(
        self,
        spec: RadixSplitSpec,
        arena: &ByteArena,
        hasher: &LocalByteHasher,
        accounting: &mut ScatterAccounting<'_>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<(Vec<Self>, usize)> {
        match self {
            Self::I32(chunks) => {
                let (buckets, bytes) = scatter_typed_distinct_by_bits(
                    chunks, spec, arena, hasher, accounting, cancel,
                )?;
                Ok((
                    buckets
                        .into_iter()
                        .map(|b| Self::I32(if b.is_empty() { Vec::new() } else { vec![b] }))
                        .collect(),
                    bytes,
                ))
            }
            Self::I64(chunks) => {
                let (buckets, bytes) = scatter_typed_distinct_by_bits(
                    chunks, spec, arena, hasher, accounting, cancel,
                )?;
                Ok((
                    buckets
                        .into_iter()
                        .map(|b| Self::I64(if b.is_empty() { Vec::new() } else { vec![b] }))
                        .collect(),
                    bytes,
                ))
            }
            Self::U64(chunks) => {
                let (buckets, bytes) = scatter_typed_distinct_by_bits(
                    chunks, spec, arena, hasher, accounting, cancel,
                )?;
                Ok((
                    buckets
                        .into_iter()
                        .map(|b| Self::U64(if b.is_empty() { Vec::new() } else { vec![b] }))
                        .collect(),
                    bytes,
                ))
            }
            Self::Bytes(chunks) => {
                let (buckets, bytes) = scatter_typed_distinct_by_bits(
                    chunks, spec, arena, hasher, accounting, cancel,
                )?;
                Ok((
                    buckets
                        .into_iter()
                        .map(|b| Self::Bytes(if b.is_empty() { Vec::new() } else { vec![b] }))
                        .collect(),
                    bytes,
                ))
            }
        }
    }

    /// Appends all blocks from `other` into `self` when combining multiple
    /// workers' chunks for the same `(partition, distinct_idx)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `self` and `other` have
    /// mismatched physical distinct value kinds.
    pub(crate) fn extend_from(&mut self, other: Self) -> DataFusionResult<()> {
        match (self, other) {
            (Self::I32(dst), Self::I32(src)) => dst.extend(src),
            (Self::I64(dst), Self::I64(src)) => dst.extend(src),
            (Self::U64(dst), Self::U64(src)) => dst.extend(src),
            (Self::Bytes(dst), Self::Bytes(src)) => dst.extend(src),
            _ => {
                return Err(DataFusionError::Internal(
                    "mismatched DistinctPartitionChunks variants during worker combine".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// Deduplicates all `(group_key, val)` pairs in `self` and folds each
    /// surviving pair directly into `table`'s owner-local group states for
    /// `distinct_idx`, eliminating intermediate group tables and post-dedup
    /// group re-probing on direct and serial sub-bucket paths while retaining
    /// exact collision verification and skew-aware sub-bucketing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds `ctx.memory_pool`, or [`DataFusionError::Execution`] on
    /// cancellation.
    pub(crate) fn fold_into_merge_table(
        self,
        distinct_idx: usize,
        table: &mut MergeTable<K>,
        ctx: &PartitionMergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        self.fold_into_merge_table_with_threshold(
            distinct_idx,
            table,
            ctx,
            tracked,
            base_bytes,
            DISTINCT_PARALLEL_THRESHOLD,
            #[cfg(test)]
            None,
        )
    }

    /// Internal/test entry point allowing tests to override the inner parallel
    /// sub-bucket threshold and observe parallel worker fanout directly.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds `ctx.memory_pool`, or [`DataFusionError::Execution`] on
    /// cancellation.
    #[cfg_attr(
        test,
        expect(
            clippy::too_many_arguments,
            reason = "internal fold entry passing distinct index, merge table, context, reservation, base bytes, parallel threshold, and optional test probe"
        )
    )]
    pub(crate) fn fold_into_merge_table_with_threshold(
        self,
        distinct_idx: usize,
        table: &mut MergeTable<K>,
        ctx: &PartitionMergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        parallel_threshold: usize,
        #[cfg(test)] workers_probe: Option<&AtomicUsize>,
    ) -> DataFusionResult<()> {
        match self {
            Self::I32(chunks) => fold_partition_into_merge_table(
                chunks,
                distinct_idx,
                table,
                ctx,
                tracked,
                base_bytes,
                parallel_threshold,
                #[cfg(test)]
                workers_probe,
            ),
            Self::I64(chunks) => fold_partition_into_merge_table(
                chunks,
                distinct_idx,
                table,
                ctx,
                tracked,
                base_bytes,
                parallel_threshold,
                #[cfg(test)]
                workers_probe,
            ),
            Self::U64(chunks) => fold_partition_into_merge_table(
                chunks,
                distinct_idx,
                table,
                ctx,
                tracked,
                base_bytes,
                parallel_threshold,
                #[cfg(test)]
                workers_probe,
            ),
            Self::Bytes(chunks) => fold_partition_into_merge_table(
                chunks,
                distinct_idx,
                table,
                ctx,
                tracked,
                base_bytes,
                parallel_threshold,
                #[cfg(test)]
                workers_probe,
            ),
        }
    }

    /// Deduplicates all `(group_key, val)` pairs in `self` and invokes
    /// `on_unique_count(group_key, delta)` with batched unique counts per group
    /// for `Single`/`Final` execution.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds `ctx.memory_pool`, or [`DataFusionError::Execution`] on
    /// cancellation.
    pub(crate) fn dedup_counts(
        self,
        ctx: &DedupContext<'_>,
        on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        match self {
            Self::I32(chunks) => dedup_partition_counts(chunks, ctx, on_unique_count),
            Self::I64(chunks) => dedup_partition_counts(chunks, ctx, on_unique_count),
            Self::U64(chunks) => dedup_partition_counts(chunks, ctx, on_unique_count),
            Self::Bytes(chunks) => dedup_partition_counts(chunks, ctx, on_unique_count),
        }
    }

    /// Deduplicates all `(group_key, val)` pairs in `self` and invokes
    /// `on_unique_value(group_key, scalar)` for each unique pair for `Partial`
    /// state emission.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds `ctx.memory_pool`, or [`DataFusionError::Execution`] on
    /// cancellation.
    pub(crate) fn dedup_values(
        self,
        ctx: &DedupContext<'_>,
        on_unique_value: impl FnMut(K, DistinctScalar) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        match self {
            Self::I32(chunks) => dedup_partition_values(chunks, ctx, on_unique_value),
            Self::I64(chunks) => dedup_partition_values(chunks, ctx, on_unique_value),
            Self::U64(chunks) => dedup_partition_values(chunks, ctx, on_unique_value),
            Self::Bytes(chunks) => dedup_partition_values(chunks, ctx, on_unique_value),
        }
    }

    /// Splits `self`'s independent ingest chunks round-robin into up to
    /// `max_shards` balanced shards so multiple scatter workers can scatter a
    /// single heavy partition's chunks into `pair_hash` sub-buckets in
    /// parallel without contention.
    fn split_into_shards(self, max_shards: usize) -> Vec<Self> {
        /// Distributes `chunks` round-robin into up to `max_shards` non-empty
        /// shard vectors.
        fn split_vecs<T>(chunks: Vec<Vec<T>>, max_shards: usize) -> Vec<Vec<Vec<T>>> {
            let num_shards = max_shards.max(1).min(chunks.len().max(1));
            let mut shards: Vec<Vec<Vec<T>>> = (0..num_shards).map(|_| Vec::new()).collect();
            for (i, chunk) in chunks.into_iter().enumerate() {
                shards[i % num_shards].push(chunk);
            }
            shards.into_iter().filter(|s| !s.is_empty()).collect()
        }
        match self {
            Self::I32(c) => split_vecs(c, max_shards)
                .into_iter()
                .map(Self::I32)
                .collect(),
            Self::I64(c) => split_vecs(c, max_shards)
                .into_iter()
                .map(Self::I64)
                .collect(),
            Self::U64(c) => split_vecs(c, max_shards)
                .into_iter()
                .map(Self::U64)
                .collect(),
            Self::Bytes(c) => split_vecs(c, max_shards)
                .into_iter()
                .map(Self::Bytes)
                .collect(),
        }
    }

    /// Scatters all `(group_key, val)` pairs in `self` into `DISTINCT_SUB_BUCKETS`
    /// `pair_hash`-partitioned sub-buckets for skew-aware parallel
    /// work-stealing across grouped merge workers.
    ///
    /// Every `(group_key, val)` pair hashes deterministically to exactly one
    /// sub-bucket index `0..DISTINCT_SUB_BUCKETS` by `pair_hash`, so merging
    /// shards with the same sub-bucket index into one [`DistinctSubBucket`]
    /// preserves exact disjointness with zero post-scatter element copying.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on cancellation.
    fn scatter_into_64_sub_buckets(
        self,
        tracked: &mut TrackedReservation,
        ingest_res: Option<&IngestReservationPool>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<(ScatteredShard64<K>, usize)> {
        let total_pairs = self.total_pairs();
        match self {
            Self::I32(chunks) => {
                let (buckets, bytes) = scatter_into_dedup_sub_buckets(
                    chunks,
                    total_pairs,
                    tracked,
                    ingest_res,
                    cancel,
                )?;
                Ok((ScatteredShard64::I32(buckets), bytes))
            }
            Self::I64(chunks) => {
                let (buckets, bytes) = scatter_into_dedup_sub_buckets(
                    chunks,
                    total_pairs,
                    tracked,
                    ingest_res,
                    cancel,
                )?;
                Ok((ScatteredShard64::I64(buckets), bytes))
            }
            Self::U64(chunks) => {
                let (buckets, bytes) = scatter_into_dedup_sub_buckets(
                    chunks,
                    total_pairs,
                    tracked,
                    ingest_res,
                    cancel,
                )?;
                Ok((ScatteredShard64::U64(buckets), bytes))
            }
            Self::Bytes(chunks) => {
                let (buckets, bytes) = scatter_into_dedup_sub_buckets(
                    chunks,
                    total_pairs,
                    tracked,
                    ingest_res,
                    cancel,
                )?;
                Ok((ScatteredShard64::Bytes(buckets), bytes))
            }
        }
    }
}

/// Shared reservation covering all remaining unscanned sub-bucket shards
/// produced by one parallel scatter worker.
type SbReservation = Arc<Mutex<(TrackedReservation, usize)>>;

/// Output of one parallel scatter worker: `DISTINCT_SUB_BUCKETS` typed
/// `pair_hash` sub-bucket buffers before zero-copy grouping by sub-bucket index.
enum ScatteredShard64<K: MergeGroupKey> {
    /// 32-bit signed integer sub-buckets.
    I32(DistinctPairBuckets<K, i32>),
    /// 64-bit signed integer sub-buckets.
    I64(DistinctPairBuckets<K, i64>),
    /// 64-bit unsigned integer sub-buckets.
    U64(DistinctPairBuckets<K, u64>),
    /// Arena-backed byte-slice sub-buckets.
    Bytes(DistinctPairBuckets<K, ArenaStr>),
}

/// One scattered shard buffer paired with its scatter worker's shared
/// reservation.
///
/// Field declaration order guarantees `pairs` is dropped before `sb_res` on
/// normal drop or early error unwind.
struct ScatteredSubBucketShard<K: MergeGroupKey, V: DistinctValue> {
    /// Disjoint pairs routed to this sub-bucket by `pair_hash`.
    pairs: Vec<DistinctPair<K, V>>,
    /// Shared reservation covering all remaining unscanned shards from this
    /// scatter worker (declared after `pairs` so it drops second).
    sb_res: SbReservation,
}

/// One non-empty `pair_hash`-partitioned sub-bucket assembled from `1..=W`
/// parallel scatter workers' shards with zero post-scatter element copying.
enum DistinctSubBucket<K: MergeGroupKey> {
    /// 32-bit signed integer distinct pair shards.
    I32(Vec<ScatteredSubBucketShard<K, i32>>),
    /// 64-bit signed integer distinct pair shards.
    I64(Vec<ScatteredSubBucketShard<K, i64>>),
    /// 64-bit unsigned integer distinct pair shards.
    U64(Vec<ScatteredSubBucketShard<K, u64>>),
    /// Arena-backed byte-slice distinct pair shards.
    Bytes(Vec<ScatteredSubBucketShard<K, ArenaStr>>),
}

impl<K: MergeGroupKey> DistinctSubBucket<K> {
    /// Returns the total number of pairs across all shards in this sub-bucket.
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::I32(shards) => shards.iter().map(|s| s.pairs.len()).sum(),
            Self::I64(shards) => shards.iter().map(|s| s.pairs.len()).sum(),
            Self::U64(shards) => shards.iter().map(|s| s.pairs.len()).sum(),
            Self::Bytes(shards) => shards.iter().map(|s| s.pairs.len()).sum(),
        }
    }

    /// Deduplicates all shards of this sub-bucket into compact per-group unique
    /// counts (`Single`/`Final`) or per-group unique scalars (`Partial`),
    /// releasing each shard's scatter reservation immediately upon completion
    /// and strictly pre-admitting all scratch and accumulator allocations
    /// against `memory_pool`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on cancellation.
    fn dedup_into_payload(
        self,
        mode: AggregateOutputMode,
        arena: &ByteArena,
        hasher: &LocalByteHasher,
        memory_pool: &Arc<dyn MemoryPool>,
        cancel: &CancellationToken,
    ) -> DataFusionResult<(HeavySubBucketPayload<K>, TrackedReservation)> {
        match self {
            Self::I32(shards) => {
                dedup_typed_sub_bucket(shards, mode, arena, hasher, memory_pool, cancel)
            }
            Self::I64(shards) => {
                dedup_typed_sub_bucket(shards, mode, arena, hasher, memory_pool, cancel)
            }
            Self::U64(shards) => {
                dedup_typed_sub_bucket(shards, mode, arena, hasher, memory_pool, cancel)
            }
            Self::Bytes(shards) => {
                dedup_typed_sub_bucket(shards, mode, arena, hasher, memory_pool, cancel)
            }
        }
    }
}

/// Compact deduplicated output of one heavy-partition `pair_hash` sub-bucket.
enum HeavySubBucketPayload<K: MergeGroupKey> {
    /// Per-group unique counts for `Single`/`Final` mode.
    Counts(LocalGroupCounts<K>),
    /// Deduplicated `(group_key, scalar)` pairs for `Partial` mode.
    Values(Vec<(K, DistinctScalar)>),
}

/// Releases `freed_bytes` from a scatter worker's shared sub-bucket
/// reservation once a shard buffer has been dropped.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if the reservation mutex is poisoned
/// or [`DataFusionError::ResourcesExhausted`] if syncing fails.
#[inline]
fn release_scatter_shard_bytes(sb_res: &SbReservation, freed_bytes: usize) -> DataFusionResult<()> {
    if freed_bytes == 0 {
        return Ok(());
    }
    let mut guard = sb_res.lock().map_err(|_| {
        DataFusionError::Execution("heavy distinct sub-bucket reservation lock poisoned".to_owned())
    })?;
    guard.1 = guard.1.saturating_sub(freed_bytes);
    let rem = guard.1;
    if rem == 0 {
        guard.0.sync_exact(0)?;
    } else {
        guard.0.sync(rem)?;
    }
    Ok(())
}

/// Deduplicates all shards of one typed `pair_hash` sub-bucket into a
/// [`HeavySubBucketPayload`] with exact [`TrackedReservation`] accounting,
/// retaining a single [`DistinctDedupScratch`] across all shards of the same
/// sub-bucket index and releasing each shard's scatter reservation as it
/// completes.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
fn dedup_typed_sub_bucket<K: MergeGroupKey, V: DistinctValue>(
    shards: Vec<ScatteredSubBucketShard<K, V>>,
    mode: AggregateOutputMode,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    memory_pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(HeavySubBucketPayload<K>, TrackedReservation)> {
    // Declare reservation BEFORE scratch/output buffers so buffers always drop
    // before `w_tracked` on early `?` return.
    let mut w_tracked = TrackedReservation::new("FusedDistinct::heavy_sb_dedup", memory_pool);
    let mut dedup = DistinctDedupScratch::<K, V>::new();
    if mode.is_partial() {
        let mut vals: Vec<(K, DistinctScalar)> = Vec::new();
        let mut val_bytes = 0usize;
        for shard in shards {
            let bucket_cap_bytes = shard
                .pairs
                .capacity()
                .saturating_mul(size_of::<DistinctPair<K, V>>());
            dedup.dedup_bucket_append_with(
                &shard.pairs,
                arena,
                &mut w_tracked,
                0,
                val_bytes,
                Some(cancel),
                |k, v, tr, base_plus_dedup| {
                    let payload = v.scalar_extra_heap_bytes(arena);
                    push_admitted_vec_with(
                        &mut vals,
                        payload,
                        &mut val_bytes,
                        base_plus_dedup,
                        tr,
                        || (k, v.to_scalar(arena)),
                    )?;
                    Ok(val_bytes)
                },
            )?;
            let ScatteredSubBucketShard { pairs, sb_res } = shard;
            drop(pairs);
            release_scatter_shard_bytes(&sb_res, bucket_cap_bytes)?;
        }
        drop(dedup);
        w_tracked.sync_exact(val_bytes)?;
        Ok((HeavySubBucketPayload::Values(vals), w_tracked))
    } else {
        let mut local_counts = LocalGroupCounts::<K>::new();
        for shard in shards {
            let bucket_cap_bytes = shard
                .pairs
                .capacity()
                .saturating_mul(size_of::<DistinctPair<K, V>>());
            let initial_extra = local_counts.allocated_bytes();
            dedup.dedup_bucket_append_with(
                &shard.pairs,
                arena,
                &mut w_tracked,
                0,
                initial_extra,
                Some(cancel),
                |k, _v, tr, base_plus_dedup| {
                    local_counts.try_add_one(k, arena, hasher, tr, base_plus_dedup)?;
                    Ok(local_counts.allocated_bytes())
                },
            )?;
            let ScatteredSubBucketShard { pairs, sb_res } = shard;
            drop(pairs);
            release_scatter_shard_bytes(&sb_res, bucket_cap_bytes)?;
        }
        drop(dedup);
        local_counts.release_caches();
        w_tracked.sync_exact(local_counts.allocated_bytes())?;
        Ok((HeavySubBucketPayload::Counts(local_counts), w_tracked))
    }
}

/// Direct-mapped cache entry mapping a sparse or negative `i64` group key to
/// its resolved slot index inside [`LocalGroupCounts`].
#[derive(Clone, Copy)]
struct IntSlotCacheEntry {
    /// Cached `i64` group key.
    key: i64,
    /// Resolved local group slot index, or `u32::MAX` when empty.
    slot: u32,
}

impl IntSlotCacheEntry {
    /// Empty sentinel slot.
    const EMPTY: Self = Self {
        key: 0,
        slot: u32::MAX,
    };
}

/// Typed view of a [`MergeGroupKey`] when checking whether it represents an
/// integer group key (`Value(i64)` / `Null`) or a non-integer key (`NotInt`).
#[derive(Clone, Copy)]
enum Int64GroupKeyView {
    /// Key is not an integer group key (e.g. `()`, `UInt64`, or `Str`).
    NotInt,
    /// Key is an integer SQL `NULL`.
    Null,
    /// Key is a non-null signed 64-bit integer.
    Value(i64),
}

/// Extracts an [`Int64GroupKeyView`] with zero-cost monomorphization per
/// concrete [`MergeGroupKey`].
#[inline]
fn as_int64_group_key<K: MergeGroupKey>(key: K) -> Int64GroupKeyView {
    let any = &key as &dyn std::any::Any;
    if let Some(&Int64GroupKey(v)) = any.downcast_ref::<Int64GroupKey>() {
        return v.map_or(Int64GroupKeyView::Null, Int64GroupKeyView::Value);
    }
    if let Some(&FusedGroupKey::Int64(v)) = any.downcast_ref::<FusedGroupKey>() {
        return v.map_or(Int64GroupKeyView::Null, Int64GroupKeyView::Value);
    }
    Int64GroupKeyView::NotInt
}

/// Compact accumulator for batching per-group unique counts before updating
/// `MergeTable`.
struct LocalGroupCounts<K: MergeGroupKey> {
    /// Open-addressed hash table mapping `(hash, key)` to slot index.
    table: FlatTagTable<u32>,
    /// Distinct group keys observed.
    keys: Vec<K>,
    /// Precomputed key hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Unique value counts parallel to `keys`.
    counts: Vec<u64>,
    /// One-slot MRU cache `(key, slot)` for consecutive identical group keys.
    last: Option<(K, usize)>,
    /// Lazily pre-admitted dense direct-index table for small non-negative
    /// integer group keys (`0..DENSE_INT_GROUP_LIMIT`, sentinel `u32::MAX`),
    /// eliminating semantic group hashing and hash-table probing on surviving
    /// deduplicated pairs.
    dense_slots: Vec<u32>,
    /// Set to `true` when the memory pool refuses lazy dense-table admission.
    dense_failed: bool,
    /// Lazily pre-admitted direct-mapped `(i64 -> slot)` cache for sparse or
    /// negative integer keys outside `0..DENSE_INT_GROUP_LIMIT`.
    sparse_cache: Vec<IntSlotCacheEntry>,
    /// Set to `true` when the memory pool refuses lazy sparse-cache admission.
    sparse_cache_failed: bool,
    /// Dedicated slot index for integer SQL `NULL` keys.
    null_slot: Option<u32>,
    /// Count of direct dense/sparse/null slot hits (test telemetry).
    #[cfg(test)]
    direct_slot_hits: usize,
}

impl<K: MergeGroupKey> LocalGroupCounts<K> {
    /// Creates an empty [`LocalGroupCounts`].
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            counts: Vec::new(),
            last: None,
            dense_slots: Vec::new(),
            dense_failed: false,
            sparse_cache: Vec::new(),
            sparse_cache_failed: false,
            null_slot: None,
            #[cfg(test)]
            direct_slot_hits: 0,
        }
    }

    /// Releases transient dense and sparse slot lookup caches once sub-bucket
    /// accumulation finishes and before handing counts off to merge.
    fn release_caches(&mut self) {
        self.dense_slots = Vec::new();
        self.sparse_cache = Vec::new();
    }

    /// Computes `(table_peak, vec_growth)` if inserting a new key triggers
    /// hash-table or independent vector growth.
    #[inline]
    fn next_insert_peak_growth_bytes(&self) -> (usize, usize) {
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let vec_growth = vec_growth_bytes_for(&self.keys, 1)
            .saturating_add(vec_growth_bytes_for(&self.hashes, 1))
            .saturating_add(vec_growth_bytes_for(&self.counts, 1));
        (table_peak, vec_growth)
    }

    /// Increments the unique count for `key` by `1`, using direct dense/sparse
    /// slot indexing for integer group keys to avoid a second semantic hash
    /// and [`FlatTagTable`] probe on surviving deduplicated pairs. Pre-admits
    /// any replacement peak or vector growth against `tracked` BEFORE mutating
    /// state.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// exceeds the query memory pool; `self` remains unchanged on refusal.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one partition exceeds `u32::MAX`.
    #[inline]
    fn try_add_one(
        &mut self,
        key: K,
        arena: &ByteArena,
        hasher: &LocalByteHasher,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        const UNRESOLVED: u32 = u32::MAX;

        if let Some((last_k, last_slot)) = self.last
            && last_k.eq_key(key, arena)
        {
            self.counts[last_slot] += 1;
            return Ok(());
        }

        let int_view = as_int64_group_key(key);
        match int_view {
            Int64GroupKeyView::NotInt => {}
            Int64GroupKeyView::Null => {
                if let Some(slot_u32) = self.null_slot {
                    let slot = slot_u32 as usize;
                    self.counts[slot] += 1;
                    self.last = Some((key, slot));
                    #[cfg(test)]
                    {
                        self.direct_slot_hits = self.direct_slot_hits.saturating_add(1);
                    }
                    return Ok(());
                }
            }
            Int64GroupKeyView::Value(v) => {
                if let Ok(idx) = usize::try_from(v)
                    && idx < DENSE_INT_GROUP_LIMIT
                {
                    if self.dense_slots.is_empty() && !self.dense_failed && self.keys.len() >= 2 {
                        let dense_bytes = DENSE_INT_GROUP_LIMIT.saturating_mul(size_of::<u32>());
                        if tracked
                            .try_grow_to(
                                base_bytes
                                    .saturating_add(self.allocated_bytes())
                                    .saturating_add(dense_bytes),
                            )
                            .is_ok()
                        {
                            let mut dense = vec![UNRESOLVED; DENSE_INT_GROUP_LIMIT];
                            for (existing_slot, &existing_k) in self.keys.iter().enumerate() {
                                if let Int64GroupKeyView::Value(ev) = as_int64_group_key(existing_k)
                                    && let Ok(ei) = usize::try_from(ev)
                                    && ei < DENSE_INT_GROUP_LIMIT
                                {
                                    dense[ei] = u32::try_from(existing_slot)
                                        .expect("local group count fits in u32");
                                }
                            }
                            self.dense_slots = dense;
                        } else {
                            self.dense_failed = true;
                        }
                    }
                    if !self.dense_slots.is_empty() {
                        let cached = self.dense_slots[idx];
                        if cached != UNRESOLVED {
                            let slot = cached as usize;
                            self.counts[slot] += 1;
                            self.last = Some((key, slot));
                            #[cfg(test)]
                            {
                                self.direct_slot_hits = self.direct_slot_hits.saturating_add(1);
                            }
                            return Ok(());
                        }
                        let vec_growth = vec_growth_bytes_for(&self.keys, 1)
                            .saturating_add(vec_growth_bytes_for(&self.hashes, 1))
                            .saturating_add(vec_growth_bytes_for(&self.counts, 1));
                        if vec_growth > 0 {
                            tracked.try_grow_to(
                                base_bytes
                                    .saturating_add(self.allocated_bytes())
                                    .saturating_add(vec_growth),
                            )?;
                        }
                        let next_idx =
                            u32::try_from(self.keys.len()).expect("local group count fits in u32");
                        let slot = next_idx as usize;
                        self.keys.push(key);
                        self.hashes.push(0);
                        self.counts.push(1);
                        self.dense_slots[idx] = next_idx;
                        self.last = Some((key, slot));
                        return Ok(());
                    }
                } else if !self.sparse_cache.is_empty() {
                    let cidx = usize::try_from(
                        v.cast_unsigned() & ((SPARSE_INT_SLOT_CACHE_SLOTS - 1) as u64),
                    )
                    .expect("sparse slot cache index fits in usize");
                    let cached = self.sparse_cache[cidx];
                    if cached.slot != UNRESOLVED && cached.key == v {
                        let slot = cached.slot as usize;
                        self.counts[slot] += 1;
                        self.last = Some((key, slot));
                        #[cfg(test)]
                        {
                            self.direct_slot_hits = self.direct_slot_hits.saturating_add(1);
                        }
                        return Ok(());
                    }
                }
            }
        }

        let h = key.hash_key(arena, hasher);
        let th = table_hash(h);
        let (table_peak, vec_growth) = self.next_insert_peak_growth_bytes();
        let total_peak = table_peak.saturating_add(vec_growth);
        let mut old_table_bytes = 0usize;
        let slot = 'resolve: {
            if total_peak > 0 {
                let keys_ref: &[K] = &self.keys;
                let hashes_ref: &[u64] = &self.hashes;
                if let Some(&existing) = self.table.find(th, |&s| {
                    let si = s as usize;
                    hashes_ref[si] == h && keys_ref[si].eq_key(key, arena)
                }) {
                    let s = existing as usize;
                    self.counts[s] += 1;
                    break 'resolve s;
                }
                old_table_bytes = self.table.allocation_size();
                tracked.try_grow_to(
                    base_bytes
                        .saturating_add(self.allocated_bytes())
                        .saturating_add(total_peak),
                )?;
            }
            let next_idx = u32::try_from(self.keys.len()).expect("local group count fits in u32");
            let keys_ref: &[K] = &self.keys;
            let hashes_ref: &[u64] = &self.hashes;
            let (&mut idx, inserted) = self.table.get_or_insert_with(
                th,
                |&s| {
                    let si = s as usize;
                    hashes_ref[si] == h && keys_ref[si].eq_key(key, arena)
                },
                |&s| table_hash(hashes_ref[s as usize]),
                || next_idx,
            );
            let s = idx as usize;
            if inserted {
                self.keys.push(key);
                self.hashes.push(h);
                self.counts.push(1);
                if table_peak > 0 && old_table_bytes > 0 {
                    tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))?;
                }
            } else {
                self.counts[s] += 1;
            }
            s
        };

        match int_view {
            Int64GroupKeyView::NotInt => {}
            Int64GroupKeyView::Null => {
                self.null_slot = Some(u32::try_from(slot).expect("local group count fits in u32"));
            }
            Int64GroupKeyView::Value(v) => {
                if !matches!(usize::try_from(v), Ok(i) if i < DENSE_INT_GROUP_LIMIT) {
                    if self.sparse_cache.is_empty()
                        && !self.sparse_cache_failed
                        && self.keys.len() >= 2
                    {
                        let cache_bytes = SPARSE_INT_SLOT_CACHE_SLOTS
                            .saturating_mul(size_of::<IntSlotCacheEntry>());
                        if tracked
                            .try_grow_to(
                                base_bytes
                                    .saturating_add(self.allocated_bytes())
                                    .saturating_add(cache_bytes),
                            )
                            .is_ok()
                        {
                            self.sparse_cache =
                                vec![IntSlotCacheEntry::EMPTY; SPARSE_INT_SLOT_CACHE_SLOTS];
                        } else {
                            self.sparse_cache_failed = true;
                        }
                    }
                    if !self.sparse_cache.is_empty() {
                        let cidx = usize::try_from(
                            v.cast_unsigned() & ((SPARSE_INT_SLOT_CACHE_SLOTS - 1) as u64),
                        )
                        .expect("sparse slot cache index fits in usize");
                        self.sparse_cache[cidx] = IntSlotCacheEntry {
                            key: v,
                            slot: u32::try_from(slot).expect("local group count fits in u32"),
                        };
                    }
                }
            }
        }
        self.last = Some((key, slot));
        Ok(())
    }

    /// Estimates heap bytes retained by this accumulator.
    fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(self.keys.capacity().saturating_mul(size_of::<K>()))
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.counts.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.dense_slots.capacity().saturating_mul(size_of::<u32>()))
            .saturating_add(
                self.sparse_cache
                    .capacity()
                    .saturating_mul(size_of::<IntSlotCacheEntry>()),
            )
    }

    /// Emits all accumulated `(key, count)` pairs into `on_unique_count`,
    /// polling `cancel` every 4,096 groups so sibling cancellation interrupts
    /// large emission phases promptly.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// any error from `on_unique_count`.
    fn emit_into(
        self,
        cancel: Option<&CancellationToken>,
        mut on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        for (i, (k, c)) in self.keys.into_iter().zip(self.counts).enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            on_unique_count(k, c)?;
        }
        Ok(())
    }
}

/// Reusable deduplication scratch owning the open-addressed pair table and
/// distinct-pair vector with carried 64-bit pair hashes.
struct DistinctDedupScratch<K: MergeGroupKey, V: DistinctValue> {
    /// Open-addressed hash table mapping `table_hash(pair_hash)` to index in `seen`.
    table: FlatTagTable<u32>,
    /// Distinct [`DistinctPair<K, V>`] entries observed in the active bucket.
    seen: Vec<DistinctPair<K, V>>,
    /// Inserts remaining before the table's next growth; `0` forces the
    /// admission-checked slow path in `try_insert_pair`.
    headroom: usize,
}

impl<K: MergeGroupKey, V: DistinctValue> DistinctDedupScratch<K, V> {
    /// Creates an empty [`DistinctDedupScratch`].
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            seen: Vec::new(),
            headroom: 0,
        }
    }

    /// Estimates heap bytes required by [`Self::with_capacity`] so callers can
    /// reserve memory against the query pool before allocating.
    fn estimate_capacity_bytes(init_cap: usize) -> usize {
        let table_est = estimate_flat_tag_table_bytes(init_cap);
        let seen_bytes = init_cap.saturating_mul(size_of::<DistinctPair<K, V>>());
        table_est.saturating_add(seen_bytes)
    }

    /// Creates a [`DistinctDedupScratch`] pre-sized for `init_cap` distinct pairs.
    fn with_capacity(init_cap: usize) -> Self {
        Self {
            table: FlatTagTable::with_capacity(init_cap),
            seen: Vec::with_capacity(init_cap),
            headroom: 0,
        }
    }

    /// Clears all buffered entries while retaining capacities.
    fn reset(&mut self) {
        self.table.clear();
        self.seen.clear();
        self.headroom = flat_tag_table_insert_headroom(&self.table);
    }

    /// Estimates heap bytes currently retained by this scratch owner.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.table.allocation_size().saturating_add(
            self.seen
                .capacity()
                .saturating_mul(size_of::<DistinctPair<K, V>>()),
        )
    }

    /// Estimates `(table_peak, vec_growth)` if inserting one new pair triggers
    /// [`FlatTagTable::grow`] (full replacement peak while the old table stays
    /// live) or independent vector doubling.
    #[inline]
    fn next_insert_peak_growth_bytes(&self) -> (usize, usize) {
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let vec_growth = vec_growth_bytes_for(&self.seen, 1);
        (table_peak, vec_growth)
    }

    /// Probes or inserts `pair` (using its carried canonical 64-bit
    /// `pair.pair_hash`) into the pair table, strictly pre-admitting any
    /// [`FlatTagTable`] replacement peak or vector growth against `tracked`
    /// BEFORE mutating state.
    ///
    /// At capacity boundaries (`total_peak > 0`), probes first so duplicate
    /// pairs never trigger false `ResourcesExhausted` errors.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new pair
    /// exceeds the query memory pool; `self` remains unchanged on refusal.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct pairs exceeds `u32::MAX`.
    #[inline]
    fn try_insert_pair(
        &mut self,
        pair: DistinctPair<K, V>,
        arena: &ByteArena,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<bool> {
        let h = pair.pair_hash;
        let th = table_hash(h);
        if self.headroom > 0 && self.seen.len() < self.seen.capacity() {
            let next_idx = u32::try_from(self.seen.len()).expect("distinct count fits in u32");
            let seen_ref = &self.seen;
            let (_, inserted) = self.table.get_or_insert_with(
                th,
                |&idx| {
                    let existing = seen_ref[idx as usize];
                    existing.pair_hash == h
                        && existing.key.eq_key(pair.key, arena)
                        && existing.val.eq_val(pair.val, arena)
                },
                |&idx| table_hash(seen_ref[idx as usize].pair_hash),
                || next_idx,
            );
            if inserted {
                self.seen.push(pair);
                self.headroom -= 1;
            }
            return Ok(inserted);
        }
        let (table_peak, vec_growth) = self.next_insert_peak_growth_bytes();
        let total_peak = table_peak.saturating_add(vec_growth);
        let mut old_table_bytes = 0usize;
        if total_peak > 0 {
            let seen_ref: &[DistinctPair<K, V>] = &self.seen;
            if self
                .table
                .find(th, |&idx| {
                    let existing = seen_ref[idx as usize];
                    existing.pair_hash == h
                        && existing.key.eq_key(pair.key, arena)
                        && existing.val.eq_val(pair.val, arena)
                })
                .is_some()
            {
                return Ok(false);
            }
            old_table_bytes = self.table.allocation_size();
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(total_peak),
            )?;
        }

        let next_idx = u32::try_from(self.seen.len()).expect("distinct count fits in u32");
        let seen_ref: &[DistinctPair<K, V>] = &self.seen;
        let (_, inserted) = self.table.get_or_insert_with(
            th,
            |&idx| {
                let existing = seen_ref[idx as usize];
                existing.pair_hash == h
                    && existing.key.eq_key(pair.key, arena)
                    && existing.val.eq_val(pair.val, arena)
            },
            |&idx| table_hash(seen_ref[idx as usize].pair_hash),
            || next_idx,
        );
        if inserted {
            self.seen.push(pair);
            if table_peak > 0 && old_table_bytes > 0 {
                tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))?;
            }
            self.headroom = flat_tag_table_insert_headroom(&self.table);
        }
        Ok(inserted)
    }

    /// Deduplicates one sub-bucket slice `bucket` into `on_new_pair` in a
    /// single pass, reusing each entry's carried canonical `pair_hash` with an
    /// 8-entry lookahead prefetch (zero hash recomputation), strictly
    /// pre-admitting pair-table and callback growth via `try_grow_to` before
    /// allocating, and checking `cancel` every 4,096 pairs.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on cancellation.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal sub-bucket dedup helper passing slice, arena, reservation, base bytes, cancellation token, and callback"
    )]
    fn dedup_bucket_with(
        &mut self,
        bucket: &[DistinctPair<K, V>],
        arena: &ByteArena,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        initial_extra: usize,
        cancel: Option<&CancellationToken>,
        on_new_pair: impl FnMut(K, V, &mut TrackedReservation, usize) -> DataFusionResult<usize>,
    ) -> DataFusionResult<()> {
        self.reset();
        self.dedup_bucket_append_with(
            bucket,
            arena,
            tracked,
            base_bytes,
            initial_extra,
            cancel,
            on_new_pair,
        )
    }

    /// Appends one sub-bucket shard slice `bucket` into the active dedup table
    /// without clearing previously seen pairs, enabling zero-copy multi-shard
    /// sub-bucket deduplication after parallel scatter.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on cancellation.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal sub-bucket dedup helper passing slice, arena, reservation, base bytes, cancellation token, and callback"
    )]
    fn dedup_bucket_append_with(
        &mut self,
        bucket: &[DistinctPair<K, V>],
        arena: &ByteArena,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        initial_extra: usize,
        cancel: Option<&CancellationToken>,
        mut on_new_pair: impl FnMut(K, V, &mut TrackedReservation, usize) -> DataFusionResult<usize>,
    ) -> DataFusionResult<()> {
        const PREFETCH_DIST: usize = 8;

        let mut live_extra = initial_extra;
        let mut prev_alloc = base_bytes
            .saturating_add(live_extra)
            .saturating_add(self.allocated_bytes());
        tracked.try_grow_to(prev_alloc)?;

        let prime = bucket.len().min(PREFETCH_DIST);
        for entry in &bucket[..prime] {
            self.table.prefetch(table_hash(entry.pair_hash));
        }

        let mut prev_pair: Option<DistinctPair<K, V>> = None;
        for (i, &entry) in bucket.iter().enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if let Some(future) = bucket.get(i + PREFETCH_DIST) {
                self.table.prefetch(table_hash(future.pair_hash));
                prefetch_slice_element(bucket, i + PREFETCH_DIST);
            }
            if let Some(prev) = prev_pair
                && prev.pair_hash == entry.pair_hash
                && prev.key.eq_key(entry.key, arena)
                && prev.val.eq_val(entry.val, arena)
            {
                continue;
            }
            prev_pair = Some(entry);
            let pair_base = base_bytes.saturating_add(live_extra);
            if self.try_insert_pair(entry, arena, tracked, pair_base)? {
                let base_plus_dedup = base_bytes.saturating_add(self.allocated_bytes());
                live_extra = on_new_pair(entry.key, entry.val, tracked, base_plus_dedup)?;
                let cur_alloc = base_plus_dedup.saturating_add(live_extra);
                if cur_alloc > prev_alloc {
                    prev_alloc = cur_alloc;
                    tracked.try_grow_to(cur_alloc)?;
                }
            }
        }
        Ok(())
    }
}

/// Shared bounded parallel 64-sub-bucket deduplication driver used by both
/// `Single`/`Final` count dedup and `Partial` value dedup when a partition
/// holds `>= DISTINCT_PARALLEL_THRESHOLD` pairs.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation, lock poison, or
/// worker panic, and [`DataFusionError::ResourcesExhausted`] on OOM.
#[expect(
    clippy::too_many_arguments,
    reason = "internal parallel sub-bucket dedup driver shared by count and partial-value paths"
)]
fn run_parallel_sub_bucket_dedup<K, V, Acc, InitAcc, OnPair, AccBytes>(
    sub_buckets: DistinctPairBuckets<K, V>,
    sb_bytes: usize,
    tracked: TrackedReservation,
    num_workers: usize,
    ctx: &DedupContext<'_>,
    init_acc: InitAcc,
    on_pair: OnPair,
    acc_bytes: AccBytes,
) -> DataFusionResult<Vec<(Acc, TrackedReservation)>>
where
    K: MergeGroupKey,
    V: DistinctValue,
    Acc: Send,
    InitAcc: Fn() -> Acc + Sync,
    OnPair: Fn(&mut Acc, K, V, &mut TrackedReservation, usize) -> DataFusionResult<usize> + Sync,
    AccBytes: Fn(&Acc) -> usize + Sync,
{
    let arena = ctx.arena;
    let memory_pool = ctx.memory_pool;
    let cancel = ctx.cancel;
    #[cfg(test)]
    let workers_probe = ctx.workers_probe;

    let sb_slots: Vec<Mutex<Vec<DistinctPair<K, V>>>> =
        sub_buckets.into_iter().map(Mutex::new).collect();
    let sb_tracked = Mutex::new((tracked, sb_bytes));
    let next_sb = AtomicUsize::new(0);
    // Child token cancels all sibling sub-bucket threads immediately on first error.
    let local_cancel = match cancel {
        Some(parent) => parent.child_token(),
        None => CancellationToken::new(),
    };
    let worker_results: Vec<DataFusionResult<(Acc, TrackedReservation)>> =
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..num_workers)
                .map(|w_idx| {
                    let sb_slots = &sb_slots;
                    let sb_tracked = &sb_tracked;
                    let next_sb = &next_sb;
                    let init_acc = &init_acc;
                    let on_pair = &on_pair;
                    let acc_bytes = &acc_bytes;
                    let local_cancel = &local_cancel;
                    s.spawn(move || -> DataFusionResult<(Acc, TrackedReservation)> {
                        let res = (|| -> DataFusionResult<(Acc, TrackedReservation)> {
                            let mut dedup = DistinctDedupScratch::new();
                            let mut local_acc = init_acc();
                            let mut w_tracked = TrackedReservation::new(
                                format!("FusedDistinct::dedup_sb[{w_idx}]"),
                                memory_pool,
                            );
                            #[cfg(test)]
                            let mut did_work = false;
                            loop {
                                if local_cancel.is_cancelled() {
                                    return Err(DataFusionError::Execution(
                                        "query cancelled".to_owned(),
                                    ));
                                }
                                let sb_idx = next_sb.fetch_add(1, Ordering::Relaxed);
                                if sb_idx >= DISTINCT_SUB_BUCKETS {
                                    break;
                                }
                                let bucket = {
                                    let mut guard = sb_slots[sb_idx].lock().map_err(|_| {
                                        DataFusionError::Execution(
                                            "distinct sub-bucket lock poisoned".to_owned(),
                                        )
                                    })?;
                                    std::mem::take(&mut *guard)
                                };
                                let bucket_cap_bytes = bucket
                                    .capacity()
                                    .saturating_mul(size_of::<DistinctPair<K, V>>());
                                if !bucket.is_empty() {
                                    #[cfg(test)]
                                    if !did_work {
                                        did_work = true;
                                        if let Some(probe) = workers_probe {
                                            probe.fetch_add(1, Ordering::SeqCst);
                                        }
                                    }
                                    dedup.dedup_bucket_with(
                                        &bucket,
                                        arena,
                                        &mut w_tracked,
                                        0,
                                        acc_bytes(&local_acc),
                                        Some(local_cancel),
                                        |k, v, tr, base_plus_dedup| {
                                            on_pair(&mut local_acc, k, v, tr, base_plus_dedup)
                                        },
                                    )?;
                                }
                                drop(bucket);
                                if bucket_cap_bytes > 0 {
                                    let mut guard = sb_tracked.lock().map_err(|_| {
                                        DataFusionError::Execution(
                                            "distinct sub-bucket reservation lock poisoned"
                                                .to_owned(),
                                        )
                                    })?;
                                    guard.1 = guard.1.saturating_sub(bucket_cap_bytes);
                                    let rem = guard.1;
                                    guard.0.sync(rem)?;
                                }
                            }
                            drop(dedup);
                            w_tracked.sync_exact(acc_bytes(&local_acc))?;
                            Ok((local_acc, w_tracked))
                        })();
                        if res.is_err() {
                            local_cancel.cancel();
                        }
                        res
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().map_err(|_| {
                        DataFusionError::Execution("distinct sub-bucket worker panicked".to_owned())
                    })?
                })
                .collect()
        });

    let (mut tracked, _) = sb_tracked.into_inner().map_err(|_| {
        DataFusionError::Execution("distinct sub-bucket reservation lock poisoned".to_owned())
    })?;
    tracked.sync_exact(0)?;
    worker_results.into_iter().collect()
}

/// Sparse per-worker accumulator mapping touched [`MergeTable`] slot indices
/// (`u32`) to unique distinct count deltas (`u64`) in `O(touched_slots)` space
/// and merge time, avoiding `O(workers * existing_groups)` dense arrays.
struct SparseSlotDeltas {
    /// Open-addressed tag table mapping mixed `slot` -> dense local entry index.
    table: FlatTagTable<u32>,
    /// Touched [`MergeTable`] slot indices.
    slots: Vec<u32>,
    /// Accumulated unique distinct count deltas parallel to `slots`.
    deltas: Vec<u64>,
}

impl SparseSlotDeltas {
    /// Creates an empty [`SparseSlotDeltas`] with zero heap allocation.
    #[must_use]
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            slots: Vec::new(),
            deltas: Vec::new(),
        }
    }

    /// Returns heap bytes currently retained by this sparse accumulator.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(self.slots.capacity().saturating_mul(size_of::<u32>()))
            .saturating_add(self.deltas.capacity().saturating_mul(size_of::<u64>()))
    }

    /// Increments an already-resolved local delta entry by `1`.
    #[inline]
    fn increment_local(&mut self, local_idx: usize) {
        self.deltas[local_idx] = self.deltas[local_idx].saturating_add(1);
    }

    /// Increments the delta for existing [`MergeTable`] `slot` by `1`,
    /// pre-admitting any table or vector growth against `tracked`, and returns
    /// the dense local index for MRU caching.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing the sparse
    /// accumulator exceeds the query memory pool.
    ///
    /// # Panics
    ///
    /// Panics if `slot` or the number of touched slots exceeds `u32::MAX`.
    #[inline]
    fn try_add_one(
        &mut self,
        slot: usize,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<usize> {
        let slot_u32 = u32::try_from(slot).expect("merge table slot fits in u32");
        let th = table_hash(mix_u64(u64::from(slot_u32)));
        let slots_ref = &self.slots;
        if let Some(&local_u32) = self
            .table
            .find(th, |&li| slots_ref[li as usize] == slot_u32)
        {
            let local_idx = local_u32 as usize;
            self.deltas[local_idx] = self.deltas[local_idx].saturating_add(1);
            return Ok(local_idx);
        }

        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let vec_growth = vec_growth_bytes_for(&self.slots, 1)
            .saturating_add(vec_growth_bytes_for(&self.deltas, 1));
        let total_peak = table_peak.saturating_add(vec_growth);
        let old_table_bytes = if table_peak > 0 {
            self.table.allocation_size()
        } else {
            0
        };
        if total_peak > 0 {
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(total_peak),
            )?;
        }

        let next_local = u32::try_from(self.slots.len()).expect("touched slots fit in u32");
        let slots_ref = &self.slots;
        let (&mut idx, inserted) = self.table.get_or_insert_with(
            th,
            |&li| slots_ref[li as usize] == slot_u32,
            |&li| table_hash(mix_u64(u64::from(slots_ref[li as usize]))),
            || next_local,
        );
        let local_idx = idx as usize;
        if inserted {
            self.slots.push(slot_u32);
            self.deltas.push(1);
            if old_table_bytes > 0 {
                tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))?;
            }
        } else {
            self.deltas[local_idx] = self.deltas[local_idx].saturating_add(1);
        }
        Ok(local_idx)
    }

    /// Consumes this accumulator, yielding `(merge_table_slot, delta)` pairs
    /// for touched slots only (`O(touched_slots)`).
    #[inline]
    fn into_pairs(self) -> impl Iterator<Item = (usize, u64)> {
        self.slots
            .into_iter()
            .zip(self.deltas)
            .map(|(slot, delta)| (slot as usize, delta))
    }
}

/// Thread-local sparse slot-delta accumulator used by parallel sub-bucket
/// folding against a read-only rider-populated [`MergeTable`].
struct ParallelSlotFold<K: MergeGroupKey> {
    /// Sparse `(slot, delta)` unique counts for touched `MergeTable` slots.
    slot_deltas: SparseSlotDeltas,
    /// One-slot MRU cache `(key, local_idx)` into `slot_deltas` per worker thread.
    last: Option<(K, usize)>,
    /// Fallback accumulator for rare keys absent from `MergeTable`.
    overflow: LocalGroupCounts<K>,
}

impl<K: MergeGroupKey> ParallelSlotFold<K> {
    /// Returns heap bytes currently retained by this worker fold.
    fn allocated_bytes(&self) -> usize {
        self.slot_deltas
            .allocated_bytes()
            .saturating_add(self.overflow.allocated_bytes())
    }
}

/// Worker-local grouped value accumulator used by empty-table parallel
/// `Partial` folding so interleaved survivors (`A:v1, B:v1, A:v2`) are grouped
/// per key before transferring into [`MergeTable`] (inserting each group once
/// with 0 post-dedup re-probes).
struct LocalGroupValues<K: MergeGroupKey> {
    /// Open-addressed table mapping `(hash, key)` to dense slot index.
    table: FlatTagTable<u32>,
    /// Unique group keys owned by this worker.
    keys: Vec<K>,
    /// Precomputed 64-bit group hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Deduplicated scalar lists parallel to `keys`.
    values: Vec<Vec<DistinctScalar>>,
    /// Incremental heap bytes for inner `values` vectors and scalar payloads.
    inner_bytes: usize,
    /// One-slot MRU cache `(key, slot)` for consecutive survivors of one group.
    last: Option<(K, usize)>,
}

impl<K: MergeGroupKey> LocalGroupValues<K> {
    /// Creates an empty [`LocalGroupValues`].
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            values: Vec::new(),
            inner_bytes: 0,
            last: None,
        }
    }

    /// Estimates heap bytes currently retained by this accumulator.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(self.keys.capacity().saturating_mul(size_of::<K>()))
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(
                self.values
                    .capacity()
                    .saturating_mul(size_of::<Vec<DistinctScalar>>()),
            )
            .saturating_add(self.inner_bytes)
    }

    /// Appends one deduplicated `(key, scalar)` into its worker-local group
    /// bucket, pre-admitting table, vector, and scalar payload growth via
    /// `tracked` before mutating state.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one worker exceeds `u32::MAX`.
    #[expect(
        clippy::too_many_arguments,
        reason = "worker-local partial group-value append passing key, payload size, builder, arena, hasher, reservation, and base bytes"
    )]
    fn try_add_value(
        &mut self,
        key: K,
        payload_bytes: usize,
        build_scalar: impl FnOnce() -> DistinctScalar,
        arena: &ByteArena,
        hasher: &LocalByteHasher,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        let slot = if let Some((lk, lslot)) = self.last
            && lk.eq_key(key, arena)
        {
            lslot
        } else {
            let h = key.hash_key(arena, hasher);
            let th = table_hash(h);
            let table_peak = flat_tag_table_next_growth_peak(&self.table);
            let vec_growth = vec_growth_bytes_for(&self.keys, 1)
                .saturating_add(vec_growth_bytes_for(&self.hashes, 1))
                .saturating_add(vec_growth_bytes_for(&self.values, 1));
            let total_peak = table_peak.saturating_add(vec_growth);
            let mut old_table_bytes = 0usize;
            let resolved = 'find: {
                if total_peak > 0 {
                    let keys_ref: &[K] = &self.keys;
                    let hashes_ref: &[u64] = &self.hashes;
                    if let Some(&existing) = self.table.find(th, |&s| {
                        let si = s as usize;
                        hashes_ref[si] == h && keys_ref[si].eq_key(key, arena)
                    }) {
                        break 'find existing as usize;
                    }
                    old_table_bytes = self.table.allocation_size();
                    tracked.try_grow_to(
                        base_bytes
                            .saturating_add(self.allocated_bytes())
                            .saturating_add(total_peak),
                    )?;
                }
                let next_idx = u32::try_from(self.keys.len()).expect("local group fits in u32");
                let keys_ref: &[K] = &self.keys;
                let hashes_ref: &[u64] = &self.hashes;
                let (&mut idx, inserted) = self.table.get_or_insert_with(
                    th,
                    |&s| {
                        let si = s as usize;
                        hashes_ref[si] == h && keys_ref[si].eq_key(key, arena)
                    },
                    |&s| table_hash(hashes_ref[s as usize]),
                    || next_idx,
                );
                if inserted {
                    self.keys.push(key);
                    self.hashes.push(h);
                    self.values.push(Vec::new());
                    if table_peak > 0 && old_table_bytes > 0 {
                        tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))?;
                    }
                }
                idx as usize
            };
            self.last = Some((key, resolved));
            resolved
        };
        let cur_alloc = self.allocated_bytes();
        let dst = &mut self.values[slot];
        let inner_growth = vec_growth_bytes_for(dst, 1);
        let need = inner_growth.saturating_add(payload_bytes);
        if need > 0 {
            tracked.try_grow_to(base_bytes.saturating_add(cur_alloc).saturating_add(need))?;
        }
        let scalar = build_scalar();
        let cap_before = dst.capacity();
        dst.push(scalar);
        let cap_delta = dst.capacity().saturating_sub(cap_before);
        self.inner_bytes = self
            .inner_bytes
            .saturating_add(cap_delta.saturating_mul(size_of::<DistinctScalar>()))
            .saturating_add(payload_bytes);
        Ok(())
    }
}

/// Thread-local direct-indexed accumulator used by parallel `Partial`
/// sub-bucket folding against a read-only rider-populated [`MergeTable`].
struct ParallelSlotValuesFold<K: MergeGroupKey> {
    /// Direct-indexed `(slot, scalar)` pairs for existing `MergeTable` slots.
    slot_vals: Vec<(usize, DistinctScalar)>,
    /// Running heap bytes for `slot_vals` and its scalar payloads.
    slot_vals_bytes: usize,
    /// One-slot MRU cache `(key, slot)` per worker thread.
    last: Option<(K, usize)>,
    /// Fallback `(key, scalar)` pairs for rare keys absent from `MergeTable`.
    overflow: Vec<(K, DistinctScalar)>,
    /// Running heap bytes for `overflow` and its scalar payloads.
    overflow_bytes: usize,
}

impl<K: MergeGroupKey> ParallelSlotValuesFold<K> {
    /// Returns heap bytes currently retained by this worker fold.
    fn allocated_bytes(&self) -> usize {
        self.slot_vals_bytes.saturating_add(self.overflow_bytes)
    }
}

/// Deduplicates one partition's `(group_key, val)` chunks and folds every
/// surviving unique pair directly into `table`'s owner-local group states,
/// eliminating intermediate [`LocalGroupCounts`] allocation and post-dedup
/// group re-probing on both direct and serial 64-sub-bucket paths.
///
/// When `total_pairs >= parallel_threshold` and `ctx.max_dedup_threads > 1`,
/// preserves bounded parallel 64-sub-bucket fanout across worker threads,
/// using read-only [`MergeTable::find_slot`] direct-indexed slot folding for
/// rider-populated tables with zero post-dedup `MergeTable` re-probing.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
#[cfg_attr(
    test,
    expect(
        clippy::too_many_arguments,
        reason = "internal fold driver passing chunks, distinct index, merge table, context, reservation, base bytes, parallel threshold, and optional test probe"
    )
)]
fn fold_partition_into_merge_table<K: MergeGroupKey, V: DistinctValue>(
    mut chunks: DistinctPairBuckets<K, V>,
    distinct_idx: usize,
    table: &mut MergeTable<K>,
    ctx: &PartitionMergeContext<'_>,
    table_tracked: &mut TrackedReservation,
    base_bytes: usize,
    parallel_threshold: usize,
    #[cfg(test)] workers_probe: Option<&AtomicUsize>,
) -> DataFusionResult<()> {
    let arena = ctx.arena;
    let hasher = ctx.hasher;
    let memory_pool = ctx.memory_pool;
    let ingest_res = ctx.ingest_res;
    let max_dedup_threads = ctx.max_dedup_threads;
    let cancel = ctx.cancel;
    let collect_values = ctx.mode.is_partial();

    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    if total_pairs == 0 {
        return Ok(());
    }

    let mut dedup_tracked = TrackedReservation::new("FusedDistinct::dedup_fold", memory_pool);

    if total_pairs <= DISTINCT_DIRECT_THRESHOLD {
        let init_cap = total_pairs.min(16_384);
        dedup_tracked.sync_exact(DistinctDedupScratch::<K, V>::estimate_capacity_bytes(
            init_cap,
        ))?;
        let mut dedup = DistinctDedupScratch::with_capacity(init_cap);
        dedup_tracked.sync(dedup.allocated_bytes())?;

        for chunk in chunks.drain(..) {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let freed = chunk
                .capacity()
                .saturating_mul(size_of::<DistinctPair<K, V>>());
            for (i, entry) in chunk.into_iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if dedup.try_insert_pair(entry, arena, &mut dedup_tracked, 0)? {
                    if collect_values {
                        let payload = entry.val.scalar_extra_heap_bytes(arena);
                        if payload > 0 {
                            dedup_tracked
                                .try_grow_to(dedup.allocated_bytes().saturating_add(payload))?;
                        }
                        let scalar = entry.val.to_scalar(arena);
                        if payload > 0 {
                            dedup_tracked.shrink_up_to(payload);
                        }
                        table.try_fold_distinct_value(
                            entry.key,
                            distinct_idx,
                            scalar,
                            ctx.rider_kinds,
                            arena,
                            hasher,
                            table_tracked,
                            base_bytes,
                        )?;
                    } else {
                        table.try_fold_distinct_one(
                            entry.key,
                            distinct_idx,
                            ctx.rider_kinds,
                            arena,
                            hasher,
                            table_tracked,
                            base_bytes,
                        )?;
                    }
                }
            }
            if let Some(p1) = ingest_res {
                p1.release(freed);
            }
        }
        dedup_tracked.sync_exact(0)?;
        return Ok(());
    }

    let use_group_hash_parallel =
        table.len() == 0 && total_pairs >= parallel_threshold && max_dedup_threads > 1;
    let (mut sub_buckets, sb_bytes) = if use_group_hash_parallel {
        // Empty `MergeTable` + parallel folding: scatter by **group hash** so
        // every group belongs to strictly ONE worker thread and is inserted
        // into `MergeTable` exactly once with zero cross-worker re-probing.
        let spec = RadixSplitSpec {
            num_buckets: DISTINCT_SUB_BUCKETS,
            shift: DISTINCT_PARTITIONS.trailing_zeros(),
        };
        let mut accounting = ScatterAccounting {
            tracked: &mut dedup_tracked,
            base_bytes: 0,
            ingest_res,
        };
        scatter_typed_distinct_by_bits(chunks, spec, arena, hasher, &mut accounting, cancel)?
    } else {
        scatter_into_dedup_sub_buckets(chunks, total_pairs, &mut dedup_tracked, ingest_res, cancel)?
    };

    let non_empty_buckets = sub_buckets.iter().filter(|b| !b.is_empty()).count().max(1);
    let num_workers = max_dedup_threads.max(1).min(non_empty_buckets);
    if total_pairs >= parallel_threshold && num_workers > 1 {
        let dedup_ctx = DedupContext {
            arena,
            hasher,
            memory_pool,
            ingest_res,
            max_dedup_threads,
            cancel,
            #[cfg(test)]
            workers_probe,
        };
        if collect_values {
            if table.len() > 0 {
                // Rider-populated `Partial` mode: resolve existing `MergeTable`
                // slots read-only across workers and append directly by `slot`
                // with 0 post-dedup `MergeTable` re-probes.
                let table_ref: &MergeTable<K> = table;
                let results = run_parallel_sub_bucket_dedup(
                    sub_buckets,
                    sb_bytes,
                    dedup_tracked,
                    num_workers,
                    &dedup_ctx,
                    || ParallelSlotValuesFold::<K> {
                        slot_vals: Vec::new(),
                        slot_vals_bytes: 0,
                        last: None,
                        overflow: Vec::new(),
                        overflow_bytes: 0,
                    },
                    |acc, k, v, tr, base_plus_dedup| {
                        let payload = v.scalar_extra_heap_bytes(arena);
                        if let Some((lk, lslot)) = acc.last
                            && lk.eq_key(k, arena)
                        {
                            push_admitted_vec_with(
                                &mut acc.slot_vals,
                                payload,
                                &mut acc.slot_vals_bytes,
                                base_plus_dedup.saturating_add(acc.overflow_bytes),
                                tr,
                                || (lslot, v.to_scalar(arena)),
                            )?;
                            return Ok(acc.allocated_bytes());
                        }
                        if let Some(slot) = table_ref.find_slot(k, arena, hasher) {
                            acc.last = Some((k, slot));
                            push_admitted_vec_with(
                                &mut acc.slot_vals,
                                payload,
                                &mut acc.slot_vals_bytes,
                                base_plus_dedup.saturating_add(acc.overflow_bytes),
                                tr,
                                || (slot, v.to_scalar(arena)),
                            )?;
                            return Ok(acc.allocated_bytes());
                        }
                        push_admitted_vec_with(
                            &mut acc.overflow,
                            payload,
                            &mut acc.overflow_bytes,
                            base_plus_dedup.saturating_add(acc.slot_vals_bytes),
                            tr,
                            || (k, v.to_scalar(arena)),
                        )?;
                        Ok(acc.allocated_bytes())
                    },
                    ParallelSlotValuesFold::allocated_bytes,
                )?;
                for (fold, mut w_tracked) in results {
                    for (slot, scalar) in fold.slot_vals {
                        let payload = scalar.extra_heap_bytes();
                        if payload > 0 {
                            w_tracked.shrink_up_to(payload);
                        }
                        table.try_add_distinct_value(
                            slot,
                            distinct_idx,
                            scalar,
                            table_tracked,
                            base_bytes,
                        )?;
                    }
                    for (k, scalar) in fold.overflow {
                        let payload = scalar.extra_heap_bytes();
                        if payload > 0 {
                            w_tracked.shrink_up_to(payload);
                        }
                        let h = k.hash_key(arena, hasher);
                        let (slot, inserted) = table.try_probe_or_insert(
                            k,
                            h,
                            ctx.rider_kinds,
                            arena,
                            hasher,
                            table_tracked,
                            base_bytes,
                        )?;
                        #[cfg(test)]
                        table.record_post_dedup_probe(inserted);
                        #[cfg(not(test))]
                        let _ = inserted;
                        table.try_add_distinct_value(
                            slot,
                            distinct_idx,
                            scalar,
                            table_tracked,
                            base_bytes,
                        )?;
                    }
                    w_tracked.sync_exact(0)?;
                }
            } else {
                // Empty `MergeTable` (no riders): sub-buckets are partitioned by
                // group hash so every group belongs to strictly ONE worker.
                // `LocalGroupValues` groups interleaved survivors (`A:v1, B:v1,
                // A:v2`) per key so each group inserts into `MergeTable`
                // strictly ONCE (`inserted == true`, 0 re-probes).
                let results = run_parallel_sub_bucket_dedup(
                    sub_buckets,
                    sb_bytes,
                    dedup_tracked,
                    num_workers,
                    &dedup_ctx,
                    LocalGroupValues::<K>::new,
                    |acc, k, v, tr, base_plus_dedup| {
                        let payload = v.scalar_extra_heap_bytes(arena);
                        acc.try_add_value(
                            k,
                            payload,
                            || v.to_scalar(arena),
                            arena,
                            hasher,
                            tr,
                            base_plus_dedup,
                        )?;
                        Ok(acc.allocated_bytes())
                    },
                    LocalGroupValues::allocated_bytes,
                )?;
                for (local_vals, mut w_tracked) in results {
                    for (k, scalars) in local_vals.keys.into_iter().zip(local_vals.values) {
                        let h = k.hash_key(arena, hasher);
                        let (slot, inserted) = table.try_probe_or_insert(
                            k,
                            h,
                            ctx.rider_kinds,
                            arena,
                            hasher,
                            table_tracked,
                            base_bytes,
                        )?;
                        #[cfg(test)]
                        table.record_post_dedup_probe(inserted);
                        #[cfg(not(test))]
                        let _ = inserted;
                        for scalar in scalars {
                            let payload = scalar.extra_heap_bytes();
                            if payload > 0 {
                                w_tracked.shrink_up_to(payload);
                            }
                            table.try_add_distinct_value(
                                slot,
                                distinct_idx,
                                scalar,
                                table_tracked,
                                base_bytes,
                            )?;
                        }
                    }
                    w_tracked.sync_exact(0)?;
                }
            }
        } else if table.len() > 0 {
            // Rider-populated `MergeTable`: probe `&table` read-only across
            // worker threads into sparse `SparseSlotDeltas` (`O(touched_slots)`
            // space and merge time, zero dense `8 * existing_groups` arrays).
            let table_ref: &MergeTable<K> = table;
            let results = run_parallel_sub_bucket_dedup(
                sub_buckets,
                sb_bytes,
                dedup_tracked,
                num_workers,
                &dedup_ctx,
                || ParallelSlotFold {
                    slot_deltas: SparseSlotDeltas::new(),
                    last: None,
                    overflow: LocalGroupCounts::<K>::new(),
                },
                |acc, k, _v, tr, base_plus_dedup| {
                    if let Some((lk, local_idx)) = acc.last
                        && lk.eq_key(k, arena)
                    {
                        acc.slot_deltas.increment_local(local_idx);
                        return Ok(acc.allocated_bytes());
                    }
                    if let Some(slot) = table_ref.find_slot(k, arena, hasher) {
                        let overflow_bytes = acc.overflow.allocated_bytes();
                        let local_idx = acc.slot_deltas.try_add_one(
                            slot,
                            tr,
                            base_plus_dedup.saturating_add(overflow_bytes),
                        )?;
                        acc.last = Some((k, local_idx));
                        return Ok(acc.allocated_bytes());
                    }
                    let delta_bytes = acc.slot_deltas.allocated_bytes();
                    acc.overflow.try_add_one(
                        k,
                        arena,
                        hasher,
                        tr,
                        base_plus_dedup.saturating_add(delta_bytes),
                    )?;
                    Ok(acc.allocated_bytes())
                },
                ParallelSlotFold::allocated_bytes,
            )?;
            for (fold, mut w_tracked) in results {
                #[cfg(test)]
                let mut merged_sparse_entries = 0usize;
                for (slot, delta) in fold.slot_deltas.into_pairs() {
                    table.add_distinct_count(slot, distinct_idx, delta);
                    #[cfg(test)]
                    {
                        merged_sparse_entries += 1;
                    }
                }
                #[cfg(test)]
                SPARSE_SLOT_DELTA_MERGED_ENTRIES
                    .fetch_add(merged_sparse_entries, Ordering::Relaxed);
                fold.overflow.emit_into(cancel, |group_key, delta| {
                    let h = group_key.hash_key(arena, hasher);
                    let (slot, inserted) = table.try_probe_or_insert(
                        group_key,
                        h,
                        ctx.rider_kinds,
                        arena,
                        hasher,
                        table_tracked,
                        base_bytes,
                    )?;
                    #[cfg(test)]
                    table.record_post_dedup_probe(inserted);
                    #[cfg(not(test))]
                    let _ = inserted;
                    table.add_distinct_count(slot, distinct_idx, delta);
                    Ok(())
                })?;
                w_tracked.sync_exact(0)?;
            }
        } else {
            // Empty `MergeTable` (no riders): sub-buckets were scattered by
            // group hash so every group belongs to strictly ONE worker thread
            // and inserts into `MergeTable` exactly once (`inserted == true`,
            // zero cross-worker re-probing).
            let results = run_parallel_sub_bucket_dedup(
                sub_buckets,
                sb_bytes,
                dedup_tracked,
                num_workers,
                &dedup_ctx,
                LocalGroupCounts::<K>::new,
                |acc, k, _v, tr, base_plus_dedup| {
                    acc.try_add_one(k, arena, hasher, tr, base_plus_dedup)?;
                    Ok(acc.allocated_bytes())
                },
                LocalGroupCounts::allocated_bytes,
            )?;
            for (local_counts, mut w_tracked) in results {
                local_counts.emit_into(cancel, |group_key, delta| {
                    let h = group_key.hash_key(arena, hasher);
                    let (slot, inserted) = table.try_probe_or_insert(
                        group_key,
                        h,
                        ctx.rider_kinds,
                        arena,
                        hasher,
                        table_tracked,
                        base_bytes,
                    )?;
                    #[cfg(test)]
                    table.record_post_dedup_probe(inserted);
                    #[cfg(not(test))]
                    let _ = inserted;
                    table.add_distinct_count(slot, distinct_idx, delta);
                    Ok(())
                })?;
                w_tracked.sync_exact(0)?;
            }
        }
        return Ok(());
    }

    let mut remaining_sb_bytes = sb_bytes;
    let mut dedup = DistinctDedupScratch::new();
    for bucket in sub_buckets.drain(..) {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let bucket_cap_bytes = bucket
            .capacity()
            .saturating_mul(size_of::<DistinctPair<K, V>>());
        if bucket.is_empty() {
            drop(bucket);
            remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
            dedup_tracked.sync(remaining_sb_bytes.saturating_add(dedup.allocated_bytes()))?;
            continue;
        }
        dedup.dedup_bucket_with(
            &bucket,
            arena,
            &mut dedup_tracked,
            remaining_sb_bytes,
            0,
            cancel,
            |k, v, tr, base_plus_dedup| {
                if collect_values {
                    let payload = v.scalar_extra_heap_bytes(arena);
                    if payload > 0 {
                        tr.try_grow_to(base_plus_dedup.saturating_add(payload))?;
                    }
                    let scalar = v.to_scalar(arena);
                    if payload > 0 {
                        tr.shrink_up_to(payload);
                    }
                    table.try_fold_distinct_value(
                        k,
                        distinct_idx,
                        scalar,
                        ctx.rider_kinds,
                        arena,
                        hasher,
                        table_tracked,
                        base_bytes,
                    )?;
                } else {
                    table.try_fold_distinct_one(
                        k,
                        distinct_idx,
                        ctx.rider_kinds,
                        arena,
                        hasher,
                        table_tracked,
                        base_bytes,
                    )?;
                }
                Ok(0)
            },
        )?;
        drop(bucket);
        remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
        dedup_tracked.sync(remaining_sb_bytes.saturating_add(dedup.allocated_bytes()))?;
    }
    dedup_tracked.sync_exact(0)?;
    Ok(())
}

/// Deduplicates partition chunks and emits batched per-group unique counts.
///
/// For large partitions (`>= DISTINCT_PARALLEL_THRESHOLD` pairs) with
/// `ctx.max_dedup_threads > 1`, fans out 64-sub-bucket deduplication across
/// `ctx.max_dedup_threads` worker threads bounded only by non-empty sub-bucket
/// work.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
fn dedup_partition_counts<K: MergeGroupKey, V: DistinctValue>(
    mut chunks: DistinctPairBuckets<K, V>,
    ctx: &DedupContext<'_>,
    mut on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let arena = ctx.arena;
    let hasher = ctx.hasher;
    let memory_pool = ctx.memory_pool;
    let ingest_res = ctx.ingest_res;
    let max_dedup_threads = ctx.max_dedup_threads;
    let cancel = ctx.cancel;
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    if total_pairs == 0 {
        return Ok(());
    }

    let mut tracked = TrackedReservation::new("FusedDistinct::dedup", memory_pool);

    if total_pairs <= DISTINCT_DIRECT_THRESHOLD {
        let init_cap = total_pairs.min(16_384);
        tracked.sync_exact(DistinctDedupScratch::<K, V>::estimate_capacity_bytes(
            init_cap,
        ))?;
        let mut dedup = DistinctDedupScratch::with_capacity(init_cap);
        let mut local_counts = LocalGroupCounts::new();
        tracked.sync(dedup.allocated_bytes())?;

        for chunk in chunks.drain(..) {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let freed = chunk
                .capacity()
                .saturating_mul(size_of::<DistinctPair<K, V>>());
            for (i, entry) in chunk.into_iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let counts_bytes = local_counts.allocated_bytes();
                if dedup.try_insert_pair(entry, arena, &mut tracked, counts_bytes)? {
                    let dedup_bytes = dedup.allocated_bytes();
                    local_counts.try_add_one(
                        entry.key,
                        arena,
                        hasher,
                        &mut tracked,
                        dedup_bytes,
                    )?;
                }
            }
            if let Some(p1) = ingest_res {
                p1.release(freed);
            }
        }
        local_counts.emit_into(cancel, on_unique_count)?;
        tracked.sync_exact(0)?;
        return Ok(());
    }

    let (mut sub_buckets, sb_bytes) =
        scatter_into_dedup_sub_buckets(chunks, total_pairs, &mut tracked, ingest_res, cancel)?;

    let non_empty_buckets = sub_buckets.iter().filter(|b| !b.is_empty()).count().max(1);
    let num_workers = max_dedup_threads.max(1).min(non_empty_buckets);
    if total_pairs >= DISTINCT_PARALLEL_THRESHOLD && num_workers > 1 {
        let results = run_parallel_sub_bucket_dedup(
            sub_buckets,
            sb_bytes,
            tracked,
            num_workers,
            ctx,
            LocalGroupCounts::<K>::new,
            |acc, k, _v, tracked, base_plus_dedup| {
                acc.try_add_one(k, arena, hasher, tracked, base_plus_dedup)?;
                Ok(acc.allocated_bytes())
            },
            LocalGroupCounts::allocated_bytes,
        )?;
        for (local_counts, mut w_tracked) in results {
            local_counts.emit_into(cancel, &mut on_unique_count)?;
            w_tracked.sync_exact(0)?;
        }
        return Ok(());
    }

    let mut remaining_sb_bytes = sb_bytes;
    let mut dedup = DistinctDedupScratch::new();
    let mut local_counts = LocalGroupCounts::new();
    for bucket in sub_buckets.drain(..) {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let bucket_cap_bytes = bucket
            .capacity()
            .saturating_mul(size_of::<DistinctPair<K, V>>());
        if bucket.is_empty() {
            drop(bucket);
            remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
            tracked.sync(
                remaining_sb_bytes
                    .saturating_add(dedup.allocated_bytes())
                    .saturating_add(local_counts.allocated_bytes()),
            )?;
            continue;
        }
        dedup.dedup_bucket_with(
            &bucket,
            arena,
            &mut tracked,
            remaining_sb_bytes,
            local_counts.allocated_bytes(),
            cancel,
            |k, _v, tr, base_plus_dedup| {
                local_counts.try_add_one(k, arena, hasher, tr, base_plus_dedup)?;
                Ok(local_counts.allocated_bytes())
            },
        )?;
        drop(bucket);
        remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
        tracked.sync(
            remaining_sb_bytes
                .saturating_add(dedup.allocated_bytes())
                .saturating_add(local_counts.allocated_bytes()),
        )?;
    }
    local_counts.emit_into(cancel, on_unique_count)?;
    tracked.sync_exact(0)?;
    Ok(())
}

/// Pre-admits any `Vec<T>` doubling growth plus `extra_bytes` against `res`
/// BEFORE constructing and pushing `build()`, then updates `tracked_bytes`
/// with the exact observed capacity growth plus `extra_bytes`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` cannot admit the
/// upcoming push before `build()` allocates or `vec` grows.
#[inline]
fn push_admitted_vec_with<T>(
    vec: &mut Vec<T>,
    extra_bytes: usize,
    tracked_bytes: &mut usize,
    base_bytes: usize,
    res: &mut TrackedReservation,
    build: impl FnOnce() -> T,
) -> DataFusionResult<()> {
    let next_cap_growth = if vec.len() == vec.capacity() {
        vec.capacity()
            .saturating_mul(2)
            .max(4)
            .saturating_sub(vec.capacity())
    } else {
        0
    };
    let est_bytes = (*tracked_bytes)
        .saturating_add(next_cap_growth.saturating_mul(size_of::<T>()))
        .saturating_add(extra_bytes);
    res.try_grow_to(base_bytes.saturating_add(est_bytes))?;
    let item = build();
    let cap_before = vec.capacity();
    vec.push(item);
    let cap_growth = vec.capacity().saturating_sub(cap_before);
    *tracked_bytes = (*tracked_bytes)
        .saturating_add(cap_growth.saturating_mul(size_of::<T>()))
        .saturating_add(extra_bytes);
    Ok(())
}

/// Deduplicates partition chunks and emits each unique `(group_key, scalar)`
/// pair for `Partial` state construction, sharing the bounded parallel
/// 64-sub-bucket dedup fanout when `total_pairs >= DISTINCT_PARALLEL_THRESHOLD`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
fn dedup_partition_values<K: MergeGroupKey, V: DistinctValue>(
    mut chunks: DistinctPairBuckets<K, V>,
    ctx: &DedupContext<'_>,
    mut on_unique_value: impl FnMut(K, DistinctScalar) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let arena = ctx.arena;
    let memory_pool = ctx.memory_pool;
    let ingest_res = ctx.ingest_res;
    let max_dedup_threads = ctx.max_dedup_threads;
    let cancel = ctx.cancel;
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    if total_pairs == 0 {
        return Ok(());
    }

    let mut tracked = TrackedReservation::new("FusedDistinct::dedup_partial", memory_pool);

    if total_pairs <= DISTINCT_DIRECT_THRESHOLD {
        let init_cap = total_pairs.min(16_384);
        tracked.sync_exact(DistinctDedupScratch::<K, V>::estimate_capacity_bytes(
            init_cap,
        ))?;
        let mut dedup = DistinctDedupScratch::with_capacity(init_cap);
        tracked.sync(dedup.allocated_bytes())?;

        for chunk in chunks.drain(..) {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let freed = chunk
                .capacity()
                .saturating_mul(size_of::<DistinctPair<K, V>>());
            for (i, entry) in chunk.into_iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if dedup.try_insert_pair(entry, arena, &mut tracked, 0)? {
                    let cur_alloc = dedup.allocated_bytes();
                    let payload = entry.val.scalar_extra_heap_bytes(arena);
                    if payload > 0 {
                        tracked.try_grow_to(cur_alloc.saturating_add(payload))?;
                    }
                    let scalar = entry.val.to_scalar(arena);
                    // Transfer payload ownership to the destination reservation before handoff.
                    if payload > 0 {
                        tracked.shrink_up_to(payload);
                    }
                    on_unique_value(entry.key, scalar)?;
                }
            }
            if let Some(p1) = ingest_res {
                p1.release(freed);
            }
        }
        tracked.sync_exact(0)?;
        return Ok(());
    }

    let (mut sub_buckets, sb_bytes) =
        scatter_into_dedup_sub_buckets(chunks, total_pairs, &mut tracked, ingest_res, cancel)?;

    let non_empty_buckets = sub_buckets.iter().filter(|b| !b.is_empty()).count().max(1);
    let num_workers = max_dedup_threads.max(1).min(non_empty_buckets);
    if total_pairs >= DISTINCT_PARALLEL_THRESHOLD && num_workers > 1 {
        let results = run_parallel_sub_bucket_dedup(
            sub_buckets,
            sb_bytes,
            tracked,
            num_workers,
            ctx,
            || (Vec::<(K, DistinctScalar)>::new(), 0usize),
            |acc, k, v, tracked, base_plus_dedup| {
                let payload = v.scalar_extra_heap_bytes(arena);
                push_admitted_vec_with(
                    &mut acc.0,
                    payload,
                    &mut acc.1,
                    base_plus_dedup,
                    tracked,
                    || (k, v.to_scalar(arena)),
                )?;
                Ok(acc.1)
            },
            |acc| acc.1,
        )?;
        for ((vals, _), mut w_tracked) in results {
            for (k, scalar) in vals {
                // Transfer byte-payload reservation ownership with the moved
                // scalar so the destination does not double-charge it while
                // keeping `vals`'s own vector backing charged until drop.
                let payload = scalar.extra_heap_bytes();
                if payload > 0 {
                    w_tracked.shrink_up_to(payload);
                }
                on_unique_value(k, scalar)?;
            }
            w_tracked.sync_exact(0)?;
        }
        return Ok(());
    }

    let mut remaining_sb_bytes = sb_bytes;
    let mut dedup = DistinctDedupScratch::new();
    for bucket in sub_buckets.drain(..) {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let bucket_cap_bytes = bucket
            .capacity()
            .saturating_mul(size_of::<DistinctPair<K, V>>());
        if bucket.is_empty() {
            drop(bucket);
            remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
            tracked.sync(remaining_sb_bytes.saturating_add(dedup.allocated_bytes()))?;
            continue;
        }
        dedup.dedup_bucket_with(
            &bucket,
            arena,
            &mut tracked,
            remaining_sb_bytes,
            0,
            cancel,
            |k, v, tr, base_plus_dedup| {
                let payload = v.scalar_extra_heap_bytes(arena);
                if payload > 0 {
                    tr.try_grow_to(base_plus_dedup.saturating_add(payload))?;
                }
                let scalar = v.to_scalar(arena);
                if payload > 0 {
                    tr.shrink_up_to(payload);
                }
                on_unique_value(k, scalar)?;
                Ok(0)
            },
        )?;
        drop(bucket);
        remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
        tracked.sync(remaining_sb_bytes.saturating_add(dedup.allocated_bytes()))?;
    }
    tracked.sync_exact(0)?;
    Ok(())
}

/// Scatters high-cardinality distinct chunks into 64 L2-resident sub-buckets
/// using a 2-pass exact-count scatter over each entry's carried canonical
/// `pair_hash` (zero hash recomputation) so every sub-bucket is allocated once
/// at its exact final capacity while stream-freeing drained ingest chunks.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
fn scatter_into_dedup_sub_buckets<K: MergeGroupKey, V: DistinctValue>(
    mut chunks: DistinctPairBuckets<K, V>,
    total_pairs: usize,
    tracked: &mut TrackedReservation,
    ingest_res: Option<&IngestReservationPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(DistinctPairBuckets<K, V>, usize)> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let mut counts = [0usize; DISTINCT_SUB_BUCKETS];
    let sb_shift = DISTINCT_PARTITIONS.trailing_zeros();
    let sb_mask = (DISTINCT_SUB_BUCKETS - 1) as u64;
    #[cfg(test)]
    let mut visited = 0usize;
    for chunk in &chunks {
        for slice in chunk.chunks(4_096) {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            for entry in slice {
                let sb = usize::try_from((entry.pair_hash >> sb_shift) & sb_mask)
                    .expect("sub-bucket index fits in usize");
                counts[sb] += 1;
                #[cfg(test)]
                {
                    visited += 1;
                }
            }
        }
    }
    #[cfg(test)]
    SECOND_SCATTER_INPUT_RECORDS.fetch_add(visited, Ordering::Relaxed);

    let est_sb_bytes = total_pairs.saturating_mul(size_of::<DistinctPair<K, V>>());
    tracked.sync_exact(est_sb_bytes)?;
    let mut sub_buckets: DistinctPairBuckets<K, V> = counts
        .into_iter()
        .map(|cnt| {
            if cnt > 0 {
                Vec::with_capacity(cnt)
            } else {
                Vec::new()
            }
        })
        .collect();
    let sb_bytes: usize = sub_buckets
        .iter()
        .map(|b| b.capacity().saturating_mul(size_of::<DistinctPair<K, V>>()))
        .sum();
    tracked.sync(sb_bytes)?;

    for chunk in chunks.drain(..) {
        let freed = chunk
            .capacity()
            .saturating_mul(size_of::<DistinctPair<K, V>>());
        for slice in chunk.chunks(4_096) {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            for &entry in slice {
                let sb = usize::try_from((entry.pair_hash >> sb_shift) & sb_mask)
                    .expect("sub-bucket index fits in usize");
                debug_assert!(sub_buckets[sb].len() < sub_buckets[sb].capacity());
                sub_buckets[sb].push(entry);
            }
        }
        drop(chunk);
        if let Some(p1) = ingest_res {
            p1.release(freed);
        }
        tracked.sync(sb_bytes)?;
    }
    tracked.sync_exact(sb_bytes)?;
    Ok((sub_buckets, sb_bytes))
}

/// Computes the combined 64-bit hash of `(group_key, distinct_val)`.
#[cfg(test)]
#[inline]
fn pair_hash<K: MergeGroupKey, V: DistinctValue>(
    k: K,
    v: V,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) -> u64 {
    let kh = k.hash_key(arena, hasher);
    let vh = v.hash_val(arena, hasher);
    combine_pair_hash(kh, vh)
}

/// Radix-scattered distinct [`DistinctPair<K, V>`] buckets.
type DistinctPairBuckets<K, V> = Vec<Vec<DistinctPair<K, V>>>;

/// Stack-resident histogram width for 2-pass exact-count radix scatter,
/// covering all standard 32-way and 64-way fanouts without heap allocation.
const DISTINCT_SCATTER_STACK_HIST_MAX: usize = 64;

/// Slice width for stack-resident in-place bucket permutation inside
/// [`scatter_typed_distinct_by_bits`], matching [`DISTINCT_BLOCK_CAP`] so
/// every standard ingest block is permuted in one L2-resident pass with zero
/// heap routing allocation.
const DISTINCT_SCATTER_SLICE_LEN: usize = DISTINCT_BLOCK_CAP;

/// Number of per-slice `[u16; 64]` histograms held on the stack before
/// spilling to a tiny pre-admitted heap `Vec` (`64 * 8,192 = 524,288` pairs
/// with `0` bytes of heap routing metadata).
const DISTINCT_SCATTER_STACK_SLICES: usize = 64;

/// In-place counting-sort (American-flag-sort) permutation of `slice` by
/// `slice_buckets[0..slice.len()]` into contiguous `0..num_buckets` runs using
/// only stack cursors and zero heap allocation.
///
/// # Panics
///
/// Panics if `num_buckets > DISTINCT_SCATTER_STACK_HIST_MAX`, if
/// `slice_buckets.len() < slice.len()`, or if the sum of
/// `slice_counts[..num_buckets]` disagrees with `slice.len()`.
#[inline]
fn permute_slice_by_buckets_in_place<T>(
    slice: &mut [T],
    slice_buckets: &mut [u8],
    slice_counts: &[u16; DISTINCT_SCATTER_STACK_HIST_MAX],
    num_buckets: usize,
) {
    let mut ends = [0usize; DISTINCT_SCATTER_STACK_HIST_MAX];
    let mut cursors = [0usize; DISTINCT_SCATTER_STACK_HIST_MAX];
    let mut off = 0usize;
    for b in 0..num_buckets {
        cursors[b] = off;
        off += usize::from(slice_counts[b]);
        ends[b] = off;
    }
    for b in 0..num_buckets {
        while cursors[b] < ends[b] {
            let cur = cursors[b];
            let target_b = usize::from(slice_buckets[cur]);
            if target_b == b {
                cursors[b] += 1;
            } else {
                let dst = cursors[target_b];
                cursors[target_b] += 1;
                slice.swap(cur, dst);
                slice_buckets.swap(cur, dst);
            }
        }
    }
}

/// Scatters typed `(group_key, val)` chunks into `spec.num_buckets` power-of-two
/// radix buckets by `(group_hash >> spec.shift) & (num_buckets - 1)` using a
/// 2-pass exact-count scatter so destination buckets are allocated once at
/// exact capacity with zero exponential `Vec` doubling churn.
///
/// Computes each record's group hash strictly ONCE during Pass 1 and permutes
/// each `<= 8,192`-element slice in place into contiguous bucket runs (using
/// stack-resident scratch for standard `<= 64`-bucket fanouts, or a pre-admitted
/// routing buffer for `> 64`-bucket fanouts), so Pass 2 bulk-copies runs with
/// `0` group-hash evaluations and `1.0x` peak payload reservation.
///
/// When a single input chunk is skewed into one bucket (`100%`), ownership is
/// transferred with zero allocation and zero element copies; when a single
/// chunk is `>= 75%` concentrated in one dominant bucket (common on recursive
/// splits of heavy-hitter group keys), the dominant bucket is compacted in
/// place while only the remaining minority pairs allocate fresh buffers.
///
/// Strictly pre-admits destination bytes against `accounting.tracked` BEFORE
/// allocating and polls `cancel` every 4,096 pairs.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if destination admission
/// exceeds `accounting.tracked`, or [`DataFusionError::Execution`] on
/// cancellation.
fn scatter_typed_distinct_by_bits<K: MergeGroupKey, V: DistinctValue>(
    mut chunks: DistinctPairBuckets<K, V>,
    spec: RadixSplitSpec,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    accounting: &mut ScatterAccounting<'_>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(DistinctPairBuckets<K, V>, usize)> {
    debug_assert!(spec.num_buckets.is_power_of_two());
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    if total_pairs == 0 {
        for chunk in chunks.drain(..) {
            let freed = chunk
                .capacity()
                .saturating_mul(size_of::<DistinctPair<K, V>>());
            drop(chunk);
            accounting.release_drained(freed);
        }
        accounting.sync_with(0)?;
        return Ok(((0..spec.num_buckets).map(|_| Vec::new()).collect(), 0));
    }

    if spec.num_buckets <= DISTINCT_SCATTER_STACK_HIST_MAX {
        return scatter_typed_distinct_by_bits_in_place_runs(
            chunks,
            total_pairs,
            spec,
            arena,
            hasher,
            accounting,
            cancel,
        );
    }

    // Wide fanout fallback (`spec.num_buckets > 64`): store resolved bucket
    // indices in a pre-admitted `Vec<usize>` so Pass 2 still performs 0 hashes.
    let est_routing_bytes = total_pairs.saturating_mul(size_of::<usize>());
    accounting.try_grow_with(est_routing_bytes)?;
    let mut routing: Vec<usize> = Vec::with_capacity(total_pairs);
    let routing_bytes = routing.capacity().saturating_mul(size_of::<usize>());
    accounting.try_grow_with(routing_bytes)?;

    let mut counts = vec![0usize; spec.num_buckets];
    #[cfg(test)]
    let mut hash_evals = 0usize;
    for chunk in &chunks {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        for (i, entry) in chunk.iter().enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let h = entry.key.hash_key(arena, hasher);
            #[cfg(test)]
            {
                hash_evals += 1;
            }
            let b = spec.bucket_for_hash(h);
            counts[b] += 1;
            routing.push(b);
        }
    }
    #[cfg(test)]
    {
        SCATTER_HISTOGRAM_GROUP_HASH_EVALS.fetch_add(hash_evals, Ordering::Relaxed);
        SECOND_SCATTER_INPUT_RECORDS.fetch_add(hash_evals, Ordering::Relaxed);
    }

    let est_bucket_bytes = total_pairs.saturating_mul(size_of::<DistinctPair<K, V>>());
    accounting.sync_with(routing_bytes.saturating_add(est_bucket_bytes))?;
    let mut buckets: DistinctPairBuckets<K, V> = counts
        .iter()
        .map(|&cnt| {
            if cnt > 0 {
                Vec::with_capacity(cnt)
            } else {
                Vec::new()
            }
        })
        .collect();
    let bucket_bytes: usize = buckets
        .iter()
        .map(|b| b.capacity().saturating_mul(size_of::<DistinctPair<K, V>>()))
        .sum();
    accounting.sync_with(routing_bytes.saturating_add(bucket_bytes))?;

    let mut route_idx = 0usize;
    for chunk in chunks.drain(..) {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let freed = chunk
            .capacity()
            .saturating_mul(size_of::<DistinctPair<K, V>>());
        for (i, entry) in chunk.into_iter().enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let b = routing[route_idx];
            route_idx += 1;
            debug_assert!(buckets[b].len() < buckets[b].capacity());
            buckets[b].push(entry);
        }
        accounting.release_drained(freed);
        accounting.sync_with(routing_bytes.saturating_add(bucket_bytes))?;
    }
    #[cfg(test)]
    SCATTER_ROUTED_RECORDS.fetch_add(route_idx, Ordering::Relaxed);
    drop(routing);
    accounting.sync_with(bucket_bytes)?;
    Ok((buckets, bucket_bytes))
}

/// Standard `<= 64`-bucket single-hash 2-pass exact scatter: Pass 1 hashes
/// each record once and permutes each `<= 8,192`-element slice in place into
/// contiguous bucket runs; Pass 2 bulk-copies runs with zero hash evaluations
/// and `1.0x` peak payload memory.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if destination admission
/// exceeds `accounting.tracked`, or [`DataFusionError::Execution`] on
/// cancellation.
///
/// # Panics
///
/// Panics if `spec.num_buckets > DISTINCT_SCATTER_STACK_HIST_MAX`.
fn scatter_typed_distinct_by_bits_in_place_runs<K: MergeGroupKey, V: DistinctValue>(
    mut chunks: DistinctPairBuckets<K, V>,
    total_pairs: usize,
    spec: RadixSplitSpec,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    accounting: &mut ScatterAccounting<'_>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(DistinctPairBuckets<K, V>, usize)> {
    let total_slices: usize = chunks
        .iter()
        .map(|c| c.len().div_ceil(DISTINCT_SCATTER_SLICE_LEN))
        .sum();
    let use_heap_slices = total_slices > DISTINCT_SCATTER_STACK_SLICES;
    let mut stack_slice_counts =
        [[0u16; DISTINCT_SCATTER_STACK_HIST_MAX]; DISTINCT_SCATTER_STACK_SLICES];
    let mut heap_slice_counts: Vec<[u16; DISTINCT_SCATTER_STACK_HIST_MAX]> = if use_heap_slices {
        let est_meta =
            total_slices.saturating_mul(size_of::<[u16; DISTINCT_SCATTER_STACK_HIST_MAX]>());
        accounting.try_grow_with(est_meta)?;
        Vec::with_capacity(total_slices)
    } else {
        Vec::new()
    };
    let meta_bytes = heap_slice_counts
        .capacity()
        .saturating_mul(size_of::<[u16; DISTINCT_SCATTER_STACK_HIST_MAX]>());
    if meta_bytes > 0 {
        accounting.try_grow_with(meta_bytes)?;
    }

    let mut counts = [0usize; DISTINCT_SCATTER_STACK_HIST_MAX];
    let mut slice_buckets = [0u8; DISTINCT_SCATTER_SLICE_LEN];
    let mut slice_idx = 0usize;
    #[cfg(test)]
    let mut hash_evals = 0usize;

    for chunk in &mut chunks {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        for slice in chunk.chunks_mut(DISTINCT_SCATTER_SLICE_LEN) {
            let mut local_counts = [0u16; DISTINCT_SCATTER_STACK_HIST_MAX];
            let mut max_local = 0u16;
            for (i, entry) in slice.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let h = entry.key.hash_key(arena, hasher);
                #[cfg(test)]
                {
                    hash_evals += 1;
                }
                let b = spec.bucket_for_hash(h);
                slice_buckets[i] = u8::try_from(b).expect("bucket index fits in u8");
                local_counts[b] += 1;
                if local_counts[b] > max_local {
                    max_local = local_counts[b];
                }
                counts[b] += 1;
            }
            if usize::from(max_local) < slice.len() {
                permute_slice_by_buckets_in_place(
                    slice,
                    &mut slice_buckets[..slice.len()],
                    &local_counts,
                    spec.num_buckets,
                );
            }
            if use_heap_slices {
                heap_slice_counts.push(local_counts);
            } else {
                stack_slice_counts[slice_idx] = local_counts;
            }
            slice_idx += 1;
        }
    }
    #[cfg(test)]
    {
        SCATTER_HISTOGRAM_GROUP_HASH_EVALS.fetch_add(hash_evals, Ordering::Relaxed);
        SECOND_SCATTER_INPUT_RECORDS.fetch_add(hash_evals, Ordering::Relaxed);
    }

    let slice_counts_ref: &[[u16; DISTINCT_SCATTER_STACK_HIST_MAX]] = if use_heap_slices {
        &heap_slice_counts
    } else {
        &stack_slice_counts[..slice_idx]
    };

    // Fast paths for a single input chunk (always the case on recursive radix
    // splits at depth >= 1): avoid re-allocating and copying a dominant skewed
    // heavy-hitter bucket.
    if chunks.len() == 1 {
        let (mut max_b, mut max_count) = (0usize, 0usize);
        for (b, &cnt) in counts[..spec.num_buckets].iter().enumerate() {
            if cnt > max_count {
                max_b = b;
                max_count = cnt;
            }
        }
        let chunk_bytes = chunks[0]
            .capacity()
            .saturating_mul(size_of::<DistinctPair<K, V>>());

        if max_count == total_pairs {
            drop(heap_slice_counts);
            // Transfer the existing `chunk_bytes` charge out of the input
            // owner before syncing the destination so we never double-charge
            // the retained buffer (`0` genuinely new bytes allocated).
            accounting.release_drained(chunk_bytes);
            accounting.sync_with(chunk_bytes)?;
            let chunk = chunks.pop().expect("single chunk verified");
            #[cfg(test)]
            SCATTER_ROUTED_RECORDS.fetch_add(chunk.len(), Ordering::Relaxed);
            let mut buckets: DistinctPairBuckets<K, V> =
                (0..spec.num_buckets).map(|_| Vec::new()).collect();
            buckets[max_b] = chunk;
            return Ok((buckets, chunk_bytes));
        }

        if max_count >= (total_pairs / 4).saturating_mul(3) {
            let other_pairs = total_pairs.saturating_sub(max_count);
            let other_bytes = other_pairs.saturating_mul(size_of::<DistinctPair<K, V>>());
            // Transfer the retained dominant `chunk_bytes` charge first so we
            // pre-admit only genuinely new storage (`meta_bytes + other_bytes`)
            // without double-charging `chunk_bytes`.
            accounting.release_drained(chunk_bytes);
            accounting.try_grow_with(
                meta_bytes
                    .saturating_add(chunk_bytes)
                    .saturating_add(other_bytes),
            )?;

            let mut buckets: DistinctPairBuckets<K, V> = counts[..spec.num_buckets]
                .iter()
                .enumerate()
                .map(|(b, &cnt)| {
                    if b == max_b || cnt == 0 {
                        Vec::new()
                    } else {
                        Vec::with_capacity(cnt)
                    }
                })
                .collect();
            let actual_other_bytes: usize = buckets
                .iter()
                .map(|b| b.capacity().saturating_mul(size_of::<DistinctPair<K, V>>()))
                .sum();
            let actual_total_bytes = chunk_bytes.saturating_add(actual_other_bytes);
            accounting.try_grow_with(meta_bytes.saturating_add(actual_total_bytes))?;

            let mut chunk = chunks.pop().expect("single chunk verified");
            let mut write_idx = 0usize;
            let mut slice_start = 0usize;
            #[cfg(test)]
            let mut routed = 0usize;
            for sc in slice_counts_ref {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let mut off = slice_start;
                for (b, &cnt_u16) in sc[..spec.num_buckets].iter().enumerate() {
                    let cnt = usize::from(cnt_u16);
                    if cnt == 0 {
                        continue;
                    }
                    if b == max_b {
                        if write_idx != off {
                            chunk.copy_within(off..off + cnt, write_idx);
                        }
                        write_idx += cnt;
                    } else {
                        debug_assert!(buckets[b].len() + cnt <= buckets[b].capacity());
                        buckets[b].extend_from_slice(&chunk[off..off + cnt]);
                    }
                    #[cfg(test)]
                    {
                        routed += cnt;
                    }
                    off += cnt;
                }
                slice_start = off;
            }
            #[cfg(test)]
            SCATTER_ROUTED_RECORDS.fetch_add(routed, Ordering::Relaxed);
            drop(heap_slice_counts);
            chunk.truncate(write_idx);
            buckets[max_b] = chunk;
            accounting.sync_with(actual_total_bytes)?;
            return Ok((buckets, actual_total_bytes));
        }
    }

    // General path: pre-admit exact total capacity once, allocate each
    // non-empty bucket at its exact size (0 bytes for empty buckets), and
    // bulk-copy contiguous bucket runs with 0 hash evaluations.
    let est_bucket_bytes = total_pairs.saturating_mul(size_of::<DistinctPair<K, V>>());
    accounting.sync_with(meta_bytes.saturating_add(est_bucket_bytes))?;
    let mut buckets: DistinctPairBuckets<K, V> = counts[..spec.num_buckets]
        .iter()
        .map(|&cnt| {
            if cnt > 0 {
                Vec::with_capacity(cnt)
            } else {
                Vec::new()
            }
        })
        .collect();
    let bucket_bytes: usize = buckets
        .iter()
        .map(|b| b.capacity().saturating_mul(size_of::<DistinctPair<K, V>>()))
        .sum();
    accounting.sync_with(meta_bytes.saturating_add(bucket_bytes))?;

    let mut cur_slice = 0usize;
    #[cfg(test)]
    let mut routed = 0usize;
    for chunk in chunks.drain(..) {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let freed = chunk
            .capacity()
            .saturating_mul(size_of::<DistinctPair<K, V>>());
        for slice in chunk.chunks(DISTINCT_SCATTER_SLICE_LEN) {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let sc = &slice_counts_ref[cur_slice];
            cur_slice += 1;
            let mut off = 0usize;
            for (b, &cnt_u16) in sc[..spec.num_buckets].iter().enumerate() {
                let cnt = usize::from(cnt_u16);
                if cnt == 0 {
                    continue;
                }
                debug_assert!(buckets[b].len() + cnt <= buckets[b].capacity());
                buckets[b].extend_from_slice(&slice[off..off + cnt]);
                #[cfg(test)]
                {
                    routed += cnt;
                }
                off += cnt;
            }
        }
        drop(chunk);
        accounting.release_drained(freed);
        accounting.sync_with(meta_bytes.saturating_add(bucket_bytes))?;
    }
    #[cfg(test)]
    SCATTER_ROUTED_RECORDS.fetch_add(routed, Ordering::Relaxed);
    drop(heap_slice_counts);
    accounting.sync_with(bucket_bytes)?;
    Ok((buckets, bucket_bytes))
}

/// Column binding for one `COUNT(DISTINCT col)` aggregate in [`FusedDistinctSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DistinctColSpec {
    /// Column index in the input [`RecordBatch`].
    pub(crate) col_idx: usize,
    /// Logical Arrow data type of the distinct column (after unwrapping dictionary).
    pub(crate) data_type: DataType,
    /// Native physical value representation.
    pub(crate) val_kind: DistinctValKind,
}

/// Column binding for one ordinary rider aggregate in [`FusedDistinctSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RiderColSpec {
    /// Input column index in the [`RecordBatch`], or `None` for `COUNT(*)`.
    pub(crate) col_idx: Option<usize>,
    /// Ordinary rider aggregate kind (`SUM`, `COUNT(*)`, `COUNT(col)`, `AVG`, `MIN`, `MAX`).
    pub(crate) kind: RiderKind,
}

/// Immutable specification for a fused `COUNT(DISTINCT)` + ordinary rider
/// aggregation over Arrow [`RecordBatch`]es.
#[derive(Debug, Clone)]
pub(crate) struct FusedDistinctSpec {
    /// Optional group key column index and logical Arrow data type (`None` = global).
    pub(crate) group_col: Option<(usize, DataType)>,
    /// Ordered `COUNT(DISTINCT)` column specifications.
    pub(crate) distincts: Vec<DistinctColSpec>,
    /// Ordered ordinary rider specifications.
    pub(crate) riders: Vec<RiderColSpec>,
    /// Emission mode (`Single`, `Partial`, or `Final`).
    pub(crate) output_mode: AggregateOutputMode,
}

/// Returns `true` when a group column of Arrow type `dt` maps to compact
/// [`Int64GroupKey`] without string/binary or `UInt64` storage.
#[inline]
fn is_int64_group_type(dt: &DataType) -> bool {
    let logical = match dt {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    };
    matches!(
        logical,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
    )
}

/// Typed per-distinct-aggregate stream wrapper generic over [`MergeGroupKey`]
/// (`()`, [`Int64GroupKey`], or [`FusedGroupKey`]).
enum TypedDistinctStream<K: MergeGroupKey> {
    /// 32-bit signed integer distinct stream.
    I32(DistinctWorkerStream<K, i32>),
    /// 64-bit signed integer distinct stream.
    I64(DistinctWorkerStream<K, i64>),
    /// 64-bit unsigned integer distinct stream.
    U64(DistinctWorkerStream<K, u64>),
    /// Arena-backed byte-slice distinct stream.
    Bytes(DistinctWorkerStream<K, ArenaStr>),
}

impl<K: MergeGroupKey> TypedDistinctStream<K> {
    /// Creates an empty typed distinct stream for `val_kind`.
    fn new(val_kind: DistinctValKind, is_global: bool) -> Self {
        match val_kind {
            DistinctValKind::I32 => Self::I32(DistinctWorkerStream::new(is_global)),
            DistinctValKind::I64 => Self::I64(DistinctWorkerStream::new(is_global)),
            DistinctValKind::U64 => Self::U64(DistinctWorkerStream::new(is_global)),
            DistinctValKind::Bytes => Self::Bytes(DistinctWorkerStream::new(is_global)),
        }
    }

    /// Releases the worker-local [`LocalDedupFront`] buffers before merge.
    fn release_dedup_front(&mut self) {
        match self {
            Self::I32(s) => s.release_dedup_front(),
            Self::I64(s) => s.release_dedup_front(),
            Self::U64(s) => s.release_dedup_front(),
            Self::Bytes(s) => s.release_dedup_front(),
        }
    }

    /// Returns `true` when this stream's consecutive-run register (`last`) is `None`.
    #[cfg(test)]
    fn last_is_none(&self) -> bool {
        match self {
            Self::I32(s) => s.last.is_none(),
            Self::I64(s) => s.last.is_none(),
            Self::U64(s) => s.last.is_none(),
            Self::Bytes(s) => s.last.is_none(),
        }
    }

    /// Returns total pairs actually scattered into partition blocks after the
    /// consecutive-run register and [`LocalDedupFront`].
    #[cfg(test)]
    fn scattered_pairs(&self) -> usize {
        match self {
            Self::I32(s) => s.scattered_pairs,
            Self::I64(s) => s.scattered_pairs,
            Self::U64(s) => s.scattered_pairs,
            Self::Bytes(s) => s.scattered_pairs,
        }
    }

    /// Returns total non-adjacent duplicates absorbed by [`LocalDedupFront`].
    #[cfg(test)]
    fn dedup_front_hits(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.hits,
            Self::I64(s) => s.dedup_front.hits,
            Self::U64(s) => s.dedup_front.hits,
            Self::Bytes(s) => s.dedup_front.hits,
        }
    }

    /// Returns total pairs that bypassed [`LocalDedupFront`] hashing and probing.
    #[cfg(test)]
    fn dedup_front_probes_skipped(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.probes_skipped,
            Self::I64(s) => s.dedup_front.probes_skipped,
            Self::U64(s) => s.dedup_front.probes_skipped,
            Self::Bytes(s) => s.dedup_front.probes_skipped,
        }
    }

    /// Returns total direct-mapped slot evictions on collision in [`LocalDedupFront`].
    #[cfg(test)]
    fn dedup_front_evictions(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.evictions,
            Self::I64(s) => s.dedup_front.evictions,
            Self::U64(s) => s.dedup_front.evictions,
            Self::Bytes(s) => s.dedup_front.evictions,
        }
    }

    /// Returns the number of populated slots currently stored in [`LocalDedupFront`].
    #[cfg(test)]
    fn dedup_front_len(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.occupied,
            Self::I64(s) => s.dedup_front.occupied,
            Self::U64(s) => s.dedup_front.occupied,
            Self::Bytes(s) => s.dedup_front.occupied,
        }
    }

    /// Returns the slot capacity currently allocated in [`LocalDedupFront`].
    #[cfg(test)]
    fn dedup_front_capacity(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.slots.capacity(),
            Self::I64(s) => s.dedup_front.slots.capacity(),
            Self::U64(s) => s.dedup_front.slots.capacity(),
            Self::Bytes(s) => s.dedup_front.slots.capacity(),
        }
    }

    /// Estimates heap bytes currently reserved by this stream.
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::I32(s) => s.allocated_bytes(),
            Self::I64(s) => s.allocated_bytes(),
            Self::U64(s) => s.allocated_bytes(),
            Self::Bytes(s) => s.allocated_bytes(),
        }
    }

    /// Finalizes this stream into per-partition [`DistinctPartitionChunks<K>`].
    fn finish(self) -> [DistinctPartitionChunks<K>; DISTINCT_PARTITIONS] {
        match self {
            Self::I32(s) => s.finish().map(DistinctPartitionChunks::I32),
            Self::I64(s) => s.finish().map(DistinctPartitionChunks::I64),
            Self::U64(s) => s.finish().map(DistinctPartitionChunks::U64),
            Self::Bytes(s) => s.finish().map(DistinctPartitionChunks::Bytes),
        }
    }
}

/// Per-worker generation-based dictionary-code deduplication, `(ArenaStr, hash)`
/// cache, optional per-code `WorkerGroupTable` slot memoization, and compact
/// 1-bit `u64` bitmap for global `COUNT(DISTINCT)` over dictionary-encoded
/// string/binary columns.
///
/// Retains the currently bound [`RetainedFlatDict`] so its `FlatDict` address
/// cannot be reused (ABA-free) while active. Repeated codes within the same
/// dictionary skip byte resolution, arena copy, hashing, and group-table probes
/// in `O(1)`.
#[derive(Default)]
struct DictCodeCache {
    /// Currently bound dictionary owner preventing pointer reuse while cached.
    bound: Option<RetainedDict>,
    /// Active generation tag (`>= 1` once bound for `seen_gen`).
    cur_gen: u32,
    /// Per-code last-seen generation (`seen_gen[code] == cur_gen` means cached).
    seen_gen: Vec<u32>,
    /// Cached `(ArenaStr, hash)` per code (valid when `seen_gen[code] == cur_gen`).
    cached: Vec<ArenaStr>,
    /// Optional per-code [`WorkerGroupTable`] slot (`u32::MAX` = unresolved,
    /// valid when `seen_gen[code] == cur_gen` and `cached_slot.len() > code`).
    cached_slot: Vec<u32>,
    /// Compact 1-bit-per-code bitmap used by global `COUNT(DISTINCT)` to mark
    /// observed dictionary codes in L1 cache without allocating `cached`.
    seen_bits: Vec<u64>,
    /// `true` once every entry `0..dict.len()` of [`Self::bound`] has been
    /// emitted (via the unfiltered full-dictionary fast path).
    all_emitted: bool,
    /// Number of distinct dictionary slices bound/materialized by this cache.
    dict_binds: usize,
    /// Number of dictionary-entry hashes actually computed on cache miss.
    hashes_computed: usize,
    /// Number of repeated dictionary-code lookups served in `O(1)` without
    /// byte resolution, arena copy, or hashing.
    #[cfg(test)]
    dedup_skips: usize,
}

impl DictCodeCache {
    /// Sentinel value in [`Self::cached_slot`] indicating that the dictionary
    /// code has not yet been probed into [`WorkerGroupTable`].
    const UNRESOLVED_SLOT: u32 = u32::MAX;

    /// Binds `dict_ref` (either [`RetainedFlatDict`] or
    /// [`CachedDecodedVarBinView`]) to this cache for `(ArenaStr, hash)`
    /// resolution (and optional `WorkerGroupTable` slot memoization when
    /// `need_slots` is `true`), preserving cached entries across tiles/spans
    /// sharing the exact same dictionary identity and pre-admitting any table
    /// growth through `budget` BEFORE resizing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing the code
    /// cache exceeds the query memory pool; `self` remains unchanged on refusal.
    fn try_bind_ref_with_slots(
        &mut self,
        dict_ref: DictTileRef<'_>,
        need_slots: bool,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let dict_len = dict_ref.len();
        let same_dict = self
            .bound
            .as_ref()
            .is_some_and(|cur| dict_ref.matches_retained(cur));
        if same_dict
            && self.seen_gen.len() >= dict_len
            && (!need_slots || self.cached_slot.len() >= dict_len)
        {
            return Ok(());
        }

        let add_seen = dict_len
            .saturating_sub(self.seen_gen.capacity())
            .saturating_mul(size_of::<u32>());
        let add_cached = dict_len
            .saturating_sub(self.cached.capacity())
            .saturating_mul(size_of::<ArenaStr>());
        let add_slots = if need_slots {
            dict_len
                .saturating_sub(self.cached_slot.capacity())
                .saturating_mul(size_of::<u32>())
        } else {
            0
        };
        let extra = add_seen
            .saturating_add(add_cached)
            .saturating_add(add_slots);
        if extra > 0 {
            budget.pre_admit(extra)?;
        }

        if !same_dict {
            self.cur_gen = self.cur_gen.wrapping_add(1);
            if self.cur_gen == 0 {
                self.seen_gen.fill(0);
                self.cur_gen = 1;
            }
            self.all_emitted = false;
            self.dict_binds = self.dict_binds.saturating_add(1);
            self.bound = Some(dict_ref.to_retained());
        } else if self.cur_gen == 0 {
            self.cur_gen = 1;
        }
        if self.seen_gen.len() < dict_len {
            let add = dict_len.saturating_sub(self.seen_gen.len());
            self.seen_gen.reserve_exact(add);
            self.seen_gen.resize(dict_len, 0);
        }
        if self.cached.len() < dict_len {
            let add = dict_len.saturating_sub(self.cached.len());
            self.cached.reserve_exact(add);
            self.cached.resize(dict_len, ArenaStr::ZERO);
        }
        if need_slots && self.cached_slot.len() < dict_len {
            let add = dict_len.saturating_sub(self.cached_slot.len());
            self.cached_slot.reserve_exact(add);
            self.cached_slot.resize(dict_len, Self::UNRESOLVED_SLOT);
        }
        Ok(())
    }

    /// Binds `dict` to this cache for `(ArenaStr, hash)` resolution (and
    /// optional `WorkerGroupTable` slot memoization when `need_slots` is
    /// `true`), preserving cached entries across tiles/spans sharing the exact
    /// same [`FlatDict`] identity and pre-admitting any table growth through
    /// `budget` BEFORE resizing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing the code
    /// cache exceeds the query memory pool; `self` remains unchanged on refusal.
    fn try_bind_with_slots(
        &mut self,
        dict: &RetainedFlatDict,
        need_slots: bool,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        self.try_bind_ref_with_slots(DictTileRef::Flat(dict), need_slots, budget)
    }

    /// Binds `dict` to this cache without allocating per-code group-slot storage.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing the code
    /// cache exceeds the query memory pool; `self` remains unchanged on refusal.
    fn try_bind(
        &mut self,
        dict: &RetainedFlatDict,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        self.try_bind_with_slots(dict, false, budget)
    }

    /// Binds `dict_ref` for compact 1-bit `u64` bitmap deduplication in global
    /// `COUNT(DISTINCT)` (avoiding `seen_gen` / `cached` allocations),
    /// pre-admitting any bitmap growth through `budget` BEFORE resizing.
    ///
    /// Returns `Ok(true)` when every non-null code in `dict_ref` was already
    /// emitted via [`Self::mark_full_dict_emitted`] or
    /// [`Self::mark_full_dict_emitted_vbv`] so the caller can skip the tile.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing the bitmap
    /// exceeds the query memory pool; `self` remains unchanged on refusal.
    fn try_bind_bitmap_ref(
        &mut self,
        dict_ref: DictTileRef<'_>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<bool> {
        let num_words = dict_ref.len().div_ceil(64);
        let same_dict = self
            .bound
            .as_ref()
            .is_some_and(|cur| dict_ref.matches_retained(cur));
        if same_dict {
            if self.all_emitted {
                return Ok(true);
            }
            if self.seen_bits.len() >= num_words {
                return Ok(false);
            }
        }
        if num_words > self.seen_bits.capacity() {
            let add_bytes = num_words
                .saturating_sub(self.seen_bits.capacity())
                .saturating_mul(size_of::<u64>());
            budget.pre_admit(add_bytes)?;
        }
        if self.seen_bits.len() < num_words {
            let add = num_words.saturating_sub(self.seen_bits.len());
            self.seen_bits.reserve_exact(add);
            self.seen_bits.resize(num_words, 0);
        }
        if !same_dict {
            self.seen_bits[..num_words].fill(0);
            self.all_emitted = false;
            self.dict_binds = self.dict_binds.saturating_add(1);
            self.bound = Some(dict_ref.to_retained());
        }
        Ok(false)
    }

    /// Returns `true` if `dict` is already bound and all of its entries have
    /// been emitted.
    #[inline]
    #[must_use]
    fn is_full_dict_emitted(&self, dict: &RetainedFlatDict) -> bool {
        self.all_emitted
            && self
                .bound
                .as_ref()
                .is_some_and(|cur| cur.ptr_eq_flat(dict.flat()))
    }

    /// Returns `true` if `cached` is already bound and all of its non-null
    /// entries have been emitted.
    #[inline]
    #[must_use]
    fn is_full_dict_emitted_vbv(&self, cached: &Arc<CachedDecodedVarBinView>) -> bool {
        self.all_emitted
            && self
                .bound
                .as_ref()
                .is_some_and(|cur| cur.ptr_eq_cached(cached))
    }

    /// Returns `true` if `code` was already marked in [`Self::seen_bits`] for
    /// `dict` (when `dict` was previously bound via
    /// [`Self::try_bind_bitmap_ref`]).
    #[inline]
    #[must_use]
    fn is_bitmap_code_seen(&self, dict: &RetainedFlatDict, code: usize) -> bool {
        if !self
            .bound
            .as_ref()
            .is_some_and(|cur| cur.ptr_eq_flat(dict.flat()))
        {
            return false;
        }
        if self.all_emitted {
            return true;
        }
        let word = code >> 6;
        word < self.seen_bits.len() && (self.seen_bits[word] & (1u64 << (code & 63))) != 0
    }

    /// Returns `true` if `code` was already marked in [`Self::seen_bits`] for
    /// `cached` (when `cached` was previously bound via
    /// [`Self::try_bind_bitmap_ref`]).
    #[inline]
    #[must_use]
    fn is_bitmap_code_seen_vbv(&self, cached: &Arc<CachedDecodedVarBinView>, code: usize) -> bool {
        if !self
            .bound
            .as_ref()
            .is_some_and(|cur| cur.ptr_eq_cached(cached))
        {
            return false;
        }
        if self.all_emitted {
            return true;
        }
        let word = code >> 6;
        word < self.seen_bits.len() && (self.seen_bits[word] & (1u64 << (code & 63))) != 0
    }

    /// Marks `dict` as bound with all entries `0..dict.flat().len()` emitted.
    #[inline]
    fn mark_full_dict_emitted(&mut self, dict: &RetainedFlatDict) {
        let same_dict = self
            .bound
            .as_ref()
            .is_some_and(|cur| cur.ptr_eq_flat(dict.flat()));
        if !same_dict {
            self.dict_binds = self.dict_binds.saturating_add(1);
        }
        self.bound = Some(RetainedDict::Flat(dict.clone()));
        self.all_emitted = true;
    }

    /// Marks `cached` as bound with all non-null entries `0..cached.len()`
    /// emitted.
    #[inline]
    fn mark_full_dict_emitted_vbv(&mut self, cached: &Arc<CachedDecodedVarBinView>) {
        let same_dict = self
            .bound
            .as_ref()
            .is_some_and(|cur| cur.ptr_eq_cached(cached));
        if !same_dict {
            self.dict_binds = self.dict_binds.saturating_add(1);
        }
        self.bound = Some(RetainedDict::VarBinView(Arc::clone(cached)));
        self.all_emitted = true;
    }

    /// Resolves `code` against `dict_ref` to `Ok(None)` when the dictionary
    /// entry is NULL, or to its cached `(ArenaStr, hash)` handle in `O(1)` when
    /// already seen; otherwise pre-admits arena growth through `budget`,
    /// resolves bytes from `dict_ref`, reuses cached `entry_hashes` when
    /// available, interns once into `arena`, caches the handle, and returns it.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds, or
    /// [`DataFusionError::ResourcesExhausted`] if `budget` refuses arena growth,
    /// `arena` extent overflows `u64::MAX`, or a single slice exceeds `u32::MAX`.
    #[inline]
    fn resolve_or_intern_ref(
        &mut self,
        dict_ref: DictTileRef<'_>,
        code: u32,
        arena: &mut ByteArena,
        hasher: &LocalByteHasher,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<Option<ArenaStr>> {
        let dict_len = dict_ref.len();
        let idx = usize::try_from(code).map_err(|_| {
            DataFusionError::Internal(format!(
                "dictionary code {code} exceeds usize for dict len={dict_len}"
            ))
        })?;
        if idx >= dict_len {
            return Err(DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for dict len={dict_len}"
            )));
        }
        if !dict_ref.is_value_valid(idx) {
            return Ok(None);
        }
        if self.seen_gen[idx] == self.cur_gen {
            #[cfg(test)]
            {
                self.dedup_skips = self.dedup_skips.saturating_add(1);
            }
            return Ok(Some(self.cached[idx]));
        }
        let bytes = dict_ref.get_bytes(code).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for dict len={dict_len}"
            ))
        })?;
        let interned = if let Some(h) = dict_ref.entry_hashes().and_then(|hs| hs.get(idx).copied())
        {
            try_intern_bytes_with_hash(arena, bytes, h, budget)?
        } else {
            self.hashes_computed = self.hashes_computed.saturating_add(1);
            try_intern_bytes(arena, bytes, hasher, budget)?
        };
        self.cached[idx] = interned;
        if idx < self.cached_slot.len() {
            self.cached_slot[idx] = Self::UNRESOLVED_SLOT;
        }
        self.seen_gen[idx] = self.cur_gen;
        Ok(Some(interned))
    }

    /// Resolves `code` to its cached `(ArenaStr, hash)` handle in `O(1)` if
    /// already seen in the active dictionary; otherwise pre-admits arena growth
    /// through `budget`, resolves bytes from `flat`, reuses cached
    /// `entry_hashes` when available, interns once into `arena`, caches the
    /// handle, and returns it.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds, or
    /// [`DataFusionError::ResourcesExhausted`] if `budget` refuses arena growth,
    /// `arena` extent overflows `u64::MAX`, or a single slice exceeds `u32::MAX`.
    #[inline]
    fn resolve_or_intern(
        &mut self,
        flat: &FlatDict,
        entry_hashes: Option<&[u64]>,
        code: u32,
        arena: &mut ByteArena,
        hasher: &LocalByteHasher,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<ArenaStr> {
        let idx = usize::try_from(code).map_err(|_| {
            DataFusionError::Internal(format!(
                "dictionary code {code} exceeds usize for flat dict len={}",
                flat.len()
            ))
        })?;
        if idx >= flat.len() {
            return Err(DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for flat dict len={}",
                flat.len()
            )));
        }
        if self.seen_gen[idx] == self.cur_gen {
            #[cfg(test)]
            {
                self.dedup_skips = self.dedup_skips.saturating_add(1);
            }
            return Ok(self.cached[idx]);
        }
        let bytes = flat.get_bytes(code).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for flat dict len={}",
                flat.len()
            ))
        })?;
        let interned = if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
            try_intern_bytes_with_hash(arena, bytes, h, budget)?
        } else {
            self.hashes_computed = self.hashes_computed.saturating_add(1);
            try_intern_bytes(arena, bytes, hasher, budget)?
        };
        self.cached[idx] = interned;
        if idx < self.cached_slot.len() {
            self.cached_slot[idx] = Self::UNRESOLVED_SLOT;
        }
        self.seen_gen[idx] = self.cur_gen;
        Ok(interned)
    }

    /// Resolves `code` to `(ArenaStr, group_slot)` in `O(1)` using per-slice
    /// memoization, interning into `arena` and probing `groups` at most once
    /// per unique dictionary code per slice.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds, or
    /// [`DataFusionError::ResourcesExhausted`] if `budget` refuses arena or
    /// group-table growth.
    ///
    /// # Panics
    ///
    /// Panics if a worker accumulates more than `u32::MAX - 1` distinct groups.
    #[inline]
    #[expect(
        clippy::too_many_arguments,
        reason = "internal per-code memoization helper passing flat dict, cached hashes, code, group table, arena, hasher, and memory budget"
    )]
    fn resolve_or_intern_with_slot(
        &mut self,
        flat: &FlatDict,
        entry_hashes: Option<&[u64]>,
        code: u32,
        groups: &mut WorkerGroupTable<FusedGroupKey>,
        arena: &mut ByteArena,
        hasher: &LocalByteHasher,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<(ArenaStr, usize)> {
        let idx = usize::try_from(code).map_err(|_| {
            DataFusionError::Internal(format!(
                "dictionary code {code} exceeds usize for flat dict len={}",
                flat.len()
            ))
        })?;
        if idx >= flat.len() {
            return Err(DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for flat dict len={}",
                flat.len()
            )));
        }
        if self.seen_gen[idx] == self.cur_gen {
            let interned = self.cached[idx];
            let slot_u32 = self.cached_slot[idx];
            if slot_u32 != Self::UNRESOLVED_SLOT {
                #[cfg(test)]
                {
                    self.dedup_skips = self.dedup_skips.saturating_add(1);
                }
                return Ok((interned, slot_u32 as usize));
            }
            let slot = groups.try_probe_or_insert(
                FusedGroupKey::Str(Some(interned)),
                interned.hash,
                arena,
                budget,
            )?;
            let slot_u32 = u32::try_from(slot).expect("worker group slot fits in u32");
            self.cached_slot[idx] = slot_u32;
            #[cfg(test)]
            {
                self.dedup_skips = self.dedup_skips.saturating_add(1);
            }
            return Ok((interned, slot));
        }
        let bytes = flat.get_bytes(code).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for flat dict len={}",
                flat.len()
            ))
        })?;
        let interned = if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
            try_intern_bytes_with_hash(arena, bytes, h, budget)?
        } else {
            self.hashes_computed = self.hashes_computed.saturating_add(1);
            try_intern_bytes(arena, bytes, hasher, budget)?
        };
        let slot = groups.try_probe_or_insert(
            FusedGroupKey::Str(Some(interned)),
            interned.hash,
            arena,
            budget,
        )?;
        let slot_u32 = u32::try_from(slot).expect("worker group slot fits in u32");
        self.cached[idx] = interned;
        self.cached_slot[idx] = slot_u32;
        self.seen_gen[idx] = self.cur_gen;
        Ok((interned, slot))
    }

    /// Estimates heap bytes retained by this cache's generation, handle, slot,
    /// and bitmap tables.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.seen_gen
            .capacity()
            .saturating_mul(size_of::<u32>())
            .saturating_add(self.cached.capacity().saturating_mul(size_of::<ArenaStr>()))
            .saturating_add(self.cached_slot.capacity().saturating_mul(size_of::<u32>()))
            .saturating_add(self.seen_bits.capacity().saturating_mul(size_of::<u64>()))
    }

    /// Drops the retained [`RetainedDict`] handle (both [`RetainedFlatDict`]
    /// and [`CachedDecodedVarBinView`]) so no uncached dictionary outlives the
    /// scan scratch reservation when ingest completes.
    pub(crate) fn unbind(&mut self) {
        self.bound = None;
        self.all_emitted = false;
    }
}

/// Column-major typed rider accumulator storage inside [`WorkerGroupTable`],
/// eliminating per-row [`RiderState`] enum dispatch on `COUNT(*)`, `COUNT(col)`,
/// `SUM`, `AVG`, `MIN`, and `MAX` rider folding.
enum WorkerRiderCol {
    /// Dense `COUNT(*)` / `COUNT(col)` accumulator per group slot.
    Count(Vec<i64>),
    /// Dense signed 64-bit `SUM` accumulator per group slot.
    SumI64 {
        /// Running wrapping sums.
        sums: Vec<i64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense unsigned 64-bit `SUM` accumulator per group slot.
    SumU64 {
        /// Running wrapping sums.
        sums: Vec<u64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense floating-point `SUM` accumulator per group slot.
    SumF64 {
        /// Running sums.
        sums: Vec<f64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense `AVG` accumulator storing `(sum: f64, count: u64)` per group slot.
    Avg {
        /// Running sums cast to `f64`.
        sums: Vec<f64>,
        /// Non-null value counts.
        counts: Vec<u64>,
    },
    /// Dense signed 64-bit `MIN` accumulator per group slot.
    MinI64 {
        /// Minimum observed values.
        vals: Vec<i64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense signed 64-bit `MAX` accumulator per group slot.
    MaxI64 {
        /// Maximum observed values.
        vals: Vec<i64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense unsigned 64-bit `MIN` accumulator per group slot.
    MinU64 {
        /// Minimum observed values.
        vals: Vec<u64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense unsigned 64-bit `MAX` accumulator per group slot.
    MaxU64 {
        /// Maximum observed values.
        vals: Vec<u64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense floating-point `MIN` accumulator per group slot.
    MinF64 {
        /// Minimum observed values.
        vals: Vec<f64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
    /// Dense floating-point `MAX` accumulator per group slot.
    MaxF64 {
        /// Maximum observed values.
        vals: Vec<f64>,
        /// Per-slot non-null presence flags.
        has_val: Vec<bool>,
    },
}

impl WorkerRiderCol {
    /// Creates an empty columnar rider accumulator matching `kind`.
    #[must_use]
    fn for_kind(kind: &RiderKind) -> Self {
        match kind {
            RiderKind::CountStar | RiderKind::Count { .. } => Self::Count(Vec::new()),
            RiderKind::Sum { output_type, .. } => match output_type {
                DataType::UInt64 => Self::SumU64 {
                    sums: Vec::new(),
                    has_val: Vec::new(),
                },
                DataType::Float64 => Self::SumF64 {
                    sums: Vec::new(),
                    has_val: Vec::new(),
                },
                _ => Self::SumI64 {
                    sums: Vec::new(),
                    has_val: Vec::new(),
                },
            },
            RiderKind::Avg { .. } => Self::Avg {
                sums: Vec::new(),
                counts: Vec::new(),
            },
            RiderKind::Min { data_type } => match data_type {
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                    Self::MinU64 {
                        vals: Vec::new(),
                        has_val: Vec::new(),
                    }
                }
                DataType::Float32 | DataType::Float64 => Self::MinF64 {
                    vals: Vec::new(),
                    has_val: Vec::new(),
                },
                _ => Self::MinI64 {
                    vals: Vec::new(),
                    has_val: Vec::new(),
                },
            },
            RiderKind::Max { data_type } => match data_type {
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                    Self::MaxU64 {
                        vals: Vec::new(),
                        has_val: Vec::new(),
                    }
                }
                DataType::Float32 | DataType::Float64 => Self::MaxF64 {
                    vals: Vec::new(),
                    has_val: Vec::new(),
                },
                _ => Self::MaxI64 {
                    vals: Vec::new(),
                    has_val: Vec::new(),
                },
            },
        }
    }

    /// Computes additional heap bytes required to append one new group slot.
    #[inline]
    #[must_use]
    fn growth_bytes_for_one(&self) -> usize {
        match self {
            Self::Count(v) => vec_growth_bytes_for(v, 1),
            Self::SumI64 { sums, has_val } => {
                vec_growth_bytes_for(sums, 1).saturating_add(vec_growth_bytes_for(has_val, 1))
            }
            Self::SumU64 { sums, has_val } => {
                vec_growth_bytes_for(sums, 1).saturating_add(vec_growth_bytes_for(has_val, 1))
            }
            Self::SumF64 { sums, has_val } => {
                vec_growth_bytes_for(sums, 1).saturating_add(vec_growth_bytes_for(has_val, 1))
            }
            Self::Avg { sums, counts } => {
                vec_growth_bytes_for(sums, 1).saturating_add(vec_growth_bytes_for(counts, 1))
            }
            Self::MinI64 { vals, has_val } | Self::MaxI64 { vals, has_val } => {
                vec_growth_bytes_for(vals, 1).saturating_add(vec_growth_bytes_for(has_val, 1))
            }
            Self::MinU64 { vals, has_val } | Self::MaxU64 { vals, has_val } => {
                vec_growth_bytes_for(vals, 1).saturating_add(vec_growth_bytes_for(has_val, 1))
            }
            Self::MinF64 { vals, has_val } | Self::MaxF64 { vals, has_val } => {
                vec_growth_bytes_for(vals, 1).saturating_add(vec_growth_bytes_for(has_val, 1))
            }
        }
    }

    /// Appends one zero-initialized group slot.
    #[inline]
    fn push_empty(&mut self) {
        match self {
            Self::Count(v) => v.push(0),
            Self::SumI64 { sums, has_val } => {
                sums.push(0);
                has_val.push(false);
            }
            Self::SumU64 { sums, has_val } => {
                sums.push(0);
                has_val.push(false);
            }
            Self::SumF64 { sums, has_val } => {
                sums.push(0.0);
                has_val.push(false);
            }
            Self::Avg { sums, counts } => {
                sums.push(0.0);
                counts.push(0);
            }
            Self::MinI64 { vals, has_val } => {
                vals.push(i64::MAX);
                has_val.push(false);
            }
            Self::MaxI64 { vals, has_val } => {
                vals.push(i64::MIN);
                has_val.push(false);
            }
            Self::MinU64 { vals, has_val } => {
                vals.push(u64::MAX);
                has_val.push(false);
            }
            Self::MaxU64 { vals, has_val } => {
                vals.push(0);
                has_val.push(false);
            }
            Self::MinF64 { vals, has_val } => {
                vals.push(f64::INFINITY);
                has_val.push(false);
            }
            Self::MaxF64 { vals, has_val } => {
                vals.push(f64::NEG_INFINITY);
                has_val.push(false);
            }
        }
    }

    /// Returns total heap bytes retained by this columnar rider vector.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Count(v) => v.capacity().saturating_mul(size_of::<i64>()),
            Self::SumI64 { sums, has_val } => sums
                .capacity()
                .saturating_mul(size_of::<i64>())
                .saturating_add(has_val.capacity()),
            Self::SumU64 { sums, has_val } => sums
                .capacity()
                .saturating_mul(size_of::<u64>())
                .saturating_add(has_val.capacity()),
            Self::SumF64 { sums, has_val } => sums
                .capacity()
                .saturating_mul(size_of::<f64>())
                .saturating_add(has_val.capacity()),
            Self::Avg { sums, counts } => sums
                .capacity()
                .saturating_mul(size_of::<f64>())
                .saturating_add(counts.capacity().saturating_mul(size_of::<u64>())),
            Self::MinI64 { vals, has_val } | Self::MaxI64 { vals, has_val } => vals
                .capacity()
                .saturating_mul(size_of::<i64>())
                .saturating_add(has_val.capacity()),
            Self::MinU64 { vals, has_val } | Self::MaxU64 { vals, has_val } => vals
                .capacity()
                .saturating_mul(size_of::<u64>())
                .saturating_add(has_val.capacity()),
            Self::MinF64 { vals, has_val } | Self::MaxF64 { vals, has_val } => vals
                .capacity()
                .saturating_mul(size_of::<f64>())
                .saturating_add(has_val.capacity()),
        }
    }

    /// Materializes slot `slot` into a [`RiderState`] for partition handoff.
    #[inline]
    #[must_use]
    fn to_rider_state(&self, slot: usize) -> RiderState {
        match self {
            Self::Count(v) => RiderState::Count(v[slot]),
            Self::SumI64 { sums, has_val } => RiderState::SumI64 {
                sum: sums[slot],
                has_value: has_val[slot],
            },
            Self::SumU64 { sums, has_val } => RiderState::SumU64 {
                sum: sums[slot],
                has_value: has_val[slot],
            },
            Self::SumF64 { sums, has_val } => RiderState::SumF64 {
                sum: sums[slot],
                has_value: has_val[slot],
            },
            Self::Avg { sums, counts } => RiderState::Avg {
                sum: sums[slot],
                count: counts[slot],
            },
            Self::MinI64 { vals, has_val } => RiderState::MinI64 {
                value: vals[slot],
                has_value: has_val[slot],
            },
            Self::MaxI64 { vals, has_val } => RiderState::MaxI64 {
                value: vals[slot],
                has_value: has_val[slot],
            },
            Self::MinU64 { vals, has_val } => RiderState::MinU64 {
                value: vals[slot],
                has_value: has_val[slot],
            },
            Self::MaxU64 { vals, has_val } => RiderState::MaxU64 {
                value: vals[slot],
                has_value: has_val[slot],
            },
            Self::MinF64 { vals, has_val } => RiderState::MinF64 {
                value: vals[slot],
                has_value: has_val[slot],
            },
            Self::MaxF64 { vals, has_val } => RiderState::MaxF64 {
                value: vals[slot],
                has_value: has_val[slot],
            },
        }
    }

    /// Merges one partial [`RiderState`] into slot `slot`.
    fn merge_from_state(&mut self, slot: usize, src: &RiderState) {
        let mut st = self.to_rider_state(slot);
        st.merge_from(src);
        match (self, st) {
            (Self::Count(v), RiderState::Count(c)) => v[slot] = c,
            (Self::SumI64 { sums, has_val }, RiderState::SumI64 { sum, has_value }) => {
                sums[slot] = sum;
                has_val[slot] = has_value;
            }
            (Self::SumU64 { sums, has_val }, RiderState::SumU64 { sum, has_value }) => {
                sums[slot] = sum;
                has_val[slot] = has_value;
            }
            (Self::SumF64 { sums, has_val }, RiderState::SumF64 { sum, has_value }) => {
                sums[slot] = sum;
                has_val[slot] = has_value;
            }
            (Self::Avg { sums, counts }, RiderState::Avg { sum, count }) => {
                sums[slot] = sum;
                counts[slot] = count;
            }
            (Self::MinI64 { vals, has_val }, RiderState::MinI64 { value, has_value })
            | (Self::MaxI64 { vals, has_val }, RiderState::MaxI64 { value, has_value }) => {
                vals[slot] = value;
                has_val[slot] = has_value;
            }
            (Self::MinU64 { vals, has_val }, RiderState::MinU64 { value, has_value })
            | (Self::MaxU64 { vals, has_val }, RiderState::MaxU64 { value, has_value }) => {
                vals[slot] = value;
                has_val[slot] = has_value;
            }
            (Self::MinF64 { vals, has_val }, RiderState::MinF64 { value, has_value })
            | (Self::MaxF64 { vals, has_val }, RiderState::MaxF64 { value, has_value }) => {
                vals[slot] = value;
                has_val[slot] = has_value;
            }
            _ => {}
        }
    }

    /// Folds an entire `num_rows` tile for one rider column directly into
    /// dense group slots `slots[..num_rows]` without per-row [`RiderKind`] or
    /// [`RiderState`] enum dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a rider column is missing or
    /// mismatched, or [`DataFusionError::Execution`] for unsupported input types.
    fn fold_tile(
        &mut self,
        rider_spec: &RiderColSpec,
        cols: &[Option<TileColumn<'_>>],
        slots: &[usize],
        num_rows: usize,
    ) -> DataFusionResult<()> {
        let slots = &slots[..num_rows];
        let get_col = |label: &str| -> DataFusionResult<&TileColumn<'_>> {
            let col_idx = rider_spec.col_idx.ok_or_else(|| {
                DataFusionError::Internal(format!("{label} rider missing col_idx"))
            })?;
            cols.get(col_idx).and_then(Option::as_ref).ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "missing rider column {col_idx} in fused distinct tile"
                ))
            })
        };
        match (&rider_spec.kind, self) {
            (RiderKind::CountStar, Self::Count(counts)) => {
                for &slot in slots {
                    counts[slot] = counts[slot].wrapping_add(1);
                }
            }
            (RiderKind::Count { .. }, Self::Count(counts)) => {
                let col = get_col("COUNT(col)")?;
                match col {
                    TileColumn::I8(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    TileColumn::I16(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    TileColumn::I32(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    TileColumn::I64(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    TileColumn::U8(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    TileColumn::U16(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    TileColumn::U32(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    TileColumn::U64(t) if matches!(t.validity, TileValidity::AllValid) => {
                        for &slot in slots {
                            counts[slot] = counts[slot].wrapping_add(1);
                        }
                    }
                    _ => {
                        for (r, &slot) in slots.iter().enumerate() {
                            if !col.is_null(r) {
                                counts[slot] = counts[slot].wrapping_add(1);
                            }
                        }
                    }
                }
            }
            (RiderKind::Sum { .. }, Self::SumI64 { sums, has_val }) => {
                let col = get_col("SUM(col)")?;
                if let Some(vals) = col.as_contiguous_i64_slice(num_rows) {
                    for (&slot, &v) in slots.iter().zip(vals) {
                        sums[slot] = sums[slot].wrapping_add(v);
                        has_val[slot] = true;
                    }
                } else if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                    for (&slot, &v) in slots.iter().zip(vals) {
                        sums[slot] = sums[slot].wrapping_add(i64::from(v));
                        has_val[slot] = true;
                    }
                } else {
                    for (r, &slot) in slots.iter().enumerate() {
                        if let Some(v) = col.extract_i64(r)? {
                            sums[slot] = sums[slot].wrapping_add(v);
                            has_val[slot] = true;
                        }
                    }
                }
            }
            (RiderKind::Sum { .. }, Self::SumU64 { sums, has_val }) => {
                let col = get_col("SUM(col)")?;
                for (r, &slot) in slots.iter().enumerate() {
                    if let Some(v) = col.extract_u64(r)? {
                        sums[slot] = sums[slot].wrapping_add(v);
                        has_val[slot] = true;
                    }
                }
            }
            (RiderKind::Sum { .. }, Self::SumF64 { sums, has_val }) => {
                let col = get_col("SUM(col)")?;
                if let Some(vals) = col.as_contiguous_f64_slice(num_rows) {
                    for (&slot, &v) in slots.iter().zip(vals) {
                        sums[slot] += v;
                        has_val[slot] = true;
                    }
                } else {
                    for (r, &slot) in slots.iter().enumerate() {
                        if let Some(v) = col.extract_f64(r)? {
                            sums[slot] += v;
                            has_val[slot] = true;
                        }
                    }
                }
            }
            (RiderKind::Avg { .. }, Self::Avg { sums, counts }) => {
                let col = get_col("AVG(col)")?;
                if let Some(vals) = col.as_contiguous_i64_slice(num_rows) {
                    for (&slot, &v) in slots.iter().zip(vals) {
                        sums[slot] += v as f64;
                        counts[slot] = counts[slot].saturating_add(1);
                    }
                } else if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                    for (&slot, &v) in slots.iter().zip(vals) {
                        sums[slot] += f64::from(v);
                        counts[slot] = counts[slot].saturating_add(1);
                    }
                } else if let Some(vals) = col.as_contiguous_f64_slice(num_rows) {
                    for (&slot, &v) in slots.iter().zip(vals) {
                        sums[slot] += v;
                        counts[slot] = counts[slot].saturating_add(1);
                    }
                } else {
                    for (r, &slot) in slots.iter().enumerate() {
                        if let Some(v) = col.extract_f64(r)? {
                            sums[slot] += v;
                            counts[slot] = counts[slot].saturating_add(1);
                        }
                    }
                }
            }
            (RiderKind::Min { .. }, Self::MinI64 { vals, has_val }) => {
                let col = get_col("MIN(col)")?;
                for (r, &slot) in slots.iter().enumerate() {
                    if let Some(v) = col.extract_i64(r)? {
                        if !has_val[slot] || v < vals[slot] {
                            vals[slot] = v;
                        }
                        has_val[slot] = true;
                    }
                }
            }
            (RiderKind::Max { .. }, Self::MaxI64 { vals, has_val }) => {
                let col = get_col("MAX(col)")?;
                for (r, &slot) in slots.iter().enumerate() {
                    if let Some(v) = col.extract_i64(r)? {
                        if !has_val[slot] || v > vals[slot] {
                            vals[slot] = v;
                        }
                        has_val[slot] = true;
                    }
                }
            }
            (RiderKind::Min { .. }, Self::MinU64 { vals, has_val }) => {
                let col = get_col("MIN(col)")?;
                for (r, &slot) in slots.iter().enumerate() {
                    if let Some(v) = col.extract_u64(r)? {
                        if !has_val[slot] || v < vals[slot] {
                            vals[slot] = v;
                        }
                        has_val[slot] = true;
                    }
                }
            }
            (RiderKind::Max { .. }, Self::MaxU64 { vals, has_val }) => {
                let col = get_col("MAX(col)")?;
                for (r, &slot) in slots.iter().enumerate() {
                    if let Some(v) = col.extract_u64(r)? {
                        if !has_val[slot] || v > vals[slot] {
                            vals[slot] = v;
                        }
                        has_val[slot] = true;
                    }
                }
            }
            (RiderKind::Min { .. }, Self::MinF64 { vals, has_val }) => {
                let col = get_col("MIN(col)")?;
                for (r, &slot) in slots.iter().enumerate() {
                    if let Some(v) = col.extract_f64(r)? {
                        if !has_val[slot] || v.total_cmp(&vals[slot]) == std::cmp::Ordering::Less {
                            vals[slot] = v;
                        }
                        has_val[slot] = true;
                    }
                }
            }
            (RiderKind::Max { .. }, Self::MaxF64 { vals, has_val }) => {
                let col = get_col("MAX(col)")?;
                for (r, &slot) in slots.iter().enumerate() {
                    if let Some(v) = col.extract_f64(r)? {
                        if !has_val[slot] || v.total_cmp(&vals[slot]) == std::cmp::Ordering::Greater
                        {
                            vals[slot] = v;
                        }
                        has_val[slot] = true;
                    }
                }
            }
            (kind, _) => {
                return Err(DataFusionError::Internal(format!(
                    "mismatched columnar rider kind {kind:?}"
                )));
            }
        }
        Ok(())
    }
}

/// Compact per-worker group table generic over [`MergeGroupKey`] that folds
/// ordinary riders immediately during scan into columnar [`WorkerRiderCol`]s
/// (or records unique group presence for all-`NULL` distinct rows when
/// `riders.is_empty()`), eliminating per-row rider-stream writes and per-row
/// [`RiderState`] enum dispatch.
struct WorkerGroupTable<K: MergeGroupKey> {
    /// Open-addressed hash table mapping `table_hash(group_hash)` to group slot.
    table: FlatTagTable<u32>,
    /// Unique group keys observed by this worker.
    keys: Vec<K>,
    /// Cached 64-bit group hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Column-major per-group rider accumulators (`len == rider_kinds.len()`).
    rider_cols: Vec<WorkerRiderCol>,
    /// 1-slot MRU cache `(last_key, last_slot)` for consecutive identical groups.
    last: Option<(K, usize)>,
    /// Optional dense direct-index table for small non-negative integer group
    /// keys (`0..DENSE_INT_GROUP_LIMIT`, sentinel `u32::MAX`), lazily allocated
    /// only for [`Int64GroupKey`] tables with riders.
    dense_slots: Vec<u32>,
}

impl<K: MergeGroupKey> WorkerGroupTable<K> {
    /// Creates an empty [`WorkerGroupTable<K>`] for `rider_kinds`.
    #[must_use]
    fn new(rider_kinds: &[RiderKind]) -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            rider_cols: rider_kinds.iter().map(WorkerRiderCol::for_kind).collect(),
            last: None,
            dense_slots: Vec::new(),
        }
    }

    /// Estimates `(table_peak, vec_growth)` if inserting one new group triggers
    /// [`FlatTagTable::grow`] (full replacement peak while the old table stays
    /// live) or independent vector growth across `keys`, `hashes`, and
    /// `rider_cols`.
    #[inline]
    fn next_insert_peak_growth_bytes(&self) -> (usize, usize) {
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let rider_growth: usize = self
            .rider_cols
            .iter()
            .map(WorkerRiderCol::growth_bytes_for_one)
            .sum();
        let vec_growth = vec_growth_bytes_for(&self.keys, 1)
            .saturating_add(vec_growth_bytes_for(&self.hashes, 1))
            .saturating_add(rider_growth);
        (table_peak, vec_growth)
    }

    /// Probes or inserts `(key, hash)`, pre-admitting any `FlatTagTable`
    /// replacement peak and independent vector growth through `budget` BEFORE
    /// inserting a new group, then releasing any transient old-table overlap,
    /// and returning the dense slot index.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// exceeds the query memory pool; `self` remains unchanged on refusal.
    ///
    /// # Panics
    ///
    /// Panics if a single worker accumulates more than `u32::MAX` distinct groups.
    #[inline]
    fn try_probe_or_insert(
        &mut self,
        key: K,
        hash: u64,
        arena: &ByteArena,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<usize> {
        if let Some((last_k, last_slot)) = self.last
            && last_k.eq_key(key, arena)
        {
            return Ok(last_slot);
        }
        let th = table_hash(hash);
        let keys_ref: &[K] = &self.keys;
        let hashes_ref: &[u64] = &self.hashes;
        if let Some(&existing) = self.table.find(th, |&slot| {
            let s = slot as usize;
            hashes_ref[s] == hash && keys_ref[s].eq_key(key, arena)
        }) {
            let slot = existing as usize;
            self.last = Some((key, slot));
            return Ok(slot);
        }
        let (table_peak, vec_growth) = self.next_insert_peak_growth_bytes();
        let old_table_bytes = if table_peak > 0 {
            self.table.allocation_size()
        } else {
            0
        };
        budget.pre_admit(table_peak.saturating_add(vec_growth))?;
        let next_idx = u32::try_from(self.keys.len()).expect("worker group count fits in u32");
        let keys_ref: &[K] = &self.keys;
        let hashes_ref: &[u64] = &self.hashes;
        let (&mut idx, inserted) = self.table.get_or_insert_with(
            th,
            |&slot| {
                let s = slot as usize;
                hashes_ref[s] == hash && keys_ref[s].eq_key(key, arena)
            },
            |&slot| table_hash(hashes_ref[slot as usize]),
            || next_idx,
        );
        let slot = idx as usize;
        if inserted {
            self.keys.push(key);
            self.hashes.push(hash);
            for col in &mut self.rider_cols {
                col.push_empty();
            }
            if old_table_bytes > 0 {
                budget.release_transient(old_table_bytes);
            }
        }
        self.last = Some((key, slot));
        Ok(slot)
    }

    /// Resolves dense group slots for `num_rows` keys into `slots_out`, hoisting
    /// the 1-slot consecutive-run cache into a local register so repeated
    /// adjacent keys avoid reloading `self.last` or probing [`FlatTagTable`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// exceeds `budget`.
    fn resolve_slots_batch(
        &mut self,
        row_keys: &[K],
        row_hashes: &[u64],
        num_rows: usize,
        slots_out: &mut Vec<usize>,
        arena: &ByteArena,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        slots_out.clear();
        let mut last = self.last;
        for r in 0..num_rows {
            let key = row_keys[r];
            if let Some((last_k, last_slot)) = last
                && last_k.eq_key(key, arena)
            {
                slots_out.push(last_slot);
                continue;
            }
            let slot = self.try_probe_or_insert(key, row_hashes[r], arena, budget)?;
            last = Some((key, slot));
            slots_out.push(slot);
        }
        self.last = last;
        Ok(())
    }

    /// Folds an entire `num_rows` tile across all rider columns using resolved
    /// dense group `slots[..num_rows]` with zero per-row [`RiderState`] enum
    /// dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if any rider column is missing or unsupported.
    fn fold_riders_tile(
        &mut self,
        rider_specs: &[RiderColSpec],
        cols: &[Option<TileColumn<'_>>],
        slots: &[usize],
        num_rows: usize,
    ) -> DataFusionResult<()> {
        for (col, spec) in self.rider_cols.iter_mut().zip(rider_specs.iter()) {
            col.fold_tile(spec, cols, slots, num_rows)?;
        }
        Ok(())
    }

    /// Merges a slice of partial [`RiderState`]s into group `slot` (tests only).
    #[cfg(test)]
    fn merge_partial_riders(&mut self, slot: usize, riders: &[RiderState]) {
        for (col, src) in self.rider_cols.iter_mut().zip(riders.iter()) {
            col.merge_from_state(slot, src);
        }
    }

    /// Returns the number of unique groups currently stored in this worker table.
    #[cfg(test)]
    #[inline]
    #[must_use]
    fn len(&self) -> usize {
        self.keys.len()
    }

    /// Estimates heap bytes retained by this worker group table.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        let rider_bytes: usize = self
            .rider_cols
            .iter()
            .map(WorkerRiderCol::allocated_bytes)
            .sum();
        self.table
            .allocation_size()
            .saturating_add(self.keys.capacity().saturating_mul(size_of::<K>()))
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.dense_slots.capacity().saturating_mul(size_of::<u32>()))
            .saturating_add(rider_bytes)
    }

    /// Partitions this worker's unique group states into `NUM_PARTITIONS`
    /// compact [`RiderChunk<K>`]s (one entry per unique group, never per input
    /// row), strictly pre-admitting destination chunk capacities against
    /// `memory_pool` while `self` remains live, then transferring the
    /// destination reservation into `ingest_pool` and releasing `self`'s old
    /// table charge after drop.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the
    /// partitioned destination chunks exceeds `memory_pool`.
    fn into_partitioned_rider_chunks(
        self,
        memory_pool: &Arc<dyn MemoryPool>,
        ingest_pool: &IngestReservationPool,
    ) -> DataFusionResult<[RiderChunk<K>; NUM_PARTITIONS]> {
        let num_riders = self.rider_cols.len();
        let old_table_bytes = self.allocated_bytes();
        let mut counts = [0usize; NUM_PARTITIONS];
        for &hash in &self.hashes {
            let p = usize::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
                .expect("partition index fits");
            counts[p] += 1;
        }
        let row_bytes =
            size_of::<K>().saturating_add(num_riders.saturating_mul(size_of::<RiderState>()));
        let est_dst_bytes: usize = counts.iter().map(|&c| c.saturating_mul(row_bytes)).sum();
        let mut handoff_res = TrackedReservation::new("FusedDistinct::rider_handoff", memory_pool);
        handoff_res.try_grow_to(est_dst_bytes)?;

        let mut parts: [RiderChunk<K>; NUM_PARTITIONS] =
            std::array::from_fn(|p| RiderChunk::with_capacity(counts[p], num_riders));
        let mut row_buf: Vec<RiderState> = Vec::with_capacity(num_riders);
        for (slot, (&key, &hash)) in self.keys.iter().zip(self.hashes.iter()).enumerate() {
            let p = usize::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
                .expect("partition index fits");
            row_buf.clear();
            for col in &self.rider_cols {
                row_buf.push(col.to_rider_state(slot));
            }
            parts[p].push_row(key, &row_buf);
        }
        let actual_dst_bytes: usize = parts.iter().map(RiderChunk::allocated_bytes).sum();
        drop(self);
        handoff_res.sync_exact(actual_dst_bytes)?;
        ingest_pool.push_reservation(handoff_res);
        ingest_pool.release(old_table_bytes);
        Ok(parts)
    }
}

impl WorkerGroupTable<Int64GroupKey> {
    /// Resolves dense group slots for `num_rows` [`Int64GroupKey`]s into
    /// `slots_out`, checking a hoisted 1-register consecutive-run cache first,
    /// then a lazily pre-admitted dense direct-index lookup array for small
    /// non-negative integer keys (`0..DENSE_INT_GROUP_LIMIT`, e.g. `RegionID`
    /// and `AdvEngineID`), and falling back to [`FlatTagTable`] only on misses.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if lazily allocating
    /// [`Self::dense_slots`] or inserting a new group exceeds `budget`.
    ///
    /// # Panics
    ///
    /// Panics if a worker accumulates more than `u32::MAX - 1` distinct groups.
    fn resolve_int64_slots_batch(
        &mut self,
        row_keys: &[Int64GroupKey],
        row_hashes: &[u64],
        num_rows: usize,
        slots_out: &mut Vec<usize>,
        arena: &ByteArena,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        const UNRESOLVED: u32 = u32::MAX;
        slots_out.clear();
        let mut last = self.last;
        for r in 0..num_rows {
            let key = row_keys[r];
            if let Some((last_k, last_slot)) = last
                && last_k == key
            {
                slots_out.push(last_slot);
                continue;
            }
            if let Int64GroupKey(Some(v)) = key
                && v >= 0
                && let Ok(idx) = usize::try_from(v)
                && idx < DENSE_INT_GROUP_LIMIT
            {
                if !self.dense_slots.is_empty() {
                    let cached = self.dense_slots[idx];
                    if cached != UNRESOLVED {
                        let slot = cached as usize;
                        last = Some((key, slot));
                        slots_out.push(slot);
                        continue;
                    }
                    let slot = self.try_probe_or_insert(key, row_hashes[r], arena, budget)?;
                    self.dense_slots[idx] =
                        u32::try_from(slot).expect("worker group slot fits in u32");
                    last = Some((key, slot));
                    slots_out.push(slot);
                    continue;
                }
                let slot = self.try_probe_or_insert(key, row_hashes[r], arena, budget)?;
                // Lazily allocate the 64 KiB dense table once multiple groups
                // exist so tiny single-group / tight-pool paths stay minimal.
                if !self.rider_cols.is_empty() && self.keys.len() >= 2 {
                    let dense_bytes = DENSE_INT_GROUP_LIMIT.saturating_mul(size_of::<u32>());
                    if budget.pre_admit(dense_bytes).is_ok() {
                        let mut dense = vec![UNRESOLVED; DENSE_INT_GROUP_LIMIT];
                        for (s, &k) in self.keys.iter().enumerate() {
                            if let Int64GroupKey(Some(kv)) = k
                                && kv >= 0
                                && let Ok(ki) = usize::try_from(kv)
                                && ki < DENSE_INT_GROUP_LIMIT
                            {
                                dense[ki] =
                                    u32::try_from(s).expect("worker group slot fits in u32");
                            }
                        }
                        self.dense_slots = dense;
                    }
                }
                last = Some((key, slot));
                slots_out.push(slot);
                continue;
            }
            let slot = self.try_probe_or_insert(key, row_hashes[r], arena, budget)?;
            last = Some((key, slot));
            slots_out.push(slot);
        }
        self.last = last;
        Ok(())
    }
}

/// Specialized worker-local distinct + rider storage separating zero-overhead
/// global (`()`), specialized primitive integer ([`Int64GroupKey`]), and
/// general ([`FusedGroupKey`]) aggregation with immediate columnar rider folding.
enum DistinctStreamSet {
    /// Global (`group_col.is_none()`) state using zero-size `()` keys and
    /// direct scalar rider folding (empty `riders` when `spec.riders.is_empty()`).
    Global {
        /// Direct scalar rider accumulators (`len == spec.riders.len()`).
        riders: Vec<RiderState>,
        /// Isolated global distinct streams keyed by `()`.
        streams: Vec<TypedDistinctStream<()>>,
        /// Compact 16-byte `(val_hash, dict_id, code)` streams for global
        /// `COUNT(DISTINCT bytes)` dictionary domains (`len == streams.len()`).
        dict_streams: Vec<GlobalDictStream>,
    },
    /// Specialized primitive integer/temporal grouped state keyed by compact
    /// [`Int64GroupKey`] (zero [`FusedGroupKey`] enum dispatch).
    GroupedInt64 {
        /// Compact per-worker group table keyed by [`Int64GroupKey`].
        groups: WorkerGroupTable<Int64GroupKey>,
        /// Isolated grouped distinct streams keyed by [`Int64GroupKey`].
        streams: Vec<TypedDistinctStream<Int64GroupKey>>,
    },
    /// Specialized dictionary-encoded string/binary grouped state keyed by
    /// compact 8-byte [`DictCodeRef`] with zero [`ByteArena`] group-key copies.
    GroupedDict {
        /// Compact per-worker group table keyed by [`DictCodeRef`].
        groups: DictWorkerGroupTable,
        /// Isolated grouped distinct streams keyed by [`DictCodeRef`].
        streams: Vec<TypedDictDistinctStream>,
    },
    /// General grouped state keyed by [`FusedGroupKey`] (`UInt64`, strings,
    /// binaries, dictionaries).
    Grouped {
        /// Compact per-worker group table keyed by [`FusedGroupKey`].
        groups: WorkerGroupTable<FusedGroupKey>,
        /// Isolated grouped distinct streams keyed by [`FusedGroupKey`].
        streams: Vec<TypedDistinctStream<FusedGroupKey>>,
    },
}

impl DistinctStreamSet {
    /// Releases worker-local [`LocalDedupFront`] buffers across all streams
    /// before merge begins.
    fn release_dedup_fronts(&mut self) {
        match self {
            Self::Global {
                streams,
                dict_streams,
                ..
            } => {
                for s in streams {
                    s.release_dedup_front();
                }
                for ds in dict_streams {
                    ds.release_dedup_front();
                }
            }
            Self::GroupedInt64 { streams, .. } => {
                for s in streams {
                    s.release_dedup_front();
                }
            }
            Self::GroupedDict { streams, .. } => {
                for s in streams {
                    s.release_dedup_front();
                }
            }
            Self::Grouped { streams, .. } => {
                for s in streams {
                    s.release_dedup_front();
                }
            }
        }
    }

    /// Estimates heap bytes currently retained by this stream set.
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Global {
                riders,
                streams,
                dict_streams,
            } => {
                let rider_bytes = riders.capacity().saturating_mul(size_of::<RiderState>());
                let dist_bytes: usize = streams
                    .iter()
                    .map(TypedDistinctStream::allocated_bytes)
                    .sum();
                let dict_bytes: usize = dict_streams
                    .iter()
                    .map(GlobalDictStream::allocated_bytes)
                    .sum();
                rider_bytes
                    .saturating_add(dist_bytes)
                    .saturating_add(dict_bytes)
            }
            Self::GroupedInt64 { groups, streams } => {
                let dist_bytes: usize = streams
                    .iter()
                    .map(TypedDistinctStream::allocated_bytes)
                    .sum();
                groups.allocated_bytes().saturating_add(dist_bytes)
            }
            Self::GroupedDict { groups, streams } => {
                let dist_bytes: usize = streams
                    .iter()
                    .map(TypedDictDistinctStream::allocated_bytes)
                    .sum();
                groups.allocated_bytes().saturating_add(dist_bytes)
            }
            Self::Grouped { groups, streams } => {
                let dist_bytes: usize = streams
                    .iter()
                    .map(TypedDistinctStream::allocated_bytes)
                    .sum();
                groups.allocated_bytes().saturating_add(dist_bytes)
            }
        }
    }
}

/// Owned group key extracted for `Partial -> Final` state exchange across
/// partitions or workers.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnedGroupKey {
    /// Global zero-group-key aggregate.
    Empty,
    /// Signed 64-bit integer group key (`None` = SQL `NULL`).
    Int64(Option<i64>),
    /// Unsigned 64-bit integer group key (`None` = SQL `NULL`).
    UInt64(Option<u64>),
    /// UTF-8 or binary group key (`None` = SQL `NULL`).
    Bytes(Option<Vec<u8>>),
}

/// Owned per-group partial state emitted by [`FusedDistinctAggregator::finish_partial`]
/// and merged by [`FusedDistinctAggregator::merge_partial`].
#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct PartialDistinctGroup {
    /// Group key.
    pub(crate) key: OwnedGroupKey,
    /// Deduplicated non-null distinct values per `COUNT(DISTINCT)` aggregate.
    pub(crate) distinct_values: Vec<Vec<DistinctScalar>>,
    /// Partial rider accumulator states (`AVG` carries `(sum, count)`, etc.).
    pub(crate) riders: Vec<RiderState>,
}

/// Serializable/mergeable `Partial` state across all groups produced by one
/// worker or partition.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct PartialDistinctState {
    /// Partial groups emitted by this worker/partition.
    pub(crate) groups: Vec<PartialDistinctGroup>,
}

/// Borrowed `<= 1,024`-row column view for tile-based ingestion into
/// [`FusedDistinctAggregator`], consuming Journey 2 [`PrimitiveTile`]s and
/// Journey 3 [`FlatDict`] + prepared code tiles directly without whole-array
/// Arrow materialization.
pub(crate) enum TileColumn<'a> {
    /// Prepared `i8` primitive tile (validity already conjoined with ancestor struct).
    I8(PrimitiveTile<'a, i8>),
    /// Prepared `i16` primitive tile.
    I16(PrimitiveTile<'a, i16>),
    /// Prepared `i32` primitive tile (also `Date32`).
    I32(PrimitiveTile<'a, i32>),
    /// Prepared `i64` primitive tile (also `Date64` and `Timestamp`).
    I64(PrimitiveTile<'a, i64>),
    /// Prepared `u8` primitive tile.
    U8(PrimitiveTile<'a, u8>),
    /// Prepared `u16` primitive tile.
    U16(PrimitiveTile<'a, u16>),
    /// Prepared `u32` primitive tile.
    U32(PrimitiveTile<'a, u32>),
    /// Prepared `u64` primitive tile.
    U64(PrimitiveTile<'a, u64>),
    /// Dictionary-encoded string/binary column backed by a retained
    /// [`RetainedFlatDict`] and prepared `u32` codes.
    DictFlatU32 {
        /// Retained flat dictionary owner (for `O(1)` identity caching).
        dict: &'a RetainedFlatDict,
        /// Prepared `u32` code tile (validity already conjoined with ancestor struct).
        codes: PrimitiveTile<'a, u32>,
    },
    /// Dictionary-encoded string/binary column backed by a retained
    /// [`RetainedFlatDict`] and prepared `u16` codes.
    DictFlatU16 {
        /// Retained flat dictionary owner (for `O(1)` identity caching).
        dict: &'a RetainedFlatDict,
        /// Prepared `u16` code tile (validity already conjoined with ancestor struct).
        codes: PrimitiveTile<'a, u16>,
    },
    /// Dictionary-encoded string/binary column backed by a retained
    /// [`RetainedFlatDict`] and prepared `u8` codes.
    DictFlatU8 {
        /// Retained flat dictionary owner (for `O(1)` identity caching).
        dict: &'a RetainedFlatDict,
        /// Prepared `u8` code tile (validity already conjoined with ancestor struct).
        codes: PrimitiveTile<'a, u8>,
    },
    /// Dictionary-encoded string/binary column backed by a shared
    /// [`CachedDecodedVarBinView`] and prepared `u32` codes.
    DictVarBinViewU32 {
        /// Shared decoded `VarBinView` dictionary owner.
        dict: &'a Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: &'a Mask,
        /// Optional precomputed per-entry 64-bit hashes.
        entry_hashes: Option<&'a [u64]>,
        /// Prepared `u32` code tile (validity already conjoined with ancestor struct).
        codes: PrimitiveTile<'a, u32>,
    },
    /// Dictionary-encoded string/binary column backed by a shared
    /// [`CachedDecodedVarBinView`] and prepared `u16` codes.
    DictVarBinViewU16 {
        /// Shared decoded `VarBinView` dictionary owner.
        dict: &'a Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: &'a Mask,
        /// Optional precomputed per-entry 64-bit hashes.
        entry_hashes: Option<&'a [u64]>,
        /// Prepared `u16` code tile (validity already conjoined with ancestor struct).
        codes: PrimitiveTile<'a, u16>,
    },
    /// Dictionary-encoded string/binary column backed by a shared
    /// [`CachedDecodedVarBinView`] and prepared `u8` codes.
    DictVarBinViewU8 {
        /// Shared decoded `VarBinView` dictionary owner.
        dict: &'a Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: &'a Mask,
        /// Optional precomputed per-entry 64-bit hashes.
        entry_hashes: Option<&'a [u64]>,
        /// Prepared `u8` code tile (validity already conjoined with ancestor struct).
        codes: PrimitiveTile<'a, u8>,
    },
    /// Generic Arrow fallback slice for unsupported encodings or floating-point
    /// columns, preserving optional ancestor `StructArray` validity.
    Arrow {
        /// Arrow array covering at least `offset..offset + tile_len`.
        array: &'a dyn Array,
        /// Starting row offset within `array` for this tile.
        offset: usize,
        /// Starting row offset within `ancestor_mask` for this tile.
        mask_offset: usize,
        /// Optional ancestor `StructArray` validity mask aligned to `mask_offset`.
        ancestor_mask: Option<&'a Mask>,
    },
}

/// Returns `true` when `array` is logically SQL `NULL` at `idx`, resolving
/// dictionary-value validity when `array` is a `DictionaryArray` (where
/// `Array::is_null` only checks key nullness).
#[inline]
fn arrow_value_is_null(array: &dyn Array, idx: usize) -> bool {
    if array.is_null(idx) {
        return true;
    }
    if let DataType::Dictionary(key_dt, _) = array.data_type() {
        macro_rules! check_dict_val_null {
            ($key_ty:ty) => {{
                if let Some(dict) = array
                    .as_any()
                    .downcast_ref::<arrow::array::DictionaryArray<$key_ty>>()
                {
                    return match dict.key(idx) {
                        Some(v_idx) => dict.values().is_null(v_idx),
                        None => true,
                    };
                }
            }};
        }
        match key_dt.as_ref() {
            DataType::Int8 => check_dict_val_null!(arrow::datatypes::Int8Type),
            DataType::Int16 => check_dict_val_null!(arrow::datatypes::Int16Type),
            DataType::Int32 => check_dict_val_null!(arrow::datatypes::Int32Type),
            DataType::Int64 => check_dict_val_null!(arrow::datatypes::Int64Type),
            DataType::UInt8 => check_dict_val_null!(arrow::datatypes::UInt8Type),
            DataType::UInt16 => check_dict_val_null!(arrow::datatypes::UInt16Type),
            DataType::UInt32 => check_dict_val_null!(arrow::datatypes::UInt32Type),
            DataType::UInt64 => check_dict_val_null!(arrow::datatypes::UInt64Type),
            _ => {}
        }
    }
    false
}

/// Returns `true` when `row` is valid under `validity`.
#[inline]
fn tile_validity_is_valid(validity: TileValidity<'_>, row: usize) -> bool {
    match validity {
        TileValidity::AllValid => true,
        TileValidity::AllNull => false,
        TileValidity::Mask(mask) => mask[row],
    }
}

/// Looks up `code` in `flat` when `valid` is `true`, returning `Ok(None)` for
/// SQL `NULL` and an internal error if `code` is out of bounds.
#[inline]
fn extract_flat_dict_bytes(
    flat: &FlatDict,
    valid: bool,
    code: u32,
) -> DataFusionResult<Option<&[u8]>> {
    if !valid {
        return Ok(None);
    }
    let bytes = flat.get_bytes(code).ok_or_else(|| {
        DataFusionError::Internal(format!(
            "dictionary code {code} out of bounds for flat dict len={}",
            flat.len()
        ))
    })?;
    Ok(Some(bytes))
}

impl TileColumn<'_> {
    /// Returns `true` when row `row` is SQL `NULL`.
    #[inline]
    fn is_null(&self, row: usize) -> bool {
        match self {
            Self::I8(t) => !tile_validity_is_valid(t.validity, row),
            Self::I16(t) => !tile_validity_is_valid(t.validity, row),
            Self::I32(t) => !tile_validity_is_valid(t.validity, row),
            Self::I64(t) => !tile_validity_is_valid(t.validity, row),
            Self::U8(t) => !tile_validity_is_valid(t.validity, row),
            Self::U16(t) => !tile_validity_is_valid(t.validity, row),
            Self::U32(t) => !tile_validity_is_valid(t.validity, row),
            Self::U64(t) => !tile_validity_is_valid(t.validity, row),
            Self::DictFlatU32 { codes, .. } => !tile_validity_is_valid(codes.validity, row),
            Self::DictFlatU16 { codes, .. } => !tile_validity_is_valid(codes.validity, row),
            Self::DictFlatU8 { codes, .. } => !tile_validity_is_valid(codes.validity, row),
            Self::DictVarBinViewU32 {
                validity, codes, ..
            } => {
                !tile_validity_is_valid(codes.validity, row)
                    || !validity.value(codes.values[row] as usize)
            }
            Self::DictVarBinViewU16 {
                validity, codes, ..
            } => {
                !tile_validity_is_valid(codes.validity, row)
                    || !validity.value(usize::from(codes.values[row]))
            }
            Self::DictVarBinViewU8 {
                validity, codes, ..
            } => {
                !tile_validity_is_valid(codes.validity, row)
                    || !validity.value(usize::from(codes.values[row]))
            }
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                ancestor_mask.is_some_and(|m| !m.value(mask_offset + row))
                    || arrow_value_is_null(*array, offset + row)
            }
        }
    }

    /// Extracts a non-null `i32` value at `row`.
    #[inline]
    fn extract_i32(&self, row: usize) -> DataFusionResult<Option<i32>> {
        match self {
            Self::I8(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i32::from(t.values[row])))
            }
            Self::I16(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i32::from(t.values[row])))
            }
            Self::I32(t) => Ok(tile_validity_is_valid(t.validity, row).then(|| t.values[row])),
            Self::U8(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i32::from(t.values[row])))
            }
            Self::U16(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i32::from(t.values[row])))
            }
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                if ancestor_mask.is_some_and(|m| !m.value(mask_offset + row)) {
                    return Ok(None);
                }
                extract_i32_value(*array, offset + row)
            }
            _ => Err(DataFusionError::Execution(
                "unsupported tile column representation for i32 distinct value".to_owned(),
            )),
        }
    }
}

/// Contiguous non-null integer slice covering `0..num_rows` resolved once per
/// tile from either a prepared primitive tile or an Arrow primitive array
/// without an ancestor mask.
enum ContiguousIntSlice<'a> {
    /// Non-null `i8` values.
    I8(&'a [i8]),
    /// Non-null `i16` values.
    I16(&'a [i16]),
    /// Non-null `i32` (or `Date32`) values.
    I32(&'a [i32]),
    /// Non-null `i64` (or `Date64` / `Timestamp`) values.
    I64(&'a [i64]),
    /// Non-null `u8` values.
    U8(&'a [u8]),
    /// Non-null `u16` values.
    U16(&'a [u16]),
    /// Non-null `u32` values.
    U32(&'a [u32]),
}

/// Contiguous non-null unsigned integer slice convertible to `u64` covering
/// `0..num_rows` resolved once per tile.
enum ContiguousU64Slice<'a> {
    /// Non-null `u8` values.
    U8(&'a [u8]),
    /// Non-null `u16` values.
    U16(&'a [u16]),
    /// Non-null `u32` values.
    U32(&'a [u32]),
    /// Non-null `u64` values.
    U64(&'a [u64]),
}

/// Validity view resolved once per tile for a typed nullable primitive slice.
#[derive(Clone, Copy)]
enum ResolvedPrimValidity<'a> {
    /// Every row in `0..num_rows` is valid.
    AllValid,
    /// Every row in `0..num_rows` is `NULL`.
    AllNull,
    /// Prepared primitive tile validity mask indexed directly by `row`.
    TileMask(&'a [bool]),
    /// Arrow array null buffer (indexed by `offset + row`) combined with an
    /// optional ancestor struct validity mask (indexed by `mask_offset + row`).
    Arrow {
        /// Optional Arrow null buffer.
        nulls: Option<&'a arrow::buffer::NullBuffer>,
        /// Row offset inside `nulls`.
        offset: usize,
        /// Optional ancestor struct validity mask.
        ancestor_mask: Option<&'a Mask>,
        /// Row offset inside `ancestor_mask`.
        mask_offset: usize,
    },
}

impl ResolvedPrimValidity<'_> {
    /// Returns `true` when `row` is non-null.
    ///
    /// # Panics
    ///
    /// Panics if `row` is out of bounds for the underlying tile mask, Arrow
    /// null buffer (`offset + row`), or ancestor validity mask
    /// (`mask_offset + row`).
    #[inline]
    fn is_valid(&self, row: usize) -> bool {
        match *self {
            Self::AllValid => true,
            Self::AllNull => false,
            Self::TileMask(mask) => mask[row],
            Self::Arrow {
                nulls,
                offset,
                ancestor_mask,
                mask_offset,
            } => {
                if ancestor_mask.is_some_and(|m| !m.value(mask_offset + row)) {
                    return false;
                }
                nulls.is_none_or(|n| n.is_valid(offset + row))
            }
        }
    }
}

/// Typed primitive slice resolved once per tile (including nullable Arrow
/// arrays) so per-row ingestion never performs dynamic type dispatch or
/// downcasts.
enum ResolvedIntValues<'a> {
    /// `i8` values aligned to `0..num_rows`.
    I8(&'a [i8]),
    /// `i16` values aligned to `0..num_rows`.
    I16(&'a [i16]),
    /// `i32` / `Date32` values aligned to `0..num_rows`.
    I32(&'a [i32]),
    /// `i64` / `Date64` / `Timestamp` values aligned to `0..num_rows`.
    I64(&'a [i64]),
    /// `u8` values aligned to `0..num_rows`.
    U8(&'a [u8]),
    /// `u16` values aligned to `0..num_rows`.
    U16(&'a [u16]),
    /// `u32` values aligned to `0..num_rows`.
    U32(&'a [u32]),
    /// `u64` values aligned to `0..num_rows`.
    U64(&'a [u64]),
}

/// Once-per-tile resolved nullable primitive column combining a typed slice and
/// validity view with zero per-row dynamic downcasts.
struct ResolvedNullablePrimCol<'a> {
    /// Contiguous typed values slice covering `0..num_rows`.
    values: ResolvedIntValues<'a>,
    /// Per-row validity view.
    validity: ResolvedPrimValidity<'a>,
}

impl ResolvedNullablePrimCol<'_> {
    /// Reads row `row` as `Option<i64>` without dynamic dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the underlying slice is `U64`,
    /// which cannot widen losslessly into `i64`.
    ///
    /// # Panics
    ///
    /// Panics if `row` is out of bounds for the resolved tile length (`0..num_rows`).
    #[inline]
    fn get_i64(&self, row: usize) -> DataFusionResult<Option<i64>> {
        if !self.validity.is_valid(row) {
            return Ok(None);
        }
        match self.values {
            ResolvedIntValues::I8(s) => Ok(Some(i64::from(s[row]))),
            ResolvedIntValues::I16(s) => Ok(Some(i64::from(s[row]))),
            ResolvedIntValues::I32(s) => Ok(Some(i64::from(s[row]))),
            ResolvedIntValues::I64(s) => Ok(Some(s[row])),
            ResolvedIntValues::U8(s) => Ok(Some(i64::from(s[row]))),
            ResolvedIntValues::U16(s) => Ok(Some(i64::from(s[row]))),
            ResolvedIntValues::U32(s) => Ok(Some(i64::from(s[row]))),
            ResolvedIntValues::U64(_) => Err(DataFusionError::Execution(
                "unsupported u64 column for i64 extraction".to_owned(),
            )),
        }
    }

    /// Reads row `row` as `Option<i32>` without dynamic dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the underlying slice cannot
    /// widen losslessly into `i32`.
    ///
    /// # Panics
    ///
    /// Panics if `row` is out of bounds for the resolved tile length (`0..num_rows`).
    #[inline]
    fn get_i32(&self, row: usize) -> DataFusionResult<Option<i32>> {
        if !self.validity.is_valid(row) {
            return Ok(None);
        }
        match self.values {
            ResolvedIntValues::I8(s) => Ok(Some(i32::from(s[row]))),
            ResolvedIntValues::I16(s) => Ok(Some(i32::from(s[row]))),
            ResolvedIntValues::I32(s) => Ok(Some(s[row])),
            ResolvedIntValues::U8(s) => Ok(Some(i32::from(s[row]))),
            ResolvedIntValues::U16(s) => Ok(Some(i32::from(s[row]))),
            _ => Err(DataFusionError::Execution(
                "unsupported column width for i32 extraction".to_owned(),
            )),
        }
    }

    /// Reads row `row` as `Option<u64>` without dynamic dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the underlying slice is signed.
    ///
    /// # Panics
    ///
    /// Panics if `row` is out of bounds for the resolved tile length (`0..num_rows`).
    #[inline]
    fn get_u64(&self, row: usize) -> DataFusionResult<Option<u64>> {
        if !self.validity.is_valid(row) {
            return Ok(None);
        }
        match self.values {
            ResolvedIntValues::U8(s) => Ok(Some(u64::from(s[row]))),
            ResolvedIntValues::U16(s) => Ok(Some(u64::from(s[row]))),
            ResolvedIntValues::U32(s) => Ok(Some(u64::from(s[row]))),
            ResolvedIntValues::U64(s) => Ok(Some(s[row])),
            _ => Err(DataFusionError::Execution(
                "unsupported signed column for u64 extraction".to_owned(),
            )),
        }
    }
}

impl TileColumn<'_> {
    /// Returns a contiguous non-null [`ContiguousIntSlice`] convertible to `i64`
    /// covering `0..num_rows` when this column is an all-valid primitive integer
    /// tile or a non-null Arrow integer/temporal array without an ancestor mask.
    #[inline]
    fn as_contiguous_i64_convertible(&self, num_rows: usize) -> Option<ContiguousIntSlice<'_>> {
        match self {
            Self::I8(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousIntSlice::I8)
            }
            Self::I16(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousIntSlice::I16)
            }
            Self::I32(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousIntSlice::I32)
            }
            Self::I64(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousIntSlice::I64)
            }
            Self::U8(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousIntSlice::U8)
            }
            Self::U16(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousIntSlice::U16)
            }
            Self::U32(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousIntSlice::U32)
            }
            Self::Arrow {
                array,
                offset,
                ancestor_mask: None,
                ..
            } if array.null_count() == 0 => {
                let end = offset.checked_add(num_rows)?;
                match array.data_type() {
                    DataType::Int8 => array
                        .as_any()
                        .downcast_ref::<Int8Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I8),
                    DataType::Int16 => array
                        .as_any()
                        .downcast_ref::<Int16Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I16),
                    DataType::Int32 => array
                        .as_any()
                        .downcast_ref::<Int32Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I32),
                    DataType::Date32 => array
                        .as_any()
                        .downcast_ref::<Date32Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I32),
                    DataType::Int64 => array
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I64),
                    DataType::Date64 => array
                        .as_any()
                        .downcast_ref::<Date64Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I64),
                    DataType::Timestamp(TimeUnit::Second, _) => array
                        .as_any()
                        .downcast_ref::<TimestampSecondArray>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I64),
                    DataType::Timestamp(TimeUnit::Millisecond, _) => array
                        .as_any()
                        .downcast_ref::<TimestampMillisecondArray>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I64),
                    DataType::Timestamp(TimeUnit::Microsecond, _) => array
                        .as_any()
                        .downcast_ref::<TimestampMicrosecondArray>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I64),
                    DataType::Timestamp(TimeUnit::Nanosecond, _) => array
                        .as_any()
                        .downcast_ref::<TimestampNanosecondArray>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I64),
                    DataType::UInt8 => array
                        .as_any()
                        .downcast_ref::<UInt8Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::U8),
                    DataType::UInt16 => array
                        .as_any()
                        .downcast_ref::<UInt16Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::U16),
                    DataType::UInt32 => array
                        .as_any()
                        .downcast_ref::<UInt32Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::U32),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Returns a contiguous non-null [`ContiguousU64Slice`] convertible to `u64`
    /// covering `0..num_rows` when this column is an all-valid unsigned integer
    /// tile or a non-null Arrow unsigned integer array without an ancestor mask.
    #[inline]
    fn as_contiguous_u64_convertible(&self, num_rows: usize) -> Option<ContiguousU64Slice<'_>> {
        match self {
            Self::U8(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousU64Slice::U8)
            }
            Self::U16(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousU64Slice::U16)
            }
            Self::U32(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousU64Slice::U32)
            }
            Self::U64(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousU64Slice::U64)
            }
            Self::Arrow {
                array,
                offset,
                ancestor_mask: None,
                ..
            } if array.null_count() == 0 => {
                let end = offset.checked_add(num_rows)?;
                match array.data_type() {
                    DataType::UInt8 => array
                        .as_any()
                        .downcast_ref::<UInt8Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousU64Slice::U8),
                    DataType::UInt16 => array
                        .as_any()
                        .downcast_ref::<UInt16Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousU64Slice::U16),
                    DataType::UInt32 => array
                        .as_any()
                        .downcast_ref::<UInt32Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousU64Slice::U32),
                    DataType::UInt64 => array
                        .as_any()
                        .downcast_ref::<UInt64Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousU64Slice::U64),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Resolves this column once per tile into a [`ResolvedNullablePrimCol`]
    /// (covering both prepared primitive tiles and nullable Arrow integer/temporal
    /// arrays) so per-row ingestion avoids repeated `data_type()` matching and
    /// `as_any().downcast_ref()` calls.
    #[inline]
    fn resolve_nullable_prim(&self, num_rows: usize) -> Option<ResolvedNullablePrimCol<'_>> {
        /// Maps a prepared primitive tile's [`TileValidity`] into a
        /// [`ResolvedPrimValidity`] view with matching lifetime.
        fn map_tile_validity(v: TileValidity<'_>) -> ResolvedPrimValidity<'_> {
            match v {
                TileValidity::AllValid => ResolvedPrimValidity::AllValid,
                TileValidity::AllNull => ResolvedPrimValidity::AllNull,
                TileValidity::Mask(m) => ResolvedPrimValidity::TileMask(m),
            }
        }
        match self {
            Self::I8(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::I8(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::I16(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::I16(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::I32(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::I32(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::I64(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::I64(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::U8(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::U8(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::U16(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::U16(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::U32(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::U32(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::U64(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::U64(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                let end = offset.checked_add(num_rows)?;
                let values = match array.data_type() {
                    DataType::Int8 => ResolvedIntValues::I8(
                        array
                            .as_any()
                            .downcast_ref::<Int8Array>()?
                            .values()
                            .get(*offset..end)?,
                    ),
                    DataType::Int16 => ResolvedIntValues::I16(
                        array
                            .as_any()
                            .downcast_ref::<Int16Array>()?
                            .values()
                            .get(*offset..end)?,
                    ),
                    DataType::Int32 => ResolvedIntValues::I32(
                        array
                            .as_any()
                            .downcast_ref::<Int32Array>()?
                            .values()
                            .get(*offset..end)?,
                    ),
                    DataType::Date32 => ResolvedIntValues::I32(
                        array
                            .as_any()
                            .downcast_ref::<Date32Array>()?
                            .values()
                            .get(*offset..end)?,
                    ),
                    DataType::Int64 => ResolvedIntValues::I64(
                        array
                            .as_any()
                            .downcast_ref::<Int64Array>()?
                            .values()
                            .get(*offset..end)?,
                    ),
                    DataType::Date64 => ResolvedIntValues::I64(
                        array
                            .as_any()
                            .downcast_ref::<Date64Array>()?
                            .values()
                            .get(*offset..end)?,
                    ),
                    DataType::Timestamp(TimeUnit::Second, _) => ResolvedIntValues::I64(
                        array
                            .as_any()
                            .downcast_ref::<TimestampSecondArray>()?
                            .values()
                            .get(*offset..end)?,
                    ),
                    DataType::Timestamp(TimeUnit::Millisecond, _) => ResolvedIntValues::I64(
                        array
                            .as_any()
                            .downcast_ref::<TimestampMillisecondArray>()?
                            .values()
                            .get(*offset..end)?,
                    ),
                    DataType::Timestamp(TimeUnit::Microsecond, _) => ResolvedIntValues::I64(
                        array
                            .as_any()
                            .downcast_ref::<TimestampMicrosecondArray>()?
                            .values()
                            .get(*offset..end)?,
                    ),
                    DataType::Timestamp(TimeUnit::Nanosecond, _) => ResolvedIntValues::I64(
                        array
                            .as_any()
                            .downcast_ref::<TimestampNanosecondArray>()?
                            .values()
                            .get(*offset..end)?,
                    ),
                    DataType::UInt8 => ResolvedIntValues::U8(
                        array
                            .as_any()
                            .downcast_ref::<UInt8Array>()?
                            .values()
                            .get(*offset..end)?,
                    ),
                    DataType::UInt16 => ResolvedIntValues::U16(
                        array
                            .as_any()
                            .downcast_ref::<UInt16Array>()?
                            .values()
                            .get(*offset..end)?,
                    ),
                    DataType::UInt32 => ResolvedIntValues::U32(
                        array
                            .as_any()
                            .downcast_ref::<UInt32Array>()?
                            .values()
                            .get(*offset..end)?,
                    ),
                    DataType::UInt64 => ResolvedIntValues::U64(
                        array
                            .as_any()
                            .downcast_ref::<UInt64Array>()?
                            .values()
                            .get(*offset..end)?,
                    ),
                    _ => return None,
                };
                let nulls = array.nulls().filter(|_| array.null_count() > 0);
                let validity = if nulls.is_none() && ancestor_mask.is_none() {
                    ResolvedPrimValidity::AllValid
                } else {
                    ResolvedPrimValidity::Arrow {
                        nulls,
                        offset: *offset,
                        ancestor_mask: *ancestor_mask,
                        mask_offset: *mask_offset,
                    }
                };
                Some(ResolvedNullablePrimCol { values, validity })
            }
            _ => None,
        }
    }

    /// Returns a contiguous non-null `&[i32]` slice covering `0..num_rows` when
    /// this column is an all-valid `i32` tile or non-null Arrow `Int32Array`
    /// without an ancestor mask, eliminating per-row dynamic downcasts.
    #[inline]
    fn as_contiguous_i32_slice(&self, num_rows: usize) -> Option<&[i32]> {
        match self {
            Self::I32(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows)
            }
            Self::Arrow {
                array,
                offset,
                ancestor_mask: None,
                ..
            } if array.null_count() == 0 => array
                .as_any()
                .downcast_ref::<Int32Array>()
                .and_then(|a| a.values().get(*offset..(*offset + num_rows))),
            _ => None,
        }
    }

    /// Returns a contiguous non-null `&[i64]` slice covering `0..num_rows` when
    /// this column is an all-valid `i64` tile or non-null Arrow `Int64Array`
    /// without an ancestor mask, eliminating per-row dynamic downcasts.
    #[inline]
    fn as_contiguous_i64_slice(&self, num_rows: usize) -> Option<&[i64]> {
        match self {
            Self::I64(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows)
            }
            Self::Arrow {
                array,
                offset,
                ancestor_mask: None,
                ..
            } if array.null_count() == 0 => array
                .as_any()
                .downcast_ref::<Int64Array>()
                .and_then(|a| a.values().get(*offset..(*offset + num_rows))),
            _ => None,
        }
    }

    /// Returns a contiguous non-null `&[u64]` slice covering `0..num_rows` when
    /// this column is a non-null `U64` tile or Arrow `UInt64Array` without an
    /// ancestor mask.
    #[inline]
    fn as_contiguous_u64_slice(&self, num_rows: usize) -> Option<&[u64]> {
        match self {
            Self::U64(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows)
            }
            Self::Arrow {
                array,
                offset,
                ancestor_mask: None,
                ..
            } if array.null_count() == 0 => array
                .as_any()
                .downcast_ref::<UInt64Array>()
                .and_then(|a| a.values().get(*offset..(*offset + num_rows))),
            _ => None,
        }
    }

    /// Returns a contiguous non-null `&[f64]` slice covering `0..num_rows` when
    /// this column is a non-null Arrow `Float64Array` without an ancestor mask.
    #[inline]
    fn as_contiguous_f64_slice(&self, num_rows: usize) -> Option<&[f64]> {
        match self {
            Self::Arrow {
                array,
                offset,
                ancestor_mask: None,
                ..
            } if array.null_count() == 0 => array
                .as_any()
                .downcast_ref::<Float64Array>()
                .and_then(|a| a.values().get(*offset..(*offset + num_rows))),
            _ => None,
        }
    }

    /// Extracts a non-null `i64` value at `row`.
    #[inline]
    fn extract_i64(&self, row: usize) -> DataFusionResult<Option<i64>> {
        match self {
            Self::I8(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])))
            }
            Self::I16(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])))
            }
            Self::I32(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])))
            }
            Self::I64(t) => Ok(tile_validity_is_valid(t.validity, row).then(|| t.values[row])),
            Self::U8(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])))
            }
            Self::U16(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])))
            }
            Self::U32(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])))
            }
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                if ancestor_mask.is_some_and(|m| !m.value(mask_offset + row)) {
                    return Ok(None);
                }
                extract_i64_value(*array, offset + row)
            }
            _ => Err(DataFusionError::Execution(
                "unsupported tile column representation for i64 value".to_owned(),
            )),
        }
    }

    /// Extracts a non-null `u64` value at `row`.
    #[inline]
    fn extract_u64(&self, row: usize) -> DataFusionResult<Option<u64>> {
        match self {
            Self::U8(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| u64::from(t.values[row])))
            }
            Self::U16(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| u64::from(t.values[row])))
            }
            Self::U32(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| u64::from(t.values[row])))
            }
            Self::U64(t) => Ok(tile_validity_is_valid(t.validity, row).then(|| t.values[row])),
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                if ancestor_mask.is_some_and(|m| !m.value(mask_offset + row)) {
                    return Ok(None);
                }
                extract_u64_value(*array, offset + row)
            }
            _ => Err(DataFusionError::Execution(
                "unsupported tile column representation for u64 value".to_owned(),
            )),
        }
    }

    /// Extracts a non-null `f64` value at `row`.
    #[inline]
    fn extract_f64(&self, row: usize) -> DataFusionResult<Option<f64>> {
        match self {
            Self::I8(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| f64::from(t.values[row])))
            }
            Self::I16(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| f64::from(t.values[row])))
            }
            Self::I32(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| f64::from(t.values[row])))
            }
            Self::I64(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| t.values[row] as f64))
            }
            Self::U8(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| f64::from(t.values[row])))
            }
            Self::U16(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| f64::from(t.values[row])))
            }
            Self::U32(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| f64::from(t.values[row])))
            }
            Self::U64(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| t.values[row] as f64))
            }
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                if ancestor_mask.is_some_and(|m| !m.value(mask_offset + row)) {
                    return Ok(None);
                }
                extract_f64_value(*array, offset + row)
            }
            _ => Err(DataFusionError::Execution(
                "unsupported tile column representation for numeric rider".to_owned(),
            )),
        }
    }

    /// Extracts a non-null byte slice at `row` from a flat dictionary or Arrow column.
    #[inline]
    fn extract_bytes(&self, row: usize) -> DataFusionResult<Option<&[u8]>> {
        match self {
            Self::DictFlatU32 { dict, codes } => extract_flat_dict_bytes(
                dict.flat(),
                tile_validity_is_valid(codes.validity, row),
                codes.values[row],
            ),
            Self::DictFlatU16 { dict, codes } => extract_flat_dict_bytes(
                dict.flat(),
                tile_validity_is_valid(codes.validity, row),
                u32::from(codes.values[row]),
            ),
            Self::DictFlatU8 { dict, codes } => extract_flat_dict_bytes(
                dict.flat(),
                tile_validity_is_valid(codes.validity, row),
                u32::from(codes.values[row]),
            ),
            Self::DictVarBinViewU32 {
                dict,
                validity,
                codes,
                ..
            } => {
                if !tile_validity_is_valid(codes.validity, row) {
                    return Ok(None);
                }
                let idx = usize::try_from(codes.values[row]).map_err(|_| {
                    DataFusionError::Internal("dictionary code exceeds usize".to_owned())
                })?;
                if idx >= dict.len() {
                    return Err(DataFusionError::Internal(format!(
                        "dictionary code {} out of bounds for varbinview dict len={}",
                        codes.values[row],
                        dict.len()
                    )));
                }
                Ok(validity.value(idx).then(|| dict.bytes_at(idx)))
            }
            Self::DictVarBinViewU16 {
                dict,
                validity,
                codes,
                ..
            } => {
                if !tile_validity_is_valid(codes.validity, row) {
                    return Ok(None);
                }
                let idx = usize::from(codes.values[row]);
                if idx >= dict.len() {
                    return Err(DataFusionError::Internal(format!(
                        "dictionary code {} out of bounds for varbinview dict len={}",
                        codes.values[row],
                        dict.len()
                    )));
                }
                Ok(validity.value(idx).then(|| dict.bytes_at(idx)))
            }
            Self::DictVarBinViewU8 {
                dict,
                validity,
                codes,
                ..
            } => {
                if !tile_validity_is_valid(codes.validity, row) {
                    return Ok(None);
                }
                let idx = usize::from(codes.values[row]);
                if idx >= dict.len() {
                    return Err(DataFusionError::Internal(format!(
                        "dictionary code {} out of bounds for varbinview dict len={}",
                        codes.values[row],
                        dict.len()
                    )));
                }
                Ok(validity.value(idx).then(|| dict.bytes_at(idx)))
            }
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                if ancestor_mask.is_some_and(|m| !m.value(mask_offset + row)) {
                    return Ok(None);
                }
                extract_bytes_value(*array, offset + row)
            }
            _ => Err(DataFusionError::Execution(
                "unsupported tile column representation for bytes value".to_owned(),
            )),
        }
    }

    /// Extracts row `row` into a [`FusedGroupKey`], pre-admitting any arena
    /// growth through `budget` before interning byte keys into `arena`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if arena growth exceeds
    /// the query memory pool, or [`DataFusionError::Execution`] for unsupported
    /// types.
    #[inline]
    fn extract_group_key(
        &self,
        row: usize,
        str_interner: &mut BoundedStringInterner,
        arena: &mut ByteArena,
        hasher: &LocalByteHasher,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<FusedGroupKey> {
        match self {
            Self::I8(t) => Ok(FusedGroupKey::Int64(
                tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])),
            )),
            Self::I16(t) => Ok(FusedGroupKey::Int64(
                tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])),
            )),
            Self::I32(t) => Ok(FusedGroupKey::Int64(
                tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])),
            )),
            Self::I64(t) => Ok(FusedGroupKey::Int64(
                tile_validity_is_valid(t.validity, row).then(|| t.values[row]),
            )),
            Self::U8(t) => Ok(FusedGroupKey::Int64(
                tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])),
            )),
            Self::U16(t) => Ok(FusedGroupKey::Int64(
                tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])),
            )),
            Self::U32(t) => Ok(FusedGroupKey::Int64(
                tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])),
            )),
            Self::U64(t) => Ok(FusedGroupKey::UInt64(
                tile_validity_is_valid(t.validity, row).then(|| t.values[row]),
            )),
            Self::DictFlatU32 { .. }
            | Self::DictFlatU16 { .. }
            | Self::DictFlatU8 { .. }
            | Self::DictVarBinViewU32 { .. }
            | Self::DictVarBinViewU16 { .. }
            | Self::DictVarBinViewU8 { .. } => match self.extract_bytes(row)? {
                Some(bytes) => Ok(FusedGroupKey::Str(Some(
                    str_interner.try_intern(bytes, arena, hasher, budget)?,
                ))),
                None => Ok(FusedGroupKey::Str(None)),
            },
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                let idx = offset + row;
                if ancestor_mask.is_some_and(|m| !m.value(mask_offset + row)) {
                    let logical = match array.data_type() {
                        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
                        other => other,
                    };
                    return Ok(match logical {
                        DataType::UInt64 => FusedGroupKey::UInt64(None),
                        DataType::Utf8
                        | DataType::LargeUtf8
                        | DataType::Utf8View
                        | DataType::Binary
                        | DataType::LargeBinary
                        | DataType::BinaryView => FusedGroupKey::Str(None),
                        _ => FusedGroupKey::Int64(None),
                    });
                }
                extract_group_key(*array, idx, str_interner, arena, hasher, budget)
            }
        }
    }
}

/// Merged group vector returned from single-worker [`FusedDistinctAggregator::run_merge`].
enum RetainedMergeGroups {
    /// Standard [`FusedGroupKey`] merged groups.
    Standard(Vec<MergedGroup<FusedGroupKey>>),
    /// Compact zero-copy [`DictCodeRef`] merged groups.
    Dict(Vec<DictMergedGroup>),
}

#[cfg(test)]
impl RetainedMergeGroups {
    /// Returns `true` when zero merged groups are held.
    #[must_use]
    fn is_empty(&self) -> bool {
        match self {
            Self::Standard(gs) => gs.is_empty(),
            Self::Dict(gs) => gs.is_empty(),
        }
    }
}

/// Merged output paired with its live reservation owners so returned groups
/// and the backing [`ByteArena`] / [`DictRegistry`] remain continuously
/// governed by the query memory pool through final output batch emission with
/// zero release/reacquire gap.
struct RetainedMergeOutput {
    /// Backing byte arena for string/binary group keys.
    arena: ByteArena,
    /// Query-scoped immutable dictionary handles retained until drop.
    dicts: DictRegistry,
    /// Merged groups (consolidated to at most 1 row for global aggregates).
    groups: RetainedMergeGroups,
    /// Live ingest reservation pool retained (shrunk to `arena + dicts` bytes)
    /// until [`Self::arena`] and [`Self::dicts`] drop.
    _arena_reservation: IngestReservationPool,
    /// Live reservations covering [`Self::groups`] until drop.
    _group_reservations: Vec<TrackedReservation>,
}

/// Stateful fused `COUNT(DISTINCT)` + ordinary aggregate rider accumulator
/// supporting both `Single` and `Partial -> Final` execution with full
/// [`TrackedReservation`] memory governance.
pub(crate) struct FusedDistinctAggregator {
    /// Immutable aggregate specification.
    spec: FusedDistinctSpec,
    /// Query-owned DataFusion memory pool.
    memory_pool: Arc<dyn MemoryPool>,
    /// Worker-local byte arena backing string/binary group keys and distinct values.
    arena: ByteArena,
    /// Query-scoped dictionary registry retaining immutable dictionary handles
    /// so dictionary-backed strings never copy bytes into [`Self::arena`].
    dict_registry: DictRegistry,
    /// Fixed-seed byte hasher shared across ingest and merge.
    hasher: LocalByteHasher,
    /// Specialized global (`()`) or grouped (`FusedGroupKey`) stream & rider state.
    stream_set: DistinctStreamSet,
    /// Per-worker generation-based dictionary cache for string/binary group keys.
    group_dict_cache: DictCodeCache,
    /// Per-worker zero-copy dictionary cache for [`DictCodeRef`] group keys.
    dict_group_cache: DictGroupCodeCache,
    /// Per-worker generation-based dictionary caches for each distinct column.
    distinct_dict_caches: Vec<DictCodeCache>,
    /// Bounded worker-local content-addressed interner for non-dictionary
    /// `ArrowFallback` string/binary group keys and distinct values.
    str_interner: BoundedStringInterner,
    /// Reusable per-batch/tile group-key scratch buffer (`Grouped` mode).
    row_keys_scratch: Vec<FusedGroupKey>,
    /// Reusable per-batch/tile dictionary group-key scratch buffer (`GroupedDict` mode).
    row_dict_keys_scratch: Vec<DictCodeRef>,
    /// Reusable per-batch/tile specialized primitive group-key scratch buffer
    /// (`GroupedInt64` mode).
    row_i64_keys_scratch: Vec<Int64GroupKey>,
    /// Reusable per-batch/tile group-hash scratch buffer (unused in global mode).
    row_hashes_scratch: Vec<u64>,
    /// Reusable per-batch/tile resolved group-slot scratch buffer for columnar
    /// rider folding (used when grouped with `riders.len() > 0`).
    row_slots_scratch: Vec<usize>,
    /// Reusable per-batch/tile non-null distinct mask (used only when
    /// grouped with 0 riders and `distincts.len() > 1`).
    row_any_distinct_scratch: Vec<bool>,
    /// Cached ordinary rider kinds matching `spec.riders`.
    rider_kinds: Vec<RiderKind>,
    /// Optional work-diagnostic counter for [`FUSED_DISTINCT_RIDER_ROWS_METRIC`].
    diag_rider_rows: Option<Count>,
    /// Total selected rows consumed by this aggregator.
    consumed_rows: usize,
    /// Local per-worker count of non-dictionary key/distinct hashes computed
    /// across ingested tiles and full-dictionary fast paths (zero per-row atomics).
    hashes_computed: usize,
    /// Local per-worker count of proven full-dictionary domains admitted onto
    /// cached [`DictOwnerRuns`] handles without visiting per-row codes.
    full_dict_owner_run_hits: usize,
    /// Local per-worker count of rows whose dictionary codes or raw byte values
    /// were visited on the per-row global bytes distinct fallback path.
    row_code_visits: usize,
    /// Local per-worker count of global bytes distinct tiles/batches that fell
    /// back to per-row code or raw byte ingestion instead of full-dictionary
    /// owner-run admission.
    fallback_hits: usize,
    /// Optional shared cache of prepared bucket-ordered dictionary-owner runs
    /// reused across warm global `COUNT(DISTINCT bytes)` executions.
    owner_run_cache: Option<Arc<DictOwnerRunCache>>,
    /// Live ingest memory reservation declared last so Rust's field drop order
    /// frees all governed backing allocations (arena, dictionary registry,
    /// streams, caches, and scratch buffers) BEFORE releasing memory back to
    /// the query pool.
    ingest_reservation: TrackedReservation,
}

impl FusedDistinctAggregator {
    /// Creates a new single-worker [`FusedDistinctAggregator`] governed by
    /// `memory_pool`.
    #[must_use]
    pub(crate) fn new(
        spec: FusedDistinctSpec,
        memory_pool: Arc<dyn MemoryPool>,
        diag_rider_rows: Option<Count>,
    ) -> Self {
        Self::new_for_worker(spec, memory_pool, diag_rider_rows, 0)
    }

    /// Creates a new worker-local [`FusedDistinctAggregator`] tagged with
    /// `worker_id` so multiple workers can scan in parallel and combine their
    /// [`ByteArena`]s in `O(W)` with zero byte copies.
    #[must_use]
    pub(crate) fn new_for_worker(
        spec: FusedDistinctSpec,
        memory_pool: Arc<dyn MemoryPool>,
        diag_rider_rows: Option<Count>,
        worker_id: u32,
    ) -> Self {
        let rider_kinds: Vec<RiderKind> = spec.riders.iter().map(|r| r.kind.clone()).collect();
        let num_distincts = spec.distincts.len();
        let stream_set = match &spec.group_col {
            None => {
                let riders = rider_kinds.iter().map(RiderState::for_kind).collect();
                let streams = spec
                    .distincts
                    .iter()
                    .map(|d| TypedDistinctStream::new(d.val_kind, true))
                    .collect();
                let dict_streams = (0..num_distincts)
                    .map(|_| GlobalDictStream::new())
                    .collect();
                DistinctStreamSet::Global {
                    riders,
                    streams,
                    dict_streams,
                }
            }
            Some((_, dt)) if is_int64_group_type(dt) => {
                let streams = spec
                    .distincts
                    .iter()
                    .map(|d| TypedDistinctStream::new(d.val_kind, false))
                    .collect();
                DistinctStreamSet::GroupedInt64 {
                    groups: WorkerGroupTable::new(&rider_kinds),
                    streams,
                }
            }
            Some((_, dt)) if is_str_group_type(dt) => {
                let streams = spec
                    .distincts
                    .iter()
                    .map(|d| TypedDictDistinctStream::new(d.val_kind))
                    .collect();
                DistinctStreamSet::GroupedDict {
                    groups: DictWorkerGroupTable::new(&rider_kinds),
                    streams,
                }
            }
            Some(_) => {
                let streams = spec
                    .distincts
                    .iter()
                    .map(|d| TypedDistinctStream::new(d.val_kind, false))
                    .collect();
                DistinctStreamSet::Grouped {
                    groups: WorkerGroupTable::new(&rider_kinds),
                    streams,
                }
            }
        };
        let ingest_reservation =
            TrackedReservation::new(format!("FusedDistinct::ingest[{worker_id}]"), &memory_pool);
        Self {
            spec,
            memory_pool,
            ingest_reservation,
            arena: ByteArena::for_worker(worker_id),
            dict_registry: DictRegistry::for_worker(worker_id),
            hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            stream_set,
            group_dict_cache: DictCodeCache::default(),
            dict_group_cache: DictGroupCodeCache::default(),
            distinct_dict_caches: (0..num_distincts)
                .map(|_| DictCodeCache::default())
                .collect(),
            str_interner: BoundedStringInterner::default(),
            row_keys_scratch: Vec::new(),
            row_dict_keys_scratch: Vec::new(),
            row_i64_keys_scratch: Vec::new(),
            row_hashes_scratch: Vec::new(),
            row_slots_scratch: Vec::new(),
            row_any_distinct_scratch: Vec::new(),
            rider_kinds,
            diag_rider_rows,
            consumed_rows: 0,
            hashes_computed: 0,
            full_dict_owner_run_hits: 0,
            row_code_visits: 0,
            fallback_hits: 0,
            owner_run_cache: None,
        }
    }

    /// Attaches a shared [`DictOwnerRunCache`] so proven fully referenced
    /// dictionaries reuse pre-bucketed immutable owner runs across warm
    /// global `COUNT(DISTINCT bytes)` executions.
    pub(crate) fn set_owner_run_cache(&mut self, cache: Arc<DictOwnerRunCache>) {
        self.owner_run_cache = Some(cache);
    }

    /// Returns the number of proven full-dictionary domains admitted onto
    /// cached [`DictOwnerRuns`] handles by this worker.
    #[inline]
    #[must_use]
    pub(crate) fn full_dict_owner_run_hits(&self) -> usize {
        self.full_dict_owner_run_hits
    }

    /// Returns the number of rows whose codes or raw bytes were visited on the
    /// global bytes distinct fallback path by this worker.
    #[inline]
    #[must_use]
    pub(crate) fn row_code_visits(&self) -> usize {
        self.row_code_visits
    }

    /// Returns the number of bytes allocated/copied into this worker's query
    /// [`ByteArena`] (zero when all inputs use dictionary owner runs).
    #[inline]
    #[must_use]
    pub(crate) fn arena_copied_bytes(&self) -> usize {
        self.arena.allocated_bytes()
    }

    /// Returns the number of global bytes distinct tiles/batches that fell
    /// back to per-row code or raw byte ingestion on this worker.
    #[inline]
    #[must_use]
    pub(crate) fn fallback_hits(&self) -> usize {
        self.fallback_hits
    }

    /// Returns total key/value hashes computed by this worker across direct
    /// non-dictionary ingest, string interner probes, and dictionary-code cache misses.
    #[inline]
    #[must_use]
    pub(crate) fn hashes_computed(&self) -> usize {
        self.hashes_computed
            .saturating_add(self.str_interner.hashes_computed)
            .saturating_add(self.group_dict_cache.hashes_computed)
            .saturating_add(self.dict_group_cache.hashes_computed)
            .saturating_add(
                self.distinct_dict_caches
                    .iter()
                    .map(|c| c.hashes_computed)
                    .sum::<usize>(),
            )
    }

    /// Returns total dictionary slices bound/materialized by this worker.
    #[inline]
    #[must_use]
    pub(crate) fn dict_slices_materialized(&self) -> usize {
        self.group_dict_cache
            .dict_binds
            .saturating_add(self.dict_group_cache.dict_binds)
            .saturating_add(
                self.distinct_dict_caches
                    .iter()
                    .map(|c| c.dict_binds)
                    .sum::<usize>(),
            )
    }

    /// Returns total selected rows consumed by this aggregator.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn consumed_rows(&self) -> usize {
        self.consumed_rows
    }

    /// Returns the number of unique groups stored in the worker-local group
    /// table (`0` in global mode).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn worker_group_count(&self) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global { .. } => 0,
            DistinctStreamSet::GroupedInt64 { groups, .. } => groups.len(),
            DistinctStreamSet::GroupedDict { groups, .. } => groups.len(),
            DistinctStreamSet::Grouped { groups, .. } => groups.len(),
        }
    }

    /// Returns the total used byte length in this aggregator's byte arena.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn arena_len_bytes(&self) -> usize {
        self.arena.len_bytes()
    }

    /// Returns the total allocated heap bytes in this aggregator's byte arena.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn arena_allocated_bytes(&self) -> usize {
        self.arena.allocated_bytes()
    }

    /// Returns total fallback string interner hits that avoided copying into
    /// [`ByteArena`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn str_interner_hits(&self) -> usize {
        self.str_interner.hits
    }

    /// Returns total calls into [`BoundedStringInterner::try_intern`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn str_interner_calls(&self) -> usize {
        self.str_interner.hashes_computed
    }

    /// Returns total pairs scattered into partition blocks across all distinct
    /// streams (after the 1-register cache and [`LocalDedupFront`]).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn total_scattered_pairs(&self) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global {
                streams,
                dict_streams,
                ..
            } => streams
                .iter()
                .map(TypedDistinctStream::scattered_pairs)
                .sum::<usize>()
                .saturating_add(
                    dict_streams
                        .iter()
                        .map(|ds| ds.scattered_entries)
                        .sum::<usize>(),
                ),
            DistinctStreamSet::GroupedInt64 { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::scattered_pairs)
                .sum(),
            DistinctStreamSet::GroupedDict { streams, .. } => streams
                .iter()
                .map(TypedDictDistinctStream::scattered_pairs)
                .sum(),
            DistinctStreamSet::Grouped { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::scattered_pairs)
                .sum(),
        }
    }

    /// Returns total non-adjacent duplicates absorbed by [`LocalDedupFront`]
    /// across all distinct streams before SWWC scatter.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn total_dedup_front_hits(&self) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global {
                streams,
                dict_streams,
                ..
            } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_hits)
                .sum::<usize>()
                .saturating_add(
                    dict_streams
                        .iter()
                        .map(|ds| ds.dedup_front.hits)
                        .sum::<usize>(),
                ),
            DistinctStreamSet::GroupedInt64 { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_hits)
                .sum(),
            DistinctStreamSet::GroupedDict { streams, .. } => streams
                .iter()
                .map(TypedDictDistinctStream::dedup_front_hits)
                .sum(),
            DistinctStreamSet::Grouped { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_hits)
                .sum(),
        }
    }

    /// Returns total pairs that bypassed [`LocalDedupFront`] hashing and probing
    /// across all distinct streams.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn total_dedup_front_probes_skipped(&self) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global {
                streams,
                dict_streams,
                ..
            } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_probes_skipped)
                .sum::<usize>()
                .saturating_add(
                    dict_streams
                        .iter()
                        .map(|ds| ds.dedup_front.probes_skipped)
                        .sum::<usize>(),
                ),
            DistinctStreamSet::GroupedInt64 { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_probes_skipped)
                .sum(),
            DistinctStreamSet::GroupedDict { streams, .. } => streams
                .iter()
                .map(TypedDictDistinctStream::dedup_front_probes_skipped)
                .sum(),
            DistinctStreamSet::Grouped { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_probes_skipped)
                .sum(),
        }
    }

    /// Returns total direct-mapped slot evictions across all [`LocalDedupFront`]
    /// instances in this aggregator.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn total_dedup_front_evictions(&self) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global {
                streams,
                dict_streams,
                ..
            } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_evictions)
                .sum::<usize>()
                .saturating_add(
                    dict_streams
                        .iter()
                        .map(|ds| ds.dedup_front.evictions)
                        .sum::<usize>(),
                ),
            DistinctStreamSet::GroupedInt64 { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_evictions)
                .sum(),
            DistinctStreamSet::GroupedDict { streams, .. } => streams
                .iter()
                .map(TypedDictDistinctStream::dedup_front_evictions)
                .sum(),
            DistinctStreamSet::Grouped { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_evictions)
                .sum(),
        }
    }

    /// Returns the maximum resident entry count across all [`LocalDedupFront`]
    /// instances in this aggregator.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn max_dedup_front_len(&self) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global {
                streams,
                dict_streams,
                ..
            } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_len)
                .chain(dict_streams.iter().map(|ds| ds.dedup_front.occupied))
                .max()
                .unwrap_or(0),
            DistinctStreamSet::GroupedInt64 { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_len)
                .max()
                .unwrap_or(0),
            DistinctStreamSet::GroupedDict { streams, .. } => streams
                .iter()
                .map(TypedDictDistinctStream::dedup_front_len)
                .max()
                .unwrap_or(0),
            DistinctStreamSet::Grouped { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_len)
                .max()
                .unwrap_or(0),
        }
    }

    /// Returns the maximum resident pair capacity across all [`LocalDedupFront`]
    /// instances in this aggregator.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn max_dedup_front_capacity(&self) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global {
                streams,
                dict_streams,
                ..
            } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_capacity)
                .chain(dict_streams.iter().map(|ds| ds.dedup_front.slots.len()))
                .max()
                .unwrap_or(0),
            DistinctStreamSet::GroupedInt64 { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_capacity)
                .max()
                .unwrap_or(0),
            DistinctStreamSet::GroupedDict { streams, .. } => streams
                .iter()
                .map(TypedDictDistinctStream::dedup_front_capacity)
                .max()
                .unwrap_or(0),
            DistinctStreamSet::Grouped { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_capacity)
                .max()
                .unwrap_or(0),
        }
    }

    /// Returns the number of prepared [`DictOwnerRuns`] currently admitted on
    /// this worker for distinct column `d_idx` (tests only).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn owner_run_count(&self, d_idx: usize) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global { dict_streams, .. } => {
                dict_streams.get(d_idx).map_or(0, |s| s.owner_runs.len())
            }
            _ => 0,
        }
    }

    /// Returns `true` when this aggregator uses the zero-overhead global `()`
    /// distinct stream set.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn is_global_stream(&self) -> bool {
        matches!(self.stream_set, DistinctStreamSet::Global { .. })
    }

    /// Returns `true` when this aggregator computes an unfiltered-eligible
    /// global single-column `COUNT(DISTINCT bytes)` with no ordinary riders,
    /// allowing [`Self::ingest_global_full_dict`] to read dictionary value sets
    /// directly without decoding per-row codes when every entry is referenced.
    #[inline]
    #[must_use]
    pub(crate) fn is_global_single_bytes_distinct(&self) -> Option<usize> {
        if self.spec.group_col.is_none()
            && self.spec.riders.is_empty()
            && self.spec.distincts.len() == 1
            && self.spec.distincts[0].val_kind == DistinctValKind::Bytes
        {
            Some(self.spec.distincts[0].col_idx)
        } else {
            None
        }
    }

    /// Ingests an entire unmasked, non-null dictionary value set for a global
    /// `COUNT(DISTINCT bytes)` span whose layout guarantees every dictionary
    /// entry `0..dict.flat().len()` is referenced by at least one row in
    /// `num_rows`.
    ///
    /// Skips per-row code decoding completely, reuses cached
    /// [`RetainedFlatDict::entry_hashes`] when available, and skips any
    /// dictionary entries already emitted for the exact same [`FlatDict`]
    /// identity.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory pool OOM or
    /// [`DataFusionError::Internal`] if called on a non-global or non-bytes
    /// distinct stream.
    ///
    /// # Panics
    ///
    /// Panics if `dict.flat().len()` exceeds `u32::MAX`.
    pub(crate) fn ingest_global_full_dict(
        &mut self,
        d_idx: usize,
        dict: &RetainedFlatDict,
        num_rows: usize,
    ) -> DataFusionResult<()> {
        if num_rows == 0 {
            return Ok(());
        }
        if self.distinct_dict_caches[d_idx].is_full_dict_emitted(dict) {
            #[cfg(test)]
            {
                self.distinct_dict_caches[d_idx].dedup_skips = self.distinct_dict_caches[d_idx]
                    .dedup_skips
                    .saturating_add(num_rows);
            }
        } else {
            let initial_bytes = self.allocated_bytes();
            let DistinctStreamSet::Global {
                streams,
                dict_streams,
                ..
            } = &mut self.stream_set
            else {
                return Err(DataFusionError::Internal(
                    "ingest_global_full_dict requires Global stream set".to_owned(),
                ));
            };
            if !matches!(streams.get(d_idx), Some(TypedDistinctStream::Bytes(_))) {
                return Err(DataFusionError::Internal(format!(
                    "ingest_global_full_dict requires Bytes stream at index {d_idx}"
                )));
            }
            let dict_stream = &mut dict_streams[d_idx];
            let dict_cache = &mut self.distinct_dict_caches[d_idx];
            let mut budget = IngestBudget::new(&mut self.ingest_reservation, initial_bytes);
            let dict_id = self.dict_registry.register_flat(dict, &mut budget)?;
            let flat = dict.flat();
            let flat_len = flat.len();
            if let Some(run) = self
                .owner_run_cache
                .as_ref()
                .and_then(|c| c.get_or_build_flat(dict))
            {
                dict_stream.try_push_owner_run(dict_id, run, &mut budget)?;
                self.full_dict_owner_run_hits = self.full_dict_owner_run_hits.saturating_add(1);
                dict_cache.mark_full_dict_emitted(dict);
                #[cfg(test)]
                {
                    dict_cache.dedup_skips = dict_cache
                        .dedup_skips
                        .saturating_add(num_rows.saturating_sub(flat_len));
                }
            } else {
                let entry_hashes = dict.entry_hashes();
                let has_nulls = dict.has_nulls();
                let mut stage = GlobalDictSwwcStage::new();
                let mut batch_hashes = 0usize;
                for idx in 0..flat_len {
                    if dict_cache.is_bitmap_code_seen(dict, idx) {
                        continue;
                    }
                    let code = u32::try_from(idx).expect("flat dict entry index fits in u32");
                    if has_nulls && !dict.is_valid(code) {
                        continue;
                    }
                    let val_hash = if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied())
                    {
                        h
                    } else {
                        let bytes = flat.get_bytes(code).ok_or_else(|| {
                            DataFusionError::Internal(format!(
                                "dictionary code {code} out of bounds for flat dict len={flat_len}"
                            ))
                        })?;
                        batch_hashes = batch_hashes.saturating_add(1);
                        self.hasher.hash_bytes(bytes)
                    };
                    let entry = GlobalDictEntry {
                        val_hash,
                        code_ref: DictCodeRef::new(dict_id, code),
                    };
                    stage.try_push(entry, &self.dict_registry, dict_stream, &mut budget)?;
                }
                self.hashes_computed = self.hashes_computed.saturating_add(batch_hashes);
                stage.try_flush(dict_stream, &mut budget)?;
                dict_cache.mark_full_dict_emitted(dict);
                #[cfg(test)]
                {
                    dict_cache.dedup_skips = dict_cache
                        .dedup_skips
                        .saturating_add(num_rows.saturating_sub(flat_len));
                }
            }
        }

        self.consumed_rows = self.consumed_rows.saturating_add(num_rows);
        if let Some(counter) = &self.diag_rider_rows {
            counter.add(num_rows);
        }
        let current_bytes = self.allocated_bytes();
        self.ingest_reservation.try_grow_to(current_bytes)?;
        Ok(())
    }

    /// Ingests all non-null dictionary entries from a shared
    /// [`Arc<CachedDecodedVarBinView>`] value set for an unfiltered global
    /// `COUNT(DISTINCT bytes)` slice, keeping the immutable handle alive in
    /// [`Self::dict_registry`] and scattering compact 16-byte
    /// `(val_hash, dict_id, code)` entries with zero [`ByteArena`] copies.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory pool OOM or
    /// [`DataFusionError::Internal`] if called on a non-global or non-bytes
    /// distinct stream.
    ///
    /// # Panics
    ///
    /// Panics if `cached.len()` exceeds `u32::MAX`.
    pub(crate) fn ingest_global_full_cached_varbinview(
        &mut self,
        d_idx: usize,
        cached: &Arc<CachedDecodedVarBinView>,
        validity: &vortex::mask::Mask,
        entry_hashes: Option<&[u64]>,
        precomputed_hashes: usize,
        num_rows: usize,
    ) -> DataFusionResult<()> {
        if num_rows == 0 {
            return Ok(());
        }
        let len = cached.len();
        if len > 0 && !matches!(validity, vortex::mask::Mask::AllFalse(_)) {
            if self.distinct_dict_caches[d_idx].is_full_dict_emitted_vbv(cached) {
                if precomputed_hashes > 0 {
                    self.hashes_computed = self.hashes_computed.saturating_add(precomputed_hashes);
                }
                #[cfg(test)]
                {
                    self.distinct_dict_caches[d_idx].dedup_skips = self.distinct_dict_caches[d_idx]
                        .dedup_skips
                        .saturating_add(num_rows);
                }
            } else {
                let initial_bytes = self.allocated_bytes();
                let DistinctStreamSet::Global {
                    streams,
                    dict_streams,
                    ..
                } = &mut self.stream_set
                else {
                    return Err(DataFusionError::Internal(
                        "ingest_global_full_cached_varbinview requires Global stream set"
                            .to_owned(),
                    ));
                };
                if !matches!(streams.get(d_idx), Some(TypedDistinctStream::Bytes(_))) {
                    return Err(DataFusionError::Internal(format!(
                        "ingest_global_full_cached_varbinview requires Bytes stream at index {d_idx}"
                    )));
                }
                let dict_stream = &mut dict_streams[d_idx];
                let dict_cache = &mut self.distinct_dict_caches[d_idx];
                let mut budget = IngestBudget::new(&mut self.ingest_reservation, initial_bytes);
                let dict_id = self
                    .dict_registry
                    .register_cached_vbv(cached, &mut budget)?;
                if let Some(run) = self
                    .owner_run_cache
                    .as_ref()
                    .and_then(|c| c.get_or_build_varbinview(cached, validity, entry_hashes))
                {
                    dict_stream.try_push_owner_run(dict_id, run, &mut budget)?;
                    self.full_dict_owner_run_hits = self.full_dict_owner_run_hits.saturating_add(1);
                    self.hashes_computed = self.hashes_computed.saturating_add(precomputed_hashes);
                    dict_cache.mark_full_dict_emitted_vbv(cached);
                    #[cfg(test)]
                    {
                        dict_cache.dedup_skips = dict_cache
                            .dedup_skips
                            .saturating_add(num_rows.saturating_sub(len));
                    }
                } else {
                    let mut stage = GlobalDictSwwcStage::new();
                    let all_valid = matches!(validity, vortex::mask::Mask::AllTrue(_));
                    let mut batch_hashes = 0usize;
                    for idx in 0..len {
                        if (!all_valid && !validity.value(idx))
                            || dict_cache.is_bitmap_code_seen_vbv(cached, idx)
                        {
                            continue;
                        }
                        let val_hash =
                            if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
                                h
                            } else {
                                batch_hashes = batch_hashes.saturating_add(1);
                                self.hasher.hash_bytes(cached.bytes_at(idx))
                            };
                        let code =
                            u32::try_from(idx).expect("varbinview dict entry index fits in u32");
                        let entry = GlobalDictEntry {
                            val_hash,
                            code_ref: DictCodeRef::new(dict_id, code),
                        };
                        stage.try_push(entry, &self.dict_registry, dict_stream, &mut budget)?;
                    }
                    self.hashes_computed = self
                        .hashes_computed
                        .saturating_add(precomputed_hashes.saturating_add(batch_hashes));
                    stage.try_flush(dict_stream, &mut budget)?;
                    dict_cache.mark_full_dict_emitted_vbv(cached);
                    #[cfg(test)]
                    {
                        dict_cache.dedup_skips = dict_cache
                            .dedup_skips
                            .saturating_add(num_rows.saturating_sub(len));
                    }
                }
            }
        } else if precomputed_hashes > 0 {
            self.hashes_computed = self.hashes_computed.saturating_add(precomputed_hashes);
        }

        self.consumed_rows = self.consumed_rows.saturating_add(num_rows);
        if let Some(counter) = &self.diag_rider_rows {
            counter.add(num_rows);
        }
        let current_bytes = self.allocated_bytes();
        self.ingest_reservation.try_grow_to(current_bytes)?;
        Ok(())
    }

    /// Ingests all non-null dictionary entries from a decoded
    /// [`vortex::array::arrays::VarBinViewArray`] value set for an unfiltered
    /// global `COUNT(DISTINCT bytes)` slice by wrapping it in an uncached
    /// [`CachedDecodedVarBinView`] and delegating to
    /// [`Self::ingest_global_full_cached_varbinview`] with zero [`ByteArena`]
    /// copies.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory pool OOM or
    /// [`DataFusionError::Internal`] if called on a non-global or non-bytes
    /// distinct stream.
    #[cfg(test)]
    pub(crate) fn ingest_global_full_varbinview(
        &mut self,
        d_idx: usize,
        values: &vortex::array::arrays::VarBinViewArray,
        validity: &vortex::mask::Mask,
        entry_hashes: Option<&[u64]>,
        precomputed_hashes: usize,
        num_rows: usize,
    ) -> DataFusionResult<()> {
        let cached = Arc::new(CachedDecodedVarBinView::new_uncached(values.clone()));
        self.ingest_global_full_cached_varbinview(
            d_idx,
            &cached,
            validity,
            entry_hashes,
            precomputed_hashes,
            num_rows,
        )
    }

    /// Records `num_rows` consumed rows from a full-dictionary slice whose
    /// dictionary value table is empty (all-`NULL` codes) without allocating
    /// any distinct stream state.
    #[inline]
    pub(crate) fn record_empty_global_rows(&mut self, num_rows: usize) {
        self.consumed_rows = self.consumed_rows.saturating_add(num_rows);
        if let Some(counter) = &self.diag_rider_rows {
            counter.add(num_rows);
        }
    }

    /// Returns total repeated dictionary-code lookups served in `O(1)` via
    /// generation-based [`DictCodeCache`] across group and distinct columns.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn dict_code_dedup_skips(&self) -> usize {
        self.group_dict_cache
            .dedup_skips
            .saturating_add(self.dict_group_cache.dedup_skips)
            .saturating_add(
                self.distinct_dict_caches
                    .iter()
                    .map(|c| c.dedup_skips)
                    .sum(),
            )
    }

    /// Returns `true` when every distinct stream's consecutive-run register
    /// (`last`) is `None`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn all_stream_lasts_none(&self) -> bool {
        match &self.stream_set {
            DistinctStreamSet::Global { streams, .. } => {
                streams.iter().all(TypedDistinctStream::last_is_none)
            }
            DistinctStreamSet::GroupedInt64 { streams, .. } => {
                streams.iter().all(TypedDistinctStream::last_is_none)
            }
            DistinctStreamSet::GroupedDict { streams, .. } => {
                streams.iter().all(TypedDictDistinctStream::last_is_none)
            }
            DistinctStreamSet::Grouped { streams, .. } => {
                streams.iter().all(TypedDistinctStream::last_is_none)
            }
        }
    }

    /// Estimates heap bytes currently held by this aggregator's ingest state
    /// and reusable scratch buffers.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let dict_cache_bytes: usize = self
            .group_dict_cache
            .allocated_bytes()
            .saturating_add(self.dict_group_cache.allocated_bytes())
            .saturating_add(
                self.distinct_dict_caches
                    .iter()
                    .map(DictCodeCache::allocated_bytes)
                    .sum(),
            );
        let scratch_bytes = self
            .row_keys_scratch
            .capacity()
            .saturating_mul(size_of::<FusedGroupKey>())
            .saturating_add(
                self.row_dict_keys_scratch
                    .capacity()
                    .saturating_mul(size_of::<DictCodeRef>()),
            )
            .saturating_add(
                self.row_i64_keys_scratch
                    .capacity()
                    .saturating_mul(size_of::<Int64GroupKey>()),
            )
            .saturating_add(
                self.row_hashes_scratch
                    .capacity()
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(
                self.row_slots_scratch
                    .capacity()
                    .saturating_mul(size_of::<usize>()),
            )
            .saturating_add(self.row_any_distinct_scratch.capacity());
        self.arena
            .allocated_bytes()
            .saturating_add(self.dict_registry.allocated_bytes())
            .saturating_add(self.stream_set.allocated_bytes())
            .saturating_add(dict_cache_bytes)
            .saturating_add(self.str_interner.allocated_bytes())
            .saturating_add(scratch_bytes)
    }

    /// Upgrades a [`DistinctStreamSet::GroupedDict`] worker into
    /// [`DistinctStreamSet::Grouped`] when a non-dictionary string batch
    /// arrives or when combining mixed dictionary and non-dictionary workers.
    ///
    /// Empty dictionary state swaps in `O(1)` with zero allocation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if interning retained
    /// dictionary group keys into [`Self::arena`] exceeds the query pool.
    fn ensure_arena_grouped(&mut self) -> DataFusionResult<()> {
        if !matches!(self.stream_set, DistinctStreamSet::GroupedDict { .. }) {
            return Ok(());
        }
        let is_empty = match &self.stream_set {
            DistinctStreamSet::GroupedDict { groups, streams } => {
                groups.is_empty() && streams.iter().all(TypedDictDistinctStream::is_empty)
            }
            _ => unreachable!(),
        };
        if is_empty {
            let streams = self
                .spec
                .distincts
                .iter()
                .map(|d| TypedDistinctStream::new(d.val_kind, false))
                .collect();
            self.stream_set = DistinctStreamSet::Grouped {
                groups: WorkerGroupTable::new(&self.rider_kinds),
                streams,
            };
            self.dict_group_cache = DictGroupCodeCache::default();
            self.row_dict_keys_scratch = Vec::new();
            return Ok(());
        }

        let initial_bytes = self.allocated_bytes();
        let placeholder_streams = self
            .spec
            .distincts
            .iter()
            .map(|d| TypedDistinctStream::new(d.val_kind, false))
            .collect();
        let old_set = std::mem::replace(
            &mut self.stream_set,
            DistinctStreamSet::Grouped {
                groups: WorkerGroupTable::new(&self.rider_kinds),
                streams: placeholder_streams,
            },
        );
        let DistinctStreamSet::GroupedDict {
            groups: old_groups,
            streams: old_streams,
        } = old_set
        else {
            unreachable!();
        };
        let DistinctStreamSet::Grouped {
            groups: new_groups,
            streams: new_streams,
        } = &mut self.stream_set
        else {
            unreachable!();
        };

        let mut budget = IngestBudget::new(&mut self.ingest_reservation, initial_bytes);

        let intern_ref = |r: DictCodeRef,
                          arena: &mut ByteArena,
                          dicts: &DictRegistry,
                          hasher: &LocalByteHasher,
                          budget: &mut IngestBudget<'_>|
         -> DataFusionResult<(FusedGroupKey, u64)> {
            if r.is_null() {
                return Ok((FusedGroupKey::Str(None), NULL_KEY_HASH));
            }
            let bytes = dicts.get_bytes(r);
            let h = dicts.hash_ref(r, hasher);
            let s = try_intern_bytes_with_hash(arena, bytes, h, budget)?;
            Ok((FusedGroupKey::Str(Some(s)), h))
        };

        for (slot, (&gk, &gh)) in old_groups
            .keys
            .iter()
            .zip(old_groups.hashes.iter())
            .enumerate()
        {
            let (fgk, _) = intern_ref(
                gk,
                &mut self.arena,
                &self.dict_registry,
                &self.hasher,
                &mut budget,
            )?;
            let new_slot = new_groups.try_probe_or_insert(fgk, gh, &self.arena, &mut budget)?;
            for (dst_col, src_col) in new_groups
                .rider_cols
                .iter_mut()
                .zip(old_groups.rider_cols.iter())
            {
                let st = src_col.to_rider_state(slot);
                dst_col.merge_from_state(new_slot, &st);
            }
        }
        drop(old_groups);

        for (d_idx, old_s) in old_streams.into_iter().enumerate() {
            match (old_s, &mut new_streams[d_idx]) {
                (TypedDictDistinctStream::I32(os), TypedDistinctStream::I32(ns)) => {
                    let mut stage = DistinctSwwcStage::from_stream(ns);
                    for blocks in os.finish() {
                        for block in blocks {
                            for p in block {
                                let (fgk, gh) = intern_ref(
                                    p.key,
                                    &mut self.arena,
                                    &self.dict_registry,
                                    &self.hasher,
                                    &mut budget,
                                )?;
                                let vh = mix_u64(u64::from(p.val.cast_unsigned()));
                                stage.try_push(
                                    (fgk, gh),
                                    (p.val, vh),
                                    &self.arena,
                                    ns,
                                    &mut budget,
                                )?;
                            }
                        }
                    }
                    stage.try_flush(ns, &mut budget)?;
                }
                (TypedDictDistinctStream::I64(os), TypedDistinctStream::I64(ns)) => {
                    let mut stage = DistinctSwwcStage::from_stream(ns);
                    for blocks in os.finish() {
                        for block in blocks {
                            for p in block {
                                let (fgk, gh) = intern_ref(
                                    p.key,
                                    &mut self.arena,
                                    &self.dict_registry,
                                    &self.hasher,
                                    &mut budget,
                                )?;
                                let vh = mix_u64(p.val.cast_unsigned());
                                stage.try_push(
                                    (fgk, gh),
                                    (p.val, vh),
                                    &self.arena,
                                    ns,
                                    &mut budget,
                                )?;
                            }
                        }
                    }
                    stage.try_flush(ns, &mut budget)?;
                }
                (TypedDictDistinctStream::U64(os), TypedDistinctStream::U64(ns)) => {
                    let mut stage = DistinctSwwcStage::from_stream(ns);
                    for blocks in os.finish() {
                        for block in blocks {
                            for p in block {
                                let (fgk, gh) = intern_ref(
                                    p.key,
                                    &mut self.arena,
                                    &self.dict_registry,
                                    &self.hasher,
                                    &mut budget,
                                )?;
                                let vh = mix_u64(p.val);
                                stage.try_push(
                                    (fgk, gh),
                                    (p.val, vh),
                                    &self.arena,
                                    ns,
                                    &mut budget,
                                )?;
                            }
                        }
                    }
                    stage.try_flush(ns, &mut budget)?;
                }
                (TypedDictDistinctStream::Bytes(os), TypedDistinctStream::Bytes(ns)) => {
                    let mut stage = DistinctSwwcStage::from_stream(ns);
                    for blocks in os.finish() {
                        for block in blocks {
                            for p in block {
                                let (fgk, gh) = intern_ref(
                                    p.key,
                                    &mut self.arena,
                                    &self.dict_registry,
                                    &self.hasher,
                                    &mut budget,
                                )?;
                                let vh = p.val.hash;
                                stage.try_push(
                                    (fgk, gh),
                                    (p.val, vh),
                                    &self.arena,
                                    ns,
                                    &mut budget,
                                )?;
                            }
                        }
                    }
                    stage.try_flush(ns, &mut budget)?;
                }
                _ => {
                    return Err(DataFusionError::Internal(
                        "mismatched distinct stream kind during GroupedDict upgrade".to_owned(),
                    ));
                }
            }
        }

        self.dict_group_cache = DictGroupCodeCache::default();
        self.row_dict_keys_scratch = Vec::new();
        let current = self.allocated_bytes();
        self.ingest_reservation.try_grow_to(current)?;
        Ok(())
    }

    /// Pre-admits reusable per-tile scratch buffer growth BEFORE `Vec::reserve`
    /// while retaining already-charged headroom across tiles.
    ///
    /// Dynamic state growth (distinct block rolls, dictionary code tables,
    /// arena byte copies, interner tables, dedup fronts, and group/presence
    /// table inserts) is strictly pre-admitted right before each actual
    /// capacity increase via [`IngestBudget`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
    /// cannot admit the scratch buffer growth for this tile.
    fn reserve_tile_scratch(&mut self, num_rows: usize) -> DataFusionResult<()> {
        let extra_scratch = match &self.stream_set {
            DistinctStreamSet::Global { .. } => 0usize,
            DistinctStreamSet::GroupedInt64 { .. } => {
                let extra_keys = num_rows
                    .saturating_sub(self.row_i64_keys_scratch.capacity())
                    .saturating_mul(size_of::<Int64GroupKey>());
                let extra_hashes = num_rows
                    .saturating_sub(self.row_hashes_scratch.capacity())
                    .saturating_mul(size_of::<u64>());
                let extra_slots = if self.spec.riders.is_empty() {
                    0
                } else {
                    num_rows
                        .saturating_sub(self.row_slots_scratch.capacity())
                        .saturating_mul(size_of::<usize>())
                };
                let extra_mask = if self.spec.riders.is_empty() && self.spec.distincts.len() > 1 {
                    num_rows.saturating_sub(self.row_any_distinct_scratch.capacity())
                } else {
                    0
                };
                extra_keys
                    .saturating_add(extra_hashes)
                    .saturating_add(extra_slots)
                    .saturating_add(extra_mask)
            }
            DistinctStreamSet::GroupedDict { .. } => {
                let extra_keys = num_rows
                    .saturating_sub(self.row_dict_keys_scratch.capacity())
                    .saturating_mul(size_of::<DictCodeRef>());
                let extra_hashes = num_rows
                    .saturating_sub(self.row_hashes_scratch.capacity())
                    .saturating_mul(size_of::<u64>());
                let extra_slots = if self.spec.riders.is_empty() {
                    0
                } else {
                    num_rows
                        .saturating_sub(self.row_slots_scratch.capacity())
                        .saturating_mul(size_of::<usize>())
                };
                let extra_mask = if self.spec.riders.is_empty() && self.spec.distincts.len() > 1 {
                    num_rows.saturating_sub(self.row_any_distinct_scratch.capacity())
                } else {
                    0
                };
                extra_keys
                    .saturating_add(extra_hashes)
                    .saturating_add(extra_slots)
                    .saturating_add(extra_mask)
            }
            DistinctStreamSet::Grouped { .. } => {
                let extra_keys = num_rows
                    .saturating_sub(self.row_keys_scratch.capacity())
                    .saturating_mul(size_of::<FusedGroupKey>());
                let extra_hashes = num_rows
                    .saturating_sub(self.row_hashes_scratch.capacity())
                    .saturating_mul(size_of::<u64>());
                let extra_slots = if self.spec.riders.is_empty() {
                    0
                } else {
                    num_rows
                        .saturating_sub(self.row_slots_scratch.capacity())
                        .saturating_mul(size_of::<usize>())
                };
                let extra_mask = if self.spec.riders.is_empty() && self.spec.distincts.len() > 1 {
                    num_rows.saturating_sub(self.row_any_distinct_scratch.capacity())
                } else {
                    0
                };
                extra_keys
                    .saturating_add(extra_hashes)
                    .saturating_add(extra_slots)
                    .saturating_add(extra_mask)
            }
        };
        let needed = self.allocated_bytes().saturating_add(extra_scratch);
        self.ingest_reservation.try_grow_to(needed)
    }

    /// Ingests all rows of `batch` into the fused distinct and rider states.
    ///
    /// Every row updates every ordinary rider and registers its group key even
    /// if the distinct key is repeated or `NULL`. Non-null distinct keys are
    /// routed to their isolated distinct streams.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds the query pool, or [`DataFusionError::Execution`] for
    /// unsupported column types.
    #[cfg(test)]
    pub(crate) fn ingest_batch(&mut self, batch: &RecordBatch) -> DataFusionResult<()> {
        self.ingest_batch_with_cancel(batch, None)
    }

    /// Ingests an Arrow [`RecordBatch`] in bounded `<= 4,096`-row slices,
    /// polling `cancel` between slices so large Arrow batches abort promptly
    /// on cancellation or sibling error.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or unsupported
    /// column types, or [`DataFusionError::ResourcesExhausted`] if memory
    /// reservation exceeds the query pool.
    pub(crate) fn ingest_batch_with_cancel(
        &mut self,
        batch: &RecordBatch,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        const STACK_COLS: usize = 16;
        const ARROW_TILE_ROWS: usize = 4_096;
        let total_rows = batch.num_rows();
        if total_rows == 0 {
            return Ok(());
        }
        let num_cols = batch.num_columns();
        let mut row_offset = 0usize;
        while row_offset < total_rows {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let tile_rows = (total_rows - row_offset).min(ARROW_TILE_ROWS);
            if num_cols <= STACK_COLS {
                let mut stack_cols: [Option<TileColumn<'_>>; STACK_COLS] =
                    [const { None }; STACK_COLS];
                for (i, slot) in stack_cols.iter_mut().take(num_cols).enumerate() {
                    *slot = Some(TileColumn::Arrow {
                        array: batch.column(i).as_ref(),
                        offset: row_offset,
                        mask_offset: 0,
                        ancestor_mask: None,
                    });
                }
                self.ingest_tile(tile_rows, &stack_cols[..num_cols])?;
            } else {
                let cols: Vec<Option<TileColumn<'_>>> = (0..num_cols)
                    .map(|i| {
                        Some(TileColumn::Arrow {
                            array: batch.column(i).as_ref(),
                            offset: row_offset,
                            mask_offset: 0,
                            ancestor_mask: None,
                        })
                    })
                    .collect();
                self.ingest_tile(tile_rows, &cols)?;
            }
            row_offset += tile_rows;
        }
        Ok(())
    }

    /// Ingests `num_rows` aligned rows from `cols` (indexed by raw scan schema
    /// column index) into the fused distinct and rider states.
    ///
    /// Pre-admits growth before allocating while retaining charged headroom
    /// across tiles, folds ordinary riders immediately into worker-local state
    /// without per-row rider-stream writes, and applies generation-based
    /// dictionary-code deduplication/caching before string byte resolution.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds the query pool, or [`DataFusionError::Execution`] /
    /// [`DataFusionError::Internal`] on column mismatch or unsupported type.
    pub(crate) fn ingest_tile(
        &mut self,
        num_rows: usize,
        cols: &[Option<TileColumn<'_>>],
    ) -> DataFusionResult<()> {
        if num_rows == 0 {
            return Ok(());
        }

        if matches!(self.stream_set, DistinctStreamSet::GroupedDict { .. }) {
            let Some((g_idx, _)) = self.spec.group_col else {
                return Err(DataFusionError::Internal(
                    "grouped distinct stream set missing group_col".to_owned(),
                ));
            };
            let g_col = cols.get(g_idx).and_then(Option::as_ref).ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "missing group column {g_idx} in fused distinct tile"
                ))
            })?;
            let is_dict_group = matches!(
                g_col,
                TileColumn::DictFlatU32 { .. }
                    | TileColumn::DictFlatU16 { .. }
                    | TileColumn::DictFlatU8 { .. }
                    | TileColumn::DictVarBinViewU32 { .. }
                    | TileColumn::DictVarBinViewU16 { .. }
                    | TileColumn::DictVarBinViewU8 { .. }
            );
            if !is_dict_group {
                self.ensure_arena_grouped()?;
            }
        }

        // Pre-admit scratch growth BEFORE allocating, allocate scratch first,
        // and THEN anchor `IngestBudget` on the post-scratch allocation so
        // dynamic growth is always accounted cumulatively on top of live scratch.
        self.reserve_tile_scratch(num_rows)?;
        match &self.stream_set {
            DistinctStreamSet::Global { .. } => {}
            DistinctStreamSet::GroupedInt64 { .. } => {
                self.row_i64_keys_scratch.clear();
                self.row_hashes_scratch.clear();
                if self.row_i64_keys_scratch.capacity() < num_rows {
                    self.row_i64_keys_scratch.reserve_exact(num_rows);
                }
                if self.row_hashes_scratch.capacity() < num_rows {
                    self.row_hashes_scratch.reserve_exact(num_rows);
                }
                if !self.spec.riders.is_empty() {
                    self.row_slots_scratch.clear();
                    if self.row_slots_scratch.capacity() < num_rows {
                        self.row_slots_scratch.reserve_exact(num_rows);
                    }
                } else if self.spec.distincts.len() > 1 {
                    self.row_any_distinct_scratch.clear();
                    if self.row_any_distinct_scratch.capacity() < num_rows {
                        self.row_any_distinct_scratch.reserve_exact(num_rows);
                    }
                }
            }
            DistinctStreamSet::GroupedDict { .. } => {
                self.row_dict_keys_scratch.clear();
                self.row_hashes_scratch.clear();
                if self.row_dict_keys_scratch.capacity() < num_rows {
                    self.row_dict_keys_scratch.reserve_exact(num_rows);
                }
                if self.row_hashes_scratch.capacity() < num_rows {
                    self.row_hashes_scratch.reserve_exact(num_rows);
                }
                if !self.spec.riders.is_empty() {
                    self.row_slots_scratch.clear();
                    if self.row_slots_scratch.capacity() < num_rows {
                        self.row_slots_scratch.reserve_exact(num_rows);
                    }
                } else if self.spec.distincts.len() > 1 {
                    self.row_any_distinct_scratch.clear();
                    if self.row_any_distinct_scratch.capacity() < num_rows {
                        self.row_any_distinct_scratch.reserve_exact(num_rows);
                    }
                }
            }
            DistinctStreamSet::Grouped { .. } => {
                self.row_keys_scratch.clear();
                self.row_hashes_scratch.clear();
                if self.row_keys_scratch.capacity() < num_rows {
                    self.row_keys_scratch.reserve_exact(num_rows);
                }
                if self.row_hashes_scratch.capacity() < num_rows {
                    self.row_hashes_scratch.reserve_exact(num_rows);
                }
                if !self.spec.riders.is_empty() {
                    self.row_slots_scratch.clear();
                    if self.row_slots_scratch.capacity() < num_rows {
                        self.row_slots_scratch.reserve_exact(num_rows);
                    }
                } else if self.spec.distincts.len() > 1 {
                    self.row_any_distinct_scratch.clear();
                    if self.row_any_distinct_scratch.capacity() < num_rows {
                        self.row_any_distinct_scratch.reserve_exact(num_rows);
                    }
                }
            }
        }
        let initial_bytes = self.allocated_bytes();
        let mut budget = IngestBudget::new(&mut self.ingest_reservation, initial_bytes);

        match &mut self.stream_set {
            DistinctStreamSet::Global {
                riders, streams, ..
            } => {
                // 1. Fold ordinary riders in columnar per-rider loops without
                //    per-row RiderKind/RiderState enum dispatch.
                if !riders.is_empty() {
                    for (ri, rider_spec) in self.spec.riders.iter().enumerate() {
                        fold_global_rider_tile(&mut riders[ri], rider_spec, cols, num_rows)?;
                    }
                }

                // 2. Push non-NULL distinct values into isolated `()` streams.
                for (d_idx, d_spec) in self.spec.distincts.iter().enumerate() {
                    let col = cols
                        .get(d_spec.col_idx)
                        .and_then(Option::as_ref)
                        .ok_or_else(|| {
                            DataFusionError::Internal(format!(
                                "missing distinct column {} in fused distinct tile",
                                d_spec.col_idx
                            ))
                        })?;
                    match &mut streams[d_idx] {
                        TypedDistinctStream::I32(stream) => {
                            let mut stage = DistinctSwwcStage::from_stream(stream);
                            let mut tile_hashes = 0usize;
                            if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                                let mut prev: Option<i32> = None;
                                for &val in vals {
                                    if prev == Some(val) {
                                        continue;
                                    }
                                    prev = Some(val);
                                    let vh = mix_u64(u64::from(val.cast_unsigned()));
                                    tile_hashes = tile_hashes.saturating_add(1);
                                    stage.try_push(
                                        ((), 0),
                                        (val, vh),
                                        &self.arena,
                                        stream,
                                        &mut budget,
                                    )?;
                                }
                            } else {
                                let mut prev: Option<i32> = None;
                                for r in 0..num_rows {
                                    if let Some(val) = col.extract_i32(r)? {
                                        if prev == Some(val) {
                                            continue;
                                        }
                                        prev = Some(val);
                                        let vh = mix_u64(u64::from(val.cast_unsigned()));
                                        tile_hashes = tile_hashes.saturating_add(1);
                                        stage.try_push(
                                            ((), 0),
                                            (val, vh),
                                            &self.arena,
                                            stream,
                                            &mut budget,
                                        )?;
                                    }
                                }
                            }
                            self.hashes_computed = self.hashes_computed.saturating_add(tile_hashes);
                            stage.try_flush(stream, &mut budget)?;
                        }
                        TypedDistinctStream::I64(stream) => {
                            let mut stage = DistinctSwwcStage::from_stream(stream);
                            let mut prev: Option<i64> = None;
                            let mut tile_hashes = 0usize;
                            let mut push_val = |val: i64| -> DataFusionResult<()> {
                                if prev == Some(val) {
                                    return Ok(());
                                }
                                prev = Some(val);
                                let vh = mix_u64(val.cast_unsigned());
                                tile_hashes = tile_hashes.saturating_add(1);
                                stage.try_push(((), 0), (val, vh), &self.arena, stream, &mut budget)
                            };
                            if let Some(vals) = col.as_contiguous_i64_slice(num_rows) {
                                for &val in vals {
                                    push_val(val)?;
                                }
                            } else if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                                for &val in vals {
                                    push_val(i64::from(val))?;
                                }
                            } else {
                                for r in 0..num_rows {
                                    if let Some(val) = col.extract_i64(r)? {
                                        push_val(val)?;
                                    }
                                }
                            }
                            self.hashes_computed = self.hashes_computed.saturating_add(tile_hashes);
                            stage.try_flush(stream, &mut budget)?;
                        }
                        TypedDistinctStream::U64(stream) => {
                            let mut stage = DistinctSwwcStage::from_stream(stream);
                            let mut prev: Option<u64> = None;
                            let mut tile_hashes = 0usize;
                            if let Some(vals) = col.as_contiguous_u64_slice(num_rows) {
                                for &val in vals {
                                    if prev == Some(val) {
                                        continue;
                                    }
                                    prev = Some(val);
                                    let vh = mix_u64(val);
                                    tile_hashes = tile_hashes.saturating_add(1);
                                    stage.try_push(
                                        ((), 0),
                                        (val, vh),
                                        &self.arena,
                                        stream,
                                        &mut budget,
                                    )?;
                                }
                            } else {
                                for r in 0..num_rows {
                                    if let Some(val) = col.extract_u64(r)? {
                                        if prev == Some(val) {
                                            continue;
                                        }
                                        prev = Some(val);
                                        let vh = mix_u64(val);
                                        tile_hashes = tile_hashes.saturating_add(1);
                                        stage.try_push(
                                            ((), 0),
                                            (val, vh),
                                            &self.arena,
                                            stream,
                                            &mut budget,
                                        )?;
                                    }
                                }
                            }
                            self.hashes_computed = self.hashes_computed.saturating_add(tile_hashes);
                            stage.try_flush(stream, &mut budget)?;
                        }
                        TypedDistinctStream::Bytes(stream) => {
                            let dict_cache = &mut self.distinct_dict_caches[d_idx];
                            let visited_rows = ingest_global_bytes_distinct(
                                col,
                                num_rows,
                                dict_cache,
                                &mut self.str_interner,
                                &mut self.arena,
                                &self.hasher,
                                stream,
                                &mut budget,
                            )?;
                            if visited_rows > 0 {
                                self.row_code_visits =
                                    self.row_code_visits.saturating_add(visited_rows);
                                self.fallback_hits = self.fallback_hits.saturating_add(1);
                            }
                        }
                    }
                }
            }
            DistinctStreamSet::GroupedInt64 { groups, streams } => {
                let Some((g_idx, _)) = self.spec.group_col else {
                    return Err(DataFusionError::Internal(
                        "grouped distinct stream set missing group_col".to_owned(),
                    ));
                };
                let g_col = cols.get(g_idx).and_then(Option::as_ref).ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "missing group column {g_idx} in fused distinct tile"
                    ))
                })?;

                if self.spec.riders.is_empty()
                    && self.spec.distincts.len() == 1
                    && !matches!(streams[0], TypedDistinctStream::Bytes(_))
                {
                    let d_col_idx = self.spec.distincts[0].col_idx;
                    let d_col = cols
                        .get(d_col_idx)
                        .and_then(Option::as_ref)
                        .ok_or_else(|| {
                            DataFusionError::Internal(format!(
                                "missing distinct column {d_col_idx} in fused distinct tile"
                            ))
                        })?;
                    let tile_hashes = ingest_int64_key_single_prim_distinct(
                        g_col,
                        d_col,
                        num_rows,
                        groups,
                        &mut streams[0],
                        &self.arena,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(tile_hashes);
                } else {
                    let group_hashes = extract_tile_i64_group_keys(
                        g_col,
                        num_rows,
                        &mut self.row_i64_keys_scratch,
                        &mut self.row_hashes_scratch,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(group_hashes);

                    let slots_prepopulated = if self.spec.riders.is_empty() {
                        false
                    } else {
                        groups.resolve_int64_slots_batch(
                            &self.row_i64_keys_scratch,
                            &self.row_hashes_scratch,
                            num_rows,
                            &mut self.row_slots_scratch,
                            &self.arena,
                            &mut budget,
                        )?;
                        true
                    };

                    let val_hashes = ingest_grouped_tile_for_keys(
                        &self.spec,
                        cols,
                        num_rows,
                        &self.row_i64_keys_scratch,
                        &self.row_hashes_scratch,
                        &mut self.row_slots_scratch,
                        slots_prepopulated,
                        &mut self.row_any_distinct_scratch,
                        groups,
                        streams,
                        &mut self.distinct_dict_caches,
                        &mut self.str_interner,
                        &mut self.arena,
                        &self.hasher,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                }
            }
            DistinctStreamSet::GroupedDict { groups, streams } => {
                let Some((g_idx, _)) = self.spec.group_col else {
                    return Err(DataFusionError::Internal(
                        "grouped distinct stream set missing group_col".to_owned(),
                    ));
                };
                let g_col = cols.get(g_idx).and_then(Option::as_ref).ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "missing group column {g_idx} in fused distinct tile"
                    ))
                })?;

                if self.spec.riders.is_empty()
                    && self.spec.distincts.len() == 1
                    && !matches!(streams[0], TypedDictDistinctStream::Bytes(_))
                {
                    let d_col_idx = self.spec.distincts[0].col_idx;
                    let d_col = cols
                        .get(d_col_idx)
                        .and_then(Option::as_ref)
                        .ok_or_else(|| {
                            DataFusionError::Internal(format!(
                                "missing distinct column {d_col_idx} in fused distinct tile"
                            ))
                        })?;
                    let val_hashes = ingest_dict_key_single_prim_distinct(
                        g_col,
                        d_col,
                        num_rows,
                        &mut self.dict_group_cache,
                        &mut self.dict_registry,
                        groups,
                        &mut streams[0],
                        &self.arena,
                        &self.hasher,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                } else if !self.spec.riders.is_empty() {
                    extract_tile_dict_ref_keys_with_slots(
                        g_col,
                        num_rows,
                        &mut self.dict_group_cache,
                        &mut self.dict_registry,
                        groups,
                        &self.hasher,
                        &mut self.row_dict_keys_scratch,
                        &mut self.row_hashes_scratch,
                        &mut self.row_slots_scratch,
                        &mut budget,
                    )?;
                    let val_hashes = ingest_dict_grouped_tile_for_keys(
                        &self.spec,
                        cols,
                        num_rows,
                        &self.row_dict_keys_scratch,
                        &self.row_hashes_scratch,
                        &mut self.row_slots_scratch,
                        true,
                        &mut self.row_any_distinct_scratch,
                        groups,
                        streams,
                        &mut self.distinct_dict_caches,
                        &mut self.str_interner,
                        &mut self.arena,
                        &self.dict_registry,
                        &self.hasher,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                } else {
                    extract_tile_dict_ref_keys(
                        g_col,
                        num_rows,
                        &mut self.dict_group_cache,
                        &mut self.dict_registry,
                        &self.hasher,
                        &mut self.row_dict_keys_scratch,
                        &mut self.row_hashes_scratch,
                        &mut budget,
                    )?;
                    let val_hashes = ingest_dict_grouped_tile_for_keys(
                        &self.spec,
                        cols,
                        num_rows,
                        &self.row_dict_keys_scratch,
                        &self.row_hashes_scratch,
                        &mut self.row_slots_scratch,
                        false,
                        &mut self.row_any_distinct_scratch,
                        groups,
                        streams,
                        &mut self.distinct_dict_caches,
                        &mut self.str_interner,
                        &mut self.arena,
                        &self.dict_registry,
                        &self.hasher,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                }
            }
            DistinctStreamSet::Grouped { groups, streams } => {
                let Some((g_idx, _)) = self.spec.group_col else {
                    return Err(DataFusionError::Internal(
                        "grouped distinct stream set missing group_col".to_owned(),
                    ));
                };
                let g_col = cols.get(g_idx).and_then(Option::as_ref).ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "missing group column {g_idx} in fused distinct tile"
                    ))
                })?;

                let is_dict_group = matches!(
                    g_col,
                    TileColumn::DictFlatU32 { .. }
                        | TileColumn::DictFlatU16 { .. }
                        | TileColumn::DictFlatU8 { .. }
                );
                if is_dict_group
                    && self.spec.riders.is_empty()
                    && self.spec.distincts.len() == 1
                    && !matches!(streams[0], TypedDistinctStream::Bytes(_))
                {
                    let d_col_idx = self.spec.distincts[0].col_idx;
                    let d_col = cols
                        .get(d_col_idx)
                        .and_then(Option::as_ref)
                        .ok_or_else(|| {
                            DataFusionError::Internal(format!(
                                "missing distinct column {d_col_idx} in fused distinct tile"
                            ))
                        })?;
                    let val_hashes = ingest_dict_grouped_single_prim_distinct(
                        g_col,
                        d_col,
                        num_rows,
                        &mut self.group_dict_cache,
                        groups,
                        &mut streams[0],
                        &mut self.arena,
                        &self.hasher,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                } else if is_dict_group && !self.spec.riders.is_empty() {
                    extract_tile_dict_group_keys_with_slots(
                        g_col,
                        num_rows,
                        &mut self.group_dict_cache,
                        groups,
                        &mut self.arena,
                        &self.hasher,
                        &mut self.row_keys_scratch,
                        &mut self.row_hashes_scratch,
                        &mut self.row_slots_scratch,
                        &mut budget,
                    )?;

                    let val_hashes = ingest_grouped_tile_for_keys(
                        &self.spec,
                        cols,
                        num_rows,
                        &self.row_keys_scratch,
                        &self.row_hashes_scratch,
                        &mut self.row_slots_scratch,
                        true,
                        &mut self.row_any_distinct_scratch,
                        groups,
                        streams,
                        &mut self.distinct_dict_caches,
                        &mut self.str_interner,
                        &mut self.arena,
                        &self.hasher,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                } else {
                    let group_hashes = extract_tile_group_keys(
                        g_col,
                        num_rows,
                        &mut self.group_dict_cache,
                        &mut self.str_interner,
                        &mut self.arena,
                        &self.hasher,
                        &mut self.row_keys_scratch,
                        &mut self.row_hashes_scratch,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(group_hashes);

                    let val_hashes = ingest_grouped_tile_for_keys(
                        &self.spec,
                        cols,
                        num_rows,
                        &self.row_keys_scratch,
                        &self.row_hashes_scratch,
                        &mut self.row_slots_scratch,
                        false,
                        &mut self.row_any_distinct_scratch,
                        groups,
                        streams,
                        &mut self.distinct_dict_caches,
                        &mut self.str_interner,
                        &mut self.arena,
                        &self.hasher,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                }
            }
        }

        self.consumed_rows = self.consumed_rows.saturating_add(num_rows);
        if let Some(counter) = &self.diag_rider_rows {
            counter.add(num_rows);
        }

        // Only grow if actual usage exceeded pre-admitted headroom; never shrink per tile.
        let current_bytes = self.allocated_bytes();
        self.ingest_reservation.try_grow_to(current_bytes)?;
        Ok(())
    }

    /// Merges a [`PartialDistinctState`] produced by another worker/partition
    /// into `self`, re-deduplicating distinct values across partials and
    /// merging rider states (including `AVG` `(sum, count)` pairs).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds the query pool, or [`DataFusionError::Internal`] on mismatched
    /// partial schemas.
    #[cfg(test)]
    pub(crate) fn merge_partial(&mut self, partial: PartialDistinctState) -> DataFusionResult<()> {
        self.ensure_arena_grouped()?;
        if !partial.groups.is_empty() {
            let group_rider_growth = partial.groups.len().saturating_mul(
                size_of::<FusedGroupKey>().saturating_add(
                    self.spec
                        .riders
                        .len()
                        .saturating_mul(size_of::<RiderState>()),
                ),
            );
            self.ingest_reservation
                .try_grow_to(self.allocated_bytes().saturating_add(group_rider_growth))?;
        }
        for group in partial.groups {
            if group.riders.len() != self.spec.riders.len()
                || group.distinct_values.len() != self.spec.distincts.len()
            {
                return Err(DataFusionError::Internal(
                    "mismatched partial distinct state arity".to_owned(),
                ));
            }
            self.consumed_rows = self.consumed_rows.saturating_add(1);
            let current_alloc = self.allocated_bytes();
            match &mut self.stream_set {
                DistinctStreamSet::Global {
                    riders, streams, ..
                } => {
                    for (dst, src) in riders.iter_mut().zip(group.riders.iter()) {
                        dst.merge_from(src);
                    }
                    for (d_idx, vals) in group.distinct_values.into_iter().enumerate() {
                        match &mut streams[d_idx] {
                            TypedDistinctStream::I32(stream) => {
                                let mut stage = DistinctSwwcStage::new();
                                for v in vals {
                                    let DistinctScalar::I32(i) = v else {
                                        return Err(DataFusionError::Internal(
                                            "expected I32 DistinctScalar in partial merge"
                                                .to_owned(),
                                        ));
                                    };
                                    let vh = i.hash_val(&self.arena, &self.hasher);
                                    stage.push((), 0, i, vh, &self.arena, stream);
                                }
                                stage.flush(stream);
                            }
                            TypedDistinctStream::I64(stream) => {
                                let mut stage = DistinctSwwcStage::new();
                                for v in vals {
                                    let DistinctScalar::I64(i) = v else {
                                        return Err(DataFusionError::Internal(
                                            "expected I64 DistinctScalar in partial merge"
                                                .to_owned(),
                                        ));
                                    };
                                    let vh = i.hash_val(&self.arena, &self.hasher);
                                    stage.push((), 0, i, vh, &self.arena, stream);
                                }
                                stage.flush(stream);
                            }
                            TypedDistinctStream::U64(stream) => {
                                let mut stage = DistinctSwwcStage::new();
                                for v in vals {
                                    let DistinctScalar::U64(u) = v else {
                                        return Err(DataFusionError::Internal(
                                            "expected U64 DistinctScalar in partial merge"
                                                .to_owned(),
                                        ));
                                    };
                                    let vh = u.hash_val(&self.arena, &self.hasher);
                                    stage.push((), 0, u, vh, &self.arena, stream);
                                }
                                stage.flush(stream);
                            }
                            TypedDistinctStream::Bytes(stream) => {
                                let mut stage = DistinctSwwcStage::new();
                                for v in vals {
                                    let DistinctScalar::Bytes(b) = v else {
                                        return Err(DataFusionError::Internal(
                                            "expected Bytes DistinctScalar in partial merge"
                                                .to_owned(),
                                        ));
                                    };
                                    let interned = self.arena.push_bytes(&b, &self.hasher)?;
                                    stage.push((), 0, interned, interned.hash, &self.arena, stream);
                                }
                                stage.flush(stream);
                            }
                        }
                    }
                }
                DistinctStreamSet::GroupedInt64 { groups, streams } => {
                    let OwnedGroupKey::Int64(v) = group.key else {
                        return Err(DataFusionError::Internal(
                            "expected Int64 OwnedGroupKey in GroupedInt64 partial merge".to_owned(),
                        ));
                    };
                    let gk = Int64GroupKey(v);
                    let gh = gk.hash_key(&self.arena, &self.hasher);
                    let mut budget = IngestBudget::new(&mut self.ingest_reservation, current_alloc);
                    let slot = groups.try_probe_or_insert(gk, gh, &self.arena, &mut budget)?;
                    groups.merge_partial_riders(slot, &group.riders);
                    for (d_idx, vals) in group.distinct_values.into_iter().enumerate() {
                        push_partial_distinct_vals(
                            &mut streams[d_idx],
                            gk,
                            gh,
                            vals,
                            &mut self.arena,
                            &self.hasher,
                        )?;
                    }
                }
                DistinctStreamSet::GroupedDict { .. } => {
                    unreachable!("ensure_arena_grouped upgrades GroupedDict before merge_partial");
                }
                DistinctStreamSet::Grouped { groups, streams } => {
                    let gk = intern_owned_group_key(&group.key, &mut self.arena, &self.hasher)?;
                    let gh = gk.hash_key(&self.arena, &self.hasher);
                    let mut budget = IngestBudget::new(&mut self.ingest_reservation, current_alloc);
                    let slot = groups.try_probe_or_insert(gk, gh, &self.arena, &mut budget)?;
                    groups.merge_partial_riders(slot, &group.riders);
                    for (d_idx, vals) in group.distinct_values.into_iter().enumerate() {
                        push_partial_distinct_vals(
                            &mut streams[d_idx],
                            gk,
                            gh,
                            vals,
                            &mut self.arena,
                            &self.hasher,
                        )?;
                    }
                }
            }
        }
        let current_bytes = self.allocated_bytes();
        self.ingest_reservation.try_grow_to(current_bytes)?;
        Ok(())
    }

    /// Drops all retained dictionary handles held by per-column
    /// [`DictCodeCache`]s so no uncached [`RetainedDict`] outlives the caller's
    /// scan scratch reservation.
    pub(crate) fn unbind_dict_caches(&mut self) {
        self.group_dict_cache.unbind();
        for c in &mut self.distinct_dict_caches {
            c.unbind();
        }
    }

    /// Releases per-tile scratch buffers and bound dictionary handles, syncing
    /// [`Self::ingest_reservation`] to the exact retained state before merge.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if syncing retained
    /// bytes against the query memory pool fails.
    fn release_ingest_scratch(&mut self) -> DataFusionResult<()> {
        self.unbind_dict_caches();
        self.group_dict_cache = DictCodeCache::default();
        self.dict_group_cache = DictGroupCodeCache::default();
        self.distinct_dict_caches.clear();
        self.str_interner = BoundedStringInterner::default();
        self.stream_set.release_dedup_fronts();
        self.row_keys_scratch = Vec::new();
        self.row_dict_keys_scratch = Vec::new();
        self.row_i64_keys_scratch = Vec::new();
        self.row_hashes_scratch = Vec::new();
        self.row_slots_scratch = Vec::new();
        self.row_any_distinct_scratch = Vec::new();
        let retained = self.allocated_bytes();
        self.ingest_reservation.sync_exact(retained)
    }

    /// Runs radix merge across all partitions and produces [`PartialDistinctState`]
    /// for `Partial -> Final` handoff, releasing all reservations on completion.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory pool OOM.
    #[cfg(test)]
    pub(crate) fn finish_partial(self) -> DataFusionResult<PartialDistinctState> {
        let output = self.run_merge(AggregateOutputMode::Partial, None)?;
        let out_groups = match output.groups {
            RetainedMergeGroups::Standard(gs) => gs
                .into_iter()
                .map(|g| PartialDistinctGroup {
                    key: own_group_key(g.key, &output.arena),
                    distinct_values: g.distinct_values,
                    riders: g.riders,
                })
                .collect(),
            RetainedMergeGroups::Dict(gs) => gs
                .into_iter()
                .map(|g| PartialDistinctGroup {
                    key: if g.key.is_null() {
                        OwnedGroupKey::Bytes(None)
                    } else {
                        OwnedGroupKey::Bytes(Some(output.dicts.get_bytes(g.key).to_vec()))
                    },
                    distinct_values: g.distinct_values,
                    riders: g.riders,
                })
                .collect(),
        };
        drop(output.arena);
        drop(output.dicts);
        Ok(PartialDistinctState { groups: out_groups })
    }

    /// Runs radix merge across all partitions and emits a finalized SQL
    /// [`RecordBatch`] (`[group_key?, distinct_counts..., rider_finals...]`),
    /// retaining reservations through final batch emission and releasing them
    /// once the batch is constructed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on OOM, UTF-8 validation failure, or Arrow
    /// batch construction error.
    #[cfg(test)]
    pub(crate) fn finish_final(self) -> DataFusionResult<RecordBatch> {
        let (batch, _res) = self.finish_final_top_k_with_reservation(None)?;
        Ok(batch)
    }

    /// Runs radix merge across all partitions and emits a finalized SQL
    /// [`RecordBatch`] paired with its live output [`FusedReservation`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on OOM, UTF-8 validation failure, or Arrow
    /// batch construction error.
    pub(crate) fn finish_final_with_reservation(
        self,
    ) -> DataFusionResult<(RecordBatch, FusedReservation)> {
        self.finish_final_top_k_with_reservation(None)
    }

    /// Runs radix merge across all partitions with an optional pushed-down
    /// [`DistinctTopKSpec`] and emits at most `limit` winning finalized rows
    /// paired with their live output [`FusedReservation`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on OOM, UTF-8 validation failure, or Arrow
    /// batch construction error.
    pub(crate) fn finish_final_top_k_with_reservation(
        self,
        top_k: Option<DistinctTopKSpec>,
    ) -> DataFusionResult<(RecordBatch, FusedReservation)> {
        let spec = self.spec.clone();
        let memory_pool = Arc::clone(&self.memory_pool);
        let mode = match spec.output_mode {
            AggregateOutputMode::Partial => AggregateOutputMode::Final,
            other => other,
        };
        let output = self.run_merge(mode, top_k)?;
        let (batch, output_res) = match &output.groups {
            RetainedMergeGroups::Standard(gs) => {
                emit_merged_batch(&spec, mode, &output.arena, gs, &memory_pool, None)?
            }
            RetainedMergeGroups::Dict(gs) => {
                emit_dict_merged_batch(&spec, mode, &output.dicts, gs, &memory_pool, None)?
            }
        };
        drop(output);
        Ok((batch, output_res))
    }

    /// Runs radix merge across all partitions and emits a DataFusion-compatible
    /// `Partial` [`RecordBatch`] (`[group_key?, distinct_lists..., rider_partials...]`),
    /// retaining reservations through output batch emission and releasing them
    /// once the batch is constructed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on OOM, UTF-8 validation failure, or Arrow
    /// batch construction error.
    #[cfg(test)]
    pub(crate) fn finish_partial_batch(self) -> DataFusionResult<RecordBatch> {
        let (batch, _res) = self.finish_partial_batch_with_reservation()?;
        Ok(batch)
    }

    /// Runs radix merge across all partitions and emits a DataFusion-compatible
    /// `Partial` [`RecordBatch`] paired with its live output
    /// [`FusedReservation`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on OOM, UTF-8 validation failure, or Arrow
    /// batch construction error.
    pub(crate) fn finish_partial_batch_with_reservation(
        self,
    ) -> DataFusionResult<(RecordBatch, FusedReservation)> {
        let spec = self.spec.clone();
        let memory_pool = Arc::clone(&self.memory_pool);
        let output = self.run_merge(AggregateOutputMode::Partial, None)?;
        let (batch, output_res) = match &output.groups {
            RetainedMergeGroups::Standard(gs) => emit_merged_batch(
                &spec,
                AggregateOutputMode::Partial,
                &output.arena,
                gs,
                &memory_pool,
                None,
            )?,
            RetainedMergeGroups::Dict(gs) => emit_dict_merged_batch(
                &spec,
                AggregateOutputMode::Partial,
                &output.dicts,
                gs,
                &memory_pool,
                None,
            )?,
        };
        drop(output);
        Ok((batch, output_res))
    }

    /// Synchronous single-aggregator merge driver used by unit tests and
    /// direct single-worker callers.
    ///
    /// Keeps the backing [`ByteArena`] continuously charged inside
    /// [`RetainedMergeOutput`] with zero release/reacquire gap through output
    /// emission.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on merge failure.
    fn run_merge(
        mut self,
        mode: AggregateOutputMode,
        top_k: Option<DistinctTopKSpec>,
    ) -> DataFusionResult<RetainedMergeOutput> {
        self.release_ingest_scratch()?;
        let Self {
            spec,
            memory_pool,
            ingest_reservation,
            arena,
            dict_registry,
            hasher,
            stream_set,
            rider_kinds,
            consumed_rows,
            ..
        } = self;

        let num_distincts = spec.distincts.len();
        let effective_top_k = if mode.is_partial() { None } else { top_k };
        let ingest_pool = IngestReservationPool::new(vec![ingest_reservation]);

        if consumed_rows == 0 || effective_top_k.is_some_and(|tk| tk.limit == 0) {
            drop(stream_set);
            ingest_pool.shrink_to(
                arena
                    .allocated_bytes()
                    .saturating_add(dict_registry.allocated_bytes()),
            );
            return Ok(RetainedMergeOutput {
                arena,
                dicts: dict_registry,
                groups: RetainedMergeGroups::Standard(Vec::new()),
                _arena_reservation: ingest_pool,
                _group_reservations: Vec::new(),
            });
        }

        match stream_set {
            DistinctStreamSet::Global {
                riders,
                streams,
                dict_streams,
            } => {
                if effective_top_k.is_some_and(|tk| tk.offset >= 1) {
                    drop(streams);
                    drop(dict_streams);
                    ingest_pool.shrink_to(
                        arena
                            .allocated_bytes()
                            .saturating_add(dict_registry.allocated_bytes()),
                    );
                    return Ok(RetainedMergeOutput {
                        arena,
                        dicts: dict_registry,
                        groups: RetainedMergeGroups::Standard(Vec::new()),
                        _arena_reservation: ingest_pool,
                        _group_reservations: Vec::new(),
                    });
                }
                let mut global_counts = vec![0u64; num_distincts];
                let mut global_values: Vec<Vec<DistinctScalar>> = if mode.is_partial() {
                    (0..num_distincts).map(|_| Vec::new()).collect()
                } else {
                    Vec::new()
                };
                let mut global_val_res =
                    TrackedReservation::new("FusedDistinct::global_group", &memory_pool);
                let mut global_val_bytes = 0usize;
                let dedup_ctx = DedupContext {
                    arena: &arena,
                    hasher: &hasher,
                    memory_pool: &memory_pool,
                    ingest_res: Some(&ingest_pool),
                    max_dedup_threads: 1,
                    cancel: None,
                    #[cfg(test)]
                    workers_probe: None,
                };
                for (d_idx, (stream, dict_stream)) in
                    streams.into_iter().zip(dict_streams).enumerate()
                {
                    let arena_parts = stream.finish();
                    let (dict_parts, owner_runs) = dict_stream.finish();
                    for (part_idx, (chunks, dict_chunks)) in
                        arena_parts.into_iter().zip(dict_parts).enumerate()
                    {
                        let has_arena = chunks.total_pairs() > 0;
                        let has_dict = dict_chunks.iter().any(|c| !c.is_empty());
                        let has_runs = owner_runs
                            .iter()
                            .any(|(_, r)| !r.partition(part_idx).is_empty());
                        if !has_arena && !has_dict && !has_runs {
                            continue;
                        }
                        if (has_dict || has_runs) && !has_arena {
                            if has_runs {
                                if mode.is_partial() {
                                    let mut cb = |bytes: &[u8]| -> DataFusionResult<()> {
                                        let extra = bytes.len();
                                        push_admitted_vec_with(
                                            &mut global_values[d_idx],
                                            extra,
                                            &mut global_val_bytes,
                                            0,
                                            &mut global_val_res,
                                            || DistinctScalar::Bytes(bytes.to_vec()),
                                        )?;
                                        global_counts[d_idx] =
                                            global_counts[d_idx].saturating_add(1);
                                        Ok(())
                                    };
                                    let _ = dedup_global_dict_with_owner_runs(
                                        part_idx,
                                        &owner_runs,
                                        dict_chunks,
                                        &dict_registry,
                                        &dedup_ctx,
                                        Some(&mut cb),
                                    )?;
                                } else {
                                    let delta = dedup_global_dict_with_owner_runs(
                                        part_idx,
                                        &owner_runs,
                                        dict_chunks,
                                        &dict_registry,
                                        &dedup_ctx,
                                        None,
                                    )?;
                                    global_counts[d_idx] =
                                        global_counts[d_idx].saturating_add(delta);
                                }
                            } else if mode.is_partial() {
                                dedup_global_dict_values(
                                    dict_chunks,
                                    &dict_registry,
                                    &dedup_ctx,
                                    |bytes| {
                                        let extra = bytes.len();
                                        push_admitted_vec_with(
                                            &mut global_values[d_idx],
                                            extra,
                                            &mut global_val_bytes,
                                            0,
                                            &mut global_val_res,
                                            || DistinctScalar::Bytes(bytes.to_vec()),
                                        )?;
                                        global_counts[d_idx] =
                                            global_counts[d_idx].saturating_add(1);
                                        Ok(())
                                    },
                                )?;
                            } else {
                                let delta = dedup_global_dict_counts(
                                    dict_chunks,
                                    &dict_registry,
                                    &dedup_ctx,
                                )?;
                                global_counts[d_idx] = global_counts[d_idx].saturating_add(delta);
                            }
                        } else if (has_dict || has_runs) && has_arena {
                            let DistinctPartitionChunks::Bytes(arena_chunks) = chunks else {
                                return Err(DataFusionError::Internal(
                                    "mixed global dict chunks paired with non-Bytes arena chunks"
                                        .to_owned(),
                                ));
                            };
                            if mode.is_partial() {
                                let delta = dedup_global_mixed_bytes(
                                    part_idx,
                                    &owner_runs,
                                    dict_chunks,
                                    arena_chunks,
                                    &dict_registry,
                                    &dedup_ctx,
                                    |bytes| {
                                        let extra = bytes.len();
                                        push_admitted_vec_with(
                                            &mut global_values[d_idx],
                                            extra,
                                            &mut global_val_bytes,
                                            0,
                                            &mut global_val_res,
                                            || DistinctScalar::Bytes(bytes.to_vec()),
                                        )
                                    },
                                )?;
                                global_counts[d_idx] = global_counts[d_idx].saturating_add(delta);
                            } else {
                                let delta = dedup_global_mixed_bytes(
                                    part_idx,
                                    &owner_runs,
                                    dict_chunks,
                                    arena_chunks,
                                    &dict_registry,
                                    &dedup_ctx,
                                    |_| Ok(()),
                                )?;
                                global_counts[d_idx] = global_counts[d_idx].saturating_add(delta);
                            }
                        } else if mode.is_partial() {
                            chunks.dedup_values(&dedup_ctx, |(), scalar| {
                                let extra = scalar.extra_heap_bytes();
                                let vals = &mut global_values[d_idx];
                                let cap_before = vals.capacity();
                                vals.push(scalar);
                                let cap_growth = vals.capacity().saturating_sub(cap_before);
                                global_val_bytes = global_val_bytes
                                    .saturating_add(
                                        cap_growth.saturating_mul(size_of::<DistinctScalar>()),
                                    )
                                    .saturating_add(extra);
                                global_val_res.try_grow_to(global_val_bytes)?;
                                global_counts[d_idx] = global_counts[d_idx].saturating_add(1);
                                Ok(())
                            })?;
                        } else {
                            chunks.dedup_counts(&dedup_ctx, |(), delta| {
                                global_counts[d_idx] = global_counts[d_idx].saturating_add(delta);
                                Ok(())
                            })?;
                        }
                    }
                }
                let groups = vec![MergedGroup {
                    key: FusedGroupKey::Empty,
                    distinct_counts: global_counts,
                    distinct_values: global_values,
                    riders,
                }];
                global_val_res.sync_exact(merged_groups_bytes(&groups))?;
                ingest_pool.shrink_to(
                    arena
                        .allocated_bytes()
                        .saturating_add(dict_registry.allocated_bytes()),
                );
                Ok(RetainedMergeOutput {
                    arena,
                    dicts: dict_registry,
                    groups: RetainedMergeGroups::Standard(groups),
                    _arena_reservation: ingest_pool,
                    _group_reservations: vec![global_val_res],
                })
            }
            DistinctStreamSet::GroupedInt64 { groups, streams } => {
                let (merged_groups, group_reservations) = run_single_grouped_merge(
                    groups,
                    streams,
                    &rider_kinds,
                    num_distincts,
                    mode,
                    effective_top_k,
                    &arena,
                    &hasher,
                    &memory_pool,
                    &ingest_pool,
                )?;
                let (fused_groups, group_reservations) = convert_int64_merged_groups_admitted(
                    merged_groups,
                    group_reservations,
                    &memory_pool,
                )?;
                ingest_pool.shrink_to(
                    arena
                        .allocated_bytes()
                        .saturating_add(dict_registry.allocated_bytes()),
                );
                Ok(RetainedMergeOutput {
                    arena,
                    dicts: dict_registry,
                    groups: RetainedMergeGroups::Standard(fused_groups),
                    _arena_reservation: ingest_pool,
                    _group_reservations: group_reservations,
                })
            }
            DistinctStreamSet::GroupedDict { groups, streams } => {
                let (merged_groups, group_reservations) = run_single_dict_grouped_merge(
                    groups,
                    streams,
                    &rider_kinds,
                    num_distincts,
                    mode,
                    effective_top_k,
                    &arena,
                    &dict_registry,
                    &hasher,
                    &memory_pool,
                    &ingest_pool,
                )?;
                ingest_pool.shrink_to(
                    arena
                        .allocated_bytes()
                        .saturating_add(dict_registry.allocated_bytes()),
                );
                Ok(RetainedMergeOutput {
                    arena,
                    dicts: dict_registry,
                    groups: RetainedMergeGroups::Dict(merged_groups),
                    _arena_reservation: ingest_pool,
                    _group_reservations: group_reservations,
                })
            }
            DistinctStreamSet::Grouped { groups, streams } => {
                let (merged_groups, group_reservations) = run_single_grouped_merge(
                    groups,
                    streams,
                    &rider_kinds,
                    num_distincts,
                    mode,
                    effective_top_k,
                    &arena,
                    &hasher,
                    &memory_pool,
                    &ingest_pool,
                )?;
                ingest_pool.shrink_to(
                    arena
                        .allocated_bytes()
                        .saturating_add(dict_registry.allocated_bytes()),
                );
                Ok(RetainedMergeOutput {
                    arena,
                    dicts: dict_registry,
                    groups: RetainedMergeGroups::Standard(merged_groups),
                    _arena_reservation: ingest_pool,
                    _group_reservations: group_reservations,
                })
            }
        }
    }
}

/// Pushes `PartialDistinctGroup` scalar values into a typed stream (tests only).
#[cfg(test)]
fn push_partial_distinct_vals<K: MergeGroupKey>(
    stream: &mut TypedDistinctStream<K>,
    gk: K,
    gh: u64,
    vals: Vec<DistinctScalar>,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
) -> DataFusionResult<()> {
    match stream {
        TypedDistinctStream::I32(stream) => {
            let mut stage = DistinctSwwcStage::new();
            for v in vals {
                let DistinctScalar::I32(i) = v else {
                    return Err(DataFusionError::Internal(
                        "expected I32 DistinctScalar in partial merge".to_owned(),
                    ));
                };
                let vh = i.hash_val(arena, hasher);
                stage.push(gk, gh, i, vh, arena, stream);
            }
            stage.flush(stream);
        }
        TypedDistinctStream::I64(stream) => {
            let mut stage = DistinctSwwcStage::new();
            for v in vals {
                let DistinctScalar::I64(i) = v else {
                    return Err(DataFusionError::Internal(
                        "expected I64 DistinctScalar in partial merge".to_owned(),
                    ));
                };
                let vh = i.hash_val(arena, hasher);
                stage.push(gk, gh, i, vh, arena, stream);
            }
            stage.flush(stream);
        }
        TypedDistinctStream::U64(stream) => {
            let mut stage = DistinctSwwcStage::new();
            for v in vals {
                let DistinctScalar::U64(u) = v else {
                    return Err(DataFusionError::Internal(
                        "expected U64 DistinctScalar in partial merge".to_owned(),
                    ));
                };
                let vh = u.hash_val(arena, hasher);
                stage.push(gk, gh, u, vh, arena, stream);
            }
            stage.flush(stream);
        }
        TypedDistinctStream::Bytes(stream) => {
            let mut stage = DistinctSwwcStage::new();
            for v in vals {
                let DistinctScalar::Bytes(b) = v else {
                    return Err(DataFusionError::Internal(
                        "expected Bytes DistinctScalar in partial merge".to_owned(),
                    ));
                };
                let interned = arena.push_bytes(&b, hasher)?;
                stage.push(gk, gh, interned, interned.hash, arena, stream);
            }
            stage.flush(stream);
        }
    }
    Ok(())
}

/// Converts a specialized [`MergedGroup<K>`] into [`MergedGroup<FusedGroupKey>`]
/// for Arrow batch emission.
#[inline]
fn into_fused_merged_group<K: MergeGroupKey + Into<FusedGroupKey>>(
    g: MergedGroup<K>,
) -> MergedGroup<FusedGroupKey> {
    MergedGroup {
        key: g.key.into(),
        distinct_counts: g.distinct_counts,
        distinct_values: g.distinct_values,
        riders: g.riders,
    }
}

/// Releases up to `bytes` of dropped container memory across `reservations`.
///
/// # Errors
///
/// Propagates any [`TrackedReservation::sync_exact`] failure.
fn release_bytes_from_reservations(
    reservations: &mut [TrackedReservation],
    mut bytes: usize,
) -> DataFusionResult<()> {
    for res in reservations.iter_mut() {
        if bytes == 0 {
            break;
        }
        let held = res.reserved_bytes();
        if held == 0 {
            continue;
        }
        let drop_now = held.min(bytes);
        res.sync_exact(held.saturating_sub(drop_now))?;
        bytes = bytes.saturating_sub(drop_now);
    }
    Ok(())
}

/// Appends `src` groups and their `src_res` reservations into `dst` / `dst_res`,
/// pre-admitting any outer [`Vec`] spine reallocation on `spine_res` BEFORE
/// extending `dst` and releasing `src`'s dropped outer spine bytes from
/// `src_res`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `dst` spine growth
/// exceeds the query memory pool.
fn extend_admitted_merged_groups<K: MergeGroupKey>(
    dst: &mut Vec<MergedGroup<K>>,
    dst_res: &mut Vec<TrackedReservation>,
    spine_res: &mut TrackedReservation,
    src: Vec<MergedGroup<K>>,
    mut src_res: Vec<TrackedReservation>,
) -> DataFusionResult<()> {
    if src.is_empty() {
        return Ok(());
    }
    if dst.is_empty() {
        *dst = src;
        dst_res.extend(src_res.into_iter().filter(|r| r.reserved_bytes() > 0));
        return Ok(());
    }
    let prev_spine_reserved = spine_res.reserved_bytes();
    let spine_growth = vec_growth_bytes_for(dst, src.len());
    if spine_growth > 0 {
        spine_res.try_grow_to(prev_spine_reserved.saturating_add(spine_growth))?;
    }
    let dropped_src_spine = src.capacity().saturating_mul(size_of::<MergedGroup<K>>());
    let cap_before = dst.capacity();
    dst.extend(src);
    let cap_delta = dst.capacity().saturating_sub(cap_before);
    let exact_spine_reserved =
        prev_spine_reserved.saturating_add(cap_delta.saturating_mul(size_of::<MergedGroup<K>>()));
    spine_res.sync_exact(exact_spine_reserved)?;
    release_bytes_from_reservations(&mut src_res, dropped_src_spine)?;
    dst_res.extend(src_res.into_iter().filter(|r| r.reserved_bytes() > 0));
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Thread-local counter incremented right before allocating the destination
    /// `Vec<MergedGroup<FusedGroupKey>>` spine in
    /// [`convert_int64_merged_groups_admitted`] so OOM tests prove refusal strictly
    /// precedes destination allocation.
    static INT64_CONVERSION_DST_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

/// Resets the test-only `int64 -> fused` destination-allocation counter on the
/// current thread.
#[cfg(test)]
fn reset_int64_conversion_dst_allocs() {
    INT64_CONVERSION_DST_ALLOCS.with(|c| c.set(0));
}

/// Returns the test-only `int64 -> fused` destination-allocation count on the
/// current thread.
#[cfg(test)]
fn int64_conversion_dst_allocs() -> usize {
    INT64_CONVERSION_DST_ALLOCS.with(Cell::get)
}

/// Converts `int_groups` into `Vec<MergedGroup<FusedGroupKey>>`, pre-admitting
/// the full destination outer [`Vec`] spine BEFORE allocating while
/// `int_groups` is still live, then releasing `int_groups`'s dropped spine from
/// `reservations`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the converted spine
/// exceeds `memory_pool`.
fn convert_int64_merged_groups_admitted(
    int_groups: Vec<MergedGroup<Int64GroupKey>>,
    mut reservations: Vec<TrackedReservation>,
    memory_pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<(Vec<MergedGroup<FusedGroupKey>>, Vec<TrackedReservation>)> {
    if int_groups.is_empty() {
        return Ok((Vec::new(), reservations));
    }
    let mut fused_spine_res =
        TrackedReservation::new("FusedDistinct::int64_to_fused_groups", memory_pool);
    let fused_spine_bytes = int_groups
        .len()
        .saturating_mul(size_of::<MergedGroup<FusedGroupKey>>());
    fused_spine_res.try_grow_to(fused_spine_bytes)?;
    let dropped_int_spine = int_groups
        .capacity()
        .saturating_mul(size_of::<MergedGroup<Int64GroupKey>>());
    #[cfg(test)]
    INT64_CONVERSION_DST_ALLOCS.with(|c| c.set(c.get().saturating_add(1)));
    let mut fused_groups = Vec::with_capacity(int_groups.len());
    fused_groups.extend(int_groups.into_iter().map(into_fused_merged_group));
    release_bytes_from_reservations(&mut reservations, dropped_int_spine)?;
    reservations.retain(|r| r.reserved_bytes() > 0);
    fused_spine_res.sync_exact(
        fused_groups
            .capacity()
            .saturating_mul(size_of::<MergedGroup<FusedGroupKey>>()),
    )?;
    if fused_spine_res.reserved_bytes() > 0 {
        reservations.push(fused_spine_res);
    }
    Ok((fused_groups, reservations))
}

/// Runs single-worker grouped radix merge across all `NUM_PARTITIONS`
/// partitions, optionally folding completed partitions into a bounded
/// [`BoundedTopKHeap`] (`limit + offset`) and dropping each full partition
/// immediately.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on merge failure.
#[expect(
    clippy::too_many_arguments,
    reason = "internal single-worker grouped merge helper passing worker group table, streams, spec metadata, optional Top-K spec, arena, hasher, memory pool, and ingest pool"
)]
fn run_single_grouped_merge<K: MergeGroupKey>(
    groups: WorkerGroupTable<K>,
    streams: Vec<TypedDistinctStream<K>>,
    rider_kinds: &[RiderKind],
    num_distincts: usize,
    mode: AggregateOutputMode,
    effective_top_k: Option<DistinctTopKSpec>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    memory_pool: &Arc<dyn MemoryPool>,
    ingest_pool: &IngestReservationPool,
) -> DataFusionResult<(Vec<MergedGroup<K>>, Vec<TrackedReservation>)> {
    let rider_parts = groups.into_partitioned_rider_chunks(memory_pool, ingest_pool)?;
    let mut per_part_distincts: [Vec<(usize, DistinctPartitionChunks<K>)>; NUM_PARTITIONS] =
        std::array::from_fn(|_| Vec::new());
    for (d_idx, stream) in streams.into_iter().enumerate() {
        let parts = stream.finish();
        for (p, chunks) in parts.into_iter().enumerate() {
            if chunks.total_pairs() > 0 {
                per_part_distincts[p].push((d_idx, chunks));
            }
        }
    }

    let ctx = PartitionMergeContext {
        rider_kinds,
        num_distincts,
        mode,
        arena,
        hasher,
        memory_pool,
        ingest_res: Some(ingest_pool),
        max_dedup_threads: 1,
        cancel: None,
        top_k: effective_top_k,
    };

    if let Some(tk) = effective_top_k {
        let mut topk_res = TrackedReservation::new("FusedDistinct::single_top_k", memory_pool);
        topk_res.try_grow_to(BoundedTopKHeap::<K>::initial_container_bytes(tk))?;
        let mut topk_heap = BoundedTopKHeap::new(tk, arena);
        for (rc, dc) in rider_parts.into_iter().zip(per_part_distincts) {
            let rider_chunks = if rc.is_empty() { Vec::new() } else { vec![rc] };
            let merged = merge_partition(rider_chunks, dc, &ctx)?;
            let (p_groups, reservations) = merged.into_parts();
            topk_heap.try_offer_all(p_groups, &mut topk_res, 0, None)?;
            topk_res.sync_exact(topk_heap.allocated_bytes())?;
            drop(reservations);
        }
        let final_groups = topk_heap.try_into_final_groups(None)?;
        topk_res.sync_exact(merged_groups_bytes(&final_groups))?;
        return Ok((final_groups, vec![topk_res]));
    }

    let mut all_groups = Vec::new();
    let mut group_reservations: Vec<TrackedReservation> = Vec::new();
    let mut spine_res = TrackedReservation::new("FusedDistinct::single_groups_spine", memory_pool);
    for (rc, dc) in rider_parts.into_iter().zip(per_part_distincts) {
        let rider_chunks = if rc.is_empty() { Vec::new() } else { vec![rc] };
        let merged = merge_partition(rider_chunks, dc, &ctx)?;
        let (p_groups, reservations) = merged.into_parts();
        extend_admitted_merged_groups(
            &mut all_groups,
            &mut group_reservations,
            &mut spine_res,
            p_groups,
            reservations,
        )?;
    }
    if spine_res.reserved_bytes() > 0 {
        group_reservations.push(spine_res);
    }
    Ok((all_groups, group_reservations))
}

/// Folds one tile of one ordinary rider column directly into a global scalar
/// [`RiderState`] without per-row [`RiderKind`]/[`RiderState`] enum dispatch.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if the rider column is missing or
/// mismatched, or [`DataFusionError::Execution`] on unsupported input types.
fn fold_global_rider_tile(
    state: &mut RiderState,
    rider_spec: &RiderColSpec,
    cols: &[Option<TileColumn<'_>>],
    num_rows: usize,
) -> DataFusionResult<()> {
    if let (RiderKind::CountStar, RiderState::Count(dst)) = (&rider_spec.kind, &mut *state) {
        let delta = i64::try_from(num_rows).unwrap_or(i64::MAX);
        *dst = dst.wrapping_add(delta);
        return Ok(());
    }
    let get_col = |label: &str| -> DataFusionResult<&TileColumn<'_>> {
        let col_idx = rider_spec
            .col_idx
            .ok_or_else(|| DataFusionError::Internal(format!("{label} rider missing col_idx")))?;
        cols.get(col_idx).and_then(Option::as_ref).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "missing rider column {col_idx} in fused distinct tile"
            ))
        })
    };
    match (&rider_spec.kind, state) {
        (RiderKind::Sum { .. }, RiderState::SumI64 { sum, has_value }) => {
            let col = get_col("SUM(col)")?;
            if let Some(vals) = col.as_contiguous_i64_slice(num_rows) {
                if !vals.is_empty() {
                    let mut acc = *sum;
                    for &v in vals {
                        acc = acc.wrapping_add(v);
                    }
                    *sum = acc;
                    *has_value = true;
                }
                return Ok(());
            }
            if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                if !vals.is_empty() {
                    let mut acc = *sum;
                    for &v in vals {
                        acc = acc.wrapping_add(i64::from(v));
                    }
                    *sum = acc;
                    *has_value = true;
                }
                return Ok(());
            }
            for r in 0..num_rows {
                if let Some(v) = col.extract_i64(r)? {
                    *sum = sum.wrapping_add(v);
                    *has_value = true;
                }
            }
            Ok(())
        }
        (RiderKind::Avg { .. }, RiderState::Avg { sum, count }) => {
            let col = get_col("AVG(col)")?;
            if let Some(vals) = col.as_contiguous_i64_slice(num_rows) {
                let mut acc = *sum;
                for &v in vals {
                    acc += v as f64;
                }
                *sum = acc;
                *count = count.saturating_add(vals.len() as u64);
                return Ok(());
            }
            if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                let mut acc = *sum;
                for &v in vals {
                    acc += f64::from(v);
                }
                *sum = acc;
                *count = count.saturating_add(vals.len() as u64);
                return Ok(());
            }
            if let Some(vals) = col.as_contiguous_f64_slice(num_rows) {
                let mut acc = *sum;
                for &v in vals {
                    acc += v;
                }
                *sum = acc;
                *count = count.saturating_add(vals.len() as u64);
                return Ok(());
            }
            for r in 0..num_rows {
                if let Some(v) = col.extract_f64(r)? {
                    *sum += v;
                    *count = count.saturating_add(1);
                }
            }
            Ok(())
        }
        (_, other_state) => {
            for r in 0..num_rows {
                update_rider_from_tile_col(other_state, cols, r, rider_spec)?;
            }
            Ok(())
        }
    }
}

/// Ingests one grouped tile for already-extracted typed group keys `row_keys`
/// and hashes `row_hashes`, folding riders column-by-column without per-row
/// [`RiderState`] dispatch and streaming non-null distinct values through
/// specialized primitive loops and [`LocalDedupFront`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM, missing column, or unsupported type.
#[expect(
    clippy::too_many_arguments,
    reason = "internal grouped tile ingestion helper passing spec, columns, key/hash/slot/mask scratches, group table, distinct streams, caches, interner, arena, hasher, and memory budget"
)]
fn ingest_grouped_tile_for_keys<K: MergeGroupKey>(
    spec: &FusedDistinctSpec,
    cols: &[Option<TileColumn<'_>>],
    num_rows: usize,
    row_keys: &[K],
    row_hashes: &[u64],
    row_slots_scratch: &mut Vec<usize>,
    slots_prepopulated: bool,
    row_any_distinct_scratch: &mut Vec<bool>,
    groups: &mut WorkerGroupTable<K>,
    streams: &mut [TypedDistinctStream<K>],
    distinct_dict_caches: &mut [DictCodeCache],
    str_interner: &mut BoundedStringInterner,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    let mut tile_hashes = 0usize;
    let num_riders = spec.riders.len();
    let num_distincts = spec.distincts.len();

    // 1. Resolve dense group slots and fold ordinary riders column-by-column
    //    into `WorkerGroupTable` (zero per-row `RiderState` enum dispatch).
    if num_riders > 0 {
        if !slots_prepopulated {
            groups.resolve_slots_batch(
                row_keys,
                row_hashes,
                num_rows,
                row_slots_scratch,
                arena,
                budget,
            )?;
        }
        groups.fold_riders_tile(&spec.riders, cols, row_slots_scratch, num_rows)?;
    } else if num_distincts == 0 {
        for r in 0..num_rows {
            let _ = groups.try_probe_or_insert(row_keys[r], row_hashes[r], arena, budget)?;
        }
    } else if num_distincts > 1 {
        row_any_distinct_scratch.clear();
        row_any_distinct_scratch.resize(num_rows, false);
    }

    // 2. Push non-NULL distinct values into isolated streams; when
    //    `num_riders == 0`, record group presence ONLY for rows whose distinct
    //    values are all NULL.
    let track_single_null_presence = num_riders == 0 && num_distincts == 1;
    let track_multi_null_presence = num_riders == 0 && num_distincts > 1;
    for (d_idx, d_spec) in spec.distincts.iter().enumerate() {
        let col = cols
            .get(d_spec.col_idx)
            .and_then(Option::as_ref)
            .ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "missing distinct column {} in fused distinct tile",
                    d_spec.col_idx
                ))
            })?;
        match &mut streams[d_idx] {
            TypedDistinctStream::I32(stream) => {
                let mut stage = DistinctSwwcStage::from_stream(stream);
                if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                    if track_multi_null_presence {
                        row_any_distinct_scratch[..num_rows].fill(true);
                    }
                    let mut prev: Option<(K, u64, i32)> = None;
                    let mut last_pushed: Option<(K, i32)> = None;
                    for (r, &val) in vals.iter().enumerate() {
                        let gk = row_keys[r];
                        let gh = row_hashes[r];
                        if let Some((pk, ph, pv)) = prev
                            && pv == val
                            && ph == gh
                            && gk.eq_key(pk, arena)
                        {
                            continue;
                        }
                        let is_first = prev.is_none();
                        prev = Some((gk, gh, val));
                        let vh = mix_u64(u64::from(val.cast_unsigned()));
                        tile_hashes = tile_hashes.saturating_add(1);
                        if is_first {
                            stage.try_push((gk, gh), (val, vh), arena, stream, budget)?;
                        } else {
                            stage.try_push_skip_last((gk, gh), (val, vh), arena, stream, budget)?;
                        }
                        last_pushed = Some((gk, val));
                    }
                    stage.set_staged_last(last_pushed);
                } else {
                    let mut prev: Option<(K, u64, i32)> = None;
                    for r in 0..num_rows {
                        if let Some(val) = col.extract_i32(r)? {
                            if track_multi_null_presence {
                                row_any_distinct_scratch[r] = true;
                            }
                            let gk = row_keys[r];
                            let gh = row_hashes[r];
                            if let Some((pk, ph, pv)) = prev
                                && pv == val
                                && ph == gh
                                && gk.eq_key(pk, arena)
                            {
                                continue;
                            }
                            prev = Some((gk, gh, val));
                            let vh = mix_u64(u64::from(val.cast_unsigned()));
                            tile_hashes = tile_hashes.saturating_add(1);
                            stage.try_push((gk, gh), (val, vh), arena, stream, budget)?;
                        } else if track_single_null_presence {
                            let _ = groups.try_probe_or_insert(
                                row_keys[r],
                                row_hashes[r],
                                arena,
                                budget,
                            )?;
                        }
                    }
                }
                stage.try_flush(stream, budget)?;
            }
            TypedDistinctStream::I64(stream) => {
                let mut stage = DistinctSwwcStage::from_stream(stream);
                let mut prev: Option<(K, u64, i64)> = None;
                let mut last_pushed: Option<(K, i64)> = None;
                let mut push_pair = |gk: K,
                                     gh: u64,
                                     val: i64,
                                     budget: &mut IngestBudget<'_>|
                 -> DataFusionResult<()> {
                    if let Some((pk, ph, pv)) = prev
                        && pv == val
                        && ph == gh
                        && gk.eq_key(pk, arena)
                    {
                        return Ok(());
                    }
                    let is_first = prev.is_none();
                    prev = Some((gk, gh, val));
                    let vh = mix_u64(val.cast_unsigned());
                    tile_hashes = tile_hashes.saturating_add(1);
                    if is_first {
                        stage.try_push((gk, gh), (val, vh), arena, stream, budget)?;
                    } else {
                        stage.try_push_skip_last((gk, gh), (val, vh), arena, stream, budget)?;
                    }
                    last_pushed = Some((gk, val));
                    Ok(())
                };
                if let Some(vals) = col.as_contiguous_i64_slice(num_rows) {
                    if track_multi_null_presence {
                        row_any_distinct_scratch[..num_rows].fill(true);
                    }
                    for (r, &val) in vals.iter().enumerate() {
                        push_pair(row_keys[r], row_hashes[r], val, budget)?;
                    }
                } else if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                    if track_multi_null_presence {
                        row_any_distinct_scratch[..num_rows].fill(true);
                    }
                    for (r, &val) in vals.iter().enumerate() {
                        push_pair(row_keys[r], row_hashes[r], i64::from(val), budget)?;
                    }
                } else {
                    for r in 0..num_rows {
                        if let Some(val) = col.extract_i64(r)? {
                            if track_multi_null_presence {
                                row_any_distinct_scratch[r] = true;
                            }
                            push_pair(row_keys[r], row_hashes[r], val, budget)?;
                        } else if track_single_null_presence {
                            let _ = groups.try_probe_or_insert(
                                row_keys[r],
                                row_hashes[r],
                                arena,
                                budget,
                            )?;
                        }
                    }
                }
                stage.set_staged_last(last_pushed);
                stage.try_flush(stream, budget)?;
            }
            TypedDistinctStream::U64(stream) => {
                let mut stage = DistinctSwwcStage::from_stream(stream);
                let mut prev: Option<(K, u64, u64)> = None;
                let mut last_pushed: Option<(K, u64)> = None;
                let mut push_pair = |gk: K,
                                     gh: u64,
                                     val: u64,
                                     budget: &mut IngestBudget<'_>|
                 -> DataFusionResult<()> {
                    if let Some((pk, ph, pv)) = prev
                        && pv == val
                        && ph == gh
                        && gk.eq_key(pk, arena)
                    {
                        return Ok(());
                    }
                    let is_first = prev.is_none();
                    prev = Some((gk, gh, val));
                    let vh = mix_u64(val);
                    tile_hashes = tile_hashes.saturating_add(1);
                    if is_first {
                        stage.try_push((gk, gh), (val, vh), arena, stream, budget)?;
                    } else {
                        stage.try_push_skip_last((gk, gh), (val, vh), arena, stream, budget)?;
                    }
                    last_pushed = Some((gk, val));
                    Ok(())
                };
                if let Some(vals) = col.as_contiguous_u64_slice(num_rows) {
                    if track_multi_null_presence {
                        row_any_distinct_scratch[..num_rows].fill(true);
                    }
                    for (r, &val) in vals.iter().enumerate() {
                        push_pair(row_keys[r], row_hashes[r], val, budget)?;
                    }
                } else {
                    for r in 0..num_rows {
                        if let Some(val) = col.extract_u64(r)? {
                            if track_multi_null_presence {
                                row_any_distinct_scratch[r] = true;
                            }
                            push_pair(row_keys[r], row_hashes[r], val, budget)?;
                        } else if track_single_null_presence {
                            let _ = groups.try_probe_or_insert(
                                row_keys[r],
                                row_hashes[r],
                                arena,
                                budget,
                            )?;
                        }
                    }
                }
                stage.set_staged_last(last_pushed);
                stage.try_flush(stream, budget)?;
            }
            TypedDistinctStream::Bytes(stream) => {
                let dict_cache = &mut distinct_dict_caches[d_idx];
                ingest_grouped_bytes_distinct(
                    col,
                    num_rows,
                    row_keys,
                    row_hashes,
                    dict_cache,
                    str_interner,
                    arena,
                    hasher,
                    stream,
                    track_single_null_presence.then_some(groups),
                    track_multi_null_presence.then_some(row_any_distinct_scratch.as_mut_slice()),
                    budget,
                )?;
            }
        }
    }

    if track_multi_null_presence {
        for r in 0..num_rows {
            if !row_any_distinct_scratch[r] {
                let _ = groups.try_probe_or_insert(row_keys[r], row_hashes[r], arena, budget)?;
            }
        }
    }
    Ok(tile_hashes)
}

/// One global distinct partition work item for parallel merge.
enum GlobalDistinctWorkItem {
    /// Standard typed distinct partition chunks (`I32`/`I64`/`U64`/`ArenaStr`).
    Standard(usize, DistinctPartitionChunks<()>),
    /// Compact zero-copy 16-byte `(val_hash, dict_id, code)` dictionary chunks.
    DictBytes(usize, Vec<Vec<GlobalDictEntry>>),
    /// Pre-bucketed immutable [`DictOwnerRuns`] for one partition (optionally
    /// combined with dynamic [`GlobalDictEntry`] chunks from uncached dicts).
    OwnerRuns {
        /// Distinct aggregate column index.
        d_idx: usize,
        /// Radix partition index `0..DISTINCT_PARTITIONS`.
        part_idx: usize,
        /// Shared deduplicated list of `(dict_id, Arc<DictOwnerRuns>)` across workers.
        runs: Arc<Vec<(u32, Arc<DictOwnerRuns>)>>,
        /// Optional dynamic dictionary blocks from uncached/fallback slices.
        dict_blocks: Vec<Vec<GlobalDictEntry>>,
    },
    /// Mixed partition combining dictionary entries (dynamic and/or owner runs)
    /// and arena-backed byte pairs.
    MixedBytes {
        /// Distinct aggregate column index.
        d_idx: usize,
        /// Radix partition index `0..DISTINCT_PARTITIONS`.
        part_idx: usize,
        /// Shared deduplicated list of `(dict_id, Arc<DictOwnerRuns>)` across workers.
        runs: Arc<Vec<(u32, Arc<DictOwnerRuns>)>>,
        /// Dynamic dictionary blocks.
        dict_blocks: Vec<Vec<GlobalDictEntry>>,
        /// Arena-backed byte pairs.
        arena_blocks: Vec<Vec<DistinctPair<(), ArenaStr>>>,
    },
}

/// Return payload of one parallel global distinct merge worker paired with
/// its live reservation covering emitted `Partial` distinct values.
type GlobalMergeWorkerOut = (Vec<u64>, Vec<Vec<DistinctScalar>>, TrackedReservation);

/// One grouped radix partition's combined worker rider and distinct chunks.
type GroupedPartitionWork<K> = (Vec<RiderChunk<K>>, Vec<(usize, DistinctPartitionChunks<K>)>);

/// Return payload of one parallel grouped radix partition merge worker.
type GroupedMergeWorkerOut<K> = (Vec<MergedGroup<K>>, Vec<TrackedReservation>);

/// Runs `work_items` across up to `target_partitions.max(1).min(work_items.len())`
/// bounded `tokio::task::JoinSet` blocking CPU workers pulling dynamically from
/// a shared work queue, using an invocation child [`CancellationToken`] that
/// cancels immediately on the first sibling error or parent cancellation and
/// joins every worker cleanly before returning.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation, lock poison, or
/// task failure, or propagates any worker error.
async fn run_bounded_merge_workers<Work, Out, WorkerFn>(
    work_items: Vec<Work>,
    target_partitions: usize,
    cancel: Option<&CancellationToken>,
    task_label: &'static str,
    worker_fn: WorkerFn,
) -> DataFusionResult<Vec<Out>>
where
    Work: Send + 'static,
    Out: Send + 'static,
    WorkerFn: Fn(
            Arc<Vec<Mutex<Option<Work>>>>,
            Arc<AtomicUsize>,
            CancellationToken,
        ) -> DataFusionResult<Out>
        + Send
        + Sync
        + 'static,
{
    if work_items.is_empty() {
        return Ok(Vec::new());
    }
    let num_merge_workers = target_partitions.max(1).min(work_items.len());
    let slots: Arc<Vec<Mutex<Option<Work>>>> = Arc::new(
        work_items
            .into_iter()
            .map(|item| Mutex::new(Some(item)))
            .collect(),
    );
    let next_idx = Arc::new(AtomicUsize::new(0));
    let worker_fn = Arc::new(worker_fn);
    let child_cancel = match cancel {
        Some(parent) => parent.child_token(),
        None => CancellationToken::new(),
    };
    // Dropping this future (early stream cancellation) immediately cancels
    // `child_cancel` so `spawn_blocking` workers stop on their next poll.
    let _cancel_on_drop = CancelOnDropGuard(child_cancel.clone());
    let mut join_set: tokio::task::JoinSet<DataFusionResult<Out>> = tokio::task::JoinSet::new();

    for _ in 0..num_merge_workers {
        let slots_c = Arc::clone(&slots);
        let next_c = Arc::clone(&next_idx);
        let fn_c = Arc::clone(&worker_fn);
        let cancel_c = child_cancel.clone();
        join_set.spawn_blocking(move || {
            let res = fn_c(slots_c, next_c, cancel_c.clone());
            if res.is_err() {
                cancel_c.cancel();
            }
            res
        });
    }

    let mut outputs = Vec::with_capacity(num_merge_workers);
    while let Some(joined) = match cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                child_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            res = join_set.join_next() => res,
        },
        None => join_set.join_next().await,
    } {
        match joined {
            Ok(Ok(out)) => outputs.push(out),
            Ok(Err(err)) => {
                child_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                child_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "{task_label} task failed: {join_err}"
                )));
            }
        }
    }
    Ok(outputs)
}

/// Test-only diagnostics recording skew-aware heavy-partition sub-bucket
/// work-stealing activation during [`merge_workers_parallel`].
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct SkewMergeDiagnostics {
    /// Number of grouped partitions classified as heavy and scattered into
    /// `pair_hash` sub-buckets.
    pub(crate) heavy_partitions: AtomicUsize,
    /// Total number of chunk shards scattered in parallel for heavy partitions.
    pub(crate) scatter_shards_processed: AtomicUsize,
    /// Number of distinct blocking workers that participated in scattering
    /// heavy-partition chunks.
    pub(crate) workers_that_scattered: AtomicUsize,
    /// Total number of `pair_hash` sub-buckets deduplicated via the shared
    /// work-stealing queue.
    pub(crate) heavy_sub_buckets_processed: AtomicUsize,
    /// Number of distinct merge workers that processed at least one heavy
    /// sub-bucket.
    pub(crate) workers_that_processed_heavy: AtomicUsize,
}

/// One scattered `pair_hash` sub-bucket belonging to a heavy grouped partition
/// scheduled onto the shared merge work-stealing queue.
struct HeavySubBucketWork<K: MergeGroupKey> {
    /// Index into `heavy_states`.
    heavy_idx: usize,
    /// Distinct aggregate column index (`0..num_distincts`).
    distinct_idx: usize,
    /// Disjoint `pair_hash` sub-bucket shards (each paired with its scatter
    /// worker's shared reservation).
    bucket: DistinctSubBucket<K>,
}

/// Compact deduplicated output of one heavy-partition sub-bucket paired with
/// its live memory reservation.
struct HeavySubBucketResult<K: MergeGroupKey> {
    /// Distinct aggregate column index (`0..num_distincts`).
    distinct_idx: usize,
    /// Compact per-group unique counts or partial distinct scalars.
    payload: HeavySubBucketPayload<K>,
    /// Live reservation covering `payload`.
    reservation: TrackedReservation,
}

/// Shared coordination state for one heavy grouped partition whose distinct
/// pairs have been scattered into `pair_hash` sub-buckets across merge workers.
struct HeavyPartitionState<K: MergeGroupKey> {
    /// Ordinary rider chunks for this partition (merged once by the final
    /// sub-bucket's completing worker).
    riders: Mutex<Option<Vec<RiderChunk<K>>>>,
    /// Remaining unfinished sub-buckets across all distinct columns of this
    /// heavy partition.
    remaining_sub_buckets: AtomicUsize,
    /// Completed compact sub-bucket results awaiting final fold.
    sub_results: Mutex<Vec<HeavySubBucketResult<K>>>,
}

/// Unified work item claimed dynamically by grouped merge workers.
enum GroupedMergeWorkItem<K: MergeGroupKey> {
    /// One `pair_hash` sub-bucket from a heavy grouped partition.
    HeavySubBucket(HeavySubBucketWork<K>),
    /// One ordinary (non-heavy) grouped radix partition.
    NormalPartition(GroupedPartitionWork<K>),
}

/// Returns `true` when a grouped partition with `part_pairs` distinct pairs
/// exhibits sufficient skew to scatter into `pair_hash` sub-buckets for
/// parallel work-stealing across all `cpu_budget` merge workers.
#[inline]
fn is_heavy_grouped_partition(
    part_pairs: usize,
    total_pairs: usize,
    cpu_budget: usize,
    heavy_threshold: usize,
) -> bool {
    if cpu_budget <= 1 || part_pairs < heavy_threshold {
        return false;
    }
    part_pairs > (total_pairs / cpu_budget).saturating_mul(2)
}

/// Folds a heavy grouped partition's ordinary rider chunks (merged once) and
/// disjoint `pair_hash` sub-bucket dedup results into [`MergedGroup<K>`] rows,
/// optionally pushing straight into a bounded [`BoundedTopKHeap`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
fn fold_heavy_partition<K: MergeGroupKey>(
    rider_chunks: Vec<RiderChunk<K>>,
    sub_results: Vec<HeavySubBucketResult<K>>,
    ctx: &PartitionMergeContext<'_>,
) -> DataFusionResult<(Vec<MergedGroup<K>>, Vec<TrackedReservation>)> {
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let collect_values = ctx.mode.is_partial();
    let effective_top_k = if collect_values { None } else { ctx.top_k };
    let mut tracked =
        TrackedReservation::new("FusedDistinct::fold_heavy_partition", ctx.memory_pool);

    if effective_top_k.is_some_and(|tk| tk.limit == 0) {
        let freed: usize = rider_chunks.iter().map(RiderChunk::allocated_bytes).sum();
        drop(rider_chunks);
        if let Some(ingest) = ctx.ingest_res {
            ingest.release(freed);
        }
        drop(sub_results);
        return Ok((Vec::new(), vec![tracked]));
    }

    let total_rider_rows: usize = rider_chunks.iter().map(RiderChunk::len).sum();
    let init_cap = total_rider_rows.clamp(16, 16_384);
    let est_bytes = MergeTable::<K>::estimate_capacity_bytes(
        init_cap,
        ctx.rider_kinds.len(),
        ctx.num_distincts,
        collect_values,
    );
    tracked.sync_exact(est_bytes)?;

    let mut table =
        MergeTable::with_capacity(init_cap, ctx.rider_kinds, ctx.num_distincts, collect_values);
    let mut prev_alloc = table.allocated_bytes();
    tracked.sync_exact(prev_alloc)?;

    for chunk in rider_chunks {
        if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let freed = chunk.allocated_bytes();
        table.merge_rider_chunk(&chunk, ctx, &mut tracked, 0, &mut prev_alloc)?;
        drop(chunk);
        if let Some(ingest) = ctx.ingest_res {
            ingest.release(freed);
        }
    }

    for sub in sub_results {
        if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let HeavySubBucketResult {
            distinct_idx,
            payload,
            mut reservation,
        } = sub;
        match payload {
            HeavySubBucketPayload::Counts(local_counts) => {
                local_counts.emit_into(ctx.cancel, |group_key, delta| {
                    let h = group_key.hash_key(ctx.arena, ctx.hasher);
                    let (slot, _) = table.try_probe_or_insert(
                        group_key,
                        h,
                        ctx.rider_kinds,
                        ctx.arena,
                        ctx.hasher,
                        &mut tracked,
                        0,
                    )?;
                    table.add_distinct_count(slot, distinct_idx, delta);
                    Ok(())
                })?;
                reservation.sync_exact(0)?;
            }
            HeavySubBucketPayload::Values(vals) => {
                for (i, (group_key, scalar)) in vals.into_iter().enumerate() {
                    if i.is_multiple_of(4_096)
                        && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    let h = group_key.hash_key(ctx.arena, ctx.hasher);
                    let (slot, _) = table.try_probe_or_insert(
                        group_key,
                        h,
                        ctx.rider_kinds,
                        ctx.arena,
                        ctx.hasher,
                        &mut tracked,
                        0,
                    )?;
                    let payload_bytes = scalar.extra_heap_bytes();
                    // Admit into destination reservation BEFORE releasing source charge so
                    // variable-length scalar bytes stay continuously accounted through the move
                    // and are never under-reserved on OOM.
                    table.try_add_distinct_value(slot, distinct_idx, scalar, &mut tracked, 0)?;
                    if payload_bytes > 0 {
                        reservation.shrink_up_to(payload_bytes);
                    }
                }
                reservation.sync_exact(0)?;
            }
        }
    }

    let out = table.try_drain_groups(&mut tracked, 0, ctx.cancel)?;
    drop(table);
    let final_groups = if let Some(tk) = effective_top_k {
        let out_bytes = merged_groups_bytes(&out);
        tracked.try_grow_to(
            out_bytes.saturating_add(BoundedTopKHeap::<K>::initial_container_bytes(tk)),
        )?;
        let mut heap = BoundedTopKHeap::new(tk, ctx.arena);
        heap.try_offer_all(out, &mut tracked, out_bytes, ctx.cancel)?;
        heap.try_into_sorted_groups(ctx.cancel)?
    } else {
        out
    };
    tracked.sync_exact(merged_groups_bytes(&final_groups))?;
    Ok((final_groups, vec![tracked]))
}

/// Pre-admits one shard `Vec` push (or initial allocation) against
/// `assembly_res` before mutating the vector.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if growing the shard vector
/// exceeds the query memory pool.
fn admit_and_push_shard<K: MergeGroupKey, V: DistinctValue>(
    shards: &mut Vec<ScatteredSubBucketShard<K, V>>,
    shard: ScatteredSubBucketShard<K, V>,
    base_bytes: usize,
    shard_vec_bytes: &mut usize,
    assembly_res: &mut TrackedReservation,
) -> DataFusionResult<()> {
    let growth = vec_growth_bytes_for(shards, 1);
    if growth > 0 {
        assembly_res
            .try_grow_to(base_bytes.saturating_add(shard_vec_bytes.saturating_add(growth)))?;
    }
    let cap_before = shards.capacity();
    shards.push(shard);
    let cap_delta = shards.capacity().saturating_sub(cap_before);
    *shard_vec_bytes = shard_vec_bytes
        .saturating_add(cap_delta.saturating_mul(size_of::<ScatteredSubBucketShard<K, V>>()));
    Ok(())
}

/// Executes parallel 32-partition grouped radix merge for concrete group key
/// `K` with LPT scheduling and skew-aware parallel `pair_hash` sub-bucket
/// work-stealing for heavy partitions.
///
/// Heavy partitions (`part_pairs >= heavy_threshold` and
/// `part_pairs > 2 * (total_pairs / cpu_budget)`) scatter their distinct pair
/// chunks into disjoint `pair_hash` sub-buckets pushed onto the same shared
/// work-stealing queue as normal partitions so all `cpu_budget` merge workers
/// deduplicate heavy groups in parallel. Optionally feeds each completed
/// partition straight into a bounded per-worker [`BoundedTopKHeap`]
/// (`limit + offset`), immediately dropping the full partition's groups and
/// reservation, and merges the bounded per-worker heaps into the winning
/// `<= limit` rows.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or merge failure.
#[expect(
    clippy::too_many_arguments,
    reason = "internal parallel grouped merge helper passing partitioned inputs, metadata, optional Top-K spec, arena, pool, ingest pool, cpu budget, and cancel token"
)]
async fn run_parallel_grouped_merge<K: MergeGroupKey>(
    part_riders: [Vec<RiderChunk<K>>; NUM_PARTITIONS],
    part_distincts: [Vec<Option<DistinctPartitionChunks<K>>>; NUM_PARTITIONS],
    rider_kinds: Arc<Vec<RiderKind>>,
    num_distincts: usize,
    mode: AggregateOutputMode,
    effective_top_k: Option<DistinctTopKSpec>,
    arena: Arc<ByteArena>,
    memory_pool: Arc<dyn MemoryPool>,
    ingest_pool: Arc<IngestReservationPool>,
    cpu_budget: usize,
    cancel: Option<&CancellationToken>,
    #[cfg(test)] heavy_threshold: usize,
    #[cfg(test)] skew_diag: Option<Arc<SkewMergeDiagnostics>>,
) -> DataFusionResult<(Vec<MergedGroup<K>>, Vec<TrackedReservation>)> {
    #[cfg(not(test))]
    let heavy_threshold = HEAVY_PART_THRESHOLD;

    let mut sized_parts: Vec<(usize, usize, GroupedPartitionWork<K>)> = part_riders
        .into_iter()
        .zip(part_distincts)
        .filter_map(|(rcs, dcs)| {
            let distinct_vec: Vec<(usize, DistinctPartitionChunks<K>)> = dcs
                .into_iter()
                .enumerate()
                .filter_map(|(d_idx, opt)| opt.map(|c| (d_idx, c)))
                .collect();
            if rcs.is_empty() && distinct_vec.is_empty() {
                None
            } else {
                let part_pairs: usize = distinct_vec.iter().map(|(_, c)| c.total_pairs()).sum();
                let rider_rows: usize = rcs.iter().map(RiderChunk::len).sum();
                Some((part_pairs, rider_rows, (rcs, distinct_vec)))
            }
        })
        .collect();

    // LPT scheduling: heaviest partitions first so long-tail work starts at t=0.
    sized_parts.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let total_pairs: usize = sized_parts.iter().map(|(p, _, _)| *p).sum();
    let mut heavy_riders: Vec<Vec<RiderChunk<K>>> = Vec::new();
    let mut scatter_groups: Vec<(usize, usize)> = Vec::new();
    let mut scatter_items: Vec<(usize, DistinctPartitionChunks<K>)> = Vec::new();
    let mut normal_parts: Vec<GroupedPartitionWork<K>> = Vec::new();

    for (part_pairs, _, (rcs, dcs)) in sized_parts {
        if is_heavy_grouped_partition(part_pairs, total_pairs, cpu_budget, heavy_threshold) {
            let heavy_idx = heavy_riders.len();
            heavy_riders.push(rcs);
            for (d_idx, chunks) in dcs {
                if chunks.total_pairs() > 0 {
                    let group_id = scatter_groups.len();
                    scatter_groups.push((heavy_idx, d_idx));
                    for shard in chunks.split_into_shards(cpu_budget) {
                        scatter_items.push((group_id, shard));
                    }
                }
            }
        } else {
            normal_parts.push((rcs, dcs));
        }
    }

    // Declared before `work_items` so shard Vec containers always drop before
    // `assembly_res` releases their reservation on normal exit or early error.
    let mut assembly_res =
        TrackedReservation::new("FusedDistinct::heavy_scatter_assembly", &memory_pool);
    let mut work_items: Vec<GroupedMergeWorkItem<K>> = Vec::new();
    let mut heavy_states_vec: Vec<HeavyPartitionState<K>> = Vec::with_capacity(heavy_riders.len());

    if !scatter_items.is_empty() {
        #[cfg(test)]
        if let Some(ref diag) = skew_diag {
            diag.heavy_partitions
                .fetch_add(heavy_riders.len(), Ordering::Relaxed);
        }

        let scatter_workers = cpu_budget.min(scatter_items.len());
        let pool_sc = Arc::clone(&memory_pool);
        let ingest_sc = Arc::clone(&ingest_pool);
        #[cfg(test)]
        let scatter_diag_c = skew_diag.clone();
        let scattered_batches: Vec<Vec<(usize, ScatteredShard64<K>, SbReservation)>> =
            run_bounded_merge_workers(
                scatter_items,
                scatter_workers,
                cancel,
                "heavy distinct scatter",
                move |slots, next_idx, cancel_c| {
                    let mut local_shards = Vec::new();
                    #[cfg(test)]
                    let mut worker_scattered = false;
                    loop {
                        if cancel_c.is_cancelled() {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= slots.len() {
                            break;
                        }
                        let item_opt = {
                            let mut guard = slots[idx].lock().map_err(|_| {
                                DataFusionError::Execution(
                                    "heavy distinct scatter slot lock poisoned".to_owned(),
                                )
                            })?;
                            guard.take()
                        };
                        let Some((group_id, shard)) = item_opt else {
                            continue;
                        };
                        #[cfg(test)]
                        if let Some(ref diag) = scatter_diag_c {
                            diag.scatter_shards_processed
                                .fetch_add(1, Ordering::Relaxed);
                            if !worker_scattered {
                                worker_scattered = true;
                                diag.workers_that_scattered.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        let mut sb_tracked =
                            TrackedReservation::new("FusedDistinct::heavy_scatter", &pool_sc);
                        let (buckets_64, sb_bytes) = shard.scatter_into_64_sub_buckets(
                            &mut sb_tracked,
                            Some(&ingest_sc),
                            Some(&cancel_c),
                        )?;
                        let sb_res: SbReservation = Arc::new(Mutex::new((sb_tracked, sb_bytes)));
                        local_shards.push((group_id, buckets_64, sb_res));
                    }
                    Ok(local_shards)
                },
            )
            .await?;

        // Zero-copy assembly of scattered shards into 64 multi-shard sub-buckets
        // per `(heavy_idx, distinct_idx)` group, pre-admitting the assembly
        // slot matrix and per-sub-bucket shard `Vec` capacities against
        // `assembly_res` and retaining the shard-`Vec` charge through dedup.
        let assembled_matrix_bytes = scatter_groups
            .len()
            .saturating_mul(size_of::<Vec<Option<DistinctSubBucket<K>>>>())
            .saturating_add(
                scatter_groups
                    .len()
                    .saturating_mul(DISTINCT_SUB_BUCKETS)
                    .saturating_mul(size_of::<Option<DistinctSubBucket<K>>>()),
            );
        assembly_res.try_grow_to(assembled_matrix_bytes)?;
        let mut assembled: Vec<Vec<Option<DistinctSubBucket<K>>>> = (0..scatter_groups.len())
            .map(|_| (0..DISTINCT_SUB_BUCKETS).map(|_| None).collect())
            .collect();
        let mut shard_vec_bytes = 0usize;

        for (group_id, shard_64, sb_res) in scattered_batches.into_iter().flatten() {
            let group_slots = &mut assembled[group_id];
            match shard_64 {
                ScatteredShard64::I32(buckets) => {
                    for (sb_idx, pairs) in buckets.into_iter().enumerate() {
                        if pairs.is_empty() {
                            continue;
                        }
                        let shard = ScatteredSubBucketShard {
                            pairs,
                            sb_res: Arc::clone(&sb_res),
                        };
                        match &mut group_slots[sb_idx] {
                            Some(DistinctSubBucket::I32(shards)) => {
                                admit_and_push_shard(
                                    shards,
                                    shard,
                                    assembled_matrix_bytes,
                                    &mut shard_vec_bytes,
                                    &mut assembly_res,
                                )?;
                            }
                            slot @ None => {
                                let mut shards = Vec::new();
                                admit_and_push_shard(
                                    &mut shards,
                                    shard,
                                    assembled_matrix_bytes,
                                    &mut shard_vec_bytes,
                                    &mut assembly_res,
                                )?;
                                *slot = Some(DistinctSubBucket::I32(shards));
                            }
                            Some(_) => {
                                return Err(DataFusionError::Internal(
                                    "mismatched DistinctSubBucket variant during heavy scatter assembly"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                }
                ScatteredShard64::I64(buckets) => {
                    for (sb_idx, pairs) in buckets.into_iter().enumerate() {
                        if pairs.is_empty() {
                            continue;
                        }
                        let shard = ScatteredSubBucketShard {
                            pairs,
                            sb_res: Arc::clone(&sb_res),
                        };
                        match &mut group_slots[sb_idx] {
                            Some(DistinctSubBucket::I64(shards)) => {
                                admit_and_push_shard(
                                    shards,
                                    shard,
                                    assembled_matrix_bytes,
                                    &mut shard_vec_bytes,
                                    &mut assembly_res,
                                )?;
                            }
                            slot @ None => {
                                let mut shards = Vec::new();
                                admit_and_push_shard(
                                    &mut shards,
                                    shard,
                                    assembled_matrix_bytes,
                                    &mut shard_vec_bytes,
                                    &mut assembly_res,
                                )?;
                                *slot = Some(DistinctSubBucket::I64(shards));
                            }
                            Some(_) => {
                                return Err(DataFusionError::Internal(
                                    "mismatched DistinctSubBucket variant during heavy scatter assembly"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                }
                ScatteredShard64::U64(buckets) => {
                    for (sb_idx, pairs) in buckets.into_iter().enumerate() {
                        if pairs.is_empty() {
                            continue;
                        }
                        let shard = ScatteredSubBucketShard {
                            pairs,
                            sb_res: Arc::clone(&sb_res),
                        };
                        match &mut group_slots[sb_idx] {
                            Some(DistinctSubBucket::U64(shards)) => {
                                admit_and_push_shard(
                                    shards,
                                    shard,
                                    assembled_matrix_bytes,
                                    &mut shard_vec_bytes,
                                    &mut assembly_res,
                                )?;
                            }
                            slot @ None => {
                                let mut shards = Vec::new();
                                admit_and_push_shard(
                                    &mut shards,
                                    shard,
                                    assembled_matrix_bytes,
                                    &mut shard_vec_bytes,
                                    &mut assembly_res,
                                )?;
                                *slot = Some(DistinctSubBucket::U64(shards));
                            }
                            Some(_) => {
                                return Err(DataFusionError::Internal(
                                    "mismatched DistinctSubBucket variant during heavy scatter assembly"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                }
                ScatteredShard64::Bytes(buckets) => {
                    for (sb_idx, pairs) in buckets.into_iter().enumerate() {
                        if pairs.is_empty() {
                            continue;
                        }
                        let shard = ScatteredSubBucketShard {
                            pairs,
                            sb_res: Arc::clone(&sb_res),
                        };
                        match &mut group_slots[sb_idx] {
                            Some(DistinctSubBucket::Bytes(shards)) => {
                                admit_and_push_shard(
                                    shards,
                                    shard,
                                    assembled_matrix_bytes,
                                    &mut shard_vec_bytes,
                                    &mut assembly_res,
                                )?;
                            }
                            slot @ None => {
                                let mut shards = Vec::new();
                                admit_and_push_shard(
                                    &mut shards,
                                    shard,
                                    assembled_matrix_bytes,
                                    &mut shard_vec_bytes,
                                    &mut assembly_res,
                                )?;
                                *slot = Some(DistinctSubBucket::Bytes(shards));
                            }
                            Some(_) => {
                                return Err(DataFusionError::Internal(
                                    "mismatched DistinctSubBucket variant during heavy scatter assembly"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                }
            }
        }

        let mut heavy_sub_buckets: Vec<HeavySubBucketWork<K>> = Vec::new();
        for ((heavy_idx, distinct_idx), group_slots) in scatter_groups.into_iter().zip(assembled) {
            for bucket in group_slots.into_iter().flatten() {
                heavy_sub_buckets.push(HeavySubBucketWork {
                    heavy_idx,
                    distinct_idx,
                    bucket,
                });
            }
        }
        // `assembled` matrix has been drained and dropped; retain only the
        // live per-sub-bucket shard `Vec` capacity reservation through dedup.
        assembly_res.sync_exact(shard_vec_bytes)?;
        // LPT within heavy sub-buckets so even hash-colliding sub-buckets start first.
        heavy_sub_buckets.sort_unstable_by_key(|a| std::cmp::Reverse(a.bucket.len()));

        let mut per_heavy_counts = vec![0usize; heavy_riders.len()];
        for item in &heavy_sub_buckets {
            per_heavy_counts[item.heavy_idx] += 1;
        }
        for (rcs, sb_count) in heavy_riders.into_iter().zip(per_heavy_counts) {
            heavy_states_vec.push(HeavyPartitionState {
                riders: Mutex::new(Some(rcs)),
                remaining_sub_buckets: AtomicUsize::new(sb_count),
                sub_results: Mutex::new(Vec::with_capacity(sb_count)),
            });
        }
        work_items.reserve(heavy_sub_buckets.len().saturating_add(normal_parts.len()));
        for sb in heavy_sub_buckets {
            work_items.push(GroupedMergeWorkItem::HeavySubBucket(sb));
        }
    }

    for np in normal_parts {
        work_items.push(GroupedMergeWorkItem::NormalPartition(np));
    }

    let heavy_states = Arc::new(heavy_states_vec);
    // Share ownership of `assembly_res` with the worker closure so that even if
    // the outer future is dropped while `spawn_blocking` workers are winding
    // down, the shard-`Vec` reservation stays live until the last worker drops
    // its `slots` and shard vectors.
    let assembly_res = Arc::new(assembly_res);

    // Enforce one query-wide CPU worker budget:
    // num_merge_workers * inner_dedup_threads <= cpu_budget.
    let num_merge_workers = cpu_budget.min(work_items.len().max(1));
    let inner_dedup_threads = (cpu_budget / num_merge_workers).max(1);

    let arena_c = Arc::clone(&arena);
    let pool_c = Arc::clone(&memory_pool);
    let ingest_c = Arc::clone(&ingest_pool);
    let rider_kinds_c = Arc::clone(&rider_kinds);
    let heavy_states_c = Arc::clone(&heavy_states);
    let assembly_res_c = Arc::clone(&assembly_res);
    #[cfg(test)]
    let skew_diag_c = skew_diag.clone();
    let worker_outputs: Vec<GroupedMergeWorkerOut<K>> = run_bounded_merge_workers(
        work_items,
        num_merge_workers,
        cancel,
        "grouped distinct merge",
        move |slots, next_idx, cancel_c| {
            // Keep `assembly_res_c` captured by the closure (dropped after
            // `slots` and all local shard vectors are dropped).
            let _ = &assembly_res_c;
            let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
            let ctx = PartitionMergeContext {
                rider_kinds: &rider_kinds_c,
                num_distincts,
                mode,
                arena: &arena_c,
                hasher: &hasher,
                memory_pool: &pool_c,
                ingest_res: Some(&ingest_c),
                max_dedup_threads: inner_dedup_threads,
                cancel: Some(&cancel_c),
                top_k: effective_top_k,
            };
            let mut topk_res = effective_top_k
                .map(|_| TrackedReservation::new("FusedDistinct::worker_top_k", &pool_c));
            if let (Some(tk), Some(res)) = (effective_top_k, &mut topk_res) {
                res.try_grow_to(BoundedTopKHeap::<K>::initial_container_bytes(tk))?;
            }
            let mut topk_heap = effective_top_k.map(|tk| BoundedTopKHeap::new(tk, &arena_c));
            let mut local_groups = Vec::new();
            let mut local_res = Vec::new();
            let mut local_spine_res =
                TrackedReservation::new("FusedDistinct::worker_groups_spine", &pool_c);
            #[cfg(test)]
            let mut worker_touched_heavy = false;
            loop {
                if cancel_c.is_cancelled() {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= slots.len() {
                    break;
                }
                let item_opt = {
                    let mut guard = slots[idx].lock().map_err(|_| {
                        DataFusionError::Execution(
                            "grouped distinct merge slot lock poisoned".to_owned(),
                        )
                    })?;
                    guard.take()
                };
                let Some(item) = item_opt else {
                    continue;
                };
                let completed: Option<(Vec<MergedGroup<K>>, Vec<TrackedReservation>)> = match item {
                    GroupedMergeWorkItem::NormalPartition((rc, dc)) => {
                        let merged = merge_partition(rc, dc, &ctx)?;
                        Some(merged.into_parts())
                    }
                    GroupedMergeWorkItem::HeavySubBucket(work) => {
                        #[cfg(test)]
                        if let Some(ref diag) = skew_diag_c {
                            diag.heavy_sub_buckets_processed
                                .fetch_add(1, Ordering::Relaxed);
                            if !worker_touched_heavy {
                                worker_touched_heavy = true;
                                diag.workers_that_processed_heavy
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        let (payload, w_tracked) = work
                            .bucket
                            .dedup_into_payload(mode, &arena_c, &hasher, &pool_c, &cancel_c)?;
                        let state = &heavy_states_c[work.heavy_idx];
                        {
                            let mut guard = state.sub_results.lock().map_err(|_| {
                                DataFusionError::Execution(
                                    "heavy partition sub-results lock poisoned".to_owned(),
                                )
                            })?;
                            guard.push(HeavySubBucketResult {
                                distinct_idx: work.distinct_idx,
                                payload,
                                reservation: w_tracked,
                            });
                        }
                        if state.remaining_sub_buckets.fetch_sub(1, Ordering::AcqRel) == 1 {
                            let riders = {
                                let mut guard = state.riders.lock().map_err(|_| {
                                    DataFusionError::Execution(
                                        "heavy partition riders lock poisoned".to_owned(),
                                    )
                                })?;
                                guard.take().unwrap_or_default()
                            };
                            let sub_results = {
                                let mut guard = state.sub_results.lock().map_err(|_| {
                                    DataFusionError::Execution(
                                        "heavy partition sub-results lock poisoned".to_owned(),
                                    )
                                })?;
                                std::mem::take(&mut *guard)
                            };
                            Some(fold_heavy_partition(riders, sub_results, &ctx)?)
                        } else {
                            None
                        }
                    }
                };
                if let Some((p_groups, reservations)) = completed {
                    if let (Some(heap), Some(res)) = (&mut topk_heap, &mut topk_res) {
                        heap.try_offer_all(p_groups, res, 0, Some(&cancel_c))?;
                        // Sync bounded Top-K reservation BEFORE dropping full partition reservation.
                        res.sync_exact(heap.allocated_bytes())?;
                        drop(reservations);
                    } else {
                        extend_admitted_merged_groups(
                            &mut local_groups,
                            &mut local_res,
                            &mut local_spine_res,
                            p_groups,
                            reservations,
                        )?;
                    }
                }
            }
            if let (Some(heap), Some(mut res)) = (topk_heap, topk_res) {
                let kept = heap.try_into_sorted_groups(Some(&cancel_c))?;
                res.sync_exact(merged_groups_bytes(&kept))?;
                return Ok((kept, vec![res]));
            }
            if local_spine_res.reserved_bytes() > 0 {
                local_res.push(local_spine_res);
            }
            Ok((local_groups, local_res))
        },
    )
    .await?;
    // All heavy sub-bucket shard vectors have been consumed and dropped.
    drop(assembly_res);

    if let Some(tk) = effective_top_k {
        let mut final_res = TrackedReservation::new("FusedDistinct::final_top_k", &memory_pool);
        final_res.try_grow_to(BoundedTopKHeap::<K>::initial_container_bytes(tk))?;
        let mut final_heap = BoundedTopKHeap::new(tk, &arena);
        let mut worker_reservations: Vec<TrackedReservation> = Vec::new();
        for (lg, lr) in worker_outputs {
            final_heap.try_offer_all(lg, &mut final_res, 0, cancel)?;
            worker_reservations.extend(lr);
        }
        let winning = final_heap.try_into_final_groups(cancel)?;
        final_res.sync_exact(merged_groups_bytes(&winning))?;
        drop(worker_reservations);
        return Ok((winning, vec![final_res]));
    }

    if worker_outputs.len() == 1 {
        let Some((lg, lr)) = worker_outputs.into_iter().next() else {
            return Ok((Vec::new(), Vec::new()));
        };
        return Ok((lg, lr));
    }

    let total_groups: usize = worker_outputs.iter().map(|(lg, _)| lg.len()).sum();
    let mut combined_spine_res =
        TrackedReservation::new("FusedDistinct::combined_groups_spine", &memory_pool);
    combined_spine_res.try_grow_to(total_groups.saturating_mul(size_of::<MergedGroup<K>>()))?;
    let mut all_groups = Vec::with_capacity(total_groups);
    let mut group_reservations: Vec<TrackedReservation> = Vec::new();
    for (lg, mut lr) in worker_outputs {
        let dropped_spine = lg.capacity().saturating_mul(size_of::<MergedGroup<K>>());
        all_groups.extend(lg);
        release_bytes_from_reservations(&mut lr, dropped_spine)?;
        group_reservations.extend(lr.into_iter().filter(|r| r.reserved_bytes() > 0));
    }
    combined_spine_res.sync_exact(
        all_groups
            .capacity()
            .saturating_mul(size_of::<MergedGroup<K>>()),
    )?;
    if combined_spine_res.reserved_bytes() > 0 {
        group_reservations.push(combined_spine_res);
    }
    Ok((all_groups, group_reservations))
}

/// Merges `W` worker-local [`FusedDistinctAggregator`] states in parallel
/// across bounded `tokio::task::JoinSet` workers (`W_merge <= target_partitions`)
/// and emits the final or partial [`RecordBatch`] paired with its live output
/// [`FusedReservation`].
///
/// - Combines worker [`ByteArena`]s in `O(W)` with zero byte copies.
/// - Retains arena reservation ownership continuously through batch emission
///   with zero release/reacquire gap, and returns the output batch
///   [`FusedReservation`] so the caller's stream retains it until emitted or
///   dropped.
/// - When `top_k` is `Some` (in `Single`/`Final` mode only), feeds each
///   completed hash partition's folded groups straight into a bounded
///   per-partition Top-K heap (`limit + offset`), drops the full partition
///   immediately, merges the bounded heaps, and emits only the winning
///   `<= limit` rows.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, task join failure, UTF-8
/// validation error, or Arrow batch construction error.
pub(crate) async fn merge_workers_parallel(
    spec: FusedDistinctSpec,
    workers: Vec<FusedDistinctAggregator>,
    mode: AggregateOutputMode,
    memory_pool: Arc<dyn MemoryPool>,
    target_partitions: usize,
    cancel: Option<&CancellationToken>,
    top_k: Option<DistinctTopKSpec>,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    merge_workers_parallel_impl(
        spec,
        workers,
        mode,
        memory_pool,
        target_partitions,
        cancel,
        top_k,
        #[cfg(test)]
        HEAVY_PART_THRESHOLD,
        #[cfg(test)]
        None,
    )
    .await
}

/// Test-only entry point for [`merge_workers_parallel`] allowing deterministic
/// inspection of skew-aware heavy-partition work-stealing activation and
/// configurable heavy-partition threshold.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, task join failure, UTF-8
/// validation error, or Arrow batch construction error.
#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "test-only wrapper forwarding merge_workers_parallel arguments plus skew threshold and diagnostics"
)]
pub(crate) async fn merge_workers_parallel_with_skew_diag(
    spec: FusedDistinctSpec,
    workers: Vec<FusedDistinctAggregator>,
    mode: AggregateOutputMode,
    memory_pool: Arc<dyn MemoryPool>,
    target_partitions: usize,
    cancel: Option<&CancellationToken>,
    top_k: Option<DistinctTopKSpec>,
    heavy_threshold: usize,
    skew_diag: Option<Arc<SkewMergeDiagnostics>>,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    merge_workers_parallel_impl(
        spec,
        workers,
        mode,
        memory_pool,
        target_partitions,
        cancel,
        top_k,
        heavy_threshold,
        skew_diag,
    )
    .await
}

/// Shared implementation of [`merge_workers_parallel`] supporting test-only
/// skew threshold and diagnostics injection.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, task join failure, UTF-8
/// validation error, or Arrow batch construction error.
#[cfg_attr(
    test,
    expect(
        clippy::too_many_arguments,
        reason = "internal parallel merge implementation passing spec, workers, mode, pool, parallelism, cancel, Top-K, and test-only skew hooks"
    )
)]
async fn merge_workers_parallel_impl(
    spec: FusedDistinctSpec,
    mut workers: Vec<FusedDistinctAggregator>,
    mode: AggregateOutputMode,
    memory_pool: Arc<dyn MemoryPool>,
    target_partitions: usize,
    cancel: Option<&CancellationToken>,
    top_k: Option<DistinctTopKSpec>,
    #[cfg(test)] heavy_threshold: usize,
    #[cfg(test)] skew_diag: Option<Arc<SkewMergeDiagnostics>>,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let num_distincts = spec.distincts.len();
    let effective_top_k = if mode.is_partial() { None } else { top_k };
    let rider_kinds: Arc<Vec<RiderKind>> =
        Arc::new(spec.riders.iter().map(|r| r.kind.clone()).collect());
    let cpu_budget = target_partitions.max(1);

    let mut total_consumed_rows = 0usize;
    let mut worker_arenas = Vec::with_capacity(workers.len());
    let mut worker_dicts = Vec::with_capacity(workers.len());
    let mut worker_reservations = Vec::with_capacity(workers.len());
    let mut worker_sets = Vec::with_capacity(workers.len());

    // If some workers stayed in zero-copy `GroupedDict` while others upgraded
    // to `Grouped` (e.g., mixed dictionary and non-dictionary spans), upgrade
    // the remaining `GroupedDict` workers BEFORE combining arenas.
    let any_arena_grouped = workers
        .iter()
        .any(|w| matches!(w.stream_set, DistinctStreamSet::Grouped { .. }));
    if any_arena_grouped {
        for w in &mut workers {
            w.ensure_arena_grouped()?;
        }
    }
    let all_dict_grouped = !workers.is_empty()
        && workers
            .iter()
            .all(|w| matches!(w.stream_set, DistinctStreamSet::GroupedDict { .. }));

    for w in &mut workers {
        w.release_ingest_scratch()?;
    }
    for w in workers {
        total_consumed_rows = total_consumed_rows.saturating_add(w.consumed_rows);
        worker_arenas.push(w.arena);
        worker_dicts.push(w.dict_registry);
        worker_reservations.push(w.ingest_reservation);
        worker_sets.push(w.stream_set);
    }

    let ingest_pool = Arc::new(IngestReservationPool::new(worker_reservations));
    let arena = Arc::new(ByteArena::combine(worker_arenas));
    let dicts = match DictRegistry::try_combine(worker_dicts, &memory_pool, &ingest_pool) {
        Ok(combined) => Arc::new(combined),
        Err(err) => {
            drop(worker_sets);
            drop(arena);
            drop(ingest_pool);
            return Err(err);
        }
    };
    let retained_backing_bytes = arena
        .allocated_bytes()
        .saturating_add(dicts.allocated_bytes());

    if total_consumed_rows == 0 || effective_top_k.is_some_and(|tk| tk.limit == 0) {
        drop(worker_sets);
        ingest_pool.shrink_to(retained_backing_bytes);
        let (batch, output_res) =
            emit_merged_batch(&spec, mode, &arena, &[], &memory_pool, cancel)?;
        drop(dicts);
        drop(ingest_pool);
        return Ok((batch, output_res));
    }

    if spec.group_col.is_none() {
        if effective_top_k.is_some_and(|tk| tk.offset >= 1) {
            drop(worker_sets);
            ingest_pool.shrink_to(retained_backing_bytes);
            let (batch, output_res) =
                emit_merged_batch(&spec, mode, &arena, &[], &memory_pool, cancel)?;
            drop(dicts);
            drop(ingest_pool);
            return Ok((batch, output_res));
        }
        let mut global_riders: Vec<RiderState> =
            rider_kinds.iter().map(RiderState::for_kind).collect();
        let mut combined_parts: Vec<Vec<Option<DistinctPartitionChunks<()>>>> = (0..NUM_PARTITIONS)
            .map(|_| (0..num_distincts).map(|_| None).collect())
            .collect();
        let mut combined_dict_parts: Vec<Vec<Vec<Vec<GlobalDictEntry>>>> = (0..NUM_PARTITIONS)
            .map(|_| (0..num_distincts).map(|_| Vec::new()).collect())
            .collect();
        let mut owner_runs_res =
            TrackedReservation::new("FusedDistinct::combined_owner_runs", &memory_pool);
        // Pre-admit both outer vectors BEFORE allocating them.
        let initial_outer_bytes = num_distincts
            .saturating_mul(size_of::<Vec<OwnerRunRef>>())
            .saturating_add(num_distincts.saturating_mul(size_of::<HashSet<OwnerRunKey>>()));
        owner_runs_res.try_grow_to(initial_outer_bytes)?;
        let mut combined_owner_runs: Vec<Vec<OwnerRunRef>> =
            (0..num_distincts).map(|_| Vec::new()).collect();
        let mut combined_owner_run_keys: Vec<HashSet<OwnerRunKey>> =
            (0..num_distincts).map(|_| HashSet::new()).collect();
        let mut combined_runs_bytes = combined_owner_runs
            .capacity()
            .saturating_mul(size_of::<Vec<OwnerRunRef>>())
            .saturating_add(
                combined_owner_run_keys
                    .capacity()
                    .saturating_mul(size_of::<HashSet<OwnerRunKey>>()),
            );
        owner_runs_res.try_grow_to(combined_runs_bytes)?;

        for set in worker_sets {
            let DistinctStreamSet::Global {
                riders,
                streams,
                dict_streams,
            } = set
            else {
                return Err(DataFusionError::Internal(
                    "expected Global stream set in global distinct merge".to_owned(),
                ));
            };
            for (dst, src) in global_riders.iter_mut().zip(riders.iter()) {
                dst.merge_from(src);
            }
            for (d_idx, stream) in streams.into_iter().enumerate() {
                for (p, chunks) in stream.finish().into_iter().enumerate() {
                    if chunks.total_pairs() == 0 {
                        continue;
                    }
                    match &mut combined_parts[p][d_idx] {
                        Some(existing) => existing.extend_from(chunks)?,
                        slot @ None => *slot = Some(chunks),
                    }
                }
            }
            for (d_idx, dict_stream) in dict_streams.into_iter().enumerate() {
                let freed_run_tracking = dict_stream.owner_run_tracking_bytes();
                let (parts, runs) = dict_stream.finish();
                for (p, blocks) in parts.into_iter().enumerate() {
                    if !blocks.is_empty() {
                        combined_dict_parts[p][d_idx].extend(blocks);
                    }
                }
                let dst_runs = &mut combined_owner_runs[d_idx];
                let dst_keys = &mut combined_owner_run_keys[d_idx];
                for (dict_id, run) in runs {
                    let key = run.key();
                    if dst_keys.contains(&key) {
                        continue;
                    }
                    let vec_growth = vec_growth_bytes_for(dst_runs, 1);
                    let set_before = hashset_owner_run_key_bytes(dst_keys.capacity());
                    // Pre-admit full 2x replacement peak during hashbrown rehash.
                    let set_peak = if dst_keys.len() == dst_keys.capacity() {
                        let next_cap = dst_keys.capacity().saturating_mul(2).max(8);
                        hashset_owner_run_key_bytes(next_cap)
                    } else {
                        0
                    };
                    let growth = vec_growth.saturating_add(set_peak);
                    if growth > 0 {
                        owner_runs_res.try_grow_to(combined_runs_bytes.saturating_add(growth))?;
                    }
                    let vec_cap_before = dst_runs.capacity();
                    dst_keys.insert(key);
                    dst_runs.push((dict_id, run));
                    let vec_delta = dst_runs
                        .capacity()
                        .saturating_sub(vec_cap_before)
                        .saturating_mul(size_of::<OwnerRunRef>());
                    let set_after = hashset_owner_run_key_bytes(dst_keys.capacity());
                    let set_delta = set_after.saturating_sub(set_before);
                    combined_runs_bytes = combined_runs_bytes
                        .saturating_add(vec_delta)
                        .saturating_add(set_delta);
                }
                if freed_run_tracking > 0 {
                    ingest_pool.release(freed_run_tracking);
                }
            }
        }

        // Pre-admit exact `Arc<Vec<OwnerRunRef>>` backing (`size_of::<Vec<_>>() + 2 * usize`)
        // plus outer `Vec<Arc<...>>` capacity before dropping temporary key sets.
        let arc_overhead = num_distincts
            .saturating_mul(size_of::<Arc<Vec<OwnerRunRef>>>() + ARC_OWNER_RUN_VEC_INNER_BYTES);
        owner_runs_res.try_grow_to(combined_runs_bytes.saturating_add(arc_overhead))?;
        drop(combined_owner_run_keys);
        let shared_owner_runs: Vec<Arc<Vec<OwnerRunRef>>> =
            combined_owner_runs.into_iter().map(Arc::new).collect();
        let retained_runs_bytes: usize = shared_owner_runs
            .iter()
            .map(|r| {
                r.capacity()
                    .saturating_mul(size_of::<OwnerRunRef>())
                    .saturating_add(ARC_OWNER_RUN_VEC_INNER_BYTES)
            })
            .sum::<usize>()
            .saturating_add(
                shared_owner_runs
                    .capacity()
                    .saturating_mul(size_of::<Arc<Vec<OwnerRunRef>>>()),
            );
        owner_runs_res.sync_exact(retained_runs_bytes)?;

        let mut work_items: Vec<GlobalDistinctWorkItem> = Vec::new();
        for (part_idx, (arena_row, dict_row)) in combined_parts
            .into_iter()
            .zip(combined_dict_parts)
            .enumerate()
        {
            for (d_idx, (arena_opt, dict_blocks)) in arena_row.into_iter().zip(dict_row).enumerate()
            {
                let has_dict = dict_blocks.iter().any(|b| !b.is_empty());
                let runs_arc = &shared_owner_runs[d_idx];
                let has_runs = runs_arc
                    .iter()
                    .any(|(_, r)| !r.partition(part_idx).is_empty());
                match (arena_opt, has_dict, has_runs) {
                    (None, false, false) => {}
                    (Some(chunks), false, false) => {
                        work_items.push(GlobalDistinctWorkItem::Standard(d_idx, chunks));
                    }
                    (None, true, false) => {
                        work_items.push(GlobalDistinctWorkItem::DictBytes(d_idx, dict_blocks));
                    }
                    (None, _, true) => {
                        work_items.push(GlobalDistinctWorkItem::OwnerRuns {
                            d_idx,
                            part_idx,
                            runs: Arc::clone(runs_arc),
                            dict_blocks,
                        });
                    }
                    (Some(DistinctPartitionChunks::Bytes(arena_blocks)), _, _) => {
                        work_items.push(GlobalDistinctWorkItem::MixedBytes {
                            d_idx,
                            part_idx,
                            runs: Arc::clone(runs_arc),
                            dict_blocks,
                            arena_blocks,
                        });
                    }
                    (Some(_), _, _) => {
                        return Err(DataFusionError::Internal(
                            "mixed global dict chunks paired with non-Bytes arena chunks"
                                .to_owned(),
                        ));
                    }
                }
            }
        }

        // Enforce one query-wide CPU worker budget:
        // num_merge_workers * inner_dedup_threads <= cpu_budget.
        let num_merge_workers = cpu_budget.min(work_items.len().max(1));
        let inner_dedup_threads = (cpu_budget / num_merge_workers).max(1);

        let arena_c = Arc::clone(&arena);
        let dicts_c = Arc::clone(&dicts);
        let pool_c = Arc::clone(&memory_pool);
        let ingest_c = Arc::clone(&ingest_pool);
        let worker_outputs: Vec<GlobalMergeWorkerOut> = run_bounded_merge_workers(
            work_items,
            num_merge_workers,
            cancel,
            "global distinct merge",
            move |slots, next_idx, cancel_c| {
                let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                let mut local_counts = vec![0u64; num_distincts];
                let mut local_values: Vec<Vec<DistinctScalar>> = if mode.is_partial() {
                    (0..num_distincts).map(|_| Vec::new()).collect()
                } else {
                    Vec::new()
                };
                let mut local_val_res =
                    TrackedReservation::new("FusedDistinct::global_partial_values", &pool_c);
                let mut local_val_bytes = 0usize;
                loop {
                    if cancel_c.is_cancelled() {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= slots.len() {
                        break;
                    }
                    let item_opt = {
                        let mut guard = slots[idx].lock().map_err(|_| {
                            DataFusionError::Execution(
                                "global distinct merge slot lock poisoned".to_owned(),
                            )
                        })?;
                        guard.take()
                    };
                    let Some(item) = item_opt else {
                        continue;
                    };
                    let dedup_ctx = DedupContext {
                        arena: &arena_c,
                        hasher: &hasher,
                        memory_pool: &pool_c,
                        ingest_res: Some(&ingest_c),
                        max_dedup_threads: inner_dedup_threads,
                        cancel: Some(&cancel_c),
                        #[cfg(test)]
                        workers_probe: None,
                    };
                    match item {
                        GlobalDistinctWorkItem::Standard(d_idx, chunks) => {
                            if mode.is_partial() {
                                chunks.dedup_values(&dedup_ctx, |(), scalar| {
                                    let extra = scalar.extra_heap_bytes();
                                    push_admitted_vec_with(
                                        &mut local_values[d_idx],
                                        extra,
                                        &mut local_val_bytes,
                                        0,
                                        &mut local_val_res,
                                        || scalar,
                                    )?;
                                    local_counts[d_idx] = local_counts[d_idx].saturating_add(1);
                                    Ok(())
                                })?;
                            } else {
                                chunks.dedup_counts(&dedup_ctx, |(), delta| {
                                    local_counts[d_idx] = local_counts[d_idx].saturating_add(delta);
                                    Ok(())
                                })?;
                            }
                        }
                        GlobalDistinctWorkItem::DictBytes(d_idx, dict_blocks) => {
                            if mode.is_partial() {
                                dedup_global_dict_values(
                                    dict_blocks,
                                    &dicts_c,
                                    &dedup_ctx,
                                    |bytes| {
                                        let extra = bytes.len();
                                        push_admitted_vec_with(
                                            &mut local_values[d_idx],
                                            extra,
                                            &mut local_val_bytes,
                                            0,
                                            &mut local_val_res,
                                            || DistinctScalar::Bytes(bytes.to_vec()),
                                        )?;
                                        local_counts[d_idx] = local_counts[d_idx].saturating_add(1);
                                        Ok(())
                                    },
                                )?;
                            } else {
                                let delta =
                                    dedup_global_dict_counts(dict_blocks, &dicts_c, &dedup_ctx)?;
                                local_counts[d_idx] = local_counts[d_idx].saturating_add(delta);
                            }
                        }
                        GlobalDistinctWorkItem::OwnerRuns {
                            d_idx,
                            part_idx,
                            runs,
                            dict_blocks,
                        } => {
                            if mode.is_partial() {
                                let mut cb = |bytes: &[u8]| -> DataFusionResult<()> {
                                    let extra = bytes.len();
                                    push_admitted_vec_with(
                                        &mut local_values[d_idx],
                                        extra,
                                        &mut local_val_bytes,
                                        0,
                                        &mut local_val_res,
                                        || DistinctScalar::Bytes(bytes.to_vec()),
                                    )?;
                                    local_counts[d_idx] = local_counts[d_idx].saturating_add(1);
                                    Ok(())
                                };
                                let _ = dedup_global_dict_with_owner_runs(
                                    part_idx,
                                    &runs,
                                    dict_blocks,
                                    &dicts_c,
                                    &dedup_ctx,
                                    Some(&mut cb),
                                )?;
                            } else {
                                let delta = dedup_global_dict_with_owner_runs(
                                    part_idx,
                                    &runs,
                                    dict_blocks,
                                    &dicts_c,
                                    &dedup_ctx,
                                    None,
                                )?;
                                local_counts[d_idx] = local_counts[d_idx].saturating_add(delta);
                            }
                        }
                        GlobalDistinctWorkItem::MixedBytes {
                            d_idx,
                            part_idx,
                            runs,
                            dict_blocks,
                            arena_blocks,
                        } => {
                            if mode.is_partial() {
                                let delta = dedup_global_mixed_bytes(
                                    part_idx,
                                    &runs,
                                    dict_blocks,
                                    arena_blocks,
                                    &dicts_c,
                                    &dedup_ctx,
                                    |bytes| {
                                        let extra = bytes.len();
                                        push_admitted_vec_with(
                                            &mut local_values[d_idx],
                                            extra,
                                            &mut local_val_bytes,
                                            0,
                                            &mut local_val_res,
                                            || DistinctScalar::Bytes(bytes.to_vec()),
                                        )
                                    },
                                )?;
                                local_counts[d_idx] = local_counts[d_idx].saturating_add(delta);
                            } else {
                                let delta = dedup_global_mixed_bytes(
                                    part_idx,
                                    &runs,
                                    dict_blocks,
                                    arena_blocks,
                                    &dicts_c,
                                    &dedup_ctx,
                                    |_| Ok(()),
                                )?;
                                local_counts[d_idx] = local_counts[d_idx].saturating_add(delta);
                            }
                        }
                    }
                }
                local_val_res.sync_exact(local_val_bytes)?;
                Ok((local_counts, local_values, local_val_res))
            },
        )
        .await?;

        let mut global_counts = vec![0u64; num_distincts];
        let mut global_res = TrackedReservation::new("FusedDistinct::global_group", &memory_pool);
        let mut global_values: Vec<Vec<DistinctScalar>> = if mode.is_partial() {
            let mut per_distinct_lens = vec![0usize; num_distincts];
            for (_, lv, _) in &worker_outputs {
                for (d_idx, vals) in lv.iter().enumerate() {
                    per_distinct_lens[d_idx] = per_distinct_lens[d_idx].saturating_add(vals.len());
                }
            }
            let combined_outer_bytes: usize = per_distinct_lens
                .iter()
                .map(|&n| n.saturating_mul(size_of::<DistinctScalar>()))
                .sum();
            global_res.try_grow_to(combined_outer_bytes)?;
            per_distinct_lens
                .into_iter()
                .map(Vec::with_capacity)
                .collect()
        } else {
            Vec::new()
        };
        let mut global_val_reservations = Vec::with_capacity(worker_outputs.len());
        for (lc, lv, mut w_res) in worker_outputs {
            for (d_idx, cnt) in lc.into_iter().enumerate() {
                global_counts[d_idx] = global_counts[d_idx].saturating_add(cnt);
            }
            if mode.is_partial() {
                let mut dropped_outer_bytes = 0usize;
                for (d_idx, vals) in lv.into_iter().enumerate() {
                    dropped_outer_bytes = dropped_outer_bytes.saturating_add(
                        vals.capacity().saturating_mul(size_of::<DistinctScalar>()),
                    );
                    global_values[d_idx].extend(vals);
                }
                w_res.sync_exact(w_res.reserved_bytes().saturating_sub(dropped_outer_bytes))?;
            }
            if w_res.reserved_bytes() > 0 {
                global_val_reservations.push(w_res);
            }
        }

        let groups = vec![MergedGroup {
            key: FusedGroupKey::Empty,
            distinct_counts: global_counts,
            distinct_values: global_values,
            riders: global_riders,
        }];
        let retained_val_bytes: usize = global_val_reservations
            .iter()
            .map(TrackedReservation::reserved_bytes)
            .sum();
        let remaining_group_bytes = merged_groups_bytes(&groups).saturating_sub(retained_val_bytes);
        global_res.sync_exact(remaining_group_bytes)?;
        // Retain arena + dictionary + partial-value reservations continuously through batch emission.
        ingest_pool.shrink_to(retained_backing_bytes);
        let (batch, output_res) =
            emit_merged_batch(&spec, mode, &arena, &groups, &memory_pool, cancel)?;
        drop(global_res);
        drop(global_val_reservations);
        drop(dicts);
        drop(ingest_pool);
        return Ok((batch, output_res));
    }

    let is_int64_grouped = spec
        .group_col
        .as_ref()
        .is_some_and(|(_, dt)| is_int64_group_type(dt));

    if all_dict_grouped {
        let mut part_riders: [Vec<DictRiderChunk>; NUM_PARTITIONS] =
            std::array::from_fn(|_| Vec::new());
        let mut part_distincts: [Vec<Option<DictDistinctPartitionChunks>>; NUM_PARTITIONS] =
            std::array::from_fn(|_| (0..num_distincts).map(|_| None).collect());

        for set in worker_sets {
            let DistinctStreamSet::GroupedDict { groups, streams } = set else {
                return Err(DataFusionError::Internal(
                    "expected GroupedDict stream set in dictionary-grouped distinct merge"
                        .to_owned(),
                ));
            };
            for (p, rc) in groups
                .into_partitioned_rider_chunks(&memory_pool, &ingest_pool)?
                .into_iter()
                .enumerate()
            {
                if !rc.is_empty() {
                    part_riders[p].push(rc);
                }
            }
            for (d_idx, stream) in streams.into_iter().enumerate() {
                for (p, chunks) in stream.finish().into_iter().enumerate() {
                    if chunks.total_pairs() == 0 {
                        continue;
                    }
                    match &mut part_distincts[p][d_idx] {
                        Some(existing) => existing.extend_from(chunks)?,
                        slot @ None => *slot = Some(chunks),
                    }
                }
            }
        }

        let (all_groups, group_reservations) = run_parallel_dict_grouped_merge(
            part_riders,
            part_distincts,
            rider_kinds,
            num_distincts,
            mode,
            effective_top_k,
            Arc::clone(&arena),
            Arc::clone(&dicts),
            Arc::clone(&memory_pool),
            Arc::clone(&ingest_pool),
            cpu_budget,
            cancel,
            #[cfg(test)]
            heavy_threshold,
            #[cfg(test)]
            skew_diag,
        )
        .await?;

        // Retain dictionary & arena reservations continuously through emission.
        ingest_pool.shrink_to(retained_backing_bytes);
        let (batch, output_res) =
            emit_dict_merged_batch(&spec, mode, &dicts, &all_groups, &memory_pool, cancel)?;
        drop(group_reservations);
        drop(dicts);
        drop(ingest_pool);
        return Ok((batch, output_res));
    }

    let (all_groups, group_reservations) = if is_int64_grouped {
        let mut part_riders: [Vec<RiderChunk<Int64GroupKey>>; NUM_PARTITIONS] =
            std::array::from_fn(|_| Vec::new());
        let mut part_distincts: [Vec<Option<DistinctPartitionChunks<Int64GroupKey>>>;
            NUM_PARTITIONS] = std::array::from_fn(|_| (0..num_distincts).map(|_| None).collect());

        for set in worker_sets {
            let DistinctStreamSet::GroupedInt64 { groups, streams } = set else {
                return Err(DataFusionError::Internal(
                    "expected GroupedInt64 stream set in specialized int64 distinct merge"
                        .to_owned(),
                ));
            };
            for (p, rc) in groups
                .into_partitioned_rider_chunks(&memory_pool, &ingest_pool)?
                .into_iter()
                .enumerate()
            {
                if !rc.is_empty() {
                    part_riders[p].push(rc);
                }
            }
            for (d_idx, stream) in streams.into_iter().enumerate() {
                for (p, chunks) in stream.finish().into_iter().enumerate() {
                    if chunks.total_pairs() == 0 {
                        continue;
                    }
                    match &mut part_distincts[p][d_idx] {
                        Some(existing) => existing.extend_from(chunks)?,
                        slot @ None => *slot = Some(chunks),
                    }
                }
            }
        }

        let (int_groups, reservations) = run_parallel_grouped_merge(
            part_riders,
            part_distincts,
            rider_kinds,
            num_distincts,
            mode,
            effective_top_k,
            Arc::clone(&arena),
            Arc::clone(&memory_pool),
            Arc::clone(&ingest_pool),
            cpu_budget,
            cancel,
            #[cfg(test)]
            heavy_threshold,
            #[cfg(test)]
            skew_diag,
        )
        .await?;
        convert_int64_merged_groups_admitted(int_groups, reservations, &memory_pool)?
    } else {
        let mut part_riders: [Vec<RiderChunk<FusedGroupKey>>; NUM_PARTITIONS] =
            std::array::from_fn(|_| Vec::new());
        let mut part_distincts: [Vec<Option<DistinctPartitionChunks<FusedGroupKey>>>;
            NUM_PARTITIONS] = std::array::from_fn(|_| (0..num_distincts).map(|_| None).collect());

        for set in worker_sets {
            let DistinctStreamSet::Grouped { groups, streams } = set else {
                return Err(DataFusionError::Internal(
                    "expected Grouped stream set in grouped distinct merge".to_owned(),
                ));
            };
            for (p, rc) in groups
                .into_partitioned_rider_chunks(&memory_pool, &ingest_pool)?
                .into_iter()
                .enumerate()
            {
                if !rc.is_empty() {
                    part_riders[p].push(rc);
                }
            }
            for (d_idx, stream) in streams.into_iter().enumerate() {
                for (p, chunks) in stream.finish().into_iter().enumerate() {
                    if chunks.total_pairs() == 0 {
                        continue;
                    }
                    match &mut part_distincts[p][d_idx] {
                        Some(existing) => existing.extend_from(chunks)?,
                        slot @ None => *slot = Some(chunks),
                    }
                }
            }
        }

        run_parallel_grouped_merge(
            part_riders,
            part_distincts,
            rider_kinds,
            num_distincts,
            mode,
            effective_top_k,
            Arc::clone(&arena),
            Arc::clone(&memory_pool),
            Arc::clone(&ingest_pool),
            cpu_budget,
            cancel,
            #[cfg(test)]
            heavy_threshold,
            #[cfg(test)]
            skew_diag,
        )
        .await?
    };

    // Retain arena & dictionary reservation on `ingest_pool` continuously through emission.
    ingest_pool.shrink_to(retained_backing_bytes);
    let (batch, output_res) =
        emit_merged_batch(&spec, mode, &arena, &all_groups, &memory_pool, cancel)?;
    drop(group_reservations);
    drop(dicts);
    drop(ingest_pool);
    Ok((batch, output_res))
}

#[cfg(test)]
thread_local! {
    /// Test-only counter recording rows in
    /// [`ingest_int64_key_single_prim_distinct`] that fell back to per-row
    /// dynamic `TileColumn::extract_*` extraction instead of once-per-tile
    /// typed slice resolution.
    static INT_KEY_SCALAR_FALLBACK_ROWS: Cell<usize> = const { Cell::new(0) };
}

/// Resets the test-only scalar fallback row counter for
/// [`ingest_int64_key_single_prim_distinct`].
#[cfg(test)]
pub(crate) fn reset_int_key_scalar_fallback_rows() {
    INT_KEY_SCALAR_FALLBACK_ROWS.with(|c| c.set(0));
}

/// Returns the test-only scalar fallback row count for
/// [`ingest_int64_key_single_prim_distinct`].
#[cfg(test)]
pub(crate) fn int_key_scalar_fallback_rows() -> usize {
    INT_KEY_SCALAR_FALLBACK_ROWS.with(Cell::get)
}

/// Fast-path tile ingestion for integer-keyed single-primitive-distinct queries
/// with no riders (`SELECT k, COUNT(DISTINCT v) FROM t GROUP BY k`).
///
/// Resolves both prepared primitive tiles and Arrow-backed integer/temporal
/// columns to typed slices once per tile so the inner loop never performs
/// per-row dynamic `extract_i64_value` downcasts.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Internal`] on unsupported stream/column combinations, or
/// [`DataFusionError::Execution`] on value extraction failure.
fn ingest_int64_key_single_prim_distinct(
    g_col: &TileColumn<'_>,
    d_col: &TileColumn<'_>,
    num_rows: usize,
    groups: &mut WorkerGroupTable<Int64GroupKey>,
    stream: &mut TypedDistinctStream<Int64GroupKey>,
    arena: &ByteArena,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    let mut tile_hashes = 0usize;

    macro_rules! run_all_valid_pair_loop {
        ($g_slice:expr, $g_conv:expr, $d_vals:expr, $d_conv:expr, $hash_d:expr, $s:expr) => {{
            let mut stage = DistinctSwwcStage::from_stream($s);
            let mut prev_pair = None;
            let mut last_g: Option<(i64, u64)> = None;
            let mut last_pushed = None;
            for (&raw_g, &raw_d) in $g_slice.iter().zip($d_vals.iter()) {
                let g: i64 = ($g_conv)(raw_g);
                let val = ($d_conv)(raw_d);
                if prev_pair == Some((g, val)) {
                    continue;
                }
                let is_first = prev_pair.is_none();
                prev_pair = Some((g, val));
                let gh = if let Some((lg, lgh)) = last_g
                    && lg == g
                {
                    lgh
                } else {
                    let h = mix_u64(g.cast_unsigned());
                    last_g = Some((g, h));
                    tile_hashes = tile_hashes.saturating_add(1);
                    h
                };
                let vh = ($hash_d)(val);
                tile_hashes = tile_hashes.saturating_add(1);
                let gk = Int64GroupKey(Some(g));
                if is_first {
                    stage.try_push((gk, gh), (val, vh), arena, $s, budget)?;
                } else {
                    stage.try_push_skip_last((gk, gh), (val, vh), arena, $s, budget)?;
                }
                last_pushed = Some((gk, val));
            }
            stage.set_staged_last(last_pushed);
            stage.try_flush($s, budget)?;
            return Ok(tile_hashes);
        }};
    }

    macro_rules! run_all_valid_int_group {
        ($g_slice:expr, $g_conv:expr) => {{
            match stream {
                TypedDistinctStream::I64(s) => {
                    if let Some(d_slice) = d_col.as_contiguous_i64_convertible(num_rows) {
                        match d_slice {
                            ContiguousIntSlice::I64(d) => run_all_valid_pair_loop!(
                                $g_slice,
                                $g_conv,
                                d,
                                |v: i64| v,
                                |v: i64| mix_u64(v.cast_unsigned()),
                                s
                            ),
                            ContiguousIntSlice::I32(d) => run_all_valid_pair_loop!(
                                $g_slice,
                                $g_conv,
                                d,
                                i64::from,
                                |v: i64| mix_u64(v.cast_unsigned()),
                                s
                            ),
                            ContiguousIntSlice::I16(d) => run_all_valid_pair_loop!(
                                $g_slice,
                                $g_conv,
                                d,
                                i64::from,
                                |v: i64| mix_u64(v.cast_unsigned()),
                                s
                            ),
                            ContiguousIntSlice::I8(d) => run_all_valid_pair_loop!(
                                $g_slice,
                                $g_conv,
                                d,
                                i64::from,
                                |v: i64| mix_u64(v.cast_unsigned()),
                                s
                            ),
                            ContiguousIntSlice::U32(d) => run_all_valid_pair_loop!(
                                $g_slice,
                                $g_conv,
                                d,
                                i64::from,
                                |v: i64| mix_u64(v.cast_unsigned()),
                                s
                            ),
                            ContiguousIntSlice::U16(d) => run_all_valid_pair_loop!(
                                $g_slice,
                                $g_conv,
                                d,
                                i64::from,
                                |v: i64| mix_u64(v.cast_unsigned()),
                                s
                            ),
                            ContiguousIntSlice::U8(d) => run_all_valid_pair_loop!(
                                $g_slice,
                                $g_conv,
                                d,
                                i64::from,
                                |v: i64| mix_u64(v.cast_unsigned()),
                                s
                            ),
                        }
                    }
                }
                TypedDistinctStream::I32(s) => {
                    if let Some(d) = d_col.as_contiguous_i32_slice(num_rows) {
                        run_all_valid_pair_loop!(
                            $g_slice,
                            $g_conv,
                            d,
                            |v: i32| v,
                            |v: i32| mix_u64(u64::from(v.cast_unsigned())),
                            s
                        );
                    }
                }
                TypedDistinctStream::U64(s) => {
                    if let Some(d_slice) = d_col.as_contiguous_u64_convertible(num_rows) {
                        match d_slice {
                            ContiguousU64Slice::U64(d) => {
                                run_all_valid_pair_loop!(
                                    $g_slice,
                                    $g_conv,
                                    d,
                                    |v: u64| v,
                                    mix_u64,
                                    s
                                )
                            }
                            ContiguousU64Slice::U32(d) => {
                                run_all_valid_pair_loop!(
                                    $g_slice,
                                    $g_conv,
                                    d,
                                    u64::from,
                                    mix_u64,
                                    s
                                )
                            }
                            ContiguousU64Slice::U16(d) => {
                                run_all_valid_pair_loop!(
                                    $g_slice,
                                    $g_conv,
                                    d,
                                    u64::from,
                                    mix_u64,
                                    s
                                )
                            }
                            ContiguousU64Slice::U8(d) => {
                                run_all_valid_pair_loop!(
                                    $g_slice,
                                    $g_conv,
                                    d,
                                    u64::from,
                                    mix_u64,
                                    s
                                )
                            }
                        }
                    }
                }
                TypedDistinctStream::Bytes(_) => {
                    return Err(DataFusionError::Internal(
                        "ingest_int64_key_single_prim_distinct called for Bytes stream".to_owned(),
                    ));
                }
            }
        }};
    }

    if let Some(g_slice) = g_col.as_contiguous_i64_convertible(num_rows) {
        match g_slice {
            ContiguousIntSlice::I8(vals) => run_all_valid_int_group!(vals, i64::from),
            ContiguousIntSlice::I16(vals) => run_all_valid_int_group!(vals, i64::from),
            ContiguousIntSlice::I32(vals) => run_all_valid_int_group!(vals, i64::from),
            ContiguousIntSlice::I64(vals) => run_all_valid_int_group!(vals, |v: i64| v),
            ContiguousIntSlice::U8(vals) => run_all_valid_int_group!(vals, i64::from),
            ContiguousIntSlice::U16(vals) => run_all_valid_int_group!(vals, i64::from),
            ContiguousIntSlice::U32(vals) => run_all_valid_int_group!(vals, i64::from),
        }
    }

    let mut last_g: Option<(Option<i64>, u64)> = None;
    let mut resolve_gh = |g: Option<i64>, hashes: &mut usize| -> u64 {
        if let Some((lg, lgh)) = last_g
            && lg == g
        {
            return lgh;
        }
        let h = match g {
            Some(v) => {
                *hashes = hashes.saturating_add(1);
                mix_u64(v.cast_unsigned())
            }
            None => NULL_KEY_HASH,
        };
        last_g = Some((g, h));
        h
    };

    if let (Some(g_resolved), Some(d_resolved)) = (
        g_col.resolve_nullable_prim(num_rows),
        d_col.resolve_nullable_prim(num_rows),
    ) {
        macro_rules! run_resolved_nullable {
            ($s:expr, $get_d:ident, $hash_d:expr) => {{
                let mut stage = DistinctSwwcStage::from_stream($s);
                let mut prev_pair = None;
                let mut last_null_g: Option<Option<i64>> = None;
                for r in 0..num_rows {
                    let g = g_resolved.get_i64(r)?;
                    if let Some(val) = d_resolved.$get_d(r)? {
                        if prev_pair == Some((g, val)) {
                            continue;
                        }
                        prev_pair = Some((g, val));
                        let gh = resolve_gh(g, &mut tile_hashes);
                        let vh = ($hash_d)(val);
                        tile_hashes = tile_hashes.saturating_add(1);
                        stage.try_push((Int64GroupKey(g), gh), (val, vh), arena, $s, budget)?;
                    } else if last_null_g != Some(g) {
                        last_null_g = Some(g);
                        let gh = resolve_gh(g, &mut tile_hashes);
                        let _ = groups.try_probe_or_insert(Int64GroupKey(g), gh, arena, budget)?;
                    }
                }
                stage.try_flush($s, budget)?;
                return Ok(tile_hashes);
            }};
        }

        match stream {
            TypedDistinctStream::I64(s) => {
                run_resolved_nullable!(s, get_i64, |v: i64| mix_u64(v.cast_unsigned()));
            }
            TypedDistinctStream::I32(s) => {
                run_resolved_nullable!(s, get_i32, |v: i32| mix_u64(u64::from(v.cast_unsigned())));
            }
            TypedDistinctStream::U64(s) => {
                run_resolved_nullable!(s, get_u64, mix_u64);
            }
            TypedDistinctStream::Bytes(_) => {
                return Err(DataFusionError::Internal(
                    "ingest_int64_key_single_prim_distinct called for Bytes stream".to_owned(),
                ));
            }
        }
    }

    macro_rules! run_nullable_fallback {
        ($s:expr, $extract:ident, $hash_d:expr) => {{
            #[cfg(test)]
            INT_KEY_SCALAR_FALLBACK_ROWS.with(|c| c.set(c.get().saturating_add(num_rows)));
            let mut stage = DistinctSwwcStage::from_stream($s);
            let mut prev_pair = None;
            let mut last_null_g: Option<Option<i64>> = None;
            for r in 0..num_rows {
                let g = g_col.extract_i64(r)?;
                if let Some(val) = d_col.$extract(r)? {
                    if prev_pair == Some((g, val)) {
                        continue;
                    }
                    prev_pair = Some((g, val));
                    let gh = resolve_gh(g, &mut tile_hashes);
                    let vh = ($hash_d)(val);
                    tile_hashes = tile_hashes.saturating_add(1);
                    stage.try_push((Int64GroupKey(g), gh), (val, vh), arena, $s, budget)?;
                } else if last_null_g != Some(g) {
                    last_null_g = Some(g);
                    let gh = resolve_gh(g, &mut tile_hashes);
                    let _ = groups.try_probe_or_insert(Int64GroupKey(g), gh, arena, budget)?;
                }
            }
            stage.try_flush($s, budget)?;
            Ok(tile_hashes)
        }};
    }

    match stream {
        TypedDistinctStream::I64(s) => {
            run_nullable_fallback!(s, extract_i64, |v: i64| mix_u64(v.cast_unsigned()))
        }
        TypedDistinctStream::I32(s) => {
            run_nullable_fallback!(s, extract_i32, |v: i32| mix_u64(u64::from(
                v.cast_unsigned()
            )))
        }
        TypedDistinctStream::U64(s) => run_nullable_fallback!(s, extract_u64, mix_u64),
        TypedDistinctStream::Bytes(_) => Err(DataFusionError::Internal(
            "ingest_int64_key_single_prim_distinct called for Bytes stream".to_owned(),
        )),
    }
}

/// Extracts `num_rows` [`Int64GroupKey`] keys and 64-bit hashes from `col`,
/// reusing the cached hash across consecutive identical values and returning
/// the number of group-key hashes actually computed.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `col` cannot yield `i64` values.
fn extract_tile_i64_group_keys(
    col: &TileColumn<'_>,
    num_rows: usize,
    keys_out: &mut Vec<Int64GroupKey>,
    hashes_out: &mut Vec<u64>,
) -> DataFusionResult<usize> {
    let mut hashes_computed = 0usize;
    let mut prev: Option<(i64, u64)> = None;

    macro_rules! push_val {
        ($v:expr) => {{
            let v: i64 = $v;
            let h = if let Some((pv, ph)) = prev
                && pv == v
            {
                ph
            } else {
                let h = mix_u64(v.cast_unsigned());
                prev = Some((v, h));
                hashes_computed = hashes_computed.saturating_add(1);
                h
            };
            keys_out.push(Int64GroupKey(Some(v)));
            hashes_out.push(h);
        }};
    }

    macro_rules! extract_prim_i64 {
        ($tile:expr, $conv:expr) => {{
            let vals = &$tile.values[..num_rows];
            match $tile.validity {
                TileValidity::AllValid => {
                    for &raw in vals {
                        push_val!(($conv)(raw));
                    }
                }
                TileValidity::AllNull => {
                    keys_out.resize(num_rows, Int64GroupKey(None));
                    hashes_out.resize(num_rows, NULL_KEY_HASH);
                }
                TileValidity::Mask(mask) => {
                    for (r, &raw) in vals.iter().enumerate() {
                        if mask[r] {
                            push_val!(($conv)(raw));
                        } else {
                            keys_out.push(Int64GroupKey(None));
                            hashes_out.push(NULL_KEY_HASH);
                        }
                    }
                }
            }
            return Ok(hashes_computed);
        }};
    }

    match col {
        TileColumn::I8(t) => extract_prim_i64!(t, i64::from),
        TileColumn::I16(t) => extract_prim_i64!(t, i64::from),
        TileColumn::I32(t) => extract_prim_i64!(t, i64::from),
        TileColumn::I64(t) => extract_prim_i64!(t, |v: i64| v),
        TileColumn::U8(t) => extract_prim_i64!(t, i64::from),
        TileColumn::U16(t) => extract_prim_i64!(t, i64::from),
        TileColumn::U32(t) => extract_prim_i64!(t, i64::from),
        _ => {
            if let Some(slice) = col.as_contiguous_i64_convertible(num_rows) {
                match slice {
                    ContiguousIntSlice::I8(vals) => {
                        for &raw in vals {
                            push_val!(i64::from(raw));
                        }
                    }
                    ContiguousIntSlice::I16(vals) => {
                        for &raw in vals {
                            push_val!(i64::from(raw));
                        }
                    }
                    ContiguousIntSlice::I32(vals) => {
                        for &raw in vals {
                            push_val!(i64::from(raw));
                        }
                    }
                    ContiguousIntSlice::I64(vals) => {
                        for &v in vals {
                            push_val!(v);
                        }
                    }
                    ContiguousIntSlice::U8(vals) => {
                        for &raw in vals {
                            push_val!(i64::from(raw));
                        }
                    }
                    ContiguousIntSlice::U16(vals) => {
                        for &raw in vals {
                            push_val!(i64::from(raw));
                        }
                    }
                    ContiguousIntSlice::U32(vals) => {
                        for &raw in vals {
                            push_val!(i64::from(raw));
                        }
                    }
                }
                return Ok(hashes_computed);
            }
            if let Some(resolved) = col.resolve_nullable_prim(num_rows) {
                for r in 0..num_rows {
                    if let Some(v) = resolved.get_i64(r)? {
                        push_val!(v);
                    } else {
                        keys_out.push(Int64GroupKey(None));
                        hashes_out.push(NULL_KEY_HASH);
                    }
                }
                return Ok(hashes_computed);
            }
            for r in 0..num_rows {
                if let Some(v) = col.extract_i64(r)? {
                    push_val!(v);
                } else {
                    keys_out.push(Int64GroupKey(None));
                    hashes_out.push(NULL_KEY_HASH);
                }
            }
            Ok(hashes_computed)
        }
    }
}

/// Extracts `num_rows` group keys and hashes from `col` into `keys_out` and
/// `hashes_out`, applying [`DictCodeCache`] for dictionary-encoded string/binary
/// columns and [`BoundedStringInterner`] for non-dictionary `ArrowFallback`
/// string/binary columns so repeated strings are copied at most once per unique
/// value into `arena` while strictly pre-admitting all capacity increases via
/// `budget`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Internal`] on out-of-bounds dictionary codes, or
/// [`DataFusionError::Execution`] for unsupported column types.
#[expect(
    clippy::too_many_arguments,
    reason = "internal group-key extraction helper passing column, dict cache, string interner, arena, hasher, output buffers, and memory budget"
)]
fn extract_tile_group_keys(
    col: &TileColumn<'_>,
    num_rows: usize,
    dict_cache: &mut DictCodeCache,
    str_interner: &mut BoundedStringInterner,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    keys_out: &mut Vec<FusedGroupKey>,
    hashes_out: &mut Vec<u64>,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    macro_rules! extract_dict_codes {
        ($dict:expr, $codes:expr) => {{
            dict_cache.try_bind($dict, budget)?;
            let flat = $dict.flat();
            let entry_hashes = $dict.entry_hashes();
            match $codes.validity {
                TileValidity::AllValid => {
                    for &raw_code in &$codes.values[..num_rows] {
                        let interned = dict_cache.resolve_or_intern(
                            flat,
                            entry_hashes,
                            u32::from(raw_code),
                            arena,
                            hasher,
                            budget,
                        )?;
                        keys_out.push(FusedGroupKey::Str(Some(interned)));
                        hashes_out.push(interned.hash);
                    }
                }
                TileValidity::AllNull => {
                    keys_out.resize(num_rows, FusedGroupKey::Str(None));
                    hashes_out.resize(num_rows, NULL_KEY_HASH);
                }
                TileValidity::Mask(mask) => {
                    for r in 0..num_rows {
                        if mask[r] {
                            let interned = dict_cache.resolve_or_intern(
                                flat,
                                entry_hashes,
                                u32::from($codes.values[r]),
                                arena,
                                hasher,
                                budget,
                            )?;
                            keys_out.push(FusedGroupKey::Str(Some(interned)));
                            hashes_out.push(interned.hash);
                        } else {
                            keys_out.push(FusedGroupKey::Str(None));
                            hashes_out.push(NULL_KEY_HASH);
                        }
                    }
                }
            }
            return Ok(0);
        }};
    }

    match col {
        TileColumn::DictFlatU32 { dict, codes } => extract_dict_codes!(dict, codes),
        TileColumn::DictFlatU16 { dict, codes } => extract_dict_codes!(dict, codes),
        TileColumn::DictFlatU8 { dict, codes } => extract_dict_codes!(dict, codes),
        TileColumn::Arrow {
            array,
            offset,
            mask_offset,
            ancestor_mask,
        } => {
            macro_rules! extract_arrow_bytes_group {
                ($arr_ty:ty, $to_bytes:expr) => {{
                    let typed = downcast::<$arr_ty>(*array)?;
                    for r in 0..num_rows {
                        let idx = offset + r;
                        if ancestor_mask.is_some_and(|m| !m.value(mask_offset + r))
                            || typed.is_null(idx)
                        {
                            keys_out.push(FusedGroupKey::Str(None));
                            hashes_out.push(NULL_KEY_HASH);
                        } else {
                            let bytes: &[u8] = ($to_bytes)(typed.value(idx));
                            let interned = str_interner.try_intern(bytes, arena, hasher, budget)?;
                            keys_out.push(FusedGroupKey::Str(Some(interned)));
                            hashes_out.push(interned.hash);
                        }
                    }
                    return Ok(0);
                }};
            }
            match array.data_type() {
                DataType::Utf8 => extract_arrow_bytes_group!(StringArray, str::as_bytes),
                DataType::LargeUtf8 => extract_arrow_bytes_group!(LargeStringArray, str::as_bytes),
                DataType::Utf8View => extract_arrow_bytes_group!(StringViewArray, str::as_bytes),
                DataType::Binary => {
                    extract_arrow_bytes_group!(BinaryArray, <[u8] as AsRef<[u8]>>::as_ref)
                }
                DataType::LargeBinary => {
                    extract_arrow_bytes_group!(LargeBinaryArray, <[u8] as AsRef<[u8]>>::as_ref)
                }
                DataType::BinaryView => {
                    extract_arrow_bytes_group!(BinaryViewArray, <[u8] as AsRef<[u8]>>::as_ref)
                }
                _ => {
                    let mut prim_hashes = 0usize;
                    for r in 0..num_rows {
                        let gk = col.extract_group_key(r, str_interner, arena, hasher, budget)?;
                        let gh = gk.hash_key(arena, hasher);
                        if matches!(
                            gk,
                            FusedGroupKey::Int64(Some(_)) | FusedGroupKey::UInt64(Some(_))
                        ) {
                            prim_hashes = prim_hashes.saturating_add(1);
                        }
                        keys_out.push(gk);
                        hashes_out.push(gh);
                    }
                    Ok(prim_hashes)
                }
            }
        }
        _ => {
            let mut prim_hashes = 0usize;
            for r in 0..num_rows {
                let gk = col.extract_group_key(r, str_interner, arena, hasher, budget)?;
                let gh = gk.hash_key(arena, hasher);
                if matches!(
                    gk,
                    FusedGroupKey::Int64(Some(_)) | FusedGroupKey::UInt64(Some(_))
                ) {
                    prim_hashes = prim_hashes.saturating_add(1);
                }
                keys_out.push(gk);
                hashes_out.push(gh);
            }
            Ok(prim_hashes)
        }
    }
}

/// Extracts `num_rows` dictionary-encoded group keys, hashes, and memoized
/// [`WorkerGroupTable`] slots into `keys_out`, `hashes_out`, and `slots_out`,
/// interning each unique dictionary code and probing `groups` at most once per
/// dictionary slice (reusing [`RetainedFlatDict::entry_hashes`] when cached).
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Internal`] on out-of-bounds dictionary codes or
/// non-dictionary column input.
#[expect(
    clippy::too_many_arguments,
    reason = "internal dict-grouped slot-memoization helper passing column, dict cache, group table, arena, hasher, output scratches, and memory budget"
)]
fn extract_tile_dict_group_keys_with_slots(
    col: &TileColumn<'_>,
    num_rows: usize,
    dict_cache: &mut DictCodeCache,
    groups: &mut WorkerGroupTable<FusedGroupKey>,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    keys_out: &mut Vec<FusedGroupKey>,
    hashes_out: &mut Vec<u64>,
    slots_out: &mut Vec<usize>,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    slots_out.clear();
    macro_rules! extract_dict_with_slots {
        ($dict:expr, $codes:expr) => {{
            dict_cache.try_bind_with_slots($dict, true, budget)?;
            let flat = $dict.flat();
            let entry_hashes = $dict.entry_hashes();
            match $codes.validity {
                TileValidity::AllValid => {
                    for &raw_code in &$codes.values[..num_rows] {
                        let (interned, slot) = dict_cache.resolve_or_intern_with_slot(
                            flat,
                            entry_hashes,
                            u32::from(raw_code),
                            groups,
                            arena,
                            hasher,
                            budget,
                        )?;
                        keys_out.push(FusedGroupKey::Str(Some(interned)));
                        hashes_out.push(interned.hash);
                        slots_out.push(slot);
                    }
                }
                TileValidity::AllNull => {
                    let null_slot = groups.try_probe_or_insert(
                        FusedGroupKey::Str(None),
                        NULL_KEY_HASH,
                        arena,
                        budget,
                    )?;
                    keys_out.resize(num_rows, FusedGroupKey::Str(None));
                    hashes_out.resize(num_rows, NULL_KEY_HASH);
                    slots_out.resize(num_rows, null_slot);
                }
                TileValidity::Mask(mask) => {
                    let mut cached_null_slot: Option<usize> = None;
                    for r in 0..num_rows {
                        if mask[r] {
                            let (interned, slot) = dict_cache.resolve_or_intern_with_slot(
                                flat,
                                entry_hashes,
                                u32::from($codes.values[r]),
                                groups,
                                arena,
                                hasher,
                                budget,
                            )?;
                            keys_out.push(FusedGroupKey::Str(Some(interned)));
                            hashes_out.push(interned.hash);
                            slots_out.push(slot);
                        } else {
                            let null_slot = match cached_null_slot {
                                Some(s) => s,
                                None => {
                                    let s = groups.try_probe_or_insert(
                                        FusedGroupKey::Str(None),
                                        NULL_KEY_HASH,
                                        arena,
                                        budget,
                                    )?;
                                    cached_null_slot = Some(s);
                                    s
                                }
                            };
                            keys_out.push(FusedGroupKey::Str(None));
                            hashes_out.push(NULL_KEY_HASH);
                            slots_out.push(null_slot);
                        }
                    }
                }
            }
            Ok(())
        }};
    }

    match col {
        TileColumn::DictFlatU32 { dict, codes } => extract_dict_with_slots!(dict, codes),
        TileColumn::DictFlatU16 { dict, codes } => extract_dict_with_slots!(dict, codes),
        TileColumn::DictFlatU8 { dict, codes } => extract_dict_with_slots!(dict, codes),
        _ => Err(DataFusionError::Internal(
            "extract_tile_dict_group_keys_with_slots called on non-dictionary column".to_owned(),
        )),
    }
}

/// Zero-copy fused ingestion for a dictionary-encoded string group column
/// paired with a single primitive `COUNT(DISTINCT)` column (`I32`, `I64`, or
/// `U64`) and no ordinary riders.
///
/// Represents group keys as compact 8-byte [`DictCodeRef`] handles pointing
/// into `dict_registry` with zero [`ByteArena`] byte copies, reuses cached
/// [`RetainedFlatDict::entry_hashes`] in `O(1)`, performs 2-register
/// `(code, val)` consecutive-run dedup, and scatters 24-byte
/// [`DictDistinctPair`] entries.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Internal`] on out-of-bounds dictionary codes, or
/// [`DataFusionError::Execution`] for unsupported column types.
#[expect(
    clippy::too_many_arguments,
    reason = "internal zero-copy dict-grouped distinct helper passing columns, dict cache, registry, groups, stream, arena, hasher, and budget"
)]
fn ingest_dict_key_single_prim_distinct(
    g_col: &TileColumn<'_>,
    d_col: &TileColumn<'_>,
    num_rows: usize,
    dict_cache: &mut DictGroupCodeCache,
    dict_registry: &mut DictRegistry,
    groups: &mut DictWorkerGroupTable,
    stream: &mut TypedDictDistinctStream,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    macro_rules! run_dict_key_group {
        ($dict_ref:expr, $codes:expr) => {{
            let dict_ref: DictTileRef<'_> = $dict_ref;
            let dict_id = dict_cache.try_bind_ref(dict_ref, dict_registry, false, budget)?;
            let code_vals = &$codes.values[..num_rows];
            let all_vals_valid = dict_ref.all_values_valid();
            let mut tile_hashes = 0usize;

            macro_rules! run_dict_key_nullable {
                ($s:expr, $stage:expr, $extract:ident, $hash_fn:expr) => {{
                    let mut prev_pair = None;
                    for r in 0..num_rows {
                        let gk = match $codes.validity {
                            TileValidity::AllValid => {
                                let code = u32::from(code_vals[r]);
                                if all_vals_valid || dict_ref.is_value_valid(code as usize) {
                                    DictCodeRef::new(dict_id, code)
                                } else {
                                    DictCodeRef::NULL
                                }
                            }
                            TileValidity::AllNull => DictCodeRef::NULL,
                            TileValidity::Mask(mask) => {
                                if mask[r] {
                                    let code = u32::from(code_vals[r]);
                                    if all_vals_valid || dict_ref.is_value_valid(code as usize) {
                                        DictCodeRef::new(dict_id, code)
                                    } else {
                                        DictCodeRef::NULL
                                    }
                                } else {
                                    DictCodeRef::NULL
                                }
                            }
                        };
                        if let Some(val) = d_col.$extract(r)? {
                            if prev_pair == Some((gk, val)) {
                                #[cfg(test)]
                                {
                                    dict_cache.dedup_skips =
                                        dict_cache.dedup_skips.saturating_add(1);
                                }
                                continue;
                            }
                            prev_pair = Some((gk, val));
                            let gh = if gk.is_null() {
                                NULL_KEY_HASH
                            } else {
                                dict_cache.resolve_hash_ref(dict_ref, gk.code, hasher)?
                            };
                            let vh = ($hash_fn)(val);
                            tile_hashes = tile_hashes.saturating_add(1);
                            $stage.try_push(
                                (gk, gh),
                                (val, vh),
                                arena,
                                dict_registry,
                                $s,
                                budget,
                            )?;
                        } else {
                            let gh = if gk.is_null() {
                                NULL_KEY_HASH
                            } else {
                                dict_cache.resolve_hash_ref(dict_ref, gk.code, hasher)?
                            };
                            let _ = groups.try_probe_or_insert(gk, gh, dict_registry, budget)?;
                        }
                    }
                    $stage.try_flush($s, budget)?;
                    Ok(tile_hashes)
                }};
            }

            let all_keys_valid =
                matches!($codes.validity, TileValidity::AllValid) && all_vals_valid;

            match stream {
                TypedDictDistinctStream::I64(s) => {
                    let mut stage = DictDistinctSwwcStage::from_stream(s);
                    if all_keys_valid {
                        if let Some(vals) = d_col.as_contiguous_i64_slice(num_rows) {
                            let mut prev: Option<(u32, i64)> = None;
                            let mut last_pushed: Option<(DictCodeRef, i64)> = None;
                            for (&raw_code, &val) in code_vals.iter().zip(vals.iter()) {
                                let code = u32::from(raw_code);
                                if prev == Some((code, val)) {
                                    #[cfg(test)]
                                    {
                                        dict_cache.dedup_skips =
                                            dict_cache.dedup_skips.saturating_add(1);
                                    }
                                    continue;
                                }
                                let is_first = prev.is_none();
                                prev = Some((code, val));
                                let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                                let gk = DictCodeRef::new(dict_id, code);
                                let vh = mix_u64(val.cast_unsigned());
                                tile_hashes = tile_hashes.saturating_add(1);
                                if is_first {
                                    stage.try_push(
                                        (gk, gh),
                                        (val, vh),
                                        arena,
                                        dict_registry,
                                        s,
                                        budget,
                                    )?;
                                } else {
                                    stage.try_push_skip_last(
                                        (gk, gh),
                                        (val, vh),
                                        arena,
                                        dict_registry,
                                        s,
                                        budget,
                                    )?;
                                }
                                last_pushed = Some((gk, val));
                            }
                            stage.set_staged_last(last_pushed);
                            stage.try_flush(s, budget)?;
                            return Ok(tile_hashes);
                        }
                        if let Some(vals) = d_col.as_contiguous_i32_slice(num_rows) {
                            let mut prev: Option<(u32, i64)> = None;
                            let mut last_pushed: Option<(DictCodeRef, i64)> = None;
                            for (&raw_code, &raw_val) in code_vals.iter().zip(vals.iter()) {
                                let code = u32::from(raw_code);
                                let val = i64::from(raw_val);
                                if prev == Some((code, val)) {
                                    #[cfg(test)]
                                    {
                                        dict_cache.dedup_skips =
                                            dict_cache.dedup_skips.saturating_add(1);
                                    }
                                    continue;
                                }
                                let is_first = prev.is_none();
                                prev = Some((code, val));
                                let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                                let gk = DictCodeRef::new(dict_id, code);
                                let vh = mix_u64(val.cast_unsigned());
                                tile_hashes = tile_hashes.saturating_add(1);
                                if is_first {
                                    stage.try_push(
                                        (gk, gh),
                                        (val, vh),
                                        arena,
                                        dict_registry,
                                        s,
                                        budget,
                                    )?;
                                } else {
                                    stage.try_push_skip_last(
                                        (gk, gh),
                                        (val, vh),
                                        arena,
                                        dict_registry,
                                        s,
                                        budget,
                                    )?;
                                }
                                last_pushed = Some((gk, val));
                            }
                            stage.set_staged_last(last_pushed);
                            stage.try_flush(s, budget)?;
                            return Ok(tile_hashes);
                        }
                    }
                    run_dict_key_nullable!(s, stage, extract_i64, |v: i64| mix_u64(
                        v.cast_unsigned()
                    ))
                }
                TypedDictDistinctStream::I32(s) => {
                    let mut stage = DictDistinctSwwcStage::from_stream(s);
                    if all_keys_valid && let Some(vals) = d_col.as_contiguous_i32_slice(num_rows) {
                        let mut prev: Option<(u32, i32)> = None;
                        let mut last_pushed: Option<(DictCodeRef, i32)> = None;
                        for (&raw_code, &val) in code_vals.iter().zip(vals.iter()) {
                            let code = u32::from(raw_code);
                            if prev == Some((code, val)) {
                                #[cfg(test)]
                                {
                                    dict_cache.dedup_skips =
                                        dict_cache.dedup_skips.saturating_add(1);
                                }
                                continue;
                            }
                            let is_first = prev.is_none();
                            prev = Some((code, val));
                            let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                            let gk = DictCodeRef::new(dict_id, code);
                            let vh = mix_u64(u64::from(val.cast_unsigned()));
                            tile_hashes = tile_hashes.saturating_add(1);
                            if is_first {
                                stage.try_push(
                                    (gk, gh),
                                    (val, vh),
                                    arena,
                                    dict_registry,
                                    s,
                                    budget,
                                )?;
                            } else {
                                stage.try_push_skip_last(
                                    (gk, gh),
                                    (val, vh),
                                    arena,
                                    dict_registry,
                                    s,
                                    budget,
                                )?;
                            }
                            last_pushed = Some((gk, val));
                        }
                        stage.set_staged_last(last_pushed);
                        stage.try_flush(s, budget)?;
                        return Ok(tile_hashes);
                    }
                    run_dict_key_nullable!(s, stage, extract_i32, |v: i32| mix_u64(u64::from(
                        v.cast_unsigned()
                    )))
                }
                TypedDictDistinctStream::U64(s) => {
                    let mut stage = DictDistinctSwwcStage::from_stream(s);
                    if all_keys_valid && let Some(vals) = d_col.as_contiguous_u64_slice(num_rows) {
                        let mut prev: Option<(u32, u64)> = None;
                        let mut last_pushed: Option<(DictCodeRef, u64)> = None;
                        for (&raw_code, &val) in code_vals.iter().zip(vals.iter()) {
                            let code = u32::from(raw_code);
                            if prev == Some((code, val)) {
                                #[cfg(test)]
                                {
                                    dict_cache.dedup_skips =
                                        dict_cache.dedup_skips.saturating_add(1);
                                }
                                continue;
                            }
                            let is_first = prev.is_none();
                            prev = Some((code, val));
                            let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                            let gk = DictCodeRef::new(dict_id, code);
                            let vh = mix_u64(val);
                            tile_hashes = tile_hashes.saturating_add(1);
                            if is_first {
                                stage.try_push(
                                    (gk, gh),
                                    (val, vh),
                                    arena,
                                    dict_registry,
                                    s,
                                    budget,
                                )?;
                            } else {
                                stage.try_push_skip_last(
                                    (gk, gh),
                                    (val, vh),
                                    arena,
                                    dict_registry,
                                    s,
                                    budget,
                                )?;
                            }
                            last_pushed = Some((gk, val));
                        }
                        stage.set_staged_last(last_pushed);
                        stage.try_flush(s, budget)?;
                        return Ok(tile_hashes);
                    }
                    run_dict_key_nullable!(s, stage, extract_u64, mix_u64)
                }
                TypedDictDistinctStream::Bytes(_) => Err(DataFusionError::Internal(
                    "ingest_dict_key_single_prim_distinct called on Bytes stream".to_owned(),
                )),
            }
        }};
    }

    match g_col {
        TileColumn::DictFlatU32 { dict, codes } => {
            run_dict_key_group!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictFlatU16 { dict, codes } => {
            run_dict_key_group!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictFlatU8 { dict, codes } => {
            run_dict_key_group!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictVarBinViewU32 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => run_dict_key_group!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU16 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => run_dict_key_group!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU8 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => run_dict_key_group!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        _ => Err(DataFusionError::Internal(
            "ingest_dict_key_single_prim_distinct called on non-dictionary group column".to_owned(),
        )),
    }
}

/// Extracts `num_rows` zero-copy [`DictCodeRef`] group keys and hashes from a
/// dictionary-encoded tile column.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on non-dictionary columns or
/// out-of-bounds codes, or [`DataFusionError::ResourcesExhausted`] on OOM.
#[expect(
    clippy::too_many_arguments,
    reason = "internal tile extraction helper passing column, row count, dict cache, registry, hasher, output buffers, and budget"
)]
fn extract_tile_dict_ref_keys(
    col: &TileColumn<'_>,
    num_rows: usize,
    dict_cache: &mut DictGroupCodeCache,
    dict_registry: &mut DictRegistry,
    hasher: &LocalByteHasher,
    keys_out: &mut Vec<DictCodeRef>,
    hashes_out: &mut Vec<u64>,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    keys_out.clear();
    hashes_out.clear();
    macro_rules! extract_refs {
        ($dict_ref:expr, $codes:expr) => {{
            let dict_ref: DictTileRef<'_> = $dict_ref;
            let dict_id = dict_cache.try_bind_ref(dict_ref, dict_registry, false, budget)?;
            let vals = &$codes.values[..num_rows];
            let all_vals_valid = dict_ref.all_values_valid();
            match $codes.validity {
                TileValidity::AllValid if all_vals_valid => {
                    for &raw in vals {
                        let code = u32::from(raw);
                        let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                        keys_out.push(DictCodeRef::new(dict_id, code));
                        hashes_out.push(gh);
                    }
                }
                TileValidity::AllValid => {
                    for &raw in vals {
                        let code = u32::from(raw);
                        if dict_ref.is_value_valid(code as usize) {
                            let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                            keys_out.push(DictCodeRef::new(dict_id, code));
                            hashes_out.push(gh);
                        } else {
                            keys_out.push(DictCodeRef::NULL);
                            hashes_out.push(NULL_KEY_HASH);
                        }
                    }
                }
                TileValidity::AllNull => {
                    keys_out.resize(num_rows, DictCodeRef::NULL);
                    hashes_out.resize(num_rows, NULL_KEY_HASH);
                }
                TileValidity::Mask(mask) => {
                    for r in 0..num_rows {
                        if mask[r] {
                            let code = u32::from(vals[r]);
                            if all_vals_valid || dict_ref.is_value_valid(code as usize) {
                                let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                                keys_out.push(DictCodeRef::new(dict_id, code));
                                hashes_out.push(gh);
                            } else {
                                keys_out.push(DictCodeRef::NULL);
                                hashes_out.push(NULL_KEY_HASH);
                            }
                        } else {
                            keys_out.push(DictCodeRef::NULL);
                            hashes_out.push(NULL_KEY_HASH);
                        }
                    }
                }
            }
            Ok(())
        }};
    }
    match col {
        TileColumn::DictFlatU32 { dict, codes } => extract_refs!(DictTileRef::Flat(dict), codes),
        TileColumn::DictFlatU16 { dict, codes } => extract_refs!(DictTileRef::Flat(dict), codes),
        TileColumn::DictFlatU8 { dict, codes } => extract_refs!(DictTileRef::Flat(dict), codes),
        TileColumn::DictVarBinViewU32 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => extract_refs!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU16 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => extract_refs!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU8 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => extract_refs!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        _ => Err(DataFusionError::Internal(
            "extract_tile_dict_ref_keys called on non-dictionary column".to_owned(),
        )),
    }
}

/// Extracts `num_rows` zero-copy [`DictCodeRef`] group keys, hashes, and
/// memoized [`DictWorkerGroupTable`] slots for tiles with ordinary riders.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on non-dictionary columns or
/// out-of-bounds codes, or [`DataFusionError::ResourcesExhausted`] on OOM.
#[expect(
    clippy::too_many_arguments,
    reason = "internal fused dict key+slot helper passing column, dict cache, registry, group table, hasher, output buffers, and budget"
)]
fn extract_tile_dict_ref_keys_with_slots(
    col: &TileColumn<'_>,
    num_rows: usize,
    dict_cache: &mut DictGroupCodeCache,
    dict_registry: &mut DictRegistry,
    groups: &mut DictWorkerGroupTable,
    hasher: &LocalByteHasher,
    keys_out: &mut Vec<DictCodeRef>,
    hashes_out: &mut Vec<u64>,
    slots_out: &mut Vec<usize>,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    keys_out.clear();
    hashes_out.clear();
    slots_out.clear();
    macro_rules! extract_refs_with_slots {
        ($dict_ref:expr, $codes:expr) => {{
            let dict_ref: DictTileRef<'_> = $dict_ref;
            let dict_id = dict_cache.try_bind_ref(dict_ref, dict_registry, true, budget)?;
            let vals = &$codes.values[..num_rows];
            let all_vals_valid = dict_ref.all_values_valid();
            let mut null_slot: Option<usize> = None;
            let mut resolve_null_slot = |groups: &mut DictWorkerGroupTable,
                                         budget: &mut IngestBudget<'_>|
             -> DataFusionResult<usize> {
                match null_slot {
                    Some(s) => Ok(s),
                    None => {
                        let s = groups.try_probe_or_insert(
                            DictCodeRef::NULL,
                            NULL_KEY_HASH,
                            dict_registry,
                            budget,
                        )?;
                        null_slot = Some(s);
                        Ok(s)
                    }
                }
            };
            match $codes.validity {
                TileValidity::AllValid if all_vals_valid => {
                    for &raw in vals {
                        let code = u32::from(raw);
                        let (gk, gh, slot) = dict_cache.resolve_with_slot_ref(
                            dict_ref,
                            dict_id,
                            code,
                            groups,
                            dict_registry,
                            hasher,
                            budget,
                        )?;
                        keys_out.push(gk);
                        hashes_out.push(gh);
                        slots_out.push(slot);
                    }
                }
                TileValidity::AllValid => {
                    for &raw in vals {
                        let code = u32::from(raw);
                        if dict_ref.is_value_valid(code as usize) {
                            let (gk, gh, slot) = dict_cache.resolve_with_slot_ref(
                                dict_ref,
                                dict_id,
                                code,
                                groups,
                                dict_registry,
                                hasher,
                                budget,
                            )?;
                            keys_out.push(gk);
                            hashes_out.push(gh);
                            slots_out.push(slot);
                        } else {
                            let slot = resolve_null_slot(groups, budget)?;
                            keys_out.push(DictCodeRef::NULL);
                            hashes_out.push(NULL_KEY_HASH);
                            slots_out.push(slot);
                        }
                    }
                }
                TileValidity::AllNull => {
                    let slot = resolve_null_slot(groups, budget)?;
                    keys_out.resize(num_rows, DictCodeRef::NULL);
                    hashes_out.resize(num_rows, NULL_KEY_HASH);
                    slots_out.resize(num_rows, slot);
                }
                TileValidity::Mask(mask) => {
                    for r in 0..num_rows {
                        if mask[r] {
                            let code = u32::from(vals[r]);
                            if all_vals_valid || dict_ref.is_value_valid(code as usize) {
                                let (gk, gh, slot) = dict_cache.resolve_with_slot_ref(
                                    dict_ref,
                                    dict_id,
                                    code,
                                    groups,
                                    dict_registry,
                                    hasher,
                                    budget,
                                )?;
                                keys_out.push(gk);
                                hashes_out.push(gh);
                                slots_out.push(slot);
                            } else {
                                let slot = resolve_null_slot(groups, budget)?;
                                keys_out.push(DictCodeRef::NULL);
                                hashes_out.push(NULL_KEY_HASH);
                                slots_out.push(slot);
                            }
                        } else {
                            let slot = resolve_null_slot(groups, budget)?;
                            keys_out.push(DictCodeRef::NULL);
                            hashes_out.push(NULL_KEY_HASH);
                            slots_out.push(slot);
                        }
                    }
                }
            }
            Ok(())
        }};
    }
    match col {
        TileColumn::DictFlatU32 { dict, codes } => {
            extract_refs_with_slots!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictFlatU16 { dict, codes } => {
            extract_refs_with_slots!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictFlatU8 { dict, codes } => {
            extract_refs_with_slots!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictVarBinViewU32 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => extract_refs_with_slots!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU16 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => extract_refs_with_slots!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU8 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => extract_refs_with_slots!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        _ => Err(DataFusionError::Internal(
            "extract_tile_dict_ref_keys_with_slots called on non-dictionary column".to_owned(),
        )),
    }
}

/// Folds riders and pushes distinct pairs for a `num_rows` tile with
/// pre-extracted [`DictCodeRef`] group keys and hashes.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM, missing columns, or unsupported types.
#[expect(
    clippy::too_many_arguments,
    reason = "internal grouped tile ingest helper passing spec, columns, extracted dict keys/hashes/slots, group table, distinct streams, caches, arena, dicts, hasher, and budget"
)]
fn ingest_dict_grouped_tile_for_keys(
    spec: &FusedDistinctSpec,
    cols: &[Option<TileColumn<'_>>],
    num_rows: usize,
    row_keys: &[DictCodeRef],
    row_hashes: &[u64],
    row_slots: &mut [usize],
    slots_prepopulated: bool,
    row_any_distinct: &mut Vec<bool>,
    groups: &mut DictWorkerGroupTable,
    streams: &mut [TypedDictDistinctStream],
    distinct_dict_caches: &mut [DictCodeCache],
    str_interner: &mut BoundedStringInterner,
    arena: &mut ByteArena,
    dicts: &DictRegistry,
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    if !spec.riders.is_empty() {
        debug_assert!(slots_prepopulated);
        groups.update_riders_tile(&spec.riders, cols, &row_slots[..num_rows], num_rows)?;
    }

    let track_presence = spec.riders.is_empty();
    let multi_distinct = spec.distincts.len() > 1;
    if track_presence && multi_distinct {
        row_any_distinct.clear();
        row_any_distinct.resize(num_rows, false);
    }

    let mut total_val_hashes = 0usize;
    for (d_idx, d_spec) in spec.distincts.iter().enumerate() {
        let col = cols
            .get(d_spec.col_idx)
            .and_then(Option::as_ref)
            .ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "missing distinct column {} in fused distinct tile",
                    d_spec.col_idx
                ))
            })?;
        macro_rules! push_dict_prim_stream {
            ($stream:expr, $slice_fn:ident, $extract_fn:ident, $hash_fn:expr) => {{
                let mut stage = DictDistinctSwwcStage::from_stream($stream);
                let mut prev = None;
                let mut last_pushed = None;
                if let Some(vals) = col.$slice_fn(num_rows) {
                    if track_presence && multi_distinct {
                        row_any_distinct.fill(true);
                    }
                    for r in 0..num_rows {
                        let gk = row_keys[r];
                        let val = vals[r];
                        if prev == Some((gk, val)) {
                            continue;
                        }
                        let is_first = prev.is_none();
                        prev = Some((gk, val));
                        let vh = ($hash_fn)(val);
                        total_val_hashes = total_val_hashes.saturating_add(1);
                        if is_first {
                            stage.try_push(
                                (gk, row_hashes[r]),
                                (val, vh),
                                arena,
                                dicts,
                                $stream,
                                budget,
                            )?;
                        } else {
                            stage.try_push_skip_last(
                                (gk, row_hashes[r]),
                                (val, vh),
                                arena,
                                dicts,
                                $stream,
                                budget,
                            )?;
                        }
                        last_pushed = Some((gk, val));
                    }
                    stage.set_staged_last(last_pushed);
                } else {
                    for r in 0..num_rows {
                        if let Some(val) = col.$extract_fn(r)? {
                            if track_presence && multi_distinct {
                                row_any_distinct[r] = true;
                            }
                            let gk = row_keys[r];
                            if prev == Some((gk, val)) {
                                continue;
                            }
                            prev = Some((gk, val));
                            let vh = ($hash_fn)(val);
                            total_val_hashes = total_val_hashes.saturating_add(1);
                            stage.try_push(
                                (gk, row_hashes[r]),
                                (val, vh),
                                arena,
                                dicts,
                                $stream,
                                budget,
                            )?;
                        } else if track_presence && !multi_distinct {
                            let _ = groups.try_probe_or_insert(
                                row_keys[r],
                                row_hashes[r],
                                dicts,
                                budget,
                            )?;
                        }
                    }
                }
                stage.try_flush($stream, budget)?;
            }};
        }
        match &mut streams[d_idx] {
            TypedDictDistinctStream::I32(stream) => {
                push_dict_prim_stream!(stream, as_contiguous_i32_slice, extract_i32, |v: i32| {
                    mix_u64(u64::from(v.cast_unsigned()))
                });
            }
            TypedDictDistinctStream::I64(stream) => {
                push_dict_prim_stream!(stream, as_contiguous_i64_slice, extract_i64, |v: i64| {
                    mix_u64(v.cast_unsigned())
                });
            }
            TypedDictDistinctStream::U64(stream) => {
                push_dict_prim_stream!(stream, as_contiguous_u64_slice, extract_u64, mix_u64);
            }
            TypedDictDistinctStream::Bytes(stream) => {
                let mut stage = DictDistinctSwwcStage::from_stream(stream);
                let dict_cache = &mut distinct_dict_caches[d_idx];
                macro_rules! push_dict_distinct_bytes {
                    ($dict:expr, $codes:expr) => {{
                        dict_cache.try_bind($dict, budget)?;
                        let flat = $dict.flat();
                        let entry_hashes = $dict.entry_hashes();
                        let code_vals = &$codes.values[..num_rows];
                        let mut prev_pair: Option<(DictCodeRef, u32)> = None;
                        for r in 0..num_rows {
                            if tile_validity_is_valid($codes.validity, r) {
                                if track_presence && multi_distinct {
                                    row_any_distinct[r] = true;
                                }
                                let gk = row_keys[r];
                                let d_code = u32::from(code_vals[r]);
                                if prev_pair == Some((gk, d_code)) {
                                    continue;
                                }
                                prev_pair = Some((gk, d_code));
                                let interned = dict_cache.resolve_or_intern(
                                    flat,
                                    entry_hashes,
                                    d_code,
                                    arena,
                                    hasher,
                                    budget,
                                )?;
                                stage.try_push(
                                    (gk, row_hashes[r]),
                                    (interned, interned.hash),
                                    arena,
                                    dicts,
                                    stream,
                                    budget,
                                )?;
                            } else if track_presence && !multi_distinct {
                                let _ = groups.try_probe_or_insert(
                                    row_keys[r],
                                    row_hashes[r],
                                    dicts,
                                    budget,
                                )?;
                            }
                        }
                    }};
                }
                match col {
                    TileColumn::DictFlatU32 { dict, codes } => {
                        push_dict_distinct_bytes!(dict, codes);
                    }
                    TileColumn::DictFlatU16 { dict, codes } => {
                        push_dict_distinct_bytes!(dict, codes);
                    }
                    TileColumn::DictFlatU8 { dict, codes } => {
                        push_dict_distinct_bytes!(dict, codes);
                    }
                    _ => {
                        let mut prev_pair: Option<(DictCodeRef, ArenaStr)> = None;
                        for r in 0..num_rows {
                            if let Some(bytes) = col.extract_bytes(r)? {
                                if track_presence && multi_distinct {
                                    row_any_distinct[r] = true;
                                }
                                let gk = row_keys[r];
                                if let Some((pk, pv)) = prev_pair
                                    && pk == gk
                                    && arena.as_bytes(pv) == bytes
                                {
                                    continue;
                                }
                                let interned =
                                    str_interner.try_intern(bytes, arena, hasher, budget)?;
                                prev_pair = Some((gk, interned));
                                stage.try_push(
                                    (gk, row_hashes[r]),
                                    (interned, interned.hash),
                                    arena,
                                    dicts,
                                    stream,
                                    budget,
                                )?;
                            } else if track_presence && !multi_distinct {
                                let _ = groups.try_probe_or_insert(
                                    row_keys[r],
                                    row_hashes[r],
                                    dicts,
                                    budget,
                                )?;
                            }
                        }
                    }
                }
                stage.try_flush(stream, budget)?;
            }
        }
    }

    if track_presence && multi_distinct {
        for r in 0..num_rows {
            if !row_any_distinct[r] {
                let _ = groups.try_probe_or_insert(row_keys[r], row_hashes[r], dicts, budget)?;
            }
        }
    }
    Ok(total_val_hashes)
}

/// Fused ingestion for a dictionary-encoded string group column paired with a
/// single primitive `COUNT(DISTINCT)` column (`I32`, `I64`, or `U64`) and no
/// ordinary riders (`Q13` shape).
///
/// Indexes directly into `dict_cache` by dictionary code without materializing
/// per-row `row_keys_scratch` / `row_hashes_scratch` vectors, reuses cached
/// [`RetainedFlatDict::entry_hashes`] on first-seen codes, performs 2-register
/// `(code, val)` consecutive-run dedup before touching `ByteArena`, and records
/// group presence for `NULL` distinct values.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Internal`] on out-of-bounds dictionary codes, or
/// [`DataFusionError::Execution`] for unsupported column types.
#[expect(
    clippy::too_many_arguments,
    reason = "internal fused dict-grouped distinct helper passing group/distinct columns, dict cache, group presence table, distinct stream, arena, hasher, and memory budget"
)]
fn ingest_dict_grouped_single_prim_distinct(
    g_col: &TileColumn<'_>,
    d_col: &TileColumn<'_>,
    num_rows: usize,
    dict_cache: &mut DictCodeCache,
    groups: &mut WorkerGroupTable<FusedGroupKey>,
    stream: &mut TypedDistinctStream<FusedGroupKey>,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    macro_rules! run_dict_group {
        ($dict:expr, $codes:expr) => {{
            dict_cache.try_bind($dict, budget)?;
            let flat = $dict.flat();
            let entry_hashes = $dict.entry_hashes();
            let code_vals = &$codes.values[..num_rows];
            let mut tile_hashes = 0usize;

            match stream {
                TypedDistinctStream::I64(s) => {
                    let mut stage = DistinctSwwcStage::from_stream(s);
                    if matches!($codes.validity, TileValidity::AllValid) {
                        if let Some(vals) = d_col.as_contiguous_i64_slice(num_rows) {
                            let mut prev: Option<(u32, i64)> = None;
                            let mut last_pushed: Option<(FusedGroupKey, i64)> = None;
                            for (&raw_code, &val) in code_vals.iter().zip(vals.iter()) {
                                let code = u32::from(raw_code);
                                if prev == Some((code, val)) {
                                    #[cfg(test)]
                                    {
                                        dict_cache.dedup_skips =
                                            dict_cache.dedup_skips.saturating_add(1);
                                    }
                                    continue;
                                }
                                let is_first = prev.is_none();
                                prev = Some((code, val));
                                let interned = dict_cache.resolve_or_intern(
                                    flat,
                                    entry_hashes,
                                    code,
                                    arena,
                                    hasher,
                                    budget,
                                )?;
                                let gk = FusedGroupKey::Str(Some(interned));
                                let vh = mix_u64(val.cast_unsigned());
                                tile_hashes = tile_hashes.saturating_add(1);
                                if is_first {
                                    stage.try_push(
                                        (gk, interned.hash),
                                        (val, vh),
                                        arena,
                                        s,
                                        budget,
                                    )?;
                                } else {
                                    stage.try_push_skip_last(
                                        (gk, interned.hash),
                                        (val, vh),
                                        arena,
                                        s,
                                        budget,
                                    )?;
                                }
                                last_pushed = Some((gk, val));
                            }
                            stage.set_staged_last(last_pushed);
                            stage.try_flush(s, budget)?;
                            return Ok(tile_hashes);
                        }
                        if let Some(vals) = d_col.as_contiguous_i32_slice(num_rows) {
                            let mut prev: Option<(u32, i64)> = None;
                            let mut last_pushed: Option<(FusedGroupKey, i64)> = None;
                            for (&raw_code, &raw_val) in code_vals.iter().zip(vals.iter()) {
                                let code = u32::from(raw_code);
                                let val = i64::from(raw_val);
                                if prev == Some((code, val)) {
                                    #[cfg(test)]
                                    {
                                        dict_cache.dedup_skips =
                                            dict_cache.dedup_skips.saturating_add(1);
                                    }
                                    continue;
                                }
                                let is_first = prev.is_none();
                                prev = Some((code, val));
                                let interned = dict_cache.resolve_or_intern(
                                    flat,
                                    entry_hashes,
                                    code,
                                    arena,
                                    hasher,
                                    budget,
                                )?;
                                let gk = FusedGroupKey::Str(Some(interned));
                                let vh = mix_u64(val.cast_unsigned());
                                tile_hashes = tile_hashes.saturating_add(1);
                                if is_first {
                                    stage.try_push(
                                        (gk, interned.hash),
                                        (val, vh),
                                        arena,
                                        s,
                                        budget,
                                    )?;
                                } else {
                                    stage.try_push_skip_last(
                                        (gk, interned.hash),
                                        (val, vh),
                                        arena,
                                        s,
                                        budget,
                                    )?;
                                }
                                last_pushed = Some((gk, val));
                            }
                            stage.set_staged_last(last_pushed);
                            stage.try_flush(s, budget)?;
                            return Ok(tile_hashes);
                        }
                    }
                    // General validity / nullable distinct fallback for I64.
                    for r in 0..num_rows {
                        let (gk, gh) = match $codes.validity {
                            TileValidity::AllValid => {
                                let interned = dict_cache.resolve_or_intern(
                                    flat,
                                    entry_hashes,
                                    u32::from(code_vals[r]),
                                    arena,
                                    hasher,
                                    budget,
                                )?;
                                (FusedGroupKey::Str(Some(interned)), interned.hash)
                            }
                            TileValidity::AllNull => (FusedGroupKey::Str(None), NULL_KEY_HASH),
                            TileValidity::Mask(mask) => {
                                if mask[r] {
                                    let interned = dict_cache.resolve_or_intern(
                                        flat,
                                        entry_hashes,
                                        u32::from(code_vals[r]),
                                        arena,
                                        hasher,
                                        budget,
                                    )?;
                                    (FusedGroupKey::Str(Some(interned)), interned.hash)
                                } else {
                                    (FusedGroupKey::Str(None), NULL_KEY_HASH)
                                }
                            }
                        };
                        if let Some(val) = d_col.extract_i64(r)? {
                            let vh = mix_u64(val.cast_unsigned());
                            tile_hashes = tile_hashes.saturating_add(1);
                            stage.try_push((gk, gh), (val, vh), arena, s, budget)?;
                        } else {
                            let _ = groups.try_probe_or_insert(gk, gh, arena, budget)?;
                        }
                    }
                    stage.try_flush(s, budget)?;
                    Ok(tile_hashes)
                }
                TypedDistinctStream::I32(s) => {
                    let mut stage = DistinctSwwcStage::from_stream(s);
                    if matches!($codes.validity, TileValidity::AllValid)
                        && let Some(vals) = d_col.as_contiguous_i32_slice(num_rows)
                    {
                        let mut prev: Option<(u32, i32)> = None;
                        let mut last_pushed: Option<(FusedGroupKey, i32)> = None;
                        for (&raw_code, &val) in code_vals.iter().zip(vals.iter()) {
                            let code = u32::from(raw_code);
                            if prev == Some((code, val)) {
                                #[cfg(test)]
                                {
                                    dict_cache.dedup_skips =
                                        dict_cache.dedup_skips.saturating_add(1);
                                }
                                continue;
                            }
                            let is_first = prev.is_none();
                            prev = Some((code, val));
                            let interned = dict_cache.resolve_or_intern(
                                flat,
                                entry_hashes,
                                code,
                                arena,
                                hasher,
                                budget,
                            )?;
                            let gk = FusedGroupKey::Str(Some(interned));
                            let vh = mix_u64(u64::from(val.cast_unsigned()));
                            tile_hashes = tile_hashes.saturating_add(1);
                            if is_first {
                                stage.try_push((gk, interned.hash), (val, vh), arena, s, budget)?;
                            } else {
                                stage.try_push_skip_last(
                                    (gk, interned.hash),
                                    (val, vh),
                                    arena,
                                    s,
                                    budget,
                                )?;
                            }
                            last_pushed = Some((gk, val));
                        }
                        stage.set_staged_last(last_pushed);
                        stage.try_flush(s, budget)?;
                        return Ok(tile_hashes);
                    }
                    for r in 0..num_rows {
                        let (gk, gh) = match $codes.validity {
                            TileValidity::AllValid => {
                                let interned = dict_cache.resolve_or_intern(
                                    flat,
                                    entry_hashes,
                                    u32::from(code_vals[r]),
                                    arena,
                                    hasher,
                                    budget,
                                )?;
                                (FusedGroupKey::Str(Some(interned)), interned.hash)
                            }
                            TileValidity::AllNull => (FusedGroupKey::Str(None), NULL_KEY_HASH),
                            TileValidity::Mask(mask) => {
                                if mask[r] {
                                    let interned = dict_cache.resolve_or_intern(
                                        flat,
                                        entry_hashes,
                                        u32::from(code_vals[r]),
                                        arena,
                                        hasher,
                                        budget,
                                    )?;
                                    (FusedGroupKey::Str(Some(interned)), interned.hash)
                                } else {
                                    (FusedGroupKey::Str(None), NULL_KEY_HASH)
                                }
                            }
                        };
                        if let Some(val) = d_col.extract_i32(r)? {
                            let vh = mix_u64(u64::from(val.cast_unsigned()));
                            tile_hashes = tile_hashes.saturating_add(1);
                            stage.try_push((gk, gh), (val, vh), arena, s, budget)?;
                        } else {
                            let _ = groups.try_probe_or_insert(gk, gh, arena, budget)?;
                        }
                    }
                    stage.try_flush(s, budget)?;
                    Ok(tile_hashes)
                }
                TypedDistinctStream::U64(s) => {
                    let mut stage = DistinctSwwcStage::from_stream(s);
                    for r in 0..num_rows {
                        let (gk, gh) = match $codes.validity {
                            TileValidity::AllValid => {
                                let interned = dict_cache.resolve_or_intern(
                                    flat,
                                    entry_hashes,
                                    u32::from(code_vals[r]),
                                    arena,
                                    hasher,
                                    budget,
                                )?;
                                (FusedGroupKey::Str(Some(interned)), interned.hash)
                            }
                            TileValidity::AllNull => (FusedGroupKey::Str(None), NULL_KEY_HASH),
                            TileValidity::Mask(mask) => {
                                if mask[r] {
                                    let interned = dict_cache.resolve_or_intern(
                                        flat,
                                        entry_hashes,
                                        u32::from(code_vals[r]),
                                        arena,
                                        hasher,
                                        budget,
                                    )?;
                                    (FusedGroupKey::Str(Some(interned)), interned.hash)
                                } else {
                                    (FusedGroupKey::Str(None), NULL_KEY_HASH)
                                }
                            }
                        };
                        if let Some(val) = d_col.extract_u64(r)? {
                            let vh = mix_u64(val);
                            tile_hashes = tile_hashes.saturating_add(1);
                            stage.try_push((gk, gh), (val, vh), arena, s, budget)?;
                        } else {
                            let _ = groups.try_probe_or_insert(gk, gh, arena, budget)?;
                        }
                    }
                    stage.try_flush(s, budget)?;
                    Ok(tile_hashes)
                }
                TypedDistinctStream::Bytes(_) => Err(DataFusionError::Internal(
                    "ingest_dict_grouped_single_prim_distinct called for Bytes distinct stream"
                        .to_owned(),
                )),
            }
        }};
    }

    match g_col {
        TileColumn::DictFlatU32 { dict, codes } => run_dict_group!(dict, codes),
        TileColumn::DictFlatU16 { dict, codes } => run_dict_group!(dict, codes),
        TileColumn::DictFlatU8 { dict, codes } => run_dict_group!(dict, codes),
        _ => Err(DataFusionError::Internal(
            "ingest_dict_grouped_single_prim_distinct called on non-dictionary group column"
                .to_owned(),
        )),
    }
}

/// Ingests `num_rows` of a global string/binary distinct column into `stream`,
/// marking dictionary codes in a compact L1-resident `u64` bitmap BEFORE
/// string byte resolution, arena copy, or SWWC push (reusing cached
/// [`RetainedFlatDict::entry_hashes`] when available), and interning
/// non-dictionary fallback strings via [`BoundedStringInterner`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Internal`] on out-of-bounds dictionary codes, or
/// [`DataFusionError::Execution`] for unsupported column types.
#[expect(
    clippy::too_many_arguments,
    reason = "internal global bytes distinct helper passing column, dict cache, string interner, arena, hasher, stream, and memory budget"
)]
fn ingest_global_bytes_distinct(
    col: &TileColumn<'_>,
    num_rows: usize,
    dict_cache: &mut DictCodeCache,
    str_interner: &mut BoundedStringInterner,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    stream: &mut DistinctWorkerStream<(), ArenaStr>,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    macro_rules! ingest_dict_codes {
        ($dict_ref:expr, $codes:expr) => {{
            let dict_ref: DictTileRef<'_> = $dict_ref;
            if dict_cache.try_bind_bitmap_ref(dict_ref, budget)? {
                #[cfg(test)]
                {
                    let valid_rows = match $codes.validity {
                        TileValidity::AllValid => num_rows,
                        TileValidity::AllNull => 0,
                        TileValidity::Mask(mask) => mask[..num_rows].iter().filter(|&&v| v).count(),
                    };
                    dict_cache.dedup_skips = dict_cache.dedup_skips.saturating_add(valid_rows);
                }
                return Ok(0);
            }
            let dict_len = dict_ref.len();
            let all_values_valid = dict_ref.all_values_valid();
            let entry_hashes = dict_ref.entry_hashes();
            let mut stage = DistinctSwwcStage::from_stream(stream);
            match $codes.validity {
                TileValidity::AllValid => {
                    const CHUNK: usize = 1_024;
                    let mut new_codes = [0u32; CHUNK];
                    for chunk in $codes.values[..num_rows].chunks(CHUNK) {
                        let max_code = chunk.iter().copied().fold(0, |a, b| a.max(b));
                        if !matches!(usize::try_from(max_code), Ok(m) if m < dict_len) {
                            return Err(DataFusionError::Internal(format!(
                                "dictionary code {max_code} out of bounds for dict len={dict_len}"
                            )));
                        }
                        let mut new_len = 0usize;
                        let mut prev_code: Option<u32> = None;
                        let seen = &mut dict_cache.seen_bits;
                        for &raw_code in chunk {
                            let code_u32 = u32::from(raw_code);
                            if prev_code == Some(code_u32) {
                                continue;
                            }
                            prev_code = Some(code_u32);
                            let code = code_u32 as usize;
                            let word = code >> 6;
                            let bit = 1u64 << (code & 63);
                            let prev = seen[word];
                            if (prev & bit) == 0 {
                                seen[word] = prev | bit;
                                new_codes[new_len] = code_u32;
                                new_len += 1;
                            }
                        }
                        #[cfg(test)]
                        {
                            dict_cache.dedup_skips = dict_cache
                                .dedup_skips
                                .saturating_add(chunk.len().saturating_sub(new_len));
                        }
                        for &code in &new_codes[..new_len] {
                            let idx = code as usize;
                            if !all_values_valid && !dict_ref.is_value_valid(idx) {
                                continue;
                            }
                            let bytes = dict_ref.get_bytes(code).ok_or_else(|| {
                                DataFusionError::Internal(format!(
                                    "dictionary code {code} out of bounds for dict len={dict_len}"
                                ))
                            })?;
                            let interned =
                                if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
                                    try_intern_bytes_with_hash(arena, bytes, h, budget)?
                                } else {
                                    try_intern_bytes(arena, bytes, hasher, budget)?
                                };
                            stage.try_push(
                                ((), 0),
                                (interned, interned.hash),
                                arena,
                                stream,
                                budget,
                            )?;
                        }
                    }
                }
                TileValidity::AllNull => {}
                TileValidity::Mask(mask) => {
                    let mut prev_code: Option<u32> = None;
                    for r in 0..num_rows {
                        if mask[r] {
                            let code = u32::from($codes.values[r]);
                            if prev_code == Some(code) {
                                #[cfg(test)]
                                {
                                    dict_cache.dedup_skips =
                                        dict_cache.dedup_skips.saturating_add(1);
                                }
                                continue;
                            }
                            prev_code = Some(code);
                            let idx = usize::try_from(code).map_err(|_| {
                                DataFusionError::Internal(format!(
                                    "dictionary code {code} exceeds usize for dict len={dict_len}"
                                ))
                            })?;
                            if idx >= dict_len {
                                return Err(DataFusionError::Internal(format!(
                                    "dictionary code {code} out of bounds for dict len={dict_len}"
                                )));
                            }
                            let word = idx >> 6;
                            let bit = 1u64 << (idx & 63);
                            let prev = dict_cache.seen_bits[word];
                            if (prev & bit) == 0 {
                                dict_cache.seen_bits[word] = prev | bit;
                                if !all_values_valid && !dict_ref.is_value_valid(idx) {
                                    continue;
                                }
                                let bytes = dict_ref.get_bytes(code).ok_or_else(|| {
                                    DataFusionError::Internal(format!(
                                        "dictionary code {code} out of bounds for dict len={dict_len}"
                                    ))
                                })?;
                                let interned = if let Some(h) =
                                    entry_hashes.and_then(|hs| hs.get(idx).copied())
                                {
                                    try_intern_bytes_with_hash(arena, bytes, h, budget)?
                                } else {
                                    try_intern_bytes(arena, bytes, hasher, budget)?
                                };
                                stage.try_push(
                                    ((), 0),
                                    (interned, interned.hash),
                                    arena,
                                    stream,
                                    budget,
                                )?;
                            } else {
                                #[cfg(test)]
                                {
                                    dict_cache.dedup_skips =
                                        dict_cache.dedup_skips.saturating_add(1);
                                }
                            }
                        }
                    }
                }
            }
            stage.try_flush(stream, budget)?;
            return Ok(num_rows);
        }};
    }

    match col {
        TileColumn::DictFlatU32 { dict, codes } => {
            ingest_dict_codes!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictFlatU16 { dict, codes } => {
            ingest_dict_codes!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictFlatU8 { dict, codes } => {
            ingest_dict_codes!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictVarBinViewU32 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => ingest_dict_codes!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU16 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => ingest_dict_codes!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU8 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => ingest_dict_codes!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        _ => {
            let mut stage = DistinctSwwcStage::from_stream(stream);
            let mut prev_interned: Option<ArenaStr> = None;
            for r in 0..num_rows {
                if let Some(bytes) = col.extract_bytes(r)? {
                    if let Some(prev) = prev_interned
                        && arena.as_bytes(prev) == bytes
                    {
                        continue;
                    }
                    let interned = str_interner.try_intern(bytes, arena, hasher, budget)?;
                    prev_interned = Some(interned);
                    stage.try_push(((), 0), (interned, interned.hash), arena, stream, budget)?;
                }
            }
            stage.try_flush(stream, budget)?;
            Ok(num_rows)
        }
    }
}

/// Ingests `num_rows` of a grouped string/binary distinct column into `stream`,
/// caching `(ArenaStr, hash)` per dictionary code via [`DictCodeCache`] and
/// interning non-dictionary fallback strings via [`BoundedStringInterner`] so
/// repeated strings copy at most once into `arena`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Internal`] on out-of-bounds dictionary codes, or
/// [`DataFusionError::Execution`] for unsupported column types.
#[expect(
    clippy::too_many_arguments,
    reason = "internal tile ingestion helper passing borrowed keys, hashes, dict cache, string interner, arena, optional presence trackers, and memory budget"
)]
fn ingest_grouped_bytes_distinct<K: MergeGroupKey>(
    col: &TileColumn<'_>,
    num_rows: usize,
    row_keys: &[K],
    row_hashes: &[u64],
    dict_cache: &mut DictCodeCache,
    str_interner: &mut BoundedStringInterner,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    stream: &mut DistinctWorkerStream<K, ArenaStr>,
    mut single_null_groups: Option<&mut WorkerGroupTable<K>>,
    mut multi_any_distinct: Option<&mut [bool]>,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    macro_rules! ingest_dict_codes {
        ($dict_ref:expr, $codes:expr) => {{
            let dict_ref: DictTileRef<'_> = $dict_ref;
            dict_cache.try_bind_ref_with_slots(dict_ref, false, budget)?;
            let mut stage = DistinctSwwcStage::from_stream(stream);
            match $codes.validity {
                TileValidity::AllValid => {
                    for r in 0..num_rows {
                        if let Some(interned) = dict_cache.resolve_or_intern_ref(
                            dict_ref,
                            u32::from($codes.values[r]),
                            arena,
                            hasher,
                            budget,
                        )? {
                            stage.try_push(
                                (row_keys[r], row_hashes[r]),
                                (interned, interned.hash),
                                arena,
                                stream,
                                budget,
                            )?;
                            if let Some(mask_out) = multi_any_distinct.as_deref_mut() {
                                mask_out[r] = true;
                            }
                        } else if let Some(groups) = single_null_groups.as_deref_mut() {
                            let _ = groups.try_probe_or_insert(
                                row_keys[r],
                                row_hashes[r],
                                arena,
                                budget,
                            )?;
                        }
                    }
                }
                TileValidity::AllNull => {
                    if let Some(groups) = single_null_groups.as_deref_mut() {
                        for r in 0..num_rows {
                            let _ = groups.try_probe_or_insert(
                                row_keys[r],
                                row_hashes[r],
                                arena,
                                budget,
                            )?;
                        }
                    }
                }
                TileValidity::Mask(mask) => {
                    for r in 0..num_rows {
                        if mask[r]
                            && let Some(interned) = dict_cache.resolve_or_intern_ref(
                                dict_ref,
                                u32::from($codes.values[r]),
                                arena,
                                hasher,
                                budget,
                            )?
                        {
                            stage.try_push(
                                (row_keys[r], row_hashes[r]),
                                (interned, interned.hash),
                                arena,
                                stream,
                                budget,
                            )?;
                            if let Some(mask_out) = multi_any_distinct.as_deref_mut() {
                                mask_out[r] = true;
                            }
                        } else if let Some(groups) = single_null_groups.as_deref_mut() {
                            let _ = groups.try_probe_or_insert(
                                row_keys[r],
                                row_hashes[r],
                                arena,
                                budget,
                            )?;
                        }
                    }
                }
            }
            stage.try_flush(stream, budget)?;
            return Ok(());
        }};
    }

    match col {
        TileColumn::DictFlatU32 { dict, codes } => {
            ingest_dict_codes!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictFlatU16 { dict, codes } => {
            ingest_dict_codes!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictFlatU8 { dict, codes } => {
            ingest_dict_codes!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictVarBinViewU32 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => ingest_dict_codes!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU16 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => ingest_dict_codes!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU8 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => ingest_dict_codes!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        _ => {
            let mut stage = DistinctSwwcStage::from_stream(stream);
            for r in 0..num_rows {
                if let Some(bytes) = col.extract_bytes(r)? {
                    let interned = str_interner.try_intern(bytes, arena, hasher, budget)?;
                    stage.try_push(
                        (row_keys[r], row_hashes[r]),
                        (interned, interned.hash),
                        arena,
                        stream,
                        budget,
                    )?;
                    if let Some(mask_out) = multi_any_distinct.as_deref_mut() {
                        mask_out[r] = true;
                    }
                } else if let Some(groups) = single_null_groups.as_deref_mut() {
                    let _ =
                        groups.try_probe_or_insert(row_keys[r], row_hashes[r], arena, budget)?;
                }
            }
            stage.try_flush(stream, budget)?;
            Ok(())
        }
    }
}

/// Converts a borrowed [`FusedGroupKey`] into an [`OwnedGroupKey`].
#[cfg(test)]
fn own_group_key(key: FusedGroupKey, arena: &ByteArena) -> OwnedGroupKey {
    match key {
        FusedGroupKey::Empty => OwnedGroupKey::Empty,
        FusedGroupKey::Int64(v) => OwnedGroupKey::Int64(v),
        FusedGroupKey::UInt64(v) => OwnedGroupKey::UInt64(v),
        FusedGroupKey::Str(s) => OwnedGroupKey::Bytes(s.map(|h| arena.as_bytes(h).to_vec())),
    }
}

/// Interns an [`OwnedGroupKey`] into `arena` as a [`FusedGroupKey`].
#[cfg(test)]
fn intern_owned_group_key(
    key: &OwnedGroupKey,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
) -> DataFusionResult<FusedGroupKey> {
    match key {
        OwnedGroupKey::Empty => Ok(FusedGroupKey::Empty),
        OwnedGroupKey::Int64(v) => Ok(FusedGroupKey::Int64(*v)),
        OwnedGroupKey::UInt64(v) => Ok(FusedGroupKey::UInt64(*v)),
        OwnedGroupKey::Bytes(Some(b)) => Ok(FusedGroupKey::Str(Some(arena.push_bytes(b, hasher)?))),
        OwnedGroupKey::Bytes(None) => Ok(FusedGroupKey::Str(None)),
    }
}

/// Extracts row `r` from a group-key Arrow array (including dictionary-encoded
/// arrays) into a [`FusedGroupKey`], pre-admitting any arena growth via `budget`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if arena growth exceeds the
/// query memory pool, or [`DataFusionError::Execution`] for unsupported types.
fn extract_group_key(
    array: &dyn Array,
    row: usize,
    str_interner: &mut BoundedStringInterner,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<FusedGroupKey> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        return extract_dict_group_key(array, row, str_interner, arena, hasher, budget);
    }
    if array.is_null(row) {
        return Ok(match array.data_type() {
            DataType::UInt64 => FusedGroupKey::UInt64(None),
            DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView => FusedGroupKey::Str(None),
            _ => FusedGroupKey::Int64(None),
        });
    }
    if let Some(bytes) = extract_bytes_value(array, row)? {
        let interned = str_interner.try_intern(bytes, arena, hasher, budget)?;
        return Ok(FusedGroupKey::Str(Some(interned)));
    }
    if matches!(array.data_type(), DataType::UInt64)
        && let Some(u) = extract_u64_value(array, row)?
    {
        return Ok(FusedGroupKey::UInt64(Some(u)));
    }
    if let Some(i) = extract_i64_value(array, row)? {
        return Ok(FusedGroupKey::Int64(Some(i)));
    }
    Err(DataFusionError::Execution(format!(
        "unsupported fused distinct group key type: {:?}",
        array.data_type()
    )))
}

/// Resolves a dictionary-encoded group key at `row` into its underlying value.
fn extract_dict_group_key(
    array: &dyn Array,
    row: usize,
    str_interner: &mut BoundedStringInterner,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<FusedGroupKey> {
    let (values, val_idx) = resolve_arrow_dict_entry(array, row)?;
    match val_idx {
        Some(idx) => extract_group_key(values, idx, str_interner, arena, hasher, budget),
        None => Ok(match values.data_type() {
            DataType::UInt64 => FusedGroupKey::UInt64(None),
            DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView => FusedGroupKey::Str(None),
            _ => FusedGroupKey::Int64(None),
        }),
    }
}

/// Extracts a non-null `i32` value from `array` at `row`, unwrapping dictionary
/// encoding when present.
fn extract_i32_value(array: &dyn Array, row: usize) -> DataFusionResult<Option<i32>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_i32_value(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let val = match array.data_type() {
        DataType::Int8 => i32::from(downcast::<Int8Array>(array)?.value(row)),
        DataType::Int16 => i32::from(downcast::<Int16Array>(array)?.value(row)),
        DataType::Int32 => downcast::<Int32Array>(array)?.value(row),
        DataType::UInt8 => i32::from(downcast::<UInt8Array>(array)?.value(row)),
        DataType::UInt16 => i32::from(downcast::<UInt16Array>(array)?.value(row)),
        DataType::Date32 => downcast::<Date32Array>(array)?.value(row),
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported i32 distinct value type: {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Extracts a non-null `i64` value from `array` at `row`, unwrapping dictionary
/// encoding when present.
fn extract_i64_value(array: &dyn Array, row: usize) -> DataFusionResult<Option<i64>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_i64_value(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let val = match array.data_type() {
        DataType::Int8 => i64::from(downcast::<Int8Array>(array)?.value(row)),
        DataType::Int16 => i64::from(downcast::<Int16Array>(array)?.value(row)),
        DataType::Int32 => i64::from(downcast::<Int32Array>(array)?.value(row)),
        DataType::Int64 => downcast::<Int64Array>(array)?.value(row),
        DataType::UInt8 => i64::from(downcast::<UInt8Array>(array)?.value(row)),
        DataType::UInt16 => i64::from(downcast::<UInt16Array>(array)?.value(row)),
        DataType::UInt32 => i64::from(downcast::<UInt32Array>(array)?.value(row)),
        DataType::Date32 => i64::from(downcast::<Date32Array>(array)?.value(row)),
        DataType::Date64 => downcast::<Date64Array>(array)?.value(row),
        DataType::Timestamp(TimeUnit::Second, _) => {
            downcast::<TimestampSecondArray>(array)?.value(row)
        }
        DataType::Timestamp(TimeUnit::Millisecond, _) => {
            downcast::<TimestampMillisecondArray>(array)?.value(row)
        }
        DataType::Timestamp(TimeUnit::Microsecond, _) => {
            downcast::<TimestampMicrosecondArray>(array)?.value(row)
        }
        DataType::Timestamp(TimeUnit::Nanosecond, _) => {
            downcast::<TimestampNanosecondArray>(array)?.value(row)
        }
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported i64 value type: {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Extracts a non-null `u64` value from `array` at `row`, unwrapping dictionary
/// encoding when present.
fn extract_u64_value(array: &dyn Array, row: usize) -> DataFusionResult<Option<u64>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_u64_value(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let val = match array.data_type() {
        DataType::UInt8 => u64::from(downcast::<UInt8Array>(array)?.value(row)),
        DataType::UInt16 => u64::from(downcast::<UInt16Array>(array)?.value(row)),
        DataType::UInt32 => u64::from(downcast::<UInt32Array>(array)?.value(row)),
        DataType::UInt64 => downcast::<UInt64Array>(array)?.value(row),
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported u64 value type: {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Extracts a non-null `f64` value from `array` at `row` (supporting integer and
/// floating-point numeric types).
fn extract_f64_value(array: &dyn Array, row: usize) -> DataFusionResult<Option<f64>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_f64_value(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let val = match array.data_type() {
        DataType::Int8 => f64::from(downcast::<Int8Array>(array)?.value(row)),
        DataType::Int16 => f64::from(downcast::<Int16Array>(array)?.value(row)),
        DataType::Int32 => f64::from(downcast::<Int32Array>(array)?.value(row)),
        DataType::Int64 => downcast::<Int64Array>(array)?.value(row) as f64,
        DataType::UInt8 => f64::from(downcast::<UInt8Array>(array)?.value(row)),
        DataType::UInt16 => f64::from(downcast::<UInt16Array>(array)?.value(row)),
        DataType::UInt32 => f64::from(downcast::<UInt32Array>(array)?.value(row)),
        DataType::UInt64 => downcast::<UInt64Array>(array)?.value(row) as f64,
        DataType::Float32 => f64::from(downcast::<Float32Array>(array)?.value(row)),
        DataType::Float64 => downcast::<Float64Array>(array)?.value(row),
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported numeric rider type: {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Extracts a non-null byte slice from string/binary/dictionary arrays at `row`.
fn extract_bytes_value(array: &dyn Array, row: usize) -> DataFusionResult<Option<&[u8]>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_bytes_value(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let bytes = match array.data_type() {
        DataType::Utf8 => downcast::<StringArray>(array)?.value(row).as_bytes(),
        DataType::LargeUtf8 => downcast::<LargeStringArray>(array)?.value(row).as_bytes(),
        DataType::Utf8View => downcast::<StringViewArray>(array)?.value(row).as_bytes(),
        DataType::Binary => downcast::<BinaryArray>(array)?.value(row),
        DataType::LargeBinary => downcast::<LargeBinaryArray>(array)?.value(row),
        DataType::BinaryView => downcast::<BinaryViewArray>(array)?.value(row),
        _ => return Ok(None),
    };
    Ok(Some(bytes))
}

/// Folds one selected row's contribution for `rider_spec` directly in-place
/// into `state` from a slice of aligned [`TileColumn`]s.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if a rider column is missing or its
/// state variant mismatches `rider_spec`, or [`DataFusionError::Execution`] on
/// unsupported column types.
fn update_rider_from_tile_col(
    state: &mut RiderState,
    cols: &[Option<TileColumn<'_>>],
    row: usize,
    rider_spec: &RiderColSpec,
) -> DataFusionResult<()> {
    let get_col = |label: &str| -> DataFusionResult<&TileColumn<'_>> {
        let col_idx = rider_spec
            .col_idx
            .ok_or_else(|| DataFusionError::Internal(format!("{label} rider missing col_idx")))?;
        cols.get(col_idx).and_then(Option::as_ref).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "missing rider column {col_idx} in fused distinct tile"
            ))
        })
    };
    match (&rider_spec.kind, state) {
        (RiderKind::CountStar, RiderState::Count(dst)) => {
            *dst = dst.wrapping_add(1);
        }
        (RiderKind::Count { .. }, RiderState::Count(dst)) => {
            let col = get_col("COUNT(col)")?;
            if !col.is_null(row) {
                *dst = dst.wrapping_add(1);
            }
        }
        (RiderKind::Sum { .. }, RiderState::SumI64 { sum, has_value }) => {
            let col = get_col("SUM(col)")?;
            if let Some(v) = col.extract_i64(row)? {
                *sum = sum.wrapping_add(v);
                *has_value = true;
            }
        }
        (RiderKind::Sum { .. }, RiderState::SumU64 { sum, has_value }) => {
            let col = get_col("SUM(col)")?;
            if let Some(v) = col.extract_u64(row)? {
                *sum = sum.wrapping_add(v);
                *has_value = true;
            }
        }
        (RiderKind::Sum { .. }, RiderState::SumF64 { sum, has_value }) => {
            let col = get_col("SUM(col)")?;
            if let Some(v) = col.extract_f64(row)? {
                *sum += v;
                *has_value = true;
            }
        }
        (RiderKind::Avg { .. }, RiderState::Avg { sum, count }) => {
            let col = get_col("AVG(col)")?;
            if let Some(v) = col.extract_f64(row)? {
                *sum += v;
                *count = count.saturating_add(1);
            }
        }
        (RiderKind::Min { .. }, RiderState::MinI64 { value, has_value }) => {
            let col = get_col("MIN(col)")?;
            if let Some(v) = col.extract_i64(row)? {
                if !*has_value || v < *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Min { .. }, RiderState::MinU64 { value, has_value }) => {
            let col = get_col("MIN(col)")?;
            if let Some(v) = col.extract_u64(row)? {
                if !*has_value || v < *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Min { .. }, RiderState::MinF64 { value, has_value }) => {
            let col = get_col("MIN(col)")?;
            if let Some(v) = col.extract_f64(row)? {
                if !*has_value || v.total_cmp(value) == std::cmp::Ordering::Less {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Max { .. }, RiderState::MaxI64 { value, has_value }) => {
            let col = get_col("MAX(col)")?;
            if let Some(v) = col.extract_i64(row)? {
                if !*has_value || v > *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Max { .. }, RiderState::MaxU64 { value, has_value }) => {
            let col = get_col("MAX(col)")?;
            if let Some(v) = col.extract_u64(row)? {
                if !*has_value || v > *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Max { .. }, RiderState::MaxF64 { value, has_value }) => {
            let col = get_col("MAX(col)")?;
            if let Some(v) = col.extract_f64(row)? {
                if !*has_value || v.total_cmp(value) == std::cmp::Ordering::Greater {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (kind, other) => {
            return Err(DataFusionError::Internal(format!(
                "mismatched rider kind {kind:?} and state {other:?}"
            )));
        }
    }
    Ok(())
}

/// Downcasts an Arrow array with a typed [`DataFusionError::Internal`] on mismatch.
fn downcast<T: Array + 'static>(array: &dyn Array) -> DataFusionResult<&T> {
    array.as_any().downcast_ref::<T>().ok_or_else(|| {
        DataFusionError::Internal(format!(
            "unexpected Arrow array representation for {:?}",
            array.data_type()
        ))
    })
}

/// Returns a conservative upper bound on Arrow `GenericBytesViewBuilder` data
/// block allocations for `out_of_line` bytes (strings/binary `> 12` bytes).
///
/// Arrow's `GenericBytesViewBuilder` starts at 8 KiB and doubles geometrically
/// (`16 KiB`, `32 KiB`, ...) on each new block, so total block capacity is
/// bounded by `2 * next_power_of_two(out_of_line).max(16 KiB)`.
#[inline]
fn estimate_view_data_block_bytes(out_of_line: usize) -> usize {
    if out_of_line == 0 {
        return 0;
    }
    let min_block = 16 * 1024;
    let rounded = out_of_line
        .checked_next_power_of_two()
        .unwrap_or(usize::MAX)
        .max(min_block);
    rounded.saturating_mul(2)
}

/// Sums string/binary group-key byte lengths across `groups`, polling `cancel`
/// every 4,096 groups.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation.
fn sum_group_str_payload_bytes(
    arena: &ByteArena,
    groups: &[MergedGroup<FusedGroupKey>],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<usize> {
    let mut payload = 0usize;
    for (i, g) in groups.iter().enumerate() {
        if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if let FusedGroupKey::Str(Some(s)) = g.key {
            payload = payload.saturating_add(arena.as_bytes(s).len());
        }
    }
    Ok(payload)
}

/// Estimates output Arrow builder memory required by [`emit_merged_batch`] so
/// output construction overlap with live `groups` and `arena` is strictly
/// pre-admitted against `memory_pool` before allocating pre-sized Arrow
/// builders, polling `cancel` every 4,096 groups.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation.
fn estimate_merged_batch_bytes(
    spec: &FusedDistinctSpec,
    mode: AggregateOutputMode,
    arena: &ByteArena,
    groups: &[MergedGroup<FusedGroupKey>],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<usize> {
    let n = groups.len();
    if n == 0 {
        return Ok(0);
    }
    let bitmap_bytes = n.div_ceil(8);
    let mut total = 0usize;

    if let Some((_, ref group_dt)) = spec.group_col {
        let logical_dt = match group_dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
            other => other,
        };
        let key_bytes = match logical_dt {
            DataType::Utf8 | DataType::Binary => {
                let payload = sum_group_str_payload_bytes(arena, groups, cancel)?;
                let offsets = n.saturating_add(1).saturating_mul(size_of::<i32>());
                payload.saturating_add(offsets).saturating_add(bitmap_bytes)
            }
            DataType::LargeUtf8 | DataType::LargeBinary => {
                let payload = sum_group_str_payload_bytes(arena, groups, cancel)?;
                let offsets = n.saturating_add(1).saturating_mul(size_of::<i64>());
                payload.saturating_add(offsets).saturating_add(bitmap_bytes)
            }
            DataType::Utf8View | DataType::BinaryView => {
                let mut out_of_line = 0usize;
                for (i, g) in groups.iter().enumerate() {
                    if i.is_multiple_of(4_096)
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    if let FusedGroupKey::Str(Some(s)) = g.key {
                        let len = arena.as_bytes(s).len();
                        if len > 12 {
                            out_of_line = out_of_line.saturating_add(len);
                        }
                    }
                }
                let views = n.saturating_mul(size_of::<u128>());
                let data_bufs = estimate_view_data_block_bytes(out_of_line);
                views.saturating_add(data_bufs).saturating_add(bitmap_bytes)
            }
            _ => n
                .saturating_mul(size_of::<i64>())
                .saturating_add(bitmap_bytes),
        };
        total = total.saturating_add(key_bytes);
    }

    for (d_idx, d_spec) in spec.distincts.iter().enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if mode.is_partial() {
            let item_dt = match &d_spec.data_type {
                DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
                other => other,
            };
            let list_offsets = n.saturating_add(1).saturating_mul(size_of::<i32>());
            let mut total_items = 0usize;
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                total_items = total_items.saturating_add(g.distinct_values[d_idx].len());
            }
            let item_bitmap = total_items.div_ceil(8);
            let item_bytes = match item_dt {
                DataType::Utf8 | DataType::Binary | DataType::LargeUtf8 | DataType::LargeBinary => {
                    let mut payload = 0usize;
                    for (i, g) in groups.iter().enumerate() {
                        if i.is_multiple_of(4_096)
                            && cancel.is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        for s in &g.distinct_values[d_idx] {
                            payload = payload.saturating_add(s.extra_heap_bytes());
                        }
                    }
                    let offset_width =
                        if matches!(item_dt, DataType::LargeUtf8 | DataType::LargeBinary) {
                            size_of::<i64>()
                        } else {
                            size_of::<i32>()
                        };
                    let offsets = total_items.saturating_add(1).saturating_mul(offset_width);
                    payload.saturating_add(offsets).saturating_add(item_bitmap)
                }
                DataType::Utf8View | DataType::BinaryView => {
                    let mut out_of_line = 0usize;
                    for (i, g) in groups.iter().enumerate() {
                        if i.is_multiple_of(4_096)
                            && cancel.is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        for s in &g.distinct_values[d_idx] {
                            let len = s.extra_heap_bytes();
                            if len > 12 {
                                out_of_line = out_of_line.saturating_add(len);
                            }
                        }
                    }
                    let views = total_items.saturating_mul(size_of::<u128>());
                    let data_bufs = estimate_view_data_block_bytes(out_of_line);
                    views.saturating_add(data_bufs).saturating_add(item_bitmap)
                }
                _ => total_items
                    .saturating_mul(size_of::<u64>())
                    .saturating_add(item_bitmap),
            };
            total = total
                .saturating_add(list_offsets)
                .saturating_add(bitmap_bytes)
                .saturating_add(item_bytes);
        } else {
            total = total.saturating_add(n.saturating_mul(size_of::<i64>()));
        }
    }

    for rider_spec in &spec.riders {
        let col_bytes = match (&rider_spec.kind, mode.is_partial()) {
            (RiderKind::Avg { .. }, true) => n
                .saturating_mul(size_of::<u64>().saturating_add(size_of::<f64>()))
                .saturating_add(bitmap_bytes.saturating_mul(2)),
            _ => n
                .saturating_mul(size_of::<i64>())
                .saturating_add(bitmap_bytes),
        };
        total = total.saturating_add(col_bytes);
    }

    Ok(total)
}

/// Emits one Arrow [`RecordBatch`] from merged groups in either `Single`/`Final`
/// or `Partial` mode, pre-admitting output Arrow builder buffers against
/// `memory_pool` before allocating while `groups` and `arena` remain live, and
/// returning the live output [`FusedReservation`] reconciled to
/// `batch.get_array_memory_size()`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving output buffers
/// exceeds `memory_pool`, or a [`DataFusionError`] on UTF-8 / Arrow errors.
/// Sums total byte payload length across all non-null [`DictCodeRef`] group
/// keys, polling `cancel` every 4,096 groups.
fn sum_dict_group_str_payload_bytes(
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<usize> {
    let mut total = 0usize;
    for (i, g) in groups.iter().enumerate() {
        if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if !g.key.is_null() {
            total = total.saturating_add(dicts.get_bytes(g.key).len());
        }
    }
    Ok(total)
}

/// Estimates Arrow output batch memory bytes for [`DictMergedGroup`] rows so
/// [`emit_dict_merged_batch`] can pre-admit output buffers before building.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation.
fn estimate_dict_merged_batch_bytes(
    spec: &FusedDistinctSpec,
    mode: AggregateOutputMode,
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<usize> {
    let n = groups.len();
    if n == 0 {
        return Ok(0);
    }
    let bitmap_bytes = n.div_ceil(8);
    let mut total = 0usize;

    if let Some((_, ref group_dt)) = spec.group_col {
        let logical_dt = match group_dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
            other => other,
        };
        let key_bytes = match logical_dt {
            DataType::Utf8 | DataType::Binary => {
                let payload = sum_dict_group_str_payload_bytes(dicts, groups, cancel)?;
                let offsets = n.saturating_add(1).saturating_mul(size_of::<i32>());
                payload.saturating_add(offsets).saturating_add(bitmap_bytes)
            }
            DataType::LargeUtf8 | DataType::LargeBinary => {
                let payload = sum_dict_group_str_payload_bytes(dicts, groups, cancel)?;
                let offsets = n.saturating_add(1).saturating_mul(size_of::<i64>());
                payload.saturating_add(offsets).saturating_add(bitmap_bytes)
            }
            DataType::Utf8View | DataType::BinaryView => {
                let mut out_of_line = 0usize;
                for (i, g) in groups.iter().enumerate() {
                    if i.is_multiple_of(4_096)
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    if !g.key.is_null() {
                        let len = dicts.get_bytes(g.key).len();
                        if len > 12 {
                            out_of_line = out_of_line.saturating_add(len);
                        }
                    }
                }
                let views = n.saturating_mul(size_of::<u128>());
                let data_bufs = estimate_view_data_block_bytes(out_of_line);
                views.saturating_add(data_bufs).saturating_add(bitmap_bytes)
            }
            _ => n
                .saturating_mul(size_of::<i64>())
                .saturating_add(bitmap_bytes),
        };
        total = total.saturating_add(key_bytes);
    }

    for (d_idx, d_spec) in spec.distincts.iter().enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if mode.is_partial() {
            let item_dt = match &d_spec.data_type {
                DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
                other => other,
            };
            let mut total_items = 0usize;
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                total_items = total_items.saturating_add(g.distinct_values[d_idx].len());
            }
            let list_offsets = n.saturating_add(1).saturating_mul(size_of::<i32>());
            let items_bytes = match item_dt {
                DataType::Utf8 | DataType::Binary => {
                    let mut payload = 0usize;
                    for g in groups {
                        for s in &g.distinct_values[d_idx] {
                            payload = payload.saturating_add(s.extra_heap_bytes());
                        }
                    }
                    payload.saturating_add(
                        total_items
                            .saturating_add(1)
                            .saturating_mul(size_of::<i32>()),
                    )
                }
                DataType::LargeUtf8 | DataType::LargeBinary => {
                    let mut payload = 0usize;
                    for g in groups {
                        for s in &g.distinct_values[d_idx] {
                            payload = payload.saturating_add(s.extra_heap_bytes());
                        }
                    }
                    payload.saturating_add(
                        total_items
                            .saturating_add(1)
                            .saturating_mul(size_of::<i64>()),
                    )
                }
                DataType::Utf8View | DataType::BinaryView => {
                    let mut out_of_line = 0usize;
                    for g in groups {
                        for s in &g.distinct_values[d_idx] {
                            let len = s.extra_heap_bytes();
                            if len > 12 {
                                out_of_line = out_of_line.saturating_add(len);
                            }
                        }
                    }
                    total_items
                        .saturating_mul(size_of::<u128>())
                        .saturating_add(estimate_view_data_block_bytes(out_of_line))
                }
                _ => total_items.saturating_mul(size_of::<i64>()),
            };
            total = total
                .saturating_add(list_offsets)
                .saturating_add(items_bytes)
                .saturating_add(bitmap_bytes);
        } else {
            total = total.saturating_add(n.saturating_mul(size_of::<i64>()));
        }
    }

    for rider_spec in &spec.riders {
        let rider_bytes = match (&rider_spec.kind, mode.is_partial()) {
            (RiderKind::Avg { .. }, true) => n
                .saturating_mul(size_of::<u64>().saturating_add(size_of::<f64>()))
                .saturating_add(bitmap_bytes.saturating_mul(2)),
            _ => n
                .saturating_mul(size_of::<i64>())
                .saturating_add(bitmap_bytes),
        };
        total = total.saturating_add(rider_bytes);
    }

    Ok(total)
}

/// Emits a finalized or `Partial` Arrow [`RecordBatch`] from
/// [`DictMergedGroup`] rows by resolving [`DictCodeRef`] group keys directly
/// from `dicts` (zero [`ByteArena`] copies).
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or a
/// [`DataFusionError`] on UTF-8 / Arrow errors.
fn emit_dict_merged_batch(
    spec: &FusedDistinctSpec,
    mode: AggregateOutputMode,
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    memory_pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let mut output_res = FusedReservation::new("FusedDistinct::emit_dict_output", memory_pool);
    let est_bytes = estimate_dict_merged_batch_bytes(spec, mode, dicts, groups, cancel)?;
    output_res.sync_exact(est_bytes)?;

    let mut fields: Vec<Field> = Vec::new();
    let mut columns: Vec<ArrayRef> = Vec::new();

    if let Some((_, ref group_dt)) = spec.group_col {
        let logical_dt = match group_dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
            other => other.clone(),
        };
        fields.push(Field::new("group_key", logical_dt.clone(), true));
        columns.push(emit_dict_group_key_column(
            &logical_dt,
            dicts,
            groups,
            cancel,
        )?);
    }

    for (d_idx, d_spec) in spec.distincts.iter().enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if mode.is_partial() {
            let item_dt = match &d_spec.data_type {
                DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
                other => other.clone(),
            };
            let list_field = Arc::new(Field::new("item", item_dt.clone(), true));
            fields.push(Field::new(
                format!("distinct_{d_idx}"),
                DataType::List(list_field),
                true,
            ));
            columns.push(emit_partial_distinct_list(&item_dt, d_idx, groups)?);
        } else {
            fields.push(Field::new(
                format!("count_distinct_{d_idx}"),
                DataType::Int64,
                false,
            ));
            let mut counts = Vec::with_capacity(groups.len());
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                counts.push(i64::try_from(g.distinct_counts[d_idx]).unwrap_or(i64::MAX));
            }
            columns.push(Arc::new(Int64Array::from(counts)));
        }
    }

    for (r_idx, rider_spec) in spec.riders.iter().enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        emit_rider_column(
            &rider_spec.kind,
            r_idx,
            mode,
            groups,
            &mut fields,
            &mut columns,
            cancel,
        )?;
    }

    let schema: SchemaRef = Arc::new(Schema::new(fields));
    let batch = RecordBatch::try_new(schema, columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    output_res.sync_exact(batch.get_array_memory_size())?;
    Ok((batch, output_res))
}

/// Emits the string/binary group key column directly from [`DictRegistry`] for
/// [`DictMergedGroup`] rows, polling `cancel` every 4,096 groups.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation, invalid UTF-8 in
/// string group keys, or an unsupported output [`DataType`].
fn emit_dict_group_key_column(
    dt: &DataType,
    dicts: &DictRegistry,
    groups: &[DictMergedGroup],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<ArrayRef> {
    let n = groups.len();
    match dt {
        DataType::Utf8 => {
            let mut builder = StringBuilder::with_capacity(
                n,
                sum_dict_group_str_payload_bytes(dicts, groups, cancel)?,
            );
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if g.key.is_null() {
                    builder.append_null();
                } else {
                    let text = std::str::from_utf8(dicts.get_bytes(g.key)).map_err(|e| {
                        DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                    })?;
                    builder.append_value(text);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::LargeUtf8 => {
            let mut builder = LargeStringBuilder::with_capacity(
                n,
                sum_dict_group_str_payload_bytes(dicts, groups, cancel)?,
            );
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if g.key.is_null() {
                    builder.append_null();
                } else {
                    let text = std::str::from_utf8(dicts.get_bytes(g.key)).map_err(|e| {
                        DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                    })?;
                    builder.append_value(text);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Utf8View => {
            let mut builder = StringViewBuilder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if g.key.is_null() {
                    builder.append_null();
                } else {
                    let text = std::str::from_utf8(dicts.get_bytes(g.key)).map_err(|e| {
                        DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                    })?;
                    builder.append_value(text);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Binary => {
            let mut builder = BinaryBuilder::with_capacity(
                n,
                sum_dict_group_str_payload_bytes(dicts, groups, cancel)?,
            );
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if g.key.is_null() {
                    builder.append_null();
                } else {
                    builder.append_value(dicts.get_bytes(g.key));
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::LargeBinary => {
            let mut builder = LargeBinaryBuilder::with_capacity(
                n,
                sum_dict_group_str_payload_bytes(dicts, groups, cancel)?,
            );
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if g.key.is_null() {
                    builder.append_null();
                } else {
                    builder.append_value(dicts.get_bytes(g.key));
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::BinaryView => {
            let mut builder = BinaryViewBuilder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if g.key.is_null() {
                    builder.append_null();
                } else {
                    builder.append_value(dicts.get_bytes(g.key));
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported dictionary group key output type: {other:?}"
        ))),
    }
}

fn emit_merged_batch(
    spec: &FusedDistinctSpec,
    mode: AggregateOutputMode,
    arena: &ByteArena,
    groups: &[MergedGroup<FusedGroupKey>],
    memory_pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let mut output_res = FusedReservation::new("FusedDistinct::emit_output", memory_pool);
    let est_bytes = estimate_merged_batch_bytes(spec, mode, arena, groups, cancel)?;
    output_res.sync_exact(est_bytes)?;

    let mut fields: Vec<Field> = Vec::new();
    let mut columns: Vec<ArrayRef> = Vec::new();

    if let Some((_, ref group_dt)) = spec.group_col {
        let logical_dt = match group_dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
            other => other.clone(),
        };
        fields.push(Field::new("group_key", logical_dt.clone(), true));
        columns.push(emit_group_key_column(&logical_dt, arena, groups, cancel)?);
    }

    for (d_idx, d_spec) in spec.distincts.iter().enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if mode.is_partial() {
            let item_dt = match &d_spec.data_type {
                DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
                other => other.clone(),
            };
            let list_field = Arc::new(Field::new("item", item_dt.clone(), true));
            fields.push(Field::new(
                format!("distinct_{d_idx}"),
                DataType::List(list_field),
                true,
            ));
            columns.push(emit_partial_distinct_list(&item_dt, d_idx, groups)?);
        } else {
            fields.push(Field::new(
                format!("count_distinct_{d_idx}"),
                DataType::Int64,
                false,
            ));
            let mut counts = Vec::with_capacity(groups.len());
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                counts.push(i64::try_from(g.distinct_counts[d_idx]).unwrap_or(i64::MAX));
            }
            columns.push(Arc::new(Int64Array::from(counts)));
        }
    }

    for (r_idx, rider_spec) in spec.riders.iter().enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        emit_rider_column(
            &rider_spec.kind,
            r_idx,
            mode,
            groups,
            &mut fields,
            &mut columns,
            cancel,
        )?;
    }

    let schema: SchemaRef = Arc::new(Schema::new(fields));
    let batch = RecordBatch::try_new(schema, columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    output_res.sync_exact(batch.get_array_memory_size())?;
    Ok((batch, output_res))
}

/// Emits the group key column for `groups` using pre-sized Arrow builders
/// matching [`estimate_merged_batch_bytes`], polling `cancel` every 4,096 groups.
fn emit_group_key_column(
    dt: &DataType,
    arena: &ByteArena,
    groups: &[MergedGroup<FusedGroupKey>],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<ArrayRef> {
    let n = groups.len();
    match dt {
        DataType::Utf8 => {
            let mut builder = StringBuilder::with_capacity(
                n,
                sum_group_str_payload_bytes(arena, groups, cancel)?,
            );
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match g.key {
                    FusedGroupKey::Str(Some(s)) => {
                        let text = std::str::from_utf8(arena.as_bytes(s)).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                    FusedGroupKey::Str(None) => builder.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched string group key {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::LargeUtf8 => {
            let mut builder = LargeStringBuilder::with_capacity(
                n,
                sum_group_str_payload_bytes(arena, groups, cancel)?,
            );
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match g.key {
                    FusedGroupKey::Str(Some(s)) => {
                        let text = std::str::from_utf8(arena.as_bytes(s)).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                    FusedGroupKey::Str(None) => builder.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched string group key {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Utf8View => {
            let mut builder = StringViewBuilder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match g.key {
                    FusedGroupKey::Str(Some(s)) => {
                        let text = std::str::from_utf8(arena.as_bytes(s)).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                    FusedGroupKey::Str(None) => builder.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched string group key {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => {
            macro_rules! build_binary_keys {
                ($builder:expr) => {{
                    let mut builder = $builder;
                    for (i, g) in groups.iter().enumerate() {
                        if i.is_multiple_of(4_096)
                            && cancel.is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        match g.key {
                            FusedGroupKey::Str(Some(s)) => builder.append_value(arena.as_bytes(s)),
                            FusedGroupKey::Str(None) => builder.append_null(),
                            other => {
                                return Err(DataFusionError::Internal(format!(
                                    "mismatched binary group key {other:?}"
                                )));
                            }
                        }
                    }
                    Ok(Arc::new(builder.finish()))
                }};
            }
            match dt {
                DataType::Binary => build_binary_keys!(BinaryBuilder::with_capacity(
                    n,
                    sum_group_str_payload_bytes(arena, groups, cancel)?
                )),
                DataType::LargeBinary => build_binary_keys!(LargeBinaryBuilder::with_capacity(
                    n,
                    sum_group_str_payload_bytes(arena, groups, cancel)?
                )),
                DataType::BinaryView => build_binary_keys!(BinaryViewBuilder::with_capacity(n)),
                _ => unreachable!("matched binary group key variants"),
            }
        }
        DataType::Int64 => {
            let mut builder = arrow::array::Int64Builder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match g.key {
                    FusedGroupKey::Int64(v) => builder.append_option(v),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched i64 group key {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Int32 => {
            let mut builder = arrow::array::Int32Builder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match g.key {
                    FusedGroupKey::Int64(v) => {
                        builder.append_option(v.map(|i| i32::try_from(i).unwrap_or(0)));
                    }
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched i32 group key {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::UInt64 => {
            let mut builder = arrow::array::UInt64Builder::with_capacity(n);
            for (i, g) in groups.iter().enumerate() {
                if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                match g.key {
                    FusedGroupKey::UInt64(v) => builder.append_option(v),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched u64 group key {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported emitted group key type: {other:?}"
        ))),
    }
}

/// Emits one `Partial` `ListArray` column holding the deduplicated distinct
/// values for `distinct_idx` per group, preserving exact admitted Arrow element
/// types (narrow integers, dates/timestamps, and string/binary view/large types).
fn emit_partial_distinct_list<G: MergedGroupView>(
    item_dt: &DataType,
    distinct_idx: usize,
    groups: &[G],
) -> DataFusionResult<ArrayRef> {
    let num_groups = groups.len();
    let total_items: usize = groups
        .iter()
        .map(|g| g.distinct_values()[distinct_idx].len())
        .sum();
    let total_payload_bytes = || -> usize {
        groups
            .iter()
            .flat_map(|g| g.distinct_values()[distinct_idx].iter())
            .map(DistinctScalar::extra_heap_bytes)
            .sum()
    };

    macro_rules! build_prim_list {
        ($arrow_ty:ty, $scalar_pat:ident, $convert:expr) => {{
            let mut builder = ListBuilder::with_capacity(
                PrimitiveArray::<$arrow_ty>::builder(total_items),
                num_groups,
            );
            for g in groups {
                for val in &g.distinct_values()[distinct_idx] {
                    let DistinctScalar::$scalar_pat(v) = val else {
                        return Err(DataFusionError::Internal(format!(
                            "expected {} distinct value for {item_dt:?}",
                            stringify!($scalar_pat)
                        )));
                    };
                    let conv = $convert(*v)?;
                    builder.values().append_value(conv);
                }
                builder.append(true);
            }
            Ok(Arc::new(builder.finish()))
        }};
    }

    macro_rules! build_ts_list {
        ($arrow_ty:ty) => {{
            let val_builder =
                PrimitiveArray::<$arrow_ty>::builder(total_items).with_data_type(item_dt.clone());
            let mut builder = ListBuilder::with_capacity(val_builder, num_groups)
                .with_field(Arc::new(Field::new("item", item_dt.clone(), true)));
            for g in groups {
                for val in &g.distinct_values()[distinct_idx] {
                    let DistinctScalar::I64(v) = val else {
                        return Err(DataFusionError::Internal(format!(
                            "expected I64 distinct value for {item_dt:?}"
                        )));
                    };
                    builder.values().append_value(*v);
                }
                builder.append(true);
            }
            Ok(Arc::new(builder.finish()))
        }};
    }

    macro_rules! build_str_list {
        ($builder:expr) => {{
            let mut builder = ListBuilder::with_capacity($builder, num_groups);
            for g in groups {
                for val in &g.distinct_values()[distinct_idx] {
                    let DistinctScalar::Bytes(b) = val else {
                        return Err(DataFusionError::Internal(format!(
                            "expected Bytes distinct value for {item_dt:?} list"
                        )));
                    };
                    let text = std::str::from_utf8(b).map_err(|e| {
                        DataFusionError::Execution(format!("invalid UTF-8 distinct value: {e}"))
                    })?;
                    builder.values().append_value(text);
                }
                builder.append(true);
            }
            Ok(Arc::new(builder.finish()))
        }};
    }

    macro_rules! build_bin_list {
        ($builder:expr) => {{
            let mut builder = ListBuilder::with_capacity($builder, num_groups);
            for g in groups {
                for val in &g.distinct_values()[distinct_idx] {
                    let DistinctScalar::Bytes(b) = val else {
                        return Err(DataFusionError::Internal(format!(
                            "expected Bytes distinct value for {item_dt:?} list"
                        )));
                    };
                    builder.values().append_value(b);
                }
                builder.append(true);
            }
            Ok(Arc::new(builder.finish()))
        }};
    }

    match item_dt {
        DataType::Utf8 => {
            build_str_list!(StringBuilder::with_capacity(
                total_items,
                total_payload_bytes()
            ))
        }
        DataType::LargeUtf8 => {
            build_str_list!(LargeStringBuilder::with_capacity(
                total_items,
                total_payload_bytes()
            ))
        }
        DataType::Utf8View => build_str_list!(StringViewBuilder::with_capacity(total_items)),
        DataType::Binary => {
            build_bin_list!(BinaryBuilder::with_capacity(
                total_items,
                total_payload_bytes()
            ))
        }
        DataType::LargeBinary => {
            build_bin_list!(LargeBinaryBuilder::with_capacity(
                total_items,
                total_payload_bytes()
            ))
        }
        DataType::BinaryView => build_bin_list!(BinaryViewBuilder::with_capacity(total_items)),
        DataType::Int8 => build_prim_list!(Int8Type, I32, |v: i32| {
            i8::try_from(v)
                .map_err(|_| DataFusionError::Internal("i8 distinct overflow".to_owned()))
        }),
        DataType::Int16 => build_prim_list!(Int16Type, I32, |v: i32| {
            i16::try_from(v)
                .map_err(|_| DataFusionError::Internal("i16 distinct overflow".to_owned()))
        }),
        DataType::Int32 => build_prim_list!(Int32Type, I32, |v: i32| Ok::<_, DataFusionError>(v)),
        DataType::UInt8 => build_prim_list!(UInt8Type, I32, |v: i32| {
            u8::try_from(v)
                .map_err(|_| DataFusionError::Internal("u8 distinct overflow".to_owned()))
        }),
        DataType::UInt16 => build_prim_list!(UInt16Type, I32, |v: i32| {
            u16::try_from(v)
                .map_err(|_| DataFusionError::Internal("u16 distinct overflow".to_owned()))
        }),
        DataType::Date32 => build_prim_list!(Date32Type, I32, |v: i32| Ok::<_, DataFusionError>(v)),
        DataType::Int64 => build_prim_list!(Int64Type, I64, |v: i64| Ok::<_, DataFusionError>(v)),
        DataType::UInt32 => build_prim_list!(UInt32Type, I64, |v: i64| {
            u32::try_from(v)
                .map_err(|_| DataFusionError::Internal("u32 distinct overflow".to_owned()))
        }),
        DataType::Date64 => build_prim_list!(Date64Type, I64, |v: i64| Ok::<_, DataFusionError>(v)),
        DataType::Timestamp(TimeUnit::Second, _) => build_ts_list!(TimestampSecondType),
        DataType::Timestamp(TimeUnit::Millisecond, _) => build_ts_list!(TimestampMillisecondType),
        DataType::Timestamp(TimeUnit::Microsecond, _) => build_ts_list!(TimestampMicrosecondType),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => build_ts_list!(TimestampNanosecondType),
        DataType::UInt64 => build_prim_list!(UInt64Type, U64, |v: u64| Ok::<_, DataFusionError>(v)),
        other => Err(DataFusionError::Execution(format!(
            "unsupported partial distinct list item type: {other:?}"
        ))),
    }
}

/// Emits one ordinary rider column (or `[count, sum]` pair for `AVG` in
/// `Partial` mode), polling `cancel` every 4,096 groups.
fn emit_rider_column<G: MergedGroupView>(
    kind: &RiderKind,
    rider_idx: usize,
    mode: AggregateOutputMode,
    groups: &[G],
    fields: &mut Vec<Field>,
    columns: &mut Vec<ArrayRef>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let poll_cancel = |i: usize| -> DataFusionResult<()> {
        if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        Ok(())
    };
    match kind {
        RiderKind::CountStar | RiderKind::Count { .. } => {
            fields.push(Field::new(
                format!("rider_{rider_idx}"),
                DataType::Int64,
                false,
            ));
            let vals: Vec<i64> = groups
                .iter()
                .enumerate()
                .map(|(i, g)| {
                    poll_cancel(i)?;
                    match g.riders()[rider_idx] {
                        RiderState::Count(c) => Ok(c),
                        ref other => Err(DataFusionError::Internal(format!(
                            "mismatched count rider state: {other:?}"
                        ))),
                    }
                })
                .collect::<DataFusionResult<_>>()?;
            columns.push(Arc::new(Int64Array::from(vals)));
        }
        RiderKind::Sum { output_type, .. } => {
            fields.push(Field::new(
                format!("rider_{rider_idx}"),
                output_type.clone(),
                true,
            ));
            match output_type {
                DataType::UInt64 => {
                    let vals: Vec<Option<u64>> = groups
                        .iter()
                        .enumerate()
                        .map(|(i, g)| {
                            poll_cancel(i)?;
                            match g.riders()[rider_idx] {
                                RiderState::SumU64 { sum, has_value } => {
                                    Ok(has_value.then_some(sum))
                                }
                                ref other => Err(DataFusionError::Internal(format!(
                                    "mismatched SumU64 state: {other:?}"
                                ))),
                            }
                        })
                        .collect::<DataFusionResult<_>>()?;
                    columns.push(Arc::new(UInt64Array::from(vals)));
                }
                DataType::Float64 => {
                    let vals: Vec<Option<f64>> = groups
                        .iter()
                        .enumerate()
                        .map(|(i, g)| {
                            poll_cancel(i)?;
                            match g.riders()[rider_idx] {
                                RiderState::SumF64 { sum, has_value } => {
                                    Ok(has_value.then_some(sum))
                                }
                                ref other => Err(DataFusionError::Internal(format!(
                                    "mismatched SumF64 state: {other:?}"
                                ))),
                            }
                        })
                        .collect::<DataFusionResult<_>>()?;
                    columns.push(Arc::new(Float64Array::from(vals)));
                }
                _ => {
                    let vals: Vec<Option<i64>> = groups
                        .iter()
                        .enumerate()
                        .map(|(i, g)| {
                            poll_cancel(i)?;
                            match g.riders()[rider_idx] {
                                RiderState::SumI64 { sum, has_value } => {
                                    Ok(has_value.then_some(sum))
                                }
                                ref other => Err(DataFusionError::Internal(format!(
                                    "mismatched SumI64 state: {other:?}"
                                ))),
                            }
                        })
                        .collect::<DataFusionResult<_>>()?;
                    columns.push(Arc::new(Int64Array::from(vals)));
                }
            }
        }
        RiderKind::Avg { .. } => {
            if mode.is_partial() {
                fields.push(Field::new(
                    format!("rider_{rider_idx}_count"),
                    DataType::UInt64,
                    true,
                ));
                fields.push(Field::new(
                    format!("rider_{rider_idx}_sum"),
                    DataType::Float64,
                    true,
                ));
                let mut counts = Vec::with_capacity(groups.len());
                let mut sums = Vec::with_capacity(groups.len());
                for (i, g) in groups.iter().enumerate() {
                    poll_cancel(i)?;
                    match g.riders()[rider_idx] {
                        RiderState::Avg { sum, count } if count > 0 => {
                            counts.push(Some(count));
                            sums.push(Some(sum));
                        }
                        RiderState::Avg { .. } => {
                            counts.push(None);
                            sums.push(None);
                        }
                        ref other => {
                            return Err(DataFusionError::Internal(format!(
                                "mismatched Avg state: {other:?}"
                            )));
                        }
                    }
                }
                columns.push(Arc::new(UInt64Array::from(counts)));
                columns.push(Arc::new(Float64Array::from(sums)));
            } else {
                fields.push(Field::new(
                    format!("rider_{rider_idx}"),
                    DataType::Float64,
                    true,
                ));
                let vals: Vec<Option<f64>> = groups
                    .iter()
                    .enumerate()
                    .map(|(i, g)| {
                        poll_cancel(i)?;
                        match g.riders()[rider_idx] {
                            RiderState::Avg { sum, count } => {
                                Ok((count > 0).then(|| sum / (count as f64)))
                            }
                            ref other => Err(DataFusionError::Internal(format!(
                                "mismatched Avg state: {other:?}"
                            ))),
                        }
                    })
                    .collect::<DataFusionResult<_>>()?;
                columns.push(Arc::new(Float64Array::from(vals)));
            }
        }
        RiderKind::Min { data_type } | RiderKind::Max { data_type } => {
            fields.push(Field::new(
                format!("rider_{rider_idx}"),
                data_type.clone(),
                true,
            ));
            columns.push(emit_numeric_minmax_column(
                data_type, rider_idx, groups, cancel,
            )?);
        }
    }
    Ok(())
}

/// Emits an exact Arrow array for a numeric or temporal `MIN`/`MAX` rider
/// column matching the admitted input [`DataType`], polling `cancel` every
/// 4,096 groups.
fn emit_numeric_minmax_column<G: MergedGroupView>(
    dt: &DataType,
    rider_idx: usize,
    groups: &[G],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<ArrayRef> {
    let idx = std::cell::Cell::new(0usize);
    let poll_cancel = || -> DataFusionResult<()> {
        let i = idx.get();
        idx.set(i.wrapping_add(1));
        if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        Ok(())
    };
    let extract_i64_opt = |g: &G| {
        poll_cancel()?;
        match g.riders()[rider_idx] {
            RiderState::MinI64 { value, has_value } | RiderState::MaxI64 { value, has_value } => {
                Ok(has_value.then_some(value))
            }
            ref other => Err(DataFusionError::Internal(format!(
                "mismatched i64 minmax state for {dt:?}: {other:?}"
            ))),
        }
    };
    let extract_u64_opt = |g: &G| {
        poll_cancel()?;
        match g.riders()[rider_idx] {
            RiderState::MinU64 { value, has_value } | RiderState::MaxU64 { value, has_value } => {
                Ok(has_value.then_some(value))
            }
            ref other => Err(DataFusionError::Internal(format!(
                "mismatched u64 minmax state for {dt:?}: {other:?}"
            ))),
        }
    };
    let extract_f64_opt = |g: &G| {
        poll_cancel()?;
        match g.riders()[rider_idx] {
            RiderState::MinF64 { value, has_value } | RiderState::MaxF64 { value, has_value } => {
                Ok(has_value.then_some(value))
            }
            ref other => Err(DataFusionError::Internal(format!(
                "mismatched f64 minmax state for {dt:?}: {other:?}"
            ))),
        }
    };

    match dt {
        DataType::Int8 => {
            let vals: Vec<Option<i8>> = groups
                .iter()
                .map(|g| {
                    extract_i64_opt(g)?
                        .map(|v| {
                            i8::try_from(v).map_err(|_| {
                                DataFusionError::Internal("i8 minmax overflow".to_owned())
                            })
                        })
                        .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int8Array::from(vals)))
        }
        DataType::Int16 => {
            let vals: Vec<Option<i16>> = groups
                .iter()
                .map(|g| {
                    extract_i64_opt(g)?
                        .map(|v| {
                            i16::try_from(v).map_err(|_| {
                                DataFusionError::Internal("i16 minmax overflow".to_owned())
                            })
                        })
                        .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int16Array::from(vals)))
        }
        DataType::Int32 => {
            let vals: Vec<Option<i32>> = groups
                .iter()
                .map(|g| {
                    extract_i64_opt(g)?
                        .map(|v| {
                            i32::try_from(v).map_err(|_| {
                                DataFusionError::Internal("i32 minmax overflow".to_owned())
                            })
                        })
                        .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int32Array::from(vals)))
        }
        DataType::Int64 => {
            let vals: Vec<Option<i64>> = groups
                .iter()
                .map(extract_i64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int64Array::from(vals)))
        }
        DataType::UInt8 => {
            let vals: Vec<Option<u8>> = groups
                .iter()
                .map(|g| {
                    extract_u64_opt(g)?
                        .map(|v| {
                            u8::try_from(v).map_err(|_| {
                                DataFusionError::Internal("u8 minmax overflow".to_owned())
                            })
                        })
                        .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt8Array::from(vals)))
        }
        DataType::UInt16 => {
            let vals: Vec<Option<u16>> = groups
                .iter()
                .map(|g| {
                    extract_u64_opt(g)?
                        .map(|v| {
                            u16::try_from(v).map_err(|_| {
                                DataFusionError::Internal("u16 minmax overflow".to_owned())
                            })
                        })
                        .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt16Array::from(vals)))
        }
        DataType::UInt32 => {
            let vals: Vec<Option<u32>> = groups
                .iter()
                .map(|g| {
                    extract_u64_opt(g)?
                        .map(|v| {
                            u32::try_from(v).map_err(|_| {
                                DataFusionError::Internal("u32 minmax overflow".to_owned())
                            })
                        })
                        .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt32Array::from(vals)))
        }
        DataType::UInt64 => {
            let vals: Vec<Option<u64>> = groups
                .iter()
                .map(extract_u64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt64Array::from(vals)))
        }
        DataType::Float32 => {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "Float32 MIN/MAX values originated from lossless f64::from(f32)"
            )]
            let vals: Vec<Option<f32>> = groups
                .iter()
                .map(|g| Ok(extract_f64_opt(g)?.map(|v| v as f32)))
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Float32Array::from(vals)))
        }
        DataType::Float64 => {
            let vals: Vec<Option<f64>> = groups
                .iter()
                .map(extract_f64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Float64Array::from(vals)))
        }
        DataType::Date32 => {
            let vals: Vec<Option<i32>> = groups
                .iter()
                .map(|g| {
                    extract_i64_opt(g)?
                        .map(|v| {
                            i32::try_from(v).map_err(|_| {
                                DataFusionError::Internal("Date32 minmax overflow".to_owned())
                            })
                        })
                        .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Date32Array::from(vals)))
        }
        DataType::Date64 => {
            let vals: Vec<Option<i64>> = groups
                .iter()
                .map(extract_i64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Date64Array::from(vals)))
        }
        DataType::Timestamp(TimeUnit::Second, tz) => {
            let vals: Vec<Option<i64>> = groups
                .iter()
                .map(extract_i64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(
                TimestampSecondArray::from(vals).with_timezone_opt(tz.clone()),
            ))
        }
        DataType::Timestamp(TimeUnit::Millisecond, tz) => {
            let vals: Vec<Option<i64>> = groups
                .iter()
                .map(extract_i64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(
                TimestampMillisecondArray::from(vals).with_timezone_opt(tz.clone()),
            ))
        }
        DataType::Timestamp(TimeUnit::Microsecond, tz) => {
            let vals: Vec<Option<i64>> = groups
                .iter()
                .map(extract_i64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(
                TimestampMicrosecondArray::from(vals).with_timezone_opt(tz.clone()),
            ))
        }
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => {
            let vals: Vec<Option<i64>> = groups
                .iter()
                .map(extract_i64_opt)
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(
                TimestampNanosecondArray::from(vals).with_timezone_opt(tz.clone()),
            ))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported numeric/temporal minmax rider type: {other:?}"
        ))),
    }
}

#[cfg(test)]
#[path = "distinct_tests.rs"]
mod tests;

#[cfg(test)]
mod wave_r4_tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool, UnboundedMemoryPool};
    use vortex::buffer::Buffer;

    use super::*;
    use crate::storage::file_cache::{FlatDict, RetainedFlatDict, UncachedFlatDictReservation};

    /// Builds an uncached [`RetainedFlatDict`] from UTF-8 dictionary strings
    /// for realistic-scale grouped distinct tests.
    fn make_wave_r4_flat_dict(entries: &[String]) -> RetainedFlatDict {
        let mut offsets = Vec::with_capacity(entries.len() + 1);
        let mut bytes = Vec::new();
        offsets.push(0u32);
        for s in entries {
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(u32::try_from(bytes.len()).expect("test dict fits in u32"));
        }
        RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
            flat: FlatDict {
                offsets: Buffer::from_iter(offsets),
                bytes,
                is_binary: false,
                is_sorted: false,
                empty_code: entries
                    .iter()
                    .position(String::is_empty)
                    .map(|p| u32::try_from(p).expect("index fits in u32")),
            },
            reservation: None,
        }))
    }

    /// Verifies Wave R4 grouped distinct single-hash scatter, sparse parallel
    /// slot-delta folding, batched [`DictMergeTable`] folding, accurate
    /// [`MergeTable`] lookup instrumentation, bounded-pool skew transfer, two
    /// distinct lanes, dictionary parallel & `Partial` (`DictLocalGroupValues`)
    /// folding, explicit first/second-scatter input counts, and exactness under
    /// deliberate pair-hash and group-hash collisions.
    #[test]
    fn test_wave_r4_grouped_distinct_single_hash_sparse_batch_fold_budget() {
        let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
        let arena = ByteArena::new();
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

        // =====================================================================
        // 1. Numeric (`Int64GroupKey`), `i64` values, EMPTY `MergeTable`,
        //    `>= DISTINCT_PARALLEL_THRESHOLD` (512,000) pairs across 4
        //    overlapping workers with uniform + hot-group skew.
        //    Exercises `scatter_typed_distinct_by_bits` general multi-chunk
        //    path and verifies single group-hash evaluation per routed record
        //    (`copy_group_hash_evals == 0`) + accurate `MergeTable` lookup count.
        // =====================================================================
        {
            reset_distinct_fold_telemetry();
            let mut p0_groups: Vec<Option<i64>> = Vec::with_capacity(256);
            let mut candidate = 0i64;
            while p0_groups.len() < 256 {
                let gk = Int64GroupKey(Some(candidate));
                if (gk.hash_key(&arena, &hasher) & ((DISTINCT_PARTITIONS - 1) as u64)) == 0 {
                    p0_groups.push(Some(candidate));
                }
                candidate += 1;
            }
            let hot_group = p0_groups[0];

            // 4 overlapping workers: each emits 500 pairs for each of 256 groups
            // (= 128,000 pairs/worker) + 8,000 extra hot-group pairs/worker
            // => 544,000 total pairs (> DISTINCT_PARALLEL_THRESHOLD = 512,000).
            let mut overlapping_chunks: DistinctPairBuckets<Int64GroupKey, i64> = Vec::new();
            let mut expected: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
            let mut total_emitted = 0usize;
            for worker in 0..4i64 {
                let mut chunk = Vec::with_capacity(136_000);
                for (gi, &g) in p0_groups.iter().enumerate() {
                    let gk = Int64GroupKey(g);
                    let gh = gk.hash_key(&arena, &hasher);
                    for r in 0..500i64 {
                        let v = (r * 7 + worker * 13 + i64::try_from(gi).expect("fits")) % 199;
                        let ph = combine_pair_hash(gh, mix_u64(v.cast_unsigned()));
                        chunk.push(DistinctPair::new(gk, v, ph));
                        expected.entry(g).or_default().insert(v);
                        total_emitted += 1;
                    }
                }
                let hot_gk = Int64GroupKey(hot_group);
                let hot_gh = hot_gk.hash_key(&arena, &hasher);
                for r in 0..8_000i64 {
                    let v = 10_000 + ((r * 11 + worker * 5) % 4_000);
                    let ph = combine_pair_hash(hot_gh, mix_u64(v.cast_unsigned()));
                    chunk.push(DistinctPair::new(hot_gk, v, ph));
                    expected.entry(hot_group).or_default().insert(v);
                    total_emitted += 1;
                }
                overlapping_chunks.push(chunk);
            }
            assert!(
                total_emitted > DISTINCT_PARALLEL_THRESHOLD,
                "must cross 512,000 parallel threshold"
            );

            let mut empty_table =
                MergeTable::<Int64GroupKey>::with_capacity(p0_groups.len(), &[], 1, false);
            let mut empty_tracked = TrackedReservation::new("wave_r4::empty_parallel", &pool);
            empty_tracked
                .sync_exact(empty_table.allocated_bytes())
                .expect("init empty_table res");
            let empty_ctx = PartitionMergeContext {
                rider_kinds: &[],
                num_distincts: 1,
                mode: AggregateOutputMode::Single,
                arena: &arena,
                hasher: &hasher,
                memory_pool: &pool,
                ingest_res: None,
                max_dedup_threads: 4,
                cancel: None,
                top_k: None,
            };
            let workers_probe = AtomicUsize::new(0);
            fold_partition_into_merge_table(
                overlapping_chunks,
                0,
                &mut empty_table,
                &empty_ctx,
                &mut empty_tracked,
                0,
                DISTINCT_PARALLEL_THRESHOLD,
                Some(&workers_probe),
            )
            .expect("empty-table parallel fold must succeed");

            let snap = snapshot_distinct_fold_telemetry();
            assert!(
                workers_probe.load(AtomicOrdering::SeqCst) > 1,
                "parallel empty-table fold must run across multiple workers"
            );
            assert_eq!(snap.routed_records, total_emitted);
            assert_eq!(
                snap.histogram_group_hash_evals, snap.routed_records,
                "every routed record must be group-hashed exactly once in histogram pass"
            );
            assert_eq!(
                snap.copy_group_hash_evals, 0,
                "copy pass must perform 0 group-hash evaluations"
            );
            assert_eq!(empty_table.post_dedup_group_reprobes(), 0);
            assert_eq!(
                empty_table.group_table_lookups(),
                p0_groups.len(),
                "empty-table parallel group-hash fold must record exactly one lookup per group"
            );

            let drained = empty_table
                .try_drain_groups(&mut empty_tracked, 0, None)
                .expect("drain empty_table");
            assert_eq!(drained.len(), p0_groups.len());
            for g in &drained {
                assert_eq!(
                    g.distinct_counts[0],
                    u64::try_from(expected[&g.key.0].len()).expect("fits")
                );
            }
            drop(drained);
            drop(empty_table);
            drop(empty_tracked);
            assert_eq!(pool.reserved(), 0);
        }

        // =====================================================================
        // 2. Single-chunk `>= 75%` heavy-hitter compaction fast path in
        //    `scatter_typed_distinct_by_bits` (`> 32,768` pairs): verifies 0
        //    group-hash evaluations during in-place compaction.
        // =====================================================================
        {
            reset_distinct_fold_telemetry();
            let mut single_chunk: Vec<DistinctPair<Int64GroupKey, i32>> =
                Vec::with_capacity(40_000);
            let hot_k = Int64GroupKey(Some(7));
            let hot_gh = hot_k.hash_key(&arena, &hasher);
            for i in 0..32_000i32 {
                single_chunk.push(DistinctPair::new(
                    hot_k,
                    i,
                    combine_pair_hash(hot_gh, mix_u64(i64::from(i).cast_unsigned())),
                ));
            }
            for i in 0..8_000i32 {
                let gk = Int64GroupKey(Some(100 + i64::from(i % 64)));
                let gh = gk.hash_key(&arena, &hasher);
                single_chunk.push(DistinctPair::new(
                    gk,
                    i,
                    combine_pair_hash(gh, mix_u64(i64::from(i).cast_unsigned())),
                ));
            }
            let mut tracked = TrackedReservation::new("wave_r4::compaction_scatter", &pool);
            let mut accounting = ScatterAccounting {
                tracked: &mut tracked,
                base_bytes: 0,
                ingest_res: None,
            };
            let spec = RadixSplitSpec {
                num_buckets: DISTINCT_SUB_BUCKETS,
                shift: DISTINCT_PARTITIONS.trailing_zeros(),
            };
            let (buckets, _bytes) = scatter_typed_distinct_by_bits(
                vec![single_chunk],
                spec,
                &arena,
                &hasher,
                &mut accounting,
                None,
            )
            .expect("single-chunk compaction scatter must succeed");
            let total_out: usize = buckets.iter().map(Vec::len).sum();
            assert_eq!(total_out, 40_000);
            let snap = snapshot_distinct_fold_telemetry();
            assert_eq!(snap.routed_records, 40_000);
            assert_eq!(snap.histogram_group_hash_evals, 40_000);
            assert_eq!(snap.copy_group_hash_evals, 0);
            drop(buckets);
            tracked.sync_exact(0).expect("release");
            assert_eq!(pool.reserved(), 0);
        }

        // =====================================================================
        // 3. Numeric (`Int64GroupKey`), `i32` values, RIDER-POPULATED
        //    `MergeTable` with 20,000 existing groups and `>= 512,000` pairs
        //    touching a sparse subset of groups across 4 parallel workers.
        //    Verifies:
        //    - `dense_slot_delta_initialized_bytes == 0`
        //    - `dense_slot_delta_scan_visits == 0`
        //    - `find_slot` accurately records real `group_table_lookups > 0`
        //    - exact distinct counts.
        // =====================================================================
        {
            reset_distinct_fold_telemetry();
            let rider_kinds = [RiderKind::CountStar];
            let existing_groups = 20_000usize;
            let mut rider_table =
                MergeTable::<Int64GroupKey>::with_capacity(existing_groups, &rider_kinds, 1, false);
            let mut rider_tracked = TrackedReservation::new("wave_r4::rider_parallel", &pool);
            rider_tracked
                .sync_exact(rider_table.allocated_bytes())
                .expect("init rider_table res");

            let mut p0_seeded: Vec<Option<i64>> = Vec::with_capacity(existing_groups);
            let mut c = 0i64;
            while p0_seeded.len() < existing_groups {
                let gk = Int64GroupKey(Some(c));
                let gh = gk.hash_key(&arena, &hasher);
                if (gh & ((DISTINCT_PARTITIONS - 1) as u64)) == 0 {
                    let _ = rider_table
                        .try_probe_or_insert(
                            gk,
                            gh,
                            &rider_kinds,
                            &arena,
                            &hasher,
                            &mut rider_tracked,
                            0,
                        )
                        .expect("seed rider group");
                    p0_seeded.push(Some(c));
                }
                c += 1;
            }
            assert_eq!(rider_table.len(), existing_groups);
            assert_eq!(rider_table.group_table_lookups(), 0);

            // Emit 520,000 pairs (> 512,000) touching only 500 of the 20,000
            // existing groups (including a hot group) across 4 worker chunks.
            let touched_groups = &p0_seeded[..500];
            let mut chunks: DistinctPairBuckets<Int64GroupKey, i32> = Vec::new();
            let mut expected: HashMap<Option<i64>, HashSet<i32>> = HashMap::new();
            let mut total_pairs = 0usize;
            for worker in 0..4i32 {
                let mut chunk = Vec::with_capacity(130_000);
                for (gi, &g) in touched_groups.iter().enumerate() {
                    let gk = Int64GroupKey(g);
                    let gh = gk.hash_key(&arena, &hasher);
                    for r in 0..250i32 {
                        let v = (r * 5 + worker * 17 + i32::try_from(gi).expect("fits")) % 113;
                        let ph = combine_pair_hash(gh, mix_u64(i64::from(v).cast_unsigned()));
                        chunk.push(DistinctPair::new(gk, v, ph));
                        expected.entry(g).or_default().insert(v);
                        total_pairs += 1;
                    }
                }
                let hot_gk = Int64GroupKey(touched_groups[0]);
                let hot_gh = hot_gk.hash_key(&arena, &hasher);
                for r in 0..5_000i32 {
                    let v = 10_000 + ((r * 3 + worker * 7) % 1_500);
                    let ph = combine_pair_hash(hot_gh, mix_u64(i64::from(v).cast_unsigned()));
                    chunk.push(DistinctPair::new(hot_gk, v, ph));
                    expected.entry(touched_groups[0]).or_default().insert(v);
                    total_pairs += 1;
                }
                chunks.push(chunk);
            }
            assert!(
                total_pairs > DISTINCT_PARALLEL_THRESHOLD,
                "must cross 512,000 parallel threshold"
            );

            let par_ctx = PartitionMergeContext {
                rider_kinds: &rider_kinds,
                num_distincts: 1,
                mode: AggregateOutputMode::Single,
                arena: &arena,
                hasher: &hasher,
                memory_pool: &pool,
                ingest_res: None,
                max_dedup_threads: 4,
                cancel: None,
                top_k: None,
            };
            let workers_probe = AtomicUsize::new(0);
            fold_partition_into_merge_table(
                chunks,
                0,
                &mut rider_table,
                &par_ctx,
                &mut rider_tracked,
                0,
                DISTINCT_PARALLEL_THRESHOLD,
                Some(&workers_probe),
            )
            .expect("rider-populated parallel sparse fold must succeed");

            let snap = snapshot_distinct_fold_telemetry();
            assert!(
                workers_probe.load(AtomicOrdering::SeqCst) > 1,
                "rider-populated parallel fold must run across multiple workers"
            );
            assert_eq!(snap.dense_slot_delta_initialized_bytes, 0);
            assert_eq!(snap.dense_slot_delta_scan_visits, 0);
            assert!(
                snap.sparse_slot_delta_merged_entries > 0
                    && snap.sparse_slot_delta_merged_entries <= 4 * touched_groups.len()
                    && snap.sparse_slot_delta_merged_entries < existing_groups,
                "sparse slot-delta merge must visit O(touched_slots) ({}) rather than O(workers * existing_groups) ({})",
                snap.sparse_slot_delta_merged_entries,
                4 * existing_groups
            );
            assert!(
                rider_table.group_table_lookups() > 0,
                "find_slot must accurately record real group-table lookups (not 0)"
            );
            assert_eq!(rider_table.post_dedup_group_reprobes(), 0);

            let drained = rider_table
                .try_drain_groups(&mut rider_tracked, 0, None)
                .expect("drain rider_table");
            assert_eq!(drained.len(), existing_groups);
            for g in &drained {
                let exp = expected.get(&g.key.0).map_or(0, HashSet::len);
                assert_eq!(g.distinct_counts[0], u64::try_from(exp).expect("fits"));
            }
            drop(drained);
            drop(rider_table);
            drop(rider_tracked);
            assert_eq!(pool.reserved(), 0);
        }

        // =====================================================================
        // 4. Direct (`<= 32,768`) `try_fold_distinct_one` lookup proxy fix +
        //    deliberate `pair_hash` collisions on numeric `MergeTable`.
        // =====================================================================
        {
            let mut direct_table = MergeTable::<Int64GroupKey>::with_capacity(64, &[], 1, false);
            let mut direct_tracked = TrackedReservation::new("wave_r4::direct_collision", &pool);
            direct_tracked
                .sync_exact(direct_table.allocated_bytes())
                .expect("init direct_table res");

            // Force 100% identical `pair_hash` across 32 groups x 250 values
            // (with 2x duplicates = 16,000 input pairs <= 32,768 direct).
            let forced_hash: u64 = 0xDEAD_BEEF_CAFE_BABE;
            let mut chunk: Vec<DistinctPair<Int64GroupKey, i64>> = Vec::with_capacity(16_000);
            let mut expected: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
            for g in 0..32i64 {
                let gk = Int64GroupKey(Some(g));
                for v in 0..250i64 {
                    chunk.push(DistinctPair::new(gk, v, forced_hash));
                    chunk.push(DistinctPair::new(gk, v, forced_hash));
                    expected.entry(Some(g)).or_default().insert(v);
                }
            }
            let unique_survivors: usize = expected.values().map(HashSet::len).sum();
            let direct_ctx = PartitionMergeContext {
                rider_kinds: &[],
                num_distincts: 1,
                mode: AggregateOutputMode::Single,
                arena: &arena,
                hasher: &hasher,
                memory_pool: &pool,
                ingest_res: None,
                max_dedup_threads: 1,
                cancel: None,
                top_k: None,
            };
            fold_partition_into_merge_table(
                vec![chunk],
                0,
                &mut direct_table,
                &direct_ctx,
                &mut direct_tracked,
                0,
                DISTINCT_PARALLEL_THRESHOLD,
                None,
            )
            .expect("direct collision fold must succeed");

            assert_eq!(
                direct_table.group_table_lookups(),
                unique_survivors,
                "try_fold_distinct_one must record every real group-table lookup"
            );
            let drained = direct_table
                .try_drain_groups(&mut direct_tracked, 0, None)
                .expect("drain direct_table");
            assert_eq!(drained.len(), 32);
            for g in &drained {
                assert_eq!(
                    g.distinct_counts[0],
                    u64::try_from(expected[&g.key.0].len()).expect("fits")
                );
            }
            drop(drained);
            drop(direct_table);
            drop(direct_tracked);
            assert_eq!(pool.reserved(), 0);
        }

        // =====================================================================
        // 5. Dictionary (`DictCodeRef`) groups crossing `32,768` direct and
        //    64-sub-bucket thresholds, `i32` + `i64` values, empty +
        //    rider-populated `DictMergeTable`, uniform + hot-group skew +
        //    deliberate `DictCodeSlotEntry` cache collisions (`code` spaced by
        //    `DICT_LOCAL_SLOT_CACHE_SLOTS = 4096`) + deliberate `pair_hash`
        //    collisions.
        //    Asserts:
        //    - actual `DictMergeTable` group-table lookups == emitted group batches
        //      (strictly less than unique pair survivors!)
        //    - exact distinct counts under deliberate hash & cache collisions.
        // =====================================================================
        {
            // Build a dictionary large enough to hold codes 0, 4096, 8192, 12288
            // so `dict_code_slot_cache_index` deliberately collides on slot 0..63.
            let dict_len = DICT_LOCAL_SLOT_CACHE_SLOTS * 3 + 64;
            let entries: Vec<String> = (0..dict_len).map(|i| format!("grp_{i:05}")).collect();
            let flat_dict = make_wave_r4_flat_dict(&entries);
            let mut dict_reg = DictRegistry::for_worker(0);
            let mut reg_res = TrackedReservation::new("wave_r4::dict_reg", &pool);
            let mut reg_budget = IngestBudget::new(&mut reg_res, 0);
            let dict_id = dict_reg
                .register_flat(&flat_dict, &mut reg_budget)
                .expect("register dict");

            // Select 96 codes that collide in `DICT_LOCAL_SLOT_CACHE_SLOTS`
            // (32 base slots x 3 colliding codes each) + SQL NULL.
            let mut dict_codes: Vec<DictCodeRef> = Vec::with_capacity(97);
            for slot in 0..32u32 {
                for stride in 0..3u32 {
                    let code =
                        slot + stride * u32::try_from(DICT_LOCAL_SLOT_CACHE_SLOTS).expect("fits");
                    dict_codes.push(DictCodeRef::new(dict_id, code));
                }
            }
            dict_codes.push(DictCodeRef::NULL);

            let dedup_ctx = DedupContext {
                arena: &arena,
                hasher: &hasher,
                memory_pool: &pool,
                ingest_res: None,
                max_dedup_threads: 1,
                cancel: None,
                workers_probe: None,
            };

            // 5a. Empty `DictMergeTable`, > 32,768 pairs (64-sub-bucket path),
            //     `i64` values, uniform + hot group + cache collisions.
            reset_distinct_fold_telemetry();
            let mut table = DictMergeTable::with_capacity(128, 0, 1, false);
            let mut table_tracked = TrackedReservation::new("wave_r4::dict_empty", &pool);
            table_tracked
                .sync_exact(table.allocated_bytes())
                .expect("init dict table");

            let mut pairs: Vec<DictDistinctPair<i64>> = Vec::with_capacity(50_000);
            let mut expected: HashMap<Option<String>, HashSet<i64>> = HashMap::new();
            for (gi, &code) in dict_codes.iter().enumerate() {
                let gh = dict_reg.hash_ref(code, &hasher);
                let label = if code.is_null() {
                    None
                } else {
                    Some(String::from_utf8(dict_reg.get_bytes(code).to_vec()).expect("utf8"))
                };
                // 400 pairs per group (38,800) + 10,000 hot-group pairs = 48,800 (> 32,768).
                let count = if gi == 0 { 10_400i64 } else { 400i64 };
                for r in 0..count {
                    let v = (r * 7 + i64::try_from(gi).expect("fits")) % 251;
                    let ph = combine_pair_hash(gh, mix_u64(v.cast_unsigned()));
                    pairs.push(DictDistinctPair::new(code, v, ph));
                    expected.entry(label.clone()).or_default().insert(v);
                }
            }
            assert!(
                pairs.len() > DISTINCT_DIRECT_THRESHOLD,
                "dict fold must cross 32,768 direct threshold"
            );
            let unique_survivors: usize = expected.values().map(HashSet::len).sum();

            fold_dict_partition_into_table(
                vec![pairs],
                0,
                &mut table,
                &[],
                false,
                &dict_reg,
                &dedup_ctx,
                &mut table_tracked,
            )
            .expect("empty dict batched fold must succeed");

            let snap = snapshot_distinct_fold_telemetry();
            assert_eq!(snap.dict_emitted_group_batches, dict_codes.len());
            assert_eq!(
                snap.dict_merge_table_fold_lookups, snap.dict_emitted_group_batches,
                "DictMergeTable lookups must equal emitted group batches"
            );
            assert!(
                snap.dict_merge_table_fold_lookups < unique_survivors,
                "DictMergeTable lookups ({}) must be strictly less than unique pair survivors ({})",
                snap.dict_merge_table_fold_lookups,
                unique_survivors
            );

            let drained = table
                .try_drain_groups(&mut table_tracked, None)
                .expect("drain dict table");
            assert_eq!(drained.len(), dict_codes.len());
            for g in &drained {
                let label = if g.key.is_null() {
                    None
                } else {
                    Some(String::from_utf8(dict_reg.get_bytes(g.key).to_vec()).expect("utf8"))
                };
                assert_eq!(
                    g.distinct_counts[0],
                    u64::try_from(expected[&label].len()).expect("fits")
                );
            }
            drop(drained);
            table_tracked.sync_exact(0).expect("release");

            // 5b. Rider-populated `DictMergeTable`, direct (`<= 32,768`) path,
            //     `i32` values, deliberate 100% `pair_hash` collisions + cache
            //     collisions, verifying batched lookup equality & exact counts.
            reset_distinct_fold_telemetry();
            let rider_kinds = [RiderKind::CountStar];
            let mut rider_dict_table = DictMergeTable::with_capacity(128, 1, 1, false);
            let mut rider_dict_tracked =
                TrackedReservation::new("wave_r4::dict_rider_collision", &pool);
            rider_dict_tracked
                .sync_exact(rider_dict_table.allocated_bytes())
                .expect("init rider dict table");
            for &code in &dict_codes {
                let gh = dict_reg.hash_ref(code, &hasher);
                let _ = rider_dict_table
                    .try_probe_or_insert(
                        code,
                        gh,
                        &rider_kinds,
                        &dict_reg,
                        &mut rider_dict_tracked,
                        0,
                    )
                    .expect("seed rider dict group");
            }

            let forced_dict_hash: u64 = 0x1234_5678_9ABC_DEF0;
            let mut colliding_pairs: Vec<DictDistinctPair<i32>> = Vec::with_capacity(20_000);
            let mut exp_colliding: HashMap<Option<String>, HashSet<i32>> = HashMap::new();
            for (gi, &code) in dict_codes.iter().enumerate() {
                let label = if code.is_null() {
                    None
                } else {
                    Some(String::from_utf8(dict_reg.get_bytes(code).to_vec()).expect("utf8"))
                };
                for r in 0..100i32 {
                    let v = (r * 3 + i32::try_from(gi).expect("fits")) % 67;
                    colliding_pairs.push(DictDistinctPair::new(code, v, forced_dict_hash));
                    colliding_pairs.push(DictDistinctPair::new(code, v, forced_dict_hash));
                    exp_colliding.entry(label.clone()).or_default().insert(v);
                }
            }
            let colliding_survivors: usize = exp_colliding.values().map(HashSet::len).sum();

            fold_dict_partition_into_table(
                vec![colliding_pairs],
                0,
                &mut rider_dict_table,
                &rider_kinds,
                false,
                &dict_reg,
                &dedup_ctx,
                &mut rider_dict_tracked,
            )
            .expect("rider dict collision fold must succeed");

            let snap_col = snapshot_distinct_fold_telemetry();
            assert_eq!(snap_col.dict_emitted_group_batches, dict_codes.len());
            assert_eq!(
                snap_col.dict_merge_table_fold_lookups, snap_col.dict_emitted_group_batches,
                "rider-populated DictMergeTable fold lookups must equal emitted group batches"
            );
            assert!(snap_col.dict_merge_table_fold_lookups < colliding_survivors);

            let drained_col = rider_dict_table
                .try_drain_groups(&mut rider_dict_tracked, None)
                .expect("drain rider dict table");
            assert_eq!(drained_col.len(), dict_codes.len());
            for g in &drained_col {
                let label = if g.key.is_null() {
                    None
                } else {
                    Some(String::from_utf8(dict_reg.get_bytes(g.key).to_vec()).expect("utf8"))
                };
                assert_eq!(
                    g.distinct_counts[0],
                    u64::try_from(exp_colliding[&label].len()).expect("fits")
                );
            }
            drop(drained_col);
            rider_dict_tracked.sync_exact(0).expect("release");

            // 5c. `DictLocalGroupValues` `Partial` mode batched folding across
            //     > 32,768 pairs (64-sub-bucket path) + heavy parallel dict
            //     sub-bucket folding (`Single` and `Partial`) + deliberate
            //     group-hash collisions in `DictMergeTable`.
            reset_distinct_fold_telemetry();
            let mut partial_dict_table = DictMergeTable::with_capacity(128, 0, 1, true);
            let mut partial_dict_tracked =
                TrackedReservation::new("wave_r4::dict_partial_batch", &pool);
            partial_dict_tracked
                .sync_exact(partial_dict_table.allocated_bytes())
                .expect("init partial dict table");

            let mut partial_pairs: Vec<DictDistinctPair<i32>> = Vec::with_capacity(40_000);
            let mut exp_partial: HashMap<Option<String>, HashSet<i32>> = HashMap::new();
            for (gi, &code) in dict_codes.iter().enumerate() {
                let gh = dict_reg.hash_ref(code, &hasher);
                let label = if code.is_null() {
                    None
                } else {
                    Some(String::from_utf8(dict_reg.get_bytes(code).to_vec()).expect("utf8"))
                };
                for r in 0..420i32 {
                    let v = (r * 11 + i32::try_from(gi).expect("fits")) % 89;
                    let ph = combine_pair_hash(gh, mix_u64(i64::from(v).cast_unsigned()));
                    partial_pairs.push(DictDistinctPair::new(code, v, ph));
                    exp_partial.entry(label.clone()).or_default().insert(v);
                }
            }
            assert!(partial_pairs.len() > DISTINCT_DIRECT_THRESHOLD);
            let partial_survivors: usize = exp_partial.values().map(HashSet::len).sum();

            fold_dict_partition_into_table(
                vec![partial_pairs.clone()],
                0,
                &mut partial_dict_table,
                &[],
                true,
                &dict_reg,
                &dedup_ctx,
                &mut partial_dict_tracked,
            )
            .expect("partial dict batched fold must succeed");

            let snap_partial = snapshot_distinct_fold_telemetry();
            assert_eq!(snap_partial.dict_emitted_group_batches, dict_codes.len());
            assert_eq!(
                snap_partial.dict_merge_table_fold_lookups,
                snap_partial.dict_emitted_group_batches
            );
            assert!(snap_partial.dict_merge_table_fold_lookups < partial_survivors);
            let drained_partial = partial_dict_table
                .try_drain_groups(&mut partial_dict_tracked, None)
                .expect("drain partial dict table");
            assert_eq!(drained_partial.len(), dict_codes.len());
            for g in &drained_partial {
                let label = if g.key.is_null() {
                    None
                } else {
                    Some(String::from_utf8(dict_reg.get_bytes(g.key).to_vec()).expect("utf8"))
                };
                let got: HashSet<i32> = g.distinct_values[0]
                    .iter()
                    .map(|s| match *s {
                        DistinctScalar::I32(v) => v,
                        ref other => panic!("expected I32 scalar, got {other:?}"),
                    })
                    .collect();
                assert_eq!(got, exp_partial[&label]);
            }
            drop(drained_partial);
            partial_dict_tracked.sync_exact(0).expect("release");

            // 5d. Heavy parallel dictionary sub-bucket folding (`Partial` and
            //     `Single`) across `{1, 4}` real worker threads via
            //     `dedup_heavy_dict_sub_bucket` + `fold_heavy_dict_partition`:
            //     verifies real multi-worker participation and batched folding.
            for num_workers in [1usize, 4usize] {
                for mode in [AggregateOutputMode::Single, AggregateOutputMode::Partial] {
                    reset_distinct_fold_telemetry();
                    let mut sb_tracked = TrackedReservation::new("wave_r4::heavy_dict_sb", &pool);
                    let (sub_buckets, sb_bytes) = scatter_dict_pairs_into_sub_buckets(
                        vec![partial_pairs.clone()],
                        partial_pairs.len(),
                        &mut sb_tracked,
                        None,
                        None,
                    )
                    .expect("scatter dict pairs into 64 sub-buckets");
                    assert!(sb_bytes > 0);
                    let shared_sb_res = Arc::new(Mutex::new((sb_tracked, sb_bytes)));
                    let work_items: Vec<Mutex<Option<Vec<DictDistinctPair<i32>>>>> = sub_buckets
                        .into_iter()
                        .filter(|b| !b.is_empty())
                        .map(|b| Mutex::new(Some(b)))
                        .collect();
                    let next_item = AtomicUsize::new(0);
                    let workers_mask = AtomicUsize::new(0);
                    let results_vec: Mutex<Vec<HeavyDictSubBucketResult>> =
                        Mutex::new(Vec::with_capacity(work_items.len()));

                    std::thread::scope(|scope| {
                        let mut handles = Vec::with_capacity(num_workers);
                        for worker_idx in 0..num_workers {
                            let next_ref = &next_item;
                            let items_ref = &work_items;
                            let mask_ref = &workers_mask;
                            let results_ref = &results_vec;
                            let sb_res_ref = &shared_sb_res;
                            let arena_ref = &arena;
                            let dicts_ref = &dict_reg;
                            let hasher_ref = &hasher;
                            let pool_ref = &pool;
                            handles.push(scope.spawn(move || {
                                loop {
                                    let idx = next_ref.fetch_add(1, AtomicOrdering::Relaxed);
                                    if idx >= items_ref.len() {
                                        break;
                                    }
                                    let Some(bucket) =
                                        items_ref[idx].lock().expect("item lock").take()
                                    else {
                                        continue;
                                    };
                                    mask_ref
                                        .fetch_or(1usize << worker_idx, AtomicOrdering::Relaxed);
                                    let shard = DictScatteredSubBucketShard {
                                        pairs: bucket,
                                        sb_res: Arc::clone(sb_res_ref),
                                    };
                                    let (payload, reservation) = dedup_heavy_dict_sub_bucket(
                                        vec![shard],
                                        mode,
                                        arena_ref,
                                        dicts_ref,
                                        hasher_ref,
                                        pool_ref,
                                        None,
                                    )
                                    .expect("dedup heavy dict sub-bucket");
                                    results_ref.lock().expect("results lock").push(
                                        HeavyDictSubBucketResult {
                                            distinct_idx: 0,
                                            payload,
                                            reservation,
                                        },
                                    );
                                }
                            }));
                        }
                        for h in handles {
                            h.join().expect("dict parallel worker joined");
                        }
                    });

                    let active_workers = workers_mask.load(AtomicOrdering::SeqCst).count_ones();
                    if num_workers > 1 {
                        assert!(
                            active_workers > 1,
                            "4-worker parallel dict fold must execute across multiple workers (got {active_workers})"
                        );
                    } else {
                        assert_eq!(active_workers, 1);
                    }
                    let sub_results = results_vec.into_inner().expect("results");
                    let (mut sb_res_final, rem_sb) = Arc::try_unwrap(shared_sb_res)
                        .ok()
                        .expect("single owner")
                        .into_inner()
                        .expect("lock");
                    assert_eq!(rem_sb, 0);
                    sb_res_final.sync_exact(0).expect("release sb_res");

                    let (heavy_groups, heavy_res) = fold_heavy_dict_partition(
                        Vec::new(),
                        sub_results,
                        &[],
                        1,
                        mode,
                        None,
                        &dict_reg,
                        &pool,
                        None,
                        None,
                    )
                    .expect("fold heavy dict partition");
                    let snap_heavy = snapshot_distinct_fold_telemetry();
                    assert_eq!(
                        snap_heavy.dict_merge_table_fold_lookups,
                        snap_heavy.dict_emitted_group_batches
                    );
                    assert_eq!(heavy_groups.len(), dict_codes.len());
                    for g in &heavy_groups {
                        let label = if g.key.is_null() {
                            None
                        } else {
                            Some(
                                String::from_utf8(dict_reg.get_bytes(g.key).to_vec())
                                    .expect("utf8"),
                            )
                        };
                        assert_eq!(
                            g.distinct_counts[0],
                            u64::try_from(exp_partial[&label].len()).expect("fits")
                        );
                    }
                    drop(heavy_groups);
                    drop(heavy_res);
                }
            }

            // 5e. Deliberate GROUP-HASH collision in `DictMergeTable`: feed
            //     distinct `DictCodeRef` keys with identical `group_hash` into
            //     `try_probe_or_insert` and verify exact key separation and
            //     counts.
            {
                let mut gcol_table = DictMergeTable::with_capacity(16, 0, 1, false);
                let mut gcol_tracked =
                    TrackedReservation::new("wave_r4::dict_group_hash_collision", &pool);
                gcol_tracked
                    .sync_exact(gcol_table.allocated_bytes())
                    .expect("init gcol table");
                let colliding_group_hash: u64 = 0xCAFE_BABE_1111_2222;
                for (i, &code) in dict_codes.iter().take(16).enumerate() {
                    let slot = gcol_table
                        .try_probe_or_insert(
                            code,
                            colliding_group_hash,
                            &[],
                            &dict_reg,
                            &mut gcol_tracked,
                            0,
                        )
                        .expect("insert colliding group key");
                    gcol_table.add_distinct_count(slot, 0, u64::try_from(i + 1).expect("fits"));
                }
                // Re-probing the same colliding keys must resolve to their
                // exact original slots without merging distinct keys.
                for (i, &code) in dict_codes.iter().take(16).enumerate() {
                    let slot = gcol_table
                        .try_probe_or_insert(
                            code,
                            colliding_group_hash,
                            &[],
                            &dict_reg,
                            &mut gcol_tracked,
                            0,
                        )
                        .expect("re-probe colliding group key");
                    gcol_table.add_distinct_count(slot, 0, u64::try_from(i + 1).expect("fits"));
                }
                let drained_gcol = gcol_table
                    .try_drain_groups(&mut gcol_tracked, None)
                    .expect("drain gcol table");
                assert_eq!(drained_gcol.len(), 16);
                for (i, g) in drained_gcol.iter().enumerate() {
                    assert_eq!(g.key, dict_codes[i]);
                    assert_eq!(
                        g.distinct_counts[0],
                        u64::try_from(2 * (i + 1)).expect("fits")
                    );
                }
                drop(drained_gcol);
                gcol_tracked.sync_exact(0).expect("release");
            }

            drop(dict_reg);
            drop(reg_res);
            assert_eq!(pool.reserved(), 0);
        }

        // =====================================================================
        // 6. Bounded-pool already-reserved skew transfer tests: prove 100%-skew
        //    and >=75%-skew fast paths never double-charge retained `chunk_bytes`.
        // =====================================================================
        {
            let hot_k = Int64GroupKey(Some(42));
            let hot_gh = hot_k.hash_key(&arena, &hasher);
            let spec = RadixSplitSpec {
                num_buckets: DISTINCT_SUB_BUCKETS,
                shift: DISTINCT_PARTITIONS.trailing_zeros(),
            };

            // 6a. 100%-skew with pool cap == exact `chunk_bytes` and input
            //     already reserved in `base_bytes`: must succeed with 0 new bytes.
            let skew_chunk: Vec<DistinctPair<Int64GroupKey, i64>> = (0..8_192i64)
                .map(|v| {
                    DistinctPair::new(
                        hot_k,
                        v,
                        combine_pair_hash(hot_gh, mix_u64(v.cast_unsigned())),
                    )
                })
                .collect();
            let chunk_bytes = skew_chunk
                .capacity()
                .saturating_mul(size_of::<DistinctPair<Int64GroupKey, i64>>());
            let exact_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(chunk_bytes));
            let mut tracked = TrackedReservation::new("wave_r4::skew_100_exact", &exact_pool);
            tracked
                .sync_exact(chunk_bytes)
                .expect("pre-reserve retained input chunk");
            let mut acc = ScatterAccounting {
                tracked: &mut tracked,
                base_bytes: chunk_bytes,
                ingest_res: None,
            };
            let (buckets, out_bytes) = scatter_typed_distinct_by_bits(
                vec![skew_chunk],
                spec,
                &arena,
                &hasher,
                &mut acc,
                None,
            )
            .expect("100%-skew must transfer without double-charging retained input");
            assert_eq!(out_bytes, chunk_bytes);
            assert_eq!(exact_pool.reserved(), chunk_bytes);
            drop(buckets);
            tracked.sync_exact(0).expect("release");
            assert_eq!(exact_pool.reserved(), 0);

            // 6b. >=75%-skew with pool cap == `chunk_bytes + other_bytes` and
            //     input already reserved in `base_bytes`: must admit only
            //     `other_bytes` without double-charging `chunk_bytes`.
            let mut dom_chunk: Vec<DistinctPair<Int64GroupKey, i32>> = Vec::with_capacity(8_192);
            for i in 0..7_000i32 {
                dom_chunk.push(DistinctPair::new(
                    hot_k,
                    i,
                    combine_pair_hash(hot_gh, mix_u64(i64::from(i).cast_unsigned())),
                ));
            }
            for i in 0..1_192i32 {
                let gk = Int64GroupKey(Some(1_000 + i64::from(i % 16)));
                let gh = gk.hash_key(&arena, &hasher);
                dom_chunk.push(DistinctPair::new(
                    gk,
                    i,
                    combine_pair_hash(gh, mix_u64(i64::from(i).cast_unsigned())),
                ));
            }
            let dom_chunk_bytes = dom_chunk
                .capacity()
                .saturating_mul(size_of::<DistinctPair<Int64GroupKey, i32>>());
            let other_bytes =
                1_192usize.saturating_mul(size_of::<DistinctPair<Int64GroupKey, i32>>());
            let dom_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
                dom_chunk_bytes.saturating_add(other_bytes),
            ));
            let mut dom_tracked = TrackedReservation::new("wave_r4::skew_75_exact", &dom_pool);
            dom_tracked
                .sync_exact(dom_chunk_bytes)
                .expect("pre-reserve dominant input chunk");
            let mut dom_acc = ScatterAccounting {
                tracked: &mut dom_tracked,
                base_bytes: dom_chunk_bytes,
                ingest_res: None,
            };
            let (dom_buckets, dom_out_bytes) = scatter_typed_distinct_by_bits(
                vec![dom_chunk],
                spec,
                &arena,
                &hasher,
                &mut dom_acc,
                None,
            )
            .expect(">=75%-skew must admit only minority other_bytes without double-charging chunk_bytes");
            assert!(dom_out_bytes <= dom_chunk_bytes.saturating_add(other_bytes));
            drop(dom_buckets);
            dom_tracked.sync_exact(0).expect("release");
            assert_eq!(dom_pool.reserved(), 0);
        }

        // =====================================================================
        // 7. Two distinct lanes (`num_distincts = 2`: lane 0 `i64`, lane 1
        //    `i32`) crossing `DISTINCT_DIRECT_THRESHOLD` (32,768) in partition
        //    0 so BOTH first-stage SWWC scatter and second-stage sub-bucket
        //    scatter genuinely execute and record real counters:
        //    - `first_scatter_input_records == rows * lanes`
        //    - `second_scatter_input_records == first_stage_survivors`
        //    - `final_distinct_pairs == fixture_unique_pairs`
        // =====================================================================
        {
            reset_distinct_fold_telemetry();
            let mut p0_keys: Vec<Option<i64>> = Vec::with_capacity(32);
            let mut cand = 0i64;
            while p0_keys.len() < 32 {
                let gk = Int64GroupKey(Some(cand));
                if (gk.hash_key(&arena, &hasher) & ((DISTINCT_PARTITIONS - 1) as u64)) == 0 {
                    p0_keys.push(Some(cand));
                }
                cand += 1;
            }

            let rows = 40_000usize;
            let lanes = 2usize;
            let input_pairs = rows * lanes;

            let mut lane0_stream: DistinctWorkerStream<Int64GroupKey, i64> =
                DistinctWorkerStream::new(false);
            let mut lane1_stream: DistinctWorkerStream<Int64GroupKey, i32> =
                DistinctWorkerStream::new(false);
            let mut lane0_stage = DistinctSwwcStage::new();
            let mut lane1_stage = DistinctSwwcStage::new();
            let mut exp_l0: HashMap<Option<i64>, HashSet<i64>> = HashMap::new();
            let mut exp_l1: HashMap<Option<i64>, HashSet<i32>> = HashMap::new();

            for r in 0..rows {
                let g = p0_keys[r % p0_keys.len()];
                let gk = Int64GroupKey(g);
                let gh = gk.hash_key(&arena, &hasher);
                let v0 = i64::try_from((r * 7) % 257).expect("fits");
                let v1 = i32::try_from((r * 13) % 193).expect("fits");
                lane0_stage.push(
                    gk,
                    gh,
                    v0,
                    mix_u64(v0.cast_unsigned()),
                    &arena,
                    &mut lane0_stream,
                );
                lane1_stage.push(
                    gk,
                    gh,
                    v1,
                    mix_u64(i64::from(v1).cast_unsigned()),
                    &arena,
                    &mut lane1_stream,
                );
                exp_l0.entry(g).or_default().insert(v0);
                exp_l1.entry(g).or_default().insert(v1);
            }
            lane0_stage.flush(&mut lane0_stream);
            lane1_stage.flush(&mut lane1_stream);

            let mut parts0 = lane0_stream.finish();
            let mut parts1 = lane1_stream.finish();
            let p0 = std::mem::take(&mut parts0[0]);
            let p1 = std::mem::take(&mut parts1[0]);
            let p0_len: usize = p0.iter().map(Vec::len).sum();
            let p1_len: usize = p1.iter().map(Vec::len).sum();
            assert!(
                p0_len > DISTINCT_DIRECT_THRESHOLD && p1_len > DISTINCT_DIRECT_THRESHOLD,
                "both lanes must cross 32,768 direct threshold so second scatter executes"
            );
            let first_stage_survivors = p0_len + p1_len;
            let fixture_unique_pairs: usize = exp_l0.values().map(HashSet::len).sum::<usize>()
                + exp_l1.values().map(HashSet::len).sum::<usize>();

            let two_lane_ctx = PartitionMergeContext {
                rider_kinds: &[],
                num_distincts: 2,
                mode: AggregateOutputMode::Single,
                arena: &arena,
                hasher: &hasher,
                memory_pool: &pool,
                ingest_res: None,
                max_dedup_threads: 1,
                cancel: None,
                top_k: None,
            };

            let mut tbl = MergeTable::<Int64GroupKey>::with_capacity(32, &[], 2, false);
            let mut tr = TrackedReservation::new("wave_r4::two_lane", &pool);
            tr.sync_exact(tbl.allocated_bytes()).expect("init two_lane");
            fold_partition_into_merge_table(
                p0,
                0,
                &mut tbl,
                &two_lane_ctx,
                &mut tr,
                0,
                DISTINCT_PARALLEL_THRESHOLD,
                None,
            )
            .expect("lane 0 fold");
            fold_partition_into_merge_table(
                p1,
                1,
                &mut tbl,
                &two_lane_ctx,
                &mut tr,
                0,
                DISTINCT_PARALLEL_THRESHOLD,
                None,
            )
            .expect("lane 1 fold");

            let snap_two_lane = snapshot_distinct_fold_telemetry();
            assert_eq!(snap_two_lane.first_scatter_input_records, input_pairs);
            assert_eq!(
                snap_two_lane.second_scatter_input_records,
                first_stage_survivors
            );

            let drained = tbl
                .try_drain_groups(&mut tr, 0, None)
                .expect("drain two_lane");
            let mut final_distinct_pairs = 0usize;
            for g in &drained {
                let e0 = u64::try_from(exp_l0[&g.key.0].len()).expect("fits");
                let e1 = u64::try_from(exp_l1[&g.key.0].len()).expect("fits");
                assert_eq!(g.distinct_counts[0], e0);
                assert_eq!(g.distinct_counts[1], e1);
                final_distinct_pairs +=
                    usize::try_from(g.distinct_counts[0] + g.distinct_counts[1]).expect("fits");
            }
            assert_eq!(final_distinct_pairs, fixture_unique_pairs);
            drop(drained);
            drop(tbl);
            tr.sync_exact(0).expect("release two_lane");
            assert_eq!(pool.reserved(), 0);
        }
    }
}
