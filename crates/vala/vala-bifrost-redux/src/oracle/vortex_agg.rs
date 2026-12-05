//! Fused morsel-driven physical aggregation over raw Vortex scans.
//!
//! `VortexAggregateExec` fuses a DataFusion two-phase (or single-phase)
//! aggregation directly over a [`VortexSource`] leaf scan into a single local
//! physical operator. Instead of materializing Arrow `RecordBatch`es for every
//! chunk, running a partial `AggregateExec`, hashing and shuffling through
//! `RepartitionExec`, and re-hashing in a final `AggregateExec`, this operator:
//!
//! 1. Consumes raw [`VortexScanBatch`] chunks directly from
//!    [`VortexSource::open_scan_batches`], bypassing Arrow `RecordBatch`
//!    construction whenever the scan yields native Vortex encodings
//!    ([`VortexScanBatch::Vortex`]) while falling back seamlessly on
//!    [`VortexScanBatch::Arrow`].
//! 2. Exploits native Vortex encodings (`ConstantArray`, `DictArray`,
//!    `PrimitiveArray`, `VarBinViewArray`) directly in the aggregation loop.
//! 3. Uses a two-stage partitioned execution model:
//!    - **Phase 1 (parallel file-group workers):** scans files concurrently,
//!      hashing and partitioning into `P` output partitions. String keys of
//!      length `<= 12` bytes are stored inline; longer strings live in a
//!      contiguous per-partition byte arena. High-cardinality fixed-width keys
//!      adaptively switch from an L2-resident pre-aggregation table to a 32-way
//!      L3-resident flat scatter.
//!    - **Phase 2 (parallel output partitions):** each output partition `p`
//!      takes ownership of all Phase 1 shards and arenas for partition `p`,
//!      merging them without copying a single string byte and without
//!      re-hashing. When a single-column `SortExec(fetch = Some(K))` sits above
//!      the aggregate, Phase 2 selects only the local Top-K groups (`O(N)` via
//!      `select_nth_unstable_by`) and materializes only those `K` rows while
//!      keeping the outer `SortExec` for exact cross-partition ordering.
//! 4. Accounts all heap allocations against DataFusion's `MemoryPool` via
//!    [`MemoryReservation`], returning [`DataFusionError::ResourcesExhausted`]
//!    cleanly on OOM.

use std::any::Any;
use std::cmp::Ordering;
use std::fmt::{self, Debug, Formatter};
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

use arrow::array::{
    Array as _, Float64Builder, Int16Array, Int32Array, Int32Builder, Int64Array, Int64Builder,
    LargeStringArray, StringArray, StringBuilder, StringViewArray, StringViewBuilder,
};
use arrow::datatypes::{DataType, SchemaRef};
use arrow::record_batch::RecordBatch;
use datafusion::common::ScalarValue;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::common::runtime::SpawnedTask;
use datafusion::common::tree_node::{TreeNode as _, TreeNodeRecursion};
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::datasource::source::DataSourceExec;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryReservation};
use datafusion::physical_expr::expressions::{CastExpr, Column, Literal};
use datafusion::physical_expr::{EquivalenceProperties, PhysicalExpr, ScalarFunctionExpr};
use datafusion::physical_expr_common::binary_view_map::{FlatTagTable, prefetch_slice_element};
use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::limit::{GlobalLimitExec, LocalLimitExec};
use datafusion::physical_plan::metrics::{BaselineMetrics, ExecutionPlanMetricsSet, MetricsSet};
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::physical_plan::repartition::RepartitionExec;
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    ChildrenPropertiesMode, DisplayAs, DisplayFormatType, Distribution, ExecutionPlan,
    Partitioning, PlanProperties, ReplaceChildrenOptions, SendableRecordBatchStream,
};
use datafusion_distributed::{DistributedExec, DistributedLeafExec};
use futures_util::{StreamExt as _, TryStreamExt as _};
use tokio::sync::OnceCell;
use vortex::array::arrays::chunked::ChunkedArrayExt as _;
use vortex::array::arrays::dict::DictArraySlotsExt as _;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{
    Chunked, Constant, Dict, PrimitiveArray, Slice, StructArray, VarBinViewArray,
};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, VortexSessionExecute as _};
use vortex::dtype::PType;
use vortex::encodings::fastlanes::{FL_CHUNK_SIZE, unpack_primitive_chunks};
use vortex::mask::Mask;
use vortex_datafusion::{VortexScanBatch, VortexSource};
use vortex_onpair::{OnPair, OnPairArrayExt as _};

use super::live::LiveScribeExec;
use super::physical_expr_has_dynamic_filter;

/// Number of L3-resident sub-buckets per output partition for high-cardinality
/// fixed-width keys.
const FIXED_SUB_BUCKETS: usize = 32;

/// Entry threshold per `(worker, partition)` shard before a high-cardinality
/// fixed-width shard switches from L2-resident pre-aggregation to 32-way
/// L3-resident flat scatter.
const ADAPTIVE_SCATTER_THRESHOLD: usize = 4096;

/// Early probe threshold (distinct entries per shard) to detect near-unique
/// fixed-width keys (`>= 900` entries in `<= 1024` rows, `< 12%` dedup) and
/// switch immediately to 32-way scatter before resizing past 2K slots (`Q16`,
/// `Q18`, `Q32`).
const ADAPTIVE_SCATTER_EARLY_ENTRIES: usize = 900;

/// Maximum rows seen at [`ADAPTIVE_SCATTER_EARLY_ENTRIES`] to trigger the early
/// scatter switch.
const ADAPTIVE_SCATTER_EARLY_ROWS: u64 = 1024;

/// Hard L2-cache cap (distinct entries per `(worker, partition)` shard) above
/// which a `FixedPhase1Shard::Table` with `< 4×` deduplication
/// (`rows_seen < entries * 4`) transitions to 32-way L3-resident scatter
/// (`~131K` distinct keys across 16 partitions), preventing L3-thrashing Phase
/// 1 tables and `FlatTagTable::grow` stalls on medium-dedup high-cardinality
/// queries (`Q16`, `Q18`) while keeping heavily deduplicated workloads in
/// bounded `Table` mode.
const ADAPTIVE_SCATTER_HARD_CAP: usize = 8192;

/// Maximum entries held in a worker's single L2-resident string table before
/// flushing into dense per-partition [`FlushedStrPart`] buffers (~512 KiB,
/// 100% L2-resident).
const PHASE1_STR_L2_FLUSH_ENTRIES: usize = 16_384;

/// Minimum dictionary cardinality in `SingleUtf8View` (`Empty`/`CountOnly`)
/// for an unshared (`!was_cache_hit`) dictionary where chunk-local
/// `code_counts` writes directly to per-partition [`FlushedStrPart`] buffers,
/// skipping the L2 table to avoid double-copying and redundant Phase 1 hashing
/// (`Q33`, `Q34`). Shared dictionaries (e.g. `SearchPhrase`) always route
/// through `l2_table` for cross-chunk deduplication.
const HIGH_CARD_DICT_DIRECT_THRESHOLD: usize = 4096;

/// Output `RecordBatch` row count when streaming un-truncated groups.
const OUTPUT_BATCH_ROWS: usize = 8192;

/// Number of Phase 2 entries processed between cooperative Tokio budget yields.
const PHASE2_YIELD_STRIDE: usize = 65_536;

/// Minimum total Phase 1 string entries in a partition before Phase 2 scatters
/// into 32 L3-resident sub-buckets.
const STR_SUB_BUCKET_THRESHOLD: usize = 65_536;

/// Maximum `LIMIT K` that uses the bounded K-element Top-K heap instead of
/// `select_nth_unstable_by`.
const TOP_K_HEAP_LIMIT: usize = 1024;

/// Minimum delta in worker heap bytes before syncing with DataFusion's
/// `MemoryPool`, avoiding global mutex contention across thousands of small
/// Vortex chunks while still enforcing tight OOM limits immediately on first
/// allocation.
const MEMORY_SYNC_GRANULARITY: usize = 1024 * 1024;

/// Fixed seed shared across all workers' [`LocalByteHasher`] instances so
/// identical byte keys always route to the same output partition and sub-bucket.
const BYTE_HASHER_SEED: u64 = 0x517c_c1b7_2722_0a95;

/// Fixed 64-bit hash sentinel for SQL `NULL` string keys.
const STR_NULL_HASH: u64 = 0x243f_6a88_85a3_08d3;

/// Lookahead distance (in entries) for Phase 2 AMAC software prefetching.
const PREFETCH_LOOKAHEAD: usize = 16;

/// Maximum number of shared `DictArray::values()` arrays cached per worker.
const DICT_CACHE_CAPACITY: usize = 4;

/// Maximum `LIMIT K` eligible for the unordered exact semi-join fast path (`Q17`).
const UNORDERED_LIMIT_SEMIJOIN_MAX: usize = 64;

/// Maximum number of initial scan batches buffered during the unordered-limit
/// pilot phase before falling back to full-table aggregation.
const PILOT_MAX_BATCHES: usize = 8;

/// Whether `fuse_vortex_aggregates` fuses all single-key and global shapes
/// unconditionally (used by tests to exercise every shape).
const FUSE_ALL_SHAPES_BY_DEFAULT: bool = false;

/// Test-only counters proving fast paths executed during verification tests.
#[cfg(test)]
static DIRECT_DICT_I32_HITS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static COUNT_DISTINCT_EXEC_HITS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static UNORDERED_LIMIT_SEMIJOIN_HITS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static ONPAIR_PREAGG_HITS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static EMPTY_STR_FAST_PATH_HITS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static CONSECUTIVE_DISTINCT_DEDUP_HITS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static HIGH_CARD_DICT_DIRECT_PART_HITS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static CHUNKED_STR_UNWRAP_HITS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static Q32_NON_NULL_FAST_PATH_HITS: AtomicU64 = AtomicU64::new(0);

/// Maximum inline byte length for compact string keys (`<= 12` bytes stored
/// inline without touching the byte arena).
const INLINE_STR_MAX: usize = 12;

/// Sentinel length value denoting SQL `NULL` in [`LocalStrKey`] and
/// [`MergedStrKey`].
const STR_NULL_LEN: u32 = u32::MAX;

// ---------------------------------------------------------------------------
// Key, Aggregate, and TopK specifications
// ---------------------------------------------------------------------------

/// Source of an `Int32` group key column in the underlying scan schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Int32KeySource {
    /// Direct `Int32` column at `scan_idx`.
    Column(usize),
    /// `date_part('minute', to_timestamp_seconds(col))` over an `Int32` column.
    TimestampSecondsMinuteFromInt32(usize),
    /// `date_part('minute', to_timestamp_seconds(col))` over an `Int64` column.
    TimestampSecondsMinuteFromInt64(usize),
}

/// Output slot identity for one key column in the fused aggregate schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeySlot {
    /// The `Int64` key component.
    Int64,
    /// The `Int32` key component.
    Int32,
    /// The `Utf8View` / `Utf8` key component.
    Utf8,
}

/// Supported grouping key shapes for fused Vortex aggregation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum KeyShape {
    /// Global aggregate with no grouping keys (`GROUP BY ()`).
    Empty,
    /// Single `Int32` key column at `col_idx` in the scan schema (e.g. `RegionID`).
    SingleInt32 { col_idx: usize },
    /// Single `Int64` key column at `col_idx` in the scan schema.
    SingleInt64 { col_idx: usize },
    /// Single string (`Utf8View` or `Utf8`) key column at `col_idx` in the scan schema.
    SingleUtf8View { col_idx: usize },
    /// Composite `(Int64, Int32)` key in any output column order.
    Int64Int32 {
        i64_col: usize,
        i32_src: Int32KeySource,
        output_order: [KeySlot; 2],
    },
    /// Composite `(Int64, Utf8View)` key in any output column order.
    Int64Utf8View {
        i64_col: usize,
        str_col: usize,
        output_order: [KeySlot; 2],
    },
    /// Composite `(Int64, Int32, Utf8View)` key in any output column order.
    Int64Int32Utf8View {
        i64_col: usize,
        i32_src: Int32KeySource,
        str_col: usize,
        output_order: [KeySlot; 3],
    },
}

impl KeyShape {
    /// Returns the number of grouping key columns emitted by this shape.
    const fn num_keys(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::SingleInt32 { .. } | Self::SingleInt64 { .. } | Self::SingleUtf8View { .. } => 1,
            Self::Int64Int32 { .. } | Self::Int64Utf8View { .. } => 2,
            Self::Int64Int32Utf8View { .. } => 3,
        }
    }
}

/// Integer physical type of an aggregate input column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IntInputType {
    /// 16-bit signed integer (`Int16`).
    Int16,
    /// 32-bit signed integer (`Int32`).
    Int32,
    /// 64-bit signed integer (`Int64`).
    Int64,
}

/// Supported aggregate operations in [`VortexAggregateExec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AggOp {
    /// `COUNT(*)` / `COUNT(1)` -> `Int64`.
    CountStar,
    /// `SUM(col)` over `Int16 | Int32 | Int64` -> `Int64` (`NULL` if all inputs are `NULL`).
    Sum {
        col_idx: usize,
        input_type: IntInputType,
    },
    /// `AVG(col)` over `Int16 | Int32 | Int64` -> `Float64` (`NULL` if all inputs are `NULL`).
    Avg {
        col_idx: usize,
        input_type: IntInputType,
    },
    /// `COUNT(DISTINCT col)` over `Int64` -> `Int64` (`0` if all inputs are `NULL`).
    CountDistinctI64 { col_idx: usize },
}

/// Specialization of aggregate payload storage for zero-overhead fast paths.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AggMode {
    /// No aggregate columns (`DISTINCT` inner aggregate).
    Empty,
    /// Single `COUNT(*)` aggregate column.
    CountOnly,
    /// Arbitrary combination of supported [`AggOp`]s.
    General(Vec<AggOp>),
}

impl AggMode {
    /// Classifies `aggs` into its tightest storage specialization.
    fn from_ops(aggs: Vec<AggOp>) -> Self {
        match aggs.as_slice() {
            [] => Self::Empty,
            [AggOp::CountStar] => Self::CountOnly,
            _ => Self::General(aggs),
        }
    }

    /// Returns the number of aggregate output columns.
    fn num_aggs(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::CountOnly => 1,
            Self::General(ops) => ops.len(),
        }
    }

    /// Returns `(op_idx, col_idx)` if this mode contains a single
    /// [`AggOp::CountDistinctI64`] operation.
    fn count_distinct_i64(&self) -> Option<(usize, usize)> {
        let Self::General(ops) = self else {
            return None;
        };
        ops.iter().enumerate().find_map(|(i, op)| match *op {
            AggOp::CountDistinctI64 { col_idx } => Some((i, col_idx)),
            _ => None,
        })
    }

    /// Returns `true` when this mode includes any `COUNT(DISTINCT)` aggregate.
    fn has_count_distinct(&self) -> bool {
        self.count_distinct_i64().is_some()
    }
}

/// Local per-partition Top-K pruning specification captured from an outer
/// `SortExec(fetch = Some(limit))`.
///
/// The outer `SortExec` is retained in the plan so cross-partition ordering and
/// final truncation remain exact; this hint allows each output partition of
/// [`VortexAggregateExec`] to emit at most `limit` rows instead of millions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TopKSpec {
    /// Column index in [`VortexAggregateExec`]'s output schema.
    pub(crate) sort_col_idx: usize,
    /// Whether the sort order is descending.
    pub(crate) descending: bool,
    /// Whether SQL `NULL` values sort before non-null values.
    pub(crate) nulls_first: bool,
    /// Maximum number of rows each output partition needs to emit.
    pub(crate) limit: usize,
}

// ---------------------------------------------------------------------------
// Hashing & Compact String Key Primitives
// ---------------------------------------------------------------------------

/// Fast 64-bit integer avalanche mixer (SplitMix64 finalizer).
#[inline]
const fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Fast hash for an optional `i32` key (`None` maps to a distinct fixed hash).
#[inline]
fn hash_opt_i32(val: Option<i32>) -> u64 {
    match val {
        Some(v) => mix64(u64::from(v.cast_unsigned()).wrapping_add(0x9e37_79b9_7f4a_7c15)),
        None => 0x517c_c1b7_2722_0a95,
    }
}

/// Fast hash for an optional `i64` key (`None` maps to a distinct fixed hash).
#[inline]
const fn hash_opt_i64(val: Option<i64>) -> u64 {
    match val {
        Some(v) => mix64(v.cast_unsigned().wrapping_add(0x9e37_79b9_7f4a_7c15)),
        None => 0x517c_c1b7_2722_0a95,
    }
}

/// Fast hash for an optional `(i64, i32)` pair.
#[inline]
fn hash_i64_i32(k0: i64, k1: i32, null_bits: u8) -> u64 {
    let h0 = mix64(k0.cast_unsigned().wrapping_add(0x9e37_79b9_7f4a_7c15));
    let h1 = mix64((u64::from(k1.cast_unsigned()) << 8) | u64::from(null_bits));
    mix64(h0 ^ h1.rotate_left(27))
}

/// Bijective 64-bit hash remix applied before passing a routing hash into
/// [`FlatTagTable`].
///
/// [`FlatTagTable`] derives its low group index from `hash & mask` and its
/// 7-bit H2 tag from `hash >> 57`. Because [`hash_to_partition`] constrains
/// the top bits (`58..63`) and [`hash_to_sub_bucket`] constrains bits
/// `50..55`, remixing with `mix64` restores full uniform 64-bit entropy across
/// both the low bucket bits and the top 7 H2 tag bits inside every partition
/// and sub-bucket.
#[inline]
const fn table_hash(hash: u64) -> u64 {
    mix64(hash)
}

/// Fast AES-NI-accelerated hash for an optional byte slice (`None` maps to
/// [`STR_NULL_HASH`]).
#[inline]
fn hash_opt_bytes_with(hasher: &LocalByteHasher, bytes: Option<&[u8]>) -> u64 {
    match bytes {
        Some(b) => hasher.hash_bytes(b),
        None => STR_NULL_HASH,
    }
}

/// Hashes a slice of compressed `OnPair` `u16` token codes into a 64-bit hash
/// using `hasher` without `unsafe` code.
#[inline]
fn hash_u16_codes(hasher: &LocalByteHasher, codes: &[u16], scratch: &mut Vec<u8>) -> u64 {
    const STACK_CODES: usize = 256;
    if codes.len() <= STACK_CODES {
        let mut buf = [0_u8; STACK_CODES * 2];
        for (i, &c) in codes.iter().enumerate() {
            let le = c.to_le_bytes();
            buf[i * 2] = le[0];
            buf[i * 2 + 1] = le[1];
        }
        hasher.hash_bytes(&buf[..codes.len() * 2])
    } else {
        scratch.clear();
        scratch.reserve(codes.len() * 2);
        for &c in codes {
            scratch.extend_from_slice(&c.to_le_bytes());
        }
        hasher.hash_bytes(scratch)
    }
}

/// Combines an integer key hash with a precomputed string hash.
#[inline]
const fn combine_hashes(h1: u64, h2: u64) -> u64 {
    mix64(h1 ^ h2.rotate_left(31).wrapping_add(0x9e37_79b9_7f4a_7c15))
}

/// Branchless range reduction mapping a 64-bit hash to `0..partitions`.
///
/// Uses the high bits of `hash * partitions` so it is statistically
/// independent of the low bits used for table indexing and sub-bucket routing.
#[inline]
fn hash_to_partition(hash: u64, partitions: usize) -> usize {
    if partitions <= 1 {
        0
    } else {
        let idx = (u128::from(hash) * (partitions as u128)) >> 64;
        usize::try_from(idx).unwrap_or(0)
    }
}

/// Extracts the L3 sub-bucket index `0..FIXED_SUB_BUCKETS` from bits `50..55`
/// of `hash`, disjoint from both `hash_to_partition` (top bits `58..63`) and
/// `hash_to_bucket` (low bits `0..log2(cap)`).
#[inline]
fn hash_to_sub_bucket(hash: u64) -> usize {
    let mask = (FIXED_SUB_BUCKETS - 1) as u64;
    usize::try_from((hash >> 50) & mask).unwrap_or(0)
}

/// Maps `hash` into a power-of-two bucket table index `0..cap` using the low
/// bits `0..log2(cap)`, disjoint from `hash_to_partition` and
/// `hash_to_sub_bucket`.
#[cfg(test)]
#[inline]
fn hash_to_bucket(hash: u64, cap: usize) -> usize {
    let mask = (cap - 1) as u64;
    usize::try_from(hash & mask).unwrap_or(0)
}

/// Compact 16-byte string reference for Phase 1 local hash tables.
///
/// Strings of length `<= 12` bytes are stored inline; longer strings store an
/// 8-byte offset into the shard's contiguous `Vec<u8>` arena.
#[derive(Clone, Copy)]
struct LocalStrKey {
    /// Byte length, or [`STR_NULL_LEN`] for SQL `NULL`.
    len: u32,
    /// Inline bytes when `len <= 12`, or little-endian `u64` arena offset in
    /// `data[0..8]` when `len > 12`.
    data: [u8; INLINE_STR_MAX],
}

impl LocalStrKey {
    /// Constructs a SQL `NULL` string key.
    #[inline]
    const fn null() -> Self {
        Self {
            len: STR_NULL_LEN,
            data: [0; INLINE_STR_MAX],
        }
    }

    /// Constructs an inline [`LocalStrKey`] for a byte slice of length
    /// `<= INLINE_STR_MAX` without touching any byte arena.
    #[inline]
    fn from_inline_bytes(b: &[u8]) -> Self {
        debug_assert!(b.len() <= INLINE_STR_MAX);
        let mut data = [0_u8; INLINE_STR_MAX];
        data[..b.len()].copy_from_slice(b);
        Self {
            len: u32::try_from(b.len()).expect("inline string fits in u32"),
            data,
        }
    }

    /// Returns `true` when this key represents an inline or `NULL` value whose
    /// bytes can be compared directly by `(len, data)` without touching an arena.
    #[inline]
    const fn is_inline_or_null(self) -> bool {
        self.len == STR_NULL_LEN || (self.len as usize) <= INLINE_STR_MAX
    }

    /// Interns `bytes` inline if `<= 12` bytes, otherwise appends into `arena`.
    #[inline]
    fn from_opt_bytes(bytes: Option<&[u8]>, arena: &mut Vec<u8>) -> Self {
        let Some(b) = bytes else {
            return Self::null();
        };
        let len = b.len();
        let len_u32 = u32::try_from(len).expect("string key length fits in u32");
        if len <= INLINE_STR_MAX {
            let mut data = [0_u8; INLINE_STR_MAX];
            data[..len].copy_from_slice(b);
            Self { len: len_u32, data }
        } else {
            let offset = arena.len() as u64;
            arena.extend_from_slice(b);
            let mut data = [0_u8; INLINE_STR_MAX];
            data[..8].copy_from_slice(&offset.to_le_bytes());
            Self { len: len_u32, data }
        }
    }

    /// Resolves this key to `Option<&[u8]>` against `arena`.
    #[inline]
    fn as_bytes<'a>(&'a self, arena: &'a [u8]) -> Option<&'a [u8]> {
        if self.len == STR_NULL_LEN {
            return None;
        }
        let len = self.len as usize;
        if len <= INLINE_STR_MAX {
            Some(&self.data[..len])
        } else {
            let offset_u64 = u64::from_le_bytes([
                self.data[0],
                self.data[1],
                self.data[2],
                self.data[3],
                self.data[4],
                self.data[5],
                self.data[6],
                self.data[7],
            ]);
            let offset = usize::try_from(offset_u64).unwrap_or(0);
            Some(&arena[offset..offset + len])
        }
    }

    /// Promotes this local key into a zero-copy [`MergedStrKey`] referencing
    /// `worker_idx`'s arena.
    #[inline]
    const fn into_merged(self, worker_idx: u32) -> MergedStrKey {
        if self.len == STR_NULL_LEN || (self.len as usize) <= INLINE_STR_MAX {
            MergedStrKey {
                len: self.len,
                data: self.data,
            }
        } else {
            let mut data = self.data;
            let w = worker_idx.to_le_bytes();
            data[8] = w[0];
            data[9] = w[1];
            data[10] = w[2];
            data[11] = w[3];
            MergedStrKey {
                len: self.len,
                data,
            }
        }
    }
}

/// Compact 16-byte zero-copy string reference for Phase 2 merged hash tables.
///
/// Strings of length `<= 12` bytes remain inline; longer strings reference
/// `arenas[worker_idx][offset..offset + len]` without copying any bytes.
#[derive(Clone, Copy)]
struct MergedStrKey {
    /// Byte length, or [`STR_NULL_LEN`] for SQL `NULL`.
    len: u32,
    /// Inline bytes when `len <= 12`, or `[offset: u64 (0..8), worker_idx: u32 (8..12)]`.
    data: [u8; INLINE_STR_MAX],
}

impl MergedStrKey {
    /// Constructs an inline empty-string (`""`) key requiring zero arena bytes.
    #[inline]
    const fn empty() -> Self {
        Self {
            len: 0,
            data: [0; INLINE_STR_MAX],
        }
    }

    /// Resolves this key to `Option<&[u8]>` against the Phase 1 worker arenas.
    #[inline]
    fn as_bytes<'a>(&'a self, arenas: &'a [Vec<u8>]) -> Option<&'a [u8]> {
        if self.len == STR_NULL_LEN {
            return None;
        }
        let len = self.len as usize;
        if len <= INLINE_STR_MAX {
            Some(&self.data[..len])
        } else {
            let offset_u64 = u64::from_le_bytes([
                self.data[0],
                self.data[1],
                self.data[2],
                self.data[3],
                self.data[4],
                self.data[5],
                self.data[6],
                self.data[7],
            ]);
            let offset = usize::try_from(offset_u64).unwrap_or(0);
            let worker_idx =
                u32::from_le_bytes([self.data[8], self.data[9], self.data[10], self.data[11]])
                    as usize;
            Some(&arenas[worker_idx][offset..offset + len])
        }
    }
}

// ---------------------------------------------------------------------------
// Accumulator State
// ---------------------------------------------------------------------------

/// 16-byte general aggregate slot used when [`AggMode::General`] is active.
#[derive(Clone, Copy, Default)]
struct AccSlot {
    /// For `CountStar`: row count (`u64`).
    /// For `Sum`: wrapping `i64` sum stored as `u64`.
    /// For `Avg`: `f64` sum stored via `f64::to_bits()`.
    val: u64,
    /// Non-null input count (`> 0` means non-null for `Sum` and `Avg`).
    count: u64,
}

impl AccSlot {
    /// Accumulates a single row's optional `i64` input into this slot.
    #[inline]
    fn accumulate_row(&mut self, op: AggOp, input: Option<i64>) {
        match op {
            AggOp::CountStar => {
                self.val = self.val.wrapping_add(1);
            }
            AggOp::Sum { .. } => {
                if let Some(v) = input {
                    self.val = self.val.cast_signed().wrapping_add(v).cast_unsigned();
                    self.count = self.count.wrapping_add(1);
                }
            }
            AggOp::Avg { .. } => {
                if let Some(v) = input {
                    #[allow(clippy::cast_precision_loss, reason = "SQL AVG uses f64 sum")]
                    let sum = f64::from_bits(self.val) + (v as f64);
                    self.val = sum.to_bits();
                    self.count = self.count.wrapping_add(1);
                }
            }
            AggOp::CountDistinctI64 { .. } => {}
        }
    }

    /// Accumulates `n` identical rows with the same optional `i64` input.
    #[inline]
    fn accumulate_constant(&mut self, op: AggOp, input: Option<i64>, n: u64) {
        match op {
            AggOp::CountStar => {
                self.val = self.val.wrapping_add(n);
            }
            AggOp::Sum { .. } => {
                if let Some(v) = input {
                    let delta = v.wrapping_mul(n.cast_signed());
                    self.val = self.val.cast_signed().wrapping_add(delta).cast_unsigned();
                    self.count = self.count.wrapping_add(n);
                }
            }
            AggOp::Avg { .. } => {
                if let Some(v) = input {
                    #[allow(clippy::cast_precision_loss, reason = "SQL AVG uses f64 sum")]
                    let sum = f64::from_bits(self.val) + (v as f64) * (n as f64);
                    self.val = sum.to_bits();
                    self.count = self.count.wrapping_add(n);
                }
            }
            AggOp::CountDistinctI64 { .. } => {}
        }
    }

    /// Merges another partial accumulator slot of the same [`AggOp`] into `self`.
    #[inline]
    fn merge(&mut self, op: AggOp, other: Self) {
        match op {
            AggOp::CountStar | AggOp::CountDistinctI64 { .. } => {
                self.val = self.val.wrapping_add(other.val);
            }
            AggOp::Sum { .. } => {
                if other.count > 0 {
                    self.val = self
                        .val
                        .cast_signed()
                        .wrapping_add(other.val.cast_signed())
                        .cast_unsigned();
                    self.count = self.count.wrapping_add(other.count);
                }
            }
            AggOp::Avg { .. } => {
                if other.count > 0 {
                    let sum = f64::from_bits(self.val) + f64::from_bits(other.val);
                    self.val = sum.to_bits();
                    self.count = self.count.wrapping_add(other.count);
                }
            }
        }
    }

    /// Evaluates this slot as an optional `i64` (`CountStar` / `Sum` / `CountDistinctI64`).
    #[inline]
    const fn finalize_i64(self, op: AggOp) -> Option<i64> {
        match op {
            AggOp::CountStar | AggOp::CountDistinctI64 { .. } => Some(self.val.cast_signed()),
            AggOp::Sum { .. } => {
                if self.count == 0 {
                    None
                } else {
                    Some(self.val.cast_signed())
                }
            }
            AggOp::Avg { .. } => None,
        }
    }

    /// Evaluates this slot as an optional `f64` (`Avg`).
    #[inline]
    fn finalize_f64(self) -> Option<f64> {
        if self.count == 0 {
            None
        } else {
            #[allow(
                clippy::cast_precision_loss,
                reason = "SQL AVG divides f64 sum by count"
            )]
            Some(f64::from_bits(self.val) / (self.count as f64))
        }
    }
}

// ---------------------------------------------------------------------------
// Decoded Column Views (Zero RecordBatch Wrapper)
// ---------------------------------------------------------------------------

/// Decoded integer column over a single Vortex chunk or Arrow `RecordBatch`.
enum DecodedIntCol {
    /// Constant value across all rows in the chunk (`O(1)`).
    Constant(Option<i64>),
    /// Dictionary-encoded integers (`O(|dict|)` values + codes) with a
    /// sub-range `[offset..offset + len)` for zero-copy slicing across
    /// [`Chunked`] sub-chunks.
    Dict {
        values: Arc<[Option<i64>]>,
        codes: Arc<[Option<u32>]>,
        offset: usize,
        len: usize,
        /// `true` when both `codes` and `values` have zero nulls across the full array.
        all_valid: bool,
    },
    /// Zero-copy native Vortex `PrimitiveArray` (`Int16`, `Int32`, or `Int64`)
    /// with an optional sub-range `[offset..offset + len)` for zero-copy
    /// slicing across [`Chunked`] sub-chunks.
    VortexPrim {
        prim: PrimitiveArray,
        validity: Mask,
        offset: usize,
        len: usize,
    },
    /// Flat primitive `Int16` array with optional validity mask (`Arrow` fallback).
    Int16 {
        values: Vec<i16>,
        validity: Option<Vec<bool>>,
    },
    /// Flat primitive `Int32` array with optional validity mask (`Arrow` fallback).
    Int32 {
        values: Vec<i32>,
        validity: Option<Vec<bool>>,
    },
    /// Flat primitive `Int64` array with optional validity mask (`Arrow` fallback).
    Int64 {
        values: Vec<i64>,
        validity: Option<Vec<bool>>,
    },
}

impl DecodedIntCol {
    /// Returns a slice of this integer column covering
    /// `slice_offset..slice_offset + slice_len`.
    ///
    /// Slicing is `O(1)` and zero-copy for `Constant`, `VortexPrim`, and
    /// `Dict` (reference-counted handle clones with updated `(offset, len)`),
    /// and copies only the requested sub-range for the Arrow fallback variants
    /// (`Int16`, `Int32`, `Int64`).
    ///
    /// # Panics
    ///
    /// Panics if `slice_offset + slice_len` exceeds the column length.
    #[inline]
    fn slice(&self, slice_offset: usize, slice_len: usize) -> Self {
        match self {
            Self::Constant(v) => Self::Constant(*v),
            Self::VortexPrim {
                prim,
                validity,
                offset,
                len,
            } => {
                assert!(
                    slice_offset.saturating_add(slice_len) <= *len,
                    "DecodedIntCol::VortexPrim slice out of bounds: {slice_offset}..{} exceeds len {len}",
                    slice_offset.saturating_add(slice_len),
                );
                Self::VortexPrim {
                    prim: prim.clone(),
                    validity: validity.clone(),
                    offset: *offset + slice_offset,
                    len: slice_len,
                }
            }
            Self::Dict {
                values,
                codes,
                offset,
                len,
                all_valid,
            } => {
                assert!(
                    slice_offset.saturating_add(slice_len) <= *len,
                    "DecodedIntCol::Dict slice out of bounds: {slice_offset}..{} exceeds len {len}",
                    slice_offset.saturating_add(slice_len),
                );
                Self::Dict {
                    values: Arc::clone(values),
                    codes: Arc::clone(codes),
                    offset: *offset + slice_offset,
                    len: slice_len,
                    all_valid: *all_valid,
                }
            }
            Self::Int16 { values, validity } => Self::Int16 {
                values: values[slice_offset..slice_offset + slice_len].to_vec(),
                validity: validity
                    .as_ref()
                    .map(|v| v[slice_offset..slice_offset + slice_len].to_vec()),
            },
            Self::Int32 { values, validity } => Self::Int32 {
                values: values[slice_offset..slice_offset + slice_len].to_vec(),
                validity: validity
                    .as_ref()
                    .map(|v| v[slice_offset..slice_offset + slice_len].to_vec()),
            },
            Self::Int64 { values, validity } => Self::Int64 {
                values: values[slice_offset..slice_offset + slice_len].to_vec(),
                validity: validity
                    .as_ref()
                    .map(|v| v[slice_offset..slice_offset + slice_len].to_vec()),
            },
        }
    }

    /// Returns a contiguous non-null `&[i64]` slice when available with zero copy.
    #[inline]
    fn as_non_null_i64_slice(&self) -> Option<&[i64]> {
        match self {
            Self::VortexPrim {
                prim,
                validity,
                offset,
                len,
            } if prim.ptype() == PType::I64 && validity.all_true() => {
                Some(&prim.as_slice::<i64>()[*offset..*offset + *len])
            }
            Self::Int64 {
                values,
                validity: None,
            } => Some(values.as_slice()),
            _ => None,
        }
    }

    /// Returns a contiguous non-null `&[i32]` slice when available with zero copy.
    #[inline]
    fn as_non_null_i32_slice(&self) -> Option<&[i32]> {
        match self {
            Self::VortexPrim {
                prim,
                validity,
                offset,
                len,
            } if prim.ptype() == PType::I32 && validity.all_true() => {
                Some(&prim.as_slice::<i32>()[*offset..*offset + *len])
            }
            Self::Int32 {
                values,
                validity: None,
            } => Some(values.as_slice()),
            _ => None,
        }
    }

    /// Returns a contiguous non-null `&[i16]` slice when available with zero copy.
    #[inline]
    fn as_non_null_i16_slice(&self) -> Option<&[i16]> {
        match self {
            Self::VortexPrim {
                prim,
                validity,
                offset,
                len,
            } if prim.ptype() == PType::I16 && validity.all_true() => {
                Some(&prim.as_slice::<i16>()[*offset..*offset + *len])
            }
            Self::Int16 {
                values,
                validity: None,
            } => Some(values.as_slice()),
            _ => None,
        }
    }

    /// Returns a zero-copy non-null `i32`-widened view when this column holds
    /// non-null `i16`/`i32`-range values (`Constant`, `VortexPrim`, `Int16`/`Int32`,
    /// or non-null `Dict`) so `Q32` avoids per-row [`Self::get_i64`] dispatch.
    fn as_fast_non_null_i32_col(&self) -> Option<FastNonNullI32Col<'_>> {
        match self {
            Self::Constant(Some(v)) => i32::try_from(*v).ok().map(FastNonNullI32Col::Const),
            Self::VortexPrim {
                prim,
                validity,
                offset,
                len,
            } if validity.all_true() => match prim.ptype() {
                PType::I16 => Some(FastNonNullI32Col::I16(
                    &prim.as_slice::<i16>()[*offset..*offset + *len],
                )),
                PType::I32 => Some(FastNonNullI32Col::I32(
                    &prim.as_slice::<i32>()[*offset..*offset + *len],
                )),
                _ => None,
            },
            Self::Int16 {
                values,
                validity: None,
            } => Some(FastNonNullI32Col::I16(values.as_slice())),
            Self::Int32 {
                values,
                validity: None,
            } => Some(FastNonNullI32Col::I32(values.as_slice())),
            Self::Dict {
                values,
                codes,
                offset,
                all_valid: true,
                ..
            } if values
                .iter()
                .all(|v| v.is_some_and(|x| i32::try_from(x).is_ok())) =>
            {
                Some(FastNonNullI32Col::Dict {
                    values,
                    codes,
                    offset: *offset,
                })
            }
            _ => None,
        }
    }

    /// Returns the optional `i64` value at `row`.
    #[inline]
    fn get_i64(&self, row: usize) -> Option<i64> {
        match self {
            Self::Constant(v) => *v,
            Self::Dict {
                values,
                codes,
                offset,
                ..
            } => codes[*offset + row].and_then(|c| values[c as usize]),
            Self::VortexPrim {
                prim,
                validity,
                offset,
                ..
            } => {
                let idx = *offset + row;
                if !validity.value(idx) {
                    return None;
                }
                match prim.ptype() {
                    PType::I16 => Some(i64::from(prim.as_slice::<i16>()[idx])),
                    PType::I32 => Some(i64::from(prim.as_slice::<i32>()[idx])),
                    PType::I64 => Some(prim.as_slice::<i64>()[idx]),
                    _ => None,
                }
            }
            Self::Int16 { values, validity } => {
                if validity.as_ref().is_some_and(|v| !v[row]) {
                    None
                } else {
                    Some(i64::from(values[row]))
                }
            }
            Self::Int32 { values, validity } => {
                if validity.as_ref().is_some_and(|v| !v[row]) {
                    None
                } else {
                    Some(i64::from(values[row]))
                }
            }
            Self::Int64 { values, validity } => {
                if validity.as_ref().is_some_and(|v| !v[row]) {
                    None
                } else {
                    Some(values[row])
                }
            }
        }
    }

    /// Returns the optional `i32` value at `row` for an [`Int32KeySource`].
    #[inline]
    fn get_i32_key(&self, row: usize, src: Int32KeySource) -> Option<i32> {
        let v = self.get_i64(row)?;
        match src {
            Int32KeySource::Column(_) => i32::try_from(v).ok(),
            Int32KeySource::TimestampSecondsMinuteFromInt32(_)
            | Int32KeySource::TimestampSecondsMinuteFromInt64(_) => {
                i32::try_from(v.rem_euclid(3600) / 60).ok()
            }
        }
    }
}

/// Zero-copy non-null `i32`-widened view over a [`DecodedIntCol`] used by the
/// `Q32` `ingest_i64_i32` hot path to avoid per-row [`DecodedIntCol::get_i64`]
/// dispatch across `Constant`, `VortexPrim`, Arrow primitive, and non-null
/// `Dict` columns.
enum FastNonNullI32Col<'a> {
    /// Constant non-null `i32` value across all rows in the chunk.
    Const(i32),
    /// Contiguous non-null `i16` slice.
    I16(&'a [i16]),
    /// Contiguous non-null `i32` slice.
    I32(&'a [i32]),
    /// Non-null dictionary whose values were validated to fit in `i32`.
    Dict {
        values: &'a [Option<i64>],
        codes: &'a [Option<u32>],
        offset: usize,
    },
}

impl FastNonNullI32Col<'_> {
    /// Returns the non-null `i32` value at `row`.
    ///
    /// # Panics
    ///
    /// Panics if `row` is out of bounds or if a `Dict` invariant validated by
    /// [`DecodedIntCol::as_fast_non_null_i32_col`] is violated.
    #[inline]
    fn get(&self, row: usize) -> i32 {
        match *self {
            Self::Const(v) => v,
            Self::I16(s) => i32::from(s[row]),
            Self::I32(s) => s[row],
            Self::Dict {
                values,
                codes,
                offset,
            } => {
                let code = codes[offset + row].expect("all_valid Dict has non-null codes") as usize;
                let val = values[code].expect("all_valid Dict has non-null values");
                i32::try_from(val).expect("validated i32 range in as_fast_non_null_i32_col")
            }
        }
    }
}

/// Decoded string column over a single Vortex chunk or Arrow `RecordBatch`.
enum DecodedStrCol<'a> {
    /// Constant string across the entire chunk (`O(1)`).
    Constant(Option<Vec<u8>>),
    /// Dictionary-encoded strings with `values` materialized once (`O(|dict|)`).
    Dict {
        values: VarBinViewArray,
        values_validity: Mask,
        codes: Vec<Option<u32>>,
    },
    /// Native Vortex `VarBinViewArray` with zero Arrow conversion.
    VortexVarBinView {
        array: VarBinViewArray,
        validity: Mask,
    },
    /// Borrowed Arrow `StringViewArray` (`VortexScanBatch::Arrow` fallback).
    ArrowStringView(&'a StringViewArray),
    /// Borrowed Arrow `StringArray` (`VortexScanBatch::Arrow` fallback).
    ArrowUtf8(&'a StringArray),
    /// Borrowed Arrow `LargeStringArray` (`VortexScanBatch::Arrow` fallback).
    ArrowLargeUtf8(&'a LargeStringArray),
}

/// Borrows the byte slice for `index` from a Vortex `VarBinViewArray` without
/// cloning any `ByteBuffer` handle.
#[inline]
fn varbinview_bytes_at(array: &VarBinViewArray, index: usize) -> &[u8] {
    let view = &array.views()[index];
    if view.is_inlined() {
        view.as_inlined().value()
    } else {
        let view_ref = view.as_view();
        &array.buffer(view_ref.buffer_index as usize).as_slice()[view_ref.as_range()]
    }
}

impl DecodedStrCol<'_> {
    /// Returns the optional UTF-8 byte slice at `row`.
    #[inline]
    fn get_bytes(&self, row: usize) -> Option<&[u8]> {
        match self {
            Self::Constant(opt) => opt.as_deref(),
            Self::Dict {
                values,
                values_validity,
                codes,
            } => {
                let code = codes[row]? as usize;
                if !values_validity.value(code) {
                    return None;
                }
                Some(varbinview_bytes_at(values, code))
            }
            Self::VortexVarBinView { array, validity } => {
                if !validity.value(row) {
                    return None;
                }
                Some(varbinview_bytes_at(array, row))
            }
            Self::ArrowStringView(arr) => {
                if arr.is_null(row) {
                    None
                } else {
                    Some(arr.value(row).as_bytes())
                }
            }
            Self::ArrowUtf8(arr) => {
                if arr.is_null(row) {
                    None
                } else {
                    Some(arr.value(row).as_bytes())
                }
            }
            Self::ArrowLargeUtf8(arr) => {
                if arr.is_null(row) {
                    None
                } else {
                    Some(arr.value(row).as_bytes())
                }
            }
        }
    }
}

/// Decodes dictionary codes from a Vortex `PrimitiveArray` into validated
/// `Vec<Option<u32>>` indices into a dictionary of length `values_len`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if any non-null code is negative or
/// out of bounds for `values_len`, or if the codes array has a non-integer type.
fn decode_dict_codes(
    codes: &PrimitiveArray,
    validity: &Mask,
    values_len: usize,
) -> DataFusionResult<Vec<Option<u32>>> {
    let len = codes.len();
    let mut out = Vec::with_capacity(len);
    macro_rules! decode_small_unsigned {
        ($ty:ty) => {{
            let slice = codes.as_slice::<$ty>();
            for (i, &c) in slice.iter().enumerate() {
                if !validity.value(i) {
                    out.push(None);
                } else {
                    let idx = usize::from(c);
                    if idx >= values_len {
                        return Err(DataFusionError::Execution(format!(
                            "Vortex DictArray code {idx} out of bounds for values_len={values_len}"
                        )));
                    }
                    out.push(Some(u32::from(c)));
                }
            }
        }};
    }
    macro_rules! decode_int {
        ($ty:ty) => {{
            let slice = codes.as_slice::<$ty>();
            for (i, &c) in slice.iter().enumerate() {
                if !validity.value(i) {
                    out.push(None);
                } else {
                    let Ok(idx) = usize::try_from(c) else {
                        return Err(DataFusionError::Execution(format!(
                            "Vortex DictArray code {c} out of bounds for values_len={values_len}"
                        )));
                    };
                    if idx >= values_len {
                        return Err(DataFusionError::Execution(format!(
                            "Vortex DictArray code {idx} out of bounds for values_len={values_len}"
                        )));
                    }
                    let code_u32 = u32::try_from(idx).map_err(|_| {
                        DataFusionError::Execution(format!(
                            "Vortex DictArray code {idx} exceeds u32::MAX"
                        ))
                    })?;
                    out.push(Some(code_u32));
                }
            }
        }};
    }
    match codes.ptype() {
        PType::U8 => decode_small_unsigned!(u8),
        PType::U16 => decode_small_unsigned!(u16),
        PType::U32 => decode_int!(u32),
        PType::U64 => decode_int!(u64),
        PType::I8 => decode_int!(i8),
        PType::I16 => decode_int!(i16),
        PType::I32 => decode_int!(i32),
        PType::I64 => decode_int!(i64),
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported Vortex DictArray codes ptype: {other:?}"
            )));
        }
    }
    Ok(out)
}

/// Decodes a Vortex integer array (`Int16`, `Int32`, or `Int64`) without Arrow
/// `RecordBatch` conversion, preserving `ConstantArray` and `DictArray` fast
/// paths.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if Vortex array execution fails or
/// the column has an unexpected physical type.
fn decode_vortex_int_col(
    array: &VortexArrayRef,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<DecodedIntCol> {
    let (peeled, _) = peel_vortex_slices(array);
    if let Some(constant) = peeled.as_opt::<Constant>() {
        let scalar = constant.scalar();
        if scalar.is_null() {
            return Ok(DecodedIntCol::Constant(None));
        }
        let prim = scalar.as_primitive();
        let val = match prim.ptype() {
            PType::I16 => prim.typed_value::<i16>().map(i64::from),
            PType::I32 => prim.typed_value::<i32>().map(i64::from),
            PType::I64 => prim.typed_value::<i64>(),
            other => {
                return Err(DataFusionError::Execution(format!(
                    "unsupported Vortex constant integer ptype: {other:?}"
                )));
            }
        };
        return Ok(DecodedIntCol::Constant(val));
    }

    if let Some((codes_arr, values_arr)) = unwrap_vortex_dict(array)? {
        let codes_mask = codes_arr
            .validity()
            .and_then(|v| v.execute_mask(codes_arr.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let codes_prim = codes_arr
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let values_mask = values_arr
            .validity()
            .and_then(|v| v.execute_mask(values_arr.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let values_prim = values_arr
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let codes = decode_dict_codes(&codes_prim, &codes_mask, values_prim.len())?;
        let mut values = Vec::with_capacity(values_prim.len());
        match values_prim.ptype() {
            PType::I16 => {
                for (i, &v) in values_prim.as_slice::<i16>().iter().enumerate() {
                    values.push(values_mask.value(i).then_some(i64::from(v)));
                }
            }
            PType::I32 => {
                for (i, &v) in values_prim.as_slice::<i32>().iter().enumerate() {
                    values.push(values_mask.value(i).then_some(i64::from(v)));
                }
            }
            PType::I64 => {
                for (i, &v) in values_prim.as_slice::<i64>().iter().enumerate() {
                    values.push(values_mask.value(i).then_some(v));
                }
            }
            other => {
                return Err(DataFusionError::Execution(format!(
                    "unsupported Vortex DictArray integer values ptype: {other:?}"
                )));
            }
        }
        let len = codes.len();
        let all_valid = codes_mask.all_true() && values_mask.all_true();
        return Ok(DecodedIntCol::Dict {
            values: Arc::from(values),
            codes: Arc::from(codes),
            offset: 0,
            len,
            all_valid,
        });
    }

    let prim = array
        .clone()
        .execute::<PrimitiveArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    if !matches!(prim.ptype(), PType::I16 | PType::I32 | PType::I64) {
        return Err(DataFusionError::Execution(format!(
            "unsupported Vortex primitive integer ptype: {:?}",
            prim.ptype()
        )));
    }
    let validity = prim
        .validity()
        .and_then(|v| v.execute_mask(prim.len(), ctx))
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let len = prim.len();
    Ok(DecodedIntCol::VortexPrim {
        prim,
        validity,
        offset: 0,
        len,
    })
}

/// Peels zero or more outer [`Slice`] wrappers from `col`, composing their
/// ranges into a single optional `Range<usize>` over the innermost child.
fn peel_vortex_slices(col: &VortexArrayRef) -> (VortexArrayRef, Option<std::ops::Range<usize>>) {
    let mut cur = col.clone();
    let mut range: Option<std::ops::Range<usize>> = None;
    while let Some(slice) = cur.as_opt::<Slice>() {
        let sr = slice.slice_range();
        range = Some(match range {
            None => sr.clone(),
            Some(inner) => (sr.start + inner.start)..(sr.start + inner.end),
        });
        cur = slice.child().clone();
    }
    if let Some(r) = &range
        && r.start == 0
        && r.end == cur.len()
    {
        range = None;
    }
    (cur, range)
}

/// Recursively flattens a [`Chunked`] array (optionally restricted to
/// `slice_range`) into `(leaf_chunk, row_offset, leaf_len)` triples where no
/// emitted leaf is itself [`Chunked`].
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if slicing a sub-chunk fails.
fn push_chunked_leaves(
    chunked_arr: &VortexArrayRef,
    slice_range: Option<std::ops::Range<usize>>,
    base_offset: usize,
    out: &mut Vec<(VortexArrayRef, usize, usize)>,
) -> DataFusionResult<()> {
    let Some(chunked) = chunked_arr.as_opt::<Chunked>() else {
        let piece = match slice_range {
            Some(r) if r.start != 0 || r.end != chunked_arr.len() => chunked_arr
                .slice(r)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
            _ => chunked_arr.clone(),
        };
        if !piece.is_empty() {
            let len = piece.len();
            out.push((piece, base_offset, len));
        }
        return Ok(());
    };
    let total_len = chunked.len();
    let (win_start, win_end) = match slice_range {
        Some(r) => (r.start, r.end),
        None => (0, total_len),
    };
    let mut child_offset = 0_usize;
    for sub in chunked.non_empty_chunks() {
        let sub_len = sub.len();
        let chunk_start = child_offset;
        let chunk_end = child_offset + sub_len;
        child_offset = chunk_end;
        let ov_start = win_start.max(chunk_start);
        let ov_end = win_end.min(chunk_end);
        if ov_start >= ov_end {
            continue;
        }
        let local_start = ov_start - chunk_start;
        let local_end = ov_end - chunk_start;
        let out_offset = base_offset + (ov_start - win_start);
        let (peeled, peeled_range) = peel_vortex_slices(sub);
        let composed_range = match peeled_range {
            None => {
                if local_start == 0 && local_end == sub_len {
                    None
                } else {
                    Some(local_start..local_end)
                }
            }
            Some(pr) => Some((pr.start + local_start)..(pr.start + local_end)),
        };
        if peeled.as_opt::<Chunked>().is_some() {
            push_chunked_leaves(&peeled, composed_range, out_offset, out)?;
        } else {
            let piece = match composed_range {
                Some(r) if r.start != 0 || r.end != peeled.len() => peeled
                    .slice(r)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?,
                _ => peeled,
            };
            if !piece.is_empty() {
                let len = piece.len();
                out.push((piece, out_offset, len));
            }
        }
    }
    Ok(())
}

/// Unwraps a [`Chunked`] (or `Slice(Chunked)`) string column into its
/// non-empty leaf `(sub_chunk, row_offset, sub_len)` triples. Returns `Ok(None)`
/// with zero allocation when `col` is not chunked.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if slicing a sub-chunk fails.
fn unwrap_chunked_str_chunks(
    col: &VortexArrayRef,
) -> DataFusionResult<Option<Vec<(VortexArrayRef, usize, usize)>>> {
    let (peeled, range) = peel_vortex_slices(col);
    if peeled.as_opt::<Chunked>().is_none() {
        return Ok(None);
    }
    #[cfg(test)]
    {
        CHUNKED_STR_UNWRAP_HITS.fetch_add(1, AtomicOrdering::Relaxed);
    }
    let mut leaves = Vec::new();
    push_chunked_leaves(&peeled, range, 0, &mut leaves)?;
    Ok(Some(leaves))
}

/// Unwraps a [`Dict`] or `Slice(Dict)` array into `(codes, values)` so sliced
/// dictionary sub-chunks retain their original `values` [`VortexArrayRef`]
/// identity for [`DictValuesCache`] hits and `empty_code` fast paths.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if slicing the dictionary codes fails.
fn unwrap_vortex_dict(
    col: &VortexArrayRef,
) -> DataFusionResult<Option<(VortexArrayRef, VortexArrayRef)>> {
    let (peeled, range) = peel_vortex_slices(col);
    let Some(dict) = peeled.as_opt::<Dict>() else {
        return Ok(None);
    };
    let codes = match range {
        Some(r) => dict
            .codes()
            .slice(r)
            .map_err(|e| DataFusionError::External(Box::new(e)))?,
        None => dict.codes().clone(),
    };
    Ok(Some((codes, dict.values().clone())))
}

/// Slices a slice of optional aggregate columns to `offset..offset + len`
/// without allocating when `agg_cols` is empty.
#[inline]
fn slice_agg_cols(
    agg_cols: &[Option<DecodedIntCol>],
    offset: usize,
    len: usize,
) -> Vec<Option<DecodedIntCol>> {
    if agg_cols.is_empty() {
        return Vec::new();
    }
    agg_cols
        .iter()
        .map(|opt| opt.as_ref().map(|c| c.slice(offset, len)))
        .collect()
}

/// Decodes a Vortex string array (`Utf8View` / `Utf8`), preserving
/// `ConstantArray`, `DictArray`, and `VarBinViewArray` fast paths.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if Vortex array execution fails.
fn decode_vortex_str_col<'a>(
    array: &VortexArrayRef,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<DecodedStrCol<'a>> {
    let (peeled, _) = peel_vortex_slices(array);
    if let Some(constant) = peeled.as_opt::<Constant>() {
        let scalar = constant.scalar();
        if scalar.is_null() {
            return Ok(DecodedStrCol::Constant(None));
        }
        let utf8 = scalar.as_utf8();
        let bytes = utf8.value().map(|s| s.as_bytes().to_vec());
        return Ok(DecodedStrCol::Constant(bytes));
    }

    if let Some(dict) = array.as_opt::<Dict>() {
        let codes_arr = dict.codes();
        let codes_mask = codes_arr
            .validity()
            .and_then(|v| v.execute_mask(codes_arr.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let codes_prim = codes_arr
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let values = dict
            .values()
            .clone()
            .execute::<VarBinViewArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let values_validity = values
            .validity()
            .and_then(|v| v.execute_mask(values.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let codes = decode_dict_codes(&codes_prim, &codes_mask, values.len())?;
        return Ok(DecodedStrCol::Dict {
            values,
            values_validity,
            codes,
        });
    }

    let vbv = array
        .clone()
        .execute::<VarBinViewArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let validity = vbv
        .validity()
        .and_then(|v| v.execute_mask(vbv.len(), ctx))
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    Ok(DecodedStrCol::VortexVarBinView {
        array: vbv,
        validity,
    })
}

/// Decodes an Arrow integer column (`Int16`, `Int32`, or `Int64`) from a
/// [`RecordBatch`].
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if the column is not an `Int16`,
/// `Int32`, or `Int64` array.
fn decode_arrow_int_col(batch: &RecordBatch, col_idx: usize) -> DataFusionResult<DecodedIntCol> {
    let col = batch.column(col_idx);
    if let Some(arr) = col.as_any().downcast_ref::<Int64Array>() {
        let validity =
            (arr.null_count() > 0).then(|| (0..arr.len()).map(|i| arr.is_valid(i)).collect());
        return Ok(DecodedIntCol::Int64 {
            values: arr.values().to_vec(),
            validity,
        });
    }
    if let Some(arr) = col.as_any().downcast_ref::<Int32Array>() {
        let validity =
            (arr.null_count() > 0).then(|| (0..arr.len()).map(|i| arr.is_valid(i)).collect());
        return Ok(DecodedIntCol::Int32 {
            values: arr.values().to_vec(),
            validity,
        });
    }
    if let Some(arr) = col.as_any().downcast_ref::<Int16Array>() {
        let validity =
            (arr.null_count() > 0).then(|| (0..arr.len()).map(|i| arr.is_valid(i)).collect());
        return Ok(DecodedIntCol::Int16 {
            values: arr.values().to_vec(),
            validity,
        });
    }
    Err(DataFusionError::Execution(format!(
        "unsupported Arrow integer column type {:?} at index {col_idx}",
        col.data_type()
    )))
}

/// Borrows an Arrow string column (`Utf8View`, `Utf8`, or `LargeUtf8`) from a
/// [`RecordBatch`].
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if the column is not a supported
/// string array type.
fn decode_arrow_str_col(
    batch: &RecordBatch,
    col_idx: usize,
) -> DataFusionResult<DecodedStrCol<'_>> {
    let col = batch.column(col_idx);
    if let Some(arr) = col.as_any().downcast_ref::<StringViewArray>() {
        return Ok(DecodedStrCol::ArrowStringView(arr));
    }
    if let Some(arr) = col.as_any().downcast_ref::<StringArray>() {
        return Ok(DecodedStrCol::ArrowUtf8(arr));
    }
    if let Some(arr) = col.as_any().downcast_ref::<LargeStringArray>() {
        return Ok(DecodedStrCol::ArrowLargeUtf8(arr));
    }
    Err(DataFusionError::Execution(format!(
        "unsupported Arrow string column type {:?} at index {col_idx}",
        col.data_type()
    )))
}

/// Decodes all aggregate input columns required by `agg_mode` from a Vortex
/// `Struct` chunk.
fn decode_vortex_agg_cols(
    fields: &[VortexArrayRef],
    agg_mode: &AggMode,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Vec<Option<DecodedIntCol>>> {
    let ops = match agg_mode {
        AggMode::Empty | AggMode::CountOnly => return Ok(Vec::new()),
        AggMode::General(ops) => ops,
    };
    let mut out = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            AggOp::CountStar | AggOp::CountDistinctI64 { .. } => out.push(None),
            AggOp::Sum { col_idx, .. } | AggOp::Avg { col_idx, .. } => {
                out.push(Some(decode_vortex_int_col(&fields[*col_idx], ctx)?));
            }
        }
    }
    Ok(out)
}

/// Decodes all aggregate input columns required by `agg_mode` from an Arrow
/// `RecordBatch`.
fn decode_arrow_agg_cols(
    batch: &RecordBatch,
    agg_mode: &AggMode,
) -> DataFusionResult<Vec<Option<DecodedIntCol>>> {
    let ops = match agg_mode {
        AggMode::Empty | AggMode::CountOnly => return Ok(Vec::new()),
        AggMode::General(ops) => ops,
    };
    let mut out = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            AggOp::CountStar | AggOp::CountDistinctI64 { .. } => out.push(None),
            AggOp::Sum { col_idx, .. } | AggOp::Avg { col_idx, .. } => {
                out.push(Some(decode_arrow_int_col(batch, *col_idx)?));
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Global Accumulator (KeyShape::Empty)
// ---------------------------------------------------------------------------

/// Phase 1 / Phase 2 scalar accumulator for `KeyShape::Empty`.
struct GlobalAcc {
    count: u64,
    slots: Vec<AccSlot>,
}

impl GlobalAcc {
    /// Creates a zeroed global accumulator matching `agg_mode`.
    fn new(agg_mode: &AggMode) -> Self {
        let slots = match agg_mode {
            AggMode::Empty | AggMode::CountOnly => Vec::new(),
            AggMode::General(ops) => vec![AccSlot::default(); ops.len()],
        };
        Self { count: 0, slots }
    }

    /// Accumulates `num_rows` from one decoded batch into this global accumulator.
    fn accumulate_batch(
        &mut self,
        num_rows: usize,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
    ) {
        if num_rows == 0 {
            return;
        }
        match agg_mode {
            AggMode::Empty => {}
            AggMode::CountOnly => {
                self.count = self.count.wrapping_add(num_rows as u64);
            }
            AggMode::General(ops) => {
                for (i, op) in ops.iter().enumerate() {
                    match op {
                        AggOp::CountStar => {
                            self.slots[i].val = self.slots[i].val.wrapping_add(num_rows as u64);
                        }
                        AggOp::CountDistinctI64 { .. } => {}
                        AggOp::Sum { .. } => {
                            if let Some(col) = &agg_cols[i] {
                                if let DecodedIntCol::Constant(v) = col {
                                    self.slots[i].accumulate_constant(*op, *v, num_rows as u64);
                                } else if let Some(values) = col.as_non_null_i16_slice() {
                                    let mut s = 0_i64;
                                    for &v in &values[..num_rows] {
                                        s = s.wrapping_add(i64::from(v));
                                    }
                                    self.slots[i].val = self.slots[i]
                                        .val
                                        .cast_signed()
                                        .wrapping_add(s)
                                        .cast_unsigned();
                                    self.slots[i].count =
                                        self.slots[i].count.wrapping_add(num_rows as u64);
                                } else if let Some(values) = col.as_non_null_i32_slice() {
                                    let mut s = 0_i64;
                                    for &v in &values[..num_rows] {
                                        s = s.wrapping_add(i64::from(v));
                                    }
                                    self.slots[i].val = self.slots[i]
                                        .val
                                        .cast_signed()
                                        .wrapping_add(s)
                                        .cast_unsigned();
                                    self.slots[i].count =
                                        self.slots[i].count.wrapping_add(num_rows as u64);
                                } else if let Some(values) = col.as_non_null_i64_slice() {
                                    let mut s = 0_i64;
                                    for &v in &values[..num_rows] {
                                        s = s.wrapping_add(v);
                                    }
                                    self.slots[i].val = self.slots[i]
                                        .val
                                        .cast_signed()
                                        .wrapping_add(s)
                                        .cast_unsigned();
                                    self.slots[i].count =
                                        self.slots[i].count.wrapping_add(num_rows as u64);
                                } else {
                                    for r in 0..num_rows {
                                        self.slots[i].accumulate_row(*op, col.get_i64(r));
                                    }
                                }
                            }
                        }
                        AggOp::Avg { .. } => {
                            if let Some(col) = &agg_cols[i] {
                                if let DecodedIntCol::Constant(v) = col {
                                    self.slots[i].accumulate_constant(*op, *v, num_rows as u64);
                                } else if let Some(values) = col.as_non_null_i16_slice() {
                                    let mut s = 0_i64;
                                    for &v in &values[..num_rows] {
                                        s = s.wrapping_add(i64::from(v));
                                    }
                                    #[allow(
                                        clippy::cast_precision_loss,
                                        reason = "SQL AVG accumulates f64 sum"
                                    )]
                                    let sum = f64::from_bits(self.slots[i].val) + (s as f64);
                                    self.slots[i].val = sum.to_bits();
                                    self.slots[i].count =
                                        self.slots[i].count.wrapping_add(num_rows as u64);
                                } else if let Some(values) = col.as_non_null_i32_slice() {
                                    let mut s = 0_i128;
                                    for &v in &values[..num_rows] {
                                        s += i128::from(v);
                                    }
                                    #[allow(
                                        clippy::cast_precision_loss,
                                        reason = "SQL AVG accumulates f64 sum"
                                    )]
                                    let sum = f64::from_bits(self.slots[i].val) + (s as f64);
                                    self.slots[i].val = sum.to_bits();
                                    self.slots[i].count =
                                        self.slots[i].count.wrapping_add(num_rows as u64);
                                } else if let Some(values) = col.as_non_null_i64_slice() {
                                    let mut s = 0_i128;
                                    for &v in &values[..num_rows] {
                                        s += i128::from(v);
                                    }
                                    #[allow(
                                        clippy::cast_precision_loss,
                                        reason = "SQL AVG accumulates f64 sum"
                                    )]
                                    let sum = f64::from_bits(self.slots[i].val) + (s as f64);
                                    self.slots[i].val = sum.to_bits();
                                    self.slots[i].count =
                                        self.slots[i].count.wrapping_add(num_rows as u64);
                                } else {
                                    for r in 0..num_rows {
                                        self.slots[i].accumulate_row(*op, col.get_i64(r));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Folds another worker's partial [`GlobalAcc`] into `self`.
    fn merge(&mut self, agg_mode: &AggMode, other: &Self) {
        match agg_mode {
            AggMode::Empty => {}
            AggMode::CountOnly => {
                self.count = self.count.wrapping_add(other.count);
            }
            AggMode::General(ops) => {
                for (i, op) in ops.iter().enumerate() {
                    self.slots[i].merge(*op, other.slots[i]);
                }
            }
        }
    }

    /// Materializes this global accumulator as a single-row [`RecordBatch`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ArrowError`] if constructing the output batch
    /// fails.
    fn into_record_batch(
        self,
        schema: &SchemaRef,
        agg_mode: &AggMode,
    ) -> DataFusionResult<RecordBatch> {
        let mut columns: Vec<arrow::array::ArrayRef> = Vec::with_capacity(schema.fields().len());
        match agg_mode {
            AggMode::Empty => {}
            AggMode::CountOnly => {
                let mut b = Int64Builder::with_capacity(1);
                b.append_value(self.count.cast_signed());
                columns.push(Arc::new(b.finish()));
            }
            AggMode::General(ops) => {
                for (i, op) in ops.iter().enumerate() {
                    match op {
                        AggOp::CountStar | AggOp::Sum { .. } | AggOp::CountDistinctI64 { .. } => {
                            let mut b = Int64Builder::with_capacity(1);
                            b.append_option(self.slots[i].finalize_i64(*op));
                            columns.push(Arc::new(b.finish()));
                        }
                        AggOp::Avg { .. } => {
                            let mut b = Float64Builder::with_capacity(1);
                            b.append_option(self.slots[i].finalize_f64());
                            columns.push(Arc::new(b.finish()));
                        }
                    }
                }
            }
        }
        if columns.is_empty() {
            Ok(RecordBatch::new_empty(Arc::clone(schema)))
        } else {
            RecordBatch::try_new(Arc::clone(schema), columns).map_err(DataFusionError::from)
        }
    }
}

// ---------------------------------------------------------------------------
// Fixed-Width Key Entries & Adaptive 32-Way Scatter Engine
// ---------------------------------------------------------------------------

/// Compact fixed-width group key covering `SingleInt64` and `Int64Int32`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FixedKey {
    /// Primary `Int64` value (`0` when null).
    k0: i64,
    /// Secondary `Int32` value (`0` when unused or null).
    k1: i32,
    /// Bit 0 = `k0` is null; Bit 1 = `k1` is null.
    null_bits: u8,
}

impl FixedKey {
    /// Builds a [`FixedKey`] for a single optional `Int32` value.
    #[inline]
    const fn from_i32(v: Option<i32>) -> Self {
        match v {
            Some(k1) => Self {
                k0: 0,
                k1,
                null_bits: 0,
            },
            None => Self {
                k0: 0,
                k1: 0,
                null_bits: 2,
            },
        }
    }

    /// Builds a [`FixedKey`] for a single optional `Int64` value.
    #[inline]
    const fn from_i64(v: Option<i64>) -> Self {
        match v {
            Some(k0) => Self {
                k0,
                k1: 0,
                null_bits: 0,
            },
            None => Self {
                k0: 0,
                k1: 0,
                null_bits: 1,
            },
        }
    }

    /// Builds a [`FixedKey`] for a composite optional `(Int64, Int32)` pair.
    #[inline]
    const fn from_i64_i32(v0: Option<i64>, v1: Option<i32>) -> Self {
        let (k0, nb0) = match v0 {
            Some(x) => (x, 0_u8),
            None => (0, 1_u8),
        };
        let (k1, nb1) = match v1 {
            Some(x) => (x, 0_u8),
            None => (0, 2_u8),
        };
        Self {
            k0,
            k1,
            null_bits: nb0 | nb1,
        }
    }

    /// Returns the primary `Int64` component, or `None` when null.
    #[inline]
    const fn k0_opt(self) -> Option<i64> {
        if self.null_bits & 1 != 0 {
            None
        } else {
            Some(self.k0)
        }
    }

    /// Returns the secondary `Int32` component, or `None` when null.
    #[inline]
    const fn k1_opt(self) -> Option<i32> {
        if self.null_bits & 2 != 0 {
            None
        } else {
            Some(self.k1)
        }
    }
}

/// Dense group entry for fixed-width keys.
#[derive(Clone, Copy)]
struct FixedEntry {
    hash: u64,
    key: FixedKey,
    /// Row count when `AggMode::CountOnly`; unused in `Empty`; in `General`,
    /// stores the starting index into `acc_slots`.
    count_or_acc_idx: usize,
}

/// Open-addressing SIMD/SWAR hash table for fixed-width keys backed by
/// [`FlatTagTable<u32>`] indexing into dense `entries: Vec<FixedEntry>` so the
/// probe array stays L3-resident across all 32 sub-buckets.
struct FixedHashTable {
    table: FlatTagTable<u32>,
    entries: Vec<FixedEntry>,
    acc_slots: Vec<AccSlot>,
    num_aggs: usize,
}

impl FixedHashTable {
    /// Creates an empty hash table configured for `agg_mode`.
    fn new(agg_mode: &AggMode) -> Self {
        Self {
            table: FlatTagTable::new(),
            entries: Vec::new(),
            acc_slots: Vec::new(),
            num_aggs: match agg_mode {
                AggMode::Empty | AggMode::CountOnly => 0,
                AggMode::General(ops) => ops.len(),
            },
        }
    }

    /// Returns the number of occupied entries in this table.
    #[inline]
    const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when this table contains no occupied entries.
    #[inline]
    const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Resets control tags, entries, and accumulators in place so the table can
    /// be reused across all 32 L3-resident sub-buckets.
    fn clear_for_reuse(&mut self) {
        self.table.clear();
        self.entries.clear();
        self.acc_slots.clear();
    }

    /// Issues a non-faulting software prefetch for the [`FlatTagTable`] control
    /// and slot cache lines corresponding to `hash`.
    #[inline]
    fn prefetch(&self, hash: u64) {
        self.table.prefetch(table_hash(hash));
    }

    /// Returns total heap bytes currently reserved by this table's buffers.
    fn allocated_bytes(&self) -> usize {
        self.table.allocation_size()
            + self.entries.capacity() * size_of::<FixedEntry>()
            + self.acc_slots.capacity() * size_of::<AccSlot>()
    }

    /// Finds or inserts `key` with precomputed `hash`, returning the entry
    /// index in `self.entries`.
    #[inline]
    fn get_or_insert(&mut self, hash: u64, key: FixedKey, is_general: bool) -> usize {
        let th = table_hash(hash);
        let next_idx = u32::try_from(self.entries.len()).expect("group count fits in u32");
        let entries_ref: &[FixedEntry] = &self.entries;
        let (&mut idx, inserted) = self.table.get_or_insert_with(
            th,
            |&idx| {
                let existing = &entries_ref[idx as usize];
                existing.hash == hash && existing.key == key
            },
            |&idx| table_hash(entries_ref[idx as usize].hash),
            || next_idx,
        );
        if inserted {
            let count_or_acc_idx = if is_general {
                let base = self.acc_slots.len();
                self.acc_slots
                    .resize(base + self.num_aggs, AccSlot::default());
                base
            } else {
                0
            };
            self.entries.push(FixedEntry {
                hash,
                key,
                count_or_acc_idx,
            });
        }
        idx as usize
    }

    /// Adds `delta` to the count of `key`, inserting it if absent.
    #[inline]
    fn insert_count(&mut self, hash: u64, key: FixedKey, delta: usize) {
        let idx = self.get_or_insert(hash, key, false);
        self.entries[idx].count_or_acc_idx = self.entries[idx].count_or_acc_idx.wrapping_add(delta);
    }

    /// Inserts `key` for `DISTINCT` (`AggMode::Empty`) if absent.
    #[inline]
    fn insert_empty(&mut self, hash: u64, key: FixedKey) {
        let _ = self.get_or_insert(hash, key, false);
    }

    /// Merges partial general aggregate slots for `key` into this table.
    #[inline]
    fn merge_general(&mut self, hash: u64, key: FixedKey, ops: &[AggOp], src_slots: &[AccSlot]) {
        let idx = self.get_or_insert(hash, key, true);
        let base = self.entries[idx].count_or_acc_idx;
        for (i, op) in ops.iter().enumerate() {
            self.acc_slots[base + i].merge(*op, src_slots[i]);
        }
    }
}

/// 24-byte 1-hop inline slot for `KeyShape::Int64Int32` under `Empty` or
/// `CountOnly`.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Int64Int32CountSlot {
    k0: i64,
    k1: i32,
    null_bits: u8,
    _pad: [u8; 3],
    count: u64,
}

impl Int64Int32CountSlot {
    /// Converts this inline slot back into a [`FixedKey`].
    #[inline]
    const fn fixed_key(self) -> FixedKey {
        FixedKey {
            k0: self.k0,
            k1: self.k1,
            null_bits: self.null_bits,
        }
    }
}

/// Dedicated 1-hop 24-byte [`FlatTagTable<Int64Int32CountSlot>`] for high-
/// cardinality `(i64, i32)` `Empty` / `CountOnly` Phase 2 aggregation with
/// AMAC software prefetching.
struct Int64Int32CountTable {
    table: FlatTagTable<Int64Int32CountSlot>,
}

impl Int64Int32CountTable {
    /// Creates an empty 1-hop `Int64Int32` count/distinct hash table.
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
        }
    }

    /// Returns `true` when this table contains no occupied entries.
    #[inline]
    fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    /// Resets control tags in place so the table can be reused across all 32
    /// L3-resident sub-buckets without reallocating.
    fn clear_for_reuse(&mut self) {
        self.table.clear();
    }

    /// Issues a non-faulting software prefetch for the 1-hop slot cache line
    /// corresponding to `hash`.
    #[inline]
    fn prefetch(&self, hash: u64) {
        self.table.prefetch(table_hash(hash));
    }

    /// Returns total heap bytes currently reserved by this table.
    fn allocated_bytes(&self) -> usize {
        self.table.allocation_size()
    }

    /// Inserts `key` for `DISTINCT` (`AggMode::Empty`) if absent.
    #[inline]
    fn insert_empty(&mut self, hash: u64, key: FixedKey) {
        let th = table_hash(hash);
        let _ = self.table.get_or_insert_with(
            th,
            |s| s.k0 == key.k0 && s.k1 == key.k1 && s.null_bits == key.null_bits,
            |s| table_hash(hash_i64_i32(s.k0, s.k1, s.null_bits)),
            || Int64Int32CountSlot {
                k0: key.k0,
                k1: key.k1,
                null_bits: key.null_bits,
                _pad: [0; 3],
                count: 0,
            },
        );
    }

    /// Adds `delta` to the count of `key`, inserting it if absent.
    #[inline]
    fn insert_count(&mut self, hash: u64, key: FixedKey, delta: u64) {
        let th = table_hash(hash);
        let (slot, inserted) = self.table.get_or_insert_with(
            th,
            |s| s.k0 == key.k0 && s.k1 == key.k1 && s.null_bits == key.null_bits,
            |s| table_hash(hash_i64_i32(s.k0, s.k1, s.null_bits)),
            || Int64Int32CountSlot {
                k0: key.k0,
                k1: key.k1,
                null_bits: key.null_bits,
                _pad: [0; 3],
                count: delta,
            },
        );
        if !inserted {
            slot.count = slot.count.wrapping_add(delta);
        }
    }

    /// Collects all occupied slots into [`FixedEntry`] records for Top-K or
    /// batch materialization.
    fn drain_to_entries(&self, out: &mut Vec<FixedEntry>) {
        out.clear();
        out.reserve(self.table.len());
        self.table.for_each(|slot| {
            let key = slot.fixed_key();
            out.push(FixedEntry {
                hash: hash_i64_i32(slot.k0, slot.k1, slot.null_bits),
                key,
                count_or_acc_idx: usize::try_from(slot.count).unwrap_or(usize::MAX),
            });
        });
    }

    /// Streams the Top-`limit` slots ordered by `count` (`descending` or
    /// ascending) directly from this table into `out` using a bounded
    /// `limit`-element heap and scalar `worst_count` register, avoiding full
    /// [`Self::drain_to_entries`] allocation and `hash_i64_i32` recomputation
    /// for rejected slots.
    fn top_k_count_entries(&self, limit: usize, descending: bool, out: &mut Vec<FixedEntry>) {
        if limit == 0 || self.table.is_empty() {
            return;
        }
        let mut heap: Vec<Int64Int32CountSlot> = Vec::with_capacity(limit.min(self.table.len()));
        let mut worst_count = if descending { 0_u64 } else { u64::MAX };
        self.table.for_each(|&slot| {
            if heap.len() < limit {
                heap.push(slot);
                let pos = heap.len() - 1;
                top_k_slot_sift_up(&mut heap, pos, descending, |s| s.count);
                if heap.len() == limit {
                    worst_count = heap[0].count;
                }
            } else if (descending && slot.count > worst_count)
                || (!descending && slot.count < worst_count)
            {
                heap[0] = slot;
                top_k_slot_sift_down(&mut heap, 0, descending, |s| s.count);
                worst_count = heap[0].count;
            }
        });
        out.reserve(heap.len());
        for slot in heap {
            out.push(FixedEntry {
                hash: hash_i64_i32(slot.k0, slot.k1, slot.null_bits),
                key: slot.fixed_key(),
                count_or_acc_idx: usize::try_from(slot.count).unwrap_or(usize::MAX),
            });
        }
    }
}

/// Packed 32-byte 1-hop inline slot for non-null `KeyShape::Int64Int32` under
/// the `Q32` aggregate shape (`COUNT(*), SUM(i32), AVG(i32)`), fitting 2 slots
/// per 64-byte cache line with zero padding.
///
/// Because this table only admits non-null keys and non-null aggregate inputs,
/// `count` serves simultaneously as `COUNT(*)`, the `SUM` non-null count, and
/// the `AVG` non-null count. Any null input or `u32::MAX` count overflow
/// signals the caller to fall back to [`FixedHashTable`].
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Int64Int32CountSumAvgSlot {
    /// Primary non-null `Int64` group key.
    k0: i64,
    /// Secondary non-null `Int32` group key.
    k1: i32,
    /// Running `COUNT(*)` total for this group (also the non-null count for
    /// both `SUM` and `AVG`).
    count: u32,
    /// Running `SUM` total for the first aggregate column.
    sum0: i64,
    /// Running `f64` sum for the `AVG` aggregate column.
    sum1: f64,
}

const _: () = assert!(
    size_of::<Int64Int32CountSumAvgSlot>() == 32,
    "Int64Int32CountSumAvgSlot must be exactly 32 bytes (2 slots per 64-byte cache line)"
);

impl Int64Int32CountSumAvgSlot {
    /// Converts this inline slot into a `(FixedEntry, [AccSlot; 3])` pair with
    /// `count_or_acc_idx` set to `acc_base`.
    #[inline]
    fn into_entry_and_accs(self, acc_base: usize) -> (FixedEntry, [AccSlot; 3]) {
        let count_u64 = u64::from(self.count);
        let entry = FixedEntry {
            hash: hash_i64_i32(self.k0, self.k1, 0),
            key: FixedKey {
                k0: self.k0,
                k1: self.k1,
                null_bits: 0,
            },
            count_or_acc_idx: acc_base,
        };
        let accs = [
            AccSlot {
                val: count_u64,
                count: 0,
            },
            AccSlot {
                val: self.sum0.cast_unsigned(),
                count: count_u64,
            },
            AccSlot {
                val: self.sum1.to_bits(),
                count: count_u64,
            },
        ];
        (entry, accs)
    }
}

/// Dedicated 1-hop 32-byte [`FlatTagTable<Int64Int32CountSumAvgSlot>`] for
/// high-cardinality non-null `Q32` (`(i64, i32)` + `COUNT(*), SUM(i32),
/// AVG(i32)`) Phase 2 aggregation, fitting 2 slots per 64-byte cache line and
/// eliminating 2-hop `FixedHashTable` indirection, per-insert `Vec::push`,
/// per-row `AggOp` dispatch, and full-table Top-K scans.
struct Int64Int32CountSumAvgTable {
    table: FlatTagTable<Int64Int32CountSumAvgSlot>,
}

impl Int64Int32CountSumAvgTable {
    /// Creates an empty 1-hop `Q32` hash table.
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
        }
    }

    /// Returns `true` when this table contains no occupied entries.
    #[inline]
    fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    /// Resets control tags in place so the table can be reused across all 32
    /// L3-resident sub-buckets without reallocating.
    fn clear_for_reuse(&mut self) {
        self.table.clear();
    }

    /// Issues a non-faulting software prefetch for the 1-hop slot cache line
    /// corresponding to `hash`.
    #[inline]
    fn prefetch(&self, hash: u64) {
        self.table.prefetch(table_hash(hash));
    }

    /// Returns total heap bytes currently reserved by this table.
    fn allocated_bytes(&self) -> usize {
        self.table.allocation_size()
    }

    /// Accumulates one non-null `(k0, k1, v0, v1)` row into this 1-hop table.
    ///
    /// Returns `false` if incrementing the group's `u32` count would overflow
    /// [`u32::MAX`], signaling the caller to fall back to [`FixedHashTable`].
    #[inline]
    fn try_insert_row(&mut self, hash: u64, k0: i64, k1: i32, v0: i32, v1: i32) -> bool {
        let th = table_hash(hash);
        let (slot, inserted) = self.table.get_or_insert_with(
            th,
            |s| s.k0 == k0 && s.k1 == k1,
            |s| table_hash(hash_i64_i32(s.k0, s.k1, 0)),
            || Int64Int32CountSumAvgSlot {
                k0,
                k1,
                count: 1,
                sum0: i64::from(v0),
                sum1: f64::from(v1),
            },
        );
        if !inserted {
            let Some(new_count) = slot.count.checked_add(1) else {
                return false;
            };
            slot.count = new_count;
            slot.sum0 = slot.sum0.wrapping_add(i64::from(v0));
            slot.sum1 += f64::from(v1);
        }
        true
    }

    /// Merges a pre-aggregated `[CountStar, Sum, Avg]` accumulator triplet from
    /// a Phase 1 [`FixedHashTable`] into this 1-hop table.
    ///
    /// Returns `false` if the key or either aggregate has nulls, or if the
    /// merged `COUNT(*)` would exceed [`u32::MAX`], signaling the caller to
    /// fall back to [`FixedHashTable`].
    #[inline]
    fn try_merge_slots(
        &mut self,
        hash: u64,
        key: FixedKey,
        s_count: AccSlot,
        s_sum: AccSlot,
        s_avg: AccSlot,
    ) -> bool {
        if key.null_bits != 0 || s_sum.count != s_count.val || s_avg.count != s_count.val {
            return false;
        }
        let Ok(c) = u32::try_from(s_count.val) else {
            return false;
        };
        let s0 = if s_sum.count > 0 {
            s_sum.val.cast_signed()
        } else {
            0
        };
        let s1 = if s_avg.count > 0 {
            f64::from_bits(s_avg.val)
        } else {
            0.0
        };
        let th = table_hash(hash);
        let (slot, inserted) = self.table.get_or_insert_with(
            th,
            |s| s.k0 == key.k0 && s.k1 == key.k1,
            |s| table_hash(hash_i64_i32(s.k0, s.k1, 0)),
            || Int64Int32CountSumAvgSlot {
                k0: key.k0,
                k1: key.k1,
                count: c,
                sum0: s0,
                sum1: s1,
            },
        );
        if !inserted {
            let Some(new_count) = slot.count.checked_add(c) else {
                return false;
            };
            slot.count = new_count;
            slot.sum0 = slot.sum0.wrapping_add(s0);
            slot.sum1 += s1;
        }
        true
    }

    /// Streams the Top-`limit` slots ordered by `COUNT(*)` (`descending` or
    /// ascending) directly from this table into `(out_entries, out_accs)` using
    /// a bounded `limit`-element heap and scalar `worst_count` register,
    /// reading only the 4-byte `slot.count` for rejected slots.
    fn top_k_count_entries(
        &self,
        limit: usize,
        descending: bool,
        out_entries: &mut Vec<FixedEntry>,
        out_accs: &mut Vec<AccSlot>,
    ) {
        if limit == 0 || self.table.is_empty() {
            return;
        }
        let mut heap: Vec<Int64Int32CountSumAvgSlot> =
            Vec::with_capacity(limit.min(self.table.len()));
        if descending {
            let mut worst_count = 0_u32;
            self.table.for_each(|slot| {
                let c = slot.count;
                if c <= worst_count && heap.len() == limit {
                    return;
                }
                if heap.len() < limit {
                    heap.push(*slot);
                    let pos = heap.len() - 1;
                    top_k_slot_sift_up(&mut heap, pos, true, |s| u64::from(s.count));
                    if heap.len() == limit {
                        worst_count = heap[0].count;
                    }
                } else {
                    heap[0] = *slot;
                    top_k_slot_sift_down(&mut heap, 0, true, |s| u64::from(s.count));
                    worst_count = heap[0].count;
                }
            });
        } else {
            let mut worst_count = u32::MAX;
            self.table.for_each(|slot| {
                let c = slot.count;
                if c >= worst_count && heap.len() == limit {
                    return;
                }
                if heap.len() < limit {
                    heap.push(*slot);
                    let pos = heap.len() - 1;
                    top_k_slot_sift_up(&mut heap, pos, false, |s| u64::from(s.count));
                    if heap.len() == limit {
                        worst_count = heap[0].count;
                    }
                } else {
                    heap[0] = *slot;
                    top_k_slot_sift_down(&mut heap, 0, false, |s| u64::from(s.count));
                    worst_count = heap[0].count;
                }
            });
        }
        out_entries.reserve(heap.len());
        out_accs.reserve(heap.len() * 3);
        for slot in heap {
            let base = out_accs.len();
            let (entry, accs) = slot.into_entry_and_accs(base);
            out_entries.push(entry);
            out_accs.extend_from_slice(&accs);
        }
    }

    /// Collects all occupied slots into `(out_entries, out_accs)` for general
    /// Top-K or batch materialization.
    fn drain_to_entries(&self, out_entries: &mut Vec<FixedEntry>, out_accs: &mut Vec<AccSlot>) {
        out_entries.clear();
        out_accs.clear();
        out_entries.reserve(self.table.len());
        out_accs.reserve(self.table.len() * 3);
        self.table.for_each(|&slot| {
            let base = out_accs.len();
            let (entry, accs) = slot.into_entry_and_accs(base);
            out_entries.push(entry);
            out_accs.extend_from_slice(&accs);
        });
    }
}

/// Sifts `pos` up in a bounded count-ordered heap of inline slots where
/// `heap[0]` is always the current K-th *worst* slot (smallest `count` when
/// `descending`, largest `count` when ascending).
#[inline]
fn top_k_slot_sift_up<T, F>(heap: &mut [T], mut pos: usize, descending: bool, get_count: F)
where
    F: Fn(&T) -> u64,
{
    while pos > 0 {
        let parent = (pos - 1) / 2;
        let c_pos = get_count(&heap[pos]);
        let c_parent = get_count(&heap[parent]);
        let pos_is_worse = if descending {
            c_pos < c_parent
        } else {
            c_pos > c_parent
        };
        if pos_is_worse {
            heap.swap(pos, parent);
            pos = parent;
        } else {
            break;
        }
    }
}

/// Sifts `pos` down in a bounded count-ordered heap of inline slots where
/// `heap[0]` is always the current K-th *worst* slot.
#[inline]
fn top_k_slot_sift_down<T, F>(heap: &mut [T], mut pos: usize, descending: bool, get_count: F)
where
    F: Fn(&T) -> u64,
{
    let len = heap.len();
    loop {
        let left = 2 * pos + 1;
        if left >= len {
            break;
        }
        let right = left + 1;
        let worst_child = if right < len {
            let c_left = get_count(&heap[left]);
            let c_right = get_count(&heap[right]);
            if (descending && c_right < c_left) || (!descending && c_right > c_left) {
                right
            } else {
                left
            }
        } else {
            left
        };
        let c_child = get_count(&heap[worst_child]);
        let c_pos = get_count(&heap[pos]);
        if (descending && c_child < c_pos) || (!descending && c_child > c_pos) {
            heap.swap(pos, worst_child);
            pos = worst_child;
        } else {
            break;
        }
    }
}

/// Compact 16-byte `(RegionID, UserID)` pair used for lock-free partitioned
/// `COUNT(DISTINCT i64)` deduplication on `KeyShape::SingleInt32` (`Q08`, `Q09`).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
struct DistinctI32I64 {
    distinct_val: i64,
    k1: i32,
    /// `0` when `k1` is non-null, `2` when `k1` is SQL `NULL`.
    null_bit: u8,
    _pad: [u8; 3],
}

impl DistinctI32I64 {
    /// Computes the 64-bit routing hash for this `(group_i32, distinct_i64)` pair.
    #[inline]
    fn hash(self) -> u64 {
        hash_i64_i32(self.distinct_val, self.k1, self.null_bit)
    }
}

/// Compact 16-byte `(merged_group_idx, distinct_val)` pair used for Phase 2
/// `COUNT(DISTINCT i64)` deduplication on `KeyShape::SingleUtf8View` (`Q13`).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
struct DistinctGroupI64 {
    distinct_val: i64,
    group_idx: u32,
    _pad: u32,
}

impl DistinctGroupI64 {
    /// Computes the 64-bit routing hash for this `(group_idx, distinct_i64)` pair.
    #[inline]
    fn hash(self) -> u64 {
        let h0 = mix64(
            self.distinct_val
                .cast_unsigned()
                .wrapping_add(0x9e37_79b9_7f4a_7c15),
        );
        let h1 = mix64(u64::from(self.group_idx).wrapping_add(0x517c_c1b7_2722_0a95));
        mix64(h0 ^ h1.rotate_left(29))
    }
}

/// Direct-indexed flat-array accumulator for file-wide `DictArray` `Int32` keys
/// such as `RegionID` (`Q08`, `Q09`), avoiding all hashing and probing on the
/// hot path.
///
/// Keyed by [`VortexArrayRef::ptr_eq`] on `DictArray::values()`. The last slot
/// (`dict_values.len()`) accumulates SQL `NULL` keys.
struct DirectDictI32Acc {
    source_values: VortexArrayRef,
    dict_values: Vec<Option<i32>>,
    seen: Vec<bool>,
    counts: Vec<u64>,
    slots: Vec<AccSlot>,
    num_aggs: usize,
}

impl DirectDictI32Acc {
    /// Decodes `values_arr` once and allocates flat direct-indexed buffers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] if Vortex validity or primitive
    /// execution fails, or [`DataFusionError::Execution`] if `values_arr` is
    /// not an `Int32` array.
    fn try_new(
        values_arr: &VortexArrayRef,
        agg_mode: &AggMode,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Self> {
        let values_mask = values_arr
            .validity()
            .and_then(|v| v.execute_mask(values_arr.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let values_prim = values_arr
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        if values_prim.ptype() != PType::I32 {
            return Err(DataFusionError::Execution(format!(
                "expected Int32 DictArray values for SingleInt32, got {:?}",
                values_prim.ptype()
            )));
        }
        let dict_len = values_prim.len();
        let mut dict_values = Vec::with_capacity(dict_len);
        for (i, &v) in values_prim.as_slice::<i32>().iter().enumerate() {
            dict_values.push(values_mask.value(i).then_some(v));
        }
        let num_aggs = match agg_mode {
            AggMode::Empty | AggMode::CountOnly => 0,
            AggMode::General(ops) => ops.len(),
        };
        let total_slots = dict_len + 1;
        Ok(Self {
            source_values: values_arr.clone(),
            dict_values,
            seen: vec![false; total_slots],
            counts: if matches!(agg_mode, AggMode::CountOnly) {
                vec![0; total_slots]
            } else {
                Vec::new()
            },
            slots: if num_aggs > 0 {
                vec![AccSlot::default(); total_slots * num_aggs]
            } else {
                Vec::new()
            },
            num_aggs,
        })
    }

    /// Returns total heap bytes reserved by this flat direct-indexed accumulator.
    fn allocated_bytes(&self) -> usize {
        self.dict_values.capacity() * size_of::<Option<i32>>()
            + self.seen.capacity() * size_of::<bool>()
            + self.counts.capacity() * size_of::<u64>()
            + self.slots.capacity() * size_of::<AccSlot>()
    }

    /// Flushes all observed dictionary entries into `shards` (at most
    /// `dict_len + 1` entries) and clears `self` for reuse or drop.
    fn flush_into_shards(&mut self, shards: &mut [FixedPhase1Shard], agg_mode: &AggMode) {
        let p = shards.len();
        let dict_len = self.dict_values.len();
        for code in 0..=dict_len {
            if !self.seen[code] {
                continue;
            }
            self.seen[code] = false;
            let opt_k1 = if code < dict_len {
                self.dict_values[code]
            } else {
                None
            };
            let hash = hash_opt_i32(opt_k1);
            let key = FixedKey::from_i32(opt_k1);
            let part = hash_to_partition(hash, p);
            let dst_table = match &mut shards[part] {
                FixedPhase1Shard::Table { table, .. } => table,
                FixedPhase1Shard::Scattered { pre_table, .. }
                | FixedPhase1Shard::ScatteredI64 { pre_table, .. } => pre_table.as_mut(),
            };
            match agg_mode {
                AggMode::Empty => dst_table.insert_empty(hash, key),
                AggMode::CountOnly => {
                    let c = std::mem::take(&mut self.counts[code]);
                    dst_table.insert_count(hash, key, usize::try_from(c).unwrap_or(usize::MAX));
                }
                AggMode::General(ops) => {
                    let base = code * self.num_aggs;
                    dst_table.merge_general(
                        hash,
                        key,
                        ops,
                        &self.slots[base..base + self.num_aggs],
                    );
                    for slot in &mut self.slots[base..base + self.num_aggs] {
                        *slot = AccSlot::default();
                    }
                }
            }
        }
    }
}

/// Compact 16-byte scattered row for non-null `SingleInt64` keys under
/// `AggMode::Empty` or `AggMode::CountOnly` (`Q04`, `Q15`).
#[derive(Clone, Copy)]
#[repr(C)]
struct SingleI64ScatterRow {
    hash: u64,
    k0: i64,
}

/// Compact 24-byte scattered row for high-cardinality fixed-width keys.
///
/// `null_bits` packs:
/// - Bit 0: `k0` is SQL `NULL`
/// - Bit 1: `k1` is SQL `NULL`
/// - Bits 2..7: SQL `NULL` flags for up to 6 non-`COUNT(*)` aggregate inputs
///   in [`ScatterVals::I32`] or [`ScatterVals::I64`].
#[derive(Clone, Copy)]
#[repr(C)]
struct FixedScatterRow {
    hash: u64,
    k0: i64,
    k1: i32,
    /// Run-length count for `CountOnly` pre-aggregated runs (always `>= 1`; `1`
    /// for un-collapsed single rows). Packs into existing struct padding with
    /// zero size increase (24 bytes total).
    count: u16,
    null_bits: u8,
}

impl FixedScatterRow {
    /// Extracts the [`FixedKey`] (masking out any aggregate null bits).
    #[inline]
    const fn fixed_key(self) -> FixedKey {
        FixedKey {
            k0: self.k0,
            k1: self.k1,
            null_bits: self.null_bits & 0x03,
        }
    }
}

/// Compact per-sub-bucket aggregate payload storage for [`FixedPhase1Shard::Scattered`].
///
/// Avoids storing a 16-byte [`AccSlot`] per scattered row: `COUNT(*)` requires
/// 0 bytes, `Int16`/`Int32` inputs store 4 bytes (`i32`), and `Int64` inputs
/// store 8 bytes (`i64`), cutting Q32 scatter traffic by ~4×.
enum ScatterVals {
    /// No aggregate value columns (`AggMode::Empty` or `AggMode::CountOnly`).
    None,
    /// `stride` (`<= 6`) `i32` values per scattered row (`Int16` or `Int32` inputs).
    I32 {
        sub_vals: Vec<Vec<i32>>,
        stride: usize,
    },
    /// `stride` (`<= 6`) `i64` values per scattered row (when any input is `Int64`).
    I64 {
        sub_vals: Vec<Vec<i64>>,
        stride: usize,
    },
    /// General fallback when there are more than 6 value-bearing aggregates.
    General(Vec<Vec<AccSlot>>),
}

impl ScatterVals {
    /// Allocates empty per-sub-bucket payload buffers tailored to `agg_mode`.
    fn new(agg_mode: &AggMode) -> Self {
        let AggMode::General(ops) = agg_mode else {
            return Self::None;
        };
        let mut stride = 0_usize;
        let mut needs_i64 = false;
        for op in ops {
            match op {
                AggOp::CountStar | AggOp::CountDistinctI64 { .. } => {}
                AggOp::Sum { input_type, .. } | AggOp::Avg { input_type, .. } => {
                    stride += 1;
                    if matches!(input_type, IntInputType::Int64) {
                        needs_i64 = true;
                    }
                }
            }
        }
        if stride == 0 {
            Self::None
        } else if stride > 6 {
            Self::General((0..FIXED_SUB_BUCKETS).map(|_| Vec::new()).collect())
        } else if needs_i64 {
            Self::I64 {
                sub_vals: (0..FIXED_SUB_BUCKETS).map(|_| Vec::new()).collect(),
                stride,
            }
        } else {
            Self::I32 {
                sub_vals: (0..FIXED_SUB_BUCKETS).map(|_| Vec::new()).collect(),
                stride,
            }
        }
    }

    /// Returns total heap bytes allocated across all sub-bucket value vectors.
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::None => 0,
            Self::I32 { sub_vals, .. } => sub_vals
                .iter()
                .map(|v| v.capacity() * size_of::<i32>())
                .sum(),
            Self::I64 { sub_vals, .. } => sub_vals
                .iter()
                .map(|v| v.capacity() * size_of::<i64>())
                .sum(),
            Self::General(sub_accs) => sub_accs
                .iter()
                .map(|v| v.capacity() * size_of::<AccSlot>())
                .sum(),
        }
    }
}

/// One Phase 1 partition shard for fixed-width keys, adaptively switching from
/// L2-resident pre-aggregation (`Table`) to 32-way L3-resident scatter
/// (`Scattered` or compact 16-byte `ScatteredI64`) when cardinality is high.
enum FixedPhase1Shard {
    Table {
        table: FixedHashTable,
        rows_seen: u64,
    },
    /// Compact 16-byte scatter path for `SingleInt64` + `Empty`/`CountOnly` (`Q04`, `Q15`).
    ScatteredI64 {
        pre_table: Box<FixedHashTable>,
        sub_rows: Vec<Vec<SingleI64ScatterRow>>,
    },
    Scattered {
        /// Small (`<= ADAPTIVE_SCATTER_THRESHOLD`) pre-aggregated table retained
        /// from before the switch to scatter, folded in Phase 2 without copying.
        pre_table: Box<FixedHashTable>,
        sub_rows: Vec<Vec<FixedScatterRow>>,
        sub_vals: ScatterVals,
    },
}

impl FixedPhase1Shard {
    /// Creates a new shard starting in L2-resident `Table` mode.
    fn new(agg_mode: &AggMode) -> Self {
        Self::Table {
            table: FixedHashTable::new(agg_mode),
            rows_seen: 0,
        }
    }

    /// Returns total heap bytes allocated by this shard.
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Table { table, .. } => table.allocated_bytes(),
            Self::ScatteredI64 {
                pre_table,
                sub_rows,
            } => {
                let r: usize = sub_rows
                    .iter()
                    .map(|v| v.capacity() * size_of::<SingleI64ScatterRow>())
                    .sum();
                pre_table.allocated_bytes() + r
            }
            Self::Scattered {
                pre_table,
                sub_rows,
                sub_vals,
            } => {
                let r: usize = sub_rows
                    .iter()
                    .map(|v| v.capacity() * size_of::<FixedScatterRow>())
                    .sum();
                pre_table.allocated_bytes() + r + sub_vals.allocated_bytes()
            }
        }
    }

    /// Checks whether a `Table` shard has crossed the early low-dedup threshold
    /// (`>= 900` entries in `<= 1024` calls), the standard high-cardinality
    /// threshold (`>= 4096` entries with `> 50%` unique), or the L2-cache hard
    /// cap (`>= 8192` entries with `< 4×` dedup) and transitions it to 32-way
    /// L3-resident flat scatter.
    fn maybe_switch_to_scatter(&mut self, agg_mode: &AggMode, single_i64_compact: bool) {
        let should_switch = match self {
            Self::Table { table, rows_seen } => {
                (table.len() >= ADAPTIVE_SCATTER_EARLY_ENTRIES
                    && *rows_seen <= ADAPTIVE_SCATTER_EARLY_ROWS)
                    || (table.len() >= ADAPTIVE_SCATTER_THRESHOLD
                        && (table.len() as u64) * 2 > *rows_seen)
                    || (table.len() >= ADAPTIVE_SCATTER_HARD_CAP
                        && *rows_seen < (table.len() as u64).saturating_mul(4))
            }
            Self::Scattered { .. } | Self::ScatteredI64 { .. } => false,
        };
        if !should_switch {
            return;
        }
        let placeholder = FixedHashTable::new(agg_mode);
        let old = std::mem::replace(
            self,
            Self::Table {
                table: placeholder,
                rows_seen: 0,
            },
        );
        let pre_table = match old {
            Self::Table { table, .. } => Box::new(table),
            Self::Scattered { pre_table, .. } | Self::ScatteredI64 { pre_table, .. } => pre_table,
        };
        if single_i64_compact {
            let sub_rows = (0..FIXED_SUB_BUCKETS)
                .map(|_| Vec::new())
                .collect::<Vec<_>>();
            *self = Self::ScatteredI64 {
                pre_table,
                sub_rows,
            };
        } else {
            let sub_rows = (0..FIXED_SUB_BUCKETS)
                .map(|_| Vec::new())
                .collect::<Vec<_>>();
            let sub_vals = ScatterVals::new(agg_mode);
            *self = Self::Scattered {
                pre_table,
                sub_rows,
                sub_vals,
            };
        }
    }

    /// Accumulates or scatters one non-null `SingleInt64` row under `Empty` or
    /// `CountOnly`, using compact 16-byte [`SingleI64ScatterRow`]s when scattered.
    #[inline]
    fn add_row_single_i64_non_null(&mut self, hash: u64, k0: i64, agg_mode: &AggMode) {
        let key = FixedKey {
            k0,
            k1: 0,
            null_bits: 0,
        };
        match self {
            Self::Table { table, rows_seen } => {
                *rows_seen = rows_seen.wrapping_add(1);
                if matches!(agg_mode, AggMode::Empty) {
                    table.insert_empty(hash, key);
                } else {
                    table.insert_count(hash, key, 1);
                }
                if table.len() == ADAPTIVE_SCATTER_EARLY_ENTRIES
                    || table.len() == ADAPTIVE_SCATTER_THRESHOLD
                    || table.len() == ADAPTIVE_SCATTER_HARD_CAP
                {
                    self.maybe_switch_to_scatter(agg_mode, true);
                }
            }
            Self::ScatteredI64 { sub_rows, .. } => {
                sub_rows[hash_to_sub_bucket(hash)].push(SingleI64ScatterRow { hash, k0 });
            }
            Self::Scattered { sub_rows, .. } => {
                sub_rows[hash_to_sub_bucket(hash)].push(FixedScatterRow {
                    hash,
                    k0,
                    k1: 0,
                    count: 1,
                    null_bits: 0,
                });
            }
        }
    }

    /// Accumulates or scatters a consecutive run of `count` identical fixed-width
    /// keys under `Empty` or `CountOnly` (used by the empty-string fast path on
    /// `Q16` and `Q18` and non-null `Int64Int32` `Empty`/`CountOnly` ingestion).
    #[inline]
    fn add_count_run(&mut self, hash: u64, key: FixedKey, count: usize, agg_mode: &AggMode) {
        match self {
            Self::Table { table, rows_seen } => {
                // Count lookup/insert calls rather than raw RLE `count`, since
                // consecutive-run collapsing already deduplicated `count` rows
                // into 1 probe and will emit 1 `FixedScatterRow` once scattered.
                *rows_seen = rows_seen.wrapping_add(1);
                if matches!(agg_mode, AggMode::Empty) {
                    table.insert_empty(hash, key);
                } else {
                    table.insert_count(hash, key, count);
                }
                if table.len() == ADAPTIVE_SCATTER_EARLY_ENTRIES
                    || table.len() == ADAPTIVE_SCATTER_THRESHOLD
                    || table.len() == ADAPTIVE_SCATTER_HARD_CAP
                {
                    self.maybe_switch_to_scatter(agg_mode, false);
                }
            }
            Self::Scattered { sub_rows, .. } => {
                let sb = hash_to_sub_bucket(hash);
                if matches!(agg_mode, AggMode::Empty) {
                    sub_rows[sb].push(FixedScatterRow {
                        hash,
                        k0: key.k0,
                        k1: key.k1,
                        count: 1,
                        null_bits: key.null_bits,
                    });
                } else {
                    let mut rem = count;
                    while rem > 0 {
                        let chunk = rem.min(usize::from(u16::MAX));
                        sub_rows[sb].push(FixedScatterRow {
                            hash,
                            k0: key.k0,
                            k1: key.k1,
                            count: u16::try_from(chunk).expect("chunk capped at u16::MAX"),
                            null_bits: key.null_bits,
                        });
                        rem -= chunk;
                    }
                }
            }
            Self::ScatteredI64 { .. } => {}
        }
    }

    /// Accumulates or scatters one row into this fixed-width shard.
    #[inline]
    fn add_row(
        &mut self,
        hash: u64,
        key: FixedKey,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
        row_idx: usize,
    ) {
        match self {
            Self::Table { table, rows_seen } => {
                *rows_seen = rows_seen.wrapping_add(1);
                match agg_mode {
                    AggMode::Empty => table.insert_empty(hash, key),
                    AggMode::CountOnly => table.insert_count(hash, key, 1),
                    AggMode::General(ops) => {
                        let idx = table.get_or_insert(hash, key, true);
                        let base = table.entries[idx].count_or_acc_idx;
                        for (i, op) in ops.iter().enumerate() {
                            let input = agg_cols[i].as_ref().and_then(|c| c.get_i64(row_idx));
                            table.acc_slots[base + i].accumulate_row(*op, input);
                        }
                    }
                }
                if table.len() == ADAPTIVE_SCATTER_EARLY_ENTRIES
                    || table.len() == ADAPTIVE_SCATTER_THRESHOLD
                    || table.len() == ADAPTIVE_SCATTER_HARD_CAP
                {
                    self.maybe_switch_to_scatter(agg_mode, false);
                }
            }
            Self::ScatteredI64 {
                pre_table,
                sub_rows,
            } => {
                if key.null_bits == 0 {
                    sub_rows[hash_to_sub_bucket(hash)]
                        .push(SingleI64ScatterRow { hash, k0: key.k0 });
                } else if matches!(agg_mode, AggMode::Empty) {
                    pre_table.insert_empty(hash, key);
                } else {
                    pre_table.insert_count(hash, key, 1);
                }
            }
            Self::Scattered {
                sub_rows, sub_vals, ..
            } => {
                let sb = hash_to_sub_bucket(hash);
                let mut null_bits = key.null_bits;
                match sub_vals {
                    ScatterVals::None => {}
                    ScatterVals::I32 {
                        sub_vals: vals_vec, ..
                    } => {
                        if let AggMode::General(ops) = agg_mode {
                            let dst = &mut vals_vec[sb];
                            let mut val_idx = 0_u8;
                            for (i, op) in ops.iter().enumerate() {
                                if matches!(op, AggOp::CountStar | AggOp::CountDistinctI64 { .. }) {
                                    continue;
                                }
                                if let Some(v) =
                                    agg_cols[i].as_ref().and_then(|c| c.get_i64(row_idx))
                                {
                                    dst.push(i32::try_from(v).unwrap_or(0));
                                } else {
                                    null_bits |= 1_u8 << (2 + val_idx);
                                    dst.push(0);
                                }
                                val_idx += 1;
                            }
                        }
                    }
                    ScatterVals::I64 {
                        sub_vals: vals_vec, ..
                    } => {
                        if let AggMode::General(ops) = agg_mode {
                            let dst = &mut vals_vec[sb];
                            let mut val_idx = 0_u8;
                            for (i, op) in ops.iter().enumerate() {
                                if matches!(op, AggOp::CountStar | AggOp::CountDistinctI64 { .. }) {
                                    continue;
                                }
                                if let Some(v) =
                                    agg_cols[i].as_ref().and_then(|c| c.get_i64(row_idx))
                                {
                                    dst.push(v);
                                } else {
                                    null_bits |= 1_u8 << (2 + val_idx);
                                    dst.push(0);
                                }
                                val_idx += 1;
                            }
                        }
                    }
                    ScatterVals::General(sub_accs) => {
                        if let AggMode::General(ops) = agg_mode {
                            let dst = &mut sub_accs[sb];
                            for (i, op) in ops.iter().enumerate() {
                                let mut slot = AccSlot::default();
                                let input = agg_cols[i].as_ref().and_then(|c| c.get_i64(row_idx));
                                slot.accumulate_row(*op, input);
                                dst.push(slot);
                            }
                        }
                    }
                }
                sub_rows[sb].push(FixedScatterRow {
                    hash,
                    k0: key.k0,
                    k1: key.k1,
                    count: 1,
                    null_bits,
                });
            }
        }
    }

    /// Fast non-null scatter/insert for `(k0: i64, k1: i32)` with two non-null
    /// `i32`-widened value columns (`Q32` hot path: `COUNT(*), SUM(i16), AVG(i16)`).
    #[inline]
    fn add_row_q32_non_null(
        &mut self,
        hash: u64,
        k0: i64,
        k1: i32,
        vals: (i32, i32),
        ops: &[AggOp],
        agg_mode: &AggMode,
    ) {
        let (v0, v1) = vals;
        let key = FixedKey {
            k0,
            k1,
            null_bits: 0,
        };
        match self {
            Self::Table { table, rows_seen } => {
                *rows_seen = rows_seen.wrapping_add(1);
                let idx = table.get_or_insert(hash, key, true);
                let base = table.entries[idx].count_or_acc_idx;
                let mut vi = 0_usize;
                for (i, op) in ops.iter().enumerate() {
                    let input = match op {
                        AggOp::CountStar | AggOp::CountDistinctI64 { .. } => None,
                        AggOp::Sum { .. } | AggOp::Avg { .. } => {
                            let val = if vi == 0 {
                                i64::from(v0)
                            } else {
                                i64::from(v1)
                            };
                            vi += 1;
                            Some(val)
                        }
                    };
                    table.acc_slots[base + i].accumulate_row(*op, input);
                }
                if table.len() == ADAPTIVE_SCATTER_EARLY_ENTRIES
                    || table.len() == ADAPTIVE_SCATTER_THRESHOLD
                    || table.len() == ADAPTIVE_SCATTER_HARD_CAP
                {
                    self.maybe_switch_to_scatter(agg_mode, false);
                }
            }
            Self::Scattered {
                sub_rows, sub_vals, ..
            } => {
                let sb = hash_to_sub_bucket(hash);
                sub_rows[sb].push(FixedScatterRow {
                    hash,
                    k0,
                    k1,
                    count: 1,
                    null_bits: 0,
                });
                if let ScatterVals::I32 {
                    sub_vals: vals_vec, ..
                } = sub_vals
                {
                    let dst = &mut vals_vec[sb];
                    dst.push(v0);
                    dst.push(v1);
                }
            }
            Self::ScatteredI64 { .. } => {}
        }
    }
}

// ---------------------------------------------------------------------------
// String-Keyed Entries & Zero-Copy 2-Stage Hash Tables
// ---------------------------------------------------------------------------

/// Composite key for string-keyed shapes in Phase 1 (`LocalStrKey`) or
/// Phase 2 (`MergedStrKey`).
#[derive(Clone, Copy)]
struct StrCompositeKey<S> {
    k0: i64,
    k1: i32,
    /// Bit 0 = `k0` is null; Bit 1 = `k1` is null.
    null_bits: u8,
    str_key: S,
}

/// Dense group entry for string-keyed tables.
#[derive(Clone, Copy)]
struct StrEntry<S> {
    hash: u64,
    key: StrCompositeKey<S>,
    count_or_acc_idx: usize,
}

/// Phase 1 local partitioned hash table for string-keyed shapes backed by
/// [`FlatTagTable<u32>`].
///
/// Each worker owns one [`LocalStrHashTable`] per output partition `0..P`,
/// deduplicating keys across the entire worker lifetime without flushing or
/// double-copying arena strings.
struct LocalStrHashTable {
    table: FlatTagTable<u32>,
    entries: Vec<StrEntry<LocalStrKey>>,
    acc_slots: Vec<AccSlot>,
    arena: Vec<u8>,
    /// `(local_entry_idx, non_null_distinct_val)` pairs for `COUNT(DISTINCT i64)`
    /// (`Q13`), empty when no distinct aggregate is active.
    distinct_pairs: Vec<(u32, i64)>,
    num_aggs: usize,
}

impl LocalStrHashTable {
    /// Creates an empty Phase 1 local string-keyed hash table.
    fn new(agg_mode: &AggMode) -> Self {
        Self {
            table: FlatTagTable::new(),
            entries: Vec::new(),
            acc_slots: Vec::new(),
            arena: Vec::new(),
            distinct_pairs: Vec::new(),
            num_aggs: match agg_mode {
                AggMode::Empty | AggMode::CountOnly => 0,
                AggMode::General(ops) => ops.len(),
            },
        }
    }

    /// Returns total heap bytes allocated by this table, its string arena, and
    /// any buffered distinct-value pairs.
    fn allocated_bytes(&self) -> usize {
        self.table.allocation_size()
            + self.entries.capacity() * size_of::<StrEntry<LocalStrKey>>()
            + self.acc_slots.capacity() * size_of::<AccSlot>()
            + self.arena.capacity()
            + self.distinct_pairs.capacity() * size_of::<(u32, i64)>()
    }

    /// Returns the number of distinct entries currently buffered in this L2 table.
    #[inline]
    fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when this L2 table contains no entries.
    #[inline]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Flushes all entries, aggregate slots, arena-backed string bytes, and
    /// distinct pairs from this L2-resident table into per-partition
    /// [`FlushedStrPart`] buffers, then clears the table while retaining its
    /// capacity for L2-hot reuse.
    fn flush_into_parts(&mut self, parts: &mut [FlushedStrPart]) {
        if self.entries.is_empty() {
            return;
        }
        let p = parts.len();
        let has_distinct = !self.distinct_pairs.is_empty();
        let mut remap: Vec<(usize, u32)> = if has_distinct {
            Vec::with_capacity(self.entries.len())
        } else {
            Vec::new()
        };
        let num_aggs = self.num_aggs;
        for entry in &self.entries {
            let part = hash_to_partition(entry.hash, p);
            let dst = &mut parts[part];
            let new_idx = u32::try_from(dst.entries.len()).expect("partition entries fit in u32");
            if has_distinct {
                remap.push((part, new_idx));
            }
            let str_key = if entry.key.str_key.is_inline_or_null() {
                entry.key.str_key
            } else {
                let bytes = entry.key.str_key.as_bytes(&self.arena);
                LocalStrKey::from_opt_bytes(bytes, &mut dst.arena)
            };
            let count_or_acc_idx = if num_aggs > 0 {
                let dst_base = dst.acc_slots.len();
                let src_base = entry.count_or_acc_idx;
                dst.acc_slots
                    .extend_from_slice(&self.acc_slots[src_base..src_base + num_aggs]);
                dst_base
            } else {
                entry.count_or_acc_idx
            };
            dst.entries.push(StrEntry {
                hash: entry.hash,
                key: StrCompositeKey {
                    k0: entry.key.k0,
                    k1: entry.key.k1,
                    null_bits: entry.key.null_bits,
                    str_key,
                },
                count_or_acc_idx,
            });
        }
        if has_distinct {
            for (old_idx, dv) in self.distinct_pairs.drain(..) {
                let (part, new_idx) = remap[old_idx as usize];
                parts[part].distinct_pairs.push((new_idx, dv));
            }
        }
        self.table.clear();
        self.entries.clear();
        self.acc_slots.clear();
        self.arena.clear();
    }

    /// Finds or inserts `(fixed, str_bytes)` with precomputed `hash`.
    #[inline]
    fn get_or_insert(
        &mut self,
        hash: u64,
        fixed: FixedKey,
        str_bytes: Option<&[u8]>,
        is_general: bool,
    ) -> usize {
        let th = table_hash(hash);
        let next_idx = u32::try_from(self.entries.len()).expect("group count fits in u32");
        let entries_ref: &[StrEntry<LocalStrKey>] = &self.entries;
        let arena_ref: &[u8] = &self.arena;
        let (&mut idx, inserted) = self.table.get_or_insert_with(
            th,
            |&idx| {
                let existing = &entries_ref[idx as usize];
                existing.hash == hash
                    && existing.key.k0 == fixed.k0
                    && existing.key.k1 == fixed.k1
                    && existing.key.null_bits == fixed.null_bits
                    && existing.key.str_key.as_bytes(arena_ref) == str_bytes
            },
            |&idx| table_hash(entries_ref[idx as usize].hash),
            || next_idx,
        );
        if inserted {
            let str_key = LocalStrKey::from_opt_bytes(str_bytes, &mut self.arena);
            let count_or_acc_idx = if is_general {
                let base = self.acc_slots.len();
                self.acc_slots
                    .resize(base + self.num_aggs, AccSlot::default());
                base
            } else {
                0
            };
            self.entries.push(StrEntry {
                hash,
                key: StrCompositeKey {
                    k0: fixed.k0,
                    k1: fixed.k1,
                    null_bits: fixed.null_bits,
                    str_key,
                },
                count_or_acc_idx,
            });
        }
        idx as usize
    }

    /// Fast path for pre-constructed inline or `NULL` [`LocalStrKey`] values
    /// (e.g. `SearchPhrase == ""` in `Q16`/`Q18`): compares `(len, data)`
    /// directly without touching the byte arena.
    #[inline]
    fn get_or_insert_inline(
        &mut self,
        hash: u64,
        fixed: FixedKey,
        inline_key: LocalStrKey,
        is_general: bool,
    ) -> usize {
        debug_assert!(inline_key.is_inline_or_null());
        let th = table_hash(hash);
        let next_idx = u32::try_from(self.entries.len()).expect("group count fits in u32");
        let entries_ref: &[StrEntry<LocalStrKey>] = &self.entries;
        let (&mut idx, inserted) = self.table.get_or_insert_with(
            th,
            |&idx| {
                let existing = &entries_ref[idx as usize];
                existing.hash == hash
                    && existing.key.k0 == fixed.k0
                    && existing.key.k1 == fixed.k1
                    && existing.key.null_bits == fixed.null_bits
                    && existing.key.str_key.len == inline_key.len
                    && existing.key.str_key.data == inline_key.data
            },
            |&idx| table_hash(entries_ref[idx as usize].hash),
            || next_idx,
        );
        if inserted {
            let count_or_acc_idx = if is_general {
                let base = self.acc_slots.len();
                self.acc_slots
                    .resize(base + self.num_aggs, AccSlot::default());
                base
            } else {
                0
            };
            self.entries.push(StrEntry {
                hash,
                key: StrCompositeKey {
                    k0: fixed.k0,
                    k1: fixed.k1,
                    null_bits: fixed.null_bits,
                    str_key: inline_key,
                },
                count_or_acc_idx,
            });
        }
        idx as usize
    }

    /// Adds `delta` to the count of `(fixed, str_bytes)`, inserting if absent.
    #[inline]
    fn add_count(&mut self, hash: u64, fixed: FixedKey, str_bytes: Option<&[u8]>, delta: usize) {
        let idx = self.get_or_insert(hash, fixed, str_bytes, false);
        self.entries[idx].count_or_acc_idx = self.entries[idx].count_or_acc_idx.wrapping_add(delta);
    }

    /// Adds `delta` to the count of an inline/null [`LocalStrKey`], inserting if absent.
    #[inline]
    fn add_count_inline(
        &mut self,
        hash: u64,
        fixed: FixedKey,
        inline_key: LocalStrKey,
        delta: usize,
    ) {
        let idx = self.get_or_insert_inline(hash, fixed, inline_key, false);
        self.entries[idx].count_or_acc_idx = self.entries[idx].count_or_acc_idx.wrapping_add(delta);
    }

    /// Accumulates one row's key and aggregate inputs into this local table,
    /// returning the entry index in `self.entries`.
    #[inline]
    fn add_row(
        &mut self,
        hash: u64,
        fixed: FixedKey,
        str_bytes: Option<&[u8]>,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
        row_idx: usize,
    ) -> usize {
        match agg_mode {
            AggMode::Empty => self.get_or_insert(hash, fixed, str_bytes, false),
            AggMode::CountOnly => {
                let idx = self.get_or_insert(hash, fixed, str_bytes, false);
                self.entries[idx].count_or_acc_idx =
                    self.entries[idx].count_or_acc_idx.wrapping_add(1);
                idx
            }
            AggMode::General(ops) => {
                let idx = self.get_or_insert(hash, fixed, str_bytes, true);
                let base = self.entries[idx].count_or_acc_idx;
                for (i, op) in ops.iter().enumerate() {
                    if matches!(op, AggOp::CountDistinctI64 { .. }) {
                        continue;
                    }
                    let input = agg_cols[i].as_ref().and_then(|c| c.get_i64(row_idx));
                    self.acc_slots[base + i].accumulate_row(*op, input);
                }
                idx
            }
        }
    }

    /// Accumulates one row with a pre-built inline or `NULL` [`LocalStrKey`],
    /// returning the entry index in `self.entries`.
    #[inline]
    fn add_row_inline(
        &mut self,
        hash: u64,
        fixed: FixedKey,
        inline_key: LocalStrKey,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
        row_idx: usize,
    ) -> usize {
        match agg_mode {
            AggMode::Empty => self.get_or_insert_inline(hash, fixed, inline_key, false),
            AggMode::CountOnly => {
                let idx = self.get_or_insert_inline(hash, fixed, inline_key, false);
                self.entries[idx].count_or_acc_idx =
                    self.entries[idx].count_or_acc_idx.wrapping_add(1);
                idx
            }
            AggMode::General(ops) => {
                let idx = self.get_or_insert_inline(hash, fixed, inline_key, true);
                let base = self.entries[idx].count_or_acc_idx;
                for (i, op) in ops.iter().enumerate() {
                    if matches!(op, AggOp::CountDistinctI64 { .. }) {
                        continue;
                    }
                    let input = agg_cols[i].as_ref().and_then(|c| c.get_i64(row_idx));
                    self.acc_slots[base + i].accumulate_row(*op, input);
                }
                idx
            }
        }
    }
}

/// Phase 2 zero-copy merged hash table for string-keyed shapes backed by
/// [`FlatTagTable<u32>`].
struct MergedStrHashTable {
    table: FlatTagTable<u32>,
    entries: Vec<StrEntry<MergedStrKey>>,
    acc_slots: Vec<AccSlot>,
    arenas: Vec<Vec<u8>>,
    num_aggs: usize,
}

impl MergedStrHashTable {
    /// Creates a Phase 2 merged table owning the Phase 1 worker string arenas.
    fn new(agg_mode: &AggMode, arenas: Vec<Vec<u8>>, estimated_entries: usize) -> Self {
        let num_aggs = match agg_mode {
            AggMode::Empty | AggMode::CountOnly => 0,
            AggMode::General(ops) => ops.len(),
        };
        Self {
            table: FlatTagTable::with_capacity(estimated_entries.max(64)),
            entries: Vec::with_capacity(estimated_entries),
            acc_slots: Vec::with_capacity(estimated_entries.saturating_mul(num_aggs)),
            arenas,
            num_aggs,
        }
    }

    /// Resets entries, accumulators, and control tags in place so the table can
    /// be reused across all 32 L3-resident sub-buckets without freeing or
    /// reallocating large buffers.
    fn clear_for_reuse(&mut self) {
        self.table.clear();
        self.entries.clear();
        self.acc_slots.clear();
    }

    /// Issues a non-faulting software prefetch for the [`FlatTagTable`] control
    /// and slot cache lines corresponding to `hash`.
    #[inline]
    fn prefetch(&self, hash: u64) {
        self.table.prefetch(table_hash(hash));
    }

    /// Returns bytes allocated solely by the Phase 2 hash table structures
    /// (`table`, `entries`, `acc_slots`), excluding `arenas` which remain
    /// accounted under the transferred Phase 1 [`MemoryReservation`]s.
    fn table_only_allocated_bytes(&self) -> usize {
        self.table.allocation_size()
            + self.entries.capacity() * size_of::<StrEntry<MergedStrKey>>()
            + self.acc_slots.capacity() * size_of::<AccSlot>()
    }

    /// Merges one Phase 1 entry into this Phase 2 table without copying any
    /// string bytes and without re-hashing, returning the merged entry index.
    #[inline]
    fn merge_entry(
        &mut self,
        worker_idx: u32,
        entry: StrEntry<LocalStrKey>,
        agg_mode: &AggMode,
        src_acc_slots: &[AccSlot],
    ) -> u32 {
        let merged_str = entry.key.str_key.into_merged(worker_idx);
        let th = table_hash(entry.hash);
        let next_idx = u32::try_from(self.entries.len()).expect("group count fits in u32");
        let entries_ref: &[StrEntry<MergedStrKey>] = &self.entries;
        let arenas_ref: &[Vec<u8>] = &self.arenas;
        let (&mut idx, inserted) = self.table.get_or_insert_with(
            th,
            |&idx| {
                let existing = &entries_ref[idx as usize];
                existing.hash == entry.hash
                    && existing.key.k0 == entry.key.k0
                    && existing.key.k1 == entry.key.k1
                    && existing.key.null_bits == entry.key.null_bits
                    && existing.key.str_key.as_bytes(arenas_ref) == merged_str.as_bytes(arenas_ref)
            },
            |&idx| table_hash(entries_ref[idx as usize].hash),
            || next_idx,
        );
        if inserted {
            let count_or_acc_idx = match agg_mode {
                AggMode::Empty => 0,
                AggMode::CountOnly => entry.count_or_acc_idx,
                AggMode::General(_) => {
                    let base = self.acc_slots.len();
                    let src_base = entry.count_or_acc_idx;
                    self.acc_slots
                        .extend_from_slice(&src_acc_slots[src_base..src_base + self.num_aggs]);
                    base
                }
            };
            self.entries.push(StrEntry {
                hash: entry.hash,
                key: StrCompositeKey {
                    k0: entry.key.k0,
                    k1: entry.key.k1,
                    null_bits: entry.key.null_bits,
                    str_key: merged_str,
                },
                count_or_acc_idx,
            });
        } else {
            let existing = &mut self.entries[idx as usize];
            match agg_mode {
                AggMode::Empty => {}
                AggMode::CountOnly => {
                    existing.count_or_acc_idx = existing
                        .count_or_acc_idx
                        .wrapping_add(entry.count_or_acc_idx);
                }
                AggMode::General(ops) => {
                    let dst_base = existing.count_or_acc_idx;
                    let src_base = entry.count_or_acc_idx;
                    for (i, op) in ops.iter().enumerate() {
                        self.acc_slots[dst_base + i].merge(*op, src_acc_slots[src_base + i]);
                    }
                }
            }
        }
        idx
    }
}

/// One unique compressed `OnPair` token sequence within a single Vortex chunk.
#[derive(Clone, Copy)]
struct OnPairChunkGroup {
    code_hash: u64,
    first_row: u32,
    count: u64,
}

/// Reusable chunk-local L2 hash table collapsing duplicate `OnPair` token
/// sequences in compressed domain before decoding each unique string once.
struct OnPairChunkPreAgg {
    table: FlatTagTable<u32>,
    groups: Vec<OnPairChunkGroup>,
    decode_scratch: Vec<u8>,
    code_bytes_scratch: Vec<u8>,
}

impl OnPairChunkPreAgg {
    /// Creates an empty reusable compressed-domain pre-aggregation scratchpad.
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            groups: Vec::new(),
            decode_scratch: Vec::new(),
            code_bytes_scratch: Vec::new(),
        }
    }

    /// Clears per-chunk entries while preserving allocated L2 capacity.
    fn clear_for_reuse(&mut self) {
        self.table.clear();
        self.groups.clear();
    }

    /// Returns total heap bytes reserved by this scratchpad.
    fn allocated_bytes(&self) -> usize {
        self.table.allocation_size()
            + self.groups.capacity() * size_of::<OnPairChunkGroup>()
            + self.decode_scratch.capacity()
            + self.code_bytes_scratch.capacity()
    }
}

/// Lazily resolved dictionary entry for string keys in `DictArray` fast paths
/// (`Q16`, `Q17`, `Q18`, `Q13`, and `SingleUtf8View` aggregates).
#[derive(Clone, Copy)]
enum LazyDictStr {
    /// Not yet referenced by any row in the current dictionary lifetime.
    Unresolved,
    /// SQL `NULL` (hash = [`STR_NULL_HASH`]).
    Null,
    /// Inline string (`<= 12` bytes, including `""`) with precomputed hash and
    /// [`LocalStrKey`].
    Inline { hash: u64, key: LocalStrKey },
    /// Arena-backed string (`> 12` bytes) with precomputed hash.
    Long { hash: u64 },
}

impl LazyDictStr {
    /// Resolves `cache[idx]` lazily on first reference, hashing `values[idx]`
    /// at most once across all chunks sharing this dictionary.
    #[inline]
    fn resolve(
        cache: &mut [Self],
        idx: usize,
        values: &VarBinViewArray,
        values_validity: &Mask,
        byte_hasher: &LocalByteHasher,
    ) -> Self {
        let entry = cache[idx];
        if !matches!(entry, Self::Unresolved) {
            return entry;
        }
        let resolved = if values_validity.value(idx) {
            let bytes = varbinview_bytes_at(values, idx);
            let hash = byte_hasher.hash_bytes(bytes);
            if bytes.len() <= INLINE_STR_MAX {
                Self::Inline {
                    hash,
                    key: LocalStrKey::from_inline_bytes(bytes),
                }
            } else {
                Self::Long { hash }
            }
        } else {
            Self::Null
        };
        cache[idx] = resolved;
        resolved
    }
}

/// Returns the heap byte footprint of a decoded `VarBinViewArray` plus its
/// materialized validity [`Mask`].
fn varbinview_decoded_bytes(values: &VarBinViewArray, validity: &Mask) -> usize {
    let views_bytes = values.views().len().saturating_mul(16);
    let data_bytes: usize = values
        .data_buffers()
        .iter()
        .map(vortex::array::buffer::BufferHandle::len)
        .sum();
    let mask_bytes = match validity {
        Mask::AllTrue(_) | Mask::AllFalse(_) => 0,
        Mask::Values(v) => v.bit_buffer().len().div_ceil(8),
    };
    views_bytes
        .saturating_add(data_bytes)
        .saturating_add(mask_bytes)
}

/// Cached decoded dictionary values and lazily-populated per-entry hash/inline
/// metadata for one shared `DictArray::values()` array.
struct CachedDictValues {
    source_values: VortexArrayRef,
    values: VarBinViewArray,
    values_validity: Mask,
    decoded_bytes: usize,
    lazy: Vec<LazyDictStr>,
    /// Dictionary code corresponding to the non-null empty string `""`, if
    /// present in `values` (checked once per shared dictionary).
    empty_code: Option<u32>,
}

impl CachedDictValues {
    /// Returns total heap bytes reserved by this cached dictionary.
    fn allocated_bytes(&self) -> usize {
        self.decoded_bytes
            .saturating_add(self.lazy.capacity() * size_of::<LazyDictStr>())
    }

    /// Resolves `self.lazy[idx]` lazily on first reference.
    #[inline]
    fn resolve(&mut self, idx: usize, byte_hasher: &LocalByteHasher) -> LazyDictStr {
        LazyDictStr::resolve(
            &mut self.lazy,
            idx,
            &self.values,
            &self.values_validity,
            byte_hasher,
        )
    }
}

/// Small per-worker MRU cache of decoded string dictionary values keyed by
/// [`VortexArrayRef::ptr_eq`].
#[derive(Default)]
struct DictValuesCache {
    entries: Vec<CachedDictValues>,
}

impl DictValuesCache {
    /// Returns total heap bytes reserved by all cached dictionaries.
    fn allocated_bytes(&self) -> usize {
        self.entries
            .iter()
            .map(CachedDictValues::allocated_bytes)
            .sum()
    }

    /// Drops all cached dictionaries and their retained `VortexArrayRef` handles.
    fn clear(&mut self) {
        self.entries.clear();
    }

    /// Looks up `values_arr` by `Arc` pointer identity, decoding and caching it
    /// on miss (evicting the least-recently-used entry past [`DICT_CACHE_CAPACITY`]).
    ///
    /// Returns `(&mut CachedDictValues, was_cache_hit)` so callers can detect
    /// repeated shared dictionaries and keep them on the L2 pre-aggregation path.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] if Vortex `VarBinViewArray` or
    /// validity mask execution fails.
    fn get_or_decode(
        &mut self,
        values_arr: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<(&mut CachedDictValues, bool)> {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| VortexArrayRef::ptr_eq(&e.source_values, values_arr))
        {
            if pos != 0 {
                let entry = self.entries.remove(pos);
                self.entries.insert(0, entry);
            }
            return Ok((&mut self.entries[0], true));
        }
        let values = values_arr
            .clone()
            .execute::<VarBinViewArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let values_validity = values
            .validity()
            .and_then(|v| v.execute_mask(values.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let decoded_bytes = varbinview_decoded_bytes(&values, &values_validity);
        let empty_code = (0..values.len()).find_map(|idx| {
            (values_validity.value(idx) && varbinview_bytes_at(&values, idx).is_empty())
                .then(|| u32::try_from(idx).ok())
                .flatten()
        });
        let lazy = vec![LazyDictStr::Unresolved; values.len()];
        if self.entries.len() >= DICT_CACHE_CAPACITY {
            self.entries.pop();
        }
        self.entries.insert(
            0,
            CachedDictValues {
                source_values: values_arr.clone(),
                values,
                values_validity,
                decoded_bytes,
                lazy,
                empty_code,
            },
        );
        Ok((&mut self.entries[0], false))
    }
}

// ---------------------------------------------------------------------------
// Phase 1 Worker & Shared Coordinator
// ---------------------------------------------------------------------------

/// Dense partitioned Phase 1 string output buffer handed to Phase 2 without
/// carrying any hash-table bucket array.
#[derive(Default)]
struct FlushedStrPart {
    entries: Vec<StrEntry<LocalStrKey>>,
    acc_slots: Vec<AccSlot>,
    arena: Vec<u8>,
    distinct_pairs: Vec<(u32, i64)>,
}

impl FlushedStrPart {
    /// Returns total heap bytes allocated by this partition buffer and its
    /// string arena.
    fn allocated_bytes(&self) -> usize {
        self.entries.capacity() * size_of::<StrEntry<LocalStrKey>>()
            + self.acc_slots.capacity() * size_of::<AccSlot>()
            + self.arena.capacity()
            + self.distinct_pairs.capacity() * size_of::<(u32, i64)>()
    }

    /// Appends a pre-counted inline/null string entry directly to this
    /// partition buffer without touching the L2 hash table.
    #[inline]
    fn push_count_inline(
        &mut self,
        hash: u64,
        fixed: FixedKey,
        str_key: LocalStrKey,
        count: usize,
        is_empty_agg: bool,
    ) {
        self.entries.push(StrEntry {
            hash,
            key: StrCompositeKey {
                k0: fixed.k0,
                k1: fixed.k1,
                null_bits: fixed.null_bits,
                str_key,
            },
            count_or_acc_idx: if is_empty_agg { 0 } else { count },
        });
    }

    /// Appends a pre-counted arena-backed string entry directly to this
    /// partition buffer, copying bytes once straight into `self.arena`.
    #[inline]
    fn push_count_bytes(
        &mut self,
        hash: u64,
        fixed: FixedKey,
        bytes: Option<&[u8]>,
        count: usize,
        is_empty_agg: bool,
    ) {
        let str_key = LocalStrKey::from_opt_bytes(bytes, &mut self.arena);
        self.push_count_inline(hash, fixed, str_key, count, is_empty_agg);
    }
}

/// Partitioned Phase 1 output handed to one Phase 2 output partition.
enum PartitionInputs {
    Global(Vec<GlobalAcc>),
    Fixed {
        shards: Vec<FixedPhase1Shard>,
        reservations: Vec<MemoryReservation>,
    },
    Str {
        shards: Vec<FlushedStrPart>,
        /// Disjoint fixed-width shards holding `str == ""` groups for composite
        /// `Int64Utf8View` / `Int64Int32Utf8View` `Empty`/`CountOnly` queries.
        empty_shards: Vec<FixedPhase1Shard>,
        reservations: Vec<MemoryReservation>,
    },
    /// Pre-materialized exact result batch produced by the `Q17` unordered-limit
    /// locked-key semi-join fast path (`Some` on partition 0, `None` on others).
    ReadyBatch(Option<RecordBatch>),
}

/// Phase 1 error preserved across all waiting output partitions.
#[derive(Clone)]
enum Phase1Error {
    ResourcesExhausted(String),
    Execution(String),
}

impl Phase1Error {
    /// Preserves [`DataFusionError::ResourcesExhausted`] across waiting partitions.
    fn from_df(err: DataFusionError) -> Self {
        match err {
            DataFusionError::ResourcesExhausted(msg) => Self::ResourcesExhausted(msg),
            other => Self::Execution(other.to_string()),
        }
    }

    /// Converts this shared Phase 1 error back into a [`DataFusionError`].
    fn into_df(self) -> DataFusionError {
        match self {
            Self::ResourcesExhausted(msg) => DataFusionError::ResourcesExhausted(msg),
            Self::Execution(msg) => DataFusionError::Execution(msg),
        }
    }
}

/// Shared Phase 1 completion state owned by one [`VortexAggregateExec`].
struct Phase1Result {
    partitions: Vec<Mutex<Option<PartitionInputs>>>,
}

/// Per-worker Phase 1 accumulator state.
enum WorkerState {
    Global {
        acc: GlobalAcc,
        /// Partitioned non-null `i64` values for global `COUNT(DISTINCT i64)` (`Q04`).
        distinct_parts: Vec<Vec<i64>>,
        /// Last non-null `i64` distinct value scattered by this worker for
        /// 1-register consecutive-run deduplication on sorted streams.
        prev_distinct_i64: Option<i64>,
        reservation: Option<MemoryReservation>,
    },
    Fixed {
        shards: Vec<FixedPhase1Shard>,
        /// Direct-indexed flat accumulator for file-wide `Int32` `DictArray`s (`RegionID`).
        direct_dict_i32: Option<DirectDictI32Acc>,
        /// Partitioned `(RegionID, UserID)` pairs for `SingleInt32` + `COUNT(DISTINCT i64)`
        /// (`Q08`, `Q09`).
        distinct_i32_parts: Vec<Vec<DistinctI32I64>>,
        /// Last `(k1, null_bit, distinct_val)` scattered by this worker for
        /// 1-register consecutive-run deduplication (`Q08`, `Q09`).
        prev_distinct_i32_pair: Option<(i32, u8, i64)>,
        reservation: MemoryReservation,
    },
    Str {
        /// Single L2-resident pre-aggregation table (`<= 16,384` entries, ~512 KiB)
        /// that absorbs repeated keys in L2 cache before flushing into `parts`.
        l2_table: LocalStrHashTable,
        /// Dense partitioned Phase 1 output buffers (`0..P`) handed to Phase 2.
        parts: Vec<FlushedStrPart>,
        /// Dedicated fixed-width partitioned shards for `str == ""` on composite
        /// `(i64, str)` / `(i64, i32, str)` `Empty`/`CountOnly` queries (`Q16`, `Q18`).
        empty_str_shards: Vec<FixedPhase1Shard>,
        /// Small MRU cache of decoded `DictArray::values()` keyed by `Arc` pointer.
        dict_cache: DictValuesCache,
        /// Fixed-seed AES-NI byte hasher shared identically across all workers.
        byte_hasher: LocalByteHasher,
        /// Reusable chunk-local compressed-domain pre-aggregator for `OnPair` columns.
        onpair_scratch: Box<OnPairChunkPreAgg>,
        /// Last `(l2_entry_idx, distinct_i64)` pushed to `l2_table.distinct_pairs`
        /// for 1-register consecutive-run deduplication (`Q13`), cleared on flush.
        prev_distinct_str: Option<(u32, i64)>,
        reservation: MemoryReservation,
    },
}

impl WorkerState {
    /// Initializes one Phase 1 worker's partitioned state and memory reservation.
    fn new(
        key_shape: &KeyShape,
        agg_mode: &AggMode,
        output_partitions: usize,
        distinct_partitions: usize,
        context: &Arc<TaskContext>,
        worker_idx: usize,
    ) -> Self {
        let has_distinct = agg_mode.has_count_distinct();
        match key_shape {
            KeyShape::Empty => {
                let (distinct_parts, reservation) = if has_distinct {
                    let p = distinct_partitions.max(1);
                    let res = MemoryConsumer::new(format!("VortexAggregateExec[p1:{worker_idx}]"))
                        .register(context.memory_pool());
                    ((0..p).map(|_| Vec::new()).collect(), Some(res))
                } else {
                    (Vec::new(), None)
                };
                Self::Global {
                    acc: GlobalAcc::new(agg_mode),
                    distinct_parts,
                    prev_distinct_i64: None,
                    reservation,
                }
            }
            KeyShape::SingleInt32 { .. }
            | KeyShape::SingleInt64 { .. }
            | KeyShape::Int64Int32 { .. } => {
                let shards = (0..output_partitions)
                    .map(|_| FixedPhase1Shard::new(agg_mode))
                    .collect();
                let distinct_i32_parts = if has_distinct {
                    (0..distinct_partitions.max(1))
                        .map(|_| Vec::new())
                        .collect()
                } else {
                    Vec::new()
                };
                let reservation =
                    MemoryConsumer::new(format!("VortexAggregateExec[p1:{worker_idx}]"))
                        .register(context.memory_pool());
                Self::Fixed {
                    shards,
                    direct_dict_i32: None,
                    distinct_i32_parts,
                    prev_distinct_i32_pair: None,
                    reservation,
                }
            }
            KeyShape::SingleUtf8View { .. }
            | KeyShape::Int64Utf8View { .. }
            | KeyShape::Int64Int32Utf8View { .. } => {
                let parts = (0..output_partitions)
                    .map(|_| FlushedStrPart::default())
                    .collect();
                let use_empty_str_split =
                    matches!(
                        key_shape,
                        KeyShape::Int64Utf8View { .. } | KeyShape::Int64Int32Utf8View { .. }
                    ) && matches!(agg_mode, AggMode::Empty | AggMode::CountOnly);
                let empty_str_shards = if use_empty_str_split {
                    (0..output_partitions)
                        .map(|_| FixedPhase1Shard::new(agg_mode))
                        .collect()
                } else {
                    Vec::new()
                };
                let reservation =
                    MemoryConsumer::new(format!("VortexAggregateExec[p1:{worker_idx}]"))
                        .register(context.memory_pool());
                Self::Str {
                    l2_table: LocalStrHashTable::new(agg_mode),
                    parts,
                    empty_str_shards,
                    dict_cache: DictValuesCache::default(),
                    byte_hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
                    onpair_scratch: Box::new(OnPairChunkPreAgg::new()),
                    prev_distinct_str: None,
                    reservation,
                }
            }
        }
    }

    /// Updates the worker's [`MemoryReservation`] when `force` is `true`, on
    /// the first non-zero allocation, or when allocated bytes have drifted by
    /// at least [`MEMORY_SYNC_GRANULARITY`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// rejects the reservation resize.
    fn sync_memory(&mut self, force: bool) -> DataFusionResult<()> {
        match self {
            Self::Global {
                distinct_parts,
                reservation: Some(res),
                ..
            } => {
                let bytes: usize = distinct_parts
                    .iter()
                    .map(|v| v.capacity() * size_of::<i64>())
                    .sum();
                let reserved = res.size();
                if force
                    || (reserved == 0 && bytes > 0)
                    || bytes.abs_diff(reserved) >= MEMORY_SYNC_GRANULARITY
                {
                    res.try_resize(bytes)?;
                }
                Ok(())
            }
            Self::Global {
                reservation: None, ..
            } => Ok(()),
            Self::Fixed {
                shards,
                direct_dict_i32,
                distinct_i32_parts,
                reservation,
                ..
            } => {
                let shard_bytes: usize = shards.iter().map(FixedPhase1Shard::allocated_bytes).sum();
                let dict_bytes = direct_dict_i32
                    .as_ref()
                    .map_or(0, DirectDictI32Acc::allocated_bytes);
                let distinct_bytes: usize = distinct_i32_parts
                    .iter()
                    .map(|v| v.capacity() * size_of::<DistinctI32I64>())
                    .sum();
                let bytes = shard_bytes + dict_bytes + distinct_bytes;
                let reserved = reservation.size();
                if force
                    || (reserved == 0 && bytes > 0)
                    || bytes.abs_diff(reserved) >= MEMORY_SYNC_GRANULARITY
                {
                    reservation.try_resize(bytes)?;
                }
                Ok(())
            }
            Self::Str {
                l2_table,
                parts,
                empty_str_shards,
                dict_cache,
                onpair_scratch,
                reservation,
                ..
            } => {
                let parts_bytes: usize = parts.iter().map(FlushedStrPart::allocated_bytes).sum();
                let empty_bytes: usize = empty_str_shards
                    .iter()
                    .map(FixedPhase1Shard::allocated_bytes)
                    .sum();
                let bytes = l2_table.allocated_bytes()
                    + parts_bytes
                    + empty_bytes
                    + dict_cache.allocated_bytes()
                    + onpair_scratch.allocated_bytes();
                let reserved = reservation.size();
                if force
                    || (reserved == 0 && bytes > 0)
                    || bytes.abs_diff(reserved) >= MEMORY_SYNC_GRANULARITY
                {
                    reservation.try_resize(bytes)?;
                }
                Ok(())
            }
        }
    }

    /// Flushes any direct-indexed dictionary accumulators and drops temporary
    /// worker caches at EOF before handing off to Phase 2.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the final memory
    /// reservation sync exceeds the memory pool.
    fn finish(&mut self, agg_mode: &AggMode) -> DataFusionResult<()> {
        match self {
            Self::Global { .. } => {}
            Self::Fixed {
                shards,
                direct_dict_i32,
                ..
            } => {
                if let Some(mut dict_acc) = direct_dict_i32.take() {
                    dict_acc.flush_into_shards(shards, agg_mode);
                }
            }
            Self::Str {
                l2_table,
                parts,
                dict_cache,
                onpair_scratch,
                prev_distinct_str,
                ..
            } => {
                if !l2_table.is_empty() {
                    l2_table.flush_into_parts(parts);
                }
                *l2_table = LocalStrHashTable::new(agg_mode);
                *prev_distinct_str = None;
                dict_cache.clear();
                **onpair_scratch = OnPairChunkPreAgg::new();
            }
        }
        self.sync_memory(true)
    }

    /// Processes one `VortexScanBatch` into this worker's partitioned state.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the worker exceeds
    /// the query's memory pool, or [`DataFusionError::Execution`] /
    /// [`DataFusionError::External`] if Vortex or Arrow decoding fails.
    fn ingest_batch(
        &mut self,
        batch: VortexScanBatch,
        key_shape: &KeyShape,
        agg_mode: &AggMode,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        let distinct_col_idx = agg_mode.count_distinct_i64().map(|(_, c)| c);
        match batch {
            VortexScanBatch::Vortex(chunk) => {
                let num_rows = chunk.len();
                if num_rows == 0 {
                    return Ok(());
                }
                // Global COUNT(*) needs no struct or column execution at all.
                if matches!(key_shape, KeyShape::Empty) && matches!(agg_mode, AggMode::CountOnly) {
                    if let Self::Global { acc, .. } = self {
                        acc.count = acc.count.wrapping_add(num_rows as u64);
                    }
                    return Ok(());
                }
                // Canonicalize only the outer struct container while preserving all
                // child column encodings (`Dict`, `OnPair`, `BitPacked`, `Constant`).
                let struct_array = chunk
                    .execute::<StructArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                if !matches!(
                    struct_array.validity(),
                    Ok(Validity::NonNullable | Validity::AllValid)
                ) {
                    return Err(DataFusionError::Execution(
                        "unexpected nullable top-level StructArray in VortexScanBatch".to_owned(),
                    ));
                }
                let nfields = struct_array.struct_fields().nfields();
                let fields: Vec<VortexArrayRef> = (0..nfields)
                    .map(|i| struct_array.unmasked_field(i).clone())
                    .collect();
                let agg_cols = decode_vortex_agg_cols(&fields, agg_mode, ctx)?;
                match key_shape {
                    KeyShape::Empty => {
                        if let Self::Global {
                            acc,
                            distinct_parts,
                            prev_distinct_i64,
                            ..
                        } = self
                        {
                            acc.accumulate_batch(num_rows, agg_mode, &agg_cols);
                            if let Some(d_col_idx) = distinct_col_idx {
                                ingest_global_distinct_vortex(
                                    &fields[d_col_idx],
                                    distinct_parts,
                                    prev_distinct_i64,
                                    ctx,
                                )?;
                            }
                        }
                    }
                    KeyShape::SingleInt32 { col_idx } => {
                        let distinct_col = distinct_col_idx
                            .map(|c| decode_vortex_int_col(&fields[c], ctx))
                            .transpose()?;
                        self.ingest_single_i32_vortex(
                            num_rows,
                            &fields[*col_idx],
                            agg_mode,
                            &agg_cols,
                            distinct_col.as_ref(),
                            ctx,
                        )?;
                    }
                    KeyShape::SingleInt64 { col_idx } => {
                        if matches!(agg_mode, AggMode::Empty | AggMode::CountOnly)
                            && matches!(
                                fields[*col_idx].validity(),
                                Ok(Validity::NonNullable | Validity::AllValid)
                            )
                            && fields[*col_idx].as_opt::<Constant>().is_none()
                            && self.try_ingest_single_i64_fastlanes(
                                &fields[*col_idx],
                                agg_mode,
                                ctx,
                            )?
                        {
                            // Unpacked directly in L1 chunks with zero allocation.
                        } else {
                            let k0_col = decode_vortex_int_col(&fields[*col_idx], ctx)?;
                            self.ingest_single_i64(num_rows, &k0_col, agg_mode, &agg_cols);
                        }
                    }
                    KeyShape::Int64Int32 {
                        i64_col, i32_src, ..
                    } => {
                        let k0_col = decode_vortex_int_col(&fields[*i64_col], ctx)?;
                        let k1_idx = match *i32_src {
                            Int32KeySource::Column(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt32(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt64(i) => i,
                        };
                        let k1_col = decode_vortex_int_col(&fields[k1_idx], ctx)?;
                        self.ingest_i64_i32(
                            num_rows, &k0_col, &k1_col, *i32_src, agg_mode, &agg_cols,
                        );
                    }
                    KeyShape::SingleUtf8View { col_idx } => {
                        let distinct_col = distinct_col_idx
                            .map(|c| decode_vortex_int_col(&fields[c], ctx))
                            .transpose()?;
                        self.ingest_single_str_vortex(
                            num_rows,
                            &fields[*col_idx],
                            agg_mode,
                            &agg_cols,
                            distinct_col.as_ref(),
                            ctx,
                        )?;
                    }
                    KeyShape::Int64Utf8View {
                        i64_col, str_col, ..
                    } => {
                        let k0_col = decode_vortex_int_col(&fields[*i64_col], ctx)?;
                        self.ingest_i64_str_vortex(
                            num_rows,
                            &k0_col,
                            &fields[*str_col],
                            agg_mode,
                            &agg_cols,
                            ctx,
                        )?;
                    }
                    KeyShape::Int64Int32Utf8View {
                        i64_col,
                        i32_src,
                        str_col,
                        ..
                    } => {
                        let k0_col = decode_vortex_int_col(&fields[*i64_col], ctx)?;
                        let k1_idx = match *i32_src {
                            Int32KeySource::Column(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt32(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt64(i) => i,
                        };
                        let k1_col = decode_vortex_int_col(&fields[k1_idx], ctx)?;
                        self.ingest_i64_i32_str_vortex(
                            num_rows,
                            (&k0_col, &k1_col, *i32_src),
                            &fields[*str_col],
                            agg_mode,
                            &agg_cols,
                            ctx,
                        )?;
                    }
                }
            }
            VortexScanBatch::Arrow(batch) => {
                let num_rows = batch.num_rows();
                if num_rows == 0 {
                    return Ok(());
                }
                let agg_cols = decode_arrow_agg_cols(&batch, agg_mode)?;
                match key_shape {
                    KeyShape::Empty => {
                        if let Self::Global {
                            acc,
                            distinct_parts,
                            prev_distinct_i64,
                            ..
                        } = self
                        {
                            acc.accumulate_batch(num_rows, agg_mode, &agg_cols);
                            if let Some(d_col_idx) = distinct_col_idx {
                                let d_col = decode_arrow_int_col(&batch, d_col_idx)?;
                                ingest_global_distinct_decoded(
                                    num_rows,
                                    &d_col,
                                    distinct_parts,
                                    prev_distinct_i64,
                                );
                            }
                        }
                    }
                    KeyShape::SingleInt32 { col_idx } => {
                        let k1_col = decode_arrow_int_col(&batch, *col_idx)?;
                        let distinct_col = distinct_col_idx
                            .map(|c| decode_arrow_int_col(&batch, c))
                            .transpose()?;
                        self.ingest_single_i32_decoded(
                            num_rows,
                            &k1_col,
                            agg_mode,
                            &agg_cols,
                            distinct_col.as_ref(),
                        );
                    }
                    KeyShape::SingleInt64 { col_idx } => {
                        let k0_col = decode_arrow_int_col(&batch, *col_idx)?;
                        self.ingest_single_i64(num_rows, &k0_col, agg_mode, &agg_cols);
                    }
                    KeyShape::Int64Int32 {
                        i64_col, i32_src, ..
                    } => {
                        let k0_col = decode_arrow_int_col(&batch, *i64_col)?;
                        let k1_idx = match *i32_src {
                            Int32KeySource::Column(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt32(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt64(i) => i,
                        };
                        let k1_col = decode_arrow_int_col(&batch, k1_idx)?;
                        self.ingest_i64_i32(
                            num_rows, &k0_col, &k1_col, *i32_src, agg_mode, &agg_cols,
                        );
                    }
                    KeyShape::SingleUtf8View { col_idx } => {
                        let str_col = decode_arrow_str_col(&batch, *col_idx)?;
                        let distinct_col = distinct_col_idx
                            .map(|c| decode_arrow_int_col(&batch, c))
                            .transpose()?;
                        self.ingest_single_str_decoded(
                            num_rows,
                            &str_col,
                            agg_mode,
                            &agg_cols,
                            distinct_col.as_ref(),
                        );
                    }
                    KeyShape::Int64Utf8View {
                        i64_col, str_col, ..
                    } => {
                        let k0_col = decode_arrow_int_col(&batch, *i64_col)?;
                        let s_col = decode_arrow_str_col(&batch, *str_col)?;
                        self.ingest_i64_str_decoded(num_rows, &k0_col, &s_col, agg_mode, &agg_cols);
                    }
                    KeyShape::Int64Int32Utf8View {
                        i64_col,
                        i32_src,
                        str_col,
                        ..
                    } => {
                        let k0_col = decode_arrow_int_col(&batch, *i64_col)?;
                        let k1_idx = match *i32_src {
                            Int32KeySource::Column(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt32(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt64(i) => i,
                        };
                        let k1_col = decode_arrow_int_col(&batch, k1_idx)?;
                        let s_col = decode_arrow_str_col(&batch, *str_col)?;
                        self.ingest_i64_i32_str_decoded(
                            num_rows,
                            (&k0_col, &k1_col, *i32_src),
                            &s_col,
                            agg_mode,
                            &agg_cols,
                        );
                    }
                }
            }
        }
        self.sync_memory(false)
    }

    /// Zero-allocation FastLanes L1 chunk unpack fast path for non-null
    /// `SingleInt64` under `Empty` / `CountOnly`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] if Vortex FastLanes unpacking fails.
    fn try_ingest_single_i64_fastlanes(
        &mut self,
        col: &VortexArrayRef,
        agg_mode: &AggMode,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<bool> {
        let Self::Fixed { shards, .. } = self else {
            return Ok(false);
        };
        let p = shards.len();
        let mut scratch = [0_i64; FL_CHUNK_SIZE];
        unpack_primitive_chunks::<i64, _>(col, &mut scratch, ctx, |vals| {
            for &v0 in vals {
                let hash = hash_opt_i64(Some(v0));
                let part = hash_to_partition(hash, p);
                shards[part].add_row_single_i64_non_null(hash, v0, agg_mode);
            }
        })
        .map_err(|e| DataFusionError::External(Box::new(e)))
    }

    /// Ingests a Vortex `SingleInt32` column (`RegionID`), exploiting the
    /// direct-indexed flat-array fast path for file-wide `DictArray`s (`Q08`, `Q09`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] or [`DataFusionError::External`]
    /// if dictionary decoding or Vortex execution fails.
    fn ingest_single_i32_vortex(
        &mut self,
        num_rows: usize,
        col: &VortexArrayRef,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
        distinct_col: Option<&DecodedIntCol>,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        if let Some(dict) = col.as_opt::<Dict>() {
            let Self::Fixed {
                shards,
                direct_dict_i32,
                distinct_i32_parts,
                prev_distinct_i32_pair,
                ..
            } = self
            else {
                return Ok(());
            };
            let values_arr = dict.values();
            let matches_cached = direct_dict_i32
                .as_ref()
                .is_some_and(|acc| VortexArrayRef::ptr_eq(&acc.source_values, values_arr));
            if !matches_cached {
                if let Some(mut old) = direct_dict_i32.take() {
                    old.flush_into_shards(shards, agg_mode);
                }
                *direct_dict_i32 = Some(DirectDictI32Acc::try_new(values_arr, agg_mode, ctx)?);
            }
            let Some(dict_acc) = direct_dict_i32.as_mut() else {
                return Ok(());
            };
            #[cfg(test)]
            {
                DIRECT_DICT_I32_HITS.fetch_add(1, AtomicOrdering::Relaxed);
            }
            let codes_arr = dict.codes();
            let codes_mask = codes_arr
                .validity()
                .and_then(|v| v.execute_mask(codes_arr.len(), ctx))
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let codes_prim = codes_arr
                .clone()
                .execute::<PrimitiveArray>(ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let dict_len = dict_acc.dict_values.len();
            let codes = decode_dict_codes(&codes_prim, &codes_mask, dict_len)?;
            let dp = distinct_i32_parts.len();
            let d_slice = distinct_col.and_then(DecodedIntCol::as_non_null_i64_slice);
            let mut prev_pair = *prev_distinct_i32_pair;

            for (r, code_opt) in codes.iter().enumerate() {
                let slot_idx = match code_opt {
                    Some(c) if dict_acc.dict_values[*c as usize].is_some() => *c as usize,
                    _ => dict_len,
                };
                dict_acc.seen[slot_idx] = true;
                match agg_mode {
                    AggMode::Empty => {}
                    AggMode::CountOnly => {
                        dict_acc.counts[slot_idx] = dict_acc.counts[slot_idx].wrapping_add(1);
                    }
                    AggMode::General(ops) => {
                        let base = slot_idx * dict_acc.num_aggs;
                        for (i, op) in ops.iter().enumerate() {
                            if matches!(op, AggOp::CountDistinctI64 { .. }) {
                                continue;
                            }
                            let input = agg_cols[i].as_ref().and_then(|c| c.get_i64(r));
                            dict_acc.slots[base + i].accumulate_row(*op, input);
                        }
                    }
                }
                if dp > 0 {
                    let dv_opt = match d_slice {
                        Some(s) => Some(s[r]),
                        None => distinct_col.and_then(|c| c.get_i64(r)),
                    };
                    if let Some(dv) = dv_opt {
                        let (k1, null_bit) = if slot_idx < dict_len {
                            match dict_acc.dict_values[slot_idx] {
                                Some(v) => (v, 0_u8),
                                None => (0, 2_u8),
                            }
                        } else {
                            (0, 2_u8)
                        };
                        if prev_pair == Some((k1, null_bit, dv)) {
                            #[cfg(test)]
                            {
                                CONSECUTIVE_DISTINCT_DEDUP_HITS
                                    .fetch_add(1, AtomicOrdering::Relaxed);
                            }
                            continue;
                        }
                        prev_pair = Some((k1, null_bit, dv));
                        let pair = DistinctI32I64 {
                            distinct_val: dv,
                            k1,
                            null_bit,
                            _pad: [0; 3],
                        };
                        let part = hash_to_partition(pair.hash(), dp);
                        distinct_i32_parts[part].push(pair);
                    }
                }
            }
            *prev_distinct_i32_pair = prev_pair;
            return Ok(());
        }
        let k1_col = decode_vortex_int_col(col, ctx)?;
        self.ingest_single_i32_decoded(num_rows, &k1_col, agg_mode, agg_cols, distinct_col);
        Ok(())
    }

    /// Ingests a decoded `SingleInt32` batch into this worker's fixed shards
    /// and optional partitioned `COUNT(DISTINCT i64)` buffers.
    fn ingest_single_i32_decoded(
        &mut self,
        num_rows: usize,
        k1_col: &DecodedIntCol,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
        distinct_col: Option<&DecodedIntCol>,
    ) {
        let Self::Fixed {
            shards,
            distinct_i32_parts,
            prev_distinct_i32_pair,
            ..
        } = self
        else {
            return;
        };
        let p = shards.len();
        let dp = distinct_i32_parts.len();
        let k1_slice = k1_col.as_non_null_i32_slice();
        let d_slice = distinct_col.and_then(DecodedIntCol::as_non_null_i64_slice);
        let mut prev_pair = *prev_distinct_i32_pair;

        for r in 0..num_rows {
            let opt_k1 = match k1_slice {
                Some(s) => Some(s[r]),
                None => k1_col.get_i32_key(r, Int32KeySource::Column(0)),
            };
            let hash = hash_opt_i32(opt_k1);
            let key = FixedKey::from_i32(opt_k1);
            let part = hash_to_partition(hash, p);
            shards[part].add_row(hash, key, agg_mode, agg_cols, r);
            if dp > 0 {
                let dv_opt = match d_slice {
                    Some(s) => Some(s[r]),
                    None => distinct_col.and_then(|c| c.get_i64(r)),
                };
                if let Some(dv) = dv_opt {
                    if prev_pair == Some((key.k1, key.null_bits, dv)) {
                        #[cfg(test)]
                        {
                            CONSECUTIVE_DISTINCT_DEDUP_HITS.fetch_add(1, AtomicOrdering::Relaxed);
                        }
                        continue;
                    }
                    prev_pair = Some((key.k1, key.null_bits, dv));
                    let pair = DistinctI32I64 {
                        distinct_val: dv,
                        k1: key.k1,
                        null_bit: key.null_bits,
                        _pad: [0; 3],
                    };
                    let dpart = hash_to_partition(pair.hash(), dp);
                    distinct_i32_parts[dpart].push(pair);
                }
            }
        }
        *prev_distinct_i32_pair = prev_pair;
    }

    /// Ingests a decoded `SingleInt64` batch into this worker's fixed shards.
    fn ingest_single_i64(
        &mut self,
        num_rows: usize,
        k0_col: &DecodedIntCol,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
    ) {
        let Self::Fixed { shards, .. } = self else {
            return;
        };
        let p = shards.len();
        // Constant fast path for CountOnly / Empty: O(1) per chunk!
        if let DecodedIntCol::Constant(v) = k0_col
            && matches!(agg_mode, AggMode::Empty | AggMode::CountOnly)
        {
            let hash = hash_opt_i64(*v);
            let key = FixedKey::from_i64(*v);
            let part = hash_to_partition(hash, p);
            match &mut shards[part] {
                FixedPhase1Shard::Table { table, rows_seen } => {
                    *rows_seen = rows_seen.wrapping_add(num_rows as u64);
                    if matches!(agg_mode, AggMode::Empty) {
                        table.insert_empty(hash, key);
                    } else {
                        table.insert_count(hash, key, num_rows);
                    }
                }
                FixedPhase1Shard::Scattered { pre_table, .. }
                | FixedPhase1Shard::ScatteredI64 { pre_table, .. } => {
                    if matches!(agg_mode, AggMode::Empty) {
                        pre_table.insert_empty(hash, key);
                    } else {
                        pre_table.insert_count(hash, key, num_rows);
                    }
                }
            }
            return;
        }
        // Tight non-null slice fast path for SingleInt64 + CountOnly / Empty (`Q04`, `Q15`).
        if let Some(values) = k0_col.as_non_null_i64_slice()
            && matches!(agg_mode, AggMode::Empty | AggMode::CountOnly)
        {
            for &v0 in &values[..num_rows] {
                let hash = hash_opt_i64(Some(v0));
                let part = hash_to_partition(hash, p);
                shards[part].add_row_single_i64_non_null(hash, v0, agg_mode);
            }
            return;
        }
        for r in 0..num_rows {
            let v0 = k0_col.get_i64(r);
            let hash = hash_opt_i64(v0);
            let key = FixedKey::from_i64(v0);
            let part = hash_to_partition(hash, p);
            shards[part].add_row(hash, key, agg_mode, agg_cols, r);
        }
    }

    /// Ingests a decoded `Int64Int32` batch into this worker's fixed shards.
    fn ingest_i64_i32(
        &mut self,
        num_rows: usize,
        k0_col: &DecodedIntCol,
        k1_col: &DecodedIntCol,
        i32_src: Int32KeySource,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
    ) {
        let Self::Fixed { shards, .. } = self else {
            return;
        };
        let p = shards.len();
        // Tight non-null fast path for Q32 (`(i64, i32)` + `COUNT(*), SUM(i16/i32), AVG(i16/i32)`),
        // covering `Constant`, `VortexPrim`, Arrow primitive, and non-null `Dict` for both `k1_col`
        // (`ClientIP`) and aggregate columns (`IsRefresh`, `ResolutionWidth`).
        // Requires `Int16`/`Int32` op input types so `ScatterVals::new` matches `ScatterVals::I32`.
        if matches!(i32_src, Int32KeySource::Column(_))
            && let Some(k0_vals) = k0_col.as_non_null_i64_slice()
            && let Some(k1_fast) = k1_col.as_fast_non_null_i32_col()
            && let AggMode::General(ops) = agg_mode
            && ops.iter().all(|op| {
                matches!(
                    op,
                    AggOp::CountStar
                        | AggOp::Sum {
                            input_type: IntInputType::Int16 | IntInputType::Int32,
                            ..
                        }
                        | AggOp::Avg {
                            input_type: IntInputType::Int16 | IntInputType::Int32,
                            ..
                        }
                )
            })
        {
            let non_count_cols: Vec<FastNonNullI32Col<'_>> = agg_cols
                .iter()
                .filter_map(|opt| {
                    opt.as_ref()
                        .and_then(DecodedIntCol::as_fast_non_null_i32_col)
                })
                .collect();
            let total_non_count = ops
                .iter()
                .filter(|op| !matches!(op, AggOp::CountStar))
                .count();
            if total_non_count == 2 && non_count_cols.len() == 2 {
                #[cfg(test)]
                {
                    Q32_NON_NULL_FAST_PATH_HITS.fetch_add(num_rows as u64, AtomicOrdering::Relaxed);
                }
                let v0_col = &non_count_cols[0];
                let v1_col = &non_count_cols[1];
                for (r, &k0) in k0_vals.iter().enumerate().take(num_rows) {
                    let k1 = k1_fast.get(r);
                    let hash = hash_i64_i32(k0, k1, 0);
                    let part = hash_to_partition(hash, p);
                    shards[part].add_row_q32_non_null(
                        hash,
                        k0,
                        k1,
                        (v0_col.get(r), v1_col.get(r)),
                        ops,
                        agg_mode,
                    );
                }
                return;
            }
        }
        // Tight non-null fast path for `(i64, i32)` + `Empty` / `CountOnly`.
        if matches!(i32_src, Int32KeySource::Column(_))
            && matches!(agg_mode, AggMode::Empty | AggMode::CountOnly)
            && let Some(k0_vals) = k0_col.as_non_null_i64_slice()
            && let Some(k1_fast) = k1_col.as_fast_non_null_i32_col()
        {
            for (r, &k0) in k0_vals.iter().enumerate().take(num_rows) {
                let k1 = k1_fast.get(r);
                let key = FixedKey {
                    k0,
                    k1,
                    null_bits: 0,
                };
                let hash = hash_i64_i32(k0, k1, 0);
                let part = hash_to_partition(hash, p);
                shards[part].add_count_run(hash, key, 1, agg_mode);
            }
            return;
        }
        // Non-null key slice fast path for general aggregates when agg cols are nullable/i64/other.
        if matches!(i32_src, Int32KeySource::Column(_))
            && let Some(k0_vals) = k0_col.as_non_null_i64_slice()
            && let Some(k1_fast) = k1_col.as_fast_non_null_i32_col()
        {
            for (r, &k0) in k0_vals.iter().enumerate().take(num_rows) {
                let k1 = k1_fast.get(r);
                let key = FixedKey {
                    k0,
                    k1,
                    null_bits: 0,
                };
                let hash = hash_i64_i32(k0, k1, 0);
                let part = hash_to_partition(hash, p);
                shards[part].add_row(hash, key, agg_mode, agg_cols, r);
            }
            return;
        }
        for r in 0..num_rows {
            let v0 = k0_col.get_i64(r);
            let v1 = k1_col.get_i32_key(r, i32_src);
            let key = FixedKey::from_i64_i32(v0, v1);
            let hash = hash_i64_i32(key.k0, key.k1, key.null_bits);
            let part = hash_to_partition(hash, p);
            shards[part].add_row(hash, key, agg_mode, agg_cols, r);
        }
    }

    /// Compressed-domain pre-aggregation for an `OnPair` string column under
    /// `AggMode::Empty` or `AggMode::CountOnly` (`Q33`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] if constructing the compressed
    /// `OnPair` view or decoding surviving unique rows fails.
    fn ingest_single_str_onpair(
        &mut self,
        onpair: &vortex::array::ArrayView<'_, OnPair>,
        agg_mode: &AggMode,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        let Self::Str {
            l2_table,
            parts,
            byte_hasher,
            onpair_scratch,
            ..
        } = self
        else {
            return Ok(());
        };
        let view = onpair
            .compressed_rows_view(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let len = view.len();
        if len == 0 {
            return Ok(());
        }
        #[cfg(test)]
        {
            ONPAIR_PREAGG_HITS.fetch_add(1, AtomicOrdering::Relaxed);
        }
        onpair_scratch.clear_for_reuse();
        let mut null_count = 0_u64;

        let insert_row_codes =
            |r: usize, codes: &[u16], scratch: &mut OnPairChunkPreAgg, hasher: &LocalByteHasher| {
                let code_hash = hash_u16_codes(hasher, codes, &mut scratch.code_bytes_scratch);
                let th = table_hash(code_hash);
                let next_idx = u32::try_from(scratch.groups.len()).expect("chunk rows fit in u32");
                let groups_ref: &[OnPairChunkGroup] = &scratch.groups;
                let (&mut idx, inserted) = scratch.table.get_or_insert_with(
                    th,
                    |&idx| {
                        let g = &groups_ref[idx as usize];
                        g.code_hash == code_hash && view.row_codes(g.first_row as usize) == codes
                    },
                    |&idx| table_hash(groups_ref[idx as usize].code_hash),
                    || next_idx,
                );
                if inserted {
                    scratch.groups.push(OnPairChunkGroup {
                        code_hash,
                        first_row: u32::try_from(r).expect("chunk row fits in u32"),
                        count: 1,
                    });
                } else {
                    scratch.groups[idx as usize].count =
                        scratch.groups[idx as usize].count.wrapping_add(1);
                }
            };

        if view.all_valid() {
            for r in 0..len {
                insert_row_codes(r, view.row_codes(r), onpair_scratch, byte_hasher);
            }
        } else {
            for r in 0..len {
                if !view.is_valid(r) {
                    null_count = null_count.wrapping_add(1);
                    continue;
                }
                insert_row_codes(r, view.row_codes(r), onpair_scratch, byte_hasher);
            }
        }

        let p = parts.len();
        let is_empty_agg = matches!(agg_mode, AggMode::Empty);
        let direct_to_parts = onpair_scratch.groups.len() >= HIGH_CARD_DICT_DIRECT_THRESHOLD;
        let empty_fixed = FixedKey {
            k0: 0,
            k1: 0,
            null_bits: 0,
        };
        for g in &onpair_scratch.groups {
            onpair_scratch.decode_scratch.clear();
            view.decode_row_into(g.first_row as usize, &mut onpair_scratch.decode_scratch)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let bytes = onpair_scratch.decode_scratch.as_slice();
            let hash = byte_hasher.hash_bytes(bytes);
            let cnt = usize::try_from(g.count).unwrap_or(usize::MAX);
            if direct_to_parts {
                let part = hash_to_partition(hash, p);
                parts[part].push_count_bytes(hash, empty_fixed, Some(bytes), cnt, is_empty_agg);
            } else {
                if is_empty_agg {
                    let _ = l2_table.get_or_insert(hash, empty_fixed, Some(bytes), false);
                } else {
                    l2_table.add_count(hash, empty_fixed, Some(bytes), cnt);
                }
                if l2_table.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                    l2_table.flush_into_parts(parts);
                }
            }
        }
        if null_count > 0 {
            let cnt = usize::try_from(null_count).unwrap_or(usize::MAX);
            if direct_to_parts {
                let part = hash_to_partition(STR_NULL_HASH, p);
                parts[part].push_count_inline(
                    STR_NULL_HASH,
                    empty_fixed,
                    LocalStrKey::null(),
                    cnt,
                    is_empty_agg,
                );
            } else {
                if is_empty_agg {
                    let _ = l2_table.get_or_insert_inline(
                        STR_NULL_HASH,
                        empty_fixed,
                        LocalStrKey::null(),
                        false,
                    );
                } else {
                    l2_table.add_count_inline(STR_NULL_HASH, empty_fixed, LocalStrKey::null(), cnt);
                }
                if l2_table.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                    l2_table.flush_into_parts(parts);
                }
            }
        }
        Ok(())
    }

    /// Ingests a native Vortex `SingleUtf8View` column, exploiting `OnPair`
    /// compressed-domain pre-aggregation, high-cardinality `Dict` direct-to-part
    /// writes (`Q33`, `Q34`), and `DictValuesCache` shared dict fast paths.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] or [`DataFusionError::External`]
    /// if Vortex decoding or dictionary code validation fails.
    fn ingest_single_str_vortex(
        &mut self,
        num_rows: usize,
        col: &VortexArrayRef,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
        distinct_col: Option<&DecodedIntCol>,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        if let Some(leaves) = unwrap_chunked_str_chunks(col)? {
            for (sub, offset, sub_len) in leaves {
                let sub_agg = slice_agg_cols(agg_cols, offset, sub_len);
                let sub_distinct = distinct_col.map(|c| c.slice(offset, sub_len));
                self.ingest_single_str_vortex(
                    sub_len,
                    &sub,
                    agg_mode,
                    &sub_agg,
                    sub_distinct.as_ref(),
                    ctx,
                )?;
            }
            return Ok(());
        }
        if matches!(agg_mode, AggMode::Empty | AggMode::CountOnly) {
            let (peeled, range) = peel_vortex_slices(col);
            if range.is_none()
                && let Some(onpair) = peeled.as_opt::<OnPair>()
            {
                return self.ingest_single_str_onpair(&onpair, agg_mode, ctx);
            }
        }
        if let Some((codes_arr, values_arr)) = unwrap_vortex_dict(col)? {
            let codes_mask = codes_arr
                .validity()
                .and_then(|v| v.execute_mask(codes_arr.len(), ctx))
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let codes_prim = codes_arr
                .execute::<PrimitiveArray>(ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let Self::Str {
                l2_table,
                parts,
                dict_cache,
                byte_hasher,
                prev_distinct_str,
                ..
            } = self
            else {
                return Ok(());
            };
            let (cached, was_cache_hit) = dict_cache.get_or_decode(&values_arr, ctx)?;
            let dict_len = cached.values.len();
            let codes = decode_dict_codes(&codes_prim, &codes_mask, dict_len)?;
            let p = parts.len();
            let empty_fixed = FixedKey {
                k0: 0,
                k1: 0,
                null_bits: 0,
            };
            if matches!(agg_mode, AggMode::Empty | AggMode::CountOnly) {
                let mut code_counts = vec![0_usize; dict_len + 1];
                for code_opt in &codes {
                    match code_opt {
                        Some(c) if cached.values_validity.value(*c as usize) => {
                            code_counts[*c as usize] += 1;
                        }
                        _ => {
                            code_counts[dict_len] += 1;
                        }
                    }
                }
                let is_empty_agg = matches!(agg_mode, AggMode::Empty);
                // Unshared high-cardinality dicts (e.g. 2 MiB URL Dict(Shared(OnPair)))
                // are already chunk-deduplicated by `code_counts`: write each
                // unique entry directly into `parts[part]` with 1 hash and 1
                // arena copy, skipping `l2_table` entirely. Repeated/shared
                // dictionaries (`was_cache_hit == true`, e.g. `SearchPhrase`)
                // stay on `l2_table` for cross-chunk deduplication.
                if dict_len >= HIGH_CARD_DICT_DIRECT_THRESHOLD && !was_cache_hit {
                    #[cfg(test)]
                    {
                        HIGH_CARD_DICT_DIRECT_PART_HITS.fetch_add(1, AtomicOrdering::Relaxed);
                    }
                    for (idx, &cnt) in code_counts[..dict_len].iter().enumerate() {
                        if cnt == 0 {
                            continue;
                        }
                        match cached.resolve(idx, byte_hasher) {
                            LazyDictStr::Inline { hash, key } => {
                                let part = hash_to_partition(hash, p);
                                parts[part].push_count_inline(
                                    hash,
                                    empty_fixed,
                                    key,
                                    cnt,
                                    is_empty_agg,
                                );
                            }
                            LazyDictStr::Long { hash } => {
                                let bytes = Some(varbinview_bytes_at(&cached.values, idx));
                                let part = hash_to_partition(hash, p);
                                parts[part].push_count_bytes(
                                    hash,
                                    empty_fixed,
                                    bytes,
                                    cnt,
                                    is_empty_agg,
                                );
                            }
                            LazyDictStr::Null | LazyDictStr::Unresolved => {}
                        }
                    }
                    let null_cnt = code_counts[dict_len];
                    if null_cnt > 0 {
                        let part = hash_to_partition(STR_NULL_HASH, p);
                        parts[part].push_count_inline(
                            STR_NULL_HASH,
                            empty_fixed,
                            LocalStrKey::null(),
                            null_cnt,
                            is_empty_agg,
                        );
                    }
                    return Ok(());
                }

                // Low-cardinality dicts collapse across consecutive chunks in L2 cache.
                for (idx, &cnt) in code_counts[..dict_len].iter().enumerate() {
                    if cnt == 0 {
                        continue;
                    }
                    match cached.resolve(idx, byte_hasher) {
                        LazyDictStr::Inline { hash, key } => {
                            if is_empty_agg {
                                let _ =
                                    l2_table.get_or_insert_inline(hash, empty_fixed, key, false);
                            } else {
                                l2_table.add_count_inline(hash, empty_fixed, key, cnt);
                            }
                        }
                        LazyDictStr::Long { hash } => {
                            let bytes = Some(varbinview_bytes_at(&cached.values, idx));
                            if is_empty_agg {
                                let _ = l2_table.get_or_insert(hash, empty_fixed, bytes, false);
                            } else {
                                l2_table.add_count(hash, empty_fixed, bytes, cnt);
                            }
                        }
                        LazyDictStr::Null | LazyDictStr::Unresolved => {}
                    }
                    if l2_table.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                        l2_table.flush_into_parts(parts);
                    }
                }
                let null_cnt = code_counts[dict_len];
                if null_cnt > 0 {
                    if is_empty_agg {
                        let _ = l2_table.get_or_insert_inline(
                            STR_NULL_HASH,
                            empty_fixed,
                            LocalStrKey::null(),
                            false,
                        );
                    } else {
                        l2_table.add_count_inline(
                            STR_NULL_HASH,
                            empty_fixed,
                            LocalStrKey::null(),
                            null_cnt,
                        );
                    }
                    if l2_table.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                        l2_table.flush_into_parts(parts);
                    }
                }
                return Ok(());
            }

            let d_slice = distinct_col.and_then(DecodedIntCol::as_non_null_i64_slice);
            let mut prev_distinct = *prev_distinct_str;
            for (r, code_opt) in codes.iter().enumerate() {
                let entry_idx = if let Some(c) = code_opt {
                    let idx = *c as usize;
                    match cached.resolve(idx, byte_hasher) {
                        LazyDictStr::Inline { hash, key } => {
                            l2_table.add_row_inline(hash, empty_fixed, key, agg_mode, agg_cols, r)
                        }
                        LazyDictStr::Long { hash } => {
                            let bytes = Some(varbinview_bytes_at(&cached.values, idx));
                            l2_table.add_row(hash, empty_fixed, bytes, agg_mode, agg_cols, r)
                        }
                        LazyDictStr::Null | LazyDictStr::Unresolved => l2_table.add_row_inline(
                            STR_NULL_HASH,
                            empty_fixed,
                            LocalStrKey::null(),
                            agg_mode,
                            agg_cols,
                            r,
                        ),
                    }
                } else {
                    l2_table.add_row_inline(
                        STR_NULL_HASH,
                        empty_fixed,
                        LocalStrKey::null(),
                        agg_mode,
                        agg_cols,
                        r,
                    )
                };
                if distinct_col.is_some() {
                    let dv_opt = match d_slice {
                        Some(s) => Some(s[r]),
                        None => distinct_col.and_then(|c| c.get_i64(r)),
                    };
                    if let Some(dv) = dv_opt {
                        let key_u32 = u32::try_from(entry_idx).expect("group fits in u32");
                        if prev_distinct == Some((key_u32, dv)) {
                            #[cfg(test)]
                            {
                                CONSECUTIVE_DISTINCT_DEDUP_HITS
                                    .fetch_add(1, AtomicOrdering::Relaxed);
                            }
                        } else {
                            prev_distinct = Some((key_u32, dv));
                            l2_table.distinct_pairs.push((key_u32, dv));
                        }
                    }
                }
                if l2_table.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                    l2_table.flush_into_parts(parts);
                    prev_distinct = None;
                }
            }
            *prev_distinct_str = prev_distinct;
            return Ok(());
        }
        let str_col = decode_vortex_str_col(col, ctx)?;
        self.ingest_single_str_decoded(num_rows, &str_col, agg_mode, agg_cols, distinct_col);
        Ok(())
    }

    /// Ingests a decoded `SingleUtf8View` batch into this worker's L2 string
    /// table, flushing into per-partition buffers at [`PHASE1_STR_L2_FLUSH_ENTRIES`].
    fn ingest_single_str_decoded(
        &mut self,
        num_rows: usize,
        str_col: &DecodedStrCol<'_>,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
        distinct_col: Option<&DecodedIntCol>,
    ) {
        let Self::Str {
            l2_table,
            parts,
            byte_hasher,
            prev_distinct_str,
            ..
        } = self
        else {
            return;
        };
        let empty_fixed = FixedKey {
            k0: 0,
            k1: 0,
            null_bits: 0,
        };
        if let DecodedStrCol::Constant(opt) = str_col
            && matches!(agg_mode, AggMode::Empty | AggMode::CountOnly)
        {
            let bytes = opt.as_deref();
            let hash = hash_opt_bytes_with(byte_hasher, bytes);
            if matches!(agg_mode, AggMode::Empty) {
                let _ = l2_table.get_or_insert(hash, empty_fixed, bytes, false);
            } else {
                l2_table.add_count(hash, empty_fixed, bytes, num_rows);
            }
            if l2_table.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                l2_table.flush_into_parts(parts);
                *prev_distinct_str = None;
            }
            return;
        }
        let d_slice = distinct_col.and_then(DecodedIntCol::as_non_null_i64_slice);
        let mut prev_distinct = *prev_distinct_str;
        for r in 0..num_rows {
            let bytes = str_col.get_bytes(r);
            let hash = hash_opt_bytes_with(byte_hasher, bytes);
            let entry_idx = l2_table.add_row(hash, empty_fixed, bytes, agg_mode, agg_cols, r);
            if distinct_col.is_some() {
                let dv_opt = match d_slice {
                    Some(s) => Some(s[r]),
                    None => distinct_col.and_then(|c| c.get_i64(r)),
                };
                if let Some(dv) = dv_opt {
                    let key_u32 = u32::try_from(entry_idx).expect("group fits in u32");
                    if prev_distinct == Some((key_u32, dv)) {
                        #[cfg(test)]
                        {
                            CONSECUTIVE_DISTINCT_DEDUP_HITS.fetch_add(1, AtomicOrdering::Relaxed);
                        }
                    } else {
                        prev_distinct = Some((key_u32, dv));
                        l2_table.distinct_pairs.push((key_u32, dv));
                    }
                }
            }
            if l2_table.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                l2_table.flush_into_parts(parts);
                prev_distinct = None;
            }
        }
        *prev_distinct_str = prev_distinct;
    }

    /// Flushes a consecutive empty-string run into the dedicated fixed-width
    /// `empty_str_shards` without touching any string hasher or string arena.
    #[inline]
    fn flush_empty_str_run(
        empty_str_shards: &mut [FixedPhase1Shard],
        key: FixedKey,
        count: usize,
        agg_mode: &AggMode,
    ) {
        #[cfg(test)]
        {
            EMPTY_STR_FAST_PATH_HITS.fetch_add(count as u64, AtomicOrdering::Relaxed);
        }
        let hash = hash_i64_i32(key.k0, key.k1, key.null_bits);
        let part = hash_to_partition(hash, empty_str_shards.len());
        empty_str_shards[part].add_count_run(hash, key, count, agg_mode);
    }

    /// Ingests a native Vortex `Int64Utf8View` batch (`Q16`, `Q17`), unwrapping
    /// [`Chunked`] and [`Slice`] wrappers, routing `str == ""` rows via
    /// single-integer `empty_code` check and 1-register run-length
    /// pre-aggregation into fixed-width `empty_str_shards`, and non-empty/NULL
    /// rows into the single L2-resident `l2_table`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] or [`DataFusionError::External`]
    /// if Vortex decoding or dictionary code validation fails.
    fn ingest_i64_str_vortex(
        &mut self,
        num_rows: usize,
        k0_col: &DecodedIntCol,
        str_arr: &VortexArrayRef,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        if let Some(leaves) = unwrap_chunked_str_chunks(str_arr)? {
            for (sub, offset, sub_len) in leaves {
                let sub_k0 = k0_col.slice(offset, sub_len);
                let sub_agg = slice_agg_cols(agg_cols, offset, sub_len);
                self.ingest_i64_str_vortex(sub_len, &sub_k0, &sub, agg_mode, &sub_agg, ctx)?;
            }
            return Ok(());
        }
        if let Some((codes_arr, values_arr)) = unwrap_vortex_dict(str_arr)? {
            let codes_mask = codes_arr
                .validity()
                .and_then(|v| v.execute_mask(codes_arr.len(), ctx))
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let codes_prim = codes_arr
                .execute::<PrimitiveArray>(ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let Self::Str {
                l2_table,
                parts,
                empty_str_shards,
                dict_cache,
                byte_hasher,
                ..
            } = self
            else {
                return Ok(());
            };
            let (cached, _) = dict_cache.get_or_decode(&values_arr, ctx)?;
            let codes = decode_dict_codes(&codes_prim, &codes_mask, cached.values.len())?;
            let mut loop_ctx = DictStrLoopCtx {
                l2_table,
                parts,
                empty_str_shards,
                cached,
                byte_hasher,
                agg_mode,
                agg_cols,
            };
            if let Some(k0s) = k0_col.as_non_null_i64_slice() {
                run_i64_str_dict_loop(&mut loop_ctx, &codes, |r| Some(k0s[r]));
            } else {
                run_i64_str_dict_loop(&mut loop_ctx, &codes, |r| k0_col.get_i64(r));
            }
            return Ok(());
        }
        let s_col = decode_vortex_str_col(str_arr, ctx)?;
        self.ingest_i64_str_decoded(num_rows, k0_col, &s_col, agg_mode, agg_cols);
        Ok(())
    }

    /// Ingests a decoded `Int64Utf8View` batch, routing empty strings into
    /// `empty_str_shards` when active and non-empty/NULL strings into `l2_table`.
    fn ingest_i64_str_decoded(
        &mut self,
        num_rows: usize,
        k0_col: &DecodedIntCol,
        str_col: &DecodedStrCol<'_>,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
    ) {
        let Self::Str {
            l2_table,
            parts,
            empty_str_shards,
            byte_hasher,
            ..
        } = self
        else {
            return;
        };
        let use_empty_split = !empty_str_shards.is_empty();
        let k0_slice = k0_col.as_non_null_i64_slice();
        if let DecodedStrCol::Constant(opt) = str_col {
            let bytes = opt.as_deref();
            if use_empty_split && bytes == Some(b"".as_slice()) {
                let mut run_key: Option<FixedKey> = None;
                let mut run_count = 0_usize;
                for r in 0..num_rows {
                    let v0 = match k0_slice {
                        Some(s) => Some(s[r]),
                        None => k0_col.get_i64(r),
                    };
                    let fk = FixedKey::from_i64(v0);
                    if run_key == Some(fk) {
                        run_count += 1;
                    } else {
                        if let Some(prev) = run_key {
                            Self::flush_empty_str_run(empty_str_shards, prev, run_count, agg_mode);
                        }
                        run_key = Some(fk);
                        run_count = 1;
                    }
                }
                if let Some(prev) = run_key {
                    Self::flush_empty_str_run(empty_str_shards, prev, run_count, agg_mode);
                }
                return;
            }
            let sh = hash_opt_bytes_with(byte_hasher, bytes);
            for r in 0..num_rows {
                let v0 = match k0_slice {
                    Some(s) => Some(s[r]),
                    None => k0_col.get_i64(r),
                };
                let fk = FixedKey::from_i64(v0);
                let hash = combine_hashes(hash_opt_i64(v0), sh);
                l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
                if l2_table.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                    l2_table.flush_into_parts(parts);
                }
            }
            return;
        }
        let mut run_key: Option<FixedKey> = None;
        let mut run_count = 0_usize;
        for r in 0..num_rows {
            let v0 = match k0_slice {
                Some(s) => Some(s[r]),
                None => k0_col.get_i64(r),
            };
            let fk = FixedKey::from_i64(v0);
            let bytes = str_col.get_bytes(r);
            if use_empty_split && bytes == Some(b"".as_slice()) {
                if run_key == Some(fk) {
                    run_count += 1;
                } else {
                    if let Some(prev) = run_key {
                        Self::flush_empty_str_run(empty_str_shards, prev, run_count, agg_mode);
                    }
                    run_key = Some(fk);
                    run_count = 1;
                }
                continue;
            }
            let hash = combine_hashes(hash_opt_i64(v0), hash_opt_bytes_with(byte_hasher, bytes));
            l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
            if l2_table.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                l2_table.flush_into_parts(parts);
            }
        }
        if let Some(prev) = run_key {
            Self::flush_empty_str_run(empty_str_shards, prev, run_count, agg_mode);
        }
    }

    /// Ingests a native Vortex `Int64Int32Utf8View` batch (`Q18`), unwrapping
    /// [`Chunked`] and [`Slice`] wrappers, routing `str == ""` rows via
    /// single-integer `empty_code` check and 1-register run-length
    /// pre-aggregation into fixed-width `empty_str_shards`, and non-empty/NULL
    /// rows into the single L2-resident `l2_table`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] or [`DataFusionError::External`]
    /// if Vortex decoding or dictionary code validation fails.
    fn ingest_i64_i32_str_vortex(
        &mut self,
        num_rows: usize,
        int_cols: (&DecodedIntCol, &DecodedIntCol, Int32KeySource),
        str_arr: &VortexArrayRef,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        let (k0_col, k1_col, i32_src) = int_cols;
        if let Some(leaves) = unwrap_chunked_str_chunks(str_arr)? {
            for (sub, offset, sub_len) in leaves {
                let sub_k0 = k0_col.slice(offset, sub_len);
                let sub_k1 = k1_col.slice(offset, sub_len);
                let sub_agg = slice_agg_cols(agg_cols, offset, sub_len);
                self.ingest_i64_i32_str_vortex(
                    sub_len,
                    (&sub_k0, &sub_k1, i32_src),
                    &sub,
                    agg_mode,
                    &sub_agg,
                    ctx,
                )?;
            }
            return Ok(());
        }
        if let Some((codes_arr, values_arr)) = unwrap_vortex_dict(str_arr)? {
            let codes_mask = codes_arr
                .validity()
                .and_then(|v| v.execute_mask(codes_arr.len(), ctx))
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let codes_prim = codes_arr
                .execute::<PrimitiveArray>(ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let Self::Str {
                l2_table,
                parts,
                empty_str_shards,
                dict_cache,
                byte_hasher,
                ..
            } = self
            else {
                return Ok(());
            };
            let (cached, _) = dict_cache.get_or_decode(&values_arr, ctx)?;
            let codes = decode_dict_codes(&codes_prim, &codes_mask, cached.values.len())?;
            let mut loop_ctx = DictStrLoopCtx {
                l2_table,
                parts,
                empty_str_shards,
                cached,
                byte_hasher,
                agg_mode,
                agg_cols,
            };
            let is_minute = !matches!(i32_src, Int32KeySource::Column(_));
            match (
                k0_col.as_non_null_i64_slice(),
                k1_col.as_non_null_i32_slice(),
                k1_col.as_non_null_i64_slice(),
                is_minute,
            ) {
                (Some(k0s), Some(k1s), _, false) => {
                    run_i64_i32_str_dict_loop(
                        &mut loop_ctx,
                        &codes,
                        |r| Some(k0s[r]),
                        |r| Some(k1s[r]),
                    );
                }
                (Some(k0s), Some(k1s), _, true) => {
                    run_i64_i32_str_dict_loop(
                        &mut loop_ctx,
                        &codes,
                        |r| Some(k0s[r]),
                        |r| Some(k1s[r].rem_euclid(3600) / 60),
                    );
                }
                (Some(k0s), None, Some(k1s), true) => {
                    run_i64_i32_str_dict_loop(
                        &mut loop_ctx,
                        &codes,
                        |r| Some(k0s[r]),
                        |r| i32::try_from(k1s[r].rem_euclid(3600) / 60).ok(),
                    );
                }
                (Some(k0s), None, Some(k1s), false) => {
                    run_i64_i32_str_dict_loop(
                        &mut loop_ctx,
                        &codes,
                        |r| Some(k0s[r]),
                        |r| i32::try_from(k1s[r]).ok(),
                    );
                }
                _ => {
                    run_i64_i32_str_dict_loop(
                        &mut loop_ctx,
                        &codes,
                        |r| k0_col.get_i64(r),
                        |r| k1_col.get_i32_key(r, i32_src),
                    );
                }
            }
            return Ok(());
        }
        let s_col = decode_vortex_str_col(str_arr, ctx)?;
        self.ingest_i64_i32_str_decoded(num_rows, int_cols, &s_col, agg_mode, agg_cols);
        Ok(())
    }

    /// Ingests a decoded `Int64Int32Utf8View` batch, routing empty strings into
    /// `empty_str_shards` when active and non-empty/NULL strings into `l2_table`.
    fn ingest_i64_i32_str_decoded(
        &mut self,
        num_rows: usize,
        int_cols: (&DecodedIntCol, &DecodedIntCol, Int32KeySource),
        str_col: &DecodedStrCol<'_>,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
    ) {
        let (k0_col, k1_col, i32_src) = int_cols;
        let Self::Str {
            l2_table,
            parts,
            empty_str_shards,
            byte_hasher,
            ..
        } = self
        else {
            return;
        };
        let use_empty_split = !empty_str_shards.is_empty();
        let k0_slice = k0_col.as_non_null_i64_slice();
        let k1_i32_slice = k1_col.as_non_null_i32_slice();
        let k1_i64_slice = k1_col.as_non_null_i64_slice();
        let is_minute = !matches!(i32_src, Int32KeySource::Column(_));
        let read_fk = |r: usize| {
            let v0 = match k0_slice {
                Some(s) => Some(s[r]),
                None => k0_col.get_i64(r),
            };
            let v1 = if let Some(s) = k1_i32_slice {
                let raw = s[r];
                Some(if is_minute {
                    raw.rem_euclid(3600) / 60
                } else {
                    raw
                })
            } else if let Some(s) = k1_i64_slice {
                let raw = s[r];
                if is_minute {
                    i32::try_from(raw.rem_euclid(3600) / 60).ok()
                } else {
                    i32::try_from(raw).ok()
                }
            } else {
                k1_col.get_i32_key(r, i32_src)
            };
            FixedKey::from_i64_i32(v0, v1)
        };
        if let DecodedStrCol::Constant(opt) = str_col {
            let bytes = opt.as_deref();
            if use_empty_split && bytes == Some(b"".as_slice()) {
                let mut run_key: Option<FixedKey> = None;
                let mut run_count = 0_usize;
                for r in 0..num_rows {
                    let fk = read_fk(r);
                    if run_key == Some(fk) {
                        run_count += 1;
                    } else {
                        if let Some(prev) = run_key {
                            Self::flush_empty_str_run(empty_str_shards, prev, run_count, agg_mode);
                        }
                        run_key = Some(fk);
                        run_count = 1;
                    }
                }
                if let Some(prev) = run_key {
                    Self::flush_empty_str_run(empty_str_shards, prev, run_count, agg_mode);
                }
                return;
            }
            let sh = hash_opt_bytes_with(byte_hasher, bytes);
            for r in 0..num_rows {
                let fk = read_fk(r);
                let hash = combine_hashes(hash_i64_i32(fk.k0, fk.k1, fk.null_bits), sh);
                l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
                if l2_table.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                    l2_table.flush_into_parts(parts);
                }
            }
            return;
        }
        let mut run_key: Option<FixedKey> = None;
        let mut run_count = 0_usize;
        for r in 0..num_rows {
            let fk = read_fk(r);
            let bytes = str_col.get_bytes(r);
            if use_empty_split && bytes == Some(b"".as_slice()) {
                if run_key == Some(fk) {
                    run_count += 1;
                } else {
                    if let Some(prev) = run_key {
                        Self::flush_empty_str_run(empty_str_shards, prev, run_count, agg_mode);
                    }
                    run_key = Some(fk);
                    run_count = 1;
                }
                continue;
            }
            let hash = combine_hashes(
                hash_i64_i32(fk.k0, fk.k1, fk.null_bits),
                hash_opt_bytes_with(byte_hasher, bytes),
            );
            l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
            if l2_table.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                l2_table.flush_into_parts(parts);
            }
        }
        if let Some(prev) = run_key {
            Self::flush_empty_str_run(empty_str_shards, prev, run_count, agg_mode);
        }
    }
}

/// Borrowed worker state shared by monomorphized native dictionary ingestion
/// loops (`Q16`, `Q17`, `Q18`).
struct DictStrLoopCtx<'a> {
    /// Worker-local L2-resident hash table for non-empty/NULL string keys.
    l2_table: &'a mut LocalStrHashTable,
    /// Per-output-partition flushed string buffers receiving `l2_table` spills.
    parts: &'a mut [FlushedStrPart],
    /// Dedicated fixed-width shards for the `str == ""` fast path when active.
    empty_str_shards: &'a mut [FixedPhase1Shard],
    /// Decoded dictionary values cache entry for the current Vortex `Dict`.
    cached: &'a mut CachedDictValues,
    /// Worker byte hasher seeded with [`BYTE_HASHER_SEED`].
    byte_hasher: &'a LocalByteHasher,
    /// Active aggregate accumulator mode (`Empty`, `CountOnly`, or `General`).
    agg_mode: &'a AggMode,
    /// Decoded integer aggregate input columns aligned with the current chunk.
    agg_cols: &'a [Option<DecodedIntCol>],
}

/// Monomorphized inner loop for `Int64Utf8View` (`Q16`, `Q17`) over native
/// Vortex dictionary codes, allowing direct `&[i64]` indexing without per-row
/// validity or variant dispatch.
#[inline]
fn run_i64_str_dict_loop<F0>(ctx: &mut DictStrLoopCtx<'_>, codes: &[Option<u32>], read_k0: F0)
where
    F0: Fn(usize) -> Option<i64>,
{
    let use_empty_split = !ctx.empty_str_shards.is_empty();
    let empty_code = ctx.cached.empty_code;
    let mut run_key: Option<FixedKey> = None;
    let mut run_count = 0_usize;

    for (r, &code_opt) in codes.iter().enumerate() {
        let v0 = read_k0(r);
        let fk = FixedKey::from_i64(v0);
        if use_empty_split && code_opt.is_some() && code_opt == empty_code {
            if run_key == Some(fk) {
                run_count += 1;
            } else {
                if let Some(prev) = run_key {
                    WorkerState::flush_empty_str_run(
                        ctx.empty_str_shards,
                        prev,
                        run_count,
                        ctx.agg_mode,
                    );
                }
                run_key = Some(fk);
                run_count = 1;
            }
            continue;
        }
        let h0 = hash_opt_i64(v0);
        if let Some(c) = code_opt {
            let idx = c as usize;
            match ctx.cached.resolve(idx, ctx.byte_hasher) {
                LazyDictStr::Inline { hash: sh, key } => {
                    if use_empty_split && key.len == 0 {
                        if run_key == Some(fk) {
                            run_count += 1;
                        } else {
                            if let Some(prev) = run_key {
                                WorkerState::flush_empty_str_run(
                                    ctx.empty_str_shards,
                                    prev,
                                    run_count,
                                    ctx.agg_mode,
                                );
                            }
                            run_key = Some(fk);
                            run_count = 1;
                        }
                        continue;
                    }
                    let hash = combine_hashes(h0, sh);
                    ctx.l2_table
                        .add_row_inline(hash, fk, key, ctx.agg_mode, ctx.agg_cols, r);
                }
                LazyDictStr::Long { hash: sh } => {
                    let hash = combine_hashes(h0, sh);
                    let bytes = Some(varbinview_bytes_at(&ctx.cached.values, idx));
                    ctx.l2_table
                        .add_row(hash, fk, bytes, ctx.agg_mode, ctx.agg_cols, r);
                }
                LazyDictStr::Null | LazyDictStr::Unresolved => {
                    let hash = combine_hashes(h0, STR_NULL_HASH);
                    ctx.l2_table.add_row_inline(
                        hash,
                        fk,
                        LocalStrKey::null(),
                        ctx.agg_mode,
                        ctx.agg_cols,
                        r,
                    );
                }
            }
        } else {
            let hash = combine_hashes(h0, STR_NULL_HASH);
            ctx.l2_table.add_row_inline(
                hash,
                fk,
                LocalStrKey::null(),
                ctx.agg_mode,
                ctx.agg_cols,
                r,
            );
        }
        if ctx.l2_table.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
            ctx.l2_table.flush_into_parts(ctx.parts);
        }
    }
    if let Some(prev) = run_key {
        WorkerState::flush_empty_str_run(ctx.empty_str_shards, prev, run_count, ctx.agg_mode);
    }
}

/// Monomorphized inner loop for `Int64Int32Utf8View` (`Q18`) over native Vortex
/// dictionary codes, allowing direct `&[i64]` / `&[i32]` slice indexing without
/// per-row validity or variant dispatch.
#[inline]
fn run_i64_i32_str_dict_loop<F0, F1>(
    ctx: &mut DictStrLoopCtx<'_>,
    codes: &[Option<u32>],
    read_k0: F0,
    read_k1: F1,
) where
    F0: Fn(usize) -> Option<i64>,
    F1: Fn(usize) -> Option<i32>,
{
    let use_empty_split = !ctx.empty_str_shards.is_empty();
    let empty_code = ctx.cached.empty_code;
    let mut run_key: Option<FixedKey> = None;
    let mut run_count = 0_usize;

    for (r, &code_opt) in codes.iter().enumerate() {
        let fk = FixedKey::from_i64_i32(read_k0(r), read_k1(r));
        if use_empty_split && code_opt.is_some() && code_opt == empty_code {
            if run_key == Some(fk) {
                run_count += 1;
            } else {
                if let Some(prev) = run_key {
                    WorkerState::flush_empty_str_run(
                        ctx.empty_str_shards,
                        prev,
                        run_count,
                        ctx.agg_mode,
                    );
                }
                run_key = Some(fk);
                run_count = 1;
            }
            continue;
        }
        let hf = hash_i64_i32(fk.k0, fk.k1, fk.null_bits);
        if let Some(c) = code_opt {
            let idx = c as usize;
            match ctx.cached.resolve(idx, ctx.byte_hasher) {
                LazyDictStr::Inline { hash: sh, key } => {
                    if use_empty_split && key.len == 0 {
                        if run_key == Some(fk) {
                            run_count += 1;
                        } else {
                            if let Some(prev) = run_key {
                                WorkerState::flush_empty_str_run(
                                    ctx.empty_str_shards,
                                    prev,
                                    run_count,
                                    ctx.agg_mode,
                                );
                            }
                            run_key = Some(fk);
                            run_count = 1;
                        }
                        continue;
                    }
                    let hash = combine_hashes(hf, sh);
                    ctx.l2_table
                        .add_row_inline(hash, fk, key, ctx.agg_mode, ctx.agg_cols, r);
                }
                LazyDictStr::Long { hash: sh } => {
                    let hash = combine_hashes(hf, sh);
                    let bytes = Some(varbinview_bytes_at(&ctx.cached.values, idx));
                    ctx.l2_table
                        .add_row(hash, fk, bytes, ctx.agg_mode, ctx.agg_cols, r);
                }
                LazyDictStr::Null | LazyDictStr::Unresolved => {
                    let hash = combine_hashes(hf, STR_NULL_HASH);
                    ctx.l2_table.add_row_inline(
                        hash,
                        fk,
                        LocalStrKey::null(),
                        ctx.agg_mode,
                        ctx.agg_cols,
                        r,
                    );
                }
            }
        } else {
            let hash = combine_hashes(hf, STR_NULL_HASH);
            ctx.l2_table.add_row_inline(
                hash,
                fk,
                LocalStrKey::null(),
                ctx.agg_mode,
                ctx.agg_cols,
                r,
            );
        }
        if ctx.l2_table.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
            ctx.l2_table.flush_into_parts(ctx.parts);
        }
    }
    if let Some(prev) = run_key {
        WorkerState::flush_empty_str_run(ctx.empty_str_shards, prev, run_count, ctx.agg_mode);
    }
}

/// Scatters non-null `i64` values from a Vortex column into `distinct_parts`
/// for global `COUNT(DISTINCT i64)` (`Q04`), using zero-alloc FastLanes L1
/// unpacking when non-null.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] or [`DataFusionError::External`] if
/// FastLanes unpacking or Vortex column decoding fails.
fn ingest_global_distinct_vortex(
    col: &VortexArrayRef,
    distinct_parts: &mut [Vec<i64>],
    prev_distinct: &mut Option<i64>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<()> {
    let dp = distinct_parts.len();
    if dp == 0 {
        return Ok(());
    }
    if matches!(
        col.validity(),
        Ok(Validity::NonNullable | Validity::AllValid)
    ) && col.as_opt::<Constant>().is_none()
    {
        let mut scratch = [0_i64; FL_CHUNK_SIZE];
        let mut prev = *prev_distinct;
        let handled = unpack_primitive_chunks::<i64, _>(col, &mut scratch, ctx, |vals| {
            for &v in vals {
                if prev == Some(v) {
                    #[cfg(test)]
                    {
                        CONSECUTIVE_DISTINCT_DEDUP_HITS.fetch_add(1, AtomicOrdering::Relaxed);
                    }
                    continue;
                }
                prev = Some(v);
                let part = hash_to_partition(mix64(v.cast_unsigned()), dp);
                distinct_parts[part].push(v);
            }
        })
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
        if handled {
            *prev_distinct = prev;
            return Ok(());
        }
    }
    let decoded = decode_vortex_int_col(col, ctx)?;
    ingest_global_distinct_decoded(col.len(), &decoded, distinct_parts, prev_distinct);
    Ok(())
}

/// Scatters non-null `i64` values from a decoded integer column into
/// `distinct_parts` for global `COUNT(DISTINCT i64)` (`Q04`), skipping
/// consecutive duplicate values in a single register.
fn ingest_global_distinct_decoded(
    num_rows: usize,
    col: &DecodedIntCol,
    distinct_parts: &mut [Vec<i64>],
    prev_distinct: &mut Option<i64>,
) {
    let dp = distinct_parts.len();
    if dp == 0 {
        return;
    }
    let mut prev = *prev_distinct;
    if let Some(vals) = col.as_non_null_i64_slice() {
        for &v in &vals[..num_rows] {
            if prev == Some(v) {
                #[cfg(test)]
                {
                    CONSECUTIVE_DISTINCT_DEDUP_HITS.fetch_add(1, AtomicOrdering::Relaxed);
                }
                continue;
            }
            prev = Some(v);
            let part = hash_to_partition(mix64(v.cast_unsigned()), dp);
            distinct_parts[part].push(v);
        }
        *prev_distinct = prev;
        return;
    }
    for r in 0..num_rows {
        if let Some(v) = col.get_i64(r) {
            if prev == Some(v) {
                #[cfg(test)]
                {
                    CONSECUTIVE_DISTINCT_DEDUP_HITS.fetch_add(1, AtomicOrdering::Relaxed);
                }
                continue;
            }
            prev = Some(v);
            let part = hash_to_partition(mix64(v.cast_unsigned()), dp);
            distinct_parts[part].push(v);
        }
    }
    *prev_distinct = prev;
}

/// Counts exact distinct `i64` values across one disjoint partition using 32
/// L3-resident sub-buckets and an 8-byte/slot [`FlatTagTable<i64>`] with AMAC
/// lookahead prefetching (`Q04`).
///
/// Retains `hold_reservations` until `chunks` are dropped and accounts all
/// deduplication table and sub-bucket allocations against `context`'s memory
/// pool.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the deduplication table
/// or sub-bucket scatter buffers exceed the query's memory pool.
fn count_distinct_i64_partition(
    chunks: Vec<Vec<i64>>,
    hold_reservations: Vec<MemoryReservation>,
    dp_idx: usize,
    context: &Arc<TaskContext>,
) -> DataFusionResult<u64> {
    let total: usize = chunks.iter().map(Vec::len).sum();
    if total == 0 {
        drop(chunks);
        drop(hold_reservations);
        return Ok(0);
    }
    let work_res = MemoryConsumer::new(format!("VortexAggregateExec[distinct-i64:{dp_idx}]"))
        .register(context.memory_pool());
    if total <= 65_536 {
        let mut table: FlatTagTable<i64> = FlatTagTable::with_capacity(total.min(65_536));
        work_res.try_resize(table.allocation_size())?;
        for vals in &chunks {
            for (i, &v) in vals.iter().enumerate() {
                if i + PREFETCH_LOOKAHEAD < vals.len() {
                    let pf_h = table_hash(mix64(vals[i + PREFETCH_LOOKAHEAD].cast_unsigned()));
                    table.prefetch(pf_h);
                }
                let th = table_hash(mix64(v.cast_unsigned()));
                let _ = table.get_or_insert_with(
                    th,
                    |&s| s == v,
                    |&s| table_hash(mix64(s.cast_unsigned())),
                    || v,
                );
            }
            work_res.try_resize(table.allocation_size())?;
        }
        let distinct = table.len() as u64;
        drop(chunks);
        drop(hold_reservations);
        drop(table);
        drop(work_res);
        return Ok(distinct);
    }
    let per_sub_est = total / FIXED_SUB_BUCKETS;
    work_res.try_resize(FIXED_SUB_BUCKETS.saturating_mul(per_sub_est) * size_of::<i64>())?;
    let mut sub_buckets: Vec<Vec<i64>> = (0..FIXED_SUB_BUCKETS)
        .map(|_| Vec::with_capacity(per_sub_est))
        .collect();
    for vals in &chunks {
        for &v in vals {
            let sb = hash_to_sub_bucket(mix64(v.cast_unsigned()));
            sub_buckets[sb].push(v);
        }
    }
    let sub_bytes: usize = sub_buckets
        .iter()
        .map(|v| v.capacity() * size_of::<i64>())
        .sum();
    work_res.try_resize(sub_bytes)?;
    drop(chunks);
    drop(hold_reservations);
    let mut table: FlatTagTable<i64> = FlatTagTable::new();
    let mut distinct = 0_u64;
    for sb_vals in &sub_buckets {
        if sb_vals.is_empty() {
            continue;
        }
        table.clear();
        for (i, &v) in sb_vals.iter().enumerate() {
            if i + PREFETCH_LOOKAHEAD < sb_vals.len() {
                let pf_h = table_hash(mix64(sb_vals[i + PREFETCH_LOOKAHEAD].cast_unsigned()));
                table.prefetch(pf_h);
            }
            let th = table_hash(mix64(v.cast_unsigned()));
            let _ = table.get_or_insert_with(
                th,
                |&s| s == v,
                |&s| table_hash(mix64(s.cast_unsigned())),
                || v,
            );
        }
        work_res.try_resize(sub_bytes + table.allocation_size())?;
        distinct = distinct.wrapping_add(table.len() as u64);
    }
    Ok(distinct)
}

/// Deduplicates one disjoint partition of `(RegionID, UserID)` pairs using 32
/// L3-resident sub-buckets and a 16-byte/slot [`FlatTagTable<DistinctI32I64>`]
/// with AMAC prefetching, returning partial per-`RegionID` distinct counts
/// (`Q08`, `Q09`).
///
/// Retains `hold_reservations` until `chunks` are dropped and accounts all
/// deduplication table, sub-bucket, and output-count allocations against
/// `context`'s memory pool.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the deduplication table
/// or sub-bucket scatter buffers exceed the query's memory pool.
fn count_distinct_i32_i64_partition(
    chunks: Vec<Vec<DistinctI32I64>>,
    hold_reservations: Vec<MemoryReservation>,
    dp_idx: usize,
    context: &Arc<TaskContext>,
) -> DataFusionResult<FixedHashTable> {
    let mut region_counts = FixedHashTable::new(&AggMode::CountOnly);
    let total: usize = chunks.iter().map(Vec::len).sum();
    if total == 0 {
        drop(chunks);
        drop(hold_reservations);
        return Ok(region_counts);
    }
    let work_res = MemoryConsumer::new(format!("VortexAggregateExec[distinct-i32-i64:{dp_idx}]"))
        .register(context.memory_pool());
    let mut table: FlatTagTable<DistinctI32I64> = FlatTagTable::new();
    if total <= 65_536 {
        for rows in &chunks {
            for (i, &pair) in rows.iter().enumerate() {
                if i + PREFETCH_LOOKAHEAD < rows.len() {
                    table.prefetch(table_hash(rows[i + PREFETCH_LOOKAHEAD].hash()));
                }
                let th = table_hash(pair.hash());
                let (_, inserted) = table.get_or_insert_with(
                    th,
                    |&s| s == pair,
                    |&s| table_hash(s.hash()),
                    || pair,
                );
                if inserted {
                    let opt_k1 = (pair.null_bit == 0).then_some(pair.k1);
                    region_counts.insert_count(hash_opt_i32(opt_k1), FixedKey::from_i32(opt_k1), 1);
                }
            }
            work_res.try_resize(table.allocation_size() + region_counts.allocated_bytes())?;
        }
        drop(chunks);
        drop(hold_reservations);
        return Ok(region_counts);
    }
    let per_sub_est = total / FIXED_SUB_BUCKETS;
    work_res
        .try_resize(FIXED_SUB_BUCKETS.saturating_mul(per_sub_est) * size_of::<DistinctI32I64>())?;
    let mut sub_buckets: Vec<Vec<DistinctI32I64>> = (0..FIXED_SUB_BUCKETS)
        .map(|_| Vec::with_capacity(per_sub_est))
        .collect();
    for rows in &chunks {
        for &pair in rows {
            sub_buckets[hash_to_sub_bucket(pair.hash())].push(pair);
        }
    }
    let sub_bytes: usize = sub_buckets
        .iter()
        .map(|v| v.capacity() * size_of::<DistinctI32I64>())
        .sum();
    work_res.try_resize(sub_bytes)?;
    drop(chunks);
    drop(hold_reservations);
    for sb_rows in &sub_buckets {
        if sb_rows.is_empty() {
            continue;
        }
        table.clear();
        for (i, &pair) in sb_rows.iter().enumerate() {
            if i + PREFETCH_LOOKAHEAD < sb_rows.len() {
                table.prefetch(table_hash(sb_rows[i + PREFETCH_LOOKAHEAD].hash()));
            }
            let th = table_hash(pair.hash());
            let (_, inserted) =
                table.get_or_insert_with(th, |&s| s == pair, |&s| table_hash(s.hash()), || pair);
            if inserted {
                let opt_k1 = (pair.null_bit == 0).then_some(pair.k1);
                region_counts.insert_count(hash_opt_i32(opt_k1), FixedKey::from_i32(opt_k1), 1);
            }
        }
        work_res
            .try_resize(sub_bytes + table.allocation_size() + region_counts.allocated_bytes())?;
    }
    Ok(region_counts)
}

// ---------------------------------------------------------------------------
// Top-K Comparison & Output RecordBatch Materialization
// ---------------------------------------------------------------------------

/// Compares two optional values under SQL `ASC`/`DESC` and `NULLS FIRST`/`LAST`.
#[inline]
fn cmp_opt<T>(
    a: Option<T>,
    b: Option<T>,
    descending: bool,
    nulls_first: bool,
    cmp_some: impl FnOnce(T, T) -> Ordering,
) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => {
            if nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Some(_), None) => {
            if nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (Some(va), Some(vb)) => {
            let ord = cmp_some(va, vb);
            if descending { ord.reverse() } else { ord }
        }
    }
}

/// Compares two [`FixedEntry`] records according to `top_k`.
#[inline]
fn cmp_fixed_entry(
    a: &FixedEntry,
    b: &FixedEntry,
    acc_slots: &[AccSlot],
    key_shape: &KeyShape,
    agg_mode: &AggMode,
    top_k: TopKSpec,
) -> Ordering {
    let num_keys = key_shape.num_keys();
    if top_k.sort_col_idx < num_keys {
        let slot = match key_shape {
            KeyShape::SingleInt32 { .. } => KeySlot::Int32,
            KeyShape::Int64Int32 { output_order, .. } => output_order[top_k.sort_col_idx],
            _ => KeySlot::Int64,
        };
        match slot {
            KeySlot::Int64 => cmp_opt(
                a.key.k0_opt(),
                b.key.k0_opt(),
                top_k.descending,
                top_k.nulls_first,
                |x, y| x.cmp(&y),
            ),
            KeySlot::Int32 => cmp_opt(
                a.key.k1_opt(),
                b.key.k1_opt(),
                top_k.descending,
                top_k.nulls_first,
                |x, y| x.cmp(&y),
            ),
            KeySlot::Utf8 => Ordering::Equal,
        }
    } else {
        let agg_idx = top_k.sort_col_idx - num_keys;
        match agg_mode {
            AggMode::Empty => Ordering::Equal,
            AggMode::CountOnly => cmp_opt(
                Some(a.count_or_acc_idx),
                Some(b.count_or_acc_idx),
                top_k.descending,
                top_k.nulls_first,
                |x, y| x.cmp(&y),
            ),
            AggMode::General(ops) => {
                let op = ops[agg_idx];
                let sa = acc_slots[a.count_or_acc_idx + agg_idx];
                let sb = acc_slots[b.count_or_acc_idx + agg_idx];
                match op {
                    AggOp::CountStar | AggOp::Sum { .. } | AggOp::CountDistinctI64 { .. } => {
                        cmp_opt(
                            sa.finalize_i64(op),
                            sb.finalize_i64(op),
                            top_k.descending,
                            top_k.nulls_first,
                            |x, y| x.cmp(&y),
                        )
                    }
                    AggOp::Avg { .. } => cmp_opt(
                        sa.finalize_f64(),
                        sb.finalize_f64(),
                        top_k.descending,
                        top_k.nulls_first,
                        |x, y| x.total_cmp(&y),
                    ),
                }
            }
        }
    }
}

/// Compares two [`StrEntry<MergedStrKey>`] records according to `top_k`.
#[inline]
fn cmp_str_entry(
    a: &StrEntry<MergedStrKey>,
    b: &StrEntry<MergedStrKey>,
    acc_slots: &[AccSlot],
    arenas: &[Vec<u8>],
    key_shape: &KeyShape,
    agg_mode: &AggMode,
    top_k: TopKSpec,
) -> Ordering {
    let num_keys = key_shape.num_keys();
    if top_k.sort_col_idx < num_keys {
        let slot = match key_shape {
            KeyShape::Int64Utf8View { output_order, .. } => output_order[top_k.sort_col_idx],
            KeyShape::Int64Int32Utf8View { output_order, .. } => output_order[top_k.sort_col_idx],
            _ => KeySlot::Utf8,
        };
        match slot {
            KeySlot::Int64 => {
                let va = (a.key.null_bits & 1 == 0).then_some(a.key.k0);
                let vb = (b.key.null_bits & 1 == 0).then_some(b.key.k0);
                cmp_opt(va, vb, top_k.descending, top_k.nulls_first, |x, y| {
                    x.cmp(&y)
                })
            }
            KeySlot::Int32 => {
                let va = (a.key.null_bits & 2 == 0).then_some(a.key.k1);
                let vb = (b.key.null_bits & 2 == 0).then_some(b.key.k1);
                cmp_opt(va, vb, top_k.descending, top_k.nulls_first, |x, y| {
                    x.cmp(&y)
                })
            }
            KeySlot::Utf8 => cmp_opt(
                a.key.str_key.as_bytes(arenas),
                b.key.str_key.as_bytes(arenas),
                top_k.descending,
                top_k.nulls_first,
                Ord::cmp,
            ),
        }
    } else {
        let agg_idx = top_k.sort_col_idx - num_keys;
        match agg_mode {
            AggMode::Empty => Ordering::Equal,
            AggMode::CountOnly => cmp_opt(
                Some(a.count_or_acc_idx),
                Some(b.count_or_acc_idx),
                top_k.descending,
                top_k.nulls_first,
                |x, y| x.cmp(&y),
            ),
            AggMode::General(ops) => {
                let op = ops[agg_idx];
                let sa = acc_slots[a.count_or_acc_idx + agg_idx];
                let sb = acc_slots[b.count_or_acc_idx + agg_idx];
                match op {
                    AggOp::CountStar | AggOp::Sum { .. } | AggOp::CountDistinctI64 { .. } => {
                        cmp_opt(
                            sa.finalize_i64(op),
                            sb.finalize_i64(op),
                            top_k.descending,
                            top_k.nulls_first,
                            |x, y| x.cmp(&y),
                        )
                    }
                    AggOp::Avg { .. } => cmp_opt(
                        sa.finalize_f64(),
                        sb.finalize_f64(),
                        top_k.descending,
                        top_k.nulls_first,
                        |x, y| x.total_cmp(&y),
                    ),
                }
            }
        }
    }
}

/// Emits Arrow aggregate columns for a slice of `count_or_acc_idx` entries.
fn build_agg_columns(
    count_or_acc_indices: &[usize],
    acc_slots: &[AccSlot],
    agg_mode: &AggMode,
    columns: &mut Vec<arrow::array::ArrayRef>,
) {
    let n = count_or_acc_indices.len();
    match agg_mode {
        AggMode::Empty => {}
        AggMode::CountOnly => {
            let mut b = Int64Builder::with_capacity(n);
            for &c in count_or_acc_indices {
                b.append_value((c as u64).cast_signed());
            }
            columns.push(Arc::new(b.finish()));
        }
        AggMode::General(ops) => {
            for (agg_idx, op) in ops.iter().enumerate() {
                match op {
                    AggOp::CountStar | AggOp::Sum { .. } | AggOp::CountDistinctI64 { .. } => {
                        let mut b = Int64Builder::with_capacity(n);
                        for &base in count_or_acc_indices {
                            b.append_option(acc_slots[base + agg_idx].finalize_i64(*op));
                        }
                        columns.push(Arc::new(b.finish()));
                    }
                    AggOp::Avg { .. } => {
                        let mut b = Float64Builder::with_capacity(n);
                        for &base in count_or_acc_indices {
                            b.append_option(acc_slots[base + agg_idx].finalize_f64());
                        }
                        columns.push(Arc::new(b.finish()));
                    }
                }
            }
        }
    }
}

/// Materializes a slice of [`FixedEntry`] items into an Arrow [`RecordBatch`].
fn materialize_fixed_batch(
    entries: &[FixedEntry],
    acc_slots: &[AccSlot],
    key_shape: &KeyShape,
    agg_mode: &AggMode,
    schema: &SchemaRef,
) -> DataFusionResult<RecordBatch> {
    let n = entries.len();
    let mut columns: Vec<arrow::array::ArrayRef> = Vec::with_capacity(schema.fields().len());
    let key_slots: &[KeySlot] = match key_shape {
        KeyShape::SingleInt32 { .. } => &[KeySlot::Int32],
        KeyShape::SingleInt64 { .. } => &[KeySlot::Int64],
        KeyShape::Int64Int32 { output_order, .. } => output_order,
        _ => &[],
    };
    for &slot in key_slots {
        match slot {
            KeySlot::Int64 => {
                let mut b = Int64Builder::with_capacity(n);
                for e in entries {
                    b.append_option(e.key.k0_opt());
                }
                columns.push(Arc::new(b.finish()));
            }
            KeySlot::Int32 => {
                let mut b = Int32Builder::with_capacity(n);
                for e in entries {
                    b.append_option(e.key.k1_opt());
                }
                columns.push(Arc::new(b.finish()));
            }
            KeySlot::Utf8 => {}
        }
    }
    let indices: Vec<usize> = entries.iter().map(|e| e.count_or_acc_idx).collect();
    build_agg_columns(&indices, acc_slots, agg_mode, &mut columns);
    RecordBatch::try_new(Arc::clone(schema), columns).map_err(DataFusionError::from)
}

/// Materializes a slice of [`StrEntry<MergedStrKey>`] items into an Arrow
/// [`RecordBatch`].
fn materialize_str_batch(
    entries: &[StrEntry<MergedStrKey>],
    acc_slots: &[AccSlot],
    arenas: &[Vec<u8>],
    key_shape: &KeyShape,
    agg_mode: &AggMode,
    schema: &SchemaRef,
) -> DataFusionResult<RecordBatch> {
    let n = entries.len();
    let mut columns: Vec<arrow::array::ArrayRef> = Vec::with_capacity(schema.fields().len());
    let key_slots: &[KeySlot] = match key_shape {
        KeyShape::SingleUtf8View { .. } => &[KeySlot::Utf8],
        KeyShape::Int64Utf8View { output_order, .. } => output_order,
        KeyShape::Int64Int32Utf8View { output_order, .. } => output_order,
        _ => &[],
    };
    for (col_idx, &slot) in key_slots.iter().enumerate() {
        match slot {
            KeySlot::Int64 => {
                let mut b = Int64Builder::with_capacity(n);
                for e in entries {
                    b.append_option((e.key.null_bits & 1 == 0).then_some(e.key.k0));
                }
                columns.push(Arc::new(b.finish()));
            }
            KeySlot::Int32 => {
                let mut b = Int32Builder::with_capacity(n);
                for e in entries {
                    b.append_option((e.key.null_bits & 2 == 0).then_some(e.key.k1));
                }
                columns.push(Arc::new(b.finish()));
            }
            KeySlot::Utf8 => match schema.field(col_idx).data_type() {
                DataType::Utf8View => {
                    let mut b = StringViewBuilder::with_capacity(n);
                    for e in entries {
                        match e.key.str_key.as_bytes(arenas) {
                            Some(bytes) => {
                                let s = std::str::from_utf8(bytes).map_err(|err| {
                                    DataFusionError::Execution(format!(
                                        "invalid UTF-8 in VortexAggregateExec string key: {err}"
                                    ))
                                })?;
                                b.append_value(s);
                            }
                            None => b.append_null(),
                        }
                    }
                    columns.push(Arc::new(b.finish()));
                }
                DataType::Utf8 => {
                    let mut b = StringBuilder::with_capacity(n, n * 16);
                    for e in entries {
                        match e.key.str_key.as_bytes(arenas) {
                            Some(bytes) => {
                                let s = std::str::from_utf8(bytes).map_err(|err| {
                                    DataFusionError::Execution(format!(
                                        "invalid UTF-8 in VortexAggregateExec string key: {err}"
                                    ))
                                })?;
                                b.append_value(s);
                            }
                            None => b.append_null(),
                        }
                    }
                    columns.push(Arc::new(b.finish()));
                }
                other => {
                    return Err(DataFusionError::Execution(format!(
                        "unsupported string output type {other:?} in VortexAggregateExec"
                    )));
                }
            },
        }
    }
    let indices: Vec<usize> = entries.iter().map(|e| e.count_or_acc_idx).collect();
    build_agg_columns(&indices, acc_slots, agg_mode, &mut columns);
    RecordBatch::try_new(Arc::clone(schema), columns).map_err(DataFusionError::from)
}

// ---------------------------------------------------------------------------
// Bounded K-Element Top-K Heap Selection
// ---------------------------------------------------------------------------

/// Sifts `pos` down in a max-heap of entry indices ordered by `cmp` (where
/// `Ordering::Greater` means *worse* in the requested sort order, so `heap[0]`
/// is always the current K-th worst threshold element).
#[inline]
fn top_k_sift_down<F>(heap: &mut [usize], mut pos: usize, cmp: &F)
where
    F: Fn(usize, usize) -> Ordering,
{
    let len = heap.len();
    loop {
        let left = 2 * pos + 1;
        if left >= len {
            break;
        }
        let right = left + 1;
        let worst_child = if right < len && cmp(heap[right], heap[left]) == Ordering::Greater {
            right
        } else {
            left
        };
        if cmp(heap[worst_child], heap[pos]) == Ordering::Greater {
            heap.swap(pos, worst_child);
            pos = worst_child;
        } else {
            break;
        }
    }
}

/// Sifts `pos` up in a max-heap of entry indices ordered by `cmp`.
#[inline]
fn top_k_sift_up<F>(heap: &mut [usize], mut pos: usize, cmp: &F)
where
    F: Fn(usize, usize) -> Ordering,
{
    while pos > 0 {
        let parent = (pos - 1) / 2;
        if cmp(heap[pos], heap[parent]) == Ordering::Greater {
            heap.swap(pos, parent);
            pos = parent;
        } else {
            break;
        }
    }
}

/// Selects the Top-`limit` entry indices from `0..len` using a bounded
/// `limit`-element max-heap (when `limit <= TOP_K_HEAP_LIMIT`) so 99.999% of
/// entries are rejected with a single comparison and zero swaps.
fn select_top_k_indices<F>(len: usize, limit: usize, cmp: F) -> Vec<usize>
where
    F: Fn(usize, usize) -> Ordering,
{
    if limit == 0 || len == 0 {
        return Vec::new();
    }
    if len <= limit {
        return (0..len).collect();
    }
    if limit > TOP_K_HEAP_LIMIT {
        let mut indices: Vec<usize> = (0..len).collect();
        indices.select_nth_unstable_by(limit, |&a, &b| cmp(a, b));
        indices.truncate(limit);
        return indices;
    }
    let mut heap = Vec::with_capacity(limit);
    for idx in 0..limit {
        heap.push(idx);
        top_k_sift_up(&mut heap, idx, &cmp);
    }
    for idx in limit..len {
        if cmp(idx, heap[0]) == Ordering::Less {
            heap[0] = idx;
            top_k_sift_down(&mut heap, 0, &cmp);
        }
    }
    heap
}

/// Register-threshold fast path for Top-K selection when sorting solely on a
/// non-null `u64` count column (`AggMode::CountOnly`, `AggOp::CountStar`, or
/// `AggOp::CountDistinctI64`).
///
/// Caches the current K-th worst count in a local register so 99.999% of
/// entries are rejected in a single integer comparison with zero heap work.
fn select_top_k_count_only(
    len: usize,
    limit: usize,
    descending: bool,
    get_count: impl Fn(usize) -> u64,
) -> Vec<usize> {
    if limit == 0 || len == 0 {
        return Vec::new();
    }
    if len <= limit {
        return (0..len).collect();
    }
    let cmp = |a: usize, b: usize| {
        let ord = get_count(a).cmp(&get_count(b));
        if descending { ord.reverse() } else { ord }
    };
    if limit > TOP_K_HEAP_LIMIT {
        let mut indices: Vec<usize> = (0..len).collect();
        indices.select_nth_unstable_by(limit, |&a, &b| cmp(a, b));
        indices.truncate(limit);
        return indices;
    }
    let mut heap = Vec::with_capacity(limit);
    for idx in 0..limit {
        heap.push(idx);
        top_k_sift_up(&mut heap, idx, &cmp);
    }
    let mut worst_count = get_count(heap[0]);
    if descending {
        for idx in limit..len {
            let c = get_count(idx);
            if c <= worst_count {
                continue;
            }
            heap[0] = idx;
            top_k_sift_down(&mut heap, 0, &cmp);
            worst_count = get_count(heap[0]);
        }
    } else {
        for idx in limit..len {
            let c = get_count(idx);
            if c >= worst_count {
                continue;
            }
            heap[0] = idx;
            top_k_sift_down(&mut heap, 0, &cmp);
            worst_count = get_count(heap[0]);
        }
    }
    heap
}

/// Selects the Top-K indices from `entries` for fixed-width entries, using the
/// register-threshold fast path when sorting on `CountOnly`, `CountStar`, or
/// `CountDistinctI64`.
fn select_top_k_fixed(
    entries: &[FixedEntry],
    acc_slots: &[AccSlot],
    key_shape: &KeyShape,
    agg_mode: &AggMode,
    tk: TopKSpec,
) -> Vec<usize> {
    if matches!(agg_mode, AggMode::CountOnly) && tk.sort_col_idx == key_shape.num_keys() {
        select_top_k_count_only(entries.len(), tk.limit, tk.descending, |i| {
            entries[i].count_or_acc_idx as u64
        })
    } else if let AggMode::General(ops) = agg_mode
        && tk.sort_col_idx >= key_shape.num_keys()
        && matches!(
            ops[tk.sort_col_idx - key_shape.num_keys()],
            AggOp::CountStar | AggOp::CountDistinctI64 { .. }
        )
    {
        let agg_idx = tk.sort_col_idx - key_shape.num_keys();
        select_top_k_count_only(entries.len(), tk.limit, tk.descending, |i| {
            acc_slots[entries[i].count_or_acc_idx + agg_idx].val
        })
    } else {
        select_top_k_indices(entries.len(), tk.limit, |a, b| {
            cmp_fixed_entry(&entries[a], &entries[b], acc_slots, key_shape, agg_mode, tk)
        })
    }
}

/// Selects the Top-K indices from `entries` for string-keyed entries, using the
/// register-threshold fast path when sorting on `CountOnly`, `CountStar`, or
/// `CountDistinctI64`.
fn select_top_k_str(
    entries: &[StrEntry<MergedStrKey>],
    acc_slots: &[AccSlot],
    arenas: &[Vec<u8>],
    key_shape: &KeyShape,
    agg_mode: &AggMode,
    tk: TopKSpec,
) -> Vec<usize> {
    if matches!(agg_mode, AggMode::CountOnly) && tk.sort_col_idx == key_shape.num_keys() {
        select_top_k_count_only(entries.len(), tk.limit, tk.descending, |i| {
            entries[i].count_or_acc_idx as u64
        })
    } else if let AggMode::General(ops) = agg_mode
        && tk.sort_col_idx >= key_shape.num_keys()
        && matches!(
            ops[tk.sort_col_idx - key_shape.num_keys()],
            AggOp::CountStar | AggOp::CountDistinctI64 { .. }
        )
    {
        let agg_idx = tk.sort_col_idx - key_shape.num_keys();
        select_top_k_count_only(entries.len(), tk.limit, tk.descending, |i| {
            acc_slots[entries[i].count_or_acc_idx + agg_idx].val
        })
    } else {
        select_top_k_indices(entries.len(), tk.limit, |a, b| {
            cmp_str_entry(
                &entries[a],
                &entries[b],
                acc_slots,
                arenas,
                key_shape,
                agg_mode,
                tk,
            )
        })
    }
}

// ---------------------------------------------------------------------------
// Phase 2 Partition Execution
// ---------------------------------------------------------------------------

/// Folds entries from a Phase 1 `FixedHashTable` belonging to sub-bucket `sb`
/// into `dst`.
fn fold_fixed_table_sub_bucket(
    src: &FixedHashTable,
    sb: usize,
    agg_mode: &AggMode,
    num_aggs: usize,
    dst: &mut FixedHashTable,
) {
    match agg_mode {
        AggMode::Empty => {
            for e in &src.entries {
                if hash_to_sub_bucket(e.hash) == sb {
                    dst.insert_empty(e.hash, e.key);
                }
            }
        }
        AggMode::CountOnly => {
            for e in &src.entries {
                if hash_to_sub_bucket(e.hash) == sb {
                    dst.insert_count(e.hash, e.key, e.count_or_acc_idx);
                }
            }
        }
        AggMode::General(ops) => {
            for e in &src.entries {
                if hash_to_sub_bucket(e.hash) == sb {
                    let base = e.count_or_acc_idx;
                    dst.merge_general(e.hash, e.key, ops, &src.acc_slots[base..base + num_aggs]);
                }
            }
        }
    }
}

/// Streams Phase 2 results incrementally for one fixed-width output partition.
///
/// Aggregates either directly (when all shards stayed in `Table` mode) or
/// sub-bucket by sub-bucket across the 32 L3-resident sub-buckets with 16-slot
/// lookahead bucket prefetching, yielding one [`OUTPUT_BATCH_ROWS`]
/// [`RecordBatch`] at a time so output buffers are never accumulated uncharged.
/// Cooperatively yields Tokio budget every [`PHASE2_YIELD_STRIDE`] entries and
/// per sub-bucket.
///
/// # Errors
///
/// Yields [`DataFusionError::ResourcesExhausted`] if the memory pool rejects a
/// reservation growth, or [`DataFusionError::ArrowError`] if batch construction
/// fails.
#[allow(
    clippy::too_many_arguments,
    reason = "internal Phase 2 stream constructor"
)]
fn stream_phase2_fixed(
    shards: Vec<FixedPhase1Shard>,
    reservations: Vec<MemoryReservation>,
    key_shape: KeyShape,
    agg_mode: AggMode,
    top_k: Option<TopKSpec>,
    schema: SchemaRef,
    context: Arc<TaskContext>,
    partition: usize,
    baseline: BaselineMetrics,
) -> SendableRecordBatchStream {
    let out_schema = Arc::clone(&schema);
    let stream = async_stream::try_stream! {
        let _timer = baseline.elapsed_compute().timer();
        let any_scattered = shards.iter().any(|s| {
            matches!(
                s,
                FixedPhase1Shard::Scattered { .. } | FixedPhase1Shard::ScatteredI64 { .. }
            )
        });
        let reservation = MemoryConsumer::new(format!("VortexAggregateExec[p2:{partition}]"))
            .register(context.memory_pool());
        let num_aggs = match &agg_mode {
            AggMode::Empty | AggMode::CountOnly => 0,
            AggMode::General(ops) => ops.len(),
        };

        if !any_scattered {
            let mut merged = FixedHashTable::new(&agg_mode);
            let mut processed = 0_usize;
            for shard in shards {
                if let FixedPhase1Shard::Table { table, .. } = shard {
                    match &agg_mode {
                        AggMode::Empty => {
                            for e in &table.entries {
                                merged.insert_empty(e.hash, e.key);
                                processed += 1;
                                if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                    tokio::task::consume_budget().await;
                                }
                            }
                        }
                        AggMode::CountOnly => {
                            for e in &table.entries {
                                merged.insert_count(e.hash, e.key, e.count_or_acc_idx);
                                processed += 1;
                                if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                    tokio::task::consume_budget().await;
                                }
                            }
                        }
                        AggMode::General(ops) => {
                            for e in &table.entries {
                                let base = e.count_or_acc_idx;
                                merged.merge_general(
                                    e.hash,
                                    e.key,
                                    ops,
                                    &table.acc_slots[base..base + num_aggs],
                                );
                                processed += 1;
                                if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                    tokio::task::consume_budget().await;
                                }
                            }
                        }
                    }
                    reservation.try_resize(merged.allocated_bytes())?;
                }
            }
            // All Phase 1 fixed shards have been consumed; release their reservations before emitting.
            drop(reservations);
            if merged.is_empty() {
                return;
            }
            if let Some(tk) = top_k {
                let top_idx = select_top_k_fixed(
                    &merged.entries,
                    &merged.acc_slots,
                    &key_shape,
                    &agg_mode,
                    tk,
                );
                let selected: Vec<FixedEntry> =
                    top_idx.into_iter().map(|i| merged.entries[i]).collect();
                let batch = materialize_fixed_batch(
                    &selected,
                    &merged.acc_slots,
                    &key_shape,
                    &agg_mode,
                    &schema,
                )?;
                baseline.record_output(batch.num_rows());
                yield batch;
                return;
            }
            for chunk in merged.entries.chunks(OUTPUT_BATCH_ROWS) {
                let batch = materialize_fixed_batch(
                    chunk,
                    &merged.acc_slots,
                    &key_shape,
                    &agg_mode,
                    &schema,
                )?;
                baseline.record_output(batch.num_rows());
                yield batch;
                tokio::task::consume_budget().await;
            }
            return;
        }

        // High-cardinality 32-way L3-resident sub-bucket merge: stream each
        // sub-bucket incrementally without buffering all output batches.
        // Dedicated 1-hop 24-byte `FlatTagTable<Int64Int32CountSlot>` fast path
        // for high-cardinality `(i64, i32)` `Empty` / `CountOnly`.
        if matches!(key_shape, KeyShape::Int64Int32 { .. })
            && matches!(agg_mode, AggMode::Empty | AggMode::CountOnly)
        {
            let mut count_table = Int64Int32CountTable::new();
            let mut sub_entries: Vec<FixedEntry> = Vec::new();
            let mut top_k_entries: Vec<FixedEntry> = Vec::new();
            let mut processed = 0_usize;

            for sb in 0..FIXED_SUB_BUCKETS {
                count_table.clear_for_reuse();
                for shard in &shards {
                    match shard {
                        FixedPhase1Shard::Table { table: src, .. } => {
                            for e in &src.entries {
                                if hash_to_sub_bucket(e.hash) == sb {
                                    if matches!(agg_mode, AggMode::Empty) {
                                        count_table.insert_empty(e.hash, e.key);
                                    } else {
                                        count_table.insert_count(
                                            e.hash,
                                            e.key,
                                            e.count_or_acc_idx as u64,
                                        );
                                    }
                                }
                            }
                        }
                        FixedPhase1Shard::Scattered {
                            pre_table,
                            sub_rows,
                            ..
                        } => {
                            for e in &pre_table.entries {
                                if hash_to_sub_bucket(e.hash) == sb {
                                    if matches!(agg_mode, AggMode::Empty) {
                                        count_table.insert_empty(e.hash, e.key);
                                    } else {
                                        count_table.insert_count(
                                            e.hash,
                                            e.key,
                                            e.count_or_acc_idx as u64,
                                        );
                                    }
                                }
                            }
                            let rows = &sub_rows[sb];
                            if matches!(agg_mode, AggMode::Empty) {
                                for (i, r) in rows.iter().enumerate() {
                                    if i + PREFETCH_LOOKAHEAD < rows.len() {
                                        count_table.prefetch(rows[i + PREFETCH_LOOKAHEAD].hash);
                                    }
                                    count_table.insert_empty(r.hash, r.fixed_key());
                                    processed += 1;
                                    if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                        tokio::task::consume_budget().await;
                                    }
                                }
                            } else {
                                for (i, r) in rows.iter().enumerate() {
                                    if i + PREFETCH_LOOKAHEAD < rows.len() {
                                        count_table.prefetch(rows[i + PREFETCH_LOOKAHEAD].hash);
                                    }
                                    count_table.insert_count(
                                        r.hash,
                                        r.fixed_key(),
                                        u64::from(r.count),
                                    );
                                    processed += 1;
                                    if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                        tokio::task::consume_budget().await;
                                    }
                                }
                            }
                        }
                        FixedPhase1Shard::ScatteredI64 { .. } => {}
                    }
                    reservation.try_resize(
                        count_table.allocated_bytes()
                            + sub_entries.capacity() * size_of::<FixedEntry>()
                            + top_k_entries.capacity() * size_of::<FixedEntry>(),
                    )?;
                }
                if !count_table.is_empty() {
                    if let Some(tk) = top_k {
                        if matches!(agg_mode, AggMode::CountOnly)
                            && tk.sort_col_idx == key_shape.num_keys()
                            && tk.limit <= TOP_K_HEAP_LIMIT
                        {
                            count_table.top_k_count_entries(
                                tk.limit,
                                tk.descending,
                                &mut top_k_entries,
                            );
                        } else {
                            count_table.drain_to_entries(&mut sub_entries);
                            let top_idx = select_top_k_fixed(
                                &sub_entries,
                                &[],
                                &key_shape,
                                &agg_mode,
                                tk,
                            );
                            for idx in top_idx {
                                top_k_entries.push(sub_entries[idx]);
                            }
                        }
                        reservation.try_resize(
                            count_table.allocated_bytes()
                                + sub_entries.capacity() * size_of::<FixedEntry>()
                                + top_k_entries.capacity() * size_of::<FixedEntry>(),
                        )?;
                    } else {
                        count_table.drain_to_entries(&mut sub_entries);
                        reservation.try_resize(
                            count_table.allocated_bytes()
                                + sub_entries.capacity() * size_of::<FixedEntry>()
                                + top_k_entries.capacity() * size_of::<FixedEntry>(),
                        )?;
                        for chunk in sub_entries.chunks(OUTPUT_BATCH_ROWS) {
                            let batch = materialize_fixed_batch(
                                chunk,
                                &[],
                                &key_shape,
                                &agg_mode,
                                &schema,
                            )?;
                            baseline.record_output(batch.num_rows());
                            yield batch;
                            tokio::task::consume_budget().await;
                        }
                    }
                }
                tokio::task::consume_budget().await;
            }

            drop(shards);
            drop(reservations);

            if let Some(tk) = top_k {
                if top_k_entries.is_empty() {
                    return;
                }
                let top_idx = select_top_k_fixed(
                    &top_k_entries,
                    &[],
                    &key_shape,
                    &agg_mode,
                    tk,
                );
                let selected: Vec<FixedEntry> =
                    top_idx.into_iter().map(|i| top_k_entries[i]).collect();
                let batch = materialize_fixed_batch(
                    &selected,
                    &[],
                    &key_shape,
                    &agg_mode,
                    &schema,
                )?;
                baseline.record_output(batch.num_rows());
                yield batch;
            }
            return;
        }

        // Dedicated 1-hop 32-byte `FlatTagTable<Int64Int32CountSumAvgSlot>`
        // fast path for high-cardinality non-null `Q32` (`(i64, i32)` +
        // `COUNT(*), SUM(i32), AVG(i32)`). Automatically falls back per
        // sub-bucket to `FixedHashTable` if any null key/value or `u32::MAX`
        // count overflow is encountered.
        let is_q32_count_sum_avg = matches!(key_shape, KeyShape::Int64Int32 { .. })
            && matches!(
                &agg_mode,
                AggMode::General(ops)
                    if matches!(
                        ops.as_slice(),
                        [AggOp::CountStar, AggOp::Sum { .. }, AggOp::Avg { .. }]
                    )
            )
            && shards.iter().all(|s| {
                matches!(
                    s,
                    FixedPhase1Shard::Table { .. }
                        | FixedPhase1Shard::Scattered {
                            sub_vals: ScatterVals::I32 { stride: 2, .. },
                            ..
                        }
                )
            });
        if is_q32_count_sum_avg {
            let mut q32_table = Int64Int32CountSumAvgTable::new();
            let mut sub_entries: Vec<FixedEntry> = Vec::new();
            let mut sub_accs: Vec<AccSlot> = Vec::new();
            let mut top_k_entries: Vec<FixedEntry> = Vec::new();
            let mut top_k_accs: Vec<AccSlot> = Vec::new();
            let mut processed = 0_usize;

            for sb in 0..FIXED_SUB_BUCKETS {
                q32_table.clear_for_reuse();
                let mut sb_needs_fallback = false;
                'q32_shards: for shard in &shards {
                    match shard {
                        FixedPhase1Shard::Table { table: src, .. } => {
                            for e in &src.entries {
                                if hash_to_sub_bucket(e.hash) == sb {
                                    let base = e.count_or_acc_idx;
                                    if !q32_table.try_merge_slots(
                                        e.hash,
                                        e.key,
                                        src.acc_slots[base],
                                        src.acc_slots[base + 1],
                                        src.acc_slots[base + 2],
                                    ) {
                                        sb_needs_fallback = true;
                                        break 'q32_shards;
                                    }
                                }
                            }
                        }
                        FixedPhase1Shard::Scattered {
                            pre_table,
                            sub_rows,
                            sub_vals: ScatterVals::I32 { sub_vals: vals_vec, .. },
                        } => {
                            for e in &pre_table.entries {
                                if hash_to_sub_bucket(e.hash) == sb {
                                    let base = e.count_or_acc_idx;
                                    if !q32_table.try_merge_slots(
                                        e.hash,
                                        e.key,
                                        pre_table.acc_slots[base],
                                        pre_table.acc_slots[base + 1],
                                        pre_table.acc_slots[base + 2],
                                    ) {
                                        sb_needs_fallback = true;
                                        break 'q32_shards;
                                    }
                                }
                            }
                            let rows = &sub_rows[sb];
                            let vals = &vals_vec[sb];
                            for (i, r) in rows.iter().enumerate() {
                                if i + PREFETCH_LOOKAHEAD < rows.len() {
                                    q32_table.prefetch(rows[i + PREFETCH_LOOKAHEAD].hash);
                                    prefetch_slice_element(vals, (i + PREFETCH_LOOKAHEAD) * 2);
                                }
                                let v_base = i * 2;
                                if r.null_bits != 0
                                    || !q32_table.try_insert_row(
                                        r.hash,
                                        r.k0,
                                        r.k1,
                                        vals[v_base],
                                        vals[v_base + 1],
                                    )
                                {
                                    sb_needs_fallback = true;
                                    break 'q32_shards;
                                }
                                processed += 1;
                                if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                    tokio::task::consume_budget().await;
                                }
                            }
                        }
                        _ => {}
                    }
                    reservation.try_resize(
                        q32_table.allocated_bytes()
                            + sub_entries.capacity() * size_of::<FixedEntry>()
                            + sub_accs.capacity() * size_of::<AccSlot>()
                            + top_k_entries.capacity() * size_of::<FixedEntry>()
                            + top_k_accs.capacity() * size_of::<AccSlot>(),
                    )?;
                }
                if !sb_needs_fallback {
                    if !q32_table.is_empty() {
                        if let Some(tk) = top_k {
                            if tk.sort_col_idx == key_shape.num_keys()
                                && tk.limit <= TOP_K_HEAP_LIMIT
                            {
                                q32_table.top_k_count_entries(
                                    tk.limit,
                                    tk.descending,
                                    &mut top_k_entries,
                                    &mut top_k_accs,
                                );
                            } else {
                                q32_table.drain_to_entries(&mut sub_entries, &mut sub_accs);
                                let top_idx = select_top_k_fixed(
                                    &sub_entries,
                                    &sub_accs,
                                    &key_shape,
                                    &agg_mode,
                                    tk,
                                );
                                for idx in top_idx {
                                    let e = sub_entries[idx];
                                    let dst_base = top_k_accs.len();
                                    let src_base = e.count_or_acc_idx;
                                    top_k_accs
                                        .extend_from_slice(&sub_accs[src_base..src_base + 3]);
                                    top_k_entries.push(FixedEntry {
                                        hash: e.hash,
                                        key: e.key,
                                        count_or_acc_idx: dst_base,
                                    });
                                }
                            }
                            reservation.try_resize(
                                q32_table.allocated_bytes()
                                    + sub_entries.capacity() * size_of::<FixedEntry>()
                                    + sub_accs.capacity() * size_of::<AccSlot>()
                                    + top_k_entries.capacity() * size_of::<FixedEntry>()
                                    + top_k_accs.capacity() * size_of::<AccSlot>(),
                            )?;
                        } else {
                            q32_table.drain_to_entries(&mut sub_entries, &mut sub_accs);
                            reservation.try_resize(
                                q32_table.allocated_bytes()
                                    + sub_entries.capacity() * size_of::<FixedEntry>()
                                    + sub_accs.capacity() * size_of::<AccSlot>()
                                    + top_k_entries.capacity() * size_of::<FixedEntry>()
                                    + top_k_accs.capacity() * size_of::<AccSlot>(),
                            )?;
                            for chunk in sub_entries.chunks(OUTPUT_BATCH_ROWS) {
                                let batch = materialize_fixed_batch(
                                    chunk,
                                    &sub_accs,
                                    &key_shape,
                                    &agg_mode,
                                    &schema,
                                )?;
                                baseline.record_output(batch.num_rows());
                                yield batch;
                                tokio::task::consume_budget().await;
                            }
                        }
                    }
                    tokio::task::consume_budget().await;
                    continue;
                }

                // Sub-bucket-scoped fallback for nullable inputs or `u32::MAX`
                // count overflow; drop `fb` at the end of `sb` so subsequent
                // sub-buckets stay on the packed 32-byte table.
                q32_table = Int64Int32CountSumAvgTable::new();
                sub_entries = Vec::new();
                sub_accs = Vec::new();
                let mut fb = FixedHashTable::new(&agg_mode);
                let AggMode::General(ops) = &agg_mode else {
                    unreachable!("is_q32_count_sum_avg requires AggMode::General");
                };
                for shard in &shards {
                    match shard {
                        FixedPhase1Shard::Table { table: src, .. } => {
                            fold_fixed_table_sub_bucket(src, sb, &agg_mode, num_aggs, &mut fb);
                        }
                        FixedPhase1Shard::Scattered {
                            pre_table,
                            sub_rows,
                            sub_vals: ScatterVals::I32 { sub_vals: vals_vec, .. },
                        } => {
                            fold_fixed_table_sub_bucket(
                                pre_table, sb, &agg_mode, num_aggs, &mut fb,
                            );
                            let rows = &sub_rows[sb];
                            let vals = &vals_vec[sb];
                            for (i, r) in rows.iter().enumerate() {
                                if i + PREFETCH_LOOKAHEAD < rows.len() {
                                    fb.prefetch(rows[i + PREFETCH_LOOKAHEAD].hash);
                                    prefetch_slice_element(vals, (i + PREFETCH_LOOKAHEAD) * 2);
                                }
                                let idx = fb.get_or_insert(r.hash, r.fixed_key(), true);
                                let base = fb.entries[idx].count_or_acc_idx;
                                let v_base = i * 2;
                                fb.acc_slots[base].val =
                                    fb.acc_slots[base].val.wrapping_add(1);
                                let v0 = (r.null_bits & 0x04 == 0).then(|| i64::from(vals[v_base]));
                                let v1 =
                                    (r.null_bits & 0x08 == 0).then(|| i64::from(vals[v_base + 1]));
                                fb.acc_slots[base + 1].accumulate_row(ops[1], v0);
                                fb.acc_slots[base + 2].accumulate_row(ops[2], v1);
                                processed += 1;
                                if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                    tokio::task::consume_budget().await;
                                }
                            }
                        }
                        _ => {}
                    }
                    reservation.try_resize(
                        fb.allocated_bytes()
                            + top_k_entries.capacity() * size_of::<FixedEntry>()
                            + top_k_accs.capacity() * size_of::<AccSlot>(),
                    )?;
                }
                if !fb.is_empty() {
                    if let Some(tk) = top_k {
                        let top_idx = select_top_k_fixed(
                            &fb.entries,
                            &fb.acc_slots,
                            &key_shape,
                            &agg_mode,
                            tk,
                        );
                        for idx in top_idx {
                            let e = fb.entries[idx];
                            let dst_base = top_k_accs.len();
                            let src_base = e.count_or_acc_idx;
                            top_k_accs.extend_from_slice(&fb.acc_slots[src_base..src_base + 3]);
                            top_k_entries.push(FixedEntry {
                                hash: e.hash,
                                key: e.key,
                                count_or_acc_idx: dst_base,
                            });
                        }
                        reservation.try_resize(
                            fb.allocated_bytes()
                                + top_k_entries.capacity() * size_of::<FixedEntry>()
                                + top_k_accs.capacity() * size_of::<AccSlot>(),
                        )?;
                    } else {
                        for chunk in fb.entries.chunks(OUTPUT_BATCH_ROWS) {
                            let batch = materialize_fixed_batch(
                                chunk,
                                &fb.acc_slots,
                                &key_shape,
                                &agg_mode,
                                &schema,
                            )?;
                            baseline.record_output(batch.num_rows());
                            yield batch;
                            tokio::task::consume_budget().await;
                        }
                    }
                }
                drop(fb);
                reservation.try_resize(
                    top_k_entries.capacity() * size_of::<FixedEntry>()
                        + top_k_accs.capacity() * size_of::<AccSlot>(),
                )?;
                tokio::task::consume_budget().await;
            }

            drop(shards);
            drop(reservations);

            if let Some(tk) = top_k {
                if top_k_entries.is_empty() {
                    return;
                }
                let top_idx = select_top_k_fixed(
                    &top_k_entries,
                    &top_k_accs,
                    &key_shape,
                    &agg_mode,
                    tk,
                );
                let selected: Vec<FixedEntry> =
                    top_idx.into_iter().map(|i| top_k_entries[i]).collect();
                let batch = materialize_fixed_batch(
                    &selected,
                    &top_k_accs,
                    &key_shape,
                    &agg_mode,
                    &schema,
                )?;
                baseline.record_output(batch.num_rows());
                yield batch;
            }
            return;
        }

        let mut table = FixedHashTable::new(&agg_mode);
        let mut top_k_entries: Vec<FixedEntry> = Vec::new();
        let mut top_k_accs: Vec<AccSlot> = Vec::new();
        let mut processed = 0_usize;

        for sb in 0..FIXED_SUB_BUCKETS {
            table.clear_for_reuse();
            for shard in &shards {
                match shard {
                    FixedPhase1Shard::Table { table: src, .. } => {
                        fold_fixed_table_sub_bucket(src, sb, &agg_mode, num_aggs, &mut table);
                    }
                    FixedPhase1Shard::ScatteredI64 {
                        pre_table,
                        sub_rows,
                    } => {
                        fold_fixed_table_sub_bucket(pre_table, sb, &agg_mode, num_aggs, &mut table);
                        let rows = &sub_rows[sb];
                        if matches!(&agg_mode, AggMode::Empty) {
                            for (i, r) in rows.iter().enumerate() {
                                if i + PREFETCH_LOOKAHEAD < rows.len() {
                                    table.prefetch(rows[i + PREFETCH_LOOKAHEAD].hash);
                                }
                                table.insert_empty(
                                    r.hash,
                                    FixedKey {
                                        k0: r.k0,
                                        k1: 0,
                                        null_bits: 0,
                                    },
                                );
                                processed += 1;
                                if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                    tokio::task::consume_budget().await;
                                }
                            }
                        } else {
                            for (i, r) in rows.iter().enumerate() {
                                if i + PREFETCH_LOOKAHEAD < rows.len() {
                                    table.prefetch(rows[i + PREFETCH_LOOKAHEAD].hash);
                                }
                                table.insert_count(
                                    r.hash,
                                    FixedKey {
                                        k0: r.k0,
                                        k1: 0,
                                        null_bits: 0,
                                    },
                                    1,
                                );
                                processed += 1;
                                if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                    tokio::task::consume_budget().await;
                                }
                            }
                        }
                    }
                    FixedPhase1Shard::Scattered {
                        pre_table,
                        sub_rows,
                        sub_vals,
                    } => {
                        fold_fixed_table_sub_bucket(pre_table, sb, &agg_mode, num_aggs, &mut table);
                        let rows = &sub_rows[sb];
                        match &agg_mode {
                            AggMode::Empty => {
                                for (i, r) in rows.iter().enumerate() {
                                    if i + PREFETCH_LOOKAHEAD < rows.len() {
                                        table.prefetch(rows[i + PREFETCH_LOOKAHEAD].hash);
                                    }
                                    table.insert_empty(r.hash, r.fixed_key());
                                    processed += 1;
                                    if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                        tokio::task::consume_budget().await;
                                    }
                                }
                            }
                            AggMode::CountOnly => {
                                for (i, r) in rows.iter().enumerate() {
                                    if i + PREFETCH_LOOKAHEAD < rows.len() {
                                        table.prefetch(rows[i + PREFETCH_LOOKAHEAD].hash);
                                    }
                                    table.insert_count(
                                        r.hash,
                                        r.fixed_key(),
                                        usize::from(r.count),
                                    );
                                    processed += 1;
                                    if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                        tokio::task::consume_budget().await;
                                    }
                                }
                            }
                            AggMode::General(ops) => match sub_vals {
                                ScatterVals::None => {
                                    for (i, r) in rows.iter().enumerate() {
                                        if i + PREFETCH_LOOKAHEAD < rows.len() {
                                            table.prefetch(rows[i + PREFETCH_LOOKAHEAD].hash);
                                        }
                                        let idx = table.get_or_insert(r.hash, r.fixed_key(), true);
                                        let base = table.entries[idx].count_or_acc_idx;
                                        for (op_i, op) in ops.iter().enumerate() {
                                            table.acc_slots[base + op_i].accumulate_row(*op, None);
                                        }
                                        processed += 1;
                                        if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                            tokio::task::consume_budget().await;
                                        }
                                    }
                                }
                                ScatterVals::I32 {
                                    sub_vals: vals_vec,
                                    stride,
                                } => {
                                    let vals = &vals_vec[sb];
                                    let stride = *stride;
                                    for (i, r) in rows.iter().enumerate() {
                                        if i + PREFETCH_LOOKAHEAD < rows.len() {
                                            table.prefetch(rows[i + PREFETCH_LOOKAHEAD].hash);
                                            prefetch_slice_element(
                                                vals,
                                                (i + PREFETCH_LOOKAHEAD) * stride,
                                            );
                                        }
                                        let idx = table.get_or_insert(r.hash, r.fixed_key(), true);
                                        let base = table.entries[idx].count_or_acc_idx;
                                        let v_base = i * stride;
                                        let mut val_idx = 0_u8;
                                        for (op_i, op) in ops.iter().enumerate() {
                                            match op {
                                                AggOp::CountStar => {
                                                    table.acc_slots[base + op_i].val = table
                                                        .acc_slots[base + op_i]
                                                        .val
                                                        .wrapping_add(1);
                                                }
                                                AggOp::CountDistinctI64 { .. } => {}
                                                AggOp::Sum { .. } | AggOp::Avg { .. } => {
                                                    let is_null =
                                                        (r.null_bits & (1_u8 << (2 + val_idx)))
                                                            != 0;
                                                    let input = (!is_null).then(|| {
                                                        i64::from(vals[v_base + usize::from(val_idx)])
                                                    });
                                                    table.acc_slots[base + op_i]
                                                        .accumulate_row(*op, input);
                                                    val_idx += 1;
                                                }
                                            }
                                        }
                                        processed += 1;
                                        if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                            tokio::task::consume_budget().await;
                                        }
                                    }
                                }
                                ScatterVals::I64 {
                                    sub_vals: vals_vec,
                                    stride,
                                } => {
                                    let vals = &vals_vec[sb];
                                    let stride = *stride;
                                    for (i, r) in rows.iter().enumerate() {
                                        if i + PREFETCH_LOOKAHEAD < rows.len() {
                                            table.prefetch(rows[i + PREFETCH_LOOKAHEAD].hash);
                                            prefetch_slice_element(
                                                vals,
                                                (i + PREFETCH_LOOKAHEAD) * stride,
                                            );
                                        }
                                        let idx = table.get_or_insert(r.hash, r.fixed_key(), true);
                                        let base = table.entries[idx].count_or_acc_idx;
                                        let v_base = i * stride;
                                        let mut val_idx = 0_u8;
                                        for (op_i, op) in ops.iter().enumerate() {
                                            match op {
                                                AggOp::CountStar => {
                                                    table.acc_slots[base + op_i].val = table
                                                        .acc_slots[base + op_i]
                                                        .val
                                                        .wrapping_add(1);
                                                }
                                                AggOp::CountDistinctI64 { .. } => {}
                                                AggOp::Sum { .. } | AggOp::Avg { .. } => {
                                                    let is_null =
                                                        (r.null_bits & (1_u8 << (2 + val_idx)))
                                                            != 0;
                                                    let input = (!is_null)
                                                        .then(|| vals[v_base + usize::from(val_idx)]);
                                                    table.acc_slots[base + op_i]
                                                        .accumulate_row(*op, input);
                                                    val_idx += 1;
                                                }
                                            }
                                        }
                                        processed += 1;
                                        if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                            tokio::task::consume_budget().await;
                                        }
                                    }
                                }
                                ScatterVals::General(sub_accs) => {
                                    let accs = &sub_accs[sb];
                                    for (i, r) in rows.iter().enumerate() {
                                        let base = i * num_aggs;
                                        table.merge_general(
                                            r.hash,
                                            r.fixed_key(),
                                            ops,
                                            &accs[base..base + num_aggs],
                                        );
                                        processed += 1;
                                        if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                            tokio::task::consume_budget().await;
                                        }
                                    }
                                }
                            },
                        }
                    }
                }
                reservation.try_resize(
                    table.allocated_bytes()
                        + top_k_entries.capacity() * size_of::<FixedEntry>()
                        + top_k_accs.capacity() * size_of::<AccSlot>(),
                )?;
            }
            if !table.is_empty() {
                if let Some(tk) = top_k {
                    let top_idx = select_top_k_fixed(
                        &table.entries,
                        &table.acc_slots,
                        &key_shape,
                        &agg_mode,
                        tk,
                    );
                    for idx in top_idx {
                        let e = table.entries[idx];
                        if num_aggs > 0 {
                            let dst_base = top_k_accs.len();
                            let src_base = e.count_or_acc_idx;
                            top_k_accs
                                .extend_from_slice(&table.acc_slots[src_base..src_base + num_aggs]);
                            top_k_entries.push(FixedEntry {
                                hash: e.hash,
                                key: e.key,
                                count_or_acc_idx: dst_base,
                            });
                        } else {
                            top_k_entries.push(e);
                        }
                    }
                } else {
                    for chunk in table.entries.chunks(OUTPUT_BATCH_ROWS) {
                        let batch = materialize_fixed_batch(
                            chunk,
                            &table.acc_slots,
                            &key_shape,
                            &agg_mode,
                            &schema,
                        )?;
                        baseline.record_output(batch.num_rows());
                        yield batch;
                        tokio::task::consume_budget().await;
                    }
                }
            }
            tokio::task::consume_budget().await;
        }

        drop(shards);
        drop(reservations);

        if let Some(tk) = top_k {
            if top_k_entries.is_empty() {
                return;
            }
            let top_idx = select_top_k_fixed(
                &top_k_entries,
                &top_k_accs,
                &key_shape,
                &agg_mode,
                tk,
            );
            let selected: Vec<FixedEntry> =
                top_idx.into_iter().map(|i| top_k_entries[i]).collect();
            let batch = materialize_fixed_batch(
                &selected,
                &top_k_accs,
                &key_shape,
                &agg_mode,
                &schema,
            )?;
            baseline.record_output(batch.num_rows());
            yield batch;
        }
    };
    Box::pin(RecordBatchStreamAdapter::new(out_schema, stream))
}

/// Converts a merged fixed-width entry from the empty-string fast path into a
/// [`StrEntry<MergedStrKey>`] with inline `""` string key (zero arena bytes).
#[inline]
const fn fixed_entry_to_empty_str_entry(e: FixedEntry) -> StrEntry<MergedStrKey> {
    StrEntry {
        hash: e.hash,
        key: StrCompositeKey {
            k0: e.key.k0,
            k1: e.key.k1,
            null_bits: e.key.null_bits,
            str_key: MergedStrKey::empty(),
        },
        count_or_acc_idx: e.count_or_acc_idx,
    }
}

/// Streams Phase 2 results incrementally for one string-keyed output partition
/// without copying any string bytes and without re-hashing.
///
/// Merges any disjoint fixed-width `empty_shards` (`str == ""`) via 1-hop
/// [`Int64Int32CountTable`] before merging non-empty [`FlushedStrPart`] shards.
/// When total incoming Phase 1 entries exceed [`STR_SUB_BUCKET_THRESHOLD`],
/// scatters compact 8-byte `(worker_idx, entry_idx)` references into 32
/// L3-resident sub-buckets and merges them one sub-bucket at a time into a
/// single reusable [`MergedStrHashTable`] with 16-slot lookahead bucket
/// prefetching, eliminating both DRAM thrashing and large `mmap` drop latency.
///
/// Only the Phase 2 hash table overhead (`table_only_allocated_bytes`) is
/// charged to the Phase 2 [`MemoryReservation`], because the transferred
/// Phase 1 byte arenas remain accounted under `reservations` until this stream
/// completes or is dropped.
///
/// # Errors
///
/// Yields [`DataFusionError::ResourcesExhausted`] if the memory pool rejects a
/// reservation growth, or [`DataFusionError::Execution`] /
/// [`DataFusionError::ArrowError`] if UTF-8 validation or batch construction
/// fails.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "internal Phase 2 stream constructor"
)]
fn stream_phase2_str(
    mut shards: Vec<FlushedStrPart>,
    empty_shards: Vec<FixedPhase1Shard>,
    reservations: Vec<MemoryReservation>,
    key_shape: KeyShape,
    agg_mode: AggMode,
    top_k: Option<TopKSpec>,
    schema: SchemaRef,
    context: Arc<TaskContext>,
    partition: usize,
    baseline: BaselineMetrics,
) -> SendableRecordBatchStream {
    let out_schema = Arc::clone(&schema);
    let stream = async_stream::try_stream! {
        let _timer = baseline.elapsed_compute().timer();
        let reservation = MemoryConsumer::new(format!("VortexAggregateExec[p2:{partition}]"))
            .register(context.memory_pool());

        // 1. Merge disjoint fixed-width `str == ""` shards (`Q16`, `Q18`) using
        //    pure fixed-width 1-hop `Int64Int32CountTable` with zero string bytes.
        let mut empty_top_k: Vec<StrEntry<MergedStrKey>> = Vec::new();
        let any_empty_scattered = empty_shards.iter().any(|s| {
            matches!(
                s,
                FixedPhase1Shard::Scattered { .. } | FixedPhase1Shard::ScatteredI64 { .. }
            )
        });
        let any_empty_table_rows = empty_shards
            .iter()
            .any(|s| matches!(s, FixedPhase1Shard::Table { table, .. } if !table.is_empty()));
        if any_empty_scattered || any_empty_table_rows {
            let mut count_table = Int64Int32CountTable::new();
            let mut sub_entries: Vec<FixedEntry> = Vec::new();
            let mut str_buf: Vec<StrEntry<MergedStrKey>> = Vec::new();
            let mut processed = 0_usize;

            if any_empty_scattered {
                for sb in 0..FIXED_SUB_BUCKETS {
                    count_table.clear_for_reuse();
                    for shard in &empty_shards {
                        match shard {
                            FixedPhase1Shard::Table { table: src, .. } => {
                                for e in &src.entries {
                                    if hash_to_sub_bucket(e.hash) == sb {
                                        if matches!(agg_mode, AggMode::Empty) {
                                            count_table.insert_empty(e.hash, e.key);
                                        } else {
                                            count_table.insert_count(
                                                e.hash,
                                                e.key,
                                                e.count_or_acc_idx as u64,
                                            );
                                        }
                                    }
                                }
                            }
                            FixedPhase1Shard::Scattered {
                                pre_table,
                                sub_rows,
                                ..
                            } => {
                                for e in &pre_table.entries {
                                    if hash_to_sub_bucket(e.hash) == sb {
                                        if matches!(agg_mode, AggMode::Empty) {
                                            count_table.insert_empty(e.hash, e.key);
                                        } else {
                                            count_table.insert_count(
                                                e.hash,
                                                e.key,
                                                e.count_or_acc_idx as u64,
                                            );
                                        }
                                    }
                                }
                                let rows = &sub_rows[sb];
                                if matches!(agg_mode, AggMode::Empty) {
                                    for (i, r) in rows.iter().enumerate() {
                                        if i + PREFETCH_LOOKAHEAD < rows.len() {
                                            count_table.prefetch(rows[i + PREFETCH_LOOKAHEAD].hash);
                                        }
                                        count_table.insert_empty(r.hash, r.fixed_key());
                                        processed += 1;
                                        if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                            tokio::task::consume_budget().await;
                                        }
                                    }
                                } else {
                                    for (i, r) in rows.iter().enumerate() {
                                        if i + PREFETCH_LOOKAHEAD < rows.len() {
                                            count_table.prefetch(rows[i + PREFETCH_LOOKAHEAD].hash);
                                        }
                                        count_table.insert_count(
                                            r.hash,
                                            r.fixed_key(),
                                            u64::from(r.count),
                                        );
                                        processed += 1;
                                        if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                            tokio::task::consume_budget().await;
                                        }
                                    }
                                }
                            }
                            FixedPhase1Shard::ScatteredI64 { .. } => {}
                        }
                        reservation.try_resize(
                            count_table.allocated_bytes()
                                + sub_entries.capacity() * size_of::<FixedEntry>()
                                + str_buf.capacity() * size_of::<StrEntry<MergedStrKey>>()
                                + empty_top_k.capacity() * size_of::<StrEntry<MergedStrKey>>(),
                        )?;
                    }
                    if !count_table.is_empty() {
                        if let Some(tk) = top_k
                            && matches!(agg_mode, AggMode::CountOnly)
                            && tk.sort_col_idx == key_shape.num_keys()
                            && tk.limit <= TOP_K_HEAP_LIMIT
                        {
                            sub_entries.clear();
                            count_table.top_k_count_entries(
                                tk.limit,
                                tk.descending,
                                &mut sub_entries,
                            );
                            empty_top_k.extend(
                                sub_entries
                                    .iter()
                                    .copied()
                                    .map(fixed_entry_to_empty_str_entry),
                            );
                            reservation.try_resize(
                                count_table.allocated_bytes()
                                    + sub_entries.capacity() * size_of::<FixedEntry>()
                                    + str_buf.capacity() * size_of::<StrEntry<MergedStrKey>>()
                                    + empty_top_k.capacity() * size_of::<StrEntry<MergedStrKey>>(),
                            )?;
                        } else {
                            count_table.drain_to_entries(&mut sub_entries);
                            str_buf.clear();
                            str_buf.extend(
                                sub_entries
                                    .iter()
                                    .copied()
                                    .map(fixed_entry_to_empty_str_entry),
                            );
                            reservation.try_resize(
                                count_table.allocated_bytes()
                                    + sub_entries.capacity() * size_of::<FixedEntry>()
                                    + str_buf.capacity() * size_of::<StrEntry<MergedStrKey>>()
                                    + empty_top_k.capacity() * size_of::<StrEntry<MergedStrKey>>(),
                            )?;
                            if let Some(tk) = top_k {
                                let top_idx =
                                    select_top_k_str(&str_buf, &[], &[], &key_shape, &agg_mode, tk);
                                for idx in top_idx {
                                    empty_top_k.push(str_buf[idx]);
                                }
                            } else {
                                for chunk in str_buf.chunks(OUTPUT_BATCH_ROWS) {
                                    let batch = materialize_str_batch(
                                        chunk,
                                        &[],
                                        &[],
                                        &key_shape,
                                        &agg_mode,
                                        &schema,
                                    )?;
                                    baseline.record_output(batch.num_rows());
                                    yield batch;
                                    tokio::task::consume_budget().await;
                                }
                            }
                        }
                    }
                    tokio::task::consume_budget().await;
                }
                if let Some(tk) = top_k && empty_top_k.len() > tk.limit {
                    let top_idx =
                        select_top_k_str(&empty_top_k, &[], &[], &key_shape, &agg_mode, tk);
                    empty_top_k = top_idx.into_iter().map(|i| empty_top_k[i]).collect();
                }
            } else {
                for shard in &empty_shards {
                    if let FixedPhase1Shard::Table { table: src, .. } = shard {
                        for e in &src.entries {
                            if matches!(agg_mode, AggMode::Empty) {
                                count_table.insert_empty(e.hash, e.key);
                            } else {
                                count_table.insert_count(
                                    e.hash,
                                    e.key,
                                    e.count_or_acc_idx as u64,
                                );
                            }
                            processed += 1;
                            if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                tokio::task::consume_budget().await;
                            }
                        }
                        reservation.try_resize(count_table.allocated_bytes())?;
                    }
                }
                if !count_table.is_empty() {
                    if let Some(tk) = top_k
                        && matches!(agg_mode, AggMode::CountOnly)
                        && tk.sort_col_idx == key_shape.num_keys()
                        && tk.limit <= TOP_K_HEAP_LIMIT
                    {
                        sub_entries.clear();
                        count_table.top_k_count_entries(
                            tk.limit,
                            tk.descending,
                            &mut sub_entries,
                        );
                        empty_top_k.extend(
                            sub_entries
                                .iter()
                                .copied()
                                .map(fixed_entry_to_empty_str_entry),
                        );
                    } else {
                        count_table.drain_to_entries(&mut sub_entries);
                        str_buf.clear();
                        str_buf.extend(
                            sub_entries
                                .iter()
                                .copied()
                                .map(fixed_entry_to_empty_str_entry),
                        );
                        reservation.try_resize(
                            count_table.allocated_bytes()
                                + sub_entries.capacity() * size_of::<FixedEntry>()
                                + str_buf.capacity() * size_of::<StrEntry<MergedStrKey>>(),
                        )?;
                        if let Some(tk) = top_k {
                            let top_idx =
                                select_top_k_str(&str_buf, &[], &[], &key_shape, &agg_mode, tk);
                            for idx in top_idx {
                                empty_top_k.push(str_buf[idx]);
                            }
                        } else {
                            for chunk in str_buf.chunks(OUTPUT_BATCH_ROWS) {
                                let batch = materialize_str_batch(
                                    chunk,
                                    &[],
                                    &[],
                                    &key_shape,
                                    &agg_mode,
                                    &schema,
                                )?;
                                baseline.record_output(batch.num_rows());
                                yield batch;
                                tokio::task::consume_budget().await;
                            }
                        }
                    }
                }
            }
            drop(count_table);
            drop(sub_entries);
            drop(str_buf);
        }
        drop(empty_shards);
        let empty_top_k_bytes = empty_top_k.capacity() * size_of::<StrEntry<MergedStrKey>>();
        reservation.try_resize(empty_top_k_bytes)?;

        let total_entries: usize = shards.iter().map(|s| s.entries.len()).sum();
        if total_entries == 0 {
            if let Some(tk) = top_k && !empty_top_k.is_empty() {
                let top_idx = select_top_k_str(&empty_top_k, &[], &[], &key_shape, &agg_mode, tk);
                let selected: Vec<StrEntry<MergedStrKey>> =
                    top_idx.into_iter().map(|i| empty_top_k[i]).collect();
                let batch = materialize_str_batch(
                    &selected,
                    &[],
                    &[],
                    &key_shape,
                    &agg_mode,
                    &schema,
                )?;
                baseline.record_output(batch.num_rows());
                yield batch;
            }
            drop(shards);
            drop(reservations);
            return;
        }
        let num_aggs = match &agg_mode {
            AggMode::Empty | AggMode::CountOnly => 0,
            AggMode::General(ops) => ops.len(),
        };
        let arenas: Vec<Vec<u8>> = shards
            .iter_mut()
            .map(|s| std::mem::take(&mut s.arena))
            .collect();

        let distinct_op_idx = agg_mode.count_distinct_i64().map(|(op_idx, _)| op_idx);
        if distinct_op_idx.is_some() || total_entries <= STR_SUB_BUCKET_THRESHOLD {
            let estimated: usize = shards.iter().map(|s| s.entries.len()).max().unwrap_or(0);
            let mut merged = MergedStrHashTable::new(&agg_mode, arenas, estimated);
            reservation.try_resize(merged.table_only_allocated_bytes() + empty_top_k_bytes)?;

            let mut local_to_merged: Vec<Vec<u32>> = if distinct_op_idx.is_some() {
                shards
                    .iter()
                    .map(|s| Vec::with_capacity(s.entries.len()))
                    .collect()
            } else {
                Vec::new()
            };
            let mut all_distinct_pairs: Vec<Vec<(u32, i64)>> = if distinct_op_idx.is_some() {
                Vec::with_capacity(shards.len())
            } else {
                Vec::new()
            };

            let mut processed = 0_usize;
            for (worker_idx, shard) in shards.into_iter().enumerate() {
                let worker_idx_u32 = u32::try_from(worker_idx).expect("worker count fits in u32");
                if distinct_op_idx.is_some() {
                    all_distinct_pairs.push(shard.distinct_pairs);
                }
                let entries = &shard.entries;
                for (i, &entry) in entries.iter().enumerate() {
                    if i + PREFETCH_LOOKAHEAD < entries.len() {
                        merged.prefetch(entries[i + PREFETCH_LOOKAHEAD].hash);
                    }
                    let m_idx = merged.merge_entry(worker_idx_u32, entry, &agg_mode, &shard.acc_slots);
                    if distinct_op_idx.is_some() {
                        local_to_merged[worker_idx].push(m_idx);
                    }
                    processed += 1;
                    if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                        tokio::task::consume_budget().await;
                    }
                }
                reservation.try_resize(merged.table_only_allocated_bytes() + empty_top_k_bytes)?;
            }

            // Deduplicate `(merged_group_idx, distinct_val)` pairs for `COUNT(DISTINCT i64)` (`Q13`).
            if let Some(op_idx) = distinct_op_idx {
                #[cfg(test)]
                {
                    COUNT_DISTINCT_EXEC_HITS.fetch_add(1, AtomicOrdering::Relaxed);
                }
                let map_bytes: usize = local_to_merged
                    .iter()
                    .map(|v| v.capacity() * size_of::<u32>())
                    .sum();
                let total_pairs: usize = all_distinct_pairs.iter().map(Vec::len).sum();
                if total_pairs > 0 {
                    let mut d_table: FlatTagTable<DistinctGroupI64> = FlatTagTable::new();
                    if total_pairs <= 65_536 {
                        for (w_idx, pairs) in all_distinct_pairs.iter().enumerate() {
                            let map = &local_to_merged[w_idx];
                            for (i, &(local_g, dv)) in pairs.iter().enumerate() {
                                if i + PREFETCH_LOOKAHEAD < pairs.len() {
                                    let (pf_lg, pf_dv) = pairs[i + PREFETCH_LOOKAHEAD];
                                    let pf_pair = DistinctGroupI64 {
                                        distinct_val: pf_dv,
                                        group_idx: map[pf_lg as usize],
                                        _pad: 0,
                                    };
                                    d_table.prefetch(table_hash(pf_pair.hash()));
                                }
                                let g_idx = map[local_g as usize];
                                let pair = DistinctGroupI64 {
                                    distinct_val: dv,
                                    group_idx: g_idx,
                                    _pad: 0,
                                };
                                let th = table_hash(pair.hash());
                                let (_, inserted) = d_table.get_or_insert_with(
                                    th,
                                    |&s| s == pair,
                                    |&s| table_hash(s.hash()),
                                    || pair,
                                );
                                if inserted {
                                    let base = merged.entries[g_idx as usize].count_or_acc_idx;
                                    merged.acc_slots[base + op_idx].val =
                                        merged.acc_slots[base + op_idx].val.wrapping_add(1);
                                }
                            }
                            reservation.try_resize(
                                merged.table_only_allocated_bytes()
                                    + map_bytes
                                    + d_table.allocation_size(),
                            )?;
                        }
                    } else {
                        let per_sub_est = total_pairs / FIXED_SUB_BUCKETS;
                        reservation.try_resize(
                            merged.table_only_allocated_bytes()
                                + map_bytes
                                + FIXED_SUB_BUCKETS.saturating_mul(per_sub_est)
                                    * size_of::<DistinctGroupI64>(),
                        )?;
                        let mut sub_buckets: Vec<Vec<DistinctGroupI64>> = (0..FIXED_SUB_BUCKETS)
                            .map(|_| Vec::with_capacity(per_sub_est))
                            .collect();
                        for (w_idx, pairs) in all_distinct_pairs.iter().enumerate() {
                            let map = &local_to_merged[w_idx];
                            for &(local_g, dv) in pairs {
                                let pair = DistinctGroupI64 {
                                    distinct_val: dv,
                                    group_idx: map[local_g as usize],
                                    _pad: 0,
                                };
                                sub_buckets[hash_to_sub_bucket(pair.hash())].push(pair);
                            }
                        }
                        let sub_bytes: usize = sub_buckets
                            .iter()
                            .map(|v| v.capacity() * size_of::<DistinctGroupI64>())
                            .sum();
                        drop(all_distinct_pairs);
                        drop(local_to_merged);
                        reservation.try_resize(merged.table_only_allocated_bytes() + sub_bytes)?;
                        for sb_pairs in &sub_buckets {
                            if sb_pairs.is_empty() {
                                continue;
                            }
                            d_table.clear();
                            for (i, &pair) in sb_pairs.iter().enumerate() {
                                if i + PREFETCH_LOOKAHEAD < sb_pairs.len() {
                                    d_table.prefetch(table_hash(
                                        sb_pairs[i + PREFETCH_LOOKAHEAD].hash(),
                                    ));
                                }
                                let th = table_hash(pair.hash());
                                let (_, inserted) = d_table.get_or_insert_with(
                                    th,
                                    |&s| s == pair,
                                    |&s| table_hash(s.hash()),
                                    || pair,
                                );
                                if inserted {
                                    let base = merged.entries[pair.group_idx as usize].count_or_acc_idx;
                                    merged.acc_slots[base + op_idx].val =
                                        merged.acc_slots[base + op_idx].val.wrapping_add(1);
                                }
                            }
                            reservation.try_resize(
                                merged.table_only_allocated_bytes()
                                    + sub_bytes
                                    + d_table.allocation_size(),
                            )?;
                            tokio::task::consume_budget().await;
                        }
                    }
                    drop(d_table);
                    reservation.try_resize(merged.table_only_allocated_bytes() + empty_top_k_bytes)?;
                }
            }

            if let Some(tk) = top_k {
                let top_idx = select_top_k_str(
                    &merged.entries,
                    &merged.acc_slots,
                    &merged.arenas,
                    &key_shape,
                    &agg_mode,
                    tk,
                );
                let mut selected: Vec<StrEntry<MergedStrKey>> =
                    top_idx.into_iter().map(|i| merged.entries[i]).collect();
                if !empty_top_k.is_empty() {
                    selected.extend(empty_top_k);
                    let final_idx = select_top_k_str(
                        &selected,
                        &merged.acc_slots,
                        &merged.arenas,
                        &key_shape,
                        &agg_mode,
                        tk,
                    );
                    selected = final_idx.into_iter().map(|i| selected[i]).collect();
                }
                let batch = materialize_str_batch(
                    &selected,
                    &merged.acc_slots,
                    &merged.arenas,
                    &key_shape,
                    &agg_mode,
                    &schema,
                )?;
                baseline.record_output(batch.num_rows());
                yield batch;
                drop(merged);
                drop(reservations);
                return;
            }

            for chunk in merged.entries.chunks(OUTPUT_BATCH_ROWS) {
                let batch = materialize_str_batch(
                    chunk,
                    &merged.acc_slots,
                    &merged.arenas,
                    &key_shape,
                    &agg_mode,
                    &schema,
                )?;
                baseline.record_output(batch.num_rows());
                yield batch;
                tokio::task::consume_budget().await;
            }
            drop(merged);
            drop(reservations);
            return;
        }

        // High-cardinality 32-way L3-resident sub-bucket merge:
        // 1. Count entries per sub-bucket, then scatter compact 8-byte
        //    `(worker_idx: u32, entry_idx: u32)` references into 32 sub-buckets.
        let mut counts = [0_usize; FIXED_SUB_BUCKETS];
        for shard in &shards {
            for e in &shard.entries {
                counts[hash_to_sub_bucket(e.hash)] += 1;
            }
        }
        let mut sub_refs: Vec<Vec<(u32, u32)>> = counts
            .iter()
            .map(|&c| Vec::with_capacity(c))
            .collect();
        let scatter_bytes: usize = sub_refs
            .iter()
            .map(|v| v.capacity() * size_of::<(u32, u32)>())
            .sum();
        let est_per_sub = (total_entries / FIXED_SUB_BUCKETS).max(64);
        let mut merged = MergedStrHashTable::new(&agg_mode, arenas, est_per_sub);
        reservation.try_resize(merged.table_only_allocated_bytes() + scatter_bytes)?;

        for (w_idx, shard) in shards.iter().enumerate() {
            let w_u32 = u32::try_from(w_idx).expect("worker count fits in u32");
            for (e_idx, e) in shard.entries.iter().enumerate() {
                let e_u32 = u32::try_from(e_idx).expect("entry index fits in u32");
                sub_refs[hash_to_sub_bucket(e.hash)].push((w_u32, e_u32));
            }
        }
        tokio::task::consume_budget().await;

        let mut top_k_entries: Vec<StrEntry<MergedStrKey>> = empty_top_k;
        let mut top_k_accs: Vec<AccSlot> = Vec::new();
        let mut processed = 0_usize;

        for refs in &sub_refs {
            if refs.is_empty() {
                continue;
            }
            merged.clear_for_reuse();
            for (i, &(w_idx, e_idx)) in refs.iter().enumerate() {
                if i + PREFETCH_LOOKAHEAD < refs.len() {
                    let (pf_w, pf_e) = refs[i + PREFETCH_LOOKAHEAD];
                    merged.prefetch(shards[pf_w as usize].entries[pf_e as usize].hash);
                }
                let shard = &shards[w_idx as usize];
                let entry = shard.entries[e_idx as usize];
                let _ = merged.merge_entry(w_idx, entry, &agg_mode, &shard.acc_slots);
                processed += 1;
                if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                    tokio::task::consume_budget().await;
                }
            }
            reservation.try_resize(
                merged.table_only_allocated_bytes()
                    + scatter_bytes
                    + top_k_entries.capacity() * size_of::<StrEntry<MergedStrKey>>()
                    + top_k_accs.capacity() * size_of::<AccSlot>(),
            )?;

            if let Some(tk) = top_k {
                let top_idx = select_top_k_str(
                    &merged.entries,
                    &merged.acc_slots,
                    &merged.arenas,
                    &key_shape,
                    &agg_mode,
                    tk,
                );
                for idx in top_idx {
                    let e = merged.entries[idx];
                    if num_aggs > 0 {
                        let dst_base = top_k_accs.len();
                        let src_base = e.count_or_acc_idx;
                        top_k_accs
                            .extend_from_slice(&merged.acc_slots[src_base..src_base + num_aggs]);
                        top_k_entries.push(StrEntry {
                            hash: e.hash,
                            key: e.key,
                            count_or_acc_idx: dst_base,
                        });
                    } else {
                        top_k_entries.push(e);
                    }
                }
            } else {
                for chunk in merged.entries.chunks(OUTPUT_BATCH_ROWS) {
                    let batch = materialize_str_batch(
                        chunk,
                        &merged.acc_slots,
                        &merged.arenas,
                        &key_shape,
                        &agg_mode,
                        &schema,
                    )?;
                    baseline.record_output(batch.num_rows());
                    yield batch;
                    tokio::task::consume_budget().await;
                }
            }
            tokio::task::consume_budget().await;
        }

        drop(sub_refs);
        drop(shards);

        if let Some(tk) = top_k && !top_k_entries.is_empty() {
            let top_idx = select_top_k_str(
                &top_k_entries,
                &top_k_accs,
                &merged.arenas,
                &key_shape,
                &agg_mode,
                tk,
            );
            let selected: Vec<StrEntry<MergedStrKey>> =
                top_idx.into_iter().map(|i| top_k_entries[i]).collect();
            let batch = materialize_str_batch(
                &selected,
                &top_k_accs,
                &merged.arenas,
                &key_shape,
                &agg_mode,
                &schema,
            )?;
            baseline.record_output(batch.num_rows());
            yield batch;
        }
        drop(merged);
        drop(reservations);
    };
    Box::pin(RecordBatchStreamAdapter::new(out_schema, stream))
}

// ---------------------------------------------------------------------------
// Exact Unordered LIMIT Semi-Join (`Q17`)
// ---------------------------------------------------------------------------

/// One exact distinct group key locked during the unordered-limit pilot phase.
#[derive(Clone, PartialEq, Eq)]
struct LockedKeyEntry {
    k0: Option<i64>,
    k1: Option<i32>,
    str_val: Option<Vec<u8>>,
}

/// Frozen set of `K` distinct group keys (`K <= UNORDERED_LIMIT_SEMIJOIN_MAX`)
/// shared across all parallel Phase 1 workers for exact unordered `LIMIT K`
/// aggregation (`Q17`).
///
/// Includes a 64-bit register-resident Bloom mask over `k0` so non-matching
/// rows are rejected in ~2 CPU cycles without decoding string or aggregate
/// columns.
struct LockedKeys {
    entries: Vec<LockedKeyEntry>,
    i64_bloom: u64,
    has_null_i64: bool,
}

impl LockedKeys {
    /// Returns total heap bytes reserved by the locked key entries and their
    /// owned string buffers.
    fn allocated_bytes(&self) -> usize {
        self.entries.capacity() * size_of::<LockedKeyEntry>()
            + self
                .entries
                .iter()
                .map(|e| e.str_val.as_ref().map_or(0, Vec::capacity))
                .sum::<usize>()
    }

    /// Collects up to `limit` distinct group keys from `batch` according to
    /// `key_shape`, returning `true` once `entries.len() == limit`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] or [`DataFusionError::External`]
    /// if Vortex or Arrow column decoding fails.
    fn collect_from_batch(
        &mut self,
        batch: &VortexScanBatch,
        key_shape: &KeyShape,
        limit: usize,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<bool> {
        if self.entries.len() >= limit {
            return Ok(true);
        }
        match batch {
            VortexScanBatch::Vortex(chunk) => {
                let num_rows = chunk.len();
                if num_rows == 0 {
                    return Ok(false);
                }
                let struct_array = chunk
                    .clone()
                    .execute::<StructArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let nfields = struct_array.struct_fields().nfields();
                let fields: Vec<VortexArrayRef> = (0..nfields)
                    .map(|i| struct_array.unmasked_field(i).clone())
                    .collect();
                match key_shape {
                    KeyShape::SingleInt32 { col_idx } => {
                        let c1 = decode_vortex_int_col(&fields[*col_idx], ctx)?;
                        for r in 0..num_rows {
                            let entry = LockedKeyEntry {
                                k0: None,
                                k1: c1.get_i32_key(r, Int32KeySource::Column(*col_idx)),
                                str_val: None,
                            };
                            if self.try_insert(entry, limit) {
                                return Ok(true);
                            }
                        }
                    }
                    KeyShape::SingleInt64 { col_idx } => {
                        let c0 = decode_vortex_int_col(&fields[*col_idx], ctx)?;
                        for r in 0..num_rows {
                            let entry = LockedKeyEntry {
                                k0: c0.get_i64(r),
                                k1: None,
                                str_val: None,
                            };
                            if self.try_insert(entry, limit) {
                                return Ok(true);
                            }
                        }
                    }
                    KeyShape::SingleUtf8View { col_idx } => {
                        let cs = decode_vortex_str_col(&fields[*col_idx], ctx)?;
                        for r in 0..num_rows {
                            let entry = LockedKeyEntry {
                                k0: None,
                                k1: None,
                                str_val: cs.get_bytes(r).map(<[u8]>::to_vec),
                            };
                            if self.try_insert(entry, limit) {
                                return Ok(true);
                            }
                        }
                    }
                    KeyShape::Int64Int32 {
                        i64_col, i32_src, ..
                    } => {
                        let c0 = decode_vortex_int_col(&fields[*i64_col], ctx)?;
                        let k1_idx = match *i32_src {
                            Int32KeySource::Column(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt32(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt64(i) => i,
                        };
                        let c1 = decode_vortex_int_col(&fields[k1_idx], ctx)?;
                        for r in 0..num_rows {
                            let entry = LockedKeyEntry {
                                k0: c0.get_i64(r),
                                k1: c1.get_i32_key(r, *i32_src),
                                str_val: None,
                            };
                            if self.try_insert(entry, limit) {
                                return Ok(true);
                            }
                        }
                    }
                    KeyShape::Int64Utf8View {
                        i64_col, str_col, ..
                    } => {
                        let c0 = decode_vortex_int_col(&fields[*i64_col], ctx)?;
                        let cs = decode_vortex_str_col(&fields[*str_col], ctx)?;
                        for r in 0..num_rows {
                            let entry = LockedKeyEntry {
                                k0: c0.get_i64(r),
                                k1: None,
                                str_val: cs.get_bytes(r).map(<[u8]>::to_vec),
                            };
                            if self.try_insert(entry, limit) {
                                return Ok(true);
                            }
                        }
                    }
                    KeyShape::Int64Int32Utf8View {
                        i64_col,
                        i32_src,
                        str_col,
                        ..
                    } => {
                        let c0 = decode_vortex_int_col(&fields[*i64_col], ctx)?;
                        let k1_idx = match *i32_src {
                            Int32KeySource::Column(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt32(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt64(i) => i,
                        };
                        let c1 = decode_vortex_int_col(&fields[k1_idx], ctx)?;
                        let cs = decode_vortex_str_col(&fields[*str_col], ctx)?;
                        for r in 0..num_rows {
                            let entry = LockedKeyEntry {
                                k0: c0.get_i64(r),
                                k1: c1.get_i32_key(r, *i32_src),
                                str_val: cs.get_bytes(r).map(<[u8]>::to_vec),
                            };
                            if self.try_insert(entry, limit) {
                                return Ok(true);
                            }
                        }
                    }
                    KeyShape::Empty => {}
                }
            }
            VortexScanBatch::Arrow(batch) => {
                let num_rows = batch.num_rows();
                if num_rows == 0 {
                    return Ok(false);
                }
                match key_shape {
                    KeyShape::SingleInt32 { col_idx } => {
                        let c1 = decode_arrow_int_col(batch, *col_idx)?;
                        for r in 0..num_rows {
                            let entry = LockedKeyEntry {
                                k0: None,
                                k1: c1.get_i32_key(r, Int32KeySource::Column(*col_idx)),
                                str_val: None,
                            };
                            if self.try_insert(entry, limit) {
                                return Ok(true);
                            }
                        }
                    }
                    KeyShape::SingleInt64 { col_idx } => {
                        let c0 = decode_arrow_int_col(batch, *col_idx)?;
                        for r in 0..num_rows {
                            let entry = LockedKeyEntry {
                                k0: c0.get_i64(r),
                                k1: None,
                                str_val: None,
                            };
                            if self.try_insert(entry, limit) {
                                return Ok(true);
                            }
                        }
                    }
                    KeyShape::SingleUtf8View { col_idx } => {
                        let cs = decode_arrow_str_col(batch, *col_idx)?;
                        for r in 0..num_rows {
                            let entry = LockedKeyEntry {
                                k0: None,
                                k1: None,
                                str_val: cs.get_bytes(r).map(<[u8]>::to_vec),
                            };
                            if self.try_insert(entry, limit) {
                                return Ok(true);
                            }
                        }
                    }
                    KeyShape::Int64Int32 {
                        i64_col, i32_src, ..
                    } => {
                        let c0 = decode_arrow_int_col(batch, *i64_col)?;
                        let k1_idx = match *i32_src {
                            Int32KeySource::Column(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt32(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt64(i) => i,
                        };
                        let c1 = decode_arrow_int_col(batch, k1_idx)?;
                        for r in 0..num_rows {
                            let entry = LockedKeyEntry {
                                k0: c0.get_i64(r),
                                k1: c1.get_i32_key(r, *i32_src),
                                str_val: None,
                            };
                            if self.try_insert(entry, limit) {
                                return Ok(true);
                            }
                        }
                    }
                    KeyShape::Int64Utf8View {
                        i64_col, str_col, ..
                    } => {
                        let c0 = decode_arrow_int_col(batch, *i64_col)?;
                        let cs = decode_arrow_str_col(batch, *str_col)?;
                        for r in 0..num_rows {
                            let entry = LockedKeyEntry {
                                k0: c0.get_i64(r),
                                k1: None,
                                str_val: cs.get_bytes(r).map(<[u8]>::to_vec),
                            };
                            if self.try_insert(entry, limit) {
                                return Ok(true);
                            }
                        }
                    }
                    KeyShape::Int64Int32Utf8View {
                        i64_col,
                        i32_src,
                        str_col,
                        ..
                    } => {
                        let c0 = decode_arrow_int_col(batch, *i64_col)?;
                        let k1_idx = match *i32_src {
                            Int32KeySource::Column(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt32(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt64(i) => i,
                        };
                        let c1 = decode_arrow_int_col(batch, k1_idx)?;
                        let cs = decode_arrow_str_col(batch, *str_col)?;
                        for r in 0..num_rows {
                            let entry = LockedKeyEntry {
                                k0: c0.get_i64(r),
                                k1: c1.get_i32_key(r, *i32_src),
                                str_val: cs.get_bytes(r).map(<[u8]>::to_vec),
                            };
                            if self.try_insert(entry, limit) {
                                return Ok(true);
                            }
                        }
                    }
                    KeyShape::Empty => {}
                }
            }
        }
        Ok(self.entries.len() >= limit)
    }

    /// Inserts `entry` if not already present, updating the `i64` Bloom mask.
    fn try_insert(&mut self, entry: LockedKeyEntry, limit: usize) -> bool {
        if self.entries.contains(&entry) {
            return false;
        }
        match entry.k0 {
            Some(v) => {
                self.i64_bloom |= 1_u64 << (mix64(v.cast_unsigned()) & 63);
            }
            None => {
                self.has_null_i64 = true;
            }
        }
        self.entries.push(entry);
        self.entries.len() >= limit
    }

    /// Fast 2-cycle L1 check whether `v` matches any locked `k0` value.
    #[inline]
    fn contains_non_null_i64(&self, v: i64) -> bool {
        let bit = 1_u64 << (mix64(v.cast_unsigned()) & 63);
        if (self.i64_bloom & bit) == 0 {
            return false;
        }
        self.entries.iter().any(|e| e.k0 == Some(v))
    }

    /// Finds the locked slot index for `(k0, k1, str_bytes)`, if present.
    #[inline]
    fn find_slot(
        &self,
        k0: Option<i64>,
        k1: Option<i32>,
        str_bytes: Option<&[u8]>,
    ) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.k0 == k0 && e.k1 == k1 && e.str_val.as_deref() == str_bytes)
    }
}

/// Tiny per-worker accumulator for the `Q17` locked-key semi-join fast path,
/// accounting its accumulators and matching-row scratch buffer against
/// DataFusion's `MemoryPool`.
struct LockedKeysWorker {
    counts: Vec<u64>,
    acc_slots: Vec<AccSlot>,
    num_aggs: usize,
    matching_rows: Vec<usize>,
    reservation: MemoryReservation,
}

impl LockedKeysWorker {
    /// Creates a zeroed accumulator for `k` locked keys and reserves its
    /// initial heap footprint against `context`'s memory pool.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the initial
    /// accumulator buffers exceed the query's memory pool.
    fn try_new(
        k: usize,
        agg_mode: &AggMode,
        context: &Arc<TaskContext>,
        label: &str,
    ) -> DataFusionResult<Self> {
        let num_aggs = match agg_mode {
            AggMode::Empty | AggMode::CountOnly => 0,
            AggMode::General(ops) => ops.len(),
        };
        let counts = if matches!(agg_mode, AggMode::CountOnly) {
            vec![0; k]
        } else {
            Vec::new()
        };
        let acc_slots = if num_aggs > 0 {
            vec![AccSlot::default(); k * num_aggs]
        } else {
            Vec::new()
        };
        let reservation = MemoryConsumer::new(format!("VortexAggregateExec[{label}]"))
            .register(context.memory_pool());
        let mut worker = Self {
            counts,
            acc_slots,
            num_aggs,
            matching_rows: Vec::new(),
            reservation,
        };
        worker.sync_memory(true)?;
        Ok(worker)
    }

    /// Returns total heap bytes reserved by this locked-key worker's buffers.
    fn allocated_bytes(&self) -> usize {
        self.counts.capacity() * size_of::<u64>()
            + self.acc_slots.capacity() * size_of::<AccSlot>()
            + self.matching_rows.capacity() * size_of::<usize>()
    }

    /// Updates this worker's [`MemoryReservation`] to match current heap
    /// allocations.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// rejects the reservation resize.
    fn sync_memory(&mut self, force: bool) -> DataFusionResult<()> {
        let bytes = self.allocated_bytes();
        let reserved = self.reservation.size();
        if force
            || (reserved == 0 && bytes > 0)
            || bytes.abs_diff(reserved) >= MEMORY_SYNC_GRANULARITY
        {
            self.reservation.try_resize(bytes)?;
        }
        Ok(())
    }

    /// Accumulates one matching row into slot `slot_idx`.
    #[inline]
    fn accumulate_match(
        &mut self,
        slot_idx: usize,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
        row_idx: usize,
    ) {
        match agg_mode {
            AggMode::Empty => {}
            AggMode::CountOnly => {
                self.counts[slot_idx] = self.counts[slot_idx].wrapping_add(1);
            }
            AggMode::General(ops) => {
                let base = slot_idx * self.num_aggs;
                for (i, op) in ops.iter().enumerate() {
                    let input = agg_cols[i].as_ref().and_then(|c| c.get_i64(row_idx));
                    self.acc_slots[base + i].accumulate_row(*op, input);
                }
            }
        }
    }

    /// Scans one batch, skipping string and aggregate decoding completely on
    /// chunks where zero rows match any locked `i64` key (`Q17`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if matching-row scratch
    /// growth exceeds the memory pool, or [`DataFusionError::Execution`] /
    /// [`DataFusionError::External`] if Vortex or Arrow decoding fails.
    fn ingest_batch(
        &mut self,
        batch: &VortexScanBatch,
        locked: &LockedKeys,
        key_shape: &KeyShape,
        agg_mode: &AggMode,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        match batch {
            VortexScanBatch::Vortex(chunk) => {
                let num_rows = chunk.len();
                if num_rows == 0 {
                    return Ok(());
                }
                let struct_array = chunk
                    .clone()
                    .execute::<StructArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let nfields = struct_array.struct_fields().nfields();
                let fields: Vec<VortexArrayRef> = (0..nfields)
                    .map(|i| struct_array.unmasked_field(i).clone())
                    .collect();

                // Fast i64 pre-filter: decode ONLY k0 first; if zero rows match,
                // skip decoding SearchPhrase / EventTime / aggregate columns!
                let i64_col_idx = match key_shape {
                    KeyShape::SingleInt64 { col_idx } => Some(*col_idx),
                    KeyShape::Int64Int32 { i64_col, .. }
                    | KeyShape::Int64Utf8View { i64_col, .. }
                    | KeyShape::Int64Int32Utf8View { i64_col, .. } => Some(*i64_col),
                    KeyShape::Empty
                    | KeyShape::SingleInt32 { .. }
                    | KeyShape::SingleUtf8View { .. } => None,
                };
                if let Some(k0_idx) = i64_col_idx {
                    self.matching_rows.clear();
                    let k0_arr = &fields[k0_idx];
                    let mut fast_scanned = false;
                    if matches!(
                        k0_arr.validity(),
                        Ok(Validity::NonNullable | Validity::AllValid)
                    ) && k0_arr.as_opt::<Constant>().is_none()
                    {
                        let mut scratch = [0_i64; FL_CHUNK_SIZE];
                        let mut row_offset = 0_usize;
                        let matched_ref = &mut self.matching_rows;
                        fast_scanned =
                            unpack_primitive_chunks::<i64, _>(k0_arr, &mut scratch, ctx, |vals| {
                                for (j, &v) in vals.iter().enumerate() {
                                    if locked.contains_non_null_i64(v) {
                                        matched_ref.push(row_offset + j);
                                    }
                                }
                                row_offset += vals.len();
                            })
                            .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    }
                    let k0_decoded = if fast_scanned {
                        if self.matching_rows.is_empty() {
                            return Ok(());
                        }
                        decode_vortex_int_col(k0_arr, ctx)?
                    } else {
                        let c0 = decode_vortex_int_col(k0_arr, ctx)?;
                        if let Some(slice) = c0.as_non_null_i64_slice() {
                            for (r, &v) in slice[..num_rows].iter().enumerate() {
                                if locked.contains_non_null_i64(v) {
                                    self.matching_rows.push(r);
                                }
                            }
                        } else {
                            for r in 0..num_rows {
                                match c0.get_i64(r) {
                                    Some(v) if locked.contains_non_null_i64(v) => {
                                        self.matching_rows.push(r);
                                    }
                                    None if locked.has_null_i64 => {
                                        self.matching_rows.push(r);
                                    }
                                    _ => {}
                                }
                            }
                        }
                        if self.matching_rows.is_empty() {
                            return Ok(());
                        }
                        c0
                    };

                    let agg_cols = decode_vortex_agg_cols(&fields, agg_mode, ctx)?;
                    match key_shape {
                        KeyShape::SingleInt64 { .. } => {
                            let rows = std::mem::take(&mut self.matching_rows);
                            for &r in &rows {
                                if let Some(slot) =
                                    locked.find_slot(k0_decoded.get_i64(r), None, None)
                                {
                                    self.accumulate_match(slot, agg_mode, &agg_cols, r);
                                }
                            }
                            self.matching_rows = rows;
                        }
                        KeyShape::Int64Int32 { i32_src, .. } => {
                            let k1_idx = match *i32_src {
                                Int32KeySource::Column(i)
                                | Int32KeySource::TimestampSecondsMinuteFromInt32(i)
                                | Int32KeySource::TimestampSecondsMinuteFromInt64(i) => i,
                            };
                            let c1 = decode_vortex_int_col(&fields[k1_idx], ctx)?;
                            let rows = std::mem::take(&mut self.matching_rows);
                            for &r in &rows {
                                if let Some(slot) = locked.find_slot(
                                    k0_decoded.get_i64(r),
                                    c1.get_i32_key(r, *i32_src),
                                    None,
                                ) {
                                    self.accumulate_match(slot, agg_mode, &agg_cols, r);
                                }
                            }
                            self.matching_rows = rows;
                        }
                        KeyShape::Int64Utf8View { str_col, .. } => {
                            let cs = decode_vortex_str_col(&fields[*str_col], ctx)?;
                            let rows = std::mem::take(&mut self.matching_rows);
                            for &r in &rows {
                                if let Some(slot) =
                                    locked.find_slot(k0_decoded.get_i64(r), None, cs.get_bytes(r))
                                {
                                    self.accumulate_match(slot, agg_mode, &agg_cols, r);
                                }
                            }
                            self.matching_rows = rows;
                        }
                        KeyShape::Int64Int32Utf8View {
                            i32_src, str_col, ..
                        } => {
                            let k1_idx = match *i32_src {
                                Int32KeySource::Column(i)
                                | Int32KeySource::TimestampSecondsMinuteFromInt32(i)
                                | Int32KeySource::TimestampSecondsMinuteFromInt64(i) => i,
                            };
                            let c1 = decode_vortex_int_col(&fields[k1_idx], ctx)?;
                            let cs = decode_vortex_str_col(&fields[*str_col], ctx)?;
                            let rows = std::mem::take(&mut self.matching_rows);
                            for &r in &rows {
                                if let Some(slot) = locked.find_slot(
                                    k0_decoded.get_i64(r),
                                    c1.get_i32_key(r, *i32_src),
                                    cs.get_bytes(r),
                                ) {
                                    self.accumulate_match(slot, agg_mode, &agg_cols, r);
                                }
                            }
                            self.matching_rows = rows;
                        }
                        _ => {}
                    }
                    self.sync_memory(false)?;
                    return Ok(());
                }

                let agg_cols = decode_vortex_agg_cols(&fields, agg_mode, ctx)?;
                match key_shape {
                    KeyShape::SingleInt32 { col_idx } => {
                        let c1 = decode_vortex_int_col(&fields[*col_idx], ctx)?;
                        for r in 0..num_rows {
                            if let Some(slot) = locked.find_slot(
                                None,
                                c1.get_i32_key(r, Int32KeySource::Column(*col_idx)),
                                None,
                            ) {
                                self.accumulate_match(slot, agg_mode, &agg_cols, r);
                            }
                        }
                    }
                    KeyShape::SingleUtf8View { col_idx } => {
                        let cs = decode_vortex_str_col(&fields[*col_idx], ctx)?;
                        for r in 0..num_rows {
                            if let Some(slot) = locked.find_slot(None, None, cs.get_bytes(r)) {
                                self.accumulate_match(slot, agg_mode, &agg_cols, r);
                            }
                        }
                    }
                    _ => {}
                }
            }
            VortexScanBatch::Arrow(batch) => {
                let num_rows = batch.num_rows();
                if num_rows == 0 {
                    return Ok(());
                }
                let agg_cols = decode_arrow_agg_cols(batch, agg_mode)?;
                match key_shape {
                    KeyShape::SingleInt32 { col_idx } => {
                        let c1 = decode_arrow_int_col(batch, *col_idx)?;
                        for r in 0..num_rows {
                            if let Some(slot) = locked.find_slot(
                                None,
                                c1.get_i32_key(r, Int32KeySource::Column(*col_idx)),
                                None,
                            ) {
                                self.accumulate_match(slot, agg_mode, &agg_cols, r);
                            }
                        }
                    }
                    KeyShape::SingleInt64 { col_idx } => {
                        let c0 = decode_arrow_int_col(batch, *col_idx)?;
                        for r in 0..num_rows {
                            if let Some(slot) = locked.find_slot(c0.get_i64(r), None, None) {
                                self.accumulate_match(slot, agg_mode, &agg_cols, r);
                            }
                        }
                    }
                    KeyShape::SingleUtf8View { col_idx } => {
                        let cs = decode_arrow_str_col(batch, *col_idx)?;
                        for r in 0..num_rows {
                            if let Some(slot) = locked.find_slot(None, None, cs.get_bytes(r)) {
                                self.accumulate_match(slot, agg_mode, &agg_cols, r);
                            }
                        }
                    }
                    KeyShape::Int64Int32 {
                        i64_col, i32_src, ..
                    } => {
                        let c0 = decode_arrow_int_col(batch, *i64_col)?;
                        let k1_idx = match *i32_src {
                            Int32KeySource::Column(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt32(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt64(i) => i,
                        };
                        let c1 = decode_arrow_int_col(batch, k1_idx)?;
                        for r in 0..num_rows {
                            if let Some(slot) =
                                locked.find_slot(c0.get_i64(r), c1.get_i32_key(r, *i32_src), None)
                            {
                                self.accumulate_match(slot, agg_mode, &agg_cols, r);
                            }
                        }
                    }
                    KeyShape::Int64Utf8View {
                        i64_col, str_col, ..
                    } => {
                        let c0 = decode_arrow_int_col(batch, *i64_col)?;
                        let cs = decode_arrow_str_col(batch, *str_col)?;
                        for r in 0..num_rows {
                            let v0 = c0.get_i64(r);
                            let maybe_hit = match v0 {
                                Some(v) => locked.contains_non_null_i64(v),
                                None => locked.has_null_i64,
                            };
                            if maybe_hit
                                && let Some(slot) = locked.find_slot(v0, None, cs.get_bytes(r))
                            {
                                self.accumulate_match(slot, agg_mode, &agg_cols, r);
                            }
                        }
                    }
                    KeyShape::Int64Int32Utf8View {
                        i64_col,
                        i32_src,
                        str_col,
                        ..
                    } => {
                        let c0 = decode_arrow_int_col(batch, *i64_col)?;
                        let k1_idx = match *i32_src {
                            Int32KeySource::Column(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt32(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt64(i) => i,
                        };
                        let c1 = decode_arrow_int_col(batch, k1_idx)?;
                        let cs = decode_arrow_str_col(batch, *str_col)?;
                        for r in 0..num_rows {
                            let v0 = c0.get_i64(r);
                            let maybe_hit = match v0 {
                                Some(v) => locked.contains_non_null_i64(v),
                                None => locked.has_null_i64,
                            };
                            if maybe_hit
                                && let Some(slot) = locked.find_slot(
                                    v0,
                                    c1.get_i32_key(r, *i32_src),
                                    cs.get_bytes(r),
                                )
                            {
                                self.accumulate_match(slot, agg_mode, &agg_cols, r);
                            }
                        }
                    }
                    KeyShape::Empty => {}
                }
            }
        }
        Ok(())
    }

    /// Merges another worker's locked-key partial counts/slots into `self`.
    fn merge(&mut self, agg_mode: &AggMode, other: &Self) {
        match agg_mode {
            AggMode::Empty => {}
            AggMode::CountOnly => {
                for (dst, &src) in self.counts.iter_mut().zip(&other.counts) {
                    *dst = dst.wrapping_add(src);
                }
            }
            AggMode::General(ops) => {
                let k = self.acc_slots.len() / self.num_aggs.max(1);
                for slot_idx in 0..k {
                    let base = slot_idx * self.num_aggs;
                    for (i, op) in ops.iter().enumerate() {
                        self.acc_slots[base + i].merge(*op, other.acc_slots[base + i]);
                    }
                }
            }
        }
    }

    /// Materializes the merged locked keys and their exact full-table
    /// aggregates as a single [`RecordBatch`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if a string key contains invalid
    /// UTF-8 or has an unsupported output type, or [`DataFusionError::ArrowError`]
    /// if constructing the output batch fails.
    fn into_record_batch(
        self,
        locked: &LockedKeys,
        key_shape: &KeyShape,
        agg_mode: &AggMode,
        schema: &SchemaRef,
    ) -> DataFusionResult<RecordBatch> {
        let n = locked.entries.len();
        let mut columns: Vec<arrow::array::ArrayRef> = Vec::with_capacity(schema.fields().len());
        let key_slots: &[KeySlot] = match key_shape {
            KeyShape::SingleInt32 { .. } => &[KeySlot::Int32],
            KeyShape::SingleInt64 { .. } => &[KeySlot::Int64],
            KeyShape::SingleUtf8View { .. } => &[KeySlot::Utf8],
            KeyShape::Int64Int32 { output_order, .. }
            | KeyShape::Int64Utf8View { output_order, .. } => output_order,
            KeyShape::Int64Int32Utf8View { output_order, .. } => output_order,
            KeyShape::Empty => &[],
        };
        for (col_idx, &slot) in key_slots.iter().enumerate() {
            match slot {
                KeySlot::Int64 => {
                    let mut b = Int64Builder::with_capacity(n);
                    for e in &locked.entries {
                        b.append_option(e.k0);
                    }
                    columns.push(Arc::new(b.finish()));
                }
                KeySlot::Int32 => {
                    let mut b = Int32Builder::with_capacity(n);
                    for e in &locked.entries {
                        b.append_option(e.k1);
                    }
                    columns.push(Arc::new(b.finish()));
                }
                KeySlot::Utf8 => match schema.field(col_idx).data_type() {
                    DataType::Utf8View => {
                        let mut b = StringViewBuilder::with_capacity(n);
                        for e in &locked.entries {
                            match &e.str_val {
                                Some(bytes) => {
                                    let s = std::str::from_utf8(bytes).map_err(|err| {
                                        DataFusionError::Execution(format!(
                                            "invalid UTF-8 in VortexAggregateExec locked key: {err}"
                                        ))
                                    })?;
                                    b.append_value(s);
                                }
                                None => b.append_null(),
                            }
                        }
                        columns.push(Arc::new(b.finish()));
                    }
                    DataType::Utf8 => {
                        let mut b = StringBuilder::with_capacity(n, n * 16);
                        for e in &locked.entries {
                            match &e.str_val {
                                Some(bytes) => {
                                    let s = std::str::from_utf8(bytes).map_err(|err| {
                                        DataFusionError::Execution(format!(
                                            "invalid UTF-8 in VortexAggregateExec locked key: {err}"
                                        ))
                                    })?;
                                    b.append_value(s);
                                }
                                None => b.append_null(),
                            }
                        }
                        columns.push(Arc::new(b.finish()));
                    }
                    other => {
                        return Err(DataFusionError::Execution(format!(
                            "unsupported string output type {other:?} in VortexAggregateExec"
                        )));
                    }
                },
            }
        }
        let indices: Vec<usize> = match agg_mode {
            AggMode::Empty => Vec::new(),
            AggMode::CountOnly => self
                .counts
                .iter()
                .map(|&c| usize::try_from(c).unwrap_or(usize::MAX))
                .collect(),
            AggMode::General(_) => (0..n).map(|i| i * self.num_aggs).collect(),
        };
        build_agg_columns(&indices, &self.acc_slots, agg_mode, &mut columns);
        RecordBatch::try_new(Arc::clone(schema), columns).map_err(DataFusionError::from)
    }
}

// ---------------------------------------------------------------------------
// VortexAggregateExec
// ---------------------------------------------------------------------------

/// Fused morsel-driven local aggregate operator executing directly over raw
/// [`VortexSource`] scan batches.
pub(crate) struct VortexAggregateExec {
    file_scan_config: FileScanConfig,
    vortex_source: Arc<VortexSource>,
    key_shape: KeyShape,
    agg_mode: AggMode,
    top_k: Option<TopKSpec>,
    unordered_limit: Option<usize>,
    output_partitions: usize,
    output_schema: SchemaRef,
    properties: Arc<PlanProperties>,
    metrics: ExecutionPlanMetricsSet,
    phase1: Arc<OnceCell<Result<Arc<Phase1Result>, Phase1Error>>>,
}

impl Debug for VortexAggregateExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("VortexAggregateExec")
            .field("key_shape", &self.key_shape)
            .field("agg_mode", &self.agg_mode)
            .field("top_k", &self.top_k)
            .field("unordered_limit", &self.unordered_limit)
            .field("output_partitions", &self.output_partitions)
            .finish_non_exhaustive()
    }
}

impl VortexAggregateExec {
    /// Creates a new [`VortexAggregateExec`] over `file_scan_config` and
    /// `vortex_source`.
    #[allow(clippy::too_many_arguments, reason = "internal operator constructor")]
    fn new(
        file_scan_config: FileScanConfig,
        vortex_source: Arc<VortexSource>,
        key_shape: KeyShape,
        agg_mode: AggMode,
        top_k: Option<TopKSpec>,
        unordered_limit: Option<usize>,
        output_partitions: usize,
        output_schema: SchemaRef,
    ) -> Self {
        let output_partitions = output_partitions.max(1);
        let properties = Arc::new(PlanProperties::new(
            EquivalenceProperties::new(Arc::clone(&output_schema)),
            Partitioning::UnknownPartitioning(output_partitions),
            EmissionType::Final,
            Boundedness::Bounded,
        ));
        Self {
            file_scan_config,
            vortex_source,
            key_shape,
            agg_mode,
            top_k,
            unordered_limit,
            output_partitions,
            output_schema,
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
            phase1: Arc::new(OnceCell::new()),
        }
    }

    /// Returns a clone of this operator with `top_k` attached and a fresh
    /// execution coordinator.
    fn with_top_k(&self, top_k: TopKSpec) -> Self {
        Self::new(
            self.file_scan_config.clone(),
            Arc::clone(&self.vortex_source),
            self.key_shape.clone(),
            self.agg_mode.clone(),
            Some(top_k),
            None,
            self.output_partitions,
            Arc::clone(&self.output_schema),
        )
    }

    /// Returns a clone of this operator with `unordered_limit` attached and a
    /// fresh execution coordinator.
    fn with_unordered_limit(&self, limit: usize) -> Self {
        Self::new(
            self.file_scan_config.clone(),
            Arc::clone(&self.vortex_source),
            self.key_shape.clone(),
            self.agg_mode.clone(),
            self.top_k,
            Some(limit),
            self.output_partitions,
            Arc::clone(&self.output_schema),
        )
    }

    /// Returns the underlying [`FileScanConfig`] so `OracleQueryScanStats` can
    /// collect exact `files_scanned`, `partitions_scanned`, and
    /// `physical_bytes_scanned` metrics.
    pub(crate) const fn file_scan_config(&self) -> &FileScanConfig {
        &self.file_scan_config
    }

    /// Runs Phase 1 using a decoupled morsel work-stealing pipeline and
    /// partitions worker outputs into `output_partitions` buckets.
    ///
    /// File-group scan producers push [`VortexScanBatch`] chunks into a bounded
    /// [`async_channel`] while `W = target_partitions.max(output_partitions).max(1)`
    /// Phase 1 workers pull and fold chunks concurrently. This keeps all CPU
    /// lanes busy even when compacted tables have fewer files than CPU cores
    /// (for example, 7 files on a 16-vCPU host).
    ///
    /// Every producer and worker is spawned through [`SpawnedTask::spawn`],
    /// carrying the current tracing span and Oracle CPU lanes via
    /// `QuerySpanJoinSetTracer` and aborting all remaining tasks immediately on
    /// drop (cancellation or early error), preventing leaked scans or
    /// [`MemoryReservation`]s.
    ///
    /// # Errors
    ///
    /// Returns [`Phase1Error::ResourcesExhausted`] if any worker exceeds the
    /// query's memory pool, or [`Phase1Error::Execution`] on object-store,
    /// Vortex decode, or task-join errors.
    #[allow(clippy::too_many_arguments, reason = "internal Phase 1 coordinator")]
    async fn run_phase1(
        file_scan_config: FileScanConfig,
        vortex_source: Arc<VortexSource>,
        key_shape: KeyShape,
        agg_mode: AggMode,
        unordered_limit: Option<usize>,
        output_partitions: usize,
        output_schema: SchemaRef,
        context: Arc<TaskContext>,
    ) -> Result<Arc<Phase1Result>, Phase1Error> {
        let object_store = context
            .runtime_env()
            .object_store(&file_scan_config.object_store_url)
            .map_err(Phase1Error::from_df)?;

        let non_empty_groups: Vec<(usize, Vec<datafusion::datasource::listing::PartitionedFile>)> =
            file_scan_config
                .file_groups
                .iter()
                .enumerate()
                .filter(|(_, fg)| !fg.is_empty())
                .map(|(idx, fg)| (idx, fg.files().to_vec()))
                .collect();

        let worker_count = context
            .session_config()
            .target_partitions()
            .max(output_partitions)
            .max(1);

        let mut worker_states = Vec::new();
        if !non_empty_groups.is_empty() {
            let channel_cap = worker_count.saturating_mul(4).max(16);
            let (tx, rx) =
                async_channel::bounded::<Result<VortexScanBatch, Phase1Error>>(channel_cap);

            // Spawn one scan producer per non-empty file group.
            let mut producer_tasks = Vec::with_capacity(non_empty_groups.len());
            for (group_idx, files) in non_empty_groups {
                let config = file_scan_config.clone();
                let source = Arc::clone(&vortex_source);
                let store = Arc::clone(&object_store);
                let tx_group = tx.clone();
                producer_tasks.push(SpawnedTask::spawn(async move {
                    for file in files {
                        let open_fut = match source.open_scan_batches(
                            Arc::clone(&store),
                            &config,
                            group_idx,
                            file,
                        ) {
                            Ok(fut) => fut,
                            Err(err) => {
                                let p1_err = Phase1Error::from_df(err);
                                let _ = tx_group.send(Err(p1_err.clone())).await;
                                return Err(p1_err);
                            }
                        };
                        let mut stream = match open_fut.await {
                            Ok(s) => s,
                            Err(err) => {
                                let p1_err = Phase1Error::from_df(err);
                                let _ = tx_group.send(Err(p1_err.clone())).await;
                                return Err(p1_err);
                            }
                        };
                        while let Some(item) = stream.next().await {
                            match item {
                                Ok(batch) => {
                                    if tx_group.send(Ok(batch)).await.is_err() {
                                        // Workers exited early (e.g. OOM or cancellation).
                                        return Ok(());
                                    }
                                }
                                Err(err) => {
                                    let p1_err = Phase1Error::from_df(err);
                                    let _ = tx_group.send(Err(p1_err.clone())).await;
                                    return Err(p1_err);
                                }
                            }
                        }
                    }
                    Ok::<(), Phase1Error>(())
                }));
            }
            // Drop original sender so `rx` closes once all producers finish.
            drop(tx);

            // Q17 exact unordered-LIMIT semi-join pilot: try locking `K` distinct
            // keys from the first few chunks before spawning full workers.
            let mut pilot_batches: Vec<VortexScanBatch> = Vec::new();
            if let Some(limit_k) = unordered_limit
                && limit_k > 0
                && limit_k <= UNORDERED_LIMIT_SEMIJOIN_MAX
                && !agg_mode.has_count_distinct()
                && !matches!(key_shape, KeyShape::Empty)
            {
                let locked_res = MemoryConsumer::new("VortexAggregateExec[locked-keys]")
                    .register(context.memory_pool());
                let mut locked = LockedKeys {
                    entries: Vec::with_capacity(limit_k),
                    i64_bloom: 0,
                    has_null_i64: false,
                };
                locked_res
                    .try_resize(locked.allocated_bytes())
                    .map_err(Phase1Error::from_df)?;
                let mut pilot_ctx = vortex_source.vortex_session().create_execution_ctx();
                while pilot_batches.len() < PILOT_MAX_BATCHES && locked.entries.len() < limit_k {
                    match rx.recv().await {
                        Ok(item) => {
                            let batch = item?;
                            let _ = locked
                                .collect_from_batch(&batch, &key_shape, limit_k, &mut pilot_ctx)
                                .map_err(Phase1Error::from_df)?;
                            locked_res
                                .try_resize(locked.allocated_bytes())
                                .map_err(Phase1Error::from_df)?;
                            pilot_batches.push(batch);
                        }
                        Err(_) => break,
                    }
                }
                if locked.entries.len() >= limit_k {
                    #[cfg(test)]
                    {
                        UNORDERED_LIMIT_SEMIJOIN_HITS.fetch_add(1, AtomicOrdering::Relaxed);
                    }
                    let locked_arc = Arc::new(locked);
                    let pilot_queue = Arc::new(Mutex::new(pilot_batches));
                    let mut locked_tasks = Vec::with_capacity(worker_count);
                    for worker_idx in 0..worker_count {
                        let rx_worker = rx.clone();
                        let pq = Arc::clone(&pilot_queue);
                        let source = Arc::clone(&vortex_source);
                        let locked_ref = Arc::clone(&locked_arc);
                        let shape = key_shape.clone();
                        let mode = agg_mode.clone();
                        let ctx_arc = Arc::clone(&context);
                        locked_tasks.push(SpawnedTask::spawn(async move {
                            let mut w = LockedKeysWorker::try_new(
                                locked_ref.entries.len(),
                                &mode,
                                &ctx_arc,
                                &format!("locked-w:{worker_idx}"),
                            )
                            .map_err(Phase1Error::from_df)?;
                            let mut vctx = source.vortex_session().create_execution_ctx();
                            loop {
                                let next_pilot = pq.lock().ok().and_then(|mut q| q.pop());
                                let Some(batch) = next_pilot else {
                                    break;
                                };
                                w.ingest_batch(&batch, &locked_ref, &shape, &mode, &mut vctx)
                                    .map_err(Phase1Error::from_df)?;
                            }
                            while let Ok(item) = rx_worker.recv().await {
                                let batch = item?;
                                w.ingest_batch(&batch, &locked_ref, &shape, &mode, &mut vctx)
                                    .map_err(Phase1Error::from_df)?;
                            }
                            Ok::<LockedKeysWorker, Phase1Error>(w)
                        }));
                    }
                    drop(rx);
                    let mut merged = LockedKeysWorker::try_new(
                        locked_arc.entries.len(),
                        &agg_mode,
                        &context,
                        "locked-merge",
                    )
                    .map_err(Phase1Error::from_df)?;
                    for task in locked_tasks {
                        let w = task.join().await.map_err(|e| {
                            Phase1Error::Execution(format!("Locked-key worker join error: {e}"))
                        })??;
                        merged.merge(&agg_mode, &w);
                    }
                    for task in producer_tasks {
                        task.join().await.map_err(|e| {
                            Phase1Error::Execution(format!("Phase 1 producer join error: {e}"))
                        })??;
                    }
                    let batch = merged
                        .into_record_batch(&locked_arc, &key_shape, &agg_mode, &output_schema)
                        .map_err(Phase1Error::from_df)?;
                    drop(locked_arc);
                    drop(locked_res);
                    let mut partitions = Vec::with_capacity(output_partitions);
                    partitions.push(Mutex::new(Some(PartitionInputs::ReadyBatch(Some(batch)))));
                    for _ in 1..output_partitions {
                        partitions.push(Mutex::new(Some(PartitionInputs::ReadyBatch(None))));
                    }
                    return Ok(Arc::new(Phase1Result { partitions }));
                }
                drop(locked);
                drop(locked_res);
            }

            // Spawn `W = target_partitions.max(output_partitions).max(1)` Phase 1 workers
            // pulling morsels from any pilot batches first, then the shared channel.
            let pilot_queue = Arc::new(Mutex::new(pilot_batches));
            let mut worker_tasks = Vec::with_capacity(worker_count);
            for worker_idx in 0..worker_count {
                let rx_worker = rx.clone();
                let pq = Arc::clone(&pilot_queue);
                let source = Arc::clone(&vortex_source);
                let shape = key_shape.clone();
                let mode = agg_mode.clone();
                let ctx_arc = Arc::clone(&context);
                worker_tasks.push(SpawnedTask::spawn(async move {
                    let mut worker = WorkerState::new(
                        &shape,
                        &mode,
                        output_partitions,
                        worker_count,
                        &ctx_arc,
                        worker_idx,
                    );
                    let mut vctx = source.vortex_session().create_execution_ctx();
                    loop {
                        let next_pilot = pq.lock().ok().and_then(|mut q| q.pop());
                        let Some(batch) = next_pilot else {
                            break;
                        };
                        worker
                            .ingest_batch(batch, &shape, &mode, &mut vctx)
                            .map_err(Phase1Error::from_df)?;
                    }
                    while let Ok(item) = rx_worker.recv().await {
                        let batch = item?;
                        worker
                            .ingest_batch(batch, &shape, &mode, &mut vctx)
                            .map_err(Phase1Error::from_df)?;
                    }
                    worker.finish(&mode).map_err(Phase1Error::from_df)?;
                    Ok::<WorkerState, Phase1Error>(worker)
                }));
            }
            drop(rx);

            worker_states.reserve(worker_tasks.len());
            for task in worker_tasks {
                let state = task.join().await.map_err(|e| {
                    Phase1Error::Execution(format!("Phase 1 worker join error: {e}"))
                })??;
                worker_states.push(state);
            }
            for task in producer_tasks {
                task.join().await.map_err(|e| {
                    Phase1Error::Execution(format!("Phase 1 producer join error: {e}"))
                })??;
            }
        }

        let partitions = match key_shape {
            KeyShape::Empty => {
                let mut accs = Vec::with_capacity(worker_states.len() + 1);
                let distinct_op = agg_mode.count_distinct_i64().map(|(op_idx, _)| op_idx);
                let mut per_dp: Vec<Vec<Vec<i64>>> = if distinct_op.is_some() {
                    (0..worker_count).map(|_| Vec::new()).collect()
                } else {
                    Vec::new()
                };
                let mut per_dp_res: Vec<Vec<MemoryReservation>> = if distinct_op.is_some() {
                    (0..worker_count).map(|_| Vec::new()).collect()
                } else {
                    Vec::new()
                };
                for w in worker_states {
                    if let WorkerState::Global {
                        acc,
                        distinct_parts,
                        reservation,
                        ..
                    } = w
                    {
                        accs.push(acc);
                        for (dp_idx, vals) in distinct_parts.into_iter().enumerate() {
                            if !vals.is_empty() && dp_idx < per_dp.len() {
                                let bytes = vals.capacity() * size_of::<i64>();
                                let hold = MemoryConsumer::new(format!(
                                    "VortexAggregateExec[distinct-hold:{dp_idx}]"
                                ))
                                .register(context.memory_pool());
                                if let Some(res) = reservation.as_ref() {
                                    res.shrink(bytes.min(res.size()));
                                }
                                hold.grow(bytes);
                                per_dp[dp_idx].push(vals);
                                per_dp_res[dp_idx].push(hold);
                            }
                        }
                        drop(reservation);
                    }
                }
                if let Some(op_idx) = distinct_op {
                    #[cfg(test)]
                    {
                        COUNT_DISTINCT_EXEC_HITS.fetch_add(1, AtomicOrdering::Relaxed);
                    }
                    let mut d_tasks = Vec::with_capacity(per_dp.len());
                    for (dp_idx, (chunks, holds)) in per_dp.into_iter().zip(per_dp_res).enumerate()
                    {
                        if chunks.is_empty() {
                            continue;
                        }
                        let ctx_arc = Arc::clone(&context);
                        d_tasks.push(SpawnedTask::spawn(async move {
                            count_distinct_i64_partition(chunks, holds, dp_idx, &ctx_arc)
                                .map_err(Phase1Error::from_df)
                        }));
                    }
                    let mut total_distinct = 0_u64;
                    for t in d_tasks {
                        let cnt = t.join().await.map_err(|e| {
                            Phase1Error::Execution(format!("COUNT(DISTINCT) join error: {e}"))
                        })??;
                        total_distinct = total_distinct.wrapping_add(cnt);
                    }
                    let mut distinct_acc = GlobalAcc::new(&agg_mode);
                    distinct_acc.slots[op_idx].val = total_distinct;
                    accs.push(distinct_acc);
                }
                vec![Mutex::new(Some(PartitionInputs::Global(accs)))]
            }
            KeyShape::SingleInt32 { .. }
            | KeyShape::SingleInt64 { .. }
            | KeyShape::Int64Int32 { .. } => {
                let mut per_part: Vec<Vec<FixedPhase1Shard>> = (0..output_partitions)
                    .map(|_| Vec::with_capacity(worker_states.len() + 1))
                    .collect();
                let mut per_part_res: Vec<Vec<MemoryReservation>> = (0..output_partitions)
                    .map(|_| Vec::with_capacity(worker_states.len() + 1))
                    .collect();
                let distinct_op = agg_mode.count_distinct_i64().map(|(op_idx, _)| op_idx);
                let mut per_dp: Vec<Vec<Vec<DistinctI32I64>>> = if distinct_op.is_some() {
                    (0..worker_count).map(|_| Vec::new()).collect()
                } else {
                    Vec::new()
                };
                let mut per_dp_res: Vec<Vec<MemoryReservation>> = if distinct_op.is_some() {
                    (0..worker_count).map(|_| Vec::new()).collect()
                } else {
                    Vec::new()
                };
                for w in worker_states {
                    if let WorkerState::Fixed {
                        shards,
                        distinct_i32_parts,
                        reservation,
                        ..
                    } = w
                    {
                        for (p, shard) in shards.into_iter().enumerate() {
                            let bytes = shard.allocated_bytes();
                            let part_res =
                                MemoryConsumer::new(format!("VortexAggregateExec[p1-hold:{p}]"))
                                    .register(context.memory_pool());
                            reservation.shrink(bytes.min(reservation.size()));
                            part_res.grow(bytes);
                            per_part[p].push(shard);
                            per_part_res[p].push(part_res);
                        }
                        for (dp_idx, pairs) in distinct_i32_parts.into_iter().enumerate() {
                            if !pairs.is_empty() && dp_idx < per_dp.len() {
                                let bytes = pairs.capacity() * size_of::<DistinctI32I64>();
                                let hold = MemoryConsumer::new(format!(
                                    "VortexAggregateExec[distinct-i32-hold:{dp_idx}]"
                                ))
                                .register(context.memory_pool());
                                reservation.shrink(bytes.min(reservation.size()));
                                hold.grow(bytes);
                                per_dp[dp_idx].push(pairs);
                                per_dp_res[dp_idx].push(hold);
                            }
                        }
                        drop(reservation);
                    }
                }
                if let Some(op_idx) = distinct_op {
                    #[cfg(test)]
                    {
                        COUNT_DISTINCT_EXEC_HITS.fetch_add(1, AtomicOrdering::Relaxed);
                    }
                    let mut d_tasks = Vec::with_capacity(per_dp.len());
                    for (dp_idx, (chunks, holds)) in per_dp.into_iter().zip(per_dp_res).enumerate()
                    {
                        if chunks.is_empty() {
                            continue;
                        }
                        let ctx_arc = Arc::clone(&context);
                        d_tasks.push(SpawnedTask::spawn(async move {
                            count_distinct_i32_i64_partition(chunks, holds, dp_idx, &ctx_arc)
                                .map_err(Phase1Error::from_df)
                        }));
                    }
                    let num_aggs = agg_mode.num_aggs();
                    let mut distinct_shards: Vec<FixedHashTable> = (0..output_partitions)
                        .map(|_| FixedHashTable::new(&agg_mode))
                        .collect();
                    for t in d_tasks {
                        let partial = t.join().await.map_err(|e| {
                            Phase1Error::Execution(format!("COUNT(DISTINCT) join error: {e}"))
                        })??;
                        for e in &partial.entries {
                            let p = hash_to_partition(e.hash, output_partitions);
                            let idx = distinct_shards[p].get_or_insert(e.hash, e.key, true);
                            let base = distinct_shards[p].entries[idx].count_or_acc_idx;
                            distinct_shards[p].acc_slots[base + op_idx].val = distinct_shards[p]
                                .acc_slots[base + op_idx]
                                .val
                                .wrapping_add(e.count_or_acc_idx as u64);
                        }
                    }
                    if num_aggs > 0 {
                        for (p, table) in distinct_shards.into_iter().enumerate() {
                            if !table.is_empty() {
                                let part_res = MemoryConsumer::new(format!(
                                    "VortexAggregateExec[p1-distinct-hold:{p}]"
                                ))
                                .register(context.memory_pool());
                                part_res
                                    .try_grow(table.allocated_bytes())
                                    .map_err(Phase1Error::from_df)?;
                                per_part[p].push(FixedPhase1Shard::Table {
                                    table,
                                    rows_seen: 0,
                                });
                                per_part_res[p].push(part_res);
                            }
                        }
                    }
                }
                per_part
                    .into_iter()
                    .zip(per_part_res)
                    .map(|(shards, reservations)| {
                        Mutex::new(Some(PartitionInputs::Fixed {
                            shards,
                            reservations,
                        }))
                    })
                    .collect()
            }
            KeyShape::SingleUtf8View { .. }
            | KeyShape::Int64Utf8View { .. }
            | KeyShape::Int64Int32Utf8View { .. } => {
                let mut per_part: Vec<Vec<FlushedStrPart>> = (0..output_partitions)
                    .map(|_| Vec::with_capacity(worker_states.len()))
                    .collect();
                let mut per_empty_part: Vec<Vec<FixedPhase1Shard>> = (0..output_partitions)
                    .map(|_| Vec::with_capacity(worker_states.len()))
                    .collect();
                let mut per_part_res: Vec<Vec<MemoryReservation>> = (0..output_partitions)
                    .map(|_| Vec::with_capacity(worker_states.len()))
                    .collect();
                for w in worker_states {
                    if let WorkerState::Str {
                        parts,
                        empty_str_shards,
                        reservation,
                        ..
                    } = w
                    {
                        let mut empty_iter = empty_str_shards.into_iter();
                        for (p, part) in parts.into_iter().enumerate() {
                            let empty_shard = empty_iter.next();
                            let bytes = part.allocated_bytes()
                                + empty_shard
                                    .as_ref()
                                    .map_or(0, FixedPhase1Shard::allocated_bytes);
                            let part_res =
                                MemoryConsumer::new(format!("VortexAggregateExec[p1-hold:{p}]"))
                                    .register(context.memory_pool());
                            reservation.shrink(bytes.min(reservation.size()));
                            part_res.grow(bytes);
                            per_part[p].push(part);
                            if let Some(es) = empty_shard {
                                per_empty_part[p].push(es);
                            }
                            per_part_res[p].push(part_res);
                        }
                        drop(reservation);
                    }
                }
                per_part
                    .into_iter()
                    .zip(per_empty_part)
                    .zip(per_part_res)
                    .map(|((shards, empty_shards), reservations)| {
                        Mutex::new(Some(PartitionInputs::Str {
                            shards,
                            empty_shards,
                            reservations,
                        }))
                    })
                    .collect()
            }
        };

        Ok(Arc::new(Phase1Result { partitions }))
    }
}

impl DisplayAs for VortexAggregateExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "VortexAggregateExec: key_shape={:?}, aggs={}, partitions={}",
            self.key_shape,
            self.agg_mode.num_aggs(),
            self.output_partitions
        )?;
        if let Some(tk) = self.top_k {
            write!(f, ", top_k={}", tk.limit)?;
        }
        if let Some(lim) = self.unordered_limit {
            write!(f, ", unordered_limit={lim}")?;
        }
        Ok(())
    }
}

impl ExecutionPlan for VortexAggregateExec {
    fn name(&self) -> &'static str {
        "VortexAggregateExec"
    }

    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> DataFusionResult<TreeNodeRecursion>,
    ) -> DataFusionResult<TreeNodeRecursion> {
        Ok(TreeNodeRecursion::Continue)
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        Vec::new()
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        if children.is_empty() {
            Ok(self)
        } else {
            Err(DataFusionError::Plan(
                "VortexAggregateExec is a fused leaf and takes no children".to_owned(),
            ))
        }
    }

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DataFusionResult<SendableRecordBatchStream> {
        if partition >= self.output_partitions {
            return Err(DataFusionError::Execution(format!(
                "VortexAggregateExec partition {partition} out of range ({})",
                self.output_partitions
            )));
        }

        let phase1_cell = Arc::clone(&self.phase1);
        let file_scan_config = self.file_scan_config.clone();
        let vortex_source = Arc::clone(&self.vortex_source);
        let key_shape = self.key_shape.clone();
        let agg_mode = self.agg_mode.clone();
        let top_k = self.top_k;
        let unordered_limit = self.unordered_limit;
        let output_partitions = self.output_partitions;
        let schema = Arc::clone(&self.output_schema);
        let baseline = BaselineMetrics::new(&self.metrics, partition);

        let stream = futures_util::stream::once(async move {
            let phase1 = phase1_cell
                .get_or_init(|| {
                    Self::run_phase1(
                        file_scan_config,
                        vortex_source,
                        key_shape.clone(),
                        agg_mode.clone(),
                        unordered_limit,
                        output_partitions,
                        Arc::clone(&schema),
                        Arc::clone(&context),
                    )
                })
                .await
                .clone()
                .map_err(Phase1Error::into_df)?;

            let input = phase1.partitions[partition]
                .lock()
                .map_err(|_| {
                    DataFusionError::Execution(
                        "VortexAggregateExec partition lock poisoned".to_owned(),
                    )
                })?
                .take()
                .ok_or_else(|| {
                    DataFusionError::Execution(format!(
                        "VortexAggregateExec partition {partition} executed more than once"
                    ))
                })?;

            let part_stream: SendableRecordBatchStream = match input {
                PartitionInputs::ReadyBatch(opt_batch) => {
                    if let Some(batch) = opt_batch {
                        baseline.record_output(batch.num_rows());
                        Box::pin(RecordBatchStreamAdapter::new(
                            Arc::clone(&schema),
                            futures_util::stream::once(async move { Ok(batch) }),
                        ))
                    } else {
                        Box::pin(RecordBatchStreamAdapter::new(
                            Arc::clone(&schema),
                            futures_util::stream::empty(),
                        ))
                    }
                }
                PartitionInputs::Global(accs) => {
                    let _timer = baseline.elapsed_compute().timer();
                    let mut total = GlobalAcc::new(&agg_mode);
                    for a in &accs {
                        total.merge(&agg_mode, a);
                    }
                    let batch = total.into_record_batch(&schema, &agg_mode)?;
                    baseline.record_output(batch.num_rows());
                    Box::pin(RecordBatchStreamAdapter::new(
                        Arc::clone(&schema),
                        futures_util::stream::once(async move { Ok(batch) }),
                    ))
                }
                PartitionInputs::Fixed {
                    shards,
                    reservations,
                } => stream_phase2_fixed(
                    shards,
                    reservations,
                    key_shape,
                    agg_mode,
                    top_k,
                    schema,
                    context,
                    partition,
                    baseline,
                ),
                PartitionInputs::Str {
                    shards,
                    empty_shards,
                    reservations,
                } => stream_phase2_str(
                    shards,
                    empty_shards,
                    reservations,
                    key_shape,
                    agg_mode,
                    top_k,
                    schema,
                    context,
                    partition,
                    baseline,
                ),
            };
            Ok::<_, DataFusionError>(part_stream)
        })
        .try_flatten();

        Ok(Box::pin(RecordBatchStreamAdapter::new(
            Arc::clone(&self.output_schema),
            stream,
        )))
    }
}

// ---------------------------------------------------------------------------
// Post-Planning Physical Rewriter (`fuse_vortex_aggregates`)
// ---------------------------------------------------------------------------

/// Rewrites eligible local `AggregateExec -> ... -> DataSourceExec(VortexSource)`
/// subtrees into fused [`VortexAggregateExec`] leaves, attaching local Top-K
/// hints from an outer single-column `SortExec(fetch = Some(K))` when present.
///
/// Runs as a local-only post-planning pass after `prepare_cached_physical_plan`
/// captures the standard template and after `restore_cached_physical_plan`, so
/// distributed Oracle plans and wire codecs are never affected.
///
/// Walks top-down to track whether any ancestor requires key/hash-partitioned
/// input (for example, a partitioned `HashJoinExec` or `WindowAggExec` relying
/// on `AggregateExec(FinalPartitioned)`'s hash routing) and refuses to fuse
/// multi-partition aggregates in that position.
/// Any subtree containing [`DistributedExec`], [`DistributedLeafExec`],
/// [`LiveScribeExec`], a `DynamicFilterPhysicalExpr`, a `DataSourceExec` with
/// `limit.is_some()`, or any unsupported key/aggregate shape is left unchanged.
pub(crate) fn fuse_vortex_aggregates(plan: Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan> {
    fuse_vortex_aggregates_with_policy(plan, FUSE_ALL_SHAPES_BY_DEFAULT)
}

/// Internal entry point allowing tests to exercise both the production shape
/// policy (`allow_single_and_global = false`) and all implemented shapes
/// (`allow_single_and_global = true`).
fn fuse_vortex_aggregates_with_policy(
    plan: Arc<dyn ExecutionPlan>,
    allow_single_and_global: bool,
) -> Arc<dyn ExecutionPlan> {
    if plan.downcast_ref::<DistributedExec>().is_some() {
        return plan;
    }
    rewrite_plan(plan, false, allow_single_and_global)
}

/// Top-down/post-order rewriter that propagates `parent_requires_hash` from
/// ancestors requiring key/hash-partitioned input down through hash-preserving
/// pass-through operators.
fn rewrite_plan(
    node: Arc<dyn ExecutionPlan>,
    parent_requires_hash: bool,
    allow_single_and_global: bool,
) -> Arc<dyn ExecutionPlan> {
    let reqs = node.input_distribution_requirements();
    let req_dists: Vec<&Distribution> = reqs.per_child_distributions().collect();
    let preserves_hash = parent_requires_hash
        && node.downcast_ref::<RepartitionExec>().is_none()
        && node.downcast_ref::<CoalescePartitionsExec>().is_none()
        && node.downcast_ref::<AggregateExec>().is_none()
        && !matches!(
            node.properties().partitioning,
            Partitioning::UnknownPartitioning(_)
        );

    let children = node.children();
    let mut changed = false;
    let mut new_children = Vec::with_capacity(children.len());
    for (idx, child) in children.into_iter().enumerate() {
        let child_requires_hash = preserves_hash
            || req_dists.get(idx).is_some_and(|dist| {
                !matches!(
                    dist,
                    Distribution::UnspecifiedDistribution | Distribution::SinglePartition
                )
            });
        let rewritten = rewrite_plan(
            Arc::clone(child),
            child_requires_hash,
            allow_single_and_global,
        );
        if !Arc::ptr_eq(&rewritten, child) {
            changed = true;
        }
        new_children.push(rewritten);
    }

    let node = if changed {
        Arc::clone(&node)
            .replace_children(
                new_children,
                ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
            )
            .unwrap_or(node)
    } else {
        node
    };

    if let Some(fused) = try_fuse_aggregate(&node, parent_requires_hash, allow_single_and_global) {
        return fused;
    }
    if let Some(with_top_k) = try_attach_top_k(&node) {
        return with_top_k;
    }
    if let Some(with_limit) = try_attach_unordered_limit(&node) {
        return with_limit;
    }
    node
}

/// Returns `true` if `plan` or any descendant contains a disqualifying node
/// (`DistributedExec`, `DistributedLeafExec`, `LiveScribeExec`, or a
/// `DataSourceExec` with `limit.is_some()` or a `DynamicFilterPhysicalExpr`).
fn subtree_disqualified(plan: &Arc<dyn ExecutionPlan>) -> bool {
    let mut disqualified = false;
    let _ = plan.apply(|node| {
        if node.downcast_ref::<DistributedExec>().is_some()
            || node.downcast_ref::<DistributedLeafExec>().is_some()
            || node.downcast_ref::<LiveScribeExec>().is_some()
        {
            disqualified = true;
            return Ok(TreeNodeRecursion::Stop);
        }
        if let Some(ds) = node.downcast_ref::<DataSourceExec>()
            && let Some(cfg) = ds.data_source().downcast_ref::<FileScanConfig>()
        {
            if cfg.limit.is_some() {
                disqualified = true;
                return Ok(TreeNodeRecursion::Stop);
            }
            if let Some(vortex) = cfg.file_source().downcast_ref::<VortexSource>()
                && let Some(pred) = vortex.predicate()
                && physical_expr_has_dynamic_filter(pred)
            {
                disqualified = true;
                return Ok(TreeNodeRecursion::Stop);
            }
        }
        Ok(TreeNodeRecursion::Continue)
    });
    disqualified
}

/// Attempts to attach a [`TopKSpec`] from a single-column
/// `SortExec(fetch = Some(K))` onto an immediate child [`VortexAggregateExec`]
/// (or through a `CoalescePartitionsExec`).
fn try_attach_top_k(node: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
    let sort = node.downcast_ref::<SortExec>()?;
    let limit = sort.fetch()?;
    if limit == 0 || sort.expr().len() != 1 {
        return None;
    }
    let sort_expr = &sort.expr()[0];
    let col = (sort_expr.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    let top_k = TopKSpec {
        sort_col_idx: col.index(),
        descending: sort_expr.options.descending,
        nulls_first: sort_expr.options.nulls_first,
        limit,
    };

    let child = sort.input();
    let replace_opts = ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute);
    if let Some(fused) = child.downcast_ref::<VortexAggregateExec>() {
        if fused.top_k.is_some() || matches!(fused.key_shape, KeyShape::Empty) {
            return None;
        }
        let updated: Arc<dyn ExecutionPlan> = Arc::new(fused.with_top_k(top_k));
        return Arc::clone(node)
            .replace_children(vec![updated], replace_opts)
            .ok();
    }

    if let Some(coalesce) = child.downcast_ref::<CoalescePartitionsExec>()
        && let Some(fused) = coalesce.input().downcast_ref::<VortexAggregateExec>()
    {
        if fused.top_k.is_some() || matches!(fused.key_shape, KeyShape::Empty) {
            return None;
        }
        let updated_fused: Arc<dyn ExecutionPlan> = Arc::new(fused.with_top_k(top_k));
        let updated_coalesce = Arc::clone(child)
            .replace_children(vec![updated_fused], replace_opts)
            .ok()?;
        return Arc::clone(node)
            .replace_children(vec![updated_coalesce], replace_opts)
            .ok();
    }

    if let Some(proj) = child.downcast_ref::<ProjectionExec>()
        && let Some(fused) = proj.input().downcast_ref::<VortexAggregateExec>()
    {
        if fused.top_k.is_some() || matches!(fused.key_shape, KeyShape::Empty) {
            return None;
        }
        let proj_expr = proj.expr().get(top_k.sort_col_idx)?;
        let mapped_col = (proj_expr.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        let mapped_top_k = TopKSpec {
            sort_col_idx: mapped_col.index(),
            ..top_k
        };
        let updated_fused: Arc<dyn ExecutionPlan> = Arc::new(fused.with_top_k(mapped_top_k));
        let updated_proj = Arc::clone(child)
            .replace_children(vec![updated_fused], replace_opts)
            .ok()?;
        return Arc::clone(node)
            .replace_children(vec![updated_proj], replace_opts)
            .ok();
    }

    None
}

/// Recursively attaches `unordered_limit` to a descendant [`VortexAggregateExec`]
/// beneath a `GlobalLimitExec(skip = 0, fetch = Some(k))`, passing through
/// `CoalescePartitionsExec`, `LocalLimitExec`, and `ProjectionExec` only.
fn attach_unordered_limit_rec(
    node: &Arc<dyn ExecutionPlan>,
    limit: usize,
) -> Option<Arc<dyn ExecutionPlan>> {
    let replace_opts = ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute);
    if let Some(fused) = node.downcast_ref::<VortexAggregateExec>() {
        if fused.top_k.is_some()
            || fused.unordered_limit.is_some()
            || fused.agg_mode.has_count_distinct()
            || matches!(fused.key_shape, KeyShape::Empty)
        {
            return None;
        }
        return Some(Arc::new(fused.with_unordered_limit(limit)));
    }
    let child = if let Some(coalesce) = node.downcast_ref::<CoalescePartitionsExec>() {
        coalesce.input()
    } else if let Some(local_limit) = node.downcast_ref::<LocalLimitExec>() {
        local_limit.input()
    } else {
        let proj = node.downcast_ref::<ProjectionExec>()?;
        proj.input()
    };
    let updated_child = attach_unordered_limit_rec(child, limit)?;
    Arc::clone(node)
        .replace_children(vec![updated_child], replace_opts)
        .ok()
}

/// Attempts to attach an exact unordered `LIMIT K` hint from a
/// `GlobalLimitExec(skip = 0, fetch = Some(K))` or
/// `CoalescePartitionsExec(fetch = Some(K))` onto a descendant
/// [`VortexAggregateExec`] (`Q17`).
fn try_attach_unordered_limit(node: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
    let (fetch, child) = if let Some(limit_exec) = node.downcast_ref::<GlobalLimitExec>() {
        if limit_exec.skip() != 0 {
            return None;
        }
        (limit_exec.fetch()?, limit_exec.input())
    } else {
        let coalesce = node.downcast_ref::<CoalescePartitionsExec>()?;
        (coalesce.fetch()?, coalesce.input())
    };
    if fetch == 0 || fetch > UNORDERED_LIMIT_SEMIJOIN_MAX {
        return None;
    }
    let updated_child = attach_unordered_limit_rec(child, fetch)?;
    let replace_opts = ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute);
    Arc::clone(node)
        .replace_children(vec![updated_child], replace_opts)
        .ok()
}

/// Unwraps a 2-phase (`Final`/`FinalPartitioned` -> optional `Repartition`/`Coalesce`
/// -> `Partial`) or single-phase (`Single`/`SinglePartitioned`) `AggregateExec`
/// stack, returning `(inner_agg, child_below_inner)`.
fn unwrap_agg_stack(
    outer_agg: &AggregateExec,
) -> Option<(&AggregateExec, &Arc<dyn ExecutionPlan>)> {
    match outer_agg.mode() {
        AggregateMode::Final | AggregateMode::FinalPartitioned => {
            let child = outer_agg.input();
            let partial_node = if let Some(repart) = child.downcast_ref::<RepartitionExec>() {
                repart.input()
            } else if let Some(coalesce) = child.downcast_ref::<CoalescePartitionsExec>() {
                coalesce.input()
            } else {
                child
            };
            let partial = partial_node.downcast_ref::<AggregateExec>()?;
            if *partial.mode() != AggregateMode::Partial || partial.fetch().is_some() {
                return None;
            }
            Some((partial, partial.input()))
        }
        AggregateMode::Single | AggregateMode::SinglePartitioned => {
            Some((outer_agg, outer_agg.input()))
        }
        AggregateMode::Partial | AggregateMode::PartialReduce => None,
    }
}

/// Attempts to fuse a 2-level `SingleDistinctToGroupBy` plan produced by
/// DataFusion for single `COUNT(DISTINCT i64)` queries (`Q04`, `Q08`, `Q13`):
///
/// Outer `AggregateExec(GROUP BY [keys...], aggs = [COUNT(distinct_col)])`
///   -> Inner `AggregateExec(GROUP BY [keys..., distinct_col], aggs = [])`
///     -> `DataSourceExec(VortexSource)`
///
/// Also handles the case where the inner `AggMode::Empty` aggregate was
/// already rewritten to [`VortexAggregateExec`] in test mode.
fn try_fuse_two_level_count_distinct(
    outer_agg: &AggregateExec,
    outer_inner: &AggregateExec,
    below_outer: &Arc<dyn ExecutionPlan>,
) -> Option<Arc<dyn ExecutionPlan>> {
    if outer_agg.fetch().is_some()
        || outer_agg.aggr_expr().len() != 1
        || outer_inner.aggr_expr().len() != 1
        || outer_agg.group_expr().groups().len() > 1
        || outer_inner.group_expr().groups().len() > 1
        || outer_agg.group_expr().expr().len() != outer_inner.group_expr().expr().len()
    {
        return None;
    }
    let aggr = &outer_inner.aggr_expr()[0];
    let outer_aggr = &outer_agg.aggr_expr()[0];
    if !aggr.fun().name().eq_ignore_ascii_case("count")
        || !outer_aggr.fun().name().eq_ignore_ascii_case("count")
        || aggr.is_distinct()
        || outer_aggr.is_distinct()
        || outer_inner.filter_expr()[0].is_some()
        || outer_agg.filter_expr()[0].is_some()
        || !aggr.order_bys().is_empty()
        || !outer_aggr.order_bys().is_empty()
        || aggr.ignore_nulls()
        || outer_aggr.ignore_nulls()
        || aggr.expressions().len() != 1
    {
        return None;
    }
    let output_schema = outer_agg.schema();
    let num_outer_keys = outer_agg.group_expr().expr().len();
    if *output_schema.field(num_outer_keys).data_type() != DataType::Int64 {
        return None;
    }
    if !std::ptr::eq(outer_agg, outer_inner) {
        for (i, (expr, _)) in outer_agg.group_expr().expr().iter().enumerate() {
            let col = (expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            if col.index() != i {
                return None;
            }
        }
    }
    // Outer COUNT arg must be a non-literal Column referencing the inner group key.
    let distinct_input_col = (aggr.expressions()[0].as_ref() as &dyn Any)
        .downcast_ref::<Column>()?
        .index();

    // Verify outer group_expr columns reference distinct indices in the inner output.
    let mut outer_key_src_indices = Vec::with_capacity(num_outer_keys);
    for (expr, _) in outer_inner.group_expr().expr() {
        let col = (expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
        if col.index() == distinct_input_col || outer_key_src_indices.contains(&col.index()) {
            return None;
        }
        outer_key_src_indices.push(col.index());
    }

    let inner_node = unwrap_round_robin(below_outer);
    // Case 1: inner was already fused into a VortexAggregateExec(AggMode::Empty) (e.g. test policy).
    if let Some(inner_fused) = inner_node.downcast_ref::<VortexAggregateExec>()
        && matches!(inner_fused.agg_mode, AggMode::Empty)
        && inner_fused.top_k.is_none()
        && inner_fused.unordered_limit.is_none()
    {
        let (key_shape, distinct_col_idx) =
            match (&inner_fused.key_shape, outer_key_src_indices.as_slice()) {
                (KeyShape::SingleInt64 { col_idx }, []) if distinct_input_col == 0 => {
                    (KeyShape::Empty, *col_idx)
                }
                (
                    KeyShape::Int64Int32 {
                        i64_col,
                        i32_src: Int32KeySource::Column(i32_col),
                        output_order,
                    },
                    [k_pos],
                ) => {
                    if output_order[*k_pos] == KeySlot::Int32
                        && output_order[distinct_input_col] == KeySlot::Int64
                    {
                        (KeyShape::SingleInt32 { col_idx: *i32_col }, *i64_col)
                    } else {
                        return None;
                    }
                }
                (
                    KeyShape::Int64Utf8View {
                        i64_col,
                        str_col,
                        output_order,
                    },
                    [k_pos],
                ) if output_order[*k_pos] == KeySlot::Utf8
                    && output_order[distinct_input_col] == KeySlot::Int64 =>
                {
                    (KeyShape::SingleUtf8View { col_idx: *str_col }, *i64_col)
                }
                _ => return None,
            };
        let output_partitions = if matches!(key_shape, KeyShape::Empty)
            || matches!(
                outer_agg.mode(),
                AggregateMode::Final | AggregateMode::Single
            ) {
            1
        } else {
            outer_agg.properties().partitioning.partition_count().max(1)
        };
        return Some(Arc::new(VortexAggregateExec::new(
            inner_fused.file_scan_config.clone(),
            Arc::clone(&inner_fused.vortex_source),
            key_shape,
            AggMode::General(vec![AggOp::CountDistinctI64 {
                col_idx: distinct_col_idx,
            }]),
            None,
            None,
            output_partitions,
            output_schema,
        )));
    }

    // Case 2: inner is an unfused 2-phase or single-phase AggregateExec(aggs = []).
    let inner_outer = inner_node.downcast_ref::<AggregateExec>()?;
    if !inner_outer.aggr_expr().is_empty() || inner_outer.fetch().is_some() {
        return None;
    }
    let (inner_leaf, scan_root) = unwrap_agg_stack(inner_outer)?;
    if !inner_leaf.aggr_expr().is_empty()
        || inner_outer.group_expr().groups().len() > 1
        || inner_leaf.group_expr().groups().len() > 1
        || inner_leaf.group_expr().expr().len() != num_outer_keys + 1
    {
        return None;
    }
    if !std::ptr::eq(inner_outer, inner_leaf) {
        for (i, (expr, _)) in inner_outer.group_expr().expr().iter().enumerate() {
            let col = (expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            if col.index() != i {
                return None;
            }
        }
    }

    let scan_root = unwrap_round_robin(scan_root);
    let (projection, ds_node): (Option<&ProjectionExec>, &Arc<dyn ExecutionPlan>) =
        if let Some(proj) = scan_root.downcast_ref::<ProjectionExec>() {
            (Some(proj), unwrap_round_robin(proj.input()))
        } else {
            (None, scan_root)
        };
    let ds = ds_node.downcast_ref::<DataSourceExec>()?;
    let config = ds.data_source().downcast_ref::<FileScanConfig>()?;
    if config.limit.is_some() {
        return None;
    }
    let vortex_source = config.file_source().downcast_ref::<VortexSource>()?;
    if let Some(pred) = vortex_source.predicate()
        && physical_expr_has_dynamic_filter(pred)
    {
        return None;
    }

    let scan_schema = ds.schema();
    let inner_group_exprs = inner_leaf.group_expr().expr();
    // Resolve the distinct column to a direct Int64 scan column.
    let distinct_resolved =
        resolve_through_projection(&inner_group_exprs[distinct_input_col].0, projection);
    let distinct_col = (distinct_resolved.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    if *scan_schema.field(distinct_col.index()).data_type() != DataType::Int64 {
        return None;
    }

    let key_shape = match outer_key_src_indices.as_slice() {
        [] => KeyShape::Empty,
        [k_pos] => {
            let key_resolved = resolve_through_projection(&inner_group_exprs[*k_pos].0, projection);
            let key_col = (key_resolved.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            let scan_dt = scan_schema.field(key_col.index()).data_type();
            let out_dt = output_schema.field(0).data_type();
            match (scan_dt, out_dt) {
                (DataType::Int32, DataType::Int32) => KeyShape::SingleInt32 {
                    col_idx: key_col.index(),
                },
                (
                    DataType::Utf8View | DataType::Utf8 | DataType::LargeUtf8,
                    DataType::Utf8View | DataType::Utf8,
                ) => KeyShape::SingleUtf8View {
                    col_idx: key_col.index(),
                },
                _ => return None,
            }
        }
        _ => return None,
    };

    let output_partitions = if matches!(key_shape, KeyShape::Empty)
        || matches!(
            outer_agg.mode(),
            AggregateMode::Final | AggregateMode::Single
        ) {
        1
    } else {
        outer_agg.properties().partitioning.partition_count().max(1)
    };

    Some(Arc::new(VortexAggregateExec::new(
        config.clone(),
        Arc::new(vortex_source.clone()),
        key_shape,
        AggMode::General(vec![AggOp::CountDistinctI64 {
            col_idx: distinct_col.index(),
        }]),
        None,
        None,
        output_partitions,
        output_schema,
    )))
}

/// Attempts to match and fuse an `AggregateExec` subtree ending in a
/// `DataSourceExec(VortexSource)`.
///
/// Refuses to fuse multi-partition (`FinalPartitioned` / `SinglePartitioned`)
/// aggregates when `parent_requires_hash` is `true`, because
/// [`VortexAggregateExec`] emits `UnknownPartitioning(P)` with a local hash
/// function rather than DataFusion's `RepartitionExec` hash routing.
fn try_fuse_aggregate(
    node: &Arc<dyn ExecutionPlan>,
    parent_requires_hash: bool,
    allow_single_and_global: bool,
) -> Option<Arc<dyn ExecutionPlan>> {
    let outer_agg = node.downcast_ref::<AggregateExec>()?;
    if parent_requires_hash
        && matches!(
            outer_agg.mode(),
            AggregateMode::FinalPartitioned | AggregateMode::SinglePartitioned
        )
    {
        return None;
    }
    if subtree_disqualified(node) {
        return None;
    }

    // Match 2-phase or single-phase aggregate stack.
    let (inner_agg, scan_root) = unwrap_agg_stack(outer_agg)?;

    // First check for 2-level `SingleDistinctToGroupBy` (`Q04`, `Q08`, `Q13`).
    if let Some(fused_distinct) = try_fuse_two_level_count_distinct(outer_agg, inner_agg, scan_root)
    {
        return Some(fused_distinct);
    }

    let unordered_limit = outer_agg.fetch();
    if let Some(lim) = unordered_limit
        && (lim == 0 || lim > UNORDERED_LIMIT_SEMIJOIN_MAX)
    {
        return None;
    }

    let scan_root = unwrap_round_robin(scan_root);
    let (projection, ds_node): (Option<&ProjectionExec>, &Arc<dyn ExecutionPlan>) =
        if let Some(proj) = scan_root.downcast_ref::<ProjectionExec>() {
            (Some(proj), unwrap_round_robin(proj.input()))
        } else {
            (None, scan_root)
        };

    let ds = ds_node.downcast_ref::<DataSourceExec>()?;
    let config = ds.data_source().downcast_ref::<FileScanConfig>()?;
    if config.limit.is_some() {
        return None;
    }
    let vortex_source = config.file_source().downcast_ref::<VortexSource>()?;
    if let Some(pred) = vortex_source.predicate()
        && physical_expr_has_dynamic_filter(pred)
    {
        return None;
    }

    // Validate single grouping set on both inner and outer aggregates.
    if outer_agg.group_expr().groups().len() > 1 || inner_agg.group_expr().groups().len() > 1 {
        return None;
    }
    if outer_agg.group_expr().expr().len() != inner_agg.group_expr().expr().len() {
        return None;
    }
    // Verify outer group_expr is a 1-to-1 identity over inner group keys.
    if !std::ptr::eq(outer_agg, inner_agg) {
        for (i, (expr, _)) in outer_agg.group_expr().expr().iter().enumerate() {
            let col = (expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            if col.index() != i {
                return None;
            }
        }
    }

    // Validate aggregate expressions on both inner and outer.
    if outer_agg.aggr_expr().len() != inner_agg.aggr_expr().len() {
        return None;
    }
    let mut distinct_count = 0_usize;
    for (i, aggr) in outer_agg.aggr_expr().iter().enumerate() {
        if outer_agg.filter_expr()[i].is_some()
            || !aggr.order_bys().is_empty()
            || aggr.ignore_nulls()
        {
            return None;
        }
        if aggr.is_distinct() {
            if !aggr.fun().name().eq_ignore_ascii_case("count") {
                return None;
            }
            distinct_count += 1;
        }
    }
    if distinct_count > 1 {
        return None;
    }
    for (i, aggr) in inner_agg.aggr_expr().iter().enumerate() {
        if inner_agg.filter_expr()[i].is_some()
            || !aggr.order_bys().is_empty()
            || aggr.ignore_nulls()
            || aggr.is_distinct() != outer_agg.aggr_expr()[i].is_distinct()
        {
            return None;
        }
    }

    let scan_schema = ds.schema();
    let output_schema = outer_agg.schema();

    let key_shape = match_key_shape(inner_agg, projection, &scan_schema, &output_schema)?;
    let aggs = match_agg_ops(
        inner_agg,
        outer_agg,
        projection,
        &scan_schema,
        &output_schema,
        key_shape.num_keys(),
    )?;
    let agg_mode = AggMode::from_ops(aggs);
    if agg_mode.has_count_distinct() {
        if unordered_limit.is_some() {
            return None;
        }
        if !matches!(
            key_shape,
            KeyShape::Empty | KeyShape::SingleInt32 { .. } | KeyShape::SingleUtf8View { .. }
        ) {
            return None;
        }
    }
    if !allow_single_and_global {
        if matches!(agg_mode, AggMode::Empty) {
            return None;
        }
        let allowed_in_prod = match &key_shape {
            KeyShape::Int64Int32 { .. }
            | KeyShape::Int64Utf8View { .. }
            | KeyShape::Int64Int32Utf8View { .. } => true,
            KeyShape::SingleInt32 { .. } => {
                agg_mode.has_count_distinct() || vortex_source.predicate().is_some()
            }
            KeyShape::Empty => agg_mode.has_count_distinct(),
            KeyShape::SingleUtf8View { .. } => {
                matches!(agg_mode, AggMode::CountOnly) || agg_mode.has_count_distinct()
            }
            KeyShape::SingleInt64 { .. } => false,
        };
        if !allowed_in_prod {
            return None;
        }
    }

    let output_partitions = if matches!(key_shape, KeyShape::Empty)
        || matches!(
            outer_agg.mode(),
            AggregateMode::Final | AggregateMode::Single
        ) {
        1
    } else {
        outer_agg.properties().partitioning.partition_count().max(1)
    };

    // Clone the concrete `VortexSource` out of `FileScanConfig`.
    let vortex_source_arc = Arc::new(vortex_source.clone());

    Some(Arc::new(VortexAggregateExec::new(
        config.clone(),
        vortex_source_arc,
        key_shape,
        agg_mode,
        None,
        unordered_limit,
        output_partitions,
        output_schema,
    )))
}

/// Unwraps an optional `RepartitionExec(RoundRobinBatch)` inserted by
/// DataFusion when `file_groups.len() < target_partitions`.
fn unwrap_round_robin(plan: &Arc<dyn ExecutionPlan>) -> &Arc<dyn ExecutionPlan> {
    if let Some(repart) = plan.downcast_ref::<RepartitionExec>()
        && matches!(repart.partitioning(), Partitioning::RoundRobinBatch(_))
    {
        repart.input()
    } else {
        plan
    }
}

/// Resolves a `PhysicalExpr` from `inner_agg` through an optional
/// [`ProjectionExec`] to an expression over `scan_schema`.
fn resolve_through_projection(
    expr: &Arc<dyn PhysicalExpr>,
    projection: Option<&ProjectionExec>,
) -> Arc<dyn PhysicalExpr> {
    if let Some(proj) = projection
        && let Some(col) = (expr.as_ref() as &dyn Any).downcast_ref::<Column>()
        && let Some(proj_expr) = proj.expr().get(col.index())
    {
        return Arc::clone(&proj_expr.expr);
    }
    Arc::clone(expr)
}

/// Extracts an integer input column for `SUM` (`Int16 | Int32 | Int64`),
/// accepting only a direct [`Column`] or a strictly lossless widening
/// `CastExpr` to `Int64`.
fn extract_sum_input_col(
    expr: &Arc<dyn PhysicalExpr>,
    scan_schema: &SchemaRef,
) -> Option<(usize, IntInputType)> {
    let col_expr = if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>() {
        if *cast.cast_type() != DataType::Int64 {
            return None;
        }
        cast.expr()
    } else {
        expr
    };
    let col = (col_expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    let input_type = match scan_schema.field(col.index()).data_type() {
        DataType::Int16 => IntInputType::Int16,
        DataType::Int32 => IntInputType::Int32,
        DataType::Int64 => IntInputType::Int64,
        _ => return None,
    };
    Some((col.index(), input_type))
}

/// Extracts an integer input column for `AVG` (`Int16 | Int32 | Int64`),
/// accepting only a direct [`Column`] or a `CastExpr` to `Int64` or `Float64`
/// (matching DataFusion's own `Float64` `AVG` accumulator coercion and
/// rejecting lossy casts such as `Float32` or narrowing integer casts).
fn extract_avg_input_col(
    expr: &Arc<dyn PhysicalExpr>,
    scan_schema: &SchemaRef,
) -> Option<(usize, IntInputType)> {
    let col_expr = if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>() {
        if !matches!(cast.cast_type(), DataType::Int64 | DataType::Float64) {
            return None;
        }
        cast.expr()
    } else {
        expr
    };
    let col = (col_expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    let input_type = match scan_schema.field(col.index()).data_type() {
        DataType::Int16 => IntInputType::Int16,
        DataType::Int32 => IntInputType::Int32,
        DataType::Int64 => IntInputType::Int64,
        _ => return None,
    };
    Some((col.index(), input_type))
}

/// Extracts an `Int32` or `Int64` scan column feeding `to_timestamp_seconds`,
/// accepting only a direct [`Column`] or a lossless `Int32 -> Int64` widening
/// `CastExpr`.
fn extract_timestamp_input_col(
    expr: &Arc<dyn PhysicalExpr>,
    scan_schema: &SchemaRef,
) -> Option<Int32KeySource> {
    if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>() {
        if *cast.cast_type() != DataType::Int64 {
            return None;
        }
        let col = (cast.expr().as_ref() as &dyn Any).downcast_ref::<Column>()?;
        return match scan_schema.field(col.index()).data_type() {
            DataType::Int32 => Some(Int32KeySource::TimestampSecondsMinuteFromInt32(col.index())),
            DataType::Int64 => Some(Int32KeySource::TimestampSecondsMinuteFromInt64(col.index())),
            _ => None,
        };
    }
    let col = (expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    match scan_schema.field(col.index()).data_type() {
        DataType::Int32 => Some(Int32KeySource::TimestampSecondsMinuteFromInt32(col.index())),
        DataType::Int64 => Some(Int32KeySource::TimestampSecondsMinuteFromInt64(col.index())),
        _ => None,
    }
}

/// Recognizes `date_part('minute', to_timestamp_seconds(col))` over an `Int32`
/// or `Int64` scan column without accepting lossy intermediate casts.
fn match_timestamp_minute_expr(
    expr: &Arc<dyn PhysicalExpr>,
    scan_schema: &SchemaRef,
) -> Option<Int32KeySource> {
    let inner = if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>() {
        if *cast.cast_type() != DataType::Int32 {
            return None;
        }
        cast.expr()
    } else {
        expr
    };
    let func = (inner.as_ref() as &dyn Any).downcast_ref::<ScalarFunctionExpr>()?;
    if !func.name().eq_ignore_ascii_case("date_part") || func.args().len() != 2 {
        return None;
    }
    let part_lit = (func.args()[0].as_ref() as &dyn Any).downcast_ref::<Literal>()?;
    let is_minute = match part_lit.value() {
        ScalarValue::Utf8(Some(s))
        | ScalarValue::Utf8View(Some(s))
        | ScalarValue::LargeUtf8(Some(s)) => s.eq_ignore_ascii_case("minute"),
        _ => false,
    };
    if !is_minute {
        return None;
    }
    let ts_func = (func.args()[1].as_ref() as &dyn Any).downcast_ref::<ScalarFunctionExpr>()?;
    if !ts_func.name().eq_ignore_ascii_case("to_timestamp_seconds") || ts_func.args().len() != 1 {
        return None;
    }
    extract_timestamp_input_col(&ts_func.args()[0], scan_schema)
}

/// Matches the grouping key expressions against the supported [`KeyShape`]s.
fn match_key_shape(
    inner_agg: &AggregateExec,
    projection: Option<&ProjectionExec>,
    scan_schema: &SchemaRef,
    output_schema: &SchemaRef,
) -> Option<KeyShape> {
    let group_exprs = inner_agg.group_expr().expr();
    if group_exprs.is_empty() {
        return Some(KeyShape::Empty);
    }

    let mut i64_col: Option<usize> = None;
    let mut i32_src: Option<Int32KeySource> = None;
    let mut str_col: Option<usize> = None;
    let mut order = Vec::with_capacity(group_exprs.len());

    for (out_idx, (expr, _)) in group_exprs.iter().enumerate() {
        let resolved = resolve_through_projection(expr, projection);
        let out_dt = output_schema.field(out_idx).data_type();
        if let Some(col) = (resolved.as_ref() as &dyn Any).downcast_ref::<Column>() {
            let scan_dt = scan_schema.field(col.index()).data_type();
            match (scan_dt, out_dt) {
                (DataType::Int64, DataType::Int64) if i64_col.is_none() => {
                    i64_col = Some(col.index());
                    order.push(KeySlot::Int64);
                }
                (DataType::Int32, DataType::Int32) if i32_src.is_none() => {
                    i32_src = Some(Int32KeySource::Column(col.index()));
                    order.push(KeySlot::Int32);
                }
                (
                    DataType::Utf8View | DataType::Utf8 | DataType::LargeUtf8,
                    DataType::Utf8View | DataType::Utf8,
                ) if str_col.is_none() => {
                    str_col = Some(col.index());
                    order.push(KeySlot::Utf8);
                }
                _ => return None,
            }
        } else if *out_dt == DataType::Int32
            && i32_src.is_none()
            && let Some(src) = match_timestamp_minute_expr(&resolved, scan_schema)
        {
            i32_src = Some(src);
            order.push(KeySlot::Int32);
        } else {
            return None;
        }
    }

    match (order.as_slice(), i64_col, i32_src, str_col) {
        ([KeySlot::Int32], None, Some(Int32KeySource::Column(col_idx)), None) => {
            Some(KeyShape::SingleInt32 { col_idx })
        }
        ([KeySlot::Int64], Some(col_idx), None, None) => Some(KeyShape::SingleInt64 { col_idx }),
        ([KeySlot::Utf8], None, None, Some(col_idx)) => Some(KeyShape::SingleUtf8View { col_idx }),
        ([a, b], Some(i64_col), Some(i32_src), None) => Some(KeyShape::Int64Int32 {
            i64_col,
            i32_src,
            output_order: [*a, *b],
        }),
        ([a, b], Some(i64_col), None, Some(str_col)) => Some(KeyShape::Int64Utf8View {
            i64_col,
            str_col,
            output_order: [*a, *b],
        }),
        ([a, b, c], Some(i64_col), Some(i32_src), Some(str_col)) => {
            Some(KeyShape::Int64Int32Utf8View {
                i64_col,
                i32_src,
                str_col,
                output_order: [*a, *b, *c],
            })
        }
        _ => None,
    }
}

/// Matches all aggregate expressions against the supported [`AggOp`]s.
fn match_agg_ops(
    inner_agg: &AggregateExec,
    outer_agg: &AggregateExec,
    projection: Option<&ProjectionExec>,
    scan_schema: &SchemaRef,
    output_schema: &SchemaRef,
    num_keys: usize,
) -> Option<Vec<AggOp>> {
    let mut ops = Vec::with_capacity(inner_agg.aggr_expr().len());
    for (i, aggr) in inner_agg.aggr_expr().iter().enumerate() {
        let outer_aggr = &outer_agg.aggr_expr()[i];
        let name = aggr.fun().name();
        if !name.eq_ignore_ascii_case(outer_aggr.fun().name()) {
            return None;
        }
        let out_dt = output_schema.field(num_keys + i).data_type();
        let args = aggr.expressions();
        if args.len() != 1 {
            return None;
        }
        if name.eq_ignore_ascii_case("count") {
            if *out_dt != DataType::Int64 {
                return None;
            }
            if aggr.is_distinct() {
                let resolved = resolve_through_projection(&args[0], projection);
                let col = (resolved.as_ref() as &dyn Any).downcast_ref::<Column>()?;
                if *scan_schema.field(col.index()).data_type() != DataType::Int64 {
                    return None;
                }
                ops.push(AggOp::CountDistinctI64 {
                    col_idx: col.index(),
                });
            } else {
                let lit = (args[0].as_ref() as &dyn Any).downcast_ref::<Literal>()?;
                if lit.value().is_null() {
                    return None;
                }
                ops.push(AggOp::CountStar);
            }
        } else if name.eq_ignore_ascii_case("sum") {
            if *out_dt != DataType::Int64 {
                return None;
            }
            let resolved = resolve_through_projection(&args[0], projection);
            let (col_idx, input_type) = extract_sum_input_col(&resolved, scan_schema)?;
            ops.push(AggOp::Sum {
                col_idx,
                input_type,
            });
        } else if name.eq_ignore_ascii_case("avg") {
            if *out_dt != DataType::Float64 {
                return None;
            }
            let resolved = resolve_through_projection(&args[0], projection);
            let (col_idx, input_type) = extract_avg_input_col(&resolved, scan_schema)?;
            ops.push(AggOp::Avg {
                col_idx,
                input_type,
            });
        } else {
            return None;
        }
    }
    Some(ops)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{
        ArrayRef, Float64Array, Int16Array, Int32Array, Int64Array, StringViewArray,
    };
    use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
    use arrow::record_batch::RecordBatch;
    use arrow::util::pretty::pretty_format_batches;
    use async_trait::async_trait;
    use datafusion::catalog::Session;
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::datasource::source::DataSourceExec;
    use datafusion::datasource::{TableProvider, TableType};
    use datafusion::error::{DataFusionError, Result as DataFusionResult};
    use datafusion::execution::context::SessionContext;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use datafusion::execution::object_store::ObjectStoreUrl;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::logical_expr::Expr;
    use datafusion::physical_plan::{ExecutionPlan, collect, displayable};
    use datafusion::prelude::SessionConfig;
    use datafusion_datasource::TableSchema;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use object_store::{ObjectStore, ObjectStoreExt as _};
    use url::Url;
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{
        ConstantArray, DictArray, PrimitiveArray, StructArray, VarBinViewArray,
    };
    use vortex::array::validity::Validity;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::dtype::{DType, Nullability};
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::scalar::Scalar;
    use vortex::session::VortexSession;
    use vortex_datafusion::{VortexScanBatch, VortexSource};

    use super::*;
    use crate::oracle::exec::OracleQueryScanStats;

    /// Minimal multi-file `TableProvider` backed by `VortexSource` over an
    /// `InMemory` store so tests exercise real multi-partition Vortex scans.
    #[derive(Debug)]
    struct TestVortexTable {
        schema: SchemaRef,
        object_store_url: ObjectStoreUrl,
        file_groups: Vec<FileGroup>,
        session: VortexSession,
    }

    #[async_trait]
    impl TableProvider for TestVortexTable {
        fn schema(&self) -> SchemaRef {
            Arc::clone(&self.schema)
        }

        fn table_type(&self) -> TableType {
            TableType::Base
        }

        async fn scan(
            &self,
            _state: &dyn Session,
            projection: Option<&[usize]>,
            _filters: &[Expr],
            limit: Option<usize>,
        ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
            let source = VortexSource::new(
                TableSchema::from(Arc::clone(&self.schema)),
                self.session.clone(),
            );
            let mut builder =
                FileScanConfigBuilder::new(self.object_store_url.clone(), Arc::new(source))
                    .with_file_groups(self.file_groups.clone())
                    .with_projection_indices(projection.map(<[usize]>::to_vec))?;
            if let Some(l) = limit {
                builder = builder.with_limit(Some(l));
            }
            Ok(DataSourceExec::from_data_source(builder.build()))
        }
    }

    /// Writes one Arrow `RecordBatch` as a native Vortex file into `store`.
    async fn write_vortex_file(
        session: &VortexSession,
        store: &Arc<dyn ObjectStore>,
        path: &str,
        batch: &RecordBatch,
    ) -> PartitionedFile {
        let vortex_array = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("convert RecordBatch to Vortex array");
        let mut buf = Vec::new();
        session
            .write_options()
            .write(&mut buf, vortex_array.to_array_stream())
            .await
            .expect("write vortex file");
        let size = buf.len() as u64;
        let obj_path = ObjectPath::from(path);
        store
            .put(&obj_path, bytes::Bytes::from(buf).into())
            .await
            .expect("put vortex file");
        PartitionedFile::new(path, size)
    }

    fn hits_schema() -> SchemaRef {
        Arc::new(Schema::new(vec![
            Field::new("WatchID", DataType::Int64, true),
            Field::new("UserID", DataType::Int64, true),
            Field::new("ClientIP", DataType::Int32, true),
            Field::new("EventTime", DataType::Int32, true),
            Field::new("IsRefresh", DataType::Int16, true),
            Field::new("ResolutionWidth", DataType::Int16, true),
            Field::new("SearchPhrase", DataType::Utf8View, true),
            Field::new("URL", DataType::Utf8View, true),
        ]))
    }

    fn make_hits_batch(file_idx: i64) -> RecordBatch {
        let schema = hits_schema();
        let n = 40_usize;
        let mut watch_ids = Vec::with_capacity(n);
        let mut user_ids = Vec::with_capacity(n);
        let mut client_ips = Vec::with_capacity(n);
        let mut event_times = Vec::with_capacity(n);
        let mut is_refreshes = Vec::with_capacity(n);
        let mut res_widths = Vec::with_capacity(n);
        let mut search_phrases = Vec::with_capacity(n);
        let mut urls = Vec::with_capacity(n);

        for i in 0_i16..40 {
            let i64_i = i64::from(i);
            let i32_i = i32::from(i);
            let g = file_idx * 100 + i64_i;
            watch_ids.push(if i % 13 == 0 { None } else { Some(g % 7) });
            user_ids.push(if i % 11 == 0 { None } else { Some(i64_i % 5) });
            client_ips.push(if i % 17 == 0 {
                None
            } else {
                Some((i32_i % 4) * 10)
            });
            // Mix negative, zero, positive, and NULL timestamps for Q18 parity.
            event_times.push(match i % 6 {
                0 => None,
                1 => Some(0),
                2 => Some(-1),
                3 => Some(-61),
                4 => Some(3600 + 180 + i32_i),
                _ => Some(1_700_000_000 + i32_i * 60),
            });
            // Make group 0 have all NULL IsRefresh/ResolutionWidth to test SQL NULL SUM/AVG!
            let all_null_group = (i % 5) == 0 && (g % 7) == 0;
            is_refreshes.push(if all_null_group || i % 9 == 0 {
                None
            } else {
                Some(i % 2)
            });
            res_widths.push(if all_null_group || i % 8 == 0 {
                None
            } else {
                Some(800 + (i % 4) * 200)
            });
            search_phrases.push(match i % 7 {
                0 => None,
                1 => Some(""),
                2 => Some("short"),
                3 => Some("twelve_bytes"),
                4 => Some("a_much_longer_search_phrase_for_arena_storage"),
                5 => Some("another_long_phrase_that_exceeds_twelve_bytes_easily"),
                _ => Some("rust"),
            });
            urls.push(match i % 4 {
                0 => None,
                1 => Some("https://wyrd.dev/short"),
                2 => Some("https://wyrd.dev/very/long/url/path/exceeding/twelve/bytes"),
                _ => Some("tiny"),
            });
        }

        let columns: Vec<ArrayRef> = vec![
            Arc::new(Int64Array::from(watch_ids)),
            Arc::new(Int64Array::from(user_ids)),
            Arc::new(Int32Array::from(client_ips)),
            Arc::new(Int32Array::from(event_times)),
            Arc::new(Int16Array::from(is_refreshes)),
            Arc::new(Int16Array::from(res_widths)),
            Arc::new(StringViewArray::from(search_phrases)),
            Arc::new(StringViewArray::from(urls)),
        ];
        RecordBatch::try_new(schema, columns).expect("hits batch")
    }

    async fn setup_hits_context(num_files: usize, memory_limit: Option<usize>) -> SessionContext {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session = VortexSession::default();
        let mut file_groups = Vec::with_capacity(num_files);
        for f in 0..num_files {
            let batch = make_hits_batch(i64::try_from(f).expect("file index fits in i64"));
            let pf = write_vortex_file(&session, &store, &format!("hits_{f}.vortex"), &batch).await;
            file_groups.push(FileGroup::new(vec![pf]));
        }

        let mut rt_builder = RuntimeEnvBuilder::new();
        if let Some(limit) = memory_limit {
            rt_builder = rt_builder.with_memory_pool(Arc::new(GreedyMemoryPool::new(limit)));
        }
        let runtime = rt_builder.build_arc().expect("runtime");
        let url = Url::parse("memory://vortex-agg-test").expect("url");
        runtime.register_object_store(&url, store);

        let config = SessionConfig::new().with_target_partitions(4);
        let ctx = SessionContext::new_with_config_rt(config, runtime);
        let table = TestVortexTable {
            schema: hits_schema(),
            object_store_url: ObjectStoreUrl::parse("memory://vortex-agg-test").expect("store url"),
            file_groups,
            session,
        };
        ctx.register_table("hits", Arc::new(table))
            .expect("register hits");
        ctx
    }

    /// Formats batches into sorted canonical row strings so comparison is
    /// order-independent for unordered group outputs while exact on values and
    /// NULLs.
    fn canonical_sorted_rows(batches: &[RecordBatch]) -> Vec<String> {
        let non_empty: Vec<RecordBatch> = batches
            .iter()
            .filter(|b| b.num_rows() > 0)
            .cloned()
            .collect();
        if non_empty.is_empty() {
            return Vec::new();
        }
        let formatted = pretty_format_batches(&non_empty)
            .expect("format batches")
            .to_string();
        let mut lines: Vec<String> = formatted
            .lines()
            .skip(3) // skip header border, header row, separator
            .filter(|l| !l.starts_with('+'))
            .map(ToOwned::to_owned)
            .collect();
        lines.sort();
        lines
    }

    #[tokio::test]
    async fn vortex_agg_differential_clickbench_shapes_and_scan_stats() {
        let ctx = setup_hits_context(4, None).await;
        let queries = [
            // Q04 global count
            ("Q04_global", "SELECT COUNT(*) FROM hits"),
            // Q04 inner distinct Int64
            (
                "Q04_distinct_i64",
                r#"SELECT COUNT(DISTINCT "UserID") FROM hits"#,
            ),
            // Q05 inner distinct Utf8View
            (
                "Q05_distinct_str",
                r#"SELECT COUNT(DISTINCT "SearchPhrase") FROM hits"#,
            ),
            // Q12 SingleUtf8View + COUNT(*) + TopK
            (
                "Q12_single_str_topk",
                r#"SELECT "SearchPhrase", COUNT(*) AS c FROM hits GROUP BY "SearchPhrase" ORDER BY c DESC LIMIT 5"#,
            ),
            // Q13 SingleUtf8View + filter + COUNT(*) + TopK
            (
                "Q13_single_str_filter",
                r#"SELECT "SearchPhrase", COUNT(*) AS c FROM hits WHERE "SearchPhrase" <> '' GROUP BY "SearchPhrase" ORDER BY c DESC LIMIT 5"#,
            ),
            // Q15 SingleInt64 + COUNT(*) + TopK
            (
                "Q15_single_i64_topk",
                r#"SELECT "UserID", COUNT(*) AS c FROM hits GROUP BY "UserID" ORDER BY c DESC LIMIT 5"#,
            ),
            // Q16 Int64Utf8View + COUNT(*) + TopK
            (
                "Q16_i64_str_topk",
                r#"SELECT "UserID", "SearchPhrase", COUNT(*) AS c FROM hits GROUP BY "UserID", "SearchPhrase" ORDER BY c DESC LIMIT 5"#,
            ),
            // Q17 Int64Utf8View + filter + COUNT(*) + TopK
            (
                "Q17_i64_str_filter",
                r#"SELECT "UserID", "SearchPhrase", COUNT(*) AS c FROM hits WHERE "SearchPhrase" <> '' GROUP BY "UserID", "SearchPhrase" ORDER BY c DESC LIMIT 5"#,
            ),
            // Q18 Int64Int32Utf8View + date_part('minute', to_timestamp_seconds(EventTime)) + TopK
            (
                "Q18_i64_minute_str_topk",
                r#"SELECT "UserID", extract(minute FROM to_timestamp_seconds("EventTime")) AS m, "SearchPhrase", COUNT(*) AS c FROM hits GROUP BY "UserID", m, "SearchPhrase" ORDER BY c DESC LIMIT 5"#,
            ),
            // Q32 Int64Int32 + COUNT(*) + SUM(Int16) + AVG(Int16) + TopK
            (
                "Q32_i64_i32_multi_agg",
                r#"SELECT "WatchID", "ClientIP", COUNT(*) AS c, SUM("IsRefresh") AS s, AVG("ResolutionWidth") AS a FROM hits GROUP BY "WatchID", "ClientIP" ORDER BY c DESC LIMIT 5"#,
            ),
            // Q33 SingleUtf8View + COUNT(*) + SUM + AVG
            (
                "Q33_str_multi_agg",
                r#"SELECT "URL", COUNT(*) AS c, SUM("IsRefresh") AS s, AVG("ResolutionWidth") AS a FROM hits GROUP BY "URL" ORDER BY c DESC LIMIT 5"#,
            ),
            // Q34 reversed projection above aggregate + TopK
            (
                "Q34_proj_above_agg",
                r#"SELECT COUNT(*) AS c, "URL" FROM hits GROUP BY "URL" ORDER BY c DESC LIMIT 5"#,
            ),
            // Global multi-agg (COUNT, SUM, AVG)
            (
                "global_multi_agg",
                r#"SELECT COUNT(*), SUM("IsRefresh"), AVG("ResolutionWidth") FROM hits"#,
            ),
        ];

        for (label, sql) in queries {
            let logical = ctx
                .state()
                .create_logical_plan(sql)
                .await
                .unwrap_or_else(|e| panic!("{label}: logical plan failed: {e}"));
            let baseline_plan = ctx
                .state()
                .create_physical_plan(&logical)
                .await
                .unwrap_or_else(|e| panic!("{label}: baseline physical plan failed: {e}"));

            // Verify production fusion policy: composite shapes (Q16, Q17, Q18, Q32),
            // COUNT(DISTINCT i64) shapes (Q04), and SingleUtf8View CountOnly (Q12, Q13, Q34)
            // fuse to `VortexAggregateExec`.
            let prod_plan = fuse_vortex_aggregates(Arc::clone(&baseline_plan));
            let prod_explain = displayable(prod_plan.as_ref()).indent(true).to_string();
            let expect_prod_fused = matches!(
                label,
                "Q04_distinct_i64"
                    | "Q12_single_str_topk"
                    | "Q13_single_str_filter"
                    | "Q16_i64_str_topk"
                    | "Q17_i64_str_filter"
                    | "Q18_i64_minute_str_topk"
                    | "Q32_i64_i32_multi_agg"
                    | "Q34_proj_above_agg"
            );
            assert_eq!(
                prod_explain.contains("VortexAggregateExec"),
                expect_prod_fused,
                "{label}: unexpected production fusion decision (expected={expect_prod_fused}):\n{prod_explain}"
            );

            // Exercise every implemented shape end-to-end (including deferred shapes)
            // to guarantee zero bit-drift and exact scan stats across all 13 shapes.
            let fused_plan = fuse_vortex_aggregates_with_policy(Arc::clone(&baseline_plan), true);
            let explain = displayable(fused_plan.as_ref()).indent(true).to_string();
            assert!(
                explain.contains("VortexAggregateExec"),
                "{label}: expected VortexAggregateExec in fused plan:\n{explain}"
            );

            // Build fresh baseline plan so metrics don't collide.
            let baseline_fresh = ctx
                .state()
                .create_physical_plan(&logical)
                .await
                .expect("fresh baseline");
            let mut baseline_stats = OracleQueryScanStats::from_plan(baseline_fresh.as_ref());
            let mut fused_stats = OracleQueryScanStats::from_plan(fused_plan.as_ref());

            let baseline_batches = collect(baseline_fresh, ctx.task_ctx())
                .await
                .unwrap_or_else(|e| panic!("{label}: baseline exec failed: {e}"));
            let fused_batches = collect(fused_plan, ctx.task_ctx())
                .await
                .unwrap_or_else(|e| panic!("{label}: fused exec failed: {e}"));

            baseline_stats.finalize();
            fused_stats.finalize();

            assert_eq!(
                fused_stats.files_scanned, baseline_stats.files_scanned,
                "{label}: files_scanned mismatch"
            );
            assert_eq!(
                fused_stats.partitions_scanned, baseline_stats.partitions_scanned,
                "{label}: partitions_scanned mismatch"
            );
            assert_eq!(
                fused_stats.physical_bytes_scanned, baseline_stats.physical_bytes_scanned,
                "{label}: physical_bytes_scanned mismatch"
            );

            let baseline_rows = canonical_sorted_rows(&baseline_batches);
            let fused_rows = canonical_sorted_rows(&fused_batches);
            assert_eq!(
                fused_rows.len(),
                baseline_rows.len(),
                "{label}: row count mismatch\nbaseline={baseline_rows:?}\nfused={fused_rows:?}"
            );
            // For TopK queries where ties on the sort key exist, check exact
            // schema & sort-key multiset; for non-TopK queries check exact rows!
            if sql.contains("LIMIT 5") {
                // Re-run without LIMIT to prove full group parity!
                let full_sql = sql.replace(" LIMIT 5", "");
                let full_logical = ctx
                    .state()
                    .create_logical_plan(&full_sql)
                    .await
                    .expect("full logical");
                let full_base = ctx
                    .state()
                    .create_physical_plan(&full_logical)
                    .await
                    .expect("full base");
                let full_fused = fuse_vortex_aggregates_with_policy(
                    ctx.state()
                        .create_physical_plan(&full_logical)
                        .await
                        .expect("full base 2"),
                    true,
                );
                let base_full_rows = canonical_sorted_rows(
                    &collect(full_base, ctx.task_ctx()).await.expect("base full"),
                );
                let fused_full_rows = canonical_sorted_rows(
                    &collect(full_fused, ctx.task_ctx())
                        .await
                        .expect("fused full"),
                );
                assert_eq!(
                    fused_full_rows, base_full_rows,
                    "{label}: full group parity mismatch"
                );
            } else {
                assert_eq!(
                    fused_rows, baseline_rows,
                    "{label}: row mismatch\nbaseline={baseline_rows:?}\nfused={fused_rows:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn vortex_agg_empty_table_global_and_grouped() {
        let ctx = setup_hits_context(0, None).await;

        // Global aggregate over empty table must emit 1 row: (0, NULL, NULL).
        let sql_global = r#"SELECT COUNT(*), SUM("IsRefresh"), AVG("ResolutionWidth") FROM hits"#;
        let logical = ctx
            .state()
            .create_logical_plan(sql_global)
            .await
            .expect("logical");
        let fused = fuse_vortex_aggregates_with_policy(
            ctx.state()
                .create_physical_plan(&logical)
                .await
                .expect("phys"),
            true,
        );
        assert!(
            displayable(fused.as_ref())
                .indent(true)
                .to_string()
                .contains("VortexAggregateExec")
        );
        let batches = collect(fused, ctx.task_ctx()).await.expect("exec");
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].num_rows(), 1);
        let c = batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        let s = batches[0]
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        let a = batches[0]
            .column(2)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("f64");
        assert_eq!(c.value(0), 0);
        assert!(s.is_null(0));
        assert!(a.is_null(0));

        // Grouped aggregate over empty table must emit 0 rows.
        let sql_grouped = r#"SELECT "UserID", COUNT(*) FROM hits GROUP BY "UserID""#;
        let logical = ctx
            .state()
            .create_logical_plan(sql_grouped)
            .await
            .expect("logical");
        let fused = fuse_vortex_aggregates_with_policy(
            ctx.state()
                .create_physical_plan(&logical)
                .await
                .expect("phys"),
            true,
        );
        assert!(
            displayable(fused.as_ref())
                .indent(true)
                .to_string()
                .contains("VortexAggregateExec")
        );
        let batches = collect(fused, ctx.task_ctx()).await.expect("exec");
        let total_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(total_rows, 0);
    }

    #[tokio::test]
    async fn vortex_agg_unit_dict_constant_and_arrow_fallback() {
        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();

        // Build a native Vortex StructArray with:
        // col 0: ConstantArray(i64 = 42)
        // col 1: DictArray(Utf8View values = ["", "alpha", "very_long_string_for_arena", NULL], codes = [0, 1, 2, 1, 3, NULL])
        // col 2: PrimitiveArray(i16 = [10, 20, 30, 40, 50, 60])
        let c_i64 = ConstantArray::new(Scalar::from(42_i64), 6).into_array();
        let dict_vals = VarBinViewArray::from_iter(
            vec![
                Some(""),
                Some("alpha"),
                Some("very_long_string_for_arena"),
                None,
            ],
            DType::Utf8(Nullability::Nullable),
        )
        .into_array();
        let dict_codes = PrimitiveArray::from_option_iter(vec![
            Some(0_u16),
            Some(1),
            Some(2),
            Some(1),
            Some(3),
            None,
        ])
        .into_array();
        let dict_str = DictArray::try_new(dict_codes, dict_vals)
            .expect("dict array")
            .into_array();
        let prim_i16 = PrimitiveArray::from_iter(vec![10_i16, 20, 30, 40, 50, 60]).into_array();

        let struct_arr = StructArray::try_new(
            ["k0", "s", "v"].into(),
            vec![c_i64, dict_str, prim_i16],
            6,
            Validity::NonNullable,
        )
        .expect("struct array")
        .into_array();

        // Test SingleUtf8View + CountOnly on DictArray fast path.
        let key_shape = KeyShape::SingleUtf8View { col_idx: 1 };
        let agg_mode = AggMode::CountOnly;
        let mut worker = WorkerState::new(&key_shape, &agg_mode, 2, 2, &task_ctx, 0);
        worker
            .ingest_batch(
                VortexScanBatch::Vortex(struct_arr.clone()),
                &key_shape,
                &agg_mode,
                &mut vctx,
            )
            .expect("ingest dict vortex batch");

        let out_schema = Arc::new(Schema::new(vec![
            Field::new("s", DataType::Utf8View, true),
            Field::new("c", DataType::Int64, false),
        ]));
        worker.finish(&agg_mode).expect("finish worker");
        let mut results = Vec::new();
        let metrics = ExecutionPlanMetricsSet::new();
        if let WorkerState::Str {
            parts,
            empty_str_shards,
            ..
        } = worker
        {
            let mut empty_iter = empty_str_shards.into_iter();
            for (p, shard) in parts.into_iter().enumerate() {
                let empty = empty_iter.next().into_iter().collect();
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![shard],
                    empty,
                    Vec::new(),
                    key_shape.clone(),
                    agg_mode.clone(),
                    None,
                    Arc::clone(&out_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("phase2 str");
                results.extend(batches);
            }
        }
        let rows = canonical_sorted_rows(&results);
        assert_eq!(rows.len(), 4);
        assert!(
            rows.iter()
                .any(|r| r.contains("| alpha") && r.contains("| 2 |"))
        );
        assert!(
            rows.iter()
                .any(|r| r.contains("very_long_string_for_arena") && r.contains("| 1 |"))
        );
        // Both code=3 (NULL value) and code=NULL must fold into the single NULL group with count 2!
        assert!(
            rows.iter()
                .any(|r| r.contains("|                            | 2 |"))
        );

        // Verify VortexScanBatch::Arrow fallback produces identical counts on Int64Utf8View + SUM/AVG.
        let arrow_schema = Arc::new(Schema::new(vec![
            Field::new("k0", DataType::Int64, true),
            Field::new("s", DataType::Utf8View, true),
            Field::new("v", DataType::Int16, true),
        ]));
        let arrow_batch = RecordBatch::try_new(
            arrow_schema,
            vec![
                Arc::new(Int64Array::from(vec![42_i64; 6])),
                Arc::new(StringViewArray::from(vec![
                    Some(""),
                    Some("alpha"),
                    Some("very_long_string_for_arena"),
                    Some("alpha"),
                    None,
                    None,
                ])),
                Arc::new(Int16Array::from(vec![10_i16, 20, 30, 40, 50, 60])),
            ],
        )
        .expect("arrow batch");

        let comp_shape = KeyShape::Int64Utf8View {
            i64_col: 0,
            str_col: 1,
            output_order: [KeySlot::Int64, KeySlot::Utf8],
        };
        let gen_mode = AggMode::General(vec![
            AggOp::CountStar,
            AggOp::Sum {
                col_idx: 2,
                input_type: IntInputType::Int16,
            },
            AggOp::Avg {
                col_idx: 2,
                input_type: IntInputType::Int16,
            },
        ]);
        let comp_out_schema = Arc::new(Schema::new(vec![
            Field::new("k0", DataType::Int64, true),
            Field::new("s", DataType::Utf8View, true),
            Field::new("c", DataType::Int64, false),
            Field::new("sum_v", DataType::Int64, true),
            Field::new("avg_v", DataType::Float64, true),
        ]));

        let mut w_vortex = WorkerState::new(&comp_shape, &gen_mode, 2, 2, &task_ctx, 0);
        w_vortex
            .ingest_batch(
                VortexScanBatch::Vortex(struct_arr),
                &comp_shape,
                &gen_mode,
                &mut vctx,
            )
            .expect("vortex ingest");
        let mut w_arrow = WorkerState::new(&comp_shape, &gen_mode, 2, 2, &task_ctx, 1);
        w_arrow
            .ingest_batch(
                VortexScanBatch::Arrow(arrow_batch),
                &comp_shape,
                &gen_mode,
                &mut vctx,
            )
            .expect("arrow ingest");

        w_vortex.finish(&gen_mode).expect("finish vortex");
        w_arrow.finish(&gen_mode).expect("finish arrow");
        let mut vortex_out = Vec::new();
        if let WorkerState::Str {
            parts,
            empty_str_shards,
            ..
        } = w_vortex
        {
            let mut empty_iter = empty_str_shards.into_iter();
            for (p, shard) in parts.into_iter().enumerate() {
                let empty = empty_iter.next().into_iter().collect();
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![shard],
                    empty,
                    Vec::new(),
                    comp_shape.clone(),
                    gen_mode.clone(),
                    None,
                    Arc::clone(&comp_out_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("p2 vortex");
                vortex_out.extend(batches);
            }
        }
        let mut arrow_out = Vec::new();
        if let WorkerState::Str {
            parts,
            empty_str_shards,
            ..
        } = w_arrow
        {
            let mut empty_iter = empty_str_shards.into_iter();
            for (p, shard) in parts.into_iter().enumerate() {
                let empty = empty_iter.next().into_iter().collect();
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![shard],
                    empty,
                    Vec::new(),
                    comp_shape.clone(),
                    gen_mode.clone(),
                    None,
                    Arc::clone(&comp_out_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("p2 arrow");
                arrow_out.extend(batches);
            }
        }
        assert_eq!(
            canonical_sorted_rows(&vortex_out),
            canonical_sorted_rows(&arrow_out)
        );
    }

    #[tokio::test]
    async fn vortex_agg_unit_adaptive_scatter_high_cardinality_and_topk() {
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();
        let n = 10_000_i64;
        // 10,000 unique (WatchID, ClientIP) pairs -> crosses ADAPTIVE_SCATTER_THRESHOLD (4096)
        // on a 1-partition shard, exercising the 32-way L3-resident flat scatter!
        let in_schema = Arc::new(Schema::new(vec![
            Field::new("w", DataType::Int64, false),
            Field::new("ip", DataType::Int32, false),
            Field::new("v", DataType::Int16, false),
        ]));
        let batch = RecordBatch::try_new(
            in_schema,
            vec![
                Arc::new(Int64Array::from_iter_values(0..n)),
                Arc::new(Int32Array::from_iter_values(
                    (0..n).map(|i| (i % 100) as i32),
                )),
                Arc::new(Int16Array::from_iter_values(
                    (0..n).map(|i| (i % 50) as i16),
                )),
            ],
        )
        .expect("high card batch");

        let key_shape = KeyShape::Int64Int32 {
            i64_col: 0,
            i32_src: Int32KeySource::Column(1),
            output_order: [KeySlot::Int64, KeySlot::Int32],
        };
        let agg_mode = AggMode::General(vec![
            AggOp::CountStar,
            AggOp::Sum {
                col_idx: 2,
                input_type: IntInputType::Int16,
            },
        ]);
        let mut worker = WorkerState::new(&key_shape, &agg_mode, 1, 1, &task_ctx, 0);
        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        worker
            .ingest_batch(
                VortexScanBatch::Arrow(batch),
                &key_shape,
                &agg_mode,
                &mut vctx,
            )
            .expect("ingest high card");

        let out_schema = Arc::new(Schema::new(vec![
            Field::new("w", DataType::Int64, true),
            Field::new("ip", DataType::Int32, true),
            Field::new("c", DataType::Int64, false),
            Field::new("s", DataType::Int64, true),
        ]));
        if let WorkerState::Fixed { shards, .. } = worker {
            assert!(
                matches!(shards[0], FixedPhase1Shard::Scattered { .. }),
                "expected high-cardinality shard to switch to 32-way Scattered mode"
            );
            let metrics = ExecutionPlanMetricsSet::new();
            let batches: Vec<RecordBatch> = stream_phase2_fixed(
                shards,
                Vec::new(),
                key_shape,
                agg_mode,
                Some(TopKSpec {
                    sort_col_idx: 3, // SUM(v) DESC LIMIT 5
                    descending: true,
                    nulls_first: false,
                    limit: 5,
                }),
                out_schema,
                task_ctx,
                0,
                BaselineMetrics::new(&metrics, 0),
            )
            .try_collect()
            .await
            .expect("phase2 scattered topk");
            assert_eq!(batches.len(), 1);
            assert_eq!(batches[0].num_rows(), 5);
            let sums = batches[0]
                .column(3)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sums");
            for i in 0..5 {
                assert_eq!(sums.value(i), 49);
            }
        } else {
            panic!("expected Fixed worker state");
        }
    }

    #[tokio::test]
    async fn vortex_agg_unit_memory_reservation_oom() {
        // 256-byte memory pool guarantees Phase 1 hash table allocation hits OOM cleanly.
        let ctx = setup_hits_context(2, Some(256)).await;
        let sql = r#"SELECT "UserID", "SearchPhrase", COUNT(*) FROM hits GROUP BY "UserID", "SearchPhrase""#;
        let logical = ctx.state().create_logical_plan(sql).await.expect("logical");
        let fused = fuse_vortex_aggregates(
            ctx.state()
                .create_physical_plan(&logical)
                .await
                .expect("phys"),
        );
        assert!(
            displayable(fused.as_ref())
                .indent(true)
                .to_string()
                .contains("VortexAggregateExec")
        );
        let err = collect(fused, ctx.task_ctx())
            .await
            .expect_err("expected ResourcesExhausted OOM");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got: {err:?}"
        );
        // Verify zero leaked bytes in the memory pool after error/drop.
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }

    #[tokio::test]
    async fn vortex_agg_safety_guards_skip_unsupported() {
        let ctx = setup_hits_context(2, None).await;
        let unsupported_queries = [
            // GROUPING SETS
            r#"SELECT "UserID", COUNT(*) FROM hits GROUP BY GROUPING SETS (("UserID"), ())"#,
            // FILTER (WHERE ...)
            r#"SELECT "UserID", COUNT(*) FILTER (WHERE "IsRefresh" = 1) FROM hits GROUP BY "UserID""#,
            // Unsupported aggregate function (MAX)
            r#"SELECT "UserID", MAX("ClientIP") FROM hits GROUP BY "UserID""#,
        ];
        for sql in unsupported_queries {
            let logical = ctx.state().create_logical_plan(sql).await.expect("logical");
            let baseline = ctx
                .state()
                .create_physical_plan(&logical)
                .await
                .expect("baseline");
            let rewritten = fuse_vortex_aggregates_with_policy(Arc::clone(&baseline), true);
            let explain = displayable(rewritten.as_ref()).indent(true).to_string();
            assert!(
                !explain.contains("VortexAggregateExec"),
                "unsupported query should NOT fuse:\nsql={sql}\nplan={explain}"
            );
        }
    }

    #[tokio::test]
    async fn vortex_agg_refuses_fusion_under_partitioned_hash_join() {
        // Force Partitioned HashJoin (disable CollectLeft) so DataFusion relies on
        // AggregateExec(FinalPartitioned)'s HashPartitioned output directly.
        let ctx = setup_hits_context(4, None).await;
        ctx.state_ref()
            .write()
            .config_mut()
            .options_mut()
            .optimizer
            .hash_join_single_partition_threshold = 0;
        ctx.state_ref()
            .write()
            .config_mut()
            .options_mut()
            .optimizer
            .hash_join_single_partition_threshold_rows = 0;

        let sql = r#"
            SELECT a."UserID", a.c, b.c
            FROM (SELECT "UserID", COUNT(*) AS c FROM hits GROUP BY "UserID") a
            JOIN (SELECT "UserID", COUNT(*) AS c FROM hits GROUP BY "UserID") b
              ON a."UserID" = b."UserID"
        "#;
        let logical = ctx.state().create_logical_plan(sql).await.expect("logical");
        let baseline = ctx
            .state()
            .create_physical_plan(&logical)
            .await
            .expect("baseline");
        let baseline_explain = displayable(baseline.as_ref()).indent(true).to_string();
        assert!(
            baseline_explain.contains("HashJoinExec")
                && baseline_explain.contains("mode=Partitioned"),
            "test precondition: expected Partitioned HashJoinExec:\n{baseline_explain}"
        );

        let rewritten = fuse_vortex_aggregates_with_policy(Arc::clone(&baseline), true);
        let rewritten_explain = displayable(rewritten.as_ref()).indent(true).to_string();
        assert!(
            !rewritten_explain.contains("VortexAggregateExec"),
            "AggregateExec(FinalPartitioned) under HashJoinExec(Partitioned) MUST NOT fuse:\n{rewritten_explain}"
        );
    }

    #[tokio::test]
    async fn vortex_agg_refuses_lossy_cast_in_avg_and_sum() {
        let ctx = setup_hits_context(4, None).await;
        let lossy_queries = [
            // Lossy Int64 -> Float32 cast before AVG
            r#"SELECT "UserID", AVG(CAST("WatchID" AS FLOAT)) FROM hits GROUP BY "UserID""#,
            // Narrowing Int64 -> Int32 cast before SUM
            r#"SELECT "UserID", SUM(CAST("WatchID" AS INT)) FROM hits GROUP BY "UserID""#,
        ];
        for sql in lossy_queries {
            let logical = ctx.state().create_logical_plan(sql).await.expect("logical");
            let baseline = ctx
                .state()
                .create_physical_plan(&logical)
                .await
                .expect("baseline");
            let rewritten = fuse_vortex_aggregates_with_policy(Arc::clone(&baseline), true);
            let explain = displayable(rewritten.as_ref()).indent(true).to_string();
            assert!(
                !explain.contains("VortexAggregateExec"),
                "lossy cast query MUST NOT fuse:\nsql={sql}\nplan={explain}"
            );
        }
    }

    #[tokio::test]
    async fn vortex_agg_unit_non_canonical_struct_wrappers() {
        use vortex::array::arrays::ChunkedArray;

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();

        let make_struct = |vals: Vec<i64>| {
            let len = vals.len();
            let k0 = PrimitiveArray::from_iter(vals).into_array();
            StructArray::try_new(["k0"].into(), vec![k0], len, Validity::NonNullable)
                .expect("struct")
                .into_array()
        };

        // 1. ChunkedArray wrapping two StructArrays (non-canonical outer container).
        let s1 = make_struct(vec![10, 20, 10]);
        let s2 = make_struct(vec![20, 30, 10]);
        let dtype = s1.dtype().clone();
        let chunked = ChunkedArray::try_new(vec![s1, s2], dtype)
            .expect("chunked struct")
            .into_array();

        // 2. Sliced ChunkedArray (rows 1..5 => [20, 10, 20, 30]).
        let sliced = chunked.slice(1..5).expect("slice struct");

        let key_shape = KeyShape::SingleInt64 { col_idx: 0 };
        let agg_mode = AggMode::CountOnly;
        let mut worker = WorkerState::new(&key_shape, &agg_mode, 1, 1, &task_ctx, 0);
        worker
            .ingest_batch(
                VortexScanBatch::Vortex(sliced),
                &key_shape,
                &agg_mode,
                &mut vctx,
            )
            .expect("ingest non-canonical sliced/chunked struct");

        let out_schema = Arc::new(Schema::new(vec![
            Field::new("k0", DataType::Int64, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let metrics = ExecutionPlanMetricsSet::new();
        if let WorkerState::Fixed { shards, .. } = worker {
            let batches: Vec<RecordBatch> = stream_phase2_fixed(
                shards,
                Vec::new(),
                key_shape,
                agg_mode,
                None,
                out_schema,
                task_ctx,
                0,
                BaselineMetrics::new(&metrics, 0),
            )
            .try_collect()
            .await
            .expect("phase2");
            let rows = canonical_sorted_rows(&batches);
            assert_eq!(rows.len(), 3);
            assert!(rows.iter().any(|r| r.contains("| 10 | 1 |")));
            assert!(rows.iter().any(|r| r.contains("| 20 | 2 |")));
            assert!(rows.iter().any(|r| r.contains("| 30 | 1 |")));
        } else {
            panic!("expected Fixed worker state");
        }
    }

    #[test]
    fn vortex_agg_unit_disjoint_hash_bits() {
        let partitions = 16;
        let cap = 4096;
        let mut seen_residues = [false; FIXED_SUB_BUCKETS];
        let mut matched = 0_usize;
        for i in 0_i64..100_000 {
            let h = hash_i64_i32(i, i32::try_from(i % 97).expect("i32"), 0);
            if hash_to_partition(h, partitions) == 3 && hash_to_sub_bucket(h) == 7 {
                let bucket = hash_to_bucket(h, cap);
                seen_residues[bucket % FIXED_SUB_BUCKETS] = true;
                matched += 1;
            }
        }
        assert!(
            matched > 100,
            "expected sufficient samples in target (p, sb)"
        );
        assert!(
            seen_residues.iter().all(|&seen| seen),
            "hash_to_bucket must distribute across all 32 residues modulo 32 within a single (partition, sub_bucket)"
        );
    }

    #[tokio::test]
    async fn vortex_agg_unit_l2_str_multi_flush_exactness() {
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();
        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();

        // 20,000 unique strings (mix of inline <= 12B and arena > 12B), each seen
        // twice across 2 batches -> forces multiple L2 flushes at 16,384 entries
        // and merges across flushed duplicates in Phase 2!
        let unique = 20_000_usize;
        let strings: Vec<String> = (0..unique)
            .map(|i| {
                if i % 2 == 0 {
                    format!("k{i}") // inline <= 12 bytes
                } else {
                    format!("long_arena_string_key_number_{i:06}") // > 12 bytes
                }
            })
            .collect();
        let in_schema = Arc::new(Schema::new(vec![
            Field::new("s", DataType::Utf8View, false),
            Field::new("v", DataType::Int16, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&in_schema),
            vec![
                Arc::new(StringViewArray::from_iter_values(
                    strings.iter().map(String::as_str),
                )),
                Arc::new(Int16Array::from_iter_values((0..unique).map(|_| 3_i16))),
            ],
        )
        .expect("batch");

        let key_shape = KeyShape::SingleUtf8View { col_idx: 0 };
        let agg_mode = AggMode::General(vec![
            AggOp::CountStar,
            AggOp::Sum {
                col_idx: 1,
                input_type: IntInputType::Int16,
            },
        ]);
        let mut worker = WorkerState::new(&key_shape, &agg_mode, 4, 4, &task_ctx, 0);
        // Ingest the same 20,000 keys twice so every key crosses L2 flush boundaries.
        worker
            .ingest_batch(
                VortexScanBatch::Arrow(batch.clone()),
                &key_shape,
                &agg_mode,
                &mut vctx,
            )
            .expect("batch 1");
        worker
            .ingest_batch(
                VortexScanBatch::Arrow(batch),
                &key_shape,
                &agg_mode,
                &mut vctx,
            )
            .expect("batch 2");
        worker.finish(&agg_mode).expect("finish");

        let out_schema = Arc::new(Schema::new(vec![
            Field::new("s", DataType::Utf8View, true),
            Field::new("c", DataType::Int64, false),
            Field::new("sum_v", DataType::Int64, true),
        ]));
        let metrics = ExecutionPlanMetricsSet::new();
        let mut total_groups = 0_usize;
        if let WorkerState::Str {
            parts,
            empty_str_shards,
            ..
        } = worker
        {
            let mut empty_iter = empty_str_shards.into_iter();
            for (p, part) in parts.into_iter().enumerate() {
                let empty = empty_iter.next().into_iter().collect();
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![part],
                    empty,
                    Vec::new(),
                    key_shape.clone(),
                    agg_mode.clone(),
                    None,
                    Arc::clone(&out_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("phase2");
                for b in batches {
                    total_groups += b.num_rows();
                    let counts = b
                        .column(1)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .expect("counts");
                    let sums = b
                        .column(2)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .expect("sums");
                    for r in 0..b.num_rows() {
                        assert_eq!(counts.value(r), 2, "each key must have exact count 2");
                        assert_eq!(sums.value(r), 6, "each key must have exact sum 6");
                    }
                }
            }
        } else {
            panic!("expected Str worker");
        }
        assert_eq!(total_groups, unique);
    }

    #[tokio::test]
    async fn vortex_agg_differential_count_distinct_q04_q08_q09_q13_and_nulls() {
        let ctx = setup_hits_context(4, None).await;
        let queries = [
            // Q04: global COUNT(DISTINCT UserID) via 2-level SingleDistinctToGroupBy
            (
                "Q04_count_distinct_global",
                r#"SELECT COUNT(DISTINCT "UserID") FROM hits"#,
            ),
            // Q08: SingleInt32 (ClientIP) + COUNT(DISTINCT UserID) via 2-level SingleDistinctToGroupBy
            (
                "Q08_single_i32_count_distinct",
                r#"SELECT "ClientIP", COUNT(DISTINCT "UserID") AS u FROM hits GROUP BY "ClientIP""#,
            ),
            // Q08 with ORDER BY u DESC LIMIT 5 (TopK over COUNT(DISTINCT))
            (
                "Q08_single_i32_count_distinct_topk",
                r#"SELECT "ClientIP", COUNT(DISTINCT "UserID") AS u FROM hits GROUP BY "ClientIP" ORDER BY u DESC LIMIT 5"#,
            ),
            // Q09: SingleInt32 + SUM + COUNT(*) + AVG + direct is_distinct() COUNT(DISTINCT UserID)
            (
                "Q09_single_i32_multi_agg_count_distinct",
                r#"SELECT "ClientIP", SUM("IsRefresh") AS s, COUNT(*) AS c, AVG("ResolutionWidth") AS a, COUNT(DISTINCT "UserID") AS u FROM hits GROUP BY "ClientIP""#,
            ),
            // Q13: SingleUtf8View (SearchPhrase) + filter + COUNT(DISTINCT UserID)
            (
                "Q13_single_str_filter_count_distinct",
                r#"SELECT "SearchPhrase", COUNT(DISTINCT "UserID") AS u FROM hits WHERE "SearchPhrase" <> '' GROUP BY "SearchPhrase""#,
            ),
            // Q13 unfiltered (includes NULL SearchPhrase & empty string)
            (
                "Q13_single_str_all_count_distinct",
                r#"SELECT "SearchPhrase", COUNT(DISTINCT "UserID") AS u FROM hits GROUP BY "SearchPhrase""#,
            ),
            // SingleUtf8View + COUNT(*) + COUNT(DISTINCT UserID) (direct is_distinct() on Utf8View)
            (
                "single_str_multi_agg_count_distinct",
                r#"SELECT "SearchPhrase", COUNT(*) AS c, COUNT(DISTINCT "UserID") AS u FROM hits GROUP BY "SearchPhrase""#,
            ),
        ];

        let before_distinct_hits = COUNT_DISTINCT_EXEC_HITS.load(AtomicOrdering::Relaxed);
        for (label, sql) in queries {
            let logical = ctx
                .state()
                .create_logical_plan(sql)
                .await
                .unwrap_or_else(|e| panic!("{label}: logical failed: {e}"));
            let baseline = ctx
                .state()
                .create_physical_plan(&logical)
                .await
                .unwrap_or_else(|e| panic!("{label}: baseline failed: {e}"));
            let fused = fuse_vortex_aggregates(
                ctx.state()
                    .create_physical_plan(&logical)
                    .await
                    .expect("fresh plan"),
            );
            let explain = displayable(fused.as_ref()).indent(true).to_string();
            assert!(
                explain.contains("VortexAggregateExec"),
                "{label}: expected production fusion to VortexAggregateExec:\n{explain}"
            );
            assert!(
                !explain
                    .lines()
                    .any(|l| l.trim_start().starts_with("AggregateExec:")),
                "{label}: expected all AggregateExec stages to be fused into one VortexAggregateExec:\n{explain}"
            );

            let base_rows = canonical_sorted_rows(
                &collect(baseline, ctx.task_ctx())
                    .await
                    .unwrap_or_else(|e| panic!("{label}: baseline exec failed: {e}")),
            );
            let fused_rows = canonical_sorted_rows(
                &collect(fused, ctx.task_ctx())
                    .await
                    .unwrap_or_else(|e| panic!("{label}: fused exec failed: {e}")),
            );
            if sql.contains("LIMIT 5") {
                assert_eq!(
                    fused_rows.len(),
                    base_rows.len(),
                    "{label}: row count mismatch"
                );
            } else {
                assert_eq!(
                    fused_rows, base_rows,
                    "{label}: parity mismatch\nbaseline={base_rows:?}\nfused={fused_rows:?}"
                );
            }
        }
        assert!(
            COUNT_DISTINCT_EXEC_HITS.load(AtomicOrdering::Relaxed) > before_distinct_hits,
            "expected COUNT_DISTINCT_EXEC_HITS counter to increment"
        );

        // Edge case: empty table global COUNT(DISTINCT) must return 1 row with 0.
        let empty_ctx = setup_hits_context(0, None).await;
        let sql_empty = r#"SELECT COUNT(DISTINCT "UserID") FROM hits"#;
        let logical = empty_ctx
            .state()
            .create_logical_plan(sql_empty)
            .await
            .expect("empty logical");
        let fused = fuse_vortex_aggregates(
            empty_ctx
                .state()
                .create_physical_plan(&logical)
                .await
                .expect("empty phys"),
        );
        let batches = collect(fused, empty_ctx.task_ctx())
            .await
            .expect("empty exec");
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].num_rows(), 1);
        let col = batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        assert_eq!(col.value(0), 0);
    }

    #[tokio::test]
    async fn vortex_agg_q17_exact_unordered_limit_semijoin_and_fallback() {
        let ctx = setup_hits_context(4, None).await;

        // 1. Exact unordered LIMIT 5 (Q17 shape) where table has > 5 distinct groups.
        let full_sql = r#"SELECT "UserID", "SearchPhrase", COUNT(*) AS c FROM hits GROUP BY "UserID", "SearchPhrase""#;
        let limit_sql = r#"SELECT "UserID", "SearchPhrase", COUNT(*) AS c FROM hits GROUP BY "UserID", "SearchPhrase" LIMIT 5"#;

        let full_logical = ctx
            .state()
            .create_logical_plan(full_sql)
            .await
            .expect("full logical");
        let full_base = ctx
            .state()
            .create_physical_plan(&full_logical)
            .await
            .expect("full base");
        let extract_q17_rows =
            |batches: &[RecordBatch]| -> Vec<(Option<i64>, Option<String>, i64)> {
                let mut out = Vec::new();
                for b in batches {
                    let u = b
                        .column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .expect("uid");
                    let s = b
                        .column(1)
                        .as_any()
                        .downcast_ref::<StringViewArray>()
                        .expect("sp");
                    let c = b
                        .column(2)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .expect("c");
                    for r in 0..b.num_rows() {
                        out.push((
                            (!u.is_null(r)).then(|| u.value(r)),
                            (!s.is_null(r)).then(|| s.value(r).to_owned()),
                            c.value(r),
                        ));
                    }
                }
                out
            };

        let full_base_batches = collect(full_base, ctx.task_ctx()).await.expect("full exec");
        let full_base_tuples = extract_q17_rows(&full_base_batches);
        let full_base_rows = canonical_sorted_rows(&full_base_batches);
        assert!(
            full_base_tuples.len() > 5,
            "test precondition: need > 5 distinct groups"
        );

        let before_hits = UNORDERED_LIMIT_SEMIJOIN_HITS.load(AtomicOrdering::Relaxed);
        let lim_logical = ctx
            .state()
            .create_logical_plan(limit_sql)
            .await
            .expect("lim logical");
        let lim_fused = fuse_vortex_aggregates(
            ctx.state()
                .create_physical_plan(&lim_logical)
                .await
                .expect("lim phys"),
        );
        let explain = displayable(lim_fused.as_ref()).indent(true).to_string();
        assert!(
            explain.contains("VortexAggregateExec") && explain.contains("unordered_limit=5"),
            "expected unordered_limit=5 on VortexAggregateExec:\n{explain}"
        );
        let lim_batches = collect(lim_fused, ctx.task_ctx()).await.expect("lim exec");
        let lim_tuples = extract_q17_rows(&lim_batches);
        assert_eq!(lim_tuples.len(), 5, "expected exact LIMIT 5 rows");
        for row in &lim_tuples {
            assert!(
                full_base_tuples.contains(row),
                "every Q17 row must match its exact full-table COUNT(*): missing {row:?}"
            );
        }
        assert!(
            UNORDERED_LIMIT_SEMIJOIN_HITS.load(AtomicOrdering::Relaxed) > before_hits,
            "expected Q17 locked-key semi-join fast path to fire"
        );

        // 2. Fallback edge case: LIMIT 50 when table has fewer than 50 distinct groups!
        let fallback_sql = r#"SELECT "UserID", "SearchPhrase", COUNT(*) AS c FROM hits GROUP BY "UserID", "SearchPhrase" LIMIT 50"#;
        let fb_logical = ctx
            .state()
            .create_logical_plan(fallback_sql)
            .await
            .expect("fb logical");
        let fb_fused = fuse_vortex_aggregates(
            ctx.state()
                .create_physical_plan(&fb_logical)
                .await
                .expect("fb phys"),
        );
        let fb_rows =
            canonical_sorted_rows(&collect(fb_fused, ctx.task_ctx()).await.expect("fb exec"));
        assert_eq!(
            fb_rows, full_base_rows,
            "when table has < K distinct groups, fallback must emit all groups with exact counts"
        );

        // 3. Empty table with LIMIT 10 emits 0 rows.
        let empty_ctx = setup_hits_context(0, None).await;
        let empty_logical = empty_ctx
            .state()
            .create_logical_plan(limit_sql)
            .await
            .expect("empty logical");
        let empty_fused = fuse_vortex_aggregates(
            empty_ctx
                .state()
                .create_physical_plan(&empty_logical)
                .await
                .expect("empty phys"),
        );
        let empty_batches = collect(empty_fused, empty_ctx.task_ctx())
            .await
            .expect("empty exec");
        let empty_rows: usize = empty_batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(empty_rows, 0);
    }

    #[tokio::test]
    async fn vortex_agg_unit_direct_dict_i32_and_onpair_presence_and_parity() {
        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();

        // 1. File-wide shared DictArray for Int32 (RegionID) across 2 chunks with
        //    SUM + COUNT(*) + COUNT(DISTINCT UserID), including NULL RegionID and
        //    a RegionID whose UserIDs are all NULL (must emit distinct = 0!).
        let shared_dict_vals = PrimitiveArray::from_option_iter(vec![
            Some(100_i32),
            Some(200_i32),
            Some(300_i32),
            None,
        ])
        .into_array();
        let make_chunk = |codes: Vec<Option<u16>>, users: Vec<Option<i64>>, vals: Vec<i16>| {
            let n = codes.len();
            let codes_arr = PrimitiveArray::from_option_iter(codes).into_array();
            let region = DictArray::try_new(codes_arr, shared_dict_vals.clone())
                .expect("dict i32")
                .into_array();
            let user = PrimitiveArray::from_option_iter(users).into_array();
            let adv = PrimitiveArray::from_iter(vals).into_array();
            StructArray::try_new(
                ["region", "user", "adv"].into(),
                vec![region, user, adv],
                n,
                Validity::NonNullable,
            )
            .expect("struct")
            .into_array()
        };
        let c1 = make_chunk(
            vec![Some(0), Some(0), Some(1), Some(2), Some(3), None],
            vec![Some(1), Some(1), None, Some(9), Some(7), Some(8)],
            vec![10, 20, 30, 40, 50, 60],
        );
        let c2 = make_chunk(
            vec![Some(0), Some(1), Some(2)],
            vec![Some(2), None, Some(9)],
            vec![5, 15, 25],
        );

        let key_shape = KeyShape::SingleInt32 { col_idx: 0 };
        let agg_mode = AggMode::General(vec![
            AggOp::CountStar,
            AggOp::Sum {
                col_idx: 2,
                input_type: IntInputType::Int16,
            },
            AggOp::CountDistinctI64 { col_idx: 1 },
        ]);
        let before_dict_hits = DIRECT_DICT_I32_HITS.load(AtomicOrdering::Relaxed);
        let mut worker = WorkerState::new(&key_shape, &agg_mode, 2, 2, &task_ctx, 0);
        worker
            .ingest_batch(
                VortexScanBatch::Vortex(c1),
                &key_shape,
                &agg_mode,
                &mut vctx,
            )
            .expect("c1");
        worker
            .ingest_batch(
                VortexScanBatch::Vortex(c2),
                &key_shape,
                &agg_mode,
                &mut vctx,
            )
            .expect("c2");
        worker.finish(&agg_mode).expect("finish");
        assert!(
            DIRECT_DICT_I32_HITS.load(AtomicOrdering::Relaxed) >= before_dict_hits + 2,
            "expected DirectDictI32Acc fast path to fire on both chunks"
        );

        let out_schema = Arc::new(Schema::new(vec![
            Field::new("region", DataType::Int32, true),
            Field::new("c", DataType::Int64, false),
            Field::new("s", DataType::Int64, true),
            Field::new("u", DataType::Int64, false),
        ]));
        let metrics = ExecutionPlanMetricsSet::new();
        let mut results = Vec::new();
        if let WorkerState::Fixed {
            mut shards,
            distinct_i32_parts,
            ..
        } = worker
        {
            // Fold distinct counts just like run_phase1.
            for (dp_idx, dp) in distinct_i32_parts.into_iter().enumerate() {
                let partial =
                    count_distinct_i32_i64_partition(vec![dp], Vec::new(), dp_idx, &task_ctx)
                        .expect("distinct i32 i64");
                for e in &partial.entries {
                    let p = hash_to_partition(e.hash, 2);
                    if let FixedPhase1Shard::Table { table, .. } = &mut shards[p] {
                        let idx = table.get_or_insert(e.hash, e.key, true);
                        let base = table.entries[idx].count_or_acc_idx;
                        table.acc_slots[base + 2].val = table.acc_slots[base + 2]
                            .val
                            .wrapping_add(e.count_or_acc_idx as u64);
                    }
                }
            }
            for (p, shard) in shards.into_iter().enumerate() {
                let batches: Vec<RecordBatch> = stream_phase2_fixed(
                    vec![shard],
                    Vec::new(),
                    key_shape.clone(),
                    agg_mode.clone(),
                    None,
                    Arc::clone(&out_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("p2 fixed");
                results.extend(batches);
            }
        } else {
            panic!("expected Fixed worker");
        }
        let rows = canonical_sorted_rows(&results);
        assert_eq!(rows.len(), 4);
        // Region 100: count=3, sum=35, distinct_users={1,2} => 2
        assert!(rows.iter().any(|r| r.contains("| 100    | 3 | 35  | 2 |")));
        // Region 200: count=2, sum=45, distinct_users={} (all NULL) => 0
        assert!(rows.iter().any(|r| r.contains("| 200    | 2 | 45  | 0 |")));
        // Region 300: count=2, sum=65, distinct_users={9} => 1
        assert!(rows.iter().any(|r| r.contains("| 300    | 2 | 65  | 1 |")));
        // Region NULL: count=2, sum=110, distinct_users={7,8} => 2
        assert!(rows.iter().any(|r| r.contains("|        | 2 | 110 | 2 |")));

        // 2. Compressed-domain OnPair GROUP BY presence & parity test.
        let url_vals: Vec<Option<&str>> = (0..256)
            .map(|i| match i % 5 {
                0 => None,
                1 => Some("https://wyrd.dev/alpha/long/path/repeated"),
                2 => Some("https://wyrd.dev/beta/long/path/repeated"),
                3 => Some("https://wyrd.dev/gamma/long/path/repeated"),
                _ => Some("short"),
            })
            .collect();
        let vbv = VarBinViewArray::from_iter(url_vals, DType::Utf8(Nullability::Nullable));
        let onpair_arr = vortex_onpair::onpair_compress(
            &vbv.into_array(),
            vortex_onpair::Config::default(),
            &mut vctx,
        )
        .expect("compress onpair");
        assert!(
            onpair_arr.as_opt::<OnPair>().is_some(),
            "test precondition: expected OnPair encoding"
        );
        let struct_onpair =
            StructArray::try_new(["url"].into(), vec![onpair_arr], 256, Validity::NonNullable)
                .expect("struct onpair")
                .into_array();

        let str_shape = KeyShape::SingleUtf8View { col_idx: 0 };
        let count_mode = AggMode::CountOnly;
        let before_onpair = ONPAIR_PREAGG_HITS.load(AtomicOrdering::Relaxed);
        let mut w_str = WorkerState::new(&str_shape, &count_mode, 2, 2, &task_ctx, 0);
        w_str
            .ingest_batch(
                VortexScanBatch::Vortex(struct_onpair),
                &str_shape,
                &count_mode,
                &mut vctx,
            )
            .expect("ingest onpair");
        w_str.finish(&count_mode).expect("finish onpair");
        assert!(
            ONPAIR_PREAGG_HITS.load(AtomicOrdering::Relaxed) > before_onpair,
            "expected OnPair compressed-domain pre-aggregation fast path to fire"
        );
        let url_schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8View, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let mut url_out = Vec::new();
        if let WorkerState::Str {
            parts,
            empty_str_shards,
            ..
        } = w_str
        {
            let mut empty_iter = empty_str_shards.into_iter();
            for (p, shard) in parts.into_iter().enumerate() {
                let empty = empty_iter.next().into_iter().collect();
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![shard],
                    empty,
                    Vec::new(),
                    str_shape.clone(),
                    count_mode.clone(),
                    None,
                    Arc::clone(&url_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("p2 onpair");
                url_out.extend(batches);
            }
        }
        let url_rows = canonical_sorted_rows(&url_out);
        assert_eq!(url_rows.len(), 5);
        // 256 rows mod 5 => remainder 0 has 52 (NULL), remainders 1..4 have 51 each.
        assert!(
            url_rows
                .iter()
                .any(|r| r.contains("alpha") && r.contains("| 51 |"))
        );
        assert!(
            url_rows
                .iter()
                .any(|r| r.contains("| short") && r.contains("| 51 |"))
        );
        assert!(url_rows.iter().any(|r| r.contains("| 52 |")));
    }

    #[tokio::test]
    async fn vortex_agg_micro_timing_q17_semijoin_and_1hop_flat_table() {
        use std::time::Instant;

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();

        // Build realistic Q17 chunk shape: 100K rows, high-cardinality UserID,
        // 88% empty SearchPhrase in a shared DictArray.
        let n = 100_000_usize;
        let dict_vals = VarBinViewArray::from_iter_str(
            std::iter::once("").chain((1..256).map(|_| "search_phrase_token")),
        )
        .into_array();
        let user_ids: Vec<i64> = (0..n)
            .map(|i| {
                i64::try_from(i)
                    .expect("i fits in i64")
                    .wrapping_mul(2_654_435_761)
            })
            .collect();
        let codes: Vec<u16> = (0..n)
            .map(|i| {
                if i % 100 < 88 {
                    0
                } else {
                    u16::try_from(i % 255 + 1).expect("code fits in u16")
                }
            })
            .collect();
        let chunk = StructArray::try_new(
            ["uid", "sp"].into(),
            vec![
                PrimitiveArray::from_iter(user_ids).into_array(),
                DictArray::try_new(PrimitiveArray::from_iter(codes).into_array(), dict_vals)
                    .expect("dict")
                    .into_array(),
            ],
            n,
            Validity::NonNullable,
        )
        .expect("q17 struct")
        .into_array();
        let scan_batch = VortexScanBatch::Vortex(chunk);
        let shape = KeyShape::Int64Utf8View {
            i64_col: 0,
            str_col: 1,
            output_order: [KeySlot::Int64, KeySlot::Utf8],
        };
        let mode = AggMode::CountOnly;

        // Time full-table Phase 1 ingest vs Q17 locked-key semi-join ingest.
        let t_full = Instant::now();
        let mut full_w = WorkerState::new(&shape, &mode, 4, 4, &task_ctx, 0);
        full_w
            .ingest_batch(
                match &scan_batch {
                    VortexScanBatch::Vortex(a) => VortexScanBatch::Vortex(a.clone()),
                    VortexScanBatch::Arrow(b) => VortexScanBatch::Arrow(b.clone()),
                },
                &shape,
                &mode,
                &mut vctx,
            )
            .expect("full ingest");
        let full_elapsed = t_full.elapsed();

        let t_semi = Instant::now();
        let mut locked = LockedKeys {
            entries: Vec::with_capacity(10),
            i64_bloom: 0,
            has_null_i64: false,
        };
        assert!(
            locked
                .collect_from_batch(&scan_batch, &shape, 10, &mut vctx)
                .expect("pilot")
        );
        let mut semi_w =
            LockedKeysWorker::try_new(10, &mode, &task_ctx, "test-semi").expect("semi worker");
        semi_w
            .ingest_batch(&scan_batch, &locked, &shape, &mode, &mut vctx)
            .expect("semi ingest");
        let semi_elapsed = t_semi.elapsed();
        assert_eq!(semi_w.counts.iter().sum::<u64>(), 10);
        assert!(
            semi_elapsed < full_elapsed,
            "Q17 locked-key semi-join ({semi_elapsed:?}) must be strictly faster than full-table ingest ({full_elapsed:?})"
        );

        // Verify 1-hop 24B Int64Int32CountTable handles 100K distinct keys cleanly and fast.
        let t_1hop = Instant::now();
        let mut t1 = Int64Int32CountTable::new();
        for i in 0_i64..100_000 {
            let k1 = (i % 1000) as i32;
            let key = FixedKey::from_i64_i32(Some(i), Some(k1));
            let h = hash_i64_i32(i, k1, 0);
            t1.insert_count(h, key, 1);
        }
        let one_hop_elapsed = t_1hop.elapsed();
        assert_eq!(t1.table.len(), 100_000);
        assert!(one_hop_elapsed.as_secs() < 5);
    }

    #[tokio::test]
    async fn vortex_agg_unit_memory_reservation_oom_count_distinct_and_q17() {
        // Tight 128-byte memory pool guarantees OOM across COUNT(DISTINCT)
        // deduplication and Q17 LockedKeys/LockedKeysWorker reservations, with
        // zero leaked bytes after error/drop.
        let oom_queries = [
            ("Q04_oom", r#"SELECT COUNT(DISTINCT "UserID") FROM hits"#),
            (
                "Q08_oom",
                r#"SELECT "ClientIP", COUNT(DISTINCT "UserID") FROM hits GROUP BY "ClientIP""#,
            ),
            (
                "Q13_oom",
                r#"SELECT "SearchPhrase", COUNT(DISTINCT "UserID") FROM hits GROUP BY "SearchPhrase""#,
            ),
            (
                "Q17_oom",
                r#"SELECT "UserID", "SearchPhrase", COUNT(*) FROM hits GROUP BY "UserID", "SearchPhrase" LIMIT 5"#,
            ),
        ];

        for (label, sql) in oom_queries {
            let ctx = setup_hits_context(2, Some(128)).await;
            let logical = ctx
                .state()
                .create_logical_plan(sql)
                .await
                .unwrap_or_else(|e| panic!("{label}: logical failed: {e}"));
            let fused = fuse_vortex_aggregates(
                ctx.state()
                    .create_physical_plan(&logical)
                    .await
                    .unwrap_or_else(|e| panic!("{label}: phys failed: {e}")),
            );
            assert!(
                displayable(fused.as_ref())
                    .indent(true)
                    .to_string()
                    .contains("VortexAggregateExec"),
                "{label}: expected VortexAggregateExec"
            );
            let err = collect(fused, ctx.task_ctx())
                .await
                .expect_err(&format!("{label}: expected ResourcesExhausted OOM"));
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "{label}: expected ResourcesExhausted, got: {err:?}"
            );
            assert_eq!(
                ctx.runtime_env().memory_pool.reserved(),
                0,
                "{label}: memory pool leaked bytes after OOM"
            );
        }
    }

    /// Verifies exact parity, Top-K across disjoint empty/non-empty sets, `< K`
    /// groups, RLE + Scattered empty-string shards, and OOM reservation cleanup
    /// on the `Q16`/`Q18` empty-string fast-path split.
    #[tokio::test]
    async fn vortex_agg_empty_str_fast_path_q16_q18_parity_and_topk() {
        use arrow::array::Int32Array;
        use vortex::array::arrays::DictArray;

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();
        let metrics = ExecutionPlanMetricsSet::new();

        // Case 1: Mixed empty (""), non-empty (inline + arena), and NULL strings on Q16 & Q18,
        // with high-cardinality empty-string runs (> 2500 unique keys) triggering Scattered + RLE,
        // and Top-K winners coming from BOTH empty and non-empty sets!
        let n = 12_000_usize;
        let dict_vals = VarBinViewArray::from_iter(
            [
                Some(""),
                Some("hot_phrase"),
                Some("very_long_search_phrase_for_arena_storage"),
                None,
            ],
            DType::Utf8(Nullability::Nullable),
        )
        .into_array();

        let mut uids = Vec::with_capacity(n);
        let mut mins = Vec::with_capacity(n);
        let mut codes = Vec::with_capacity(n);
        for i in 0..n {
            if i < 40 {
                // Top-1 winner: empty string "" with count 40 (UserID=99999, minute=7).
                uids.push(99_999_i64);
                mins.push(7_i32 * 60);
                codes.push(0_u16);
            } else if i < 75 {
                // Top-2 winner: non-empty string "hot_phrase" with count 35 (UserID=88888, minute=5).
                uids.push(88_888_i64);
                mins.push(5_i32 * 60);
                codes.push(1_u16);
            } else if i < 105 {
                // Top-3 winner: long arena string with count 30 (UserID=77777, minute=3).
                uids.push(77_777_i64);
                mins.push(3_i32 * 60);
                codes.push(2_u16);
            } else if i < 130 {
                // Top-4 winner: NULL string with count 25 (UserID=66666, minute=1).
                uids.push(66_666_i64);
                mins.push(60_i32);
                codes.push(3_u16);
            } else if i < 150 {
                // Top-5 winner: empty string "" with count 20 (UserID=55555, minute=2) — no tie at rank 5!
                uids.push(55_555_i64);
                mins.push(2_i32 * 60);
                codes.push(0_u16);
            } else if i < 10_500 {
                // Consecutive runs of 4 identical (UserID, minute, "") across ~2,587 unique keys
                // -> exercises 1-register RLE AND early Scattered switch in empty_str_shards!
                let g = (i - 150) / 4;
                uids.push(i64::try_from(g).expect("g fits in i64"));
                mins.push(i32::try_from((g % 60) * 60).expect("min fits in i32"));
                codes.push(0_u16);
            } else {
                // Non-empty tail groups.
                let g = (i - 10_500) / 2;
                uids.push(i64::try_from(g).expect("g fits in i64"));
                mins.push(i32::try_from((g % 60) * 60).expect("min fits in i32"));
                codes.push(if g.is_multiple_of(2) { 1_u16 } else { 2_u16 });
            }
        }

        let struct_arr = StructArray::try_new(
            ["uid", "et", "sp"].into(),
            vec![
                PrimitiveArray::from_iter(uids.clone()).into_array(),
                PrimitiveArray::from_iter(mins.clone()).into_array(),
                DictArray::try_new(PrimitiveArray::from_iter(codes).into_array(), dict_vals)
                    .expect("dict")
                    .into_array(),
            ],
            n,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();

        let sp_arrow: Vec<Option<&str>> = (0..n)
            .map(|i| {
                if i < 40 {
                    Some("")
                } else if i < 75 {
                    Some("hot_phrase")
                } else if i < 105 {
                    Some("very_long_search_phrase_for_arena_storage")
                } else if i < 130 {
                    None
                } else if i < 10_500 {
                    Some("")
                } else if ((i - 10_500) / 2).is_multiple_of(2) {
                    Some("hot_phrase")
                } else {
                    Some("very_long_search_phrase_for_arena_storage")
                }
            })
            .collect();
        let arrow_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("uid", DataType::Int64, true),
                Field::new("et", DataType::Int32, true),
                Field::new("sp", DataType::Utf8View, true),
            ])),
            vec![
                Arc::new(Int64Array::from(uids)),
                Arc::new(Int32Array::from(mins)),
                Arc::new(StringViewArray::from(sp_arrow)),
            ],
        )
        .expect("arrow batch");

        let before_hits = EMPTY_STR_FAST_PATH_HITS.load(AtomicOrdering::Relaxed);

        // Run Q16 (Int64Utf8View) and Q18 (Int64Int32Utf8View) with both Top-K (by COUNT DESC
        // and by String ASC) and un-truncated output, comparing Vortex Dict vs Arrow General
        // (which does not use empty_str_shards) for exact parity!
        for is_q18 in [false, true] {
            let (shape, out_schema, count_col_idx, str_col_idx) = if is_q18 {
                (
                    KeyShape::Int64Int32Utf8View {
                        i64_col: 0,
                        i32_src: Int32KeySource::TimestampSecondsMinuteFromInt32(1),
                        str_col: 2,
                        output_order: [KeySlot::Int64, KeySlot::Int32, KeySlot::Utf8],
                    },
                    Arc::new(Schema::new(vec![
                        Field::new("uid", DataType::Int64, true),
                        Field::new("m", DataType::Int32, true),
                        Field::new("sp", DataType::Utf8View, true),
                        Field::new("c", DataType::Int64, false),
                    ])),
                    3_usize,
                    2_usize,
                )
            } else {
                (
                    KeyShape::Int64Utf8View {
                        i64_col: 0,
                        str_col: 2,
                        output_order: [KeySlot::Int64, KeySlot::Utf8],
                    },
                    Arc::new(Schema::new(vec![
                        Field::new("uid", DataType::Int64, true),
                        Field::new("sp", DataType::Utf8View, true),
                        Field::new("c", DataType::Int64, false),
                    ])),
                    2_usize,
                    1_usize,
                )
            };

            let fast_mode = AggMode::CountOnly;
            let ref_mode = AggMode::General(vec![AggOp::CountStar]);

            // Test un-truncated + Top-5 by COUNT DESC + Top-5 by String ASC.
            for top_k in [
                None,
                Some(TopKSpec {
                    sort_col_idx: count_col_idx,
                    descending: true,
                    nulls_first: false,
                    limit: 5,
                }),
                Some(TopKSpec {
                    sort_col_idx: str_col_idx,
                    descending: false,
                    nulls_first: true,
                    limit: 5,
                }),
            ] {
                let mut w_fast = WorkerState::new(&shape, &fast_mode, 1, 1, &task_ctx, 0);
                w_fast
                    .ingest_batch(
                        VortexScanBatch::Vortex(struct_arr.clone()),
                        &shape,
                        &fast_mode,
                        &mut vctx,
                    )
                    .expect("fast ingest");
                w_fast.finish(&fast_mode).expect("fast finish");

                let mut w_ref = WorkerState::new(&shape, &ref_mode, 1, 1, &task_ctx, 1);
                w_ref
                    .ingest_batch(
                        VortexScanBatch::Arrow(arrow_batch.clone()),
                        &shape,
                        &ref_mode,
                        &mut vctx,
                    )
                    .expect("ref ingest");
                w_ref.finish(&ref_mode).expect("ref finish");

                let fast_batches: Vec<RecordBatch> = if let WorkerState::Str {
                    parts,
                    empty_str_shards,
                    ..
                } = w_fast
                {
                    assert!(!empty_str_shards.is_empty());
                    stream_phase2_str(
                        parts,
                        empty_str_shards,
                        Vec::new(),
                        shape.clone(),
                        fast_mode.clone(),
                        top_k,
                        Arc::clone(&out_schema),
                        Arc::clone(&task_ctx),
                        0,
                        BaselineMetrics::new(&metrics, 0),
                    )
                    .try_collect()
                    .await
                    .expect("fast p2")
                } else {
                    panic!("expected Str worker");
                };

                let ref_batches: Vec<RecordBatch> = if let WorkerState::Str {
                    parts,
                    empty_str_shards,
                    ..
                } = w_ref
                {
                    assert!(empty_str_shards.is_empty());
                    stream_phase2_str(
                        parts,
                        empty_str_shards,
                        Vec::new(),
                        shape.clone(),
                        ref_mode.clone(),
                        top_k,
                        Arc::clone(&out_schema),
                        Arc::clone(&task_ctx),
                        0,
                        BaselineMetrics::new(&metrics, 0),
                    )
                    .try_collect()
                    .await
                    .expect("ref p2")
                } else {
                    panic!("expected Str worker");
                };

                if top_k.is_none_or(|tk| tk.sort_col_idx == count_col_idx) {
                    assert_eq!(
                        canonical_sorted_rows(&fast_batches),
                        canonical_sorted_rows(&ref_batches),
                        "is_q18={is_q18} top_k={top_k:?}: mismatch between empty-str fast path and reference"
                    );
                } else {
                    let rows: usize = fast_batches.iter().map(RecordBatch::num_rows).sum();
                    assert_eq!(rows, 5);
                }
            }
        }

        assert!(
            EMPTY_STR_FAST_PATH_HITS.load(AtomicOrdering::Relaxed) > before_hits,
            "expected EMPTY_STR_FAST_PATH_HITS to increment"
        );

        // Case 2: All-empty strings with < K groups (e.g. 3 groups, LIMIT 10) and all-non-empty strings.
        let q16_shape = KeyShape::Int64Utf8View {
            i64_col: 0,
            str_col: 1,
            output_order: [KeySlot::Int64, KeySlot::Utf8],
        };
        let q16_schema = Arc::new(Schema::new(vec![
            Field::new("uid", DataType::Int64, true),
            Field::new("sp", DataType::Utf8View, true),
            Field::new("c", DataType::Int64, false),
        ]));
        for all_empty in [true, false] {
            let s_val = if all_empty { "" } else { "non_empty" };
            let b = RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    Field::new("uid", DataType::Int64, true),
                    Field::new("sp", DataType::Utf8View, true),
                ])),
                vec![
                    Arc::new(Int64Array::from(vec![1_i64, 1, 2, 2, 2, 3])),
                    Arc::new(StringViewArray::from(vec![Some(s_val); 6])),
                ],
            )
            .expect("edge batch");
            let mut w = WorkerState::new(&q16_shape, &AggMode::CountOnly, 1, 1, &task_ctx, 0);
            w.ingest_batch(
                VortexScanBatch::Arrow(b),
                &q16_shape,
                &AggMode::CountOnly,
                &mut vctx,
            )
            .expect("edge ingest");
            w.finish(&AggMode::CountOnly).expect("edge finish");
            let out: Vec<RecordBatch> = if let WorkerState::Str {
                parts,
                empty_str_shards,
                ..
            } = w
            {
                stream_phase2_str(
                    parts,
                    empty_str_shards,
                    Vec::new(),
                    q16_shape.clone(),
                    AggMode::CountOnly,
                    Some(TopKSpec {
                        sort_col_idx: 2,
                        descending: true,
                        nulls_first: false,
                        limit: 10,
                    }),
                    Arc::clone(&q16_schema),
                    Arc::clone(&task_ctx),
                    0,
                    BaselineMetrics::new(&metrics, 0),
                )
                .try_collect()
                .await
                .expect("edge p2")
            } else {
                panic!("expected Str worker");
            };
            let rows = canonical_sorted_rows(&out);
            assert_eq!(rows.len(), 3, "all_empty={all_empty}: expected 3 groups");
        }

        // Case 3: OOM MemoryReservation test on Q16 & Q18 empty-string fast path.
        for sql in [
            r#"SELECT "UserID", "SearchPhrase", COUNT(*) AS c FROM hits GROUP BY "UserID", "SearchPhrase" ORDER BY c DESC LIMIT 10"#,
            r#"SELECT "UserID", extract(minute FROM to_timestamp_seconds("EventTime")) AS m, "SearchPhrase", COUNT(*) AS c FROM hits GROUP BY "UserID", m, "SearchPhrase" ORDER BY c DESC LIMIT 10"#,
        ] {
            let oom_ctx = setup_hits_context(2, Some(128)).await;
            let logical = oom_ctx.state().create_logical_plan(sql).await.expect("log");
            let fused = fuse_vortex_aggregates(
                oom_ctx
                    .state()
                    .create_physical_plan(&logical)
                    .await
                    .expect("phys"),
            );
            let err = collect(fused, oom_ctx.task_ctx())
                .await
                .expect_err("expected OOM on Q16/Q18 empty-str fast path");
            assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
            assert_eq!(oom_ctx.runtime_env().memory_pool.reserved(), 0);
        }
    }

    /// Verifies 1-register consecutive-run deduplication parity against
    /// DataFusion on `Q04`, `Q08`, `Q09`, and `Q13` across sorted runs,
    /// alternating values, NULLs, and all-NULL groups.
    #[tokio::test]
    async fn vortex_agg_consecutive_run_dedup_q04_q08_q09_q13_parity_and_nulls() {
        use arrow::array::Int32Array;

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session = VortexSession::default();
        // Build 2 Vortex files with sorted runs of UserID, alternating values,
        // NULL UserIDs, NULL group keys, and an all-NULL-UserID group!
        let schema = Arc::new(Schema::new(vec![
            Field::new("RegionID", DataType::Int32, true),
            Field::new("UserID", DataType::Int64, true),
            Field::new("SearchPhrase", DataType::Utf8View, true),
            Field::new("IsRefresh", DataType::Int16, true),
        ]));
        let mut file_groups = Vec::with_capacity(2);
        for file_idx in 0..2_usize {
            let mut regions: Vec<Option<i32>> = Vec::new();
            let mut uids: Vec<Option<i64>> = Vec::new();
            let mut phrases: Vec<Option<&str>> = Vec::new();
            let mut refreshes: Vec<Option<i16>> = Vec::new();
            // Sorted runs of 5 identical (RegionID, UserID, SearchPhrase).
            for g in 0..40_i32 {
                let uid = i64::from(g / 2 + i32::try_from(file_idx).expect("f") * 10);
                for _ in 0..5 {
                    regions.push(Some(g % 7));
                    uids.push(Some(uid));
                    phrases.push(Some(if g % 4 == 0 {
                        ""
                    } else if g % 4 == 1 {
                        "alpha"
                    } else {
                        "long_search_phrase_for_q13_dedup"
                    }));
                    refreshes.push(Some(1));
                }
            }
            // Alternating values + NULL UserIDs + NULL group keys + all-NULL group (RegionID=999).
            for r in 0..20_i64 {
                regions.push(if r % 5 == 0 {
                    None
                } else if r % 5 == 1 {
                    Some(999)
                } else {
                    Some(1)
                });
                uids.push(if r % 5 == 1 || r % 3 == 0 {
                    None
                } else {
                    Some(500 + (r % 2))
                });
                phrases.push(if r % 5 == 0 {
                    None
                } else if r % 5 == 1 {
                    Some("all_null_uid_group")
                } else {
                    Some("alt_phrase")
                });
                refreshes.push(Some(2));
            }
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int32Array::from(regions)),
                    Arc::new(Int64Array::from(uids)),
                    Arc::new(StringViewArray::from(phrases)),
                    Arc::new(Int16Array::from(refreshes)),
                ],
            )
            .expect("batch");
            let pf = write_vortex_file(
                &session,
                &store,
                &format!("dedup_{file_idx}.vortex"),
                &batch,
            )
            .await;
            file_groups.push(FileGroup::new(vec![pf]));
        }

        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        let url = Url::parse("memory://vortex-dedup-test").expect("url");
        runtime.register_object_store(&url, store);
        let cfg = SessionConfig::new().with_target_partitions(2);
        let ctx = SessionContext::new_with_config_rt(cfg, runtime);
        let table = TestVortexTable {
            schema,
            object_store_url: ObjectStoreUrl::parse("memory://vortex-dedup-test")
                .expect("store url"),
            file_groups,
            session,
        };
        ctx.register_table("t", Arc::new(table))
            .expect("register t");

        let before = CONSECUTIVE_DISTINCT_DEDUP_HITS.load(AtomicOrdering::Relaxed);
        let queries = [
            ("Q04", r#"SELECT COUNT(DISTINCT "UserID") FROM t"#),
            (
                "Q08",
                r#"SELECT "RegionID", COUNT(DISTINCT "UserID") FROM t GROUP BY "RegionID""#,
            ),
            (
                "Q09",
                r#"SELECT "RegionID", COUNT(*), SUM("IsRefresh"), AVG("IsRefresh"), COUNT(DISTINCT "UserID") FROM t GROUP BY "RegionID""#,
            ),
            (
                "Q13",
                r#"SELECT "SearchPhrase", COUNT(*), COUNT(DISTINCT "UserID") FROM t GROUP BY "SearchPhrase""#,
            ),
        ];
        for (label, sql) in queries {
            let logical = ctx.state().create_logical_plan(sql).await.expect("log");
            let base = ctx
                .state()
                .create_physical_plan(&logical)
                .await
                .expect("base");
            let fused = fuse_vortex_aggregates(
                ctx.state()
                    .create_physical_plan(&logical)
                    .await
                    .expect("phys"),
            );
            assert!(
                displayable(fused.as_ref())
                    .indent(true)
                    .to_string()
                    .contains("VortexAggregateExec"),
                "{label}: expected VortexAggregateExec"
            );
            let base_out = collect(base, ctx.task_ctx()).await.expect("base exec");
            let fused_out = collect(fused, ctx.task_ctx()).await.expect("fused exec");
            assert_eq!(
                canonical_sorted_rows(&fused_out),
                canonical_sorted_rows(&base_out),
                "{label}: consecutive-run dedup parity mismatch"
            );
        }
        assert!(
            CONSECUTIVE_DISTINCT_DEDUP_HITS.load(AtomicOrdering::Relaxed) > before,
            "expected CONSECUTIVE_DISTINCT_DEDUP_HITS to increment"
        );
    }

    /// Verifies high-cardinality unshared `Dict(OnPair)` direct-to-part writes
    /// (`Q33`/`Q34`), L2 fallback on repeated shared dictionaries (`SearchPhrase`),
    /// exact parity against Arrow, and OOM reservation cleanup.
    #[tokio::test]
    async fn vortex_agg_high_card_dict_onpair_direct_part_parity_and_oom() {
        use vortex::array::arrays::DictArray;

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();
        let metrics = ExecutionPlanMetricsSet::new();

        // Build an 8,500-entry Dict(values = OnPair, codes = 12,000 rows) crossing
        // HIGH_CARD_DICT_DIRECT_THRESHOLD (8192), mixing inline, long, and NULL values.
        let dict_len = 8_500_usize;
        let dict_strs: Vec<Option<String>> = (0..dict_len)
            .map(|i| {
                if i == 0 {
                    None
                } else if i % 10 == 0 {
                    Some(format!("s{i}"))
                } else {
                    Some(format!(
                        "https://example.clickbench.test/path/segment/item_{i:06}"
                    ))
                }
            })
            .collect();
        let raw_dict_vals = VarBinViewArray::from_iter(
            dict_strs.iter().map(|o| o.as_deref()),
            DType::Utf8(Nullability::Nullable),
        );
        let onpair_dict_vals = vortex_onpair::onpair_compress(
            &raw_dict_vals.into_array(),
            vortex_onpair::Config::default(),
            &mut vctx,
        )
        .expect("onpair compress dict values");

        let num_rows = 12_000_usize;
        let codes: Vec<Option<u16>> = (0..num_rows)
            .map(|r| {
                if r % 97 == 0 {
                    None
                } else {
                    Some(u16::try_from(r % dict_len).expect("code fits in u16"))
                }
            })
            .collect();
        let dict_arr = DictArray::try_new(
            PrimitiveArray::from_option_iter(codes.clone()).into_array(),
            onpair_dict_vals,
        )
        .expect("dict over onpair")
        .into_array();
        let struct_arr = StructArray::try_new(
            ["url"].into(),
            vec![dict_arr],
            num_rows,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();

        // Build identical Arrow batch as ground-truth reference.
        let arrow_vals: Vec<Option<&str>> = codes
            .iter()
            .map(|opt_c| opt_c.and_then(|c| dict_strs[c as usize].as_deref()))
            .collect();
        let arrow_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "url",
                DataType::Utf8View,
                true,
            )])),
            vec![Arc::new(StringViewArray::from(arrow_vals))],
        )
        .expect("arrow batch");

        let shape = KeyShape::SingleUtf8View { col_idx: 0 };
        let mode = AggMode::CountOnly;
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8View, true),
            Field::new("c", DataType::Int64, false),
        ]));

        let before_direct = HIGH_CARD_DICT_DIRECT_PART_HITS.load(AtomicOrdering::Relaxed);
        let mut w_vortex = WorkerState::new(&shape, &mode, 4, 4, &task_ctx, 0);
        // First chunk (cache miss): unshared high-cardinality Dict(OnPair) writes directly to parts.
        w_vortex
            .ingest_batch(
                VortexScanBatch::Vortex(struct_arr.clone()),
                &shape,
                &mode,
                &mut vctx,
            )
            .expect("vortex ingest 1");
        let after_first = HIGH_CARD_DICT_DIRECT_PART_HITS.load(AtomicOrdering::Relaxed);
        assert!(
            after_first > before_direct,
            "expected HIGH_CARD_DICT_DIRECT_PART_HITS to fire on unshared 8500-entry Dict(OnPair)"
        );
        if let WorkerState::Str { l2_table, .. } = &w_vortex {
            assert_eq!(
                l2_table.len(),
                0,
                "first unshared high-card chunk must bypass l2_table and write directly to parts"
            );
        }
        // Second chunk sharing the exact same DictArray::values() Arc (cache hit):
        // must route through l2_table for cross-chunk deduplication, NOT direct-to-part!
        w_vortex
            .ingest_batch(
                VortexScanBatch::Vortex(struct_arr.clone()),
                &shape,
                &mode,
                &mut vctx,
            )
            .expect("vortex ingest 2");
        if let WorkerState::Str { l2_table, .. } = &w_vortex {
            assert!(
                l2_table.len() > 8_000,
                "repeated shared DictArray::values() must route through l2_table, not direct-to-part (l2_len={})",
                l2_table.len()
            );
        }
        w_vortex.finish(&mode).expect("vortex finish");

        let mut w_arrow = WorkerState::new(&shape, &mode, 4, 4, &task_ctx, 1);
        w_arrow
            .ingest_batch(
                VortexScanBatch::Arrow(arrow_batch.clone()),
                &shape,
                &mode,
                &mut vctx,
            )
            .expect("arrow ingest 1");
        w_arrow
            .ingest_batch(
                VortexScanBatch::Arrow(arrow_batch),
                &shape,
                &mode,
                &mut vctx,
            )
            .expect("arrow ingest 2");
        w_arrow.finish(&mode).expect("arrow finish");

        let mut vortex_out = Vec::new();
        if let WorkerState::Str {
            parts,
            empty_str_shards,
            ..
        } = w_vortex
        {
            for (p, part) in parts.into_iter().enumerate() {
                let bs: Vec<RecordBatch> = stream_phase2_str(
                    vec![part],
                    empty_str_shards
                        .is_empty()
                        .then(Vec::new)
                        .unwrap_or_default(),
                    Vec::new(),
                    shape.clone(),
                    mode.clone(),
                    None,
                    Arc::clone(&out_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("vortex p2");
                vortex_out.extend(bs);
            }
        }
        let mut arrow_out = Vec::new();
        if let WorkerState::Str { parts, .. } = w_arrow {
            for (p, part) in parts.into_iter().enumerate() {
                let bs: Vec<RecordBatch> = stream_phase2_str(
                    vec![part],
                    Vec::new(),
                    Vec::new(),
                    shape.clone(),
                    mode.clone(),
                    None,
                    Arc::clone(&out_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("arrow p2");
                arrow_out.extend(bs);
            }
        }
        assert_eq!(
            canonical_sorted_rows(&vortex_out),
            canonical_sorted_rows(&arrow_out)
        );

        // OOM MemoryReservation test on high-card Dict(OnPair) direct-to-part path.
        let oom_ctx = setup_hits_context(2, Some(128)).await;
        let mut w_oom = WorkerState::new(&shape, &mode, 4, 4, &oom_ctx.task_ctx(), 0);
        let err = w_oom
            .ingest_batch(
                VortexScanBatch::Vortex(struct_arr),
                &shape,
                &mode,
                &mut vctx,
            )
            .expect_err("expected ResourcesExhausted on tight 128-byte pool");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        drop(w_oom);
        assert_eq!(oom_ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// Verifies production `SingleInt32` fusion policy: `Q08`/`Q09` and filtered
    /// queries fuse to `VortexAggregateExec`, while unfiltered non-distinct `Q35`
    /// stays on DataFusion's `DirectRadix`.
    #[tokio::test]
    async fn vortex_agg_single_i32_fusion_policy_q08_q09_vs_q35() {
        let ctx = setup_hits_context(2, None).await;
        let cases = [
            (
                "Q08_distinct",
                r#"SELECT "ClientIP", COUNT(DISTINCT "UserID") FROM hits GROUP BY "ClientIP""#,
                true,
            ),
            (
                "Q09_distinct_multi",
                r#"SELECT "ClientIP", COUNT(DISTINCT "UserID"), SUM("IsRefresh") FROM hits GROUP BY "ClientIP""#,
                true,
            ),
            (
                "filtered_single_i32",
                r#"SELECT "ClientIP", COUNT(*) FROM hits WHERE "ClientIP" > 0 GROUP BY "ClientIP""#,
                true,
            ),
            (
                "Q35_unfiltered_non_distinct",
                r#"SELECT "ClientIP", COUNT(*) FROM hits GROUP BY "ClientIP""#,
                false,
            ),
        ];
        for (label, sql, expect_fused) in cases {
            let logical = ctx.state().create_logical_plan(sql).await.expect("log");
            let phys = ctx
                .state()
                .create_physical_plan(&logical)
                .await
                .expect("phys");
            let rewritten = fuse_vortex_aggregates(phys);
            let explain = displayable(rewritten.as_ref()).indent(true).to_string();
            assert_eq!(
                explain.contains("VortexAggregateExec"),
                expect_fused,
                "{label}: expected fused={expect_fused}:\n{explain}"
            );
        }
    }

    /// Verifies early `Q32` direct-scatter switch at 1,900 entries, deterministic
    /// empty-string fast-path routing on 100K `Q16` rows, and 5x scatter-volume
    /// reduction from 1-register consecutive-run dedup on 100K `Q08` rows.
    #[tokio::test]
    async fn vortex_agg_micro_timing_empty_str_split_and_consecutive_dedup() {
        use std::time::Instant;
        use vortex::array::arrays::DictArray;

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();

        // 1. Verify early Q32 direct-scatter trigger fires at ADAPTIVE_SCATTER_EARLY_ENTRIES (900).
        let q32_mode = AggMode::CountOnly;
        let mut shard = FixedPhase1Shard::new(&q32_mode);
        for i in 0_i32..1024 {
            let k0 = i64::from(i);
            let key = FixedKey::from_i64_i32(Some(k0), Some(i));
            shard.add_row(hash_i64_i32(k0, i, 0), key, &q32_mode, &[], 0);
        }
        assert!(
            matches!(shard, FixedPhase1Shard::Scattered { .. }),
            "expected FixedPhase1Shard to switch to Scattered at early threshold (900 entries in <= 1024 rows)"
        );

        // 2. Micro-timing proof: Q16 empty-string fast-path split (88% "" with sorted runs of 5)
        //    vs non-split general string table on 100K rows.
        let n = 100_000_usize;
        let dict_vals = VarBinViewArray::from_iter_str(
            std::iter::once("").chain((1..256).map(|_| "search_phrase_token")),
        )
        .into_array();
        let user_ids: Vec<i64> = (0..n)
            .map(|i| {
                i64::try_from(i / 5)
                    .expect("i fits in i64")
                    .wrapping_mul(1_000_003)
            })
            .collect();
        let codes: Vec<u16> = (0..n)
            .map(|i| {
                if i % 100 < 88 {
                    0
                } else {
                    u16::try_from(i % 255 + 1).expect("code fits in u16")
                }
            })
            .collect();
        let chunk = StructArray::try_new(
            ["uid", "sp"].into(),
            vec![
                PrimitiveArray::from_iter(user_ids.clone()).into_array(),
                DictArray::try_new(PrimitiveArray::from_iter(codes).into_array(), dict_vals)
                    .expect("dict")
                    .into_array(),
            ],
            n,
            Validity::NonNullable,
        )
        .expect("q16 struct")
        .into_array();
        let q16_shape = KeyShape::Int64Utf8View {
            i64_col: 0,
            str_col: 1,
            output_order: [KeySlot::Int64, KeySlot::Utf8],
        };

        let before_empty_hits = EMPTY_STR_FAST_PATH_HITS.load(AtomicOrdering::Relaxed);
        let t_split = Instant::now();
        let mut w_split = WorkerState::new(&q16_shape, &AggMode::CountOnly, 4, 4, &task_ctx, 0);
        w_split
            .ingest_batch(
                VortexScanBatch::Vortex(chunk.clone()),
                &q16_shape,
                &AggMode::CountOnly,
                &mut vctx,
            )
            .expect("split ingest");
        w_split.finish(&AggMode::CountOnly).expect("split finish");
        let split_elapsed = t_split.elapsed();
        let empty_hits_delta =
            EMPTY_STR_FAST_PATH_HITS.load(AtomicOrdering::Relaxed) - before_empty_hits;
        assert!(
            empty_hits_delta >= 88_000,
            "all 88% empty-string rows must bypass the string table via empty_str_shards (delta={empty_hits_delta})"
        );
        if let WorkerState::Str {
            parts,
            empty_str_shards,
            ..
        } = &w_split
        {
            let non_empty_entries: usize = parts.iter().map(|p| p.entries.len()).sum();
            assert!(
                non_empty_entries <= 12_000,
                "string parts must only hold the 12% non-empty rows, got {non_empty_entries}"
            );
            assert_eq!(empty_str_shards.len(), 4);
            let empty_total_rows: usize = empty_str_shards
                .iter()
                .map(|s| match s {
                    FixedPhase1Shard::Table { table, .. } => {
                        table.entries.iter().map(|e| e.count_or_acc_idx).sum()
                    }
                    FixedPhase1Shard::Scattered {
                        pre_table,
                        sub_rows,
                        ..
                    } => {
                        let pre: usize = pre_table.entries.iter().map(|e| e.count_or_acc_idx).sum();
                        let scat: usize = sub_rows
                            .iter()
                            .flat_map(|v| v.iter())
                            .map(|r| usize::from(r.count))
                            .sum();
                        pre + scat
                    }
                    FixedPhase1Shard::ScatteredI64 { .. } => 0,
                })
                .sum();
            assert_eq!(
                empty_total_rows, 88_000,
                "empty_str_shards must account for all 88,000 empty-string rows"
            );
        } else {
            panic!("expected Str worker");
        }

        let general_count = AggMode::General(vec![AggOp::CountStar]);
        let t_nosplit = Instant::now();
        let mut w_nosplit = WorkerState::new(&q16_shape, &general_count, 4, 4, &task_ctx, 1);
        w_nosplit
            .ingest_batch(
                VortexScanBatch::Vortex(chunk),
                &q16_shape,
                &general_count,
                &mut vctx,
            )
            .expect("nosplit ingest");
        w_nosplit.finish(&general_count).expect("nosplit finish");
        let nosplit_elapsed = t_nosplit.elapsed();
        eprintln!(
            "Q16 100K micro-timing: empty-str split={split_elapsed:?}, unsplit={nosplit_elapsed:?}"
        );

        // 3. Consecutive-run dedup volume proof on Q08-shaped sorted (RegionID, UserID) runs:
        //    100K rows with run length 5 -> <= 20K scattered pairs (5x reduction!).
        let region_dict_vals = PrimitiveArray::from_iter(0_i32..64).into_array();
        let region_codes: Vec<u16> = (0..n)
            .map(|i| u16::try_from((i / 5) % 64).expect("code"))
            .collect();
        let q08_chunk = StructArray::try_new(
            ["region", "uid"].into(),
            vec![
                DictArray::try_new(
                    PrimitiveArray::from_iter(region_codes).into_array(),
                    region_dict_vals,
                )
                .expect("region dict")
                .into_array(),
                PrimitiveArray::from_iter(user_ids).into_array(),
            ],
            n,
            Validity::NonNullable,
        )
        .expect("q08 struct")
        .into_array();
        let q08_shape = KeyShape::SingleInt32 { col_idx: 0 };
        let q08_mode = AggMode::General(vec![AggOp::CountDistinctI64 { col_idx: 1 }]);
        let mut w_q08 = WorkerState::new(&q08_shape, &q08_mode, 4, 4, &task_ctx, 0);
        w_q08
            .ingest_batch(
                VortexScanBatch::Vortex(q08_chunk),
                &q08_shape,
                &q08_mode,
                &mut vctx,
            )
            .expect("q08 ingest");
        if let WorkerState::Fixed {
            distinct_i32_parts, ..
        } = w_q08
        {
            let scattered: usize = distinct_i32_parts.iter().map(Vec::len).sum();
            assert_eq!(
                scattered,
                n / 5,
                "1-register consecutive-run dedup must collapse 100K sorted pairs to exactly 20K"
            );
        } else {
            panic!("expected Fixed worker");
        }
    }

    /// Proves that a `ChunkedArray` (and a non-zero `Slice` over it) wrapping
    /// two unshared `Dict(OnPair)` sub-chunks on `SingleUtf8View` (`Q33`)
    /// unwraps natively (`CHUNKED_STR_UNWRAP_HITS > 0`,
    /// `HIGH_CARD_DICT_DIRECT_PART_HITS >= 2`) with exact Arrow parity.
    #[tokio::test]
    async fn vortex_agg_chunked_dict_onpair_single_str_native_unwrap_and_parity() {
        use vortex::array::arrays::{ChunkedArray, DictArray};

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();
        let metrics = ExecutionPlanMetricsSet::new();

        let make_dict_chunk = |prefix: &str,
                               dict_len: usize,
                               num_rows: usize,
                               vctx: &mut ExecutionCtx|
         -> (VortexArrayRef, Vec<Option<String>>) {
            let dict_strs: Vec<Option<String>> = (0..dict_len)
                .map(|i| {
                    if i == 0 {
                        None
                    } else if i % 11 == 0 {
                        Some(format!("{prefix}{i}"))
                    } else {
                        Some(format!(
                            "https://chunked.clickbench.test/{prefix}/segment/{i:06}"
                        ))
                    }
                })
                .collect();
            let raw_vals = VarBinViewArray::from_iter(
                dict_strs.iter().map(|o| o.as_deref()),
                DType::Utf8(Nullability::Nullable),
            );
            let onpair_vals = vortex_onpair::onpair_compress(
                &raw_vals.into_array(),
                vortex_onpair::Config::default(),
                vctx,
            )
            .expect("onpair compress");
            let codes: Vec<Option<u16>> = (0..num_rows)
                .map(|r| {
                    if r % 89 == 0 {
                        None
                    } else {
                        Some(u16::try_from(r % dict_len).expect("code fits in u16"))
                    }
                })
                .collect();
            let arrow_rows: Vec<Option<String>> = codes
                .iter()
                .map(|opt_c| opt_c.and_then(|c| dict_strs[c as usize].clone()))
                .collect();
            let dict_arr = DictArray::try_new(
                PrimitiveArray::from_option_iter(codes).into_array(),
                onpair_vals,
            )
            .expect("dict over onpair")
            .into_array();
            (dict_arr, arrow_rows)
        };

        let (dict0, rows0) = make_dict_chunk("c0", 4_500, 5_000, &mut vctx);
        let (dict1, rows1) = make_dict_chunk("c1", 4_600, 5_500, &mut vctx);
        let chunked = ChunkedArray::try_new(vec![dict0, dict1], DType::Utf8(Nullability::Nullable))
            .expect("chunked dict")
            .into_array();

        let mut all_rows = rows0;
        all_rows.extend(rows1);

        // Slice across the chunk boundary with a non-zero offset to test
        // both `Slice(Chunked([Dict, Dict]))` and `Slice(Dict)` unwrapping.
        let slice_start = 137_usize;
        let slice_end = 10_211_usize;
        let sliced_col = chunked
            .slice(slice_start..slice_end)
            .expect("slice chunked");
        let sliced_len = slice_end - slice_start;
        let struct_arr = StructArray::try_new(
            ["url"].into(),
            vec![sliced_col],
            sliced_len,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();

        let arrow_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "url",
                DataType::Utf8View,
                true,
            )])),
            vec![Arc::new(StringViewArray::from(
                all_rows[slice_start..slice_end]
                    .iter()
                    .map(|o| o.as_deref())
                    .collect::<Vec<_>>(),
            ))],
        )
        .expect("arrow batch");

        let shape = KeyShape::SingleUtf8View { col_idx: 0 };
        let mode = AggMode::CountOnly;
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8View, true),
            Field::new("c", DataType::Int64, false),
        ]));

        let before_chunked = CHUNKED_STR_UNWRAP_HITS.load(AtomicOrdering::Relaxed);
        let before_direct = HIGH_CARD_DICT_DIRECT_PART_HITS.load(AtomicOrdering::Relaxed);

        let mut w_vortex = WorkerState::new(&shape, &mode, 4, 4, &task_ctx, 0);
        w_vortex
            .ingest_batch(
                VortexScanBatch::Vortex(struct_arr),
                &shape,
                &mode,
                &mut vctx,
            )
            .expect("vortex ingest");
        w_vortex.finish(&mode).expect("vortex finish");

        assert!(
            CHUNKED_STR_UNWRAP_HITS.load(AtomicOrdering::Relaxed) > before_chunked,
            "expected CHUNKED_STR_UNWRAP_HITS to increment on Slice(Chunked([Dict, Dict]))"
        );
        assert!(
            HIGH_CARD_DICT_DIRECT_PART_HITS.load(AtomicOrdering::Relaxed) >= before_direct + 2,
            "expected both unshared 4500+ Dict(OnPair) sub-chunks to hit direct-to-part"
        );

        let mut w_arrow = WorkerState::new(&shape, &mode, 4, 4, &task_ctx, 1);
        w_arrow
            .ingest_batch(
                VortexScanBatch::Arrow(arrow_batch),
                &shape,
                &mode,
                &mut vctx,
            )
            .expect("arrow ingest");
        w_arrow.finish(&mode).expect("arrow finish");

        let mut vortex_out = Vec::new();
        if let WorkerState::Str { parts, .. } = w_vortex {
            for (p, part) in parts.into_iter().enumerate() {
                let bs: Vec<RecordBatch> = stream_phase2_str(
                    vec![part],
                    Vec::new(),
                    Vec::new(),
                    shape.clone(),
                    mode.clone(),
                    None,
                    Arc::clone(&out_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("vortex p2");
                vortex_out.extend(bs);
            }
        }
        let mut arrow_out = Vec::new();
        if let WorkerState::Str { parts, .. } = w_arrow {
            for (p, part) in parts.into_iter().enumerate() {
                let bs: Vec<RecordBatch> = stream_phase2_str(
                    vec![part],
                    Vec::new(),
                    Vec::new(),
                    shape.clone(),
                    mode.clone(),
                    None,
                    Arc::clone(&out_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("arrow p2");
                arrow_out.extend(bs);
            }
        }
        assert_eq!(
            canonical_sorted_rows(&vortex_out),
            canonical_sorted_rows(&arrow_out),
            "Chunked Dict(OnPair) SingleUtf8View must match Arrow exactly"
        );
    }

    /// Proves that `ChunkedArray` wrapping two `Dict` sub-chunks (88% `""`) on
    /// `Int64Utf8View` (`Q16`) and `Int64Int32Utf8View` (`Q18`, including
    /// `TimestampSecondsMinuteFromInt64`, NULLs, and non-zero slice offsets)
    /// unwraps natively (`CHUNKED_STR_UNWRAP_HITS > 0`,
    /// `EMPTY_STR_FAST_PATH_HITS >= 88%`) with exact Arrow parity.
    #[tokio::test]
    async fn vortex_agg_chunked_dict_q16_q18_empty_str_and_direct_slice_parity() {
        use vortex::array::arrays::{ChunkedArray, DictArray};

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();
        let metrics = ExecutionPlanMetricsSet::new();

        let make_sp_dict = |n_rows: usize, seed: usize| -> (VortexArrayRef, Vec<Option<String>>) {
            let dict_strs: Vec<Option<String>> = (0..64_usize)
                .map(|i| {
                    if i == 0 {
                        Some(String::new())
                    } else if i == 1 {
                        None
                    } else {
                        Some(format!("phrase_{seed}_{i}"))
                    }
                })
                .collect();
            let vals = VarBinViewArray::from_iter(
                dict_strs.iter().map(|o| o.as_deref()),
                DType::Utf8(Nullability::Nullable),
            )
            .into_array();
            let codes: Vec<Option<u16>> = (0..n_rows)
                .map(|r| match (r % 100).cmp(&88) {
                    Ordering::Less => Some(0),
                    Ordering::Equal => None,
                    Ordering::Greater => {
                        Some(u16::try_from((r + seed) % 63 + 1).expect("code fits"))
                    }
                })
                .collect();
            let arrow_rows = codes
                .iter()
                .map(|opt_c| opt_c.and_then(|c| dict_strs[c as usize].clone()))
                .collect();
            let dict =
                DictArray::try_new(PrimitiveArray::from_option_iter(codes).into_array(), vals)
                    .expect("sp dict")
                    .into_array();
            (dict, arrow_rows)
        };

        let n0 = 4_000_usize;
        let n1 = 4_500_usize;
        let total = n0 + n1;
        let (sp0, mut sp_rows) = make_sp_dict(n0, 1);
        let (sp1, sp_rows1) = make_sp_dict(n1, 2);
        sp_rows.extend(sp_rows1);
        let chunked_sp = ChunkedArray::try_new(vec![sp0, sp1], DType::Utf8(Nullability::Nullable))
            .expect("chunked sp")
            .into_array();

        // Slice across the chunk boundary with a non-zero offset.
        let slice_start = 250_usize;
        let slice_end = total - 150;
        let sliced_len = slice_end - slice_start;
        let sliced_sp = chunked_sp
            .slice(slice_start..slice_end)
            .expect("slice chunked sp");

        // --- Q16 (non-null direct &[i64] slice) ---
        let uids_non_null: Vec<i64> = (0..sliced_len)
            .map(|r| i64::try_from((r / 4) % 900).expect("fits") * 1009)
            .collect();
        let q16_struct = StructArray::try_new(
            ["uid", "sp"].into(),
            vec![
                PrimitiveArray::from_iter(uids_non_null.clone()).into_array(),
                sliced_sp.clone(),
            ],
            sliced_len,
            Validity::NonNullable,
        )
        .expect("q16 struct")
        .into_array();
        let q16_arrow = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("uid", DataType::Int64, false),
                Field::new("sp", DataType::Utf8View, true),
            ])),
            vec![
                Arc::new(Int64Array::from(uids_non_null)),
                Arc::new(StringViewArray::from(
                    sp_rows[slice_start..slice_end]
                        .iter()
                        .map(|o| o.as_deref())
                        .collect::<Vec<_>>(),
                )),
            ],
        )
        .expect("q16 arrow");
        let q16_shape = KeyShape::Int64Utf8View {
            i64_col: 0,
            str_col: 1,
            output_order: [KeySlot::Int64, KeySlot::Utf8],
        };
        let q16_schema = Arc::new(Schema::new(vec![
            Field::new("uid", DataType::Int64, false),
            Field::new("sp", DataType::Utf8View, true),
            Field::new("c", DataType::Int64, false),
        ]));

        let before_chunked = CHUNKED_STR_UNWRAP_HITS.load(AtomicOrdering::Relaxed);
        let before_empty = EMPTY_STR_FAST_PATH_HITS.load(AtomicOrdering::Relaxed);
        let mut w_q16_v = WorkerState::new(&q16_shape, &AggMode::CountOnly, 4, 4, &task_ctx, 0);
        w_q16_v
            .ingest_batch(
                VortexScanBatch::Vortex(q16_struct),
                &q16_shape,
                &AggMode::CountOnly,
                &mut vctx,
            )
            .expect("q16 vortex");
        w_q16_v.finish(&AggMode::CountOnly).expect("q16 finish");
        let q16_empty_hits = EMPTY_STR_FAST_PATH_HITS.load(AtomicOrdering::Relaxed) - before_empty;
        assert!(
            CHUNKED_STR_UNWRAP_HITS.load(AtomicOrdering::Relaxed) > before_chunked,
            "Q16 must unwrap ChunkedArray natively"
        );
        assert!(
            q16_empty_hits * 100 >= (sliced_len as u64) * 87,
            "Q16 empty-str fast path must cover >= 88% rows, got {q16_empty_hits}/{sliced_len}"
        );

        let mut w_q16_a = WorkerState::new(&q16_shape, &AggMode::CountOnly, 4, 4, &task_ctx, 1);
        w_q16_a
            .ingest_batch(
                VortexScanBatch::Arrow(q16_arrow),
                &q16_shape,
                &AggMode::CountOnly,
                &mut vctx,
            )
            .expect("q16 arrow");
        w_q16_a.finish(&AggMode::CountOnly).expect("q16 a finish");

        let collect_str_worker = |worker: WorkerState, shape: KeyShape, schema: SchemaRef| {
            let task_ctx = Arc::clone(&task_ctx);
            let metrics = metrics.clone();
            async move {
                let mut out = Vec::new();
                if let WorkerState::Str {
                    parts,
                    empty_str_shards,
                    ..
                } = worker
                {
                    let mut empty_iter = empty_str_shards.into_iter();
                    for (p, part) in parts.into_iter().enumerate() {
                        let es = empty_iter.next().into_iter().collect();
                        let bs: Vec<RecordBatch> = stream_phase2_str(
                            vec![part],
                            es,
                            Vec::new(),
                            shape.clone(),
                            AggMode::CountOnly,
                            None,
                            Arc::clone(&schema),
                            Arc::clone(&task_ctx),
                            p,
                            BaselineMetrics::new(&metrics, p),
                        )
                        .try_collect()
                        .await
                        .expect("p2");
                        out.extend(bs);
                    }
                }
                out
            }
        };

        let q16_v_out =
            collect_str_worker(w_q16_v, q16_shape.clone(), Arc::clone(&q16_schema)).await;
        let q16_a_out = collect_str_worker(w_q16_a, q16_shape, q16_schema).await;
        assert_eq!(
            canonical_sorted_rows(&q16_v_out),
            canonical_sorted_rows(&q16_a_out),
            "Q16 Chunked Dict must match Arrow exactly"
        );

        // --- Q18: both non-null TimestampSecondsMinuteFromInt64 direct slice AND nullable fallback ---
        for nullable_keys in [false, true] {
            let uids: Vec<Option<i64>> = (0..sliced_len)
                .map(|r| {
                    if nullable_keys && r % 37 == 0 {
                        None
                    } else {
                        Some(i64::try_from((r / 3) % 700).expect("fits") * 17)
                    }
                })
                .collect();
            let event_times: Vec<Option<i64>> = (0..sliced_len)
                .map(|r| {
                    if nullable_keys && r % 41 == 0 {
                        None
                    } else {
                        Some(1_372_636_800_i64 + i64::try_from(r * 13).expect("fits"))
                    }
                })
                .collect();
            let uid_vortex = if nullable_keys {
                PrimitiveArray::from_option_iter(uids.clone()).into_array()
            } else {
                PrimitiveArray::from_iter(uids.iter().map(|v| v.expect("non-null"))).into_array()
            };
            let et_vortex = if nullable_keys {
                PrimitiveArray::from_option_iter(event_times.clone()).into_array()
            } else {
                PrimitiveArray::from_iter(event_times.iter().map(|v| v.expect("non-null")))
                    .into_array()
            };
            let q18_struct = StructArray::try_new(
                ["uid", "et", "sp"].into(),
                vec![uid_vortex, et_vortex, sliced_sp.clone()],
                sliced_len,
                Validity::NonNullable,
            )
            .expect("q18 struct")
            .into_array();
            let q18_arrow = RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    Field::new("uid", DataType::Int64, nullable_keys),
                    Field::new("et", DataType::Int64, nullable_keys),
                    Field::new("sp", DataType::Utf8View, true),
                ])),
                vec![
                    Arc::new(Int64Array::from(uids)),
                    Arc::new(Int64Array::from(event_times)),
                    Arc::new(StringViewArray::from(
                        sp_rows[slice_start..slice_end]
                            .iter()
                            .map(|o| o.as_deref())
                            .collect::<Vec<_>>(),
                    )),
                ],
            )
            .expect("q18 arrow");
            let q18_shape = KeyShape::Int64Int32Utf8View {
                i64_col: 0,
                i32_src: Int32KeySource::TimestampSecondsMinuteFromInt64(1),
                str_col: 2,
                output_order: [KeySlot::Int64, KeySlot::Int32, KeySlot::Utf8],
            };
            let q18_schema = Arc::new(Schema::new(vec![
                Field::new("uid", DataType::Int64, true),
                Field::new("m", DataType::Int32, true),
                Field::new("sp", DataType::Utf8View, true),
                Field::new("c", DataType::Int64, false),
            ]));

            let before_c = CHUNKED_STR_UNWRAP_HITS.load(AtomicOrdering::Relaxed);
            let before_e = EMPTY_STR_FAST_PATH_HITS.load(AtomicOrdering::Relaxed);
            let mut w_v = WorkerState::new(&q18_shape, &AggMode::CountOnly, 4, 4, &task_ctx, 0);
            w_v.ingest_batch(
                VortexScanBatch::Vortex(q18_struct),
                &q18_shape,
                &AggMode::CountOnly,
                &mut vctx,
            )
            .expect("q18 vortex");
            w_v.finish(&AggMode::CountOnly).expect("q18 v finish");
            assert!(
                CHUNKED_STR_UNWRAP_HITS.load(AtomicOrdering::Relaxed) > before_c,
                "Q18 must unwrap ChunkedArray natively (nullable_keys={nullable_keys})"
            );
            let q18_e = EMPTY_STR_FAST_PATH_HITS.load(AtomicOrdering::Relaxed) - before_e;
            assert!(
                q18_e * 100 >= (sliced_len as u64) * 87,
                "Q18 empty-str fast path must cover >= 88% rows (nullable_keys={nullable_keys}, hits={q18_e}/{sliced_len})"
            );

            let mut w_a = WorkerState::new(&q18_shape, &AggMode::CountOnly, 4, 4, &task_ctx, 1);
            w_a.ingest_batch(
                VortexScanBatch::Arrow(q18_arrow),
                &q18_shape,
                &AggMode::CountOnly,
                &mut vctx,
            )
            .expect("q18 arrow");
            w_a.finish(&AggMode::CountOnly).expect("q18 a finish");

            let v_out = collect_str_worker(w_v, q18_shape.clone(), Arc::clone(&q18_schema)).await;
            let a_out = collect_str_worker(w_a, q18_shape, q18_schema).await;
            assert_eq!(
                canonical_sorted_rows(&v_out),
                canonical_sorted_rows(&a_out),
                "Q18 Chunked Dict must match Arrow exactly (nullable_keys={nullable_keys})"
            );
        }
    }

    /// Proves that the early adaptive scatter threshold triggers at `<= 1024`
    /// rows (`>= 900` distinct entries) for low-dedup shards while staying in
    /// `Table` mode for small repeating cycles (e.g. 200-key cycles) and
    /// high-dedup shards, with exact Phase 2 merge parity.
    #[tokio::test]
    async fn vortex_agg_early_scatter_at_1024_rows_and_parity() {
        let mode = AggMode::CountOnly;

        // 1. Low-dedup (900 distinct in 900 rows <= 1024) switches immediately on add_count_run.
        let mut run_shard = FixedPhase1Shard::new(&mode);
        for i in 0_i64..900 {
            let key = FixedKey::from_i64(Some(i));
            run_shard.add_count_run(hash_opt_i64(Some(i)), key, 1, &mode);
        }
        assert!(
            matches!(run_shard, FixedPhase1Shard::Scattered { .. }),
            "add_count_run must trigger early scatter at 900 entries in <= 1024 rows"
        );

        // 2. SingleInt64 compact scatter also triggers at 900 entries in <= 1024 rows.
        let mut i64_shard = FixedPhase1Shard::new(&mode);
        for i in 0_i64..900 {
            i64_shard.add_row_single_i64_non_null(hash_opt_i64(Some(i)), i, &mode);
        }
        assert!(
            matches!(i64_shard, FixedPhase1Shard::ScatteredI64 { .. }),
            "add_row_single_i64_non_null must trigger early ScatteredI64 at 900 entries"
        );

        // 3. Small repeating 200-key cycle (even with 200 unique in the first 200 rows)
        //    and high-dedup 900-key shard (900 distinct over 2700 rows > 1024) stay in Table mode.
        let mut cycle_shard = FixedPhase1Shard::new(&mode);
        for r in 0_i64..2_000 {
            let k = r % 200;
            let key = FixedKey::from_i64(Some(k));
            cycle_shard.add_row(hash_opt_i64(Some(k)), key, &mode, &[], 0);
        }
        assert!(
            matches!(cycle_shard, FixedPhase1Shard::Table { .. }),
            "small 200-key repeating cycle must remain in Table mode"
        );
        let mut dedup_shard = FixedPhase1Shard::new(&mode);
        for r in 0_i64..2_700 {
            let k = r / 3;
            let key = FixedKey::from_i64(Some(k));
            dedup_shard.add_row(hash_opt_i64(Some(k)), key, &mode, &[], 0);
        }
        assert!(
            matches!(dedup_shard, FixedPhase1Shard::Table { .. }),
            "high-dedup shard (900 entries in 2700 rows) must remain in Table mode"
        );

        // 4. End-to-end Phase 1 + Phase 2 exact parity across the early scatter boundary.
        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();
        let metrics = ExecutionPlanMetricsSet::new();

        let n = 6_000_usize;
        let k0s: Vec<i64> = (0..n)
            .map(|i| i64::try_from(i % 4_500).expect("fits"))
            .collect();
        let k1s: Vec<i32> = (0..n)
            .map(|i| i32::try_from(i % 997).expect("fits"))
            .collect();
        let struct_arr = StructArray::try_new(
            ["k0", "k1"].into(),
            vec![
                PrimitiveArray::from_iter(k0s.clone()).into_array(),
                PrimitiveArray::from_iter(k1s.clone()).into_array(),
            ],
            n,
            Validity::NonNullable,
        )
        .expect("fixed struct")
        .into_array();
        let arrow_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("k0", DataType::Int64, false),
                Field::new("k1", DataType::Int32, false),
            ])),
            vec![
                Arc::new(Int64Array::from(k0s)),
                Arc::new(Int32Array::from(k1s)),
            ],
        )
        .expect("fixed arrow");
        let shape = KeyShape::Int64Int32 {
            i64_col: 0,
            i32_src: Int32KeySource::Column(1),
            output_order: [KeySlot::Int64, KeySlot::Int32],
        };
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("k0", DataType::Int64, false),
            Field::new("k1", DataType::Int32, false),
            Field::new("c", DataType::Int64, false),
        ]));

        let mut w_v = WorkerState::new(&shape, &mode, 4, 4, &task_ctx, 0);
        w_v.ingest_batch(
            VortexScanBatch::Vortex(struct_arr),
            &shape,
            &mode,
            &mut vctx,
        )
        .expect("vortex ingest");
        w_v.finish(&mode).expect("vortex finish");
        let mut w_a = WorkerState::new(&shape, &mode, 4, 4, &task_ctx, 1);
        w_a.ingest_batch(
            VortexScanBatch::Arrow(arrow_batch),
            &shape,
            &mode,
            &mut vctx,
        )
        .expect("arrow ingest");
        w_a.finish(&mode).expect("arrow finish");

        let mut v_out = Vec::new();
        if let WorkerState::Fixed { shards, .. } = w_v {
            assert!(
                shards
                    .iter()
                    .any(|s| matches!(s, FixedPhase1Shard::Scattered { .. })),
                "expected at least one partition shard to trigger early scatter"
            );
            for (p, shard) in shards.into_iter().enumerate() {
                let bs: Vec<RecordBatch> = stream_phase2_fixed(
                    vec![shard],
                    Vec::new(),
                    shape.clone(),
                    mode.clone(),
                    None,
                    Arc::clone(&out_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("vortex p2");
                v_out.extend(bs);
            }
        }
        let mut a_out = Vec::new();
        if let WorkerState::Fixed { shards, .. } = w_a {
            for (p, shard) in shards.into_iter().enumerate() {
                let bs: Vec<RecordBatch> = stream_phase2_fixed(
                    vec![shard],
                    Vec::new(),
                    shape.clone(),
                    mode.clone(),
                    None,
                    Arc::clone(&out_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("arrow p2");
                a_out.extend(bs);
            }
        }
        assert_eq!(
            canonical_sorted_rows(&v_out),
            canonical_sorted_rows(&a_out),
            "early scatter at 200/256 must match Arrow exactly"
        );
    }

    /// Verifies streaming bounded-heap Top-K selection directly from
    /// [`Int64Int32CountTable::top_k_count_entries`] and
    /// [`Int64Int32CountSumAvgTable::top_k_count_entries`] as well as
    /// `select_top_k_fixed` under `AggMode::General` sorting on `CountStar`
    /// across descending, ascending, boundary ties, `< k` groups, and `k = 0`.
    #[test]
    fn vortex_agg_unit_streaming_topk_heap_parity() {
        type TopKRow = (i64, i32, u64);
        // Build a dataset with distinct counts, boundary ties, and outliers.
        let cases: &[(&str, Vec<TopKRow>)] = &[
            ("empty", vec![]),
            ("fewer_than_k", vec![(1, 10, 5), (2, 20, 2), (3, 30, 8)]),
            (
                "all_ties",
                (0_i32..200).map(|i| (i64::from(i), i, 1)).collect(),
            ),
            (
                "boundary_ties_and_outliers",
                (0_i32..500)
                    .map(|i| {
                        let count = if i % 100 == 0 {
                            50
                        } else if i % 17 == 0 {
                            10
                        } else if i % 5 == 0 {
                            3
                        } else {
                            1
                        };
                        (i64::from(i).wrapping_mul(1_000_003), i % 97, count)
                    })
                    .collect(),
            ),
        ];

        for (label, rows) in cases {
            let mut count_tbl = Int64Int32CountTable::new();
            let mut q32_tbl = Int64Int32CountSumAvgTable::new();
            for &(k0, k1, cnt) in rows {
                let key = FixedKey::from_i64_i32(Some(k0), Some(k1));
                let h = hash_i64_i32(k0, k1, 0);
                count_tbl.insert_count(h, key, cnt);
                for r in 0..cnt {
                    let v0 = i32::try_from(r % 2).expect("fits");
                    let v1 = 1000 + k1;
                    assert!(
                        q32_tbl.try_insert_row(h, k0, k1, v0, v1),
                        "non-null row under u32::MAX must insert into 32-byte Q32 table"
                    );
                }
            }

            let mut drained_counts = Vec::new();
            count_tbl.drain_to_entries(&mut drained_counts);
            let mut drained_q32_entries = Vec::new();
            let mut drained_q32_accs = Vec::new();
            q32_tbl.drain_to_entries(&mut drained_q32_entries, &mut drained_q32_accs);

            let key_shape = KeyShape::Int64Int32 {
                i64_col: 0,
                i32_src: Int32KeySource::Column(1),
                output_order: [KeySlot::Int64, KeySlot::Int32],
            };
            let q32_mode = AggMode::General(vec![
                AggOp::CountStar,
                AggOp::Sum {
                    col_idx: 2,
                    input_type: IntInputType::Int16,
                },
                AggOp::Avg {
                    col_idx: 3,
                    input_type: IntInputType::Int16,
                },
            ]);

            for &limit in &[0_usize, 1, 5, 10, 25] {
                for &descending in &[true, false] {
                    // Expected multiset of counts from full drain + exact sort.
                    let mut expected_counts: Vec<usize> =
                        drained_counts.iter().map(|e| e.count_or_acc_idx).collect();
                    if descending {
                        expected_counts.sort_unstable_by(|a, b| b.cmp(a));
                    } else {
                        expected_counts.sort_unstable();
                    }
                    expected_counts.truncate(limit);

                    // 1. Int64Int32CountTable::top_k_count_entries
                    let mut got_count_entries = Vec::new();
                    count_tbl.top_k_count_entries(limit, descending, &mut got_count_entries);
                    let mut got_counts: Vec<usize> = got_count_entries
                        .iter()
                        .map(|e| e.count_or_acc_idx)
                        .collect();
                    if descending {
                        got_counts.sort_unstable_by(|a, b| b.cmp(a));
                    } else {
                        got_counts.sort_unstable();
                    }
                    assert_eq!(
                        got_counts, expected_counts,
                        "Int64Int32CountTable::top_k_count_entries mismatch ({label}, limit={limit}, desc={descending})"
                    );

                    // 2. Int64Int32CountSumAvgTable::top_k_count_entries
                    let mut got_q32_entries = Vec::new();
                    let mut got_q32_accs = Vec::new();
                    q32_tbl.top_k_count_entries(
                        limit,
                        descending,
                        &mut got_q32_entries,
                        &mut got_q32_accs,
                    );
                    let mut got_q32_counts: Vec<usize> = got_q32_entries
                        .iter()
                        .map(|e| {
                            usize::try_from(got_q32_accs[e.count_or_acc_idx].val)
                                .expect("count fits")
                        })
                        .collect();
                    if descending {
                        got_q32_counts.sort_unstable_by(|a, b| b.cmp(a));
                    } else {
                        got_q32_counts.sort_unstable();
                    }
                    assert_eq!(
                        got_q32_counts, expected_counts,
                        "Int64Int32CountSumAvgTable::top_k_count_entries mismatch ({label}, limit={limit}, desc={descending})"
                    );

                    // 3. select_top_k_fixed under AggMode::General sorting on CountStar
                    let tk = TopKSpec {
                        sort_col_idx: 2,
                        descending,
                        nulls_first: false,
                        limit,
                    };
                    let sel_idx = select_top_k_fixed(
                        &drained_q32_entries,
                        &drained_q32_accs,
                        &key_shape,
                        &q32_mode,
                        tk,
                    );
                    let mut sel_counts: Vec<usize> = sel_idx
                        .iter()
                        .map(|&i| {
                            let base = drained_q32_entries[i].count_or_acc_idx;
                            usize::try_from(drained_q32_accs[base].val).expect("count fits")
                        })
                        .collect();
                    if descending {
                        sel_counts.sort_unstable_by(|a, b| b.cmp(a));
                    } else {
                        sel_counts.sort_unstable();
                    }
                    assert_eq!(
                        sel_counts, expected_counts,
                        "select_top_k_fixed(General CountStar) mismatch ({label}, limit={limit}, desc={descending})"
                    );
                }
            }
        }
    }

    /// Verifies `Q16`/`Q18` scatter triggers: `add_count_run` with RLE runs of
    /// `count = 5` switches at `ADAPTIVE_SCATTER_EARLY_ENTRIES` (`900`),
    /// medium-dedup shards switch at `ADAPTIVE_SCATTER_HARD_CAP` (`8192`), and
    /// low-cardinality shards stay in `Table` mode.
    #[test]
    fn vortex_agg_unit_scatter_triggers_rle_and_hard_cap() {
        let mode = AggMode::CountOnly;

        // 1. Q16/Q18 RLE runs (count = 5 per call): must switch at 900 distinct keys.
        let mut rle_shard = FixedPhase1Shard::new(&mode);
        for i in 0_i64..1000 {
            let key = FixedKey::from_i64(Some(i));
            rle_shard.add_count_run(hash_opt_i64(Some(i)), key, 5, &mode);
        }
        assert!(
            matches!(rle_shard, FixedPhase1Shard::Scattered { .. }),
            "add_count_run with count=5 must switch to Scattered at ADAPTIVE_SCATTER_EARLY_ENTRIES"
        );

        // 2. Medium-dedup shard (3x repeats per key = 33% unique): skips 900 and 4096,
        //    must switch unconditionally at ADAPTIVE_SCATTER_HARD_CAP (8192).
        let mut med_shard = FixedPhase1Shard::new(&mode);
        for i in 0_i64..9000 {
            let key = FixedKey::from_i64(Some(i));
            let h = hash_opt_i64(Some(i));
            for _ in 0..3 {
                med_shard.add_row(h, key, &mode, &[], 0);
            }
        }
        assert!(
            matches!(med_shard, FixedPhase1Shard::Scattered { .. }),
            "medium-dedup shard must switch to Scattered at ADAPTIVE_SCATTER_HARD_CAP"
        );

        // 3. Low-cardinality shard (2000 distinct keys x 10 repeats): stays in Table mode.
        let mut low_shard = FixedPhase1Shard::new(&mode);
        for i in 0_i64..2000 {
            let key = FixedKey::from_i64(Some(i));
            let h = hash_opt_i64(Some(i));
            for rep in 0..10 {
                low_shard.add_row(h, key, &mode, &[], rep);
            }
        }
        assert!(
            matches!(low_shard, FixedPhase1Shard::Table { .. }),
            "low-cardinality shard (2000 distinct keys) must stay in Table mode"
        );

        // 4. Heavily deduplicated shard (8500 distinct keys x 5 repeats = 42,500 rows, >= 4x dedup):
        //    must stay in bounded Table mode despite crossing ADAPTIVE_SCATTER_HARD_CAP.
        let mut heavy_dedup_shard = FixedPhase1Shard::new(&mode);
        for i in 0_i64..8500 {
            let key = FixedKey::from_i64(Some(i));
            let h = hash_opt_i64(Some(i));
            for rep in 0..5 {
                heavy_dedup_shard.add_row(h, key, &mode, &[], rep);
            }
        }
        assert!(
            matches!(heavy_dedup_shard, FixedPhase1Shard::Table { .. }),
            "heavily deduplicated shard (>= 4x dedup) must stay in Table mode"
        );
    }

    /// Verifies `Q32` (`(WatchID: i64, ClientIP: i32)` + `COUNT(*), SUM(i16), AVG(i16)`)
    /// hits the non-null fast path (`Q32_NON_NULL_FAST_PATH_HITS`) when
    /// `IsRefresh` is `Constant` and `ResolutionWidth` is `Dict`, matches Arrow
    /// parity across the 1-hop `Int64Int32CountSumAvgTable` Phase 2 Top-K path,
    /// enforces `MemoryReservation` OOM under a 1 KiB pool, and safely falls
    /// back without panicking when `SUM`/`AVG` inputs are `Int64` `Constant`/`Dict`.
    #[tokio::test]
    async fn vortex_agg_q32_dict_const_non_null_fast_path_and_1hop_phase2_parity() {
        use arrow::array::{Int16Array, Int32Array, Int64Array};
        use datafusion::execution::memory_pool::GreedyMemoryPool;
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::prelude::SessionConfig;
        use vortex::array::arrays::{ConstantArray, DictArray};
        use vortex::scalar::Scalar;

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();

        let n = 12_000_usize;
        // 5,500 distinct (WatchID, ClientIP) keys so Phase 1 crosses scatter threshold
        // and exercises the 1-hop Int64Int32CountSumAvgTable Phase 2 path.
        let watch_ids: Vec<i64> = (0..n)
            .map(|i| {
                let g = if i < 20 { 0 } else { i % 5_500 };
                i64::try_from(g).expect("fits").wrapping_mul(1_000_003)
            })
            .collect();
        let client_ips: Vec<i32> = (0..n)
            .map(|i| {
                let g = if i < 20 { 0 } else { i % 5_500 };
                i32::try_from(g % 10_000).expect("fits")
            })
            .collect();
        let is_refresh_vals: Vec<i16> = vec![1_i16; n];
        let res_dict_vals: Vec<i16> = vec![1024, 1280, 1366, 1440, 1920, 2560];
        let res_codes: Vec<u16> = (0..n)
            .map(|i| u16::try_from(i % res_dict_vals.len()).expect("fits"))
            .collect();
        let res_expanded: Vec<i16> = res_codes
            .iter()
            .map(|&c| res_dict_vals[usize::from(c)])
            .collect();

        // Vortex chunk: IsRefresh = Constant(1i16), ResolutionWidth = Dict(i16)
        let vortex_chunk = StructArray::try_new(
            ["WatchID", "ClientIP", "IsRefresh", "ResolutionWidth"].into(),
            vec![
                PrimitiveArray::from_iter(watch_ids.clone()).into_array(),
                PrimitiveArray::from_iter(client_ips.clone()).into_array(),
                ConstantArray::new(Scalar::from(1_i16), n).into_array(),
                DictArray::try_new(
                    PrimitiveArray::from_iter(res_codes).into_array(),
                    PrimitiveArray::from_iter(res_dict_vals).into_array(),
                )
                .expect("res dict")
                .into_array(),
            ],
            n,
            Validity::NonNullable,
        )
        .expect("q32 vortex struct")
        .into_array();

        let arrow_schema = Arc::new(Schema::new(vec![
            Field::new("WatchID", DataType::Int64, false),
            Field::new("ClientIP", DataType::Int32, false),
            Field::new("IsRefresh", DataType::Int16, false),
            Field::new("ResolutionWidth", DataType::Int16, false),
        ]));
        let arrow_batch = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![
                Arc::new(Int64Array::from(watch_ids)),
                Arc::new(Int32Array::from(client_ips)),
                Arc::new(Int16Array::from(is_refresh_vals)),
                Arc::new(Int16Array::from(res_expanded)),
            ],
        )
        .expect("arrow batch");

        let shape = KeyShape::Int64Int32 {
            i64_col: 0,
            i32_src: Int32KeySource::Column(1),
            output_order: [KeySlot::Int64, KeySlot::Int32],
        };
        let mode = AggMode::General(vec![
            AggOp::CountStar,
            AggOp::Sum {
                col_idx: 2,
                input_type: IntInputType::Int16,
            },
            AggOp::Avg {
                col_idx: 3,
                input_type: IntInputType::Int16,
            },
        ]);
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("WatchID", DataType::Int64, true),
            Field::new("ClientIP", DataType::Int32, true),
            Field::new("c", DataType::Int64, false),
            Field::new("s", DataType::Int64, true),
            Field::new("a", DataType::Float64, true),
        ]));

        let before_hits = Q32_NON_NULL_FAST_PATH_HITS.load(AtomicOrdering::Relaxed);
        let mut w_v = WorkerState::new(&shape, &mode, 2, 1, &task_ctx, 0);
        w_v.ingest_batch(
            VortexScanBatch::Vortex(vortex_chunk.clone()),
            &shape,
            &mode,
            &mut vctx,
        )
        .expect("vortex ingest");
        w_v.finish(&mode).expect("vortex finish");
        let after_hits = Q32_NON_NULL_FAST_PATH_HITS.load(AtomicOrdering::Relaxed);
        assert!(
            after_hits >= before_hits + n as u64,
            "Q32 Constant+Dict agg cols must hit Q32_NON_NULL_FAST_PATH_HITS (delta={})",
            after_hits - before_hits
        );

        let mut w_a = WorkerState::new(&shape, &mode, 2, 1, &task_ctx, 1);
        w_a.ingest_batch(
            VortexScanBatch::Arrow(arrow_batch),
            &shape,
            &mode,
            &mut vctx,
        )
        .expect("arrow ingest");
        w_a.finish(&mode).expect("arrow finish");

        let metrics = ExecutionPlanMetricsSet::new();
        let top_k = Some(TopKSpec {
            sort_col_idx: 2,
            descending: true,
            nulls_first: false,
            limit: 10,
        });

        let mut v_out = Vec::new();
        if let WorkerState::Fixed { shards, .. } = w_v {
            assert!(
                shards
                    .iter()
                    .any(|s| matches!(s, FixedPhase1Shard::Scattered { .. })),
                "Q32 12K-row test must enter Scattered mode to exercise 1-hop Phase 2"
            );
            for (p, shard) in shards.into_iter().enumerate() {
                let bs: Vec<RecordBatch> = stream_phase2_fixed(
                    vec![shard],
                    Vec::new(),
                    shape.clone(),
                    mode.clone(),
                    top_k,
                    Arc::clone(&out_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("vortex q32 p2");
                v_out.extend(bs);
            }
        }
        let mut a_out = Vec::new();
        if let WorkerState::Fixed { shards, .. } = w_a {
            for (p, shard) in shards.into_iter().enumerate() {
                let bs: Vec<RecordBatch> = stream_phase2_fixed(
                    vec![shard],
                    Vec::new(),
                    shape.clone(),
                    mode.clone(),
                    top_k,
                    Arc::clone(&out_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("arrow q32 p2");
                a_out.extend(bs);
            }
        }
        assert_eq!(
            canonical_sorted_rows(&v_out),
            canonical_sorted_rows(&a_out),
            "Q32 Vortex (Constant+Dict) 1-hop Phase 2 Top-K must match Arrow exactly"
        );

        // OOM MemoryReservation test on the 1-hop Int64Int32CountSumAvgTable Phase 2 path.
        let mut w_oom = WorkerState::new(&shape, &mode, 1, 1, &task_ctx, 2);
        w_oom
            .ingest_batch(
                VortexScanBatch::Vortex(vortex_chunk),
                &shape,
                &mode,
                &mut vctx,
            )
            .expect("oom ingest");
        w_oom.finish(&mode).expect("oom finish");
        let tiny_rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::new(GreedyMemoryPool::new(1024)))
            .build_arc()
            .expect("tiny runtime");
        let tiny_ctx = SessionContext::new_with_config_rt(SessionConfig::new(), tiny_rt).task_ctx();
        if let WorkerState::Fixed { shards, .. } = w_oom {
            let res: DataFusionResult<Vec<RecordBatch>> = stream_phase2_fixed(
                shards,
                Vec::new(),
                shape,
                mode,
                top_k,
                out_schema,
                tiny_ctx,
                0,
                BaselineMetrics::new(&metrics, 0),
            )
            .try_collect()
            .await;
            assert!(
                res.is_err(),
                "expected ResourcesExhausted OOM on 1-hop Q32 Phase 2 table under 1 KiB pool"
            );
        }

        // Regression test: Int64 Constant + Dict aggregate inputs (values fit in i32,
        // so ScatterVals allocates I64) must NOT enter add_row_q32_non_null and must
        // match Arrow parity after scattering without panicking.
        let res_dict_i64: Vec<i64> = vec![1024, 1280, 1366, 1440, 1920, 2560];
        let res_codes_i64: Vec<u16> = (0..n)
            .map(|i| u16::try_from(i % res_dict_i64.len()).expect("fits"))
            .collect();
        let res_expanded_i64: Vec<i64> = res_codes_i64
            .iter()
            .map(|&c| res_dict_i64[usize::from(c)])
            .collect();
        let watch_ids_i64: Vec<i64> = (0..n)
            .map(|i| {
                i64::try_from(i % 5_500)
                    .expect("fits")
                    .wrapping_mul(1_000_003)
            })
            .collect();
        let client_ips_i64: Vec<i32> = (0..n)
            .map(|i| i32::try_from((i % 5_500) % 10_000).expect("fits"))
            .collect();
        let vortex_i64_chunk = StructArray::try_new(
            ["WatchID", "ClientIP", "SumI64", "AvgI64"].into(),
            vec![
                PrimitiveArray::from_iter(watch_ids_i64.clone()).into_array(),
                PrimitiveArray::from_iter(client_ips_i64.clone()).into_array(),
                ConstantArray::new(Scalar::from(1_i64), n).into_array(),
                DictArray::try_new(
                    PrimitiveArray::from_iter(res_codes_i64).into_array(),
                    PrimitiveArray::from_iter(res_dict_i64).into_array(),
                )
                .expect("i64 dict")
                .into_array(),
            ],
            n,
            Validity::NonNullable,
        )
        .expect("i64 agg struct")
        .into_array();
        let arrow_i64_schema = Arc::new(Schema::new(vec![
            Field::new("WatchID", DataType::Int64, false),
            Field::new("ClientIP", DataType::Int32, false),
            Field::new("SumI64", DataType::Int64, false),
            Field::new("AvgI64", DataType::Int64, false),
        ]));
        let arrow_i64_batch = RecordBatch::try_new(
            arrow_i64_schema,
            vec![
                Arc::new(Int64Array::from(watch_ids_i64)),
                Arc::new(Int32Array::from(client_ips_i64)),
                Arc::new(Int64Array::from(vec![1_i64; n])),
                Arc::new(Int64Array::from(res_expanded_i64)),
            ],
        )
        .expect("arrow i64 batch");
        let i64_mode = AggMode::General(vec![
            AggOp::CountStar,
            AggOp::Sum {
                col_idx: 2,
                input_type: IntInputType::Int64,
            },
            AggOp::Avg {
                col_idx: 3,
                input_type: IntInputType::Int64,
            },
        ]);
        let shape_i64 = KeyShape::Int64Int32 {
            i64_col: 0,
            i32_src: Int32KeySource::Column(1),
            output_order: [KeySlot::Int64, KeySlot::Int32],
        };
        let out_schema_i64 = Arc::new(Schema::new(vec![
            Field::new("WatchID", DataType::Int64, true),
            Field::new("ClientIP", DataType::Int32, true),
            Field::new("c", DataType::Int64, false),
            Field::new("s", DataType::Int64, true),
            Field::new("a", DataType::Float64, true),
        ]));
        let mut w_v64 = WorkerState::new(&shape_i64, &i64_mode, 2, 1, &task_ctx, 3);
        w_v64
            .ingest_batch(
                VortexScanBatch::Vortex(vortex_i64_chunk),
                &shape_i64,
                &i64_mode,
                &mut vctx,
            )
            .expect("vortex i64 ingest");
        w_v64.finish(&i64_mode).expect("vortex i64 finish");
        let mut w_a64 = WorkerState::new(&shape_i64, &i64_mode, 2, 1, &task_ctx, 4);
        w_a64
            .ingest_batch(
                VortexScanBatch::Arrow(arrow_i64_batch),
                &shape_i64,
                &i64_mode,
                &mut vctx,
            )
            .expect("arrow i64 ingest");
        w_a64.finish(&i64_mode).expect("arrow i64 finish");
        let mut v64_out = Vec::new();
        if let WorkerState::Fixed { shards, .. } = w_v64 {
            assert!(
                shards
                    .iter()
                    .any(|s| matches!(s, FixedPhase1Shard::Scattered { .. })),
                "Int64 Constant+Dict agg regression must exercise Scattered I64 path"
            );
            for (p, shard) in shards.into_iter().enumerate() {
                let bs: Vec<RecordBatch> = stream_phase2_fixed(
                    vec![shard],
                    Vec::new(),
                    shape_i64.clone(),
                    i64_mode.clone(),
                    top_k,
                    Arc::clone(&out_schema_i64),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("vortex i64 p2");
                v64_out.extend(bs);
            }
        }
        let mut a64_out = Vec::new();
        if let WorkerState::Fixed { shards, .. } = w_a64 {
            for (p, shard) in shards.into_iter().enumerate() {
                let bs: Vec<RecordBatch> = stream_phase2_fixed(
                    vec![shard],
                    Vec::new(),
                    shape_i64.clone(),
                    i64_mode.clone(),
                    top_k,
                    Arc::clone(&out_schema_i64),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("arrow i64 p2");
                a64_out.extend(bs);
            }
        }
        assert_eq!(
            canonical_sorted_rows(&v64_out),
            canonical_sorted_rows(&a64_out),
            "Int64 Constant+Dict agg inputs must match Arrow parity after scattering"
        );
    }

    /// Verifies the packed 32-byte [`Int64Int32CountSumAvgSlot`] fast path and
    /// its automatic fallbacks:
    /// 1. `Dict`-encoded `ClientIP` hits `Q32_NON_NULL_FAST_PATH_HITS` and
    ///    matches Arrow parity across 1-hop Phase 2.
    /// 2. `u32::MAX` count overflow returns `false` from `try_insert_row` /
    ///    `try_merge_slots` and falls back seamlessly in `stream_phase2_fixed`
    ///    with exact `u64` counts.
    /// 3. Nullable keys and nullable `SUM`/`AVG` inputs in `Scattered` shards
    ///    fall back cleanly in `stream_phase2_fixed` and match Arrow parity.
    #[tokio::test]
    async fn vortex_agg_q32_packed_32b_slot_dict_key_overflow_and_nullable_fallback() {
        use arrow::array::{Float64Array, Int16Array, Int32Array, Int64Array};
        use vortex::array::arrays::{ConstantArray, DictArray};
        use vortex::scalar::Scalar;

        assert_eq!(size_of::<Int64Int32CountSumAvgSlot>(), 32);

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();
        let metrics = ExecutionPlanMetricsSet::new();

        let shape = KeyShape::Int64Int32 {
            i64_col: 0,
            i32_src: Int32KeySource::Column(1),
            output_order: [KeySlot::Int64, KeySlot::Int32],
        };
        let mode = AggMode::General(vec![
            AggOp::CountStar,
            AggOp::Sum {
                col_idx: 2,
                input_type: IntInputType::Int16,
            },
            AggOp::Avg {
                col_idx: 3,
                input_type: IntInputType::Int16,
            },
        ]);
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("WatchID", DataType::Int64, true),
            Field::new("ClientIP", DataType::Int32, true),
            Field::new("c", DataType::Int64, false),
            Field::new("s", DataType::Int64, true),
            Field::new("a", DataType::Float64, true),
        ]));

        // 1. Dict-encoded ClientIP must hit Q32_NON_NULL_FAST_PATH_HITS.
        let n = 6_000_usize;
        let watch_ids: Vec<i64> = (0..n)
            .map(|i| i64::try_from(i % 2_500).expect("fits").wrapping_mul(997))
            .collect();
        let ip_dict_vals: Vec<i32> = vec![10_001, 10_002, 10_003, 10_004, 10_005];
        let ip_codes: Vec<u16> = (0..n)
            .map(|i| u16::try_from(i % ip_dict_vals.len()).expect("fits"))
            .collect();
        let ip_expanded: Vec<i32> = ip_codes
            .iter()
            .map(|&c| ip_dict_vals[usize::from(c)])
            .collect();
        let res_vals: Vec<i16> = (0..n)
            .map(|i| i16::try_from(800 + (i % 4) * 200).expect("fits"))
            .collect();

        let dict_ip_chunk = StructArray::try_new(
            ["WatchID", "ClientIP", "IsRefresh", "ResolutionWidth"].into(),
            vec![
                PrimitiveArray::from_iter(watch_ids.clone()).into_array(),
                DictArray::try_new(
                    PrimitiveArray::from_iter(ip_codes).into_array(),
                    PrimitiveArray::from_iter(ip_dict_vals).into_array(),
                )
                .expect("ip dict")
                .into_array(),
                ConstantArray::new(Scalar::from(1_i16), n).into_array(),
                PrimitiveArray::from_iter(res_vals.clone()).into_array(),
            ],
            n,
            Validity::NonNullable,
        )
        .expect("dict ip chunk")
        .into_array();

        let before_hits = Q32_NON_NULL_FAST_PATH_HITS.load(AtomicOrdering::Relaxed);
        let mut w_dict = WorkerState::new(&shape, &mode, 1, 1, &task_ctx, 0);
        w_dict
            .ingest_batch(
                VortexScanBatch::Vortex(dict_ip_chunk),
                &shape,
                &mode,
                &mut vctx,
            )
            .expect("dict ip ingest");
        w_dict.finish(&mode).expect("dict ip finish");
        let after_hits = Q32_NON_NULL_FAST_PATH_HITS.load(AtomicOrdering::Relaxed);
        assert!(
            after_hits >= before_hits + n as u64,
            "Dict ClientIP must hit Q32_NON_NULL_FAST_PATH_HITS (delta={})",
            after_hits - before_hits
        );

        let arrow_dict_schema = Arc::new(Schema::new(vec![
            Field::new("WatchID", DataType::Int64, false),
            Field::new("ClientIP", DataType::Int32, false),
            Field::new("IsRefresh", DataType::Int16, false),
            Field::new("ResolutionWidth", DataType::Int16, false),
        ]));
        let arrow_dict_batch = RecordBatch::try_new(
            arrow_dict_schema,
            vec![
                Arc::new(Int64Array::from(watch_ids)),
                Arc::new(Int32Array::from(ip_expanded)),
                Arc::new(Int16Array::from(vec![1_i16; n])),
                Arc::new(Int16Array::from(res_vals)),
            ],
        )
        .expect("arrow dict batch");
        let mut w_arrow_dict = WorkerState::new(&shape, &mode, 1, 1, &task_ctx, 1);
        w_arrow_dict
            .ingest_batch(
                VortexScanBatch::Arrow(arrow_dict_batch),
                &shape,
                &mode,
                &mut vctx,
            )
            .expect("arrow dict ingest");
        w_arrow_dict.finish(&mode).expect("arrow dict finish");

        let top_k = Some(TopKSpec {
            sort_col_idx: 2,
            descending: true,
            nulls_first: false,
            limit: 10,
        });
        let (v_dict_out, a_dict_out) = match (w_dict, w_arrow_dict) {
            (WorkerState::Fixed { shards: vs, .. }, WorkerState::Fixed { shards: as_, .. }) => {
                let vb: Vec<RecordBatch> = stream_phase2_fixed(
                    vs,
                    Vec::new(),
                    shape.clone(),
                    mode.clone(),
                    top_k,
                    Arc::clone(&out_schema),
                    Arc::clone(&task_ctx),
                    0,
                    BaselineMetrics::new(&metrics, 0),
                )
                .try_collect()
                .await
                .expect("vortex dict ip p2");
                let ab: Vec<RecordBatch> = stream_phase2_fixed(
                    as_,
                    Vec::new(),
                    shape.clone(),
                    mode.clone(),
                    top_k,
                    Arc::clone(&out_schema),
                    Arc::clone(&task_ctx),
                    1,
                    BaselineMetrics::new(&metrics, 1),
                )
                .try_collect()
                .await
                .expect("arrow dict ip p2");
                (vb, ab)
            }
            _ => unreachable!("expected Fixed worker state"),
        };
        assert_eq!(
            canonical_sorted_rows(&v_dict_out),
            canonical_sorted_rows(&a_dict_out),
            "Dict ClientIP 32-byte 1-hop Phase 2 Top-K must match Arrow"
        );

        // 2. Unit & Phase 2 u32::MAX overflow fallback.
        let mut tbl = Int64Int32CountSumAvgTable::new();
        let k_ovf = FixedKey::from_i64_i32(Some(42), Some(7));
        let h_ovf = hash_i64_i32(42, 7, 0);
        let max_u32 = u64::from(u32::MAX);
        assert!(
            tbl.try_merge_slots(
                h_ovf,
                k_ovf,
                AccSlot {
                    val: max_u32,
                    count: 0,
                },
                AccSlot {
                    val: max_u32,
                    count: max_u32,
                },
                AccSlot {
                    val: (max_u32 as f64).to_bits(),
                    count: max_u32,
                },
            ),
            "exact u32::MAX count must fit in 32-byte slot"
        );
        assert!(
            !tbl.try_insert_row(h_ovf, 42, 7, 1, 1),
            "incrementing past u32::MAX must return false for fallback"
        );
        assert!(
            !tbl.try_merge_slots(
                h_ovf,
                k_ovf,
                AccSlot {
                    val: max_u32 + 1,
                    count: 0,
                },
                AccSlot {
                    val: max_u32 + 1,
                    count: max_u32 + 1,
                },
                AccSlot {
                    val: ((max_u32 + 1) as f64).to_bits(),
                    count: max_u32 + 1,
                },
            ),
            "merging count > u32::MAX must return false for fallback"
        );

        // End-to-end stream_phase2_fixed overflow fallback with a `Scattered` shard
        // (`any_scattered == true`) so the packed 32-byte table genuinely enters,
        // accumulates a companion key `k_keep` in the same sub-bucket, overflows on
        // `k_ovf` (`u32::MAX + 5`), replays all rows in that sub-bucket into
        // `FixedHashTable`, and still processes `k_other` in another sub-bucket.
        let sb_ovf = hash_to_sub_bucket(h_ovf);
        let (keep_k0, keep_k1) = (1_i64..10_000)
            .map(|k| (k, 11_i32))
            .find(|&(k0, k1)| k0 != 42 && hash_to_sub_bucket(hash_i64_i32(k0, k1, 0)) == sb_ovf)
            .expect("find companion key in same sub-bucket");
        let h_keep = hash_i64_i32(keep_k0, keep_k1, 0);
        let k_keep = FixedKey::from_i64_i32(Some(keep_k0), Some(keep_k1));

        let (other_k0, other_k1) = (1_i64..10_000)
            .map(|k| (k, 22_i32))
            .find(|&(k0, k1)| hash_to_sub_bucket(hash_i64_i32(k0, k1, 0)) != sb_ovf)
            .expect("find key in different sub-bucket");
        let h_other = hash_i64_i32(other_k0, other_k1, 0);
        let sb_other = hash_to_sub_bucket(h_other);

        let mut pre = FixedHashTable::new(&mode);
        let idx_keep = pre.get_or_insert(h_keep, k_keep, true);
        let base_keep = pre.entries[idx_keep].count_or_acc_idx;
        pre.acc_slots[base_keep] = AccSlot { val: 3, count: 0 };
        pre.acc_slots[base_keep + 1] = AccSlot { val: 30, count: 3 };
        pre.acc_slots[base_keep + 2] = AccSlot {
            val: 60.0_f64.to_bits(),
            count: 3,
        };
        let idx_ovf = pre.get_or_insert(h_ovf, k_ovf, true);
        let base_ovf = pre.entries[idx_ovf].count_or_acc_idx;
        pre.acc_slots[base_ovf] = AccSlot {
            val: max_u32,
            count: 0,
        };
        pre.acc_slots[base_ovf + 1] = AccSlot {
            val: max_u32,
            count: max_u32,
        };
        pre.acc_slots[base_ovf + 2] = AccSlot {
            val: ((max_u32 as f64) * 2.0).to_bits(),
            count: max_u32,
        };

        let mut sub_rows: Vec<Vec<FixedScatterRow>> =
            (0..FIXED_SUB_BUCKETS).map(|_| Vec::new()).collect();
        let mut sub_vals: Vec<Vec<i32>> = (0..FIXED_SUB_BUCKETS).map(|_| Vec::new()).collect();
        // 2 scattered rows for k_keep BEFORE overflow, then 5 scattered rows for k_ovf
        // (first one overflows u32::MAX -> triggers replay of pre_table + sub_rows[sb_ovf]).
        for _ in 0..2 {
            sub_rows[sb_ovf].push(FixedScatterRow {
                hash: h_keep,
                k0: keep_k0,
                k1: keep_k1,
                count: 1,
                null_bits: 0,
            });
            sub_vals[sb_ovf].extend_from_slice(&[5, 20]);
        }
        for _ in 0..5 {
            sub_rows[sb_ovf].push(FixedScatterRow {
                hash: h_ovf,
                k0: 42,
                k1: 7,
                count: 1,
                null_bits: 0,
            });
            sub_vals[sb_ovf].extend_from_slice(&[1, 2]);
        }
        for _ in 0..2 {
            sub_rows[sb_other].push(FixedScatterRow {
                hash: h_other,
                k0: other_k0,
                k1: other_k1,
                count: 1,
                null_bits: 0,
            });
            sub_vals[sb_other].extend_from_slice(&[7, 14]);
        }

        let ovf_batches: Vec<RecordBatch> = stream_phase2_fixed(
            vec![FixedPhase1Shard::Scattered {
                pre_table: Box::new(pre),
                sub_rows,
                sub_vals: ScatterVals::I32 {
                    sub_vals,
                    stride: 2,
                },
            }],
            Vec::new(),
            shape.clone(),
            mode.clone(),
            None,
            Arc::clone(&out_schema),
            Arc::clone(&task_ctx),
            2,
            BaselineMetrics::new(&metrics, 2),
        )
        .try_collect()
        .await
        .expect("overflow fallback p2");

        let mut got_ovf: std::collections::HashMap<(i64, i32), (i64, i64, f64)> =
            std::collections::HashMap::new();
        for b in &ovf_batches {
            let k0_arr = b
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("k0");
            let k1_arr = b
                .column(1)
                .as_any()
                .downcast_ref::<Int32Array>()
                .expect("k1");
            let c_arr = b
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("count");
            let s_arr = b
                .column(3)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sum");
            let a_arr = b
                .column(4)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("avg");
            for r in 0..b.num_rows() {
                got_ovf.insert(
                    (k0_arr.value(r), k1_arr.value(r)),
                    (c_arr.value(r), s_arr.value(r), a_arr.value(r)),
                );
            }
        }
        assert_eq!(
            got_ovf.len(),
            3,
            "expected exactly 3 groups across sub-buckets"
        );
        let expected_c = i64::try_from(max_u32 + 5).expect("fits i64");
        let (ovf_c, ovf_s, ovf_a) = got_ovf[&(42, 7)];
        assert_eq!(ovf_c, expected_c);
        assert_eq!(ovf_s, expected_c);
        assert!((ovf_a - 2.0).abs() < 1e-9, "expected avg=2.0, got {ovf_a}");
        let (keep_c, keep_s, keep_a) = got_ovf[&(keep_k0, keep_k1)];
        assert_eq!(keep_c, 5);
        assert_eq!(keep_s, 40);
        assert!(
            (keep_a - 20.0).abs() < 1e-9,
            "expected avg=20.0, got {keep_a}"
        );
        let (other_c, other_s, other_a) = got_ovf[&(other_k0, other_k1)];
        assert_eq!(other_c, 2);
        assert_eq!(other_s, 14);
        assert!(
            (other_a - 14.0).abs() < 1e-9,
            "expected avg=14.0, got {other_a}"
        );

        // 3. Nullable keys + nullable SUM/AVG inputs in Scattered shards must fall back cleanly.
        let n_null = 12_000_usize;
        let null_watch: Vec<Option<i64>> = (0..n_null)
            .map(|i| {
                if i % 500 == 0 {
                    None
                } else {
                    Some(i64::try_from(i % 5_500).expect("fits"))
                }
            })
            .collect();
        let null_ip: Vec<Option<i32>> = (0..n_null)
            .map(|i| {
                if i % 700 == 0 {
                    None
                } else {
                    Some(i32::try_from((i % 5_500) % 1000).expect("fits"))
                }
            })
            .collect();
        let null_refresh: Vec<Option<i16>> = (0..n_null)
            .map(|i| if i % 3 == 0 { None } else { Some(1) })
            .collect();
        let null_res: Vec<Option<i16>> = (0..n_null)
            .map(|i| if i % 4 == 0 { None } else { Some(1920) })
            .collect();
        let nullable_schema = Arc::new(Schema::new(vec![
            Field::new("WatchID", DataType::Int64, true),
            Field::new("ClientIP", DataType::Int32, true),
            Field::new("IsRefresh", DataType::Int16, true),
            Field::new("ResolutionWidth", DataType::Int16, true),
        ]));
        let nullable_batch = RecordBatch::try_new(
            nullable_schema,
            vec![
                Arc::new(Int64Array::from(null_watch)),
                Arc::new(Int32Array::from(null_ip)),
                Arc::new(Int16Array::from(null_refresh)),
                Arc::new(Int16Array::from(null_res)),
            ],
        )
        .expect("nullable batch");

        let mut w_null = WorkerState::new(&shape, &mode, 1, 1, &task_ctx, 3);
        w_null
            .ingest_batch(
                VortexScanBatch::Arrow(nullable_batch.clone()),
                &shape,
                &mode,
                &mut vctx,
            )
            .expect("nullable ingest");
        w_null.finish(&mode).expect("nullable finish");

        // Reference via DataFusion SQL over the same RecordBatch.
        let ref_ctx = SessionContext::new();
        ref_ctx
            .register_batch("hits", nullable_batch)
            .expect("register nullable");
        let ref_batches = ref_ctx
            .sql(r#"SELECT "WatchID", "ClientIP", COUNT(*) AS c, SUM("IsRefresh") AS s, AVG("ResolutionWidth") AS a FROM hits GROUP BY "WatchID", "ClientIP""#)
            .await
            .expect("sql")
            .collect()
            .await
            .expect("collect");

        let null_out = match w_null {
            WorkerState::Fixed { shards, .. } => {
                assert!(
                    shards
                        .iter()
                        .any(|s| matches!(s, FixedPhase1Shard::Scattered { .. })),
                    "nullable Q32 test must enter Scattered mode to exercise Phase 2 fallback"
                );
                stream_phase2_fixed(
                    shards,
                    Vec::new(),
                    shape,
                    mode,
                    None,
                    out_schema,
                    task_ctx,
                    3,
                    BaselineMetrics::new(&metrics, 3),
                )
                .try_collect::<Vec<RecordBatch>>()
                .await
                .expect("nullable fallback p2")
            }
            _ => unreachable!("expected Fixed worker state"),
        };
        assert_eq!(
            canonical_sorted_rows(&null_out),
            canonical_sorted_rows(&ref_batches),
            "nullable Q32 Phase 2 fallback must match DataFusion SQL reference exactly"
        );
    }
}
