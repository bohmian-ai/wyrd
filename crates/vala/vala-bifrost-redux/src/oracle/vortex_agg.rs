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
use vortex::array::arrays::dict::DictArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{Constant, Dict, PrimitiveArray, StructArray, VarBinViewArray};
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

/// Maximum unique entries retained in each Phase 1 worker's single L2-resident
/// string pre-aggregation table (~512 KB) before flushing to the `P` output
/// partition buffers.
const PHASE1_STR_L2_FLUSH_ENTRIES: usize = 16_384;

/// Lookahead distance (in slots) for AMAC software prefetching in Phase 2
/// hash-table merge loops.
const PREFETCH_LOOKAHEAD: usize = 16;

/// Deterministic 64-bit seed shared across all Phase 1 workers'
/// [`LocalByteHasher`] instances so identical byte keys always route to the
/// same output partition.
const BYTE_HASHER_SEED: u64 = 0x517c_c1b7_2722_0a95;

/// Fixed sentinel hash representing a SQL `NULL` string key.
const STR_NULL_HASH: u64 = 0x243f_6a88_85a3_08d3;

/// Whether `fuse_vortex_aggregates` fuses unfiltered single-key (`SingleInt64`,
/// unfiltered `SingleUtf8View`), global (`Empty`), and `DISTINCT`
/// (`AggMode::Empty`) aggregates alongside composite and filtered
/// `SingleUtf8View` shapes.
const FUSE_SINGLE_KEY_AND_GLOBAL: bool = false;

/// Minimum worker memory delta (1 MiB) before [`WorkerState::sync_memory`]
/// updates the shared [`MemoryReservation`], eliminating per-chunk
/// `FairSpillPool` mutex contention across workers.
const MEMORY_SYNC_GRANULARITY: usize = 1024 * 1024;

/// Maximum inline byte length for compact string keys (`<= 12` bytes stored
/// inline without touching the byte arena).
const INLINE_STR_MAX: usize = 12;

/// Sentinel length value denoting SQL `NULL` in [`LocalStrKey`] and
/// [`MergedStrKey`].
const STR_NULL_LEN: u32 = u32::MAX;

/// Maximum number of decoded string dictionaries retained in each Phase 1
/// worker's MRU [`DictValuesCache`] for shared `vortex.shared` dictionaries.
const DICT_VALUES_CACHE_CAP: usize = 4;

/// Test-only counter tracking Phase 2 invocations of the dedicated 1-hop
/// [`SingleI64Table`] stream path.
#[cfg(test)]
static SINGLE_I64_ONE_HOP_PHASE2_CALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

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

/// Supported grouping key shapes for Wave 11a fused Vortex aggregation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum KeyShape {
    /// Global aggregate with no grouping keys (`GROUP BY ()`).
    Empty,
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
            Self::SingleInt64 { .. } | Self::SingleUtf8View { .. } => 1,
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
/// both the low bucket bits and the top 7 H2 tag bits inside every Phase 2
/// sub-bucket.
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
///
/// Uses a stack-allocated 512-byte buffer for sequences up to 256 tokens (zero
/// heap allocation on the hot path) and falls back to the reusable `scratch`
/// buffer for longer sequences.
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
/// of `hash`, disjoint from `hash_to_partition` (top bits `58..63`).
#[inline]
fn hash_to_sub_bucket(hash: u64) -> usize {
    let mask = (FIXED_SUB_BUCKETS - 1) as u64;
    usize::try_from((hash >> 50) & mask).unwrap_or(0)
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

    /// Constructs an inline [`LocalStrKey`] for `bytes` of length
    /// `<= INLINE_STR_MAX` without touching any arena.
    ///
    /// # Panics
    ///
    /// Panics if `bytes.len() > INLINE_STR_MAX`.
    #[inline]
    fn from_inline_bytes(bytes: &[u8]) -> Self {
        debug_assert!(bytes.len() <= INLINE_STR_MAX);
        let len = bytes.len();
        let mut data = [0_u8; INLINE_STR_MAX];
        data[..len].copy_from_slice(bytes);
        Self {
            len: u32::try_from(len).expect("inline string length fits in u32"),
            data,
        }
    }

    /// Returns `Some(offset)` into the shard's byte arena if this key is
    /// arena-backed (`len > INLINE_STR_MAX` and not `NULL`), or `None` for
    /// inline / `NULL` keys.
    #[inline]
    fn arena_offset(self) -> Option<usize> {
        if self.len == STR_NULL_LEN || (self.len as usize) <= INLINE_STR_MAX {
            None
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
            usize::try_from(offset_u64).ok()
        }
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
        }
    }

    /// Merges another partial accumulator slot of the same [`AggOp`] into `self`.
    #[inline]
    fn merge(&mut self, op: AggOp, other: Self) {
        match op {
            AggOp::CountStar => {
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

    /// Evaluates this slot as an optional `i64` (`CountStar` / `Sum`).
    #[inline]
    const fn finalize_i64(self, op: AggOp) -> Option<i64> {
        match op {
            AggOp::CountStar => Some(self.val.cast_signed()),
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

/// Decoded integer column over a single Vortex chunk or Arrow `RecordBatch`,
/// borrowing native buffers zero-copy without full-column `.to_vec()` copies.
enum DecodedIntCol<'a> {
    /// Constant value across all rows in the chunk (`O(1)`).
    Constant(Option<i64>),
    /// Dictionary-encoded integers (`O(|dict|)` values + codes).
    Dict {
        values: Vec<Option<i64>>,
        codes: Vec<Option<u32>>,
    },
    /// Native Vortex `PrimitiveArray` (`Int16`, `Int32`, or `Int64`) with
    /// materialized validity [`Mask`] and zero value-buffer copy.
    VortexPrimitive {
        array: PrimitiveArray,
        validity: Mask,
    },
    /// Borrowed Arrow `Int16Array` (`VortexScanBatch::Arrow` fallback).
    ArrowInt16(&'a Int16Array),
    /// Borrowed Arrow `Int32Array` (`VortexScanBatch::Arrow` fallback).
    ArrowInt32(&'a Int32Array),
    /// Borrowed Arrow `Int64Array` (`VortexScanBatch::Arrow` fallback).
    ArrowInt64(&'a Int64Array),
}

impl DecodedIntCol<'_> {
    /// Returns the optional `i64` value at `row`.
    #[inline]
    fn get_i64(&self, row: usize) -> Option<i64> {
        match self {
            Self::Constant(v) => *v,
            Self::Dict { values, codes } => codes[row].and_then(|c| values[c as usize]),
            Self::VortexPrimitive { array, validity } => {
                if !validity.value(row) {
                    return None;
                }
                match array.ptype() {
                    PType::I16 => Some(i64::from(array.as_slice::<i16>()[row])),
                    PType::I32 => Some(i64::from(array.as_slice::<i32>()[row])),
                    PType::I64 => Some(array.as_slice::<i64>()[row]),
                    _ => None,
                }
            }
            Self::ArrowInt16(arr) => (!arr.is_null(row)).then(|| i64::from(arr.value(row))),
            Self::ArrowInt32(arr) => (!arr.is_null(row)).then(|| i64::from(arr.value(row))),
            Self::ArrowInt64(arr) => (!arr.is_null(row)).then(|| arr.value(row)),
        }
    }

    /// Returns a zero-copy non-null `&[i16]` slice when this column is flat
    /// `Int16` with zero nulls.
    #[inline]
    fn as_non_null_i16_slice(&self) -> Option<&[i16]> {
        match self {
            Self::VortexPrimitive { array, validity }
                if validity.all_true() && array.ptype() == PType::I16 =>
            {
                Some(array.as_slice::<i16>())
            }
            Self::ArrowInt16(arr) if arr.null_count() == 0 => Some(arr.values().as_ref()),
            _ => None,
        }
    }

    /// Returns a zero-copy non-null `&[i32]` slice when this column is flat
    /// `Int32` with zero nulls.
    #[inline]
    fn as_non_null_i32_slice(&self) -> Option<&[i32]> {
        match self {
            Self::VortexPrimitive { array, validity }
                if validity.all_true() && array.ptype() == PType::I32 =>
            {
                Some(array.as_slice::<i32>())
            }
            Self::ArrowInt32(arr) if arr.null_count() == 0 => Some(arr.values().as_ref()),
            _ => None,
        }
    }

    /// Returns a zero-copy non-null `&[i64]` slice when this column is flat
    /// `Int64` with zero nulls.
    #[inline]
    fn as_non_null_i64_slice(&self) -> Option<&[i64]> {
        match self {
            Self::VortexPrimitive { array, validity }
                if validity.all_true() && array.ptype() == PType::I64 =>
            {
                Some(array.as_slice::<i64>())
            }
            Self::ArrowInt64(arr) if arr.null_count() == 0 => Some(arr.values().as_ref()),
            _ => None,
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

/// Decoded string column over a single Vortex chunk or Arrow `RecordBatch`.
enum DecodedStrCol<'a> {
    /// Constant string across the entire chunk (`O(1)`).
    Constant(Option<Vec<u8>>),
    /// Dictionary-encoded Vortex strings whose `source_values` are decoded and
    /// cached lazily per worker via [`DictValuesCache`].
    VortexDict {
        source_values: VortexArrayRef,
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
            Self::VortexDict { .. } => None,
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
/// `RecordBatch` conversion or `.to_vec()` value copies, preserving
/// `ConstantArray` and `DictArray` fast paths.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if Vortex array execution fails or
/// the column has an unexpected physical type.
fn decode_vortex_int_col<'a>(
    array: &VortexArrayRef,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<DecodedIntCol<'a>> {
    if let Some(constant) = array.as_opt::<Constant>() {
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
        let values_arr = dict.values();
        let values_mask = values_arr
            .validity()
            .and_then(|v| v.execute_mask(values_arr.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let values_prim = values_arr
            .clone()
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
        return Ok(DecodedIntCol::Dict { values, codes });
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
    Ok(DecodedIntCol::VortexPrimitive {
        array: prim,
        validity,
    })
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
    if let Some(constant) = array.as_opt::<Constant>() {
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
        let source_values = dict.values().clone();
        let codes = decode_dict_codes(&codes_prim, &codes_mask, source_values.len())?;
        return Ok(DecodedStrCol::VortexDict {
            source_values,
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

/// Borrows an Arrow integer column (`Int16`, `Int32`, or `Int64`) from a
/// [`RecordBatch`] without copying its value buffer.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if the column is not an `Int16`,
/// `Int32`, or `Int64` array.
fn decode_arrow_int_col(
    batch: &RecordBatch,
    col_idx: usize,
) -> DataFusionResult<DecodedIntCol<'_>> {
    let col = batch.column(col_idx);
    if let Some(arr) = col.as_any().downcast_ref::<Int64Array>() {
        return Ok(DecodedIntCol::ArrowInt64(arr));
    }
    if let Some(arr) = col.as_any().downcast_ref::<Int32Array>() {
        return Ok(DecodedIntCol::ArrowInt32(arr));
    }
    if let Some(arr) = col.as_any().downcast_ref::<Int16Array>() {
        return Ok(DecodedIntCol::ArrowInt16(arr));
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
fn decode_vortex_agg_cols<'a>(
    fields: &[VortexArrayRef],
    agg_mode: &AggMode,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Vec<Option<DecodedIntCol<'a>>>> {
    let ops = match agg_mode {
        AggMode::Empty | AggMode::CountOnly => return Ok(Vec::new()),
        AggMode::General(ops) => ops,
    };
    let mut out = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            AggOp::CountStar => out.push(None),
            AggOp::Sum { col_idx, .. } | AggOp::Avg { col_idx, .. } => {
                out.push(Some(decode_vortex_int_col(&fields[*col_idx], ctx)?));
            }
        }
    }
    Ok(out)
}

/// Decodes all aggregate input columns required by `agg_mode` from an Arrow
/// `RecordBatch`.
fn decode_arrow_agg_cols<'a>(
    batch: &'a RecordBatch,
    agg_mode: &AggMode,
) -> DataFusionResult<Vec<Option<DecodedIntCol<'a>>>> {
    let ops = match agg_mode {
        AggMode::Empty | AggMode::CountOnly => return Ok(Vec::new()),
        AggMode::General(ops) => ops,
    };
    let mut out = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            AggOp::CountStar => out.push(None),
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
    #[cfg(test)]
    fastlanes_l1_chunks: usize,
}

impl GlobalAcc {
    /// Creates a zeroed global accumulator matching `agg_mode`.
    fn new(agg_mode: &AggMode) -> Self {
        let slots = match agg_mode {
            AggMode::Empty | AggMode::CountOnly => Vec::new(),
            AggMode::General(ops) => vec![AccSlot::default(); ops.len()],
        };
        Self {
            count: 0,
            slots,
            #[cfg(test)]
            fastlanes_l1_chunks: 0,
        }
    }

    /// Accumulates `num_rows` directly from raw Vortex struct `fields`, using
    /// zero-allocation 1,024-row L1 FastLanes [`unpack_primitive_chunks`] for
    /// non-null integer inputs and falling back to [`decode_vortex_int_col`]
    /// for nullable or other encodings.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] or [`DataFusionError::External`]
    /// if Vortex unpacking or column decoding fails.
    fn accumulate_vortex_fields(
        &mut self,
        num_rows: usize,
        agg_mode: &AggMode,
        fields: &[VortexArrayRef],
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        if num_rows == 0 {
            return Ok(());
        }
        match agg_mode {
            AggMode::Empty => Ok(()),
            AggMode::CountOnly => {
                self.count = self.count.wrapping_add(num_rows as u64);
                Ok(())
            }
            AggMode::General(ops) => {
                for (i, op) in ops.iter().enumerate() {
                    match *op {
                        AggOp::CountStar => {
                            self.slots[i].val = self.slots[i].val.wrapping_add(num_rows as u64);
                        }
                        AggOp::Sum {
                            col_idx,
                            input_type,
                        } => {
                            let col = &fields[col_idx];
                            let all_valid = matches!(
                                col.validity(),
                                Ok(Validity::NonNullable | Validity::AllValid)
                            );
                            if all_valid && col.as_opt::<Constant>().is_none() {
                                let mut chunk_sum = 0_i64;
                                let handled = match input_type {
                                    IntInputType::Int16 => {
                                        let mut scratch = [0_i16; FL_CHUNK_SIZE];
                                        unpack_primitive_chunks::<i16, _>(
                                            col,
                                            &mut scratch,
                                            ctx,
                                            |chunk| {
                                                let mut s = 0_i64;
                                                for &v in chunk {
                                                    s = s.wrapping_add(i64::from(v));
                                                }
                                                chunk_sum = chunk_sum.wrapping_add(s);
                                            },
                                        )
                                    }
                                    IntInputType::Int32 => {
                                        let mut scratch = [0_i32; FL_CHUNK_SIZE];
                                        unpack_primitive_chunks::<i32, _>(
                                            col,
                                            &mut scratch,
                                            ctx,
                                            |chunk| {
                                                let mut s = 0_i64;
                                                for &v in chunk {
                                                    s = s.wrapping_add(i64::from(v));
                                                }
                                                chunk_sum = chunk_sum.wrapping_add(s);
                                            },
                                        )
                                    }
                                    IntInputType::Int64 => {
                                        let mut scratch = [0_i64; FL_CHUNK_SIZE];
                                        unpack_primitive_chunks::<i64, _>(
                                            col,
                                            &mut scratch,
                                            ctx,
                                            |chunk| {
                                                let mut s = 0_i64;
                                                for &v in chunk {
                                                    s = s.wrapping_add(v);
                                                }
                                                chunk_sum = chunk_sum.wrapping_add(s);
                                            },
                                        )
                                    }
                                }
                                .map_err(|e| DataFusionError::External(Box::new(e)))?;
                                if handled {
                                    #[cfg(test)]
                                    {
                                        self.fastlanes_l1_chunks += 1;
                                    }
                                    self.slots[i].val = self.slots[i]
                                        .val
                                        .cast_signed()
                                        .wrapping_add(chunk_sum)
                                        .cast_unsigned();
                                    self.slots[i].count =
                                        self.slots[i].count.wrapping_add(num_rows as u64);
                                    continue;
                                }
                            }
                            let decoded = decode_vortex_int_col(col, ctx)?;
                            self.accumulate_decoded_col(i, *op, num_rows, &decoded);
                        }
                        AggOp::Avg {
                            col_idx,
                            input_type,
                        } => {
                            let col = &fields[col_idx];
                            let all_valid = matches!(
                                col.validity(),
                                Ok(Validity::NonNullable | Validity::AllValid)
                            );
                            if all_valid && col.as_opt::<Constant>().is_none() {
                                let mut avg_sum = f64::from_bits(self.slots[i].val);
                                let handled = match input_type {
                                    IntInputType::Int16 => {
                                        let mut scratch = [0_i16; FL_CHUNK_SIZE];
                                        unpack_primitive_chunks::<i16, _>(
                                            col,
                                            &mut scratch,
                                            ctx,
                                            |chunk| {
                                                let mut s = 0_i64;
                                                for &v in chunk {
                                                    s = s.wrapping_add(i64::from(v));
                                                }
                                                #[allow(
                                                    clippy::cast_precision_loss,
                                                    reason = "1024-row i16 sum fits exactly in f64 (< 2^25)"
                                                )]
                                                {
                                                    avg_sum += s as f64;
                                                }
                                            },
                                        )
                                    }
                                    IntInputType::Int32 => {
                                        let mut scratch = [0_i32; FL_CHUNK_SIZE];
                                        unpack_primitive_chunks::<i32, _>(
                                            col,
                                            &mut scratch,
                                            ctx,
                                            |chunk| {
                                                let mut s = 0_i64;
                                                for &v in chunk {
                                                    s = s.wrapping_add(i64::from(v));
                                                }
                                                #[allow(
                                                    clippy::cast_precision_loss,
                                                    reason = "1024-row i32 sum fits exactly in f64 (< 2^41)"
                                                )]
                                                {
                                                    avg_sum += s as f64;
                                                }
                                            },
                                        )
                                    }
                                    IntInputType::Int64 => {
                                        let mut scratch = [0_i64; FL_CHUNK_SIZE];
                                        unpack_primitive_chunks::<i64, _>(
                                            col,
                                            &mut scratch,
                                            ctx,
                                            |chunk| {
                                                for &v in chunk {
                                                    #[allow(
                                                        clippy::cast_precision_loss,
                                                        reason = "SQL AVG(Int64) coerces each i64 to f64 before summing"
                                                    )]
                                                    {
                                                        avg_sum += v as f64;
                                                    }
                                                }
                                            },
                                        )
                                    }
                                }
                                .map_err(|e| DataFusionError::External(Box::new(e)))?;
                                if handled {
                                    #[cfg(test)]
                                    {
                                        self.fastlanes_l1_chunks += 1;
                                    }
                                    self.slots[i].val = avg_sum.to_bits();
                                    self.slots[i].count =
                                        self.slots[i].count.wrapping_add(num_rows as u64);
                                    continue;
                                }
                            }
                            let decoded = decode_vortex_int_col(col, ctx)?;
                            self.accumulate_decoded_col(i, *op, num_rows, &decoded);
                        }
                    }
                }
                Ok(())
            }
        }
    }

    /// Accumulates one decoded integer column into `self.slots[slot_idx]`.
    fn accumulate_decoded_col(
        &mut self,
        slot_idx: usize,
        op: AggOp,
        num_rows: usize,
        col: &DecodedIntCol<'_>,
    ) {
        match op {
            AggOp::CountStar => {
                self.slots[slot_idx].val = self.slots[slot_idx].val.wrapping_add(num_rows as u64);
            }
            AggOp::Sum { .. } => {
                if let DecodedIntCol::Constant(v) = col {
                    self.slots[slot_idx].accumulate_constant(op, *v, num_rows as u64);
                } else if let Some(values) = col.as_non_null_i16_slice() {
                    let mut s = 0_i64;
                    for &v in &values[..num_rows] {
                        s = s.wrapping_add(i64::from(v));
                    }
                    self.slots[slot_idx].val = self.slots[slot_idx]
                        .val
                        .cast_signed()
                        .wrapping_add(s)
                        .cast_unsigned();
                    self.slots[slot_idx].count =
                        self.slots[slot_idx].count.wrapping_add(num_rows as u64);
                } else if let Some(values) = col.as_non_null_i32_slice() {
                    let mut s = 0_i64;
                    for &v in &values[..num_rows] {
                        s = s.wrapping_add(i64::from(v));
                    }
                    self.slots[slot_idx].val = self.slots[slot_idx]
                        .val
                        .cast_signed()
                        .wrapping_add(s)
                        .cast_unsigned();
                    self.slots[slot_idx].count =
                        self.slots[slot_idx].count.wrapping_add(num_rows as u64);
                } else if let Some(values) = col.as_non_null_i64_slice() {
                    let mut s = 0_i64;
                    for &v in &values[..num_rows] {
                        s = s.wrapping_add(v);
                    }
                    self.slots[slot_idx].val = self.slots[slot_idx]
                        .val
                        .cast_signed()
                        .wrapping_add(s)
                        .cast_unsigned();
                    self.slots[slot_idx].count =
                        self.slots[slot_idx].count.wrapping_add(num_rows as u64);
                } else {
                    for r in 0..num_rows {
                        self.slots[slot_idx].accumulate_row(op, col.get_i64(r));
                    }
                }
            }
            AggOp::Avg { .. } => {
                if let DecodedIntCol::Constant(v) = col {
                    self.slots[slot_idx].accumulate_constant(op, *v, num_rows as u64);
                } else if let Some(values) = col.as_non_null_i16_slice() {
                    let mut s = 0_i64;
                    for &v in &values[..num_rows] {
                        s = s.wrapping_add(i64::from(v));
                    }
                    #[allow(clippy::cast_precision_loss, reason = "SQL AVG accumulates f64 sum")]
                    let sum = f64::from_bits(self.slots[slot_idx].val) + (s as f64);
                    self.slots[slot_idx].val = sum.to_bits();
                    self.slots[slot_idx].count =
                        self.slots[slot_idx].count.wrapping_add(num_rows as u64);
                } else if let Some(values) = col.as_non_null_i32_slice() {
                    let mut s = 0_i128;
                    for &v in &values[..num_rows] {
                        s += i128::from(v);
                    }
                    #[allow(clippy::cast_precision_loss, reason = "SQL AVG accumulates f64 sum")]
                    let sum = f64::from_bits(self.slots[slot_idx].val) + (s as f64);
                    self.slots[slot_idx].val = sum.to_bits();
                    self.slots[slot_idx].count =
                        self.slots[slot_idx].count.wrapping_add(num_rows as u64);
                } else if let Some(values) = col.as_non_null_i64_slice() {
                    let mut sum = f64::from_bits(self.slots[slot_idx].val);
                    for &v in &values[..num_rows] {
                        #[allow(
                            clippy::cast_precision_loss,
                            reason = "SQL AVG(Int64) coerces each i64 to f64 before summing"
                        )]
                        {
                            sum += v as f64;
                        }
                    }
                    self.slots[slot_idx].val = sum.to_bits();
                    self.slots[slot_idx].count =
                        self.slots[slot_idx].count.wrapping_add(num_rows as u64);
                } else {
                    for r in 0..num_rows {
                        self.slots[slot_idx].accumulate_row(op, col.get_i64(r));
                    }
                }
            }
        }
    }

    /// Accumulates `num_rows` from one decoded batch into this global accumulator.
    fn accumulate_batch(
        &mut self,
        num_rows: usize,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol<'_>>],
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
                        AggOp::Sum { .. } | AggOp::Avg { .. } => {
                            if let Some(col) = &agg_cols[i] {
                                self.accumulate_decoded_col(i, *op, num_rows, col);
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
                        AggOp::CountStar | AggOp::Sum { .. } => {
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

/// SIMD/SWAR SwissTable hash table for fixed-width keys backed by
/// [`FlatTagTable<u32>`] indexing into dense `entries: Vec<FixedEntry>` so the
/// 16-byte control-tag + 4-byte slot index table stays L2/L3-resident across
/// all 32 sub-buckets.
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

/// 1-hop 16-byte hash-table slot for non-null `SingleInt64` keys under
/// `AggMode::Empty` or `AggMode::CountOnly` (`Q04`, `Q15`).
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct SingleI64Slot {
    key: i64,
    count: u64,
}

const _: () = assert!(size_of::<SingleI64Slot>() == 16);

/// Dedicated 1-hop SIMD/SWAR hash table for `KeyShape::SingleInt64` under
/// `AggMode::Empty` or `AggMode::CountOnly` (`Q04`, `Q15`).
///
/// Stores `(key: i64, count: u64)` directly inside
/// [`FlatTagTable<SingleI64Slot>`] (16 bytes/slot = 4 entries per cache line,
/// 1 memory hop per probe) and tracks SQL `NULL` separately in `has_null` /
/// `null_count`. Recomputes `table_hash(hash_opt_i64(Some(slot.key)))` on
/// resize instead of storing an extra 8-byte hash per slot.
struct SingleI64Table {
    table: FlatTagTable<SingleI64Slot>,
    has_null: bool,
    null_count: u64,
}

impl SingleI64Table {
    /// Creates an empty 1-hop `SingleInt64` hash table.
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            has_null: false,
            null_count: 0,
        }
    }

    /// Returns the total number of distinct groups (including SQL `NULL` if present).
    #[inline]
    fn len(&self) -> usize {
        self.table.len() + usize::from(self.has_null)
    }

    /// Returns `true` when this table contains no groups.
    #[inline]
    fn is_empty(&self) -> bool {
        self.table.is_empty() && !self.has_null
    }

    /// Resets control tags and null tracking in place so the table can be
    /// reused across all 32 L3-resident sub-buckets without reallocating.
    fn clear_for_reuse(&mut self) {
        self.table.clear();
        self.has_null = false;
        self.null_count = 0;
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

    /// Inserts non-null `key` for `DISTINCT` (`AggMode::Empty`) if absent.
    #[inline]
    fn insert_non_null_empty(&mut self, hash: u64, key: i64) {
        let th = table_hash(hash);
        let _ = self.table.get_or_insert_with(
            th,
            |s| s.key == key,
            |s| table_hash(hash_opt_i64(Some(s.key))),
            || SingleI64Slot { key, count: 0 },
        );
    }

    /// Adds `delta` to the count of non-null `key`, inserting it if absent.
    #[inline]
    fn insert_non_null_count(&mut self, hash: u64, key: i64, delta: u64) {
        let th = table_hash(hash);
        let (slot, inserted) = self.table.get_or_insert_with(
            th,
            |s| s.key == key,
            |s| table_hash(hash_opt_i64(Some(s.key))),
            || SingleI64Slot { key, count: delta },
        );
        if !inserted {
            slot.count = slot.count.wrapping_add(delta);
        }
    }

    /// Records a SQL `NULL` key with count increment `delta`.
    #[inline]
    const fn insert_null(&mut self, delta: u64) {
        self.has_null = true;
        self.null_count = self.null_count.wrapping_add(delta);
    }

    /// Inserts an optional `i64` key under `Empty` or `CountOnly`.
    #[inline]
    fn insert_opt(&mut self, hash: u64, key: Option<i64>, delta: u64, is_empty: bool) {
        match key {
            Some(k) if is_empty => self.insert_non_null_empty(hash, k),
            Some(k) => self.insert_non_null_count(hash, k, delta),
            None => self.insert_null(if is_empty { 0 } else { delta }),
        }
    }
}

/// 1-hop 24-byte hash-table slot for `KeyShape::Int64Int32` under
/// `AggMode::Empty` or `AggMode::CountOnly` (`Q08`).
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Int64Int32CountSlot {
    k0: i64,
    k1: i32,
    null_bits: u8,
    _pad: [u8; 3],
    count: u64,
}

const _: () = assert!(size_of::<Int64Int32CountSlot>() == 24);

impl Int64Int32CountSlot {
    /// Extracts the [`FixedKey`] stored in this slot.
    #[inline]
    const fn fixed_key(self) -> FixedKey {
        FixedKey {
            k0: self.k0,
            k1: self.k1,
            null_bits: self.null_bits,
        }
    }
}

/// Dedicated 1-hop SIMD/SWAR hash table for `KeyShape::Int64Int32` under
/// `AggMode::Empty` or `AggMode::CountOnly` (`Q08`).
///
/// Stores `(k0: i64, k1: i32, null_bits: u8, count: u64)` directly inside
/// [`FlatTagTable<Int64Int32CountSlot>`] (24 bytes/slot, 1 memory hop per
/// probe), recomputing `table_hash(hash_i64_i32(...))` on resize without
/// storing an extra 8-byte hash per slot.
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

    /// Returns the number of occupied entries in this table.
    #[inline]
    fn len(&self) -> usize {
        self.table.len()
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
                AggOp::CountStar => {}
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
/// L2-resident pre-aggregation (`TableSingleI64`, `TableI64I32Count`, or
/// `Table`) to 32-way L3-resident scatter when cardinality is high.
enum FixedPhase1Shard {
    /// 1-hop 16-byte pre-aggregation table for `SingleInt64` + `Empty`/`CountOnly`.
    TableSingleI64 {
        table: SingleI64Table,
        rows_seen: u64,
    },
    /// Compact 16-byte scatter path for `SingleInt64` + `Empty`/`CountOnly` (`Q04`, `Q15`).
    ScatteredI64 {
        pre_table: Box<SingleI64Table>,
        sub_rows: Vec<Vec<SingleI64ScatterRow>>,
    },
    /// 1-hop 24-byte pre-aggregation table for `Int64Int32` + `Empty`/`CountOnly` (`Q08`).
    TableI64I32Count {
        table: Int64Int32CountTable,
        rows_seen: u64,
    },
    /// 32-way scatter path for `Int64Int32` + `Empty`/`CountOnly` (`Q08`).
    ScatteredI64I32Count {
        pre_table: Box<Int64Int32CountTable>,
        sub_rows: Vec<Vec<FixedScatterRow>>,
    },
    /// General pre-aggregation table (`AggMode::General`, e.g. `Q32`).
    Table {
        table: FixedHashTable,
        rows_seen: u64,
    },
    /// General 32-way scatter path (`AggMode::General`, e.g. `Q32`).
    Scattered {
        /// Small (`<= ADAPTIVE_SCATTER_THRESHOLD`) pre-aggregated table retained
        /// from before the switch to scatter, folded in Phase 2 without copying.
        pre_table: Box<FixedHashTable>,
        sub_rows: Vec<Vec<FixedScatterRow>>,
        sub_vals: ScatterVals,
    },
}

impl FixedPhase1Shard {
    /// Creates a new shard starting in the tightest L2-resident table mode for
    /// `(key_shape, agg_mode)`.
    fn new(key_shape: &KeyShape, agg_mode: &AggMode) -> Self {
        match (key_shape, agg_mode) {
            (KeyShape::SingleInt64 { .. }, AggMode::Empty | AggMode::CountOnly) => {
                Self::TableSingleI64 {
                    table: SingleI64Table::new(),
                    rows_seen: 0,
                }
            }
            (KeyShape::Int64Int32 { .. }, AggMode::Empty | AggMode::CountOnly) => {
                Self::TableI64I32Count {
                    table: Int64Int32CountTable::new(),
                    rows_seen: 0,
                }
            }
            _ => Self::Table {
                table: FixedHashTable::new(agg_mode),
                rows_seen: 0,
            },
        }
    }

    /// Returns total heap bytes allocated by this shard.
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::TableSingleI64 { table, .. } => table.allocated_bytes(),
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
            Self::TableI64I32Count { table, .. } => table.allocated_bytes(),
            Self::ScatteredI64I32Count {
                pre_table,
                sub_rows,
            } => {
                let r: usize = sub_rows
                    .iter()
                    .map(|v| v.capacity() * size_of::<FixedScatterRow>())
                    .sum();
                pre_table.allocated_bytes() + r
            }
            Self::Table { table, .. } => table.allocated_bytes(),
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

    /// Checks whether a table-mode shard has crossed the high-cardinality
    /// threshold and transitions it to 32-way L3-resident flat scatter.
    fn maybe_switch_to_scatter(&mut self, agg_mode: &AggMode) {
        let should_switch = match self {
            Self::TableSingleI64 { table, rows_seen } => {
                table.len() >= ADAPTIVE_SCATTER_THRESHOLD && (table.len() as u64) * 2 > *rows_seen
            }
            Self::TableI64I32Count { table, rows_seen } => {
                table.len() >= ADAPTIVE_SCATTER_THRESHOLD && (table.len() as u64) * 2 > *rows_seen
            }
            Self::Table { table, rows_seen } => {
                table.len() >= ADAPTIVE_SCATTER_THRESHOLD && (table.len() as u64) * 2 > *rows_seen
            }
            Self::Scattered { .. }
            | Self::ScatteredI64 { .. }
            | Self::ScatteredI64I32Count { .. } => false,
        };
        if !should_switch {
            return;
        }
        let old = std::mem::replace(
            self,
            Self::TableSingleI64 {
                table: SingleI64Table::new(),
                rows_seen: 0,
            },
        );
        match old {
            Self::TableSingleI64 { table, .. } => {
                let sub_rows = (0..FIXED_SUB_BUCKETS)
                    .map(|_| Vec::new())
                    .collect::<Vec<_>>();
                *self = Self::ScatteredI64 {
                    pre_table: Box::new(table),
                    sub_rows,
                };
            }
            Self::TableI64I32Count { table, .. } => {
                let sub_rows = (0..FIXED_SUB_BUCKETS)
                    .map(|_| Vec::new())
                    .collect::<Vec<_>>();
                *self = Self::ScatteredI64I32Count {
                    pre_table: Box::new(table),
                    sub_rows,
                };
            }
            Self::Table { table, .. } => {
                let sub_rows = (0..FIXED_SUB_BUCKETS)
                    .map(|_| Vec::new())
                    .collect::<Vec<_>>();
                let sub_vals = ScatterVals::new(agg_mode);
                *self = Self::Scattered {
                    pre_table: Box::new(table),
                    sub_rows,
                    sub_vals,
                };
            }
            other => *self = other,
        }
    }

    /// Accumulates or scatters one non-null `SingleInt64` row under `Empty` or
    /// `CountOnly`, using 1-hop [`SingleI64Table`] in table mode and compact
    /// 16-byte [`SingleI64ScatterRow`]s when scattered.
    #[inline]
    fn add_row_single_i64_non_null(&mut self, hash: u64, k0: i64, agg_mode: &AggMode) {
        match self {
            Self::TableSingleI64 { table, rows_seen } => {
                *rows_seen = rows_seen.wrapping_add(1);
                if matches!(agg_mode, AggMode::Empty) {
                    table.insert_non_null_empty(hash, k0);
                } else {
                    table.insert_non_null_count(hash, k0, 1);
                }
                if table.len() == ADAPTIVE_SCATTER_THRESHOLD {
                    self.maybe_switch_to_scatter(agg_mode);
                }
            }
            Self::ScatteredI64 { sub_rows, .. } => {
                sub_rows[hash_to_sub_bucket(hash)].push(SingleI64ScatterRow { hash, k0 });
            }
            Self::Table { table, rows_seen } => {
                let key = FixedKey {
                    k0,
                    k1: 0,
                    null_bits: 0,
                };
                *rows_seen = rows_seen.wrapping_add(1);
                if matches!(agg_mode, AggMode::Empty) {
                    table.insert_empty(hash, key);
                } else {
                    table.insert_count(hash, key, 1);
                }
                if table.len() == ADAPTIVE_SCATTER_THRESHOLD {
                    self.maybe_switch_to_scatter(agg_mode);
                }
            }
            Self::Scattered { sub_rows, .. } | Self::ScatteredI64I32Count { sub_rows, .. } => {
                sub_rows[hash_to_sub_bucket(hash)].push(FixedScatterRow {
                    hash,
                    k0,
                    k1: 0,
                    null_bits: 0,
                });
            }
            Self::TableI64I32Count { .. } => {}
        }
    }

    /// Accumulates or scatters one row into this fixed-width shard.
    #[inline]
    fn add_row(
        &mut self,
        hash: u64,
        key: FixedKey,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol<'_>>],
        row_idx: usize,
    ) {
        match self {
            Self::TableSingleI64 { table, rows_seen } => {
                *rows_seen = rows_seen.wrapping_add(1);
                table.insert_opt(hash, key.k0_opt(), 1, matches!(agg_mode, AggMode::Empty));
                if table.len() == ADAPTIVE_SCATTER_THRESHOLD {
                    self.maybe_switch_to_scatter(agg_mode);
                }
            }
            Self::ScatteredI64 {
                pre_table,
                sub_rows,
            } => {
                if key.null_bits == 0 {
                    sub_rows[hash_to_sub_bucket(hash)]
                        .push(SingleI64ScatterRow { hash, k0: key.k0 });
                } else {
                    pre_table.insert_null(u64::from(!matches!(agg_mode, AggMode::Empty)));
                }
            }
            Self::TableI64I32Count { table, rows_seen } => {
                *rows_seen = rows_seen.wrapping_add(1);
                if matches!(agg_mode, AggMode::Empty) {
                    table.insert_empty(hash, key);
                } else {
                    table.insert_count(hash, key, 1);
                }
                if table.len() == ADAPTIVE_SCATTER_THRESHOLD {
                    self.maybe_switch_to_scatter(agg_mode);
                }
            }
            Self::ScatteredI64I32Count { sub_rows, .. } => {
                sub_rows[hash_to_sub_bucket(hash)].push(FixedScatterRow {
                    hash,
                    k0: key.k0,
                    k1: key.k1,
                    null_bits: key.null_bits,
                });
            }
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
                if table.len() == ADAPTIVE_SCATTER_THRESHOLD {
                    self.maybe_switch_to_scatter(agg_mode);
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
                                if matches!(op, AggOp::CountStar) {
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
                                if matches!(op, AggOp::CountStar) {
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
                    null_bits,
                });
            }
        }
    }

    /// Fast non-null scatter/insert for `(k0: i64, k1: i32)` with two non-null
    /// `i16` value columns (`Q32` hot path: `COUNT(*), SUM(i16), AVG(i16)`).
    #[inline]
    fn add_row_q32_non_null(
        &mut self,
        hash: u64,
        k0: i64,
        k1: i32,
        vals: (i16, i16),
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
                        AggOp::CountStar => None,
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
                if table.len() == ADAPTIVE_SCATTER_THRESHOLD {
                    self.maybe_switch_to_scatter(agg_mode);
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
                    null_bits: 0,
                });
                if let ScatterVals::I32 {
                    sub_vals: vals_vec, ..
                } = sub_vals
                {
                    let dst = &mut vals_vec[sb];
                    dst.push(i32::from(v0));
                    dst.push(i32::from(v1));
                }
            }
            Self::TableSingleI64 { .. }
            | Self::ScatteredI64 { .. }
            | Self::TableI64I32Count { .. }
            | Self::ScatteredI64I32Count { .. } => {}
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

/// Phase 1 local partitioned SIMD/SWAR hash table for string-keyed shapes.
struct LocalStrHashTable {
    table: FlatTagTable<u32>,
    entries: Vec<StrEntry<LocalStrKey>>,
    acc_slots: Vec<AccSlot>,
    arena: Vec<u8>,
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
            num_aggs: match agg_mode {
                AggMode::Empty | AggMode::CountOnly => 0,
                AggMode::General(ops) => ops.len(),
            },
        }
    }

    /// Resets this L2-resident table in place after flushing its entries to
    /// the output partition buffers, keeping allocated L2 capacity warm.
    fn clear_for_reuse(&mut self) {
        self.table.clear();
        self.entries.clear();
        self.acc_slots.clear();
        self.arena.clear();
    }

    /// Returns total heap bytes allocated by this table and its string arena.
    fn allocated_bytes(&self) -> usize {
        self.table.allocation_size()
            + self.entries.capacity() * size_of::<StrEntry<LocalStrKey>>()
            + self.acc_slots.capacity() * size_of::<AccSlot>()
            + self.arena.capacity()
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

    /// Finds or inserts `(fixed, inline_key)` where `inline_key` is already
    /// SQL `NULL` or an inline string (`len <= INLINE_STR_MAX`), avoiding any
    /// byte-arena or `VarBinView` memory dereference on the hot path.
    #[inline]
    fn get_or_insert_inline(
        &mut self,
        hash: u64,
        fixed: FixedKey,
        inline_key: LocalStrKey,
        is_general: bool,
    ) -> usize {
        debug_assert!(
            inline_key.len == STR_NULL_LEN || (inline_key.len as usize) <= INLINE_STR_MAX
        );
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

    /// Accumulates one row's key and aggregate inputs into this local table.
    #[inline]
    fn add_row(
        &mut self,
        hash: u64,
        fixed: FixedKey,
        str_bytes: Option<&[u8]>,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol<'_>>],
        row_idx: usize,
    ) {
        match agg_mode {
            AggMode::Empty => {
                let _ = self.get_or_insert(hash, fixed, str_bytes, false);
            }
            AggMode::CountOnly => {
                self.add_count(hash, fixed, str_bytes, 1);
            }
            AggMode::General(ops) => {
                let idx = self.get_or_insert(hash, fixed, str_bytes, true);
                let base = self.entries[idx].count_or_acc_idx;
                for (i, op) in ops.iter().enumerate() {
                    let input = agg_cols[i].as_ref().and_then(|c| c.get_i64(row_idx));
                    self.acc_slots[base + i].accumulate_row(*op, input);
                }
            }
        }
    }

    /// Accumulates one row with an already-inlined or `NULL` [`LocalStrKey`]
    /// into this local table without touching the byte arena.
    #[inline]
    fn add_row_inline(
        &mut self,
        hash: u64,
        fixed: FixedKey,
        inline_key: LocalStrKey,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol<'_>>],
        row_idx: usize,
    ) {
        match agg_mode {
            AggMode::Empty => {
                let _ = self.get_or_insert_inline(hash, fixed, inline_key, false);
            }
            AggMode::CountOnly => {
                let idx = self.get_or_insert_inline(hash, fixed, inline_key, false);
                self.entries[idx].count_or_acc_idx =
                    self.entries[idx].count_or_acc_idx.wrapping_add(1);
            }
            AggMode::General(ops) => {
                let idx = self.get_or_insert_inline(hash, fixed, inline_key, true);
                let base = self.entries[idx].count_or_acc_idx;
                for (i, op) in ops.iter().enumerate() {
                    let input = agg_cols[i].as_ref().and_then(|c| c.get_i64(row_idx));
                    self.acc_slots[base + i].accumulate_row(*op, input);
                }
            }
        }
    }
}

/// Phase 2 zero-copy SIMD/SWAR merged hash table for string-keyed shapes.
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
    /// string bytes and without re-hashing.
    #[inline]
    fn merge_entry(
        &mut self,
        worker_idx: u32,
        entry: StrEntry<LocalStrKey>,
        agg_mode: &AggMode,
        src_acc_slots: &[AccSlot],
    ) {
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
            return;
        }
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
}

impl FlushedStrPart {
    /// Returns total heap bytes allocated by this partition buffer and its
    /// string arena.
    fn allocated_bytes(&self) -> usize {
        self.entries.capacity() * size_of::<StrEntry<LocalStrKey>>()
            + self.acc_slots.capacity() * size_of::<AccSlot>()
            + self.arena.capacity()
    }
}

/// Flushes all unique entries from a Phase 1 worker's L2-resident
/// [`LocalStrHashTable`] into its `P` output [`FlushedStrPart`] buffers and
/// resets the L2 table in place.
///
/// Strings of length `<= 12` bytes remain inline and copy zero arena bytes.
fn flush_l2_str_to_parts(
    l2_table: &mut LocalStrHashTable,
    parts: &mut [FlushedStrPart],
    agg_mode: &AggMode,
) -> bool {
    if l2_table.entries.is_empty() {
        return false;
    }
    let p = parts.len();
    let num_aggs = match agg_mode {
        AggMode::Empty | AggMode::CountOnly => 0,
        AggMode::General(ops) => ops.len(),
    };
    for entry in &l2_table.entries {
        let part = hash_to_partition(entry.hash, p);
        let dst = &mut parts[part];
        let new_str_key = if entry.key.str_key.len == STR_NULL_LEN
            || (entry.key.str_key.len as usize) <= INLINE_STR_MAX
        {
            entry.key.str_key
        } else {
            let bytes = entry.key.str_key.as_bytes(&l2_table.arena);
            LocalStrKey::from_opt_bytes(bytes, &mut dst.arena)
        };
        let count_or_acc_idx = if num_aggs > 0 {
            let dst_base = dst.acc_slots.len();
            let src_base = entry.count_or_acc_idx;
            dst.acc_slots
                .extend_from_slice(&l2_table.acc_slots[src_base..src_base + num_aggs]);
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
                str_key: new_str_key,
            },
            count_or_acc_idx,
        });
    }
    l2_table.clear_for_reuse();
    true
}

/// Flushes `l2_table` into `parts` upon reaching
/// [`PHASE1_STR_L2_FLUSH_ENTRIES`] and clears `l2_table` in place for reuse
/// so L2 pre-aggregation stays active for the entire query.
#[inline]
fn maybe_flush_l2_str(
    l2_table: &mut LocalStrHashTable,
    parts: &mut [FlushedStrPart],
    agg_mode: &AggMode,
    #[cfg(test)] l2_flushes: &mut usize,
) {
    if l2_table.entries.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
        let flushed = flush_l2_str_to_parts(l2_table, parts, agg_mode);
        #[cfg(test)]
        if flushed {
            *l2_flushes += 1;
        }
        #[cfg(not(test))]
        let _ = flushed;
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
        reservations: Vec<MemoryReservation>,
    },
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
/// (`Q16`, `Q17`, `Q18`, and `SingleUtf8View` general aggregates).
///
/// Unreferenced dictionary entries are never hashed or decoded; inline strings
/// (`<= 12` bytes, such as `""` which dominates `SearchPhrase`) are stored
/// directly as [`LocalStrKey`] so the inner loop never touches `VarBinViewArray`
/// or the byte arena.
#[derive(Clone, Copy)]
enum LazyDictStr {
    /// Not yet referenced by any row in the current chunk.
    Unresolved,
    /// SQL `NULL` (hash = [`STR_NULL_HASH`]).
    Null,
    /// Inline string (`<= 12` bytes) with precomputed hash and [`LocalStrKey`].
    Inline { hash: u64, key: LocalStrKey },
    /// Arena-backed string (`> 12` bytes) with precomputed hash.
    Long { hash: u64 },
}

impl LazyDictStr {
    /// Resolves `cache[idx]` lazily on first reference, hashing `values[idx]`
    /// at most once per chunk.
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

/// Returns the heap byte footprint of a decoded `VarBinViewArray` (16-byte
/// views + variable-length data buffers) plus its materialized validity [`Mask`].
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
    /// Original `VortexArrayRef` kept alive so its `Arc` pointer identity
    /// (`VortexArrayRef::ptr_eq`) cannot be recycled while cached.
    source_values: VortexArrayRef,
    /// Decoded canonical `VarBinViewArray` for the dictionary values.
    values: VarBinViewArray,
    /// Materialized validity mask for `values`.
    values_validity: Mask,
    /// Heap bytes retained by `values` + `values_validity`, charged to the
    /// worker's [`MemoryReservation`] while cached.
    decoded_bytes: usize,
    /// Lazily populated hash + inline [`LocalStrKey`] cache indexed by dict code.
    lazy: Vec<LazyDictStr>,
    #[cfg(test)]
    entries_hashed: usize,
}

impl CachedDictValues {
    /// Returns total heap bytes reserved by this cached dictionary (decoded
    /// `VarBinViewArray` buffers + validity mask + lazy hash/inline vector).
    fn allocated_bytes(&self) -> usize {
        self.decoded_bytes
            .saturating_add(self.lazy.capacity() * size_of::<LazyDictStr>())
    }

    /// Resolves `self.lazy[idx]` lazily on first reference, hashing
    /// `self.values[idx]` at most once across all chunks sharing this
    /// dictionary.
    #[inline]
    fn resolve(&mut self, idx: usize, byte_hasher: &LocalByteHasher) -> LazyDictStr {
        #[cfg(test)]
        let was_unresolved = matches!(self.lazy[idx], LazyDictStr::Unresolved);
        let resolved = LazyDictStr::resolve(
            &mut self.lazy,
            idx,
            &self.values,
            &self.values_validity,
            byte_hasher,
        );
        #[cfg(test)]
        if was_unresolved
            && matches!(
                resolved,
                LazyDictStr::Inline { .. } | LazyDictStr::Long { .. }
            )
        {
            self.entries_hashed += 1;
        }
        resolved
    }
}

/// Small per-worker MRU cache of decoded string dictionary values keyed by
/// [`VortexArrayRef::ptr_eq`].
///
/// When consecutive Vortex chunks share a `vortex.shared` dictionary
/// (e.g. `SearchPhrase` across chunks in `Q12`, `Q13`, `Q16`, `Q17`, `Q18`),
/// chunks 1, 2, ... hit this cache with zero `VarBinViewArray` decoding and
/// zero string re-hashing.
#[derive(Default)]
struct DictValuesCache {
    entries: Vec<CachedDictValues>,
    #[cfg(test)]
    decode_count: usize,
    #[cfg(test)]
    retired_entries_hashed: usize,
}

impl DictValuesCache {
    /// Returns total heap bytes reserved by all cached lazy-string vectors.
    fn allocated_bytes(&self) -> usize {
        self.entries
            .iter()
            .map(CachedDictValues::allocated_bytes)
            .sum()
    }

    /// Returns total dictionary entries hashed across all cached and retired
    /// dictionaries owned by this worker.
    #[cfg(test)]
    fn total_entries_hashed(&self) -> usize {
        self.retired_entries_hashed + self.entries.iter().map(|e| e.entries_hashed).sum::<usize>()
    }

    /// Drops all cached dictionaries and their retained `VortexArrayRef` handles.
    fn clear(&mut self) {
        #[cfg(test)]
        {
            self.retired_entries_hashed +=
                self.entries.iter().map(|e| e.entries_hashed).sum::<usize>();
        }
        self.entries.clear();
        self.entries.shrink_to_fit();
    }

    /// Looks up `source_values` by [`VortexArrayRef::ptr_eq`] (promoting hits
    /// to MRU position 0), or decodes `source_values` once into a
    /// [`VarBinViewArray`] and inserts it into the cache.
    ///
    /// Heap footprint is accounted via [`Self::allocated_bytes`] inside
    /// [`WorkerState::sync_memory`], avoiding per-chunk global memory-pool
    /// mutex contention.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] if Vortex execution fails.
    fn get_or_decode(
        &mut self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<&mut CachedDictValues> {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| VortexArrayRef::ptr_eq(&e.source_values, source_values))
        {
            if pos != 0 {
                let entry = self.entries.remove(pos);
                self.entries.insert(0, entry);
            }
            return Ok(&mut self.entries[0]);
        }

        #[cfg(test)]
        {
            self.decode_count += 1;
        }

        let values = source_values
            .clone()
            .execute::<VarBinViewArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let values_validity = values
            .validity()
            .and_then(|v| v.execute_mask(values.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let dict_len = values.len();
        let decoded_bytes = varbinview_decoded_bytes(&values, &values_validity);

        if self.entries.len() >= DICT_VALUES_CACHE_CAP
            && let Some(evicted) = self.entries.pop()
        {
            #[cfg(test)]
            {
                self.retired_entries_hashed += evicted.entries_hashed;
            }
            #[cfg(not(test))]
            let _ = evicted;
        }

        let lazy = vec![LazyDictStr::Unresolved; dict_len];

        self.entries.insert(
            0,
            CachedDictValues {
                source_values: source_values.clone(),
                values,
                values_validity,
                decoded_bytes,
                lazy,
                #[cfg(test)]
                entries_hashed: 0,
            },
        );
        Ok(&mut self.entries[0])
    }
}

/// Reusable per-chunk dictionary code-count scratch buffer owned by
/// [`WorkerState::Str`] so `DictArray` pre-aggregation counts are accounted
/// against the worker's [`MemoryReservation`] and reused across chunks.
#[derive(Default)]
struct DictStrScratch {
    code_counts: Vec<usize>,
}

impl DictStrScratch {
    /// Returns total heap bytes currently reserved by this scratch buffer.
    fn allocated_bytes(&self) -> usize {
        self.code_counts.capacity() * size_of::<usize>()
    }

    /// Resizes `code_counts` to `len` zeroed entries; capacity growth is
    /// accounted via [`Self::allocated_bytes`] in [`WorkerState::sync_memory`].
    fn prepare_code_counts(&mut self, len: usize) -> &mut [usize] {
        self.code_counts.clear();
        self.code_counts.resize(len, 0);
        &mut self.code_counts
    }
}

/// Per-worker Phase 1 accumulator state.
enum WorkerState {
    Global(GlobalAcc),
    Fixed {
        shards: Vec<FixedPhase1Shard>,
        reservation: MemoryReservation,
        #[cfg(test)]
        fastlanes_l1_chunks: usize,
    },
    Str {
        /// Single L2-resident pre-aggregation table (~512 KB, flushed and
        /// reused in place whenever entries reach [`PHASE1_STR_L2_FLUSH_ENTRIES`]).
        l2_table: Box<LocalStrHashTable>,
        /// `P` output partition buffers receiving flushed L2 entries.
        parts: Vec<FlushedStrPart>,
        /// Cached AES-NI byte hasher shared across all string operations on
        /// this worker (zero per-call atomic overhead).
        byte_hasher: LocalByteHasher,
        /// Reusable chunk-local compressed-domain pre-aggregator for `OnPair`
        /// string columns.
        onpair_scratch: Box<OnPairChunkPreAgg>,
        /// Reusable per-chunk dictionary code-count scratch buffer accounted in
        /// `reservation`.
        dict_scratch: Box<DictStrScratch>,
        /// Small MRU cache of decoded `DictArray::values()` + lazy hashes keyed
        /// by [`VortexArrayRef::ptr_eq`], accounted in `reservation`.
        dict_values_cache: Box<DictValuesCache>,
        reservation: MemoryReservation,
        #[cfg(test)]
        l2_flushes: usize,
    },
}

impl WorkerState {
    /// Initializes one Phase 1 worker's partitioned state and memory reservation.
    fn new(
        key_shape: &KeyShape,
        agg_mode: &AggMode,
        output_partitions: usize,
        context: &Arc<TaskContext>,
        worker_idx: usize,
    ) -> Self {
        match key_shape {
            KeyShape::Empty => Self::Global(GlobalAcc::new(agg_mode)),
            KeyShape::SingleInt64 { .. } | KeyShape::Int64Int32 { .. } => {
                let shards = (0..output_partitions)
                    .map(|_| FixedPhase1Shard::new(key_shape, agg_mode))
                    .collect();
                let reservation =
                    MemoryConsumer::new(format!("VortexAggregateExec[p1:{worker_idx}]"))
                        .register(context.memory_pool());
                Self::Fixed {
                    shards,
                    reservation,
                    #[cfg(test)]
                    fastlanes_l1_chunks: 0,
                }
            }
            KeyShape::SingleUtf8View { .. }
            | KeyShape::Int64Utf8View { .. }
            | KeyShape::Int64Int32Utf8View { .. } => {
                let l2_table = LocalStrHashTable::new(agg_mode);
                let parts = (0..output_partitions)
                    .map(|_| FlushedStrPart::default())
                    .collect();
                let reservation =
                    MemoryConsumer::new(format!("VortexAggregateExec[p1:{worker_idx}]"))
                        .register(context.memory_pool());
                Self::Str {
                    l2_table: Box::new(l2_table),
                    parts,
                    byte_hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
                    onpair_scratch: Box::new(OnPairChunkPreAgg::new()),
                    dict_scratch: Box::new(DictStrScratch::default()),
                    dict_values_cache: Box::new(DictValuesCache::default()),
                    reservation,
                    #[cfg(test)]
                    l2_flushes: 0,
                }
            }
        }
    }

    /// Updates the worker's [`MemoryReservation`] when `force` is `true`, on
    /// the first non-zero allocation, or when total allocated bytes drift from
    /// the current reservation by at least [`MEMORY_SYNC_GRANULARITY`].
    fn sync_memory(&mut self, force: bool) -> DataFusionResult<()> {
        let (reservation, bytes) = match self {
            Self::Global(_) => return Ok(()),
            Self::Fixed {
                shards,
                reservation,
                ..
            } => {
                let bytes: usize = shards.iter().map(FixedPhase1Shard::allocated_bytes).sum();
                (reservation, bytes)
            }
            Self::Str {
                l2_table,
                parts,
                onpair_scratch,
                dict_scratch,
                dict_values_cache,
                reservation,
                ..
            } => {
                let parts_bytes: usize = parts.iter().map(FlushedStrPart::allocated_bytes).sum();
                let bytes = l2_table.allocated_bytes()
                    + onpair_scratch.allocated_bytes()
                    + dict_scratch.allocated_bytes()
                    + dict_values_cache.allocated_bytes()
                    + parts_bytes;
                (reservation, bytes)
            }
        };
        let reserved = reservation.size();
        if force
            || (reserved == 0 && bytes > 0)
            || bytes.abs_diff(reserved) >= MEMORY_SYNC_GRANULARITY
        {
            reservation.try_resize(bytes)?;
        }
        Ok(())
    }

    /// Flushes any remaining L2-resident string entries into the `P` output
    /// partition buffers at worker EOF, releases temporary caches, and syncs
    /// the exact memory reservation before Phase 2 handoff.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the final partition
    /// buffer growth exceeds the memory pool.
    fn finish(&mut self, agg_mode: &AggMode) -> DataFusionResult<()> {
        if let Self::Str {
            l2_table,
            parts,
            onpair_scratch,
            dict_scratch,
            dict_values_cache,
            #[cfg(test)]
            l2_flushes,
            ..
        } = self
        {
            let flushed = flush_l2_str_to_parts(l2_table, parts, agg_mode);
            #[cfg(test)]
            if flushed {
                *l2_flushes += 1;
            }
            #[cfg(not(test))]
            let _ = flushed;
            **l2_table = LocalStrHashTable::new(agg_mode);
            **onpair_scratch = OnPairChunkPreAgg::new();
            **dict_scratch = DictStrScratch::default();
            dict_values_cache.clear();
        }
        self.sync_memory(true)
    }

    /// Processes one `VortexScanBatch` into this worker's partitioned state.
    fn ingest_batch(
        &mut self,
        batch: VortexScanBatch,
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
                // Global COUNT(*) needs no struct or column execution at all.
                if matches!(key_shape, KeyShape::Empty) && matches!(agg_mode, AggMode::CountOnly) {
                    if let Self::Global(acc) = self {
                        acc.count = acc.count.wrapping_add(num_rows as u64);
                    }
                    return Ok(());
                }
                // Canonicalize only the outer struct container (zero-copy when already
                // a StructArray; handles Sliced/Masked/Chunked/Constant wrappers while
                // preserving all child column encodings such as DictArray, OnPair, and BitPacked).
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
                match key_shape {
                    KeyShape::Empty => {
                        if let Self::Global(acc) = self {
                            acc.accumulate_vortex_fields(num_rows, agg_mode, &fields, ctx)?;
                        }
                    }
                    KeyShape::SingleInt64 { col_idx } => {
                        let col = &fields[*col_idx];
                        // Zero-alloc 1,024-row L1 FastLanes unpack for non-null
                        // SingleInt64 + Empty/CountOnly (`Q04`, `Q15`).
                        if matches!(agg_mode, AggMode::Empty | AggMode::CountOnly)
                            && col.as_opt::<Constant>().is_none()
                            && matches!(
                                col.validity(),
                                Ok(Validity::NonNullable | Validity::AllValid)
                            )
                            && let Self::Fixed {
                                shards,
                                #[cfg(test)]
                                fastlanes_l1_chunks,
                                ..
                            } = self
                        {
                            let p = shards.len();
                            let mut scratch = [0_i64; FL_CHUNK_SIZE];
                            let handled =
                                unpack_primitive_chunks::<i64, _>(col, &mut scratch, ctx, |vals| {
                                    for &v0 in vals {
                                        let hash = hash_opt_i64(Some(v0));
                                        let part = hash_to_partition(hash, p);
                                        shards[part]
                                            .add_row_single_i64_non_null(hash, v0, agg_mode);
                                    }
                                })
                                .map_err(|e| DataFusionError::External(Box::new(e)))?;
                            if handled {
                                #[cfg(test)]
                                {
                                    *fastlanes_l1_chunks += 1;
                                }
                                return self.sync_memory(false);
                            }
                        }
                        let agg_cols = decode_vortex_agg_cols(&fields, agg_mode, ctx)?;
                        let k0_col = decode_vortex_int_col(col, ctx)?;
                        self.ingest_single_i64(num_rows, &k0_col, agg_mode, &agg_cols);
                    }
                    KeyShape::Int64Int32 {
                        i64_col, i32_src, ..
                    } => {
                        let agg_cols = decode_vortex_agg_cols(&fields, agg_mode, ctx)?;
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
                        let col = &fields[*col_idx];
                        // Compressed-domain OnPair pre-aggregation for SingleUtf8View
                        // under CountOnly / Empty (`Q33`, `Q34`, `Q12`, `Q13`, `Q05`):
                        // collapses duplicate token sequences in L2 before decoding
                        // each unique string once!
                        if matches!(agg_mode, AggMode::Empty | AggMode::CountOnly)
                            && let Some(onpair) = col.as_opt::<OnPair>()
                        {
                            self.ingest_single_str_onpair(&onpair, agg_mode, ctx)?;
                        } else {
                            let agg_cols = decode_vortex_agg_cols(&fields, agg_mode, ctx)?;
                            let str_col = decode_vortex_str_col(col, ctx)?;
                            self.ingest_single_str(num_rows, &str_col, agg_mode, &agg_cols, ctx)?;
                        }
                    }
                    KeyShape::Int64Utf8View {
                        i64_col, str_col, ..
                    } => {
                        let agg_cols = decode_vortex_agg_cols(&fields, agg_mode, ctx)?;
                        let k0_col = decode_vortex_int_col(&fields[*i64_col], ctx)?;
                        let s_col = decode_vortex_str_col(&fields[*str_col], ctx)?;
                        self.ingest_i64_str(num_rows, &k0_col, &s_col, agg_mode, &agg_cols, ctx)?;
                    }
                    KeyShape::Int64Int32Utf8View {
                        i64_col,
                        i32_src,
                        str_col,
                        ..
                    } => {
                        let agg_cols = decode_vortex_agg_cols(&fields, agg_mode, ctx)?;
                        let k0_col = decode_vortex_int_col(&fields[*i64_col], ctx)?;
                        let k1_idx = match *i32_src {
                            Int32KeySource::Column(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt32(i)
                            | Int32KeySource::TimestampSecondsMinuteFromInt64(i) => i,
                        };
                        let k1_col = decode_vortex_int_col(&fields[k1_idx], ctx)?;
                        let s_col = decode_vortex_str_col(&fields[*str_col], ctx)?;
                        self.ingest_i64_i32_str(
                            num_rows,
                            (&k0_col, &k1_col, *i32_src),
                            &s_col,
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
                        if let Self::Global(acc) = self {
                            acc.accumulate_batch(num_rows, agg_mode, &agg_cols);
                        }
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
                        self.ingest_single_str(num_rows, &str_col, agg_mode, &agg_cols, ctx)?;
                    }
                    KeyShape::Int64Utf8View {
                        i64_col, str_col, ..
                    } => {
                        let k0_col = decode_arrow_int_col(&batch, *i64_col)?;
                        let s_col = decode_arrow_str_col(&batch, *str_col)?;
                        self.ingest_i64_str(num_rows, &k0_col, &s_col, agg_mode, &agg_cols, ctx)?;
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
                        self.ingest_i64_i32_str(
                            num_rows,
                            (&k0_col, &k1_col, *i32_src),
                            &s_col,
                            agg_mode,
                            &agg_cols,
                            ctx,
                        )?;
                    }
                }
            }
        }
        self.sync_memory(false)
    }

    /// Ingests a decoded `SingleInt64` batch into this worker's fixed shards.
    fn ingest_single_i64(
        &mut self,
        num_rows: usize,
        k0_col: &DecodedIntCol<'_>,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol<'_>>],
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
            let is_empty = matches!(agg_mode, AggMode::Empty);
            match &mut shards[part] {
                FixedPhase1Shard::TableSingleI64 { table, rows_seen } => {
                    *rows_seen = rows_seen.wrapping_add(num_rows as u64);
                    table.insert_opt(hash, *v, num_rows as u64, is_empty);
                }
                FixedPhase1Shard::ScatteredI64 { pre_table, .. } => {
                    pre_table.insert_opt(hash, *v, num_rows as u64, is_empty);
                }
                FixedPhase1Shard::Table { table, rows_seen } => {
                    *rows_seen = rows_seen.wrapping_add(num_rows as u64);
                    if is_empty {
                        table.insert_empty(hash, key);
                    } else {
                        table.insert_count(hash, key, num_rows);
                    }
                }
                FixedPhase1Shard::Scattered { pre_table, .. } => {
                    if is_empty {
                        pre_table.insert_empty(hash, key);
                    } else {
                        pre_table.insert_count(hash, key, num_rows);
                    }
                }
                FixedPhase1Shard::TableI64I32Count { .. }
                | FixedPhase1Shard::ScatteredI64I32Count { .. } => {}
            }
            return;
        }
        // Tight non-null slice fast path for SingleInt64 + CountOnly / Empty (`Q04`, `Q15`),
        // using compact 16-byte `SingleI64ScatterRow`s when scattered.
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

    /// Ingests a decoded `Int64Int32` batch into this worker's fixed shards
    /// using zero-copy slices for `Q32` (`WatchID`, `ClientIP`, `IsRefresh`,
    /// `ResolutionWidth`).
    fn ingest_i64_i32(
        &mut self,
        num_rows: usize,
        k0_col: &DecodedIntCol<'_>,
        k1_col: &DecodedIntCol<'_>,
        i32_src: Int32KeySource,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol<'_>>],
    ) {
        let Self::Fixed { shards, .. } = self else {
            return;
        };
        let p = shards.len();
        // Tight non-null zero-copy fast path for Q32 (`(i64, i32)` + `COUNT(*), SUM(i16), AVG(i16)`).
        if matches!(i32_src, Int32KeySource::Column(_))
            && let Some(k0_vals) = k0_col.as_non_null_i64_slice()
            && let Some(k1_vals) = k1_col.as_non_null_i32_slice()
            && let AggMode::General(ops) = agg_mode
        {
            let non_count_cols: Vec<&[i16]> = agg_cols
                .iter()
                .filter_map(|opt| opt.as_ref().and_then(DecodedIntCol::as_non_null_i16_slice))
                .collect();
            let total_non_count = ops
                .iter()
                .filter(|op| !matches!(op, AggOp::CountStar))
                .count();
            if total_non_count == 2 && non_count_cols.len() == 2 {
                let v0_vals = non_count_cols[0];
                let v1_vals = non_count_cols[1];
                for r in 0..num_rows {
                    let k0 = k0_vals[r];
                    let k1 = k1_vals[r];
                    let hash = hash_i64_i32(k0, k1, 0);
                    let part = hash_to_partition(hash, p);
                    shards[part].add_row_q32_non_null(
                        hash,
                        k0,
                        k1,
                        (v0_vals[r], v1_vals[r]),
                        ops,
                        agg_mode,
                    );
                }
                return;
            }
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
    /// `AggMode::Empty` or `AggMode::CountOnly` (`Q33`, `Q34`, `Q12`, `Q13`,
    /// `Q05`).
    ///
    /// Collapses duplicate compressed `u16` token sequences in a reusable
    /// chunk-local [`FlatTagTable`] first, then decodes each surviving unique
    /// string ONCE via `decode_row_into`, hashes the decoded UTF-8 with
    /// [`LocalByteHasher`], and inserts `(decoded_bytes, count)` into the
    /// worker's L2 table so cross-chunk/cross-file reconciliation is 100%
    /// SQL-exact.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] if building the compressed view
    /// or decoding any surviving unique row fails.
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
            #[cfg(test)]
            l2_flushes,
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
                let codes = view.row_codes(r);
                insert_row_codes(r, codes, onpair_scratch, byte_hasher);
            }
        } else {
            for r in 0..len {
                if !view.is_valid(r) {
                    null_count = null_count.wrapping_add(1);
                    continue;
                }
                let codes = view.row_codes(r);
                insert_row_codes(r, codes, onpair_scratch, byte_hasher);
            }
        }

        let empty_fixed = FixedKey {
            k0: 0,
            k1: 0,
            null_bits: 0,
        };
        let is_empty_mode = matches!(agg_mode, AggMode::Empty);
        for g in &onpair_scratch.groups {
            onpair_scratch.decode_scratch.clear();
            view.decode_row_into(g.first_row as usize, &mut onpair_scratch.decode_scratch)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let decoded: &[u8] = &onpair_scratch.decode_scratch;
            let hash = byte_hasher.hash_bytes(decoded);
            let delta = if is_empty_mode {
                0
            } else {
                usize::try_from(g.count).expect("chunk group count fits in usize")
            };
            if is_empty_mode {
                let _ = l2_table.get_or_insert(hash, empty_fixed, Some(decoded), false);
            } else {
                l2_table.add_count(hash, empty_fixed, Some(decoded), delta);
            }
            maybe_flush_l2_str(
                l2_table,
                parts,
                agg_mode,
                #[cfg(test)]
                l2_flushes,
            );
        }

        if null_count > 0 {
            let delta = if is_empty_mode {
                0
            } else {
                usize::try_from(null_count).expect("chunk null count fits in usize")
            };
            let idx = l2_table.get_or_insert_inline(
                STR_NULL_HASH,
                empty_fixed,
                LocalStrKey::null(),
                false,
            );
            if !is_empty_mode {
                l2_table.entries[idx].count_or_acc_idx =
                    l2_table.entries[idx].count_or_acc_idx.wrapping_add(delta);
            }
            maybe_flush_l2_str(
                l2_table,
                parts,
                agg_mode,
                #[cfg(test)]
                l2_flushes,
            );
        }

        Ok(())
    }

    /// Ingests a decoded `SingleUtf8View` batch into the worker's bounded
    /// L2-resident string table, caching shared `DictArray::values()` across
    /// chunks via [`DictValuesCache`] and flushing L2 in place whenever
    /// [`PHASE1_STR_L2_FLUSH_ENTRIES`] is reached.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] if Vortex dictionary execution
    /// fails.
    fn ingest_single_str(
        &mut self,
        num_rows: usize,
        str_col: &DecodedStrCol<'_>,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol<'_>>],
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        let Self::Str {
            l2_table,
            parts,
            byte_hasher,
            dict_scratch,
            dict_values_cache,
            #[cfg(test)]
            l2_flushes,
            ..
        } = self
        else {
            return Ok(());
        };
        let empty_fixed = FixedKey {
            k0: 0,
            k1: 0,
            null_bits: 0,
        };
        match str_col {
            // O(1) ConstantArray fast path for Empty / CountOnly.
            DecodedStrCol::Constant(opt)
                if matches!(agg_mode, AggMode::Empty | AggMode::CountOnly) =>
            {
                let bytes = opt.as_deref();
                let hash = hash_opt_bytes_with(byte_hasher, bytes);
                if matches!(agg_mode, AggMode::Empty) {
                    let _ = l2_table.get_or_insert(hash, empty_fixed, bytes, false);
                } else {
                    l2_table.add_count(hash, empty_fixed, bytes, num_rows);
                }
                maybe_flush_l2_str(
                    l2_table,
                    parts,
                    agg_mode,
                    #[cfg(test)]
                    l2_flushes,
                );
            }
            // O(|dict|) DictArray fast path: count occurrences per code in L1,
            // resolve each referenced entry via the shared `DictValuesCache`
            // (zero re-decode, zero re-hash across shared chunks), and
            // pre-aggregate in bounded L2.
            DecodedStrCol::VortexDict {
                source_values,
                codes,
            } if matches!(agg_mode, AggMode::Empty | AggMode::CountOnly) => {
                let cached = dict_values_cache.get_or_decode(source_values, ctx)?;
                let dict_len = cached.values.len();
                let code_counts = dict_scratch.prepare_code_counts(dict_len + 1);
                for code_opt in codes {
                    match code_opt {
                        Some(c) => {
                            let idx = *c as usize;
                            if cached.values_validity.value(idx) {
                                code_counts[idx] += 1;
                            } else {
                                code_counts[dict_len] += 1;
                            }
                        }
                        None => {
                            code_counts[dict_len] += 1;
                        }
                    }
                }
                let is_empty = matches!(agg_mode, AggMode::Empty);
                for (idx, &cnt) in code_counts[..dict_len].iter().enumerate() {
                    if cnt == 0 {
                        continue;
                    }
                    match cached.resolve(idx, byte_hasher) {
                        LazyDictStr::Inline { hash, key } => {
                            let entry_idx =
                                l2_table.get_or_insert_inline(hash, empty_fixed, key, false);
                            if !is_empty {
                                l2_table.entries[entry_idx].count_or_acc_idx = l2_table.entries
                                    [entry_idx]
                                    .count_or_acc_idx
                                    .wrapping_add(cnt);
                            }
                        }
                        LazyDictStr::Long { hash } => {
                            let bytes = Some(varbinview_bytes_at(&cached.values, idx));
                            if is_empty {
                                let _ = l2_table.get_or_insert(hash, empty_fixed, bytes, false);
                            } else {
                                l2_table.add_count(hash, empty_fixed, bytes, cnt);
                            }
                        }
                        LazyDictStr::Null | LazyDictStr::Unresolved => {
                            let entry_idx = l2_table.get_or_insert_inline(
                                STR_NULL_HASH,
                                empty_fixed,
                                LocalStrKey::null(),
                                false,
                            );
                            if !is_empty {
                                l2_table.entries[entry_idx].count_or_acc_idx = l2_table.entries
                                    [entry_idx]
                                    .count_or_acc_idx
                                    .wrapping_add(cnt);
                            }
                        }
                    }
                    maybe_flush_l2_str(
                        l2_table,
                        parts,
                        agg_mode,
                        #[cfg(test)]
                        l2_flushes,
                    );
                }
                let null_cnt = code_counts[dict_len];
                if null_cnt > 0 {
                    let entry_idx = l2_table.get_or_insert_inline(
                        STR_NULL_HASH,
                        empty_fixed,
                        LocalStrKey::null(),
                        false,
                    );
                    if !is_empty {
                        l2_table.entries[entry_idx].count_or_acc_idx = l2_table.entries[entry_idx]
                            .count_or_acc_idx
                            .wrapping_add(null_cnt);
                    }
                    maybe_flush_l2_str(
                        l2_table,
                        parts,
                        agg_mode,
                        #[cfg(test)]
                        l2_flushes,
                    );
                }
            }
            // DictArray with General aggs: resolve via shared `DictValuesCache`.
            DecodedStrCol::VortexDict {
                source_values,
                codes,
            } => {
                let cached = dict_values_cache.get_or_decode(source_values, ctx)?;
                for (r, code_opt) in codes.iter().enumerate() {
                    if let Some(c) = code_opt {
                        let idx = *c as usize;
                        match cached.resolve(idx, byte_hasher) {
                            LazyDictStr::Inline { hash, key } => {
                                l2_table.add_row_inline(
                                    hash,
                                    empty_fixed,
                                    key,
                                    agg_mode,
                                    agg_cols,
                                    r,
                                );
                            }
                            LazyDictStr::Null | LazyDictStr::Unresolved => {
                                l2_table.add_row_inline(
                                    STR_NULL_HASH,
                                    empty_fixed,
                                    LocalStrKey::null(),
                                    agg_mode,
                                    agg_cols,
                                    r,
                                );
                            }
                            LazyDictStr::Long { hash } => {
                                let bytes = Some(varbinview_bytes_at(&cached.values, idx));
                                l2_table.add_row(hash, empty_fixed, bytes, agg_mode, agg_cols, r);
                            }
                        }
                    } else {
                        l2_table.add_row_inline(
                            STR_NULL_HASH,
                            empty_fixed,
                            LocalStrKey::null(),
                            agg_mode,
                            agg_cols,
                            r,
                        );
                    }
                    maybe_flush_l2_str(
                        l2_table,
                        parts,
                        agg_mode,
                        #[cfg(test)]
                        l2_flushes,
                    );
                }
            }
            _ => {
                for r in 0..num_rows {
                    let bytes = str_col.get_bytes(r);
                    let hash = hash_opt_bytes_with(byte_hasher, bytes);
                    l2_table.add_row(hash, empty_fixed, bytes, agg_mode, agg_cols, r);
                    maybe_flush_l2_str(
                        l2_table,
                        parts,
                        agg_mode,
                        #[cfg(test)]
                        l2_flushes,
                    );
                }
            }
        }
        Ok(())
    }

    /// Ingests a decoded `Int64Utf8View` batch into the worker's bounded
    /// L2-resident string table, reusing shared dictionary values/hashes across
    /// chunks via [`DictValuesCache`] (`Q16`, `Q17`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] if Vortex dictionary execution
    /// fails.
    fn ingest_i64_str(
        &mut self,
        num_rows: usize,
        k0_col: &DecodedIntCol<'_>,
        str_col: &DecodedStrCol<'_>,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol<'_>>],
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        let Self::Str {
            l2_table,
            parts,
            byte_hasher,
            dict_values_cache,
            #[cfg(test)]
            l2_flushes,
            ..
        } = self
        else {
            return Ok(());
        };
        match str_col {
            DecodedStrCol::VortexDict {
                source_values,
                codes,
            } => {
                let cached = dict_values_cache.get_or_decode(source_values, ctx)?;
                for (r, code_opt) in codes.iter().enumerate() {
                    let v0 = k0_col.get_i64(r);
                    let fk = FixedKey::from_i64(v0);
                    let i64_h = hash_opt_i64(v0);
                    if let Some(c) = code_opt {
                        let idx = *c as usize;
                        match cached.resolve(idx, byte_hasher) {
                            LazyDictStr::Inline { hash: sh, key } => {
                                let hash = combine_hashes(i64_h, sh);
                                l2_table.add_row_inline(hash, fk, key, agg_mode, agg_cols, r);
                            }
                            LazyDictStr::Null | LazyDictStr::Unresolved => {
                                let hash = combine_hashes(i64_h, STR_NULL_HASH);
                                l2_table.add_row_inline(
                                    hash,
                                    fk,
                                    LocalStrKey::null(),
                                    agg_mode,
                                    agg_cols,
                                    r,
                                );
                            }
                            LazyDictStr::Long { hash: sh } => {
                                let hash = combine_hashes(i64_h, sh);
                                let bytes = Some(varbinview_bytes_at(&cached.values, idx));
                                l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
                            }
                        }
                    } else {
                        let hash = combine_hashes(i64_h, STR_NULL_HASH);
                        l2_table.add_row_inline(
                            hash,
                            fk,
                            LocalStrKey::null(),
                            agg_mode,
                            agg_cols,
                            r,
                        );
                    }
                    maybe_flush_l2_str(
                        l2_table,
                        parts,
                        agg_mode,
                        #[cfg(test)]
                        l2_flushes,
                    );
                }
            }
            DecodedStrCol::Constant(opt) => {
                let bytes = opt.as_deref();
                let sh = hash_opt_bytes_with(byte_hasher, bytes);
                let inline_opt = match bytes {
                    None => Some(LocalStrKey::null()),
                    Some(b) if b.len() <= INLINE_STR_MAX => Some(LocalStrKey::from_inline_bytes(b)),
                    Some(_) => None,
                };
                for r in 0..num_rows {
                    let v0 = k0_col.get_i64(r);
                    let fk = FixedKey::from_i64(v0);
                    let hash = combine_hashes(hash_opt_i64(v0), sh);
                    if let Some(inline_key) = inline_opt {
                        l2_table.add_row_inline(hash, fk, inline_key, agg_mode, agg_cols, r);
                    } else {
                        l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
                    }
                    maybe_flush_l2_str(
                        l2_table,
                        parts,
                        agg_mode,
                        #[cfg(test)]
                        l2_flushes,
                    );
                }
            }
            _ => {
                for r in 0..num_rows {
                    let v0 = k0_col.get_i64(r);
                    let fk = FixedKey::from_i64(v0);
                    let bytes = str_col.get_bytes(r);
                    let hash =
                        combine_hashes(hash_opt_i64(v0), hash_opt_bytes_with(byte_hasher, bytes));
                    l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
                    maybe_flush_l2_str(
                        l2_table,
                        parts,
                        agg_mode,
                        #[cfg(test)]
                        l2_flushes,
                    );
                }
            }
        }
        Ok(())
    }

    /// Ingests a decoded `Int64Int32Utf8View` batch into the worker's bounded
    /// L2-resident string table, reusing shared dictionary values/hashes across
    /// chunks via [`DictValuesCache`] (`Q18`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] if Vortex dictionary execution
    /// fails.
    fn ingest_i64_i32_str(
        &mut self,
        num_rows: usize,
        int_cols: (&DecodedIntCol<'_>, &DecodedIntCol<'_>, Int32KeySource),
        str_col: &DecodedStrCol<'_>,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol<'_>>],
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        let (k0_col, k1_col, i32_src) = int_cols;
        let Self::Str {
            l2_table,
            parts,
            byte_hasher,
            dict_values_cache,
            #[cfg(test)]
            l2_flushes,
            ..
        } = self
        else {
            return Ok(());
        };
        match str_col {
            DecodedStrCol::VortexDict {
                source_values,
                codes,
            } => {
                let cached = dict_values_cache.get_or_decode(source_values, ctx)?;
                for (r, code_opt) in codes.iter().enumerate() {
                    let fk =
                        FixedKey::from_i64_i32(k0_col.get_i64(r), k1_col.get_i32_key(r, i32_src));
                    let int_h = hash_i64_i32(fk.k0, fk.k1, fk.null_bits);
                    if let Some(c) = code_opt {
                        let idx = *c as usize;
                        match cached.resolve(idx, byte_hasher) {
                            LazyDictStr::Inline { hash: sh, key } => {
                                let hash = combine_hashes(int_h, sh);
                                l2_table.add_row_inline(hash, fk, key, agg_mode, agg_cols, r);
                            }
                            LazyDictStr::Null | LazyDictStr::Unresolved => {
                                let hash = combine_hashes(int_h, STR_NULL_HASH);
                                l2_table.add_row_inline(
                                    hash,
                                    fk,
                                    LocalStrKey::null(),
                                    agg_mode,
                                    agg_cols,
                                    r,
                                );
                            }
                            LazyDictStr::Long { hash: sh } => {
                                let hash = combine_hashes(int_h, sh);
                                let bytes = Some(varbinview_bytes_at(&cached.values, idx));
                                l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
                            }
                        }
                    } else {
                        let hash = combine_hashes(int_h, STR_NULL_HASH);
                        l2_table.add_row_inline(
                            hash,
                            fk,
                            LocalStrKey::null(),
                            agg_mode,
                            agg_cols,
                            r,
                        );
                    }
                    maybe_flush_l2_str(
                        l2_table,
                        parts,
                        agg_mode,
                        #[cfg(test)]
                        l2_flushes,
                    );
                }
            }
            DecodedStrCol::Constant(opt) => {
                let bytes = opt.as_deref();
                let sh = hash_opt_bytes_with(byte_hasher, bytes);
                let inline_opt = match bytes {
                    None => Some(LocalStrKey::null()),
                    Some(b) if b.len() <= INLINE_STR_MAX => Some(LocalStrKey::from_inline_bytes(b)),
                    Some(_) => None,
                };
                for r in 0..num_rows {
                    let fk =
                        FixedKey::from_i64_i32(k0_col.get_i64(r), k1_col.get_i32_key(r, i32_src));
                    let hash = combine_hashes(hash_i64_i32(fk.k0, fk.k1, fk.null_bits), sh);
                    if let Some(inline_key) = inline_opt {
                        l2_table.add_row_inline(hash, fk, inline_key, agg_mode, agg_cols, r);
                    } else {
                        l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
                    }
                    maybe_flush_l2_str(
                        l2_table,
                        parts,
                        agg_mode,
                        #[cfg(test)]
                        l2_flushes,
                    );
                }
            }
            _ => {
                for r in 0..num_rows {
                    let fk =
                        FixedKey::from_i64_i32(k0_col.get_i64(r), k1_col.get_i32_key(r, i32_src));
                    let bytes = str_col.get_bytes(r);
                    let hash = combine_hashes(
                        hash_i64_i32(fk.k0, fk.k1, fk.null_bits),
                        hash_opt_bytes_with(byte_hasher, bytes),
                    );
                    l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
                    maybe_flush_l2_str(
                        l2_table,
                        parts,
                        agg_mode,
                        #[cfg(test)]
                        l2_flushes,
                    );
                }
            }
        }
        Ok(())
    }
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
                    AggOp::CountStar | AggOp::Sum { .. } => cmp_opt(
                        sa.finalize_i64(op),
                        sb.finalize_i64(op),
                        top_k.descending,
                        top_k.nulls_first,
                        |x, y| x.cmp(&y),
                    ),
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
                    AggOp::CountStar | AggOp::Sum { .. } => cmp_opt(
                        sa.finalize_i64(op),
                        sb.finalize_i64(op),
                        top_k.descending,
                        top_k.nulls_first,
                        |x, y| x.cmp(&y),
                    ),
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
                    AggOp::CountStar | AggOp::Sum { .. } => {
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
/// `COUNT(*)` (`AggMode::CountOnly`) column.
///
/// Caches the current K-th worst count in a local register so 99.999% of
/// entries are rejected in a single integer comparison with zero heap work.
fn select_top_k_count_only(
    len: usize,
    limit: usize,
    descending: bool,
    get_count: impl Fn(usize) -> usize,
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
/// register-threshold fast path when sorting on `CountOnly`.
fn select_top_k_fixed(
    entries: &[FixedEntry],
    acc_slots: &[AccSlot],
    key_shape: &KeyShape,
    agg_mode: &AggMode,
    tk: TopKSpec,
) -> Vec<usize> {
    if matches!(agg_mode, AggMode::CountOnly) && tk.sort_col_idx == key_shape.num_keys() {
        select_top_k_count_only(entries.len(), tk.limit, tk.descending, |i| {
            entries[i].count_or_acc_idx
        })
    } else {
        select_top_k_indices(entries.len(), tk.limit, |a, b| {
            cmp_fixed_entry(&entries[a], &entries[b], acc_slots, key_shape, agg_mode, tk)
        })
    }
}

/// Selects the Top-K indices from `entries` for string-keyed entries, using the
/// register-threshold fast path when sorting on `CountOnly`.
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
            entries[i].count_or_acc_idx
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

/// Folds entries from a Phase 1 [`SingleI64Table`] belonging to sub-bucket `sb`
/// into `dst`.
fn fold_single_i64_table_sub_bucket(
    src: &SingleI64Table,
    sb: usize,
    is_empty: bool,
    dst: &mut SingleI64Table,
) {
    src.table.for_each(|&slot| {
        let h = hash_opt_i64(Some(slot.key));
        if hash_to_sub_bucket(h) == sb {
            if is_empty {
                dst.insert_non_null_empty(h, slot.key);
            } else {
                dst.insert_non_null_count(h, slot.key, slot.count);
            }
        }
    });
    if src.has_null && hash_to_sub_bucket(hash_opt_i64(None)) == sb {
        dst.insert_null(if is_empty { 0 } else { src.null_count });
    }
}

/// Folds entries from a Phase 1 [`Int64Int32CountTable`] belonging to
/// sub-bucket `sb` into `dst`.
fn fold_i64_i32_count_table_sub_bucket(
    src: &Int64Int32CountTable,
    sb: usize,
    is_empty: bool,
    dst: &mut Int64Int32CountTable,
) {
    src.table.for_each(|&slot| {
        let h = hash_i64_i32(slot.k0, slot.k1, slot.null_bits);
        if hash_to_sub_bucket(h) == sb {
            if is_empty {
                dst.insert_empty(h, slot.fixed_key());
            } else {
                dst.insert_count(h, slot.fixed_key(), slot.count);
            }
        }
    });
}

/// Materializes a slice of 16-byte [`SingleI64Slot`]s (plus an optional SQL
/// `NULL` group count) into an Arrow [`RecordBatch`].
///
/// # Errors
///
/// Returns [`DataFusionError::ArrowError`] if building the [`RecordBatch`]
/// fails.
fn materialize_single_i64_batch(
    slots: &[SingleI64Slot],
    null_row: Option<u64>,
    agg_mode: &AggMode,
    schema: &SchemaRef,
) -> DataFusionResult<RecordBatch> {
    let n = slots.len() + usize::from(null_row.is_some());
    let mut columns: Vec<arrow::array::ArrayRef> = Vec::with_capacity(schema.fields().len());
    let mut kb = Int64Builder::with_capacity(n);
    for s in slots {
        kb.append_value(s.key);
    }
    if null_row.is_some() {
        kb.append_null();
    }
    columns.push(Arc::new(kb.finish()));
    if matches!(agg_mode, AggMode::CountOnly) {
        let mut cb = Int64Builder::with_capacity(n);
        for s in slots {
            cb.append_value(s.count.cast_signed());
        }
        if let Some(nc) = null_row {
            cb.append_value(nc.cast_signed());
        }
        columns.push(Arc::new(cb.finish()));
    }
    RecordBatch::try_new(Arc::clone(schema), columns).map_err(DataFusionError::from)
}

/// Materializes a slice of 24-byte [`Int64Int32CountSlot`]s into an Arrow
/// [`RecordBatch`].
///
/// # Errors
///
/// Returns [`DataFusionError::ArrowError`] if building the [`RecordBatch`]
/// fails.
fn materialize_i64_i32_count_batch(
    slots: &[Int64Int32CountSlot],
    output_order: [KeySlot; 2],
    agg_mode: &AggMode,
    schema: &SchemaRef,
) -> DataFusionResult<RecordBatch> {
    let n = slots.len();
    let mut columns: Vec<arrow::array::ArrayRef> = Vec::with_capacity(schema.fields().len());
    for slot in output_order {
        match slot {
            KeySlot::Int64 => {
                let mut b = Int64Builder::with_capacity(n);
                for s in slots {
                    b.append_option((s.null_bits & 1 == 0).then_some(s.k0));
                }
                columns.push(Arc::new(b.finish()));
            }
            KeySlot::Int32 => {
                let mut b = Int32Builder::with_capacity(n);
                for s in slots {
                    b.append_option((s.null_bits & 2 == 0).then_some(s.k1));
                }
                columns.push(Arc::new(b.finish()));
            }
            KeySlot::Utf8 => {}
        }
    }
    if matches!(agg_mode, AggMode::CountOnly) {
        let mut cb = Int64Builder::with_capacity(n);
        for s in slots {
            cb.append_value(s.count.cast_signed());
        }
        columns.push(Arc::new(cb.finish()));
    }
    RecordBatch::try_new(Arc::clone(schema), columns).map_err(DataFusionError::from)
}

/// Selects at most `tk.limit` (+ optional `NULL`) Top-K candidate entries from
/// a [`SingleI64Table`] and appends them to `top_k_entries`.
fn push_single_i64_top_k_candidates(
    table: &SingleI64Table,
    slots_buf: &mut Vec<SingleI64Slot>,
    key_shape: &KeyShape,
    agg_mode: &AggMode,
    tk: TopKSpec,
    top_k_entries: &mut Vec<FixedEntry>,
) {
    slots_buf.clear();
    table.table.for_each(|&s| slots_buf.push(s));
    if matches!(agg_mode, AggMode::CountOnly) && tk.sort_col_idx == 1 {
        let top_idx = select_top_k_count_only(slots_buf.len(), tk.limit, tk.descending, |i| {
            usize::try_from(slots_buf[i].count).unwrap_or(usize::MAX)
        });
        for idx in top_idx {
            let s = slots_buf[idx];
            top_k_entries.push(FixedEntry {
                hash: hash_opt_i64(Some(s.key)),
                key: FixedKey::from_i64(Some(s.key)),
                count_or_acc_idx: usize::try_from(s.count).unwrap_or(usize::MAX),
            });
        }
        if table.has_null {
            top_k_entries.push(FixedEntry {
                hash: hash_opt_i64(None),
                key: FixedKey::from_i64(None),
                count_or_acc_idx: usize::try_from(table.null_count).unwrap_or(usize::MAX),
            });
        }
    } else {
        let mut candidates = Vec::with_capacity(slots_buf.len() + usize::from(table.has_null));
        for &s in slots_buf.iter() {
            candidates.push(FixedEntry {
                hash: hash_opt_i64(Some(s.key)),
                key: FixedKey::from_i64(Some(s.key)),
                count_or_acc_idx: usize::try_from(s.count).unwrap_or(usize::MAX),
            });
        }
        if table.has_null {
            candidates.push(FixedEntry {
                hash: hash_opt_i64(None),
                key: FixedKey::from_i64(None),
                count_or_acc_idx: usize::try_from(table.null_count).unwrap_or(usize::MAX),
            });
        }
        let top_idx = select_top_k_fixed(&candidates, &[], key_shape, agg_mode, tk);
        for idx in top_idx {
            top_k_entries.push(candidates[idx]);
        }
    }
}

/// Selects at most `tk.limit` Top-K candidate entries from an
/// [`Int64Int32CountTable`] and appends them to `top_k_entries`.
fn push_i64_i32_count_top_k_candidates(
    table: &Int64Int32CountTable,
    slots_buf: &mut Vec<Int64Int32CountSlot>,
    key_shape: &KeyShape,
    agg_mode: &AggMode,
    tk: TopKSpec,
    top_k_entries: &mut Vec<FixedEntry>,
) {
    slots_buf.clear();
    table.table.for_each(|&s| slots_buf.push(s));
    if matches!(agg_mode, AggMode::CountOnly) && tk.sort_col_idx == 2 {
        let top_idx = select_top_k_count_only(slots_buf.len(), tk.limit, tk.descending, |i| {
            usize::try_from(slots_buf[i].count).unwrap_or(usize::MAX)
        });
        for idx in top_idx {
            let s = slots_buf[idx];
            top_k_entries.push(FixedEntry {
                hash: hash_i64_i32(s.k0, s.k1, s.null_bits),
                key: s.fixed_key(),
                count_or_acc_idx: usize::try_from(s.count).unwrap_or(usize::MAX),
            });
        }
    } else {
        let mut candidates = Vec::with_capacity(slots_buf.len());
        for &s in slots_buf.iter() {
            candidates.push(FixedEntry {
                hash: hash_i64_i32(s.k0, s.k1, s.null_bits),
                key: s.fixed_key(),
                count_or_acc_idx: usize::try_from(s.count).unwrap_or(usize::MAX),
            });
        }
        let top_idx = select_top_k_fixed(&candidates, &[], key_shape, agg_mode, tk);
        for idx in top_idx {
            top_k_entries.push(candidates[idx]);
        }
    }
}

/// Dedicated 1-hop 16-byte Phase 2 stream for `KeyShape::SingleInt64` under
/// `AggMode::Empty` or `AggMode::CountOnly` (`Q04`, `Q15`).
///
/// Reuses a single L2-resident [`SingleI64Table`] (`16 B/slot`) across all 32
/// sub-buckets with 16-slot AMAC software prefetching, cooperatively yielding
/// Tokio budget every [`PHASE2_YIELD_STRIDE`] entries (in both non-scattered
/// and scattered modes) and per sub-bucket so streams remain cancellable.
///
/// Phase 1 [`MemoryReservation`]s (`reservations`) are held until all Phase 1
/// shards have been consumed and dropped before final emission; Phase 2 table,
/// `slots_buf`, and Top-K scratch buffers are charged to the Phase 2
/// [`MemoryReservation`] before growth.
///
/// # Errors
///
/// Yields [`DataFusionError::ResourcesExhausted`] if reserving the Phase 2
/// hash table, `slots_buf`, or Top-K scratch buffers exceeds the query memory
/// pool, or [`DataFusionError::ArrowError`] if output batch construction fails.
#[allow(
    clippy::too_many_arguments,
    reason = "internal Phase 2 stream constructor"
)]
fn stream_phase2_single_i64(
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
        #[cfg(test)]
        SINGLE_I64_ONE_HOP_PHASE2_CALLS
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let is_empty_mode = matches!(&agg_mode, AggMode::Empty);
        let any_scattered = shards
            .iter()
            .any(|s| matches!(s, FixedPhase1Shard::ScatteredI64 { .. }));
        let reservation = MemoryConsumer::new(format!("VortexAggregateExec[p2:{partition}]"))
            .register(context.memory_pool());
        let mut table = SingleI64Table::new();
        let mut slots_buf: Vec<SingleI64Slot> = Vec::new();

        if !any_scattered {
            for shard in shards {
                if let FixedPhase1Shard::TableSingleI64 { table: src, .. } = shard {
                    let needed_buf_bytes = src
                        .table
                        .len()
                        .saturating_mul(size_of::<SingleI64Slot>())
                        .max(slots_buf.capacity() * size_of::<SingleI64Slot>());
                    reservation.try_resize(table.allocated_bytes().saturating_add(needed_buf_bytes))?;
                    slots_buf.clear();
                    src.table.for_each(|&s| slots_buf.push(s));
                    for chunk in slots_buf.chunks(PHASE2_YIELD_STRIDE) {
                        for (i, s) in chunk.iter().enumerate() {
                            if let Some(next) = chunk.get(i + PREFETCH_LOOKAHEAD) {
                                table.prefetch(hash_opt_i64(Some(next.key)));
                            }
                            let h = hash_opt_i64(Some(s.key));
                            if is_empty_mode {
                                table.insert_non_null_empty(h, s.key);
                            } else {
                                table.insert_non_null_count(h, s.key, s.count);
                            }
                        }
                        reservation.try_resize(
                            table
                                .allocated_bytes()
                                .saturating_add(slots_buf.capacity() * size_of::<SingleI64Slot>()),
                        )?;
                        tokio::task::consume_budget().await;
                    }
                    if src.has_null {
                        table.insert_null(if is_empty_mode { 0 } else { src.null_count });
                    }
                }
            }
            drop(reservations);
            if table.is_empty() {
                return;
            }
            let needed_slots_bytes = table
                .table
                .len()
                .saturating_mul(size_of::<SingleI64Slot>())
                .max(slots_buf.capacity() * size_of::<SingleI64Slot>());
            if let Some(tk) = top_k {
                let est_top_k_bytes = tk.limit.saturating_add(1).saturating_mul(size_of::<FixedEntry>());
                reservation.try_resize(
                    table
                        .allocated_bytes()
                        .saturating_add(needed_slots_bytes)
                        .saturating_add(est_top_k_bytes),
                )?;
                let mut top_k_entries = Vec::new();
                push_single_i64_top_k_candidates(
                    &table,
                    &mut slots_buf,
                    &key_shape,
                    &agg_mode,
                    tk,
                    &mut top_k_entries,
                );
                reservation.try_resize(
                    table
                        .allocated_bytes()
                        .saturating_add(slots_buf.capacity() * size_of::<SingleI64Slot>())
                        .saturating_add(top_k_entries.capacity() * size_of::<FixedEntry>()),
                )?;
                let top_idx =
                    select_top_k_fixed(&top_k_entries, &[], &key_shape, &agg_mode, tk);
                let selected: Vec<FixedEntry> =
                    top_idx.into_iter().map(|i| top_k_entries[i]).collect();
                let batch =
                    materialize_fixed_batch(&selected, &[], &key_shape, &agg_mode, &schema)?;
                baseline.record_output(batch.num_rows());
                yield batch;
                return;
            }
            reservation.try_resize(table.allocated_bytes().saturating_add(needed_slots_bytes))?;
            slots_buf.clear();
            table.table.for_each(|&s| slots_buf.push(s));
            let mut pending_null = table.has_null.then_some(table.null_count);
            for chunk in slots_buf.chunks(OUTPUT_BATCH_ROWS) {
                let batch = materialize_single_i64_batch(chunk, None, &agg_mode, &schema)?;
                baseline.record_output(batch.num_rows());
                yield batch;
                tokio::task::consume_budget().await;
            }
            if let Some(nc) = pending_null.take() {
                let batch = materialize_single_i64_batch(&[], Some(nc), &agg_mode, &schema)?;
                baseline.record_output(batch.num_rows());
                yield batch;
            }
            return;
        }

        let mut top_k_entries: Vec<FixedEntry> = Vec::new();
        let mut processed = 0_usize;

        for sb in 0..FIXED_SUB_BUCKETS {
            table.clear_for_reuse();
            for shard in &shards {
                match shard {
                    FixedPhase1Shard::TableSingleI64 { table: src, .. } => {
                        fold_single_i64_table_sub_bucket(src, sb, is_empty_mode, &mut table);
                    }
                    FixedPhase1Shard::ScatteredI64 {
                        pre_table,
                        sub_rows,
                    } => {
                        fold_single_i64_table_sub_bucket(pre_table, sb, is_empty_mode, &mut table);
                        let rows = &sub_rows[sb];
                        if is_empty_mode {
                            for (i, r) in rows.iter().enumerate() {
                                if let Some(next) = rows.get(i + PREFETCH_LOOKAHEAD) {
                                    table.prefetch(next.hash);
                                }
                                table.insert_non_null_empty(r.hash, r.k0);
                                processed += 1;
                                if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                    tokio::task::consume_budget().await;
                                }
                            }
                        } else {
                            for (i, r) in rows.iter().enumerate() {
                                if let Some(next) = rows.get(i + PREFETCH_LOOKAHEAD) {
                                    table.prefetch(next.hash);
                                }
                                table.insert_non_null_count(r.hash, r.k0, 1);
                                processed += 1;
                                if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                    tokio::task::consume_budget().await;
                                }
                            }
                        }
                    }
                    _ => {}
                }
                reservation.try_resize(
                    table.allocated_bytes()
                        + slots_buf.capacity() * size_of::<SingleI64Slot>()
                        + top_k_entries.capacity() * size_of::<FixedEntry>(),
                )?;
            }
            if !table.is_empty() {
                let needed_slots_bytes = table
                    .table
                    .len()
                    .saturating_mul(size_of::<SingleI64Slot>())
                    .max(slots_buf.capacity() * size_of::<SingleI64Slot>());
                reservation.try_resize(
                    table
                        .allocated_bytes()
                        .saturating_add(needed_slots_bytes)
                        .saturating_add(top_k_entries.capacity() * size_of::<FixedEntry>()),
                )?;
                if let Some(tk) = top_k {
                    push_single_i64_top_k_candidates(
                        &table,
                        &mut slots_buf,
                        &key_shape,
                        &agg_mode,
                        tk,
                        &mut top_k_entries,
                    );
                    reservation.try_resize(
                        table
                            .allocated_bytes()
                            .saturating_add(slots_buf.capacity() * size_of::<SingleI64Slot>())
                            .saturating_add(top_k_entries.capacity() * size_of::<FixedEntry>()),
                    )?;
                } else {
                    slots_buf.clear();
                    table.table.for_each(|&s| slots_buf.push(s));
                    let mut pending_null = table.has_null.then_some(table.null_count);
                    for chunk in slots_buf.chunks(OUTPUT_BATCH_ROWS) {
                        let batch = materialize_single_i64_batch(chunk, None, &agg_mode, &schema)?;
                        baseline.record_output(batch.num_rows());
                        yield batch;
                        tokio::task::consume_budget().await;
                    }
                    if let Some(nc) = pending_null.take() {
                        let batch =
                            materialize_single_i64_batch(&[], Some(nc), &agg_mode, &schema)?;
                        baseline.record_output(batch.num_rows());
                        yield batch;
                    }
                }
            }
            tokio::task::consume_budget().await;
        }

        drop(shards);
        drop(reservations);

        if let Some(tk) = top_k && !top_k_entries.is_empty() {
            let top_idx = select_top_k_fixed(&top_k_entries, &[], &key_shape, &agg_mode, tk);
            let selected: Vec<FixedEntry> =
                top_idx.into_iter().map(|i| top_k_entries[i]).collect();
            let batch =
                materialize_fixed_batch(&selected, &[], &key_shape, &agg_mode, &schema)?;
            baseline.record_output(batch.num_rows());
            yield batch;
        }
    };
    Box::pin(RecordBatchStreamAdapter::new(out_schema, stream))
}

/// Dedicated 1-hop 24-byte Phase 2 stream for `KeyShape::Int64Int32` under
/// `AggMode::Empty` or `AggMode::CountOnly` (`Q08`).
///
/// Reuses a single L2/L3-resident [`Int64Int32CountTable`] (`24 B/slot`) across
/// all 32 sub-buckets with 16-slot AMAC software prefetching, cooperatively
/// yielding Tokio budget every [`PHASE2_YIELD_STRIDE`] entries (in both
/// non-scattered and scattered modes) and per sub-bucket so streams remain
/// cancellable.
///
/// Phase 1 [`MemoryReservation`]s (`reservations`) are held until all Phase 1
/// shards have been consumed and dropped before final emission; Phase 2 table,
/// `slots_buf`, and Top-K scratch buffers are charged to the Phase 2
/// [`MemoryReservation`] before growth.
///
/// # Errors
///
/// Yields [`DataFusionError::ResourcesExhausted`] if reserving the Phase 2
/// hash table, `slots_buf`, or Top-K scratch buffers exceeds the query memory
/// pool, or [`DataFusionError::ArrowError`] if output batch construction fails.
#[allow(
    clippy::too_many_arguments,
    reason = "internal Phase 2 stream constructor"
)]
fn stream_phase2_i64_i32_count(
    shards: Vec<FixedPhase1Shard>,
    reservations: Vec<MemoryReservation>,
    key_shape: KeyShape,
    output_order: [KeySlot; 2],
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
        let is_empty_mode = matches!(&agg_mode, AggMode::Empty);
        let any_scattered = shards
            .iter()
            .any(|s| matches!(s, FixedPhase1Shard::ScatteredI64I32Count { .. }));
        let reservation = MemoryConsumer::new(format!("VortexAggregateExec[p2:{partition}]"))
            .register(context.memory_pool());
        let mut table = Int64Int32CountTable::new();
        let mut slots_buf: Vec<Int64Int32CountSlot> = Vec::new();

        if !any_scattered {
            for shard in shards {
                if let FixedPhase1Shard::TableI64I32Count { table: src, .. } = shard {
                    let needed_buf_bytes = src
                        .table
                        .len()
                        .saturating_mul(size_of::<Int64Int32CountSlot>())
                        .max(slots_buf.capacity() * size_of::<Int64Int32CountSlot>());
                    reservation.try_resize(table.allocated_bytes().saturating_add(needed_buf_bytes))?;
                    slots_buf.clear();
                    src.table.for_each(|&s| slots_buf.push(s));
                    for chunk in slots_buf.chunks(PHASE2_YIELD_STRIDE) {
                        for (i, s) in chunk.iter().enumerate() {
                            if let Some(next) = chunk.get(i + PREFETCH_LOOKAHEAD) {
                                table.prefetch(hash_i64_i32(next.k0, next.k1, next.null_bits));
                            }
                            let h = hash_i64_i32(s.k0, s.k1, s.null_bits);
                            if is_empty_mode {
                                table.insert_empty(h, s.fixed_key());
                            } else {
                                table.insert_count(h, s.fixed_key(), s.count);
                            }
                        }
                        reservation.try_resize(
                            table.allocated_bytes().saturating_add(
                                slots_buf.capacity() * size_of::<Int64Int32CountSlot>(),
                            ),
                        )?;
                        tokio::task::consume_budget().await;
                    }
                }
            }
            drop(reservations);
            if table.is_empty() {
                return;
            }
            let needed_slots_bytes = table
                .table
                .len()
                .saturating_mul(size_of::<Int64Int32CountSlot>())
                .max(slots_buf.capacity() * size_of::<Int64Int32CountSlot>());
            if let Some(tk) = top_k {
                let est_top_k_bytes = tk.limit.saturating_mul(size_of::<FixedEntry>());
                reservation.try_resize(
                    table
                        .allocated_bytes()
                        .saturating_add(needed_slots_bytes)
                        .saturating_add(est_top_k_bytes),
                )?;
                let mut top_k_entries = Vec::new();
                push_i64_i32_count_top_k_candidates(
                    &table,
                    &mut slots_buf,
                    &key_shape,
                    &agg_mode,
                    tk,
                    &mut top_k_entries,
                );
                reservation.try_resize(
                    table
                        .allocated_bytes()
                        .saturating_add(slots_buf.capacity() * size_of::<Int64Int32CountSlot>())
                        .saturating_add(top_k_entries.capacity() * size_of::<FixedEntry>()),
                )?;
                let top_idx =
                    select_top_k_fixed(&top_k_entries, &[], &key_shape, &agg_mode, tk);
                let selected: Vec<FixedEntry> =
                    top_idx.into_iter().map(|i| top_k_entries[i]).collect();
                let batch =
                    materialize_fixed_batch(&selected, &[], &key_shape, &agg_mode, &schema)?;
                baseline.record_output(batch.num_rows());
                yield batch;
                return;
            }
            reservation.try_resize(table.allocated_bytes().saturating_add(needed_slots_bytes))?;
            slots_buf.clear();
            table.table.for_each(|&s| slots_buf.push(s));
            for chunk in slots_buf.chunks(OUTPUT_BATCH_ROWS) {
                let batch =
                    materialize_i64_i32_count_batch(chunk, output_order, &agg_mode, &schema)?;
                baseline.record_output(batch.num_rows());
                yield batch;
                tokio::task::consume_budget().await;
            }
            return;
        }

        let mut top_k_entries: Vec<FixedEntry> = Vec::new();
        let mut processed = 0_usize;

        for sb in 0..FIXED_SUB_BUCKETS {
            table.clear_for_reuse();
            for shard in &shards {
                match shard {
                    FixedPhase1Shard::TableI64I32Count { table: src, .. } => {
                        fold_i64_i32_count_table_sub_bucket(src, sb, is_empty_mode, &mut table);
                    }
                    FixedPhase1Shard::ScatteredI64I32Count {
                        pre_table,
                        sub_rows,
                    } => {
                        fold_i64_i32_count_table_sub_bucket(
                            pre_table,
                            sb,
                            is_empty_mode,
                            &mut table,
                        );
                        let rows = &sub_rows[sb];
                        if is_empty_mode {
                            for (i, r) in rows.iter().enumerate() {
                                if let Some(next) = rows.get(i + PREFETCH_LOOKAHEAD) {
                                    table.prefetch(next.hash);
                                }
                                table.insert_empty(r.hash, r.fixed_key());
                                processed += 1;
                                if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                    tokio::task::consume_budget().await;
                                }
                            }
                        } else {
                            for (i, r) in rows.iter().enumerate() {
                                if let Some(next) = rows.get(i + PREFETCH_LOOKAHEAD) {
                                    table.prefetch(next.hash);
                                }
                                table.insert_count(r.hash, r.fixed_key(), 1);
                                processed += 1;
                                if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                    tokio::task::consume_budget().await;
                                }
                            }
                        }
                    }
                    _ => {}
                }
                reservation.try_resize(
                    table.allocated_bytes()
                        + slots_buf.capacity() * size_of::<Int64Int32CountSlot>()
                        + top_k_entries.capacity() * size_of::<FixedEntry>(),
                )?;
            }
            if !table.is_empty() {
                let needed_slots_bytes = table
                    .table
                    .len()
                    .saturating_mul(size_of::<Int64Int32CountSlot>())
                    .max(slots_buf.capacity() * size_of::<Int64Int32CountSlot>());
                reservation.try_resize(
                    table
                        .allocated_bytes()
                        .saturating_add(needed_slots_bytes)
                        .saturating_add(top_k_entries.capacity() * size_of::<FixedEntry>()),
                )?;
                if let Some(tk) = top_k {
                    push_i64_i32_count_top_k_candidates(
                        &table,
                        &mut slots_buf,
                        &key_shape,
                        &agg_mode,
                        tk,
                        &mut top_k_entries,
                    );
                    reservation.try_resize(
                        table
                            .allocated_bytes()
                            .saturating_add(slots_buf.capacity() * size_of::<Int64Int32CountSlot>())
                            .saturating_add(top_k_entries.capacity() * size_of::<FixedEntry>()),
                    )?;
                } else {
                    slots_buf.clear();
                    table.table.for_each(|&s| slots_buf.push(s));
                    for chunk in slots_buf.chunks(OUTPUT_BATCH_ROWS) {
                        let batch = materialize_i64_i32_count_batch(
                            chunk,
                            output_order,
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

        if let Some(tk) = top_k && !top_k_entries.is_empty() {
            let top_idx = select_top_k_fixed(&top_k_entries, &[], &key_shape, &agg_mode, tk);
            let selected: Vec<FixedEntry> =
                top_idx.into_iter().map(|i| top_k_entries[i]).collect();
            let batch =
                materialize_fixed_batch(&selected, &[], &key_shape, &agg_mode, &schema)?;
            baseline.record_output(batch.num_rows());
            yield batch;
        }
    };
    Box::pin(RecordBatchStreamAdapter::new(out_schema, stream))
}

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
    if matches!(&agg_mode, AggMode::Empty | AggMode::CountOnly) {
        match &key_shape {
            KeyShape::SingleInt64 { .. } => {
                return stream_phase2_single_i64(
                    shards,
                    reservations,
                    key_shape,
                    agg_mode,
                    top_k,
                    schema,
                    context,
                    partition,
                    baseline,
                );
            }
            KeyShape::Int64Int32 { output_order, .. } => {
                let output_order = *output_order;
                return stream_phase2_i64_i32_count(
                    shards,
                    reservations,
                    key_shape,
                    output_order,
                    agg_mode,
                    top_k,
                    schema,
                    context,
                    partition,
                    baseline,
                );
            }
            _ => {}
        }
    }
    let out_schema = Arc::clone(&schema);
    let stream = async_stream::try_stream! {
        let _timer = baseline.elapsed_compute().timer();
        let any_scattered = shards.iter().any(|s| {
            matches!(
                s,
                FixedPhase1Shard::Scattered { .. }
                    | FixedPhase1Shard::ScatteredI64 { .. }
                    | FixedPhase1Shard::ScatteredI64I32Count { .. }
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
                    let entries = &table.entries;
                    match &agg_mode {
                        AggMode::Empty => {
                            for (i, e) in entries.iter().enumerate() {
                                if let Some(next) = entries.get(i + PREFETCH_LOOKAHEAD) {
                                    merged.prefetch(next.hash);
                                }
                                merged.insert_empty(e.hash, e.key);
                                processed += 1;
                                if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                    tokio::task::consume_budget().await;
                                }
                            }
                        }
                        AggMode::CountOnly => {
                            for (i, e) in entries.iter().enumerate() {
                                if let Some(next) = entries.get(i + PREFETCH_LOOKAHEAD) {
                                    merged.prefetch(next.hash);
                                }
                                merged.insert_count(e.hash, e.key, e.count_or_acc_idx);
                                processed += 1;
                                if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                    tokio::task::consume_budget().await;
                                }
                            }
                        }
                        AggMode::General(ops) => {
                            for (i, e) in entries.iter().enumerate() {
                                if let Some(next) = entries.get(i + PREFETCH_LOOKAHEAD) {
                                    merged.prefetch(next.hash);
                                }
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
                    FixedPhase1Shard::TableSingleI64 { .. }
                    | FixedPhase1Shard::ScatteredI64 { .. }
                    | FixedPhase1Shard::TableI64I32Count { .. }
                    | FixedPhase1Shard::ScatteredI64I32Count { .. } => {}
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
                                    if let Some(next) = rows.get(i + PREFETCH_LOOKAHEAD) {
                                        table.prefetch(next.hash);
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
                                    if let Some(next) = rows.get(i + PREFETCH_LOOKAHEAD) {
                                        table.prefetch(next.hash);
                                    }
                                    table.insert_count(r.hash, r.fixed_key(), 1);
                                    processed += 1;
                                    if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                        tokio::task::consume_budget().await;
                                    }
                                }
                            }
                            AggMode::General(ops) => match sub_vals {
                                ScatterVals::None => {
                                    for (i, r) in rows.iter().enumerate() {
                                        if let Some(next) = rows.get(i + PREFETCH_LOOKAHEAD) {
                                            table.prefetch(next.hash);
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
                                        if let Some(next) = rows.get(i + PREFETCH_LOOKAHEAD) {
                                            table.prefetch(next.hash);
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
                                        if let Some(next) = rows.get(i + PREFETCH_LOOKAHEAD) {
                                            table.prefetch(next.hash);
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
                                        if let Some(next) = rows.get(i + PREFETCH_LOOKAHEAD) {
                                            table.prefetch(next.hash);
                                        }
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

/// Streams Phase 2 results incrementally for one string-keyed output partition
/// without copying any string bytes and without re-hashing.
///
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
    reason = "internal Phase 2 stream constructor"
)]
fn stream_phase2_str(
    mut shards: Vec<FlushedStrPart>,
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
        let total_entries: usize = shards.iter().map(|s| s.entries.len()).sum();
        if total_entries == 0 {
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
        let reservation = MemoryConsumer::new(format!("VortexAggregateExec[p2:{partition}]"))
            .register(context.memory_pool());

        if total_entries <= STR_SUB_BUCKET_THRESHOLD {
            let estimated: usize = shards.iter().map(|s| s.entries.len()).max().unwrap_or(0);
            let mut merged = MergedStrHashTable::new(&agg_mode, arenas, estimated);
            reservation.try_resize(merged.table_only_allocated_bytes())?;

            let mut processed = 0_usize;
            for (worker_idx, shard) in shards.into_iter().enumerate() {
                let worker_idx_u32 = u32::try_from(worker_idx).expect("worker count fits in u32");
                let entries = &shard.entries;
                for (i, &entry) in entries.iter().enumerate() {
                    if let Some(next) = entries.get(i + PREFETCH_LOOKAHEAD) {
                        merged.prefetch(next.hash);
                        if let Some(off) = next.key.str_key.arena_offset() {
                            prefetch_slice_element(&merged.arenas[worker_idx], off);
                        }
                    }
                    merged.merge_entry(worker_idx_u32, entry, &agg_mode, &shard.acc_slots);
                    processed += 1;
                    if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                        tokio::task::consume_budget().await;
                    }
                }
                reservation.try_resize(merged.table_only_allocated_bytes())?;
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
                let selected: Vec<StrEntry<MergedStrKey>> =
                    top_idx.into_iter().map(|i| merged.entries[i]).collect();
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

        let mut top_k_entries: Vec<StrEntry<MergedStrKey>> = Vec::new();
        let mut top_k_accs: Vec<AccSlot> = Vec::new();
        let mut processed = 0_usize;

        for refs in &sub_refs {
            if refs.is_empty() {
                continue;
            }
            merged.clear_for_reuse();
            for (i, &(w_idx, e_idx)) in refs.iter().enumerate() {
                if let Some(&(next_w, next_e)) = refs.get(i + PREFETCH_LOOKAHEAD) {
                    let next_shard = &shards[next_w as usize];
                    prefetch_slice_element(&next_shard.entries, next_e as usize);
                    if let Some(next_entry) = next_shard.entries.get(next_e as usize) {
                        merged.prefetch(next_entry.hash);
                        if let Some(off) = next_entry.key.str_key.arena_offset() {
                            prefetch_slice_element(&merged.arenas[next_w as usize], off);
                        }
                    }
                }
                let shard = &shards[w_idx as usize];
                let entry = shard.entries[e_idx as usize];
                merged.merge_entry(w_idx, entry, &agg_mode, &shard.acc_slots);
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
            .field("output_partitions", &self.output_partitions)
            .finish_non_exhaustive()
    }
}

impl VortexAggregateExec {
    /// Creates a new [`VortexAggregateExec`] over `file_scan_config` and
    /// `vortex_source`.
    fn new(
        file_scan_config: FileScanConfig,
        vortex_source: Arc<VortexSource>,
        key_shape: KeyShape,
        agg_mode: AggMode,
        top_k: Option<TopKSpec>,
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
    async fn run_phase1(
        file_scan_config: FileScanConfig,
        vortex_source: Arc<VortexSource>,
        key_shape: KeyShape,
        agg_mode: AggMode,
        output_partitions: usize,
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

        let mut worker_states = Vec::new();
        if !non_empty_groups.is_empty() {
            let worker_count = context
                .session_config()
                .target_partitions()
                .max(output_partitions)
                .max(1);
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

            // Spawn `W = target_partitions.max(output_partitions).max(1)` Phase 1 workers
            // pulling morsels from the shared work-stealing channel.
            let mut worker_tasks = Vec::with_capacity(worker_count);
            for worker_idx in 0..worker_count {
                let rx_worker = rx.clone();
                let source = Arc::clone(&vortex_source);
                let shape = key_shape.clone();
                let mode = agg_mode.clone();
                let ctx_arc = Arc::clone(&context);
                worker_tasks.push(SpawnedTask::spawn(async move {
                    let mut worker =
                        WorkerState::new(&shape, &mode, output_partitions, &ctx_arc, worker_idx);
                    let mut vctx = source.vortex_session().create_execution_ctx();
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
                let accs: Vec<GlobalAcc> = worker_states
                    .into_iter()
                    .filter_map(|w| match w {
                        WorkerState::Global(a) => Some(a),
                        _ => None,
                    })
                    .collect();
                vec![Mutex::new(Some(PartitionInputs::Global(accs)))]
            }
            KeyShape::SingleInt64 { .. } | KeyShape::Int64Int32 { .. } => {
                let mut per_part: Vec<Vec<FixedPhase1Shard>> = (0..output_partitions)
                    .map(|_| Vec::with_capacity(worker_states.len()))
                    .collect();
                let mut per_part_res: Vec<Vec<MemoryReservation>> = (0..output_partitions)
                    .map(|_| Vec::with_capacity(worker_states.len()))
                    .collect();
                for w in worker_states {
                    if let WorkerState::Fixed {
                        shards,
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
                        drop(reservation);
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
                let mut per_part_res: Vec<Vec<MemoryReservation>> = (0..output_partitions)
                    .map(|_| Vec::with_capacity(worker_states.len()))
                    .collect();
                for w in worker_states {
                    if let WorkerState::Str {
                        parts, reservation, ..
                    } = w
                    {
                        for (p, shard) in parts.into_iter().enumerate() {
                            let bytes = shard.allocated_bytes();
                            let part_res =
                                MemoryConsumer::new(format!("VortexAggregateExec[p1-hold:{p}]"))
                                    .register(context.memory_pool());
                            reservation.shrink(bytes.min(reservation.size()));
                            part_res.grow(bytes);
                            per_part[p].push(shard);
                            per_part_res[p].push(part_res);
                        }
                        drop(reservation);
                    }
                }
                per_part
                    .into_iter()
                    .zip(per_part_res)
                    .map(|(shards, reservations)| {
                        Mutex::new(Some(PartitionInputs::Str {
                            shards,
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
                        output_partitions,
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
                    reservations,
                } => stream_phase2_str(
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
    fuse_vortex_aggregates_with_policy(plan, FUSE_SINGLE_KEY_AND_GLOBAL)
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
    if outer_agg.fetch().is_some() {
        return None;
    }

    // Match 2-phase or single-phase aggregate stack.
    let (inner_agg, scan_root): (&AggregateExec, &Arc<dyn ExecutionPlan>) = match outer_agg.mode() {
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
            (partial, partial.input())
        }
        AggregateMode::Single | AggregateMode::SinglePartitioned => (outer_agg, outer_agg.input()),
        AggregateMode::Partial | AggregateMode::PartialReduce => return None,
    };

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
    for (i, aggr) in outer_agg.aggr_expr().iter().enumerate() {
        if outer_agg.filter_expr()[i].is_some()
            || aggr.is_distinct()
            || !aggr.order_bys().is_empty()
            || aggr.ignore_nulls()
        {
            return None;
        }
    }
    for (i, aggr) in inner_agg.aggr_expr().iter().enumerate() {
        if inner_agg.filter_expr()[i].is_some()
            || aggr.is_distinct()
            || !aggr.order_bys().is_empty()
            || aggr.ignore_nulls()
        {
            return None;
        }
    }

    let scan_schema = ds.schema();
    let output_schema = outer_agg.schema();

    let key_shape = match_key_shape(inner_agg, projection, &scan_schema, &output_schema)?;
    if !allow_single_and_global {
        match key_shape {
            KeyShape::Empty | KeyShape::SingleInt64 { .. } => return None,
            KeyShape::SingleUtf8View { .. } if vortex_source.predicate().is_none() => return None,
            KeyShape::SingleUtf8View { .. }
            | KeyShape::Int64Int32 { .. }
            | KeyShape::Int64Utf8View { .. }
            | KeyShape::Int64Int32Utf8View { .. } => {}
        }
    }
    let aggs = match_agg_ops(
        inner_agg,
        outer_agg,
        projection,
        &scan_schema,
        &output_schema,
        key_shape.num_keys(),
    )?;
    let agg_mode = AggMode::from_ops(aggs);
    if !allow_single_and_global && matches!(agg_mode, AggMode::Empty) {
        return None;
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
            let lit = (args[0].as_ref() as &dyn Any).downcast_ref::<Literal>()?;
            if lit.value().is_null() {
                return None;
            }
            ops.push(AggOp::CountStar);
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
            // Q04 global count (deferred under FUSE_SINGLE_KEY_AND_GLOBAL = false)
            ("Q04_global", "SELECT COUNT(*) FROM hits", false),
            // Q04 inner distinct Int64 (deferred)
            (
                "Q04_distinct_i64",
                r#"SELECT COUNT(DISTINCT "UserID") FROM hits"#,
                false,
            ),
            // Q05 inner distinct Utf8View (deferred)
            (
                "Q05_distinct_str",
                r#"SELECT COUNT(DISTINCT "SearchPhrase") FROM hits"#,
                false,
            ),
            // Q12 unfiltered SingleUtf8View + COUNT(*) + TopK (deferred)
            (
                "Q12_single_str_topk",
                r#"SELECT "SearchPhrase", COUNT(*) AS c FROM hits GROUP BY "SearchPhrase" ORDER BY c DESC LIMIT 5"#,
                false,
            ),
            // Q13 filtered SingleUtf8View + COUNT(*) + TopK (FUSED in production)
            (
                "Q13_single_str_filter",
                r#"SELECT "SearchPhrase", COUNT(*) AS c FROM hits WHERE "SearchPhrase" <> '' GROUP BY "SearchPhrase" ORDER BY c DESC LIMIT 5"#,
                true,
            ),
            // Q15 SingleInt64 + COUNT(*) + TopK (deferred)
            (
                "Q15_single_i64_topk",
                r#"SELECT "UserID", COUNT(*) AS c FROM hits GROUP BY "UserID" ORDER BY c DESC LIMIT 5"#,
                false,
            ),
            // Q16 Int64Utf8View + COUNT(*) + TopK (FUSED in production)
            (
                "Q16_i64_str_topk",
                r#"SELECT "UserID", "SearchPhrase", COUNT(*) AS c FROM hits GROUP BY "UserID", "SearchPhrase" ORDER BY c DESC LIMIT 5"#,
                true,
            ),
            // Q17 Int64Utf8View + filter + COUNT(*) + TopK (FUSED in production)
            (
                "Q17_i64_str_filter",
                r#"SELECT "UserID", "SearchPhrase", COUNT(*) AS c FROM hits WHERE "SearchPhrase" <> '' GROUP BY "UserID", "SearchPhrase" ORDER BY c DESC LIMIT 5"#,
                true,
            ),
            // Q18 Int64Int32Utf8View + date_part('minute', to_timestamp_seconds(EventTime)) + TopK (FUSED in production)
            (
                "Q18_i64_minute_str_topk",
                r#"SELECT "UserID", extract(minute FROM to_timestamp_seconds("EventTime")) AS m, "SearchPhrase", COUNT(*) AS c FROM hits GROUP BY "UserID", m, "SearchPhrase" ORDER BY c DESC LIMIT 5"#,
                true,
            ),
            // Q32 Int64Int32 + COUNT(*) + SUM(Int16) + AVG(Int16) + TopK (FUSED in production)
            (
                "Q32_i64_i32_multi_agg",
                r#"SELECT "WatchID", "ClientIP", COUNT(*) AS c, SUM("IsRefresh") AS s, AVG("ResolutionWidth") AS a FROM hits GROUP BY "WatchID", "ClientIP" ORDER BY c DESC LIMIT 5"#,
                true,
            ),
            // Q33 unfiltered SingleUtf8View + COUNT(*) + SUM + AVG (deferred)
            (
                "Q33_str_multi_agg",
                r#"SELECT "URL", COUNT(*) AS c, SUM("IsRefresh") AS s, AVG("ResolutionWidth") AS a FROM hits GROUP BY "URL" ORDER BY c DESC LIMIT 5"#,
                false,
            ),
            // Q34 unfiltered reversed projection above aggregate + TopK (deferred)
            (
                "Q34_proj_above_agg",
                r#"SELECT COUNT(*) AS c, "URL" FROM hits GROUP BY "URL" ORDER BY c DESC LIMIT 5"#,
                false,
            ),
            // Global multi-agg (COUNT, SUM, AVG) (deferred)
            (
                "global_multi_agg",
                r#"SELECT COUNT(*), SUM("IsRefresh"), AVG("ResolutionWidth") FROM hits"#,
                false,
            ),
        ];

        for (label, sql, expect_prod_fused) in queries {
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

            // Verify production fusion policy: composite shapes (Int64Int32,
            // Int64Utf8View, Int64Int32Utf8View) and filtered SingleUtf8View
            // fuse; unfiltered SingleUtf8View, SingleInt64, Empty, and
            // AggMode::Empty defer to DataFusion.
            let prod_plan = fuse_vortex_aggregates(Arc::clone(&baseline_plan));
            let prod_explain = displayable(prod_plan.as_ref()).indent(true).to_string();
            assert_eq!(
                prod_explain.contains("VortexAggregateExec"),
                expect_prod_fused,
                "{label}: unexpected production fuse_vortex_aggregates decision (expected fused={expect_prod_fused}):\n{prod_explain}"
            );

            // Execute with `allow_single_and_global = true` to guarantee zero
            // bit-drift and exact scan stats across all 13 shapes.
            let fused_plan = fuse_vortex_aggregates_with_policy(
                ctx.state()
                    .create_physical_plan(&logical)
                    .await
                    .expect("all-shapes baseline"),
                true,
            );
            let fused_explain = displayable(fused_plan.as_ref()).indent(true).to_string();
            assert!(
                fused_explain.contains("VortexAggregateExec"),
                "{label}: expected all-shapes fuse_vortex_aggregates_with_policy to fuse:\n{fused_explain}"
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
        let mut worker = WorkerState::new(&key_shape, &agg_mode, 2, &task_ctx, 0);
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
        if let WorkerState::Str { parts, .. } = worker {
            for (p, shard) in parts.into_iter().enumerate() {
                let batches: Vec<RecordBatch> = stream_phase2_str(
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

        let mut w_vortex = WorkerState::new(&comp_shape, &gen_mode, 2, &task_ctx, 0);
        w_vortex
            .ingest_batch(
                VortexScanBatch::Vortex(struct_arr),
                &comp_shape,
                &gen_mode,
                &mut vctx,
            )
            .expect("vortex ingest");
        let mut w_arrow = WorkerState::new(&comp_shape, &gen_mode, 2, &task_ctx, 1);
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
        if let WorkerState::Str { parts, .. } = w_vortex {
            for (p, shard) in parts.into_iter().enumerate() {
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![shard],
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
        if let WorkerState::Str { parts, .. } = w_arrow {
            for (p, shard) in parts.into_iter().enumerate() {
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![shard],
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
        let mut worker = WorkerState::new(&key_shape, &agg_mode, 1, &task_ctx, 0);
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
        let mut worker = WorkerState::new(&key_shape, &agg_mode, 1, &task_ctx, 0);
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
        let mut seen_residues = [false; FIXED_SUB_BUCKETS];
        let mut seen_h2_tags = [false; 128];
        let mut matched = 0_usize;
        for i in 0_i64..400_000 {
            let h = hash_i64_i32(i, i32::try_from(i % 97).expect("i32"), 0);
            if hash_to_partition(h, partitions) == 3 && hash_to_sub_bucket(h) == 7 {
                let th = table_hash(h);
                let residue = usize::try_from(th & ((FIXED_SUB_BUCKETS - 1) as u64)).expect("u64");
                seen_residues[residue] = true;
                let h2 = usize::try_from(th >> 57).expect("h2 tag fits in usize");
                seen_h2_tags[h2] = true;
                matched += 1;
            }
        }
        assert!(
            matched > 500,
            "expected sufficient samples in target (p, sb)"
        );
        assert!(
            seen_residues.iter().all(|&seen| seen),
            "table_hash must distribute across all 32 low bucket residues within a single (partition, sub_bucket)"
        );
        assert!(
            seen_h2_tags.iter().all(|&seen| seen),
            "table_hash must distribute across all 128 FlatTagTable H2 tags (>> 57) within a single (partition, sub_bucket)"
        );
    }

    #[tokio::test]
    async fn vortex_agg_unit_onpair_compressed_domain_group_by() {
        use vortex_onpair::{DEFAULT_CONFIG, OnPair, onpair_compress};

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();

        // Build a nullable string array with heavy URL duplication (both inline
        // <= 12B and long > 12B URLs + NULLs) so OnPair compresses it cleanly.
        let mut raw_urls: Vec<Option<&str>> = Vec::with_capacity(200);
        for i in 0..200_usize {
            let val = match i % 10 {
                0 => None,
                1 => Some(""),
                2 => Some("short"),
                3 | 4 => Some("https://wyrd.dev/clickbench/alpha/path/12345"),
                5..=7 => Some("https://wyrd.dev/clickbench/beta/very/long/url/segment"),
                8 => Some("twelve_bytes"),
                _ => Some("https://wyrd.dev/clickbench/gamma/uniqueish/endpoint"),
            };
            raw_urls.push(val);
        }
        let vbv = VarBinViewArray::from_iter(raw_urls.clone(), DType::Utf8(Nullability::Nullable))
            .into_array();
        let onpair_full = onpair_compress(&vbv, DEFAULT_CONFIG, &mut vctx).expect("onpair");
        assert!(
            onpair_full.as_opt::<OnPair>().is_some(),
            "test precondition: expected OnPair encoding"
        );

        // Slice to rows 17..183 to test non-zero-offset sliced OnPair arrays too!
        let slice_range = 17..183_usize;
        let onpair_sliced = onpair_full
            .slice(slice_range.clone())
            .expect("slice onpair");
        let sliced_len = slice_range.len();
        let struct_arr = StructArray::try_new(
            ["url"].into(),
            vec![onpair_sliced],
            sliced_len,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();

        let arrow_schema = Arc::new(Schema::new(vec![Field::new(
            "url",
            DataType::Utf8View,
            true,
        )]));
        let arrow_batch = RecordBatch::try_new(
            arrow_schema,
            vec![Arc::new(StringViewArray::from(
                raw_urls[slice_range].to_vec(),
            ))],
        )
        .expect("arrow batch");

        let key_shape = KeyShape::SingleUtf8View { col_idx: 0 };
        let metrics = ExecutionPlanMetricsSet::new();

        for (agg_mode, out_schema) in [
            (
                AggMode::CountOnly,
                Arc::new(Schema::new(vec![
                    Field::new("url", DataType::Utf8View, true),
                    Field::new("c", DataType::Int64, false),
                ])),
            ),
            (
                AggMode::Empty,
                Arc::new(Schema::new(vec![Field::new(
                    "url",
                    DataType::Utf8View,
                    true,
                )])),
            ),
        ] {
            let mut w_onpair = WorkerState::new(&key_shape, &agg_mode, 2, &task_ctx, 0);
            // Ingest twice to verify cross-chunk reconciliation on decoded UTF-8!
            w_onpair
                .ingest_batch(
                    VortexScanBatch::Vortex(struct_arr.clone()),
                    &key_shape,
                    &agg_mode,
                    &mut vctx,
                )
                .expect("onpair ingest 1");
            w_onpair
                .ingest_batch(
                    VortexScanBatch::Vortex(struct_arr.clone()),
                    &key_shape,
                    &agg_mode,
                    &mut vctx,
                )
                .expect("onpair ingest 2");
            w_onpair.finish(&agg_mode).expect("finish onpair");

            let mut w_arrow = WorkerState::new(&key_shape, &agg_mode, 2, &task_ctx, 1);
            w_arrow
                .ingest_batch(
                    VortexScanBatch::Arrow(arrow_batch.clone()),
                    &key_shape,
                    &agg_mode,
                    &mut vctx,
                )
                .expect("arrow ingest 1");
            w_arrow
                .ingest_batch(
                    VortexScanBatch::Arrow(arrow_batch.clone()),
                    &key_shape,
                    &agg_mode,
                    &mut vctx,
                )
                .expect("arrow ingest 2");
            w_arrow.finish(&agg_mode).expect("finish arrow");

            let mut onpair_out = Vec::new();
            if let WorkerState::Str { parts, .. } = w_onpair {
                for (p, shard) in parts.into_iter().enumerate() {
                    let batches: Vec<RecordBatch> = stream_phase2_str(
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
                    .expect("p2 onpair");
                    onpair_out.extend(batches);
                }
            }
            let mut arrow_out = Vec::new();
            if let WorkerState::Str { parts, .. } = w_arrow {
                for (p, shard) in parts.into_iter().enumerate() {
                    let batches: Vec<RecordBatch> = stream_phase2_str(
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
                    .expect("p2 arrow");
                    arrow_out.extend(batches);
                }
            }
            assert_eq!(
                canonical_sorted_rows(&onpair_out),
                canonical_sorted_rows(&arrow_out),
                "OnPair compressed-domain pre-aggregation must match Arrow exactly for {agg_mode:?}"
            );
        }
    }

    #[tokio::test]
    async fn vortex_agg_unit_fastlanes_l1_unpack_streaming() {
        use vortex::encodings::fastlanes::FoR;
        use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();

        // Build > 2 full 1,024-row FastLanes blocks (2,500 rows) to exercise
        // full blocks, partial tail blocks, BitPacked, and FoR(BitPacked)!
        let n_i16 = 2_500_i16;
        let n = usize::try_from(n_i16).expect("n fits in usize");
        let i64_vals: Vec<i64> = (0..n_i16)
            .map(|i| 1_000_000 + (i64::from(i) % 37))
            .collect();
        let i32_vals: Vec<i32> = (0..n_i16).map(|i| i32::from(i) % 100).collect();
        let i16_vals: Vec<i16> = (0..n_i16).map(|i| i % 15).collect();

        // FoR(BitPacked) for i64 column (deltas 0..37 + reference 1_000_000).
        let i64_deltas = PrimitiveArray::from_iter((0..n_i16).map(|i| i64::from(i) % 37));
        let i64_bp = bitpack_encode(&i64_deltas, 6, None, &mut vctx)
            .expect("bitpack i64")
            .into_array();
        let i64_for_bp = FoR::try_new(i64_bp, Scalar::from(1_000_000_i64))
            .expect("FoR(BitPacked) i64")
            .into_array();

        // BitPacked for i32 and i16 columns.
        let i32_bp = bitpack_encode(
            &PrimitiveArray::from_iter(i32_vals.clone()),
            7,
            None,
            &mut vctx,
        )
        .expect("bitpack i32")
        .into_array();
        let i16_bp = bitpack_encode(
            &PrimitiveArray::from_iter(i16_vals.clone()),
            4,
            None,
            &mut vctx,
        )
        .expect("bitpack i16")
        .into_array();

        let struct_arr = StructArray::try_new(
            ["k0", "v32", "v16"].into(),
            vec![i64_for_bp, i32_bp, i16_bp],
            n,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();

        let arrow_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("k0", DataType::Int64, false),
                Field::new("v32", DataType::Int32, false),
                Field::new("v16", DataType::Int16, false),
            ])),
            vec![
                Arc::new(Int64Array::from(i64_vals)),
                Arc::new(Int32Array::from(i32_vals)),
                Arc::new(Int16Array::from(i16_vals)),
            ],
        )
        .expect("arrow batch");

        // 1. Global SUM/AVG over FoR(BitPacked) i64, BitPacked i32, BitPacked i16.
        let global_mode = AggMode::General(vec![
            AggOp::CountStar,
            AggOp::Sum {
                col_idx: 0,
                input_type: IntInputType::Int64,
            },
            AggOp::Avg {
                col_idx: 1,
                input_type: IntInputType::Int32,
            },
            AggOp::Sum {
                col_idx: 2,
                input_type: IntInputType::Int16,
            },
        ]);
        let global_schema = Arc::new(Schema::new(vec![
            Field::new("c", DataType::Int64, false),
            Field::new("s64", DataType::Int64, true),
            Field::new("a32", DataType::Float64, true),
            Field::new("s16", DataType::Int64, true),
        ]));
        let mut wg_vortex = WorkerState::new(&KeyShape::Empty, &global_mode, 1, &task_ctx, 0);
        wg_vortex
            .ingest_batch(
                VortexScanBatch::Vortex(struct_arr.clone()),
                &KeyShape::Empty,
                &global_mode,
                &mut vctx,
            )
            .expect("global vortex");
        let mut wg_arrow = WorkerState::new(&KeyShape::Empty, &global_mode, 1, &task_ctx, 1);
        wg_arrow
            .ingest_batch(
                VortexScanBatch::Arrow(arrow_batch.clone()),
                &KeyShape::Empty,
                &global_mode,
                &mut vctx,
            )
            .expect("global arrow");
        let (WorkerState::Global(gv), WorkerState::Global(ga)) = (wg_vortex, wg_arrow) else {
            panic!("expected Global workers");
        };
        let bv = gv
            .into_record_batch(&global_schema, &global_mode)
            .expect("gv batch");
        let ba = ga
            .into_record_batch(&global_schema, &global_mode)
            .expect("ga batch");
        assert_eq!(
            canonical_sorted_rows(&[bv]),
            canonical_sorted_rows(&[ba]),
            "FastLanes L1 unpack global SUM/AVG must match Arrow bit-for-bit"
        );

        // 2. SingleInt64 GROUP BY over FoR(BitPacked) i64.
        let key_shape = KeyShape::SingleInt64 { col_idx: 0 };
        let agg_mode = AggMode::CountOnly;
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("k0", DataType::Int64, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let mut wf_vortex = WorkerState::new(&key_shape, &agg_mode, 2, &task_ctx, 0);
        wf_vortex
            .ingest_batch(
                VortexScanBatch::Vortex(struct_arr),
                &key_shape,
                &agg_mode,
                &mut vctx,
            )
            .expect("fixed vortex");
        let mut wf_arrow = WorkerState::new(&key_shape, &agg_mode, 2, &task_ctx, 1);
        wf_arrow
            .ingest_batch(
                VortexScanBatch::Arrow(arrow_batch),
                &key_shape,
                &agg_mode,
                &mut vctx,
            )
            .expect("fixed arrow");

        let metrics = ExecutionPlanMetricsSet::new();
        let mut v_out = Vec::new();
        if let WorkerState::Fixed { shards, .. } = wf_vortex {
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
                .expect("p2 fixed vortex");
                v_out.extend(batches);
            }
        }
        let mut a_out = Vec::new();
        if let WorkerState::Fixed { shards, .. } = wf_arrow {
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
                .expect("p2 fixed arrow");
                a_out.extend(batches);
            }
        }
        assert_eq!(
            canonical_sorted_rows(&v_out),
            canonical_sorted_rows(&a_out),
            "FastLanes L1 unpack SingleInt64 GROUP BY must match Arrow bit-for-bit"
        );
    }

    #[tokio::test]
    async fn vortex_agg_unit_avg_i64_precision_parity() {
        // Values exceeding 2^53: DataFusion casts each i64 to f64 before summing,
        // so [9007199254740993, -9007199254740992] rounds 9007199254740993 -> 9007199254740992.0
        // and yields AVG = 0.0 (not 0.5 from an i128 sum).
        let vals = vec![9_007_199_254_740_993_i64, -9_007_199_254_740_992_i64];
        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
        let arrow_batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vals.clone()))],
        )
        .expect("arrow batch");

        // Compare against real DataFusion SQL AVG(v).
        let ctx = SessionContext::new();
        ctx.register_batch("t", arrow_batch.clone())
            .expect("register");
        let df_batches = ctx
            .sql("SELECT AVG(v) FROM t")
            .await
            .expect("sql")
            .collect()
            .await
            .expect("collect");
        let df_avg = df_batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("f64")
            .value(0);
        assert_eq!(df_avg.to_bits(), 0.0_f64.to_bits());

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let task_ctx = ctx.task_ctx();
        let prim = PrimitiveArray::from_iter(vals).into_array();
        let struct_arr = StructArray::try_new(["v"].into(), vec![prim], 2, Validity::NonNullable)
            .expect("struct")
            .into_array();

        let agg_mode = AggMode::General(vec![AggOp::Avg {
            col_idx: 0,
            input_type: IntInputType::Int64,
        }]);
        let out_schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Float64, true)]));

        for (label, batch) in [
            ("vortex_l1_unpack", VortexScanBatch::Vortex(struct_arr)),
            ("arrow_fallback", VortexScanBatch::Arrow(arrow_batch)),
        ] {
            let mut w = WorkerState::new(&KeyShape::Empty, &agg_mode, 1, &task_ctx, 0);
            w.ingest_batch(batch, &KeyShape::Empty, &agg_mode, &mut vctx)
                .expect("ingest");
            let WorkerState::Global(acc) = w else {
                panic!("expected Global worker");
            };
            let out = acc
                .into_record_batch(&out_schema, &agg_mode)
                .expect("batch");
            let got = out
                .column(0)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("f64")
                .value(0);
            assert_eq!(
                got.to_bits(),
                df_avg.to_bits(),
                "{label}: Global AVG(Int64) must match DataFusion f64 coercion bit-for-bit"
            );
        }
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
        let mut worker = WorkerState::new(&key_shape, &agg_mode, 4, &task_ctx, 0);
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
        if let WorkerState::Str { parts, .. } = worker {
            for (p, part) in parts.into_iter().enumerate() {
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![part],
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
    async fn vortex_agg_presence_shared_dict_cached_across_chunks() {
        use vortex::array::arrays::DictArray;

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();

        // Build ONE shared dictionary of 500 strings (empty "", inline <= 12B,
        // long > 12B, and NULL) shared via Arc across 3 consecutive chunks.
        let dict_len = 500_usize;
        let dict_strings: Vec<Option<String>> = (0..dict_len)
            .map(|i| match i % 10 {
                0 => Some(String::new()),
                1 => None,
                2..=4 => Some(format!("s{i}")),
                _ => Some(format!("https://wyrd.dev/shared/dict/entry/{i:04}")),
            })
            .collect();
        let shared_values = VarBinViewArray::from_iter(
            dict_strings.iter().map(|s| s.as_deref()),
            DType::Utf8(Nullability::Nullable),
        )
        .into_array();

        // Only reference 80 unique codes out of 500 across all 3 chunks!
        let unique_referenced = 80_usize;
        let make_chunk = |chunk_id: usize| {
            let mut codes = Vec::with_capacity(240);
            let mut k0s = Vec::with_capacity(240);
            let mut arrow_strs: Vec<Option<&str>> = Vec::with_capacity(240);
            for r in 0..240_usize {
                let code = u32::try_from((r + chunk_id * 17) % unique_referenced).expect("u32");
                codes.push(code);
                k0s.push(i64::try_from((r + chunk_id) % 5).expect("i64"));
                arrow_strs.push(dict_strings[code as usize].as_deref());
            }
            let dict = DictArray::try_new(
                PrimitiveArray::from_iter(codes).into_array(),
                shared_values.clone(),
            )
            .expect("dict")
            .into_array();
            let k0_arr = PrimitiveArray::from_iter(k0s.clone()).into_array();
            let struct_arr = StructArray::try_new(
                ["k0", "s"].into(),
                vec![k0_arr, dict],
                240,
                Validity::NonNullable,
            )
            .expect("struct")
            .into_array();
            let arrow_batch = RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    Field::new("k0", DataType::Int64, false),
                    Field::new("s", DataType::Utf8View, true),
                ])),
                vec![
                    Arc::new(Int64Array::from(k0s)),
                    Arc::new(StringViewArray::from(arrow_strs)),
                ],
            )
            .expect("arrow");
            (struct_arr, arrow_batch)
        };

        let chunks: Vec<_> = (0..3).map(make_chunk).collect();
        let metrics = ExecutionPlanMetricsSet::new();

        // 1. SingleUtf8View (CountOnly) across 3 shared-dict chunks.
        let single_shape = KeyShape::SingleUtf8View { col_idx: 1 };
        let agg_mode = AggMode::CountOnly;
        let mut w_vortex = WorkerState::new(&single_shape, &agg_mode, 2, &task_ctx, 0);
        let mut w_arrow = WorkerState::new(&single_shape, &agg_mode, 2, &task_ctx, 1);
        for (v_chunk, a_batch) in &chunks {
            w_vortex
                .ingest_batch(
                    VortexScanBatch::Vortex(v_chunk.clone()),
                    &single_shape,
                    &agg_mode,
                    &mut vctx,
                )
                .expect("vortex ingest");
            w_arrow
                .ingest_batch(
                    VortexScanBatch::Arrow(a_batch.clone()),
                    &single_shape,
                    &agg_mode,
                    &mut vctx,
                )
                .expect("arrow ingest");
        }
        w_vortex.finish(&agg_mode).expect("finish vortex");
        w_arrow.finish(&agg_mode).expect("finish arrow");

        let (decodes, hashed) = match &w_vortex {
            WorkerState::Str {
                dict_values_cache, ..
            } => (
                dict_values_cache.decode_count,
                dict_values_cache.total_entries_hashed(),
            ),
            _ => panic!("expected Str worker"),
        };
        assert_eq!(
            decodes, 1,
            "shared Dict values across 3 chunks MUST decode exactly once (got {decodes})"
        );
        assert!(
            hashed > 0 && hashed <= unique_referenced,
            "lazy dict hashing must hash at most {unique_referenced} referenced entries across all 3 chunks (got {hashed})"
        );

        let single_schema = Arc::new(Schema::new(vec![
            Field::new("s", DataType::Utf8View, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let mut v_out = Vec::new();
        if let WorkerState::Str { parts, .. } = w_vortex {
            for (p, part) in parts.into_iter().enumerate() {
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![part],
                    Vec::new(),
                    single_shape.clone(),
                    agg_mode.clone(),
                    None,
                    Arc::clone(&single_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("p2 vortex");
                v_out.extend(batches);
            }
        }
        let mut a_out = Vec::new();
        if let WorkerState::Str { parts, .. } = w_arrow {
            for (p, part) in parts.into_iter().enumerate() {
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![part],
                    Vec::new(),
                    single_shape.clone(),
                    agg_mode.clone(),
                    None,
                    Arc::clone(&single_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("p2 arrow");
                a_out.extend(batches);
            }
        }
        assert_eq!(
            canonical_sorted_rows(&v_out),
            canonical_sorted_rows(&a_out),
            "SingleUtf8View shared-dict cache output must match Arrow exactly"
        );

        // 2. Int64Utf8View (CountOnly) across 3 shared-dict chunks.
        let comp_shape = KeyShape::Int64Utf8View {
            i64_col: 0,
            str_col: 1,
            output_order: [KeySlot::Int64, KeySlot::Utf8],
        };
        let mut w_vortex = WorkerState::new(&comp_shape, &agg_mode, 2, &task_ctx, 2);
        let mut w_arrow = WorkerState::new(&comp_shape, &agg_mode, 2, &task_ctx, 3);
        for (v_chunk, a_batch) in &chunks {
            w_vortex
                .ingest_batch(
                    VortexScanBatch::Vortex(v_chunk.clone()),
                    &comp_shape,
                    &agg_mode,
                    &mut vctx,
                )
                .expect("vortex ingest");
            w_arrow
                .ingest_batch(
                    VortexScanBatch::Arrow(a_batch.clone()),
                    &comp_shape,
                    &agg_mode,
                    &mut vctx,
                )
                .expect("arrow ingest");
        }
        w_vortex.finish(&agg_mode).expect("finish vortex");
        w_arrow.finish(&agg_mode).expect("finish arrow");

        let (decodes, hashed) = match &w_vortex {
            WorkerState::Str {
                dict_values_cache, ..
            } => (
                dict_values_cache.decode_count,
                dict_values_cache.total_entries_hashed(),
            ),
            _ => panic!("expected Str worker"),
        };
        assert_eq!(
            decodes, 1,
            "composite Int64Utf8View shared Dict values across 3 chunks MUST decode exactly once (got {decodes})"
        );
        assert!(
            hashed > 0 && hashed <= unique_referenced,
            "composite lazy dict hashing must hash at most {unique_referenced} entries (got {hashed})"
        );

        let comp_schema = Arc::new(Schema::new(vec![
            Field::new("k0", DataType::Int64, true),
            Field::new("s", DataType::Utf8View, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let mut v_out = Vec::new();
        if let WorkerState::Str { parts, .. } = w_vortex {
            for (p, part) in parts.into_iter().enumerate() {
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![part],
                    Vec::new(),
                    comp_shape.clone(),
                    agg_mode.clone(),
                    None,
                    Arc::clone(&comp_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("p2 vortex");
                v_out.extend(batches);
            }
        }
        let mut a_out = Vec::new();
        if let WorkerState::Str { parts, .. } = w_arrow {
            for (p, part) in parts.into_iter().enumerate() {
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![part],
                    Vec::new(),
                    comp_shape.clone(),
                    agg_mode.clone(),
                    None,
                    Arc::clone(&comp_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("p2 arrow");
                a_out.extend(batches);
            }
        }
        assert_eq!(
            canonical_sorted_rows(&v_out),
            canonical_sorted_rows(&a_out),
            "Int64Utf8View shared-dict cache output must match Arrow exactly"
        );
    }

    #[tokio::test]
    async fn vortex_agg_presence_bounded_l2_dedups_skewed_strings() {
        use vortex::array::arrays::DictArray;

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();
        let metrics = ExecutionPlanMetricsSet::new();

        // Case A: 25,000 rows across 5 chunks with 88% "" + 12% unique strings
        // (22,000 copies of "" + 3,000 unique strings). Bounded L2 must collapse
        // "" duplicates so flushed entries stay well below 0.30 * input_rows.
        let skewed_rows = 25_000_usize;
        let rows_per_chunk = 5_000_usize;
        let unique_per_chunk = 600_usize; // 12% unique -> 88% ""
        let single_shape = KeyShape::SingleUtf8View { col_idx: 0 };
        let agg_mode = AggMode::CountOnly;

        let mut w_vortex = WorkerState::new(&single_shape, &agg_mode, 4, &task_ctx, 0);
        let mut w_arrow = WorkerState::new(&single_shape, &agg_mode, 4, &task_ctx, 1);

        for chunk_idx in 0..5_usize {
            let base = chunk_idx * unique_per_chunk;
            let mut dict_vals: Vec<String> = Vec::with_capacity(unique_per_chunk + 1);
            dict_vals.push(String::new()); // code 0 = "" (88% of rows)
            for j in 0..unique_per_chunk {
                let id = base + j;
                if id.is_multiple_of(3) {
                    dict_vals.push(format!("s{id}")); // inline <= 12B
                } else {
                    dict_vals.push(format!("https://wyrd.dev/skewed/url/{id:06}")); // > 12B
                }
            }
            let values_arr =
                VarBinViewArray::from_iter_str(dict_vals.iter().map(String::as_str)).into_array();
            let mut codes: Vec<u32> = Vec::with_capacity(rows_per_chunk);
            for r in 0..rows_per_chunk {
                if r < unique_per_chunk {
                    codes.push(u32::try_from(r + 1).expect("u32"));
                } else {
                    codes.push(0); // ""
                }
            }
            let dict_arr = DictArray::try_new(
                PrimitiveArray::from_iter(codes.clone()).into_array(),
                values_arr,
            )
            .expect("dict")
            .into_array();
            let struct_arr = StructArray::try_new(
                ["url"].into(),
                vec![dict_arr],
                codes.len(),
                Validity::NonNullable,
            )
            .expect("struct")
            .into_array();
            let arrow_batch = RecordBatch::try_new(
                Arc::new(Schema::new(vec![Field::new(
                    "url",
                    DataType::Utf8View,
                    false,
                )])),
                vec![Arc::new(StringViewArray::from_iter_values(
                    codes.iter().map(|&c| dict_vals[c as usize].as_str()),
                ))],
            )
            .expect("arrow");

            w_vortex
                .ingest_batch(
                    VortexScanBatch::Vortex(struct_arr),
                    &single_shape,
                    &agg_mode,
                    &mut vctx,
                )
                .expect("vortex ingest");
            w_arrow
                .ingest_batch(
                    VortexScanBatch::Arrow(arrow_batch),
                    &single_shape,
                    &agg_mode,
                    &mut vctx,
                )
                .expect("arrow ingest");
        }
        w_vortex.finish(&agg_mode).expect("finish vortex");
        w_arrow.finish(&agg_mode).expect("finish arrow");

        let v_flushed: usize = match &w_vortex {
            WorkerState::Str { parts, .. } => parts.iter().map(|p| p.entries.len()).sum(),
            _ => panic!("expected Str worker"),
        };
        let a_flushed: usize = match &w_arrow {
            WorkerState::Str { parts, .. } => parts.iter().map(|p| p.entries.len()).sum(),
            _ => panic!("expected Str worker"),
        };
        let max_allowed = skewed_rows * 30 / 100;
        assert!(
            v_flushed < max_allowed && a_flushed < max_allowed,
            "bounded L2 must collapse 88% \"\" duplicates to < 0.30 * input_rows ({max_allowed}), got vortex={v_flushed}, arrow={a_flushed}"
        );

        let single_schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8View, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let mut v_out = Vec::new();
        if let WorkerState::Str { parts, .. } = w_vortex {
            for (p, part) in parts.into_iter().enumerate() {
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![part],
                    Vec::new(),
                    single_shape.clone(),
                    agg_mode.clone(),
                    None,
                    Arc::clone(&single_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("p2 vortex");
                v_out.extend(batches);
            }
        }
        let mut a_out = Vec::new();
        if let WorkerState::Str { parts, .. } = w_arrow {
            for (p, part) in parts.into_iter().enumerate() {
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![part],
                    Vec::new(),
                    single_shape.clone(),
                    agg_mode.clone(),
                    None,
                    Arc::clone(&single_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("p2 arrow");
                a_out.extend(batches);
            }
        }
        let v_rows = canonical_sorted_rows(&v_out);
        let a_rows = canonical_sorted_rows(&a_out);
        assert_eq!(v_rows.len(), unique_per_chunk * 5 + 1);
        assert_eq!(v_rows, a_rows);

        // Case B: Composite (Int64, Dict) that crosses PHASE1_STR_L2_FLUSH_ENTRIES
        // (16,384) first with 17,000 unique keys, then ingests 25,000 skewed rows
        // (88% (0, "") + 12% unique pairs). Proves L2 stays active after flushing
        // at 16,384 so `l2_bypassed`-style row amplification can NEVER return!
        let shared_dict_vals: Vec<Option<&str>> = vec![
            Some(""),
            Some("short"),
            Some("https://wyrd.dev/composite/search/phrase/long"),
            None,
        ];
        let shared_dict_arr = VarBinViewArray::from_iter(
            shared_dict_vals.clone(),
            DType::Utf8(Nullability::Nullable),
        )
        .into_array();

        let comp_shape = KeyShape::Int64Utf8View {
            i64_col: 0,
            str_col: 1,
            output_order: [KeySlot::Int64, KeySlot::Utf8],
        };
        let mut w_comp = WorkerState::new(&comp_shape, &agg_mode, 4, &task_ctx, 2);

        // Step 1: push 17,000 unique pairs to cross PHASE1_STR_L2_FLUSH_ENTRIES (16,384).
        let warmup_unique = 17_000_usize;
        {
            let k0s: Vec<i64> = (1..=i64::try_from(warmup_unique).expect("i64")).collect();
            let codes: Vec<u32> = (0..warmup_unique)
                .map(|j| u32::try_from(j % shared_dict_vals.len()).expect("u32"))
                .collect();
            let dict = DictArray::try_new(
                PrimitiveArray::from_iter(codes).into_array(),
                shared_dict_arr.clone(),
            )
            .expect("dict")
            .into_array();
            let struct_arr = StructArray::try_new(
                ["k0", "s"].into(),
                vec![PrimitiveArray::from_iter(k0s).into_array(), dict],
                warmup_unique,
                Validity::NonNullable,
            )
            .expect("struct")
            .into_array();
            w_comp
                .ingest_batch(
                    VortexScanBatch::Vortex(struct_arr),
                    &comp_shape,
                    &agg_mode,
                    &mut vctx,
                )
                .expect("comp warmup");
        }
        let (flushes_after_warmup, flushed_after_warmup) = match &w_comp {
            WorkerState::Str {
                l2_flushes, parts, ..
            } => (
                *l2_flushes,
                parts.iter().map(|p| p.entries.len()).sum::<usize>(),
            ),
            _ => panic!("expected Str worker"),
        };
        assert_eq!(
            flushes_after_warmup, 1,
            "17,000 unique composite keys MUST trigger 1 L2 flush at 16,384"
        );

        // Step 2: ingest 25,000 skewed rows (88% (0, "") + 12% unique pairs) across 5 chunks.
        for chunk_idx in 0..5_usize {
            let base =
                i64::try_from(warmup_unique + 1 + chunk_idx * unique_per_chunk).expect("i64");
            let mut k0s = Vec::with_capacity(rows_per_chunk);
            let mut codes = Vec::with_capacity(rows_per_chunk);
            for r in 0..rows_per_chunk {
                if r < unique_per_chunk {
                    k0s.push(base + i64::try_from(r).expect("i64"));
                    codes.push(u32::try_from(r % shared_dict_vals.len()).expect("u32"));
                } else {
                    k0s.push(0);
                    codes.push(0); // (0, "") -> 88% of rows
                }
            }
            let dict = DictArray::try_new(
                PrimitiveArray::from_iter(codes).into_array(),
                shared_dict_arr.clone(),
            )
            .expect("dict")
            .into_array();
            let struct_arr = StructArray::try_new(
                ["k0", "s"].into(),
                vec![PrimitiveArray::from_iter(k0s).into_array(), dict],
                rows_per_chunk,
                Validity::NonNullable,
            )
            .expect("struct")
            .into_array();
            w_comp
                .ingest_batch(
                    VortexScanBatch::Vortex(struct_arr),
                    &comp_shape,
                    &agg_mode,
                    &mut vctx,
                )
                .expect("comp skewed");
        }
        w_comp.finish(&agg_mode).expect("finish comp");

        let (comp_flushes, comp_decodes, comp_total_flushed) = match &w_comp {
            WorkerState::Str {
                l2_flushes,
                dict_values_cache,
                parts,
                ..
            } => (
                *l2_flushes,
                dict_values_cache.decode_count,
                parts.iter().map(|p| p.entries.len()).sum::<usize>(),
            ),
            _ => panic!("expected Str worker"),
        };
        assert!(
            comp_flushes >= 2,
            "bounded L2 must remain active after first flush and flush again at EOF (got {comp_flushes})"
        );
        assert_eq!(
            comp_decodes, 1,
            "composite shared Dict values MUST decode exactly once across 6 chunks (got {comp_decodes})"
        );
        let post_flush_added = comp_total_flushed - flushed_after_warmup;
        assert!(
            post_flush_added < max_allowed,
            "post-16k-flush skewed rows must deduplicate in L2 to < 0.30 * input_rows ({max_allowed}), got {post_flush_added}"
        );

        let comp_schema = Arc::new(Schema::new(vec![
            Field::new("k0", DataType::Int64, true),
            Field::new("s", DataType::Utf8View, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let mut comp_rows = 0_usize;
        if let WorkerState::Str { parts, .. } = w_comp {
            for (p, part) in parts.into_iter().enumerate() {
                let batches: Vec<RecordBatch> = stream_phase2_str(
                    vec![part],
                    Vec::new(),
                    comp_shape.clone(),
                    agg_mode.clone(),
                    None,
                    Arc::clone(&comp_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("p2 comp");
                comp_rows += batches.iter().map(RecordBatch::num_rows).sum::<usize>();
            }
        }
        assert_eq!(comp_rows, warmup_unique + unique_per_chunk * 5 + 1);
    }

    #[tokio::test]
    async fn vortex_agg_presence_fastlanes_slice_unwrap_l1_hit() {
        use vortex::array::arrays::SliceArray;
        use vortex::encodings::fastlanes::FoR;
        use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();

        let total = 3_000_usize;
        let slice_range = 13..2_413_usize;
        let sliced_len = slice_range.len();

        let i64_full: Vec<i64> = (0..total)
            .map(|i| 500_000 + i64::try_from(i % 53).expect("i64"))
            .collect();
        let i32_full: Vec<i32> = (0..total)
            .map(|i| i32::try_from(i % 120).expect("i32"))
            .collect();
        let i16_full: Vec<i16> = (0..total)
            .map(|i| i16::try_from(i % 15).expect("i16"))
            .collect();

        let i64_deltas =
            PrimitiveArray::from_iter((0..total).map(|i| i64::try_from(i % 53).expect("i64")));
        let i64_bp = bitpack_encode(&i64_deltas, 6, None, &mut vctx)
            .expect("bp i64")
            .into_array();
        let i64_for = FoR::try_new(i64_bp, Scalar::from(500_000_i64))
            .expect("FoR")
            .into_array();
        let i64_sliced = SliceArray::try_new(i64_for, slice_range.clone())
            .expect("Slice(FoR(BitPacked))")
            .into_array();

        let i32_bp = bitpack_encode(
            &PrimitiveArray::from_iter(i32_full.clone()),
            7,
            None,
            &mut vctx,
        )
        .expect("bp i32")
        .into_array();
        let i32_sliced = SliceArray::try_new(i32_bp, slice_range.clone())
            .expect("Slice(BitPacked) i32")
            .into_array();

        let i16_bp = bitpack_encode(
            &PrimitiveArray::from_iter(i16_full.clone()),
            4,
            None,
            &mut vctx,
        )
        .expect("bp i16")
        .into_array();
        let i16_sliced = SliceArray::try_new(i16_bp, slice_range.clone())
            .expect("Slice(BitPacked) i16")
            .into_array();

        let struct_arr = StructArray::try_new(
            ["k0", "v32", "v16"].into(),
            vec![i64_sliced, i32_sliced, i16_sliced],
            sliced_len,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();

        let arrow_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("k0", DataType::Int64, false),
                Field::new("v32", DataType::Int32, false),
                Field::new("v16", DataType::Int16, false),
            ])),
            vec![
                Arc::new(Int64Array::from(i64_full[slice_range.clone()].to_vec())),
                Arc::new(Int32Array::from(i32_full[slice_range.clone()].to_vec())),
                Arc::new(Int16Array::from(i16_full[slice_range].to_vec())),
            ],
        )
        .expect("arrow");

        // 1. Global SUM/AVG over Slice(FoR(BitPacked)) + Slice(BitPacked).
        let global_mode = AggMode::General(vec![
            AggOp::CountStar,
            AggOp::Sum {
                col_idx: 0,
                input_type: IntInputType::Int64,
            },
            AggOp::Avg {
                col_idx: 1,
                input_type: IntInputType::Int32,
            },
            AggOp::Sum {
                col_idx: 2,
                input_type: IntInputType::Int16,
            },
        ]);
        let global_schema = Arc::new(Schema::new(vec![
            Field::new("c", DataType::Int64, false),
            Field::new("s64", DataType::Int64, true),
            Field::new("a32", DataType::Float64, true),
            Field::new("s16", DataType::Int64, true),
        ]));
        let mut wg_vortex = WorkerState::new(&KeyShape::Empty, &global_mode, 1, &task_ctx, 0);
        wg_vortex
            .ingest_batch(
                VortexScanBatch::Vortex(struct_arr.clone()),
                &KeyShape::Empty,
                &global_mode,
                &mut vctx,
            )
            .expect("global vortex");
        let global_l1_hits = match &wg_vortex {
            WorkerState::Global(acc) => acc.fastlanes_l1_chunks,
            _ => panic!("expected Global worker"),
        };
        assert_eq!(
            global_l1_hits, 3,
            "all 3 Slice(FastLanes) global SUM/AVG columns MUST hit L1 unpack (got {global_l1_hits})"
        );

        let mut wg_arrow = WorkerState::new(&KeyShape::Empty, &global_mode, 1, &task_ctx, 1);
        wg_arrow
            .ingest_batch(
                VortexScanBatch::Arrow(arrow_batch.clone()),
                &KeyShape::Empty,
                &global_mode,
                &mut vctx,
            )
            .expect("global arrow");
        let (WorkerState::Global(gv), WorkerState::Global(ga)) = (wg_vortex, wg_arrow) else {
            panic!("expected Global workers");
        };
        assert_eq!(
            canonical_sorted_rows(&[gv
                .into_record_batch(&global_schema, &global_mode)
                .expect("gv")]),
            canonical_sorted_rows(&[ga
                .into_record_batch(&global_schema, &global_mode)
                .expect("ga")]),
            "Slice(FastLanes) Global SUM/AVG must match Arrow bit-for-bit"
        );

        // 2. SingleInt64 GROUP BY over Slice(FoR(BitPacked)).
        let single_shape = KeyShape::SingleInt64 { col_idx: 0 };
        let count_mode = AggMode::CountOnly;
        let single_schema = Arc::new(Schema::new(vec![
            Field::new("k0", DataType::Int64, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let mut wf_vortex = WorkerState::new(&single_shape, &count_mode, 2, &task_ctx, 2);
        wf_vortex
            .ingest_batch(
                VortexScanBatch::Vortex(struct_arr),
                &single_shape,
                &count_mode,
                &mut vctx,
            )
            .expect("single vortex");
        let single_l1_hits = match &wf_vortex {
            WorkerState::Fixed {
                fastlanes_l1_chunks,
                ..
            } => *fastlanes_l1_chunks,
            _ => panic!("expected Fixed worker"),
        };
        assert!(
            single_l1_hits > 0,
            "Slice(FoR(BitPacked)) SingleInt64 MUST hit FastLanes L1 unpack (got {single_l1_hits})"
        );

        let mut wf_arrow = WorkerState::new(&single_shape, &count_mode, 2, &task_ctx, 3);
        wf_arrow
            .ingest_batch(
                VortexScanBatch::Arrow(arrow_batch),
                &single_shape,
                &count_mode,
                &mut vctx,
            )
            .expect("single arrow");

        let metrics = ExecutionPlanMetricsSet::new();
        let mut v_out = Vec::new();
        if let WorkerState::Fixed { shards, .. } = wf_vortex {
            for (p, shard) in shards.into_iter().enumerate() {
                let batches: Vec<RecordBatch> = stream_phase2_fixed(
                    vec![shard],
                    Vec::new(),
                    single_shape.clone(),
                    count_mode.clone(),
                    None,
                    Arc::clone(&single_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("p2 vortex");
                v_out.extend(batches);
            }
        }
        let mut a_out = Vec::new();
        if let WorkerState::Fixed { shards, .. } = wf_arrow {
            for (p, shard) in shards.into_iter().enumerate() {
                let batches: Vec<RecordBatch> = stream_phase2_fixed(
                    vec![shard],
                    Vec::new(),
                    single_shape.clone(),
                    count_mode.clone(),
                    None,
                    Arc::clone(&single_schema),
                    Arc::clone(&task_ctx),
                    p,
                    BaselineMetrics::new(&metrics, p),
                )
                .try_collect()
                .await
                .expect("p2 arrow");
                a_out.extend(batches);
            }
        }
        assert_eq!(
            canonical_sorted_rows(&v_out),
            canonical_sorted_rows(&a_out),
            "Slice(FoR(BitPacked)) SingleInt64 GROUP BY must match Arrow bit-for-bit"
        );
    }

    #[tokio::test]
    async fn vortex_agg_presence_single_i64_one_hop_16b() {
        use std::sync::atomic::Ordering::Relaxed;

        const {
            assert!(size_of::<SingleI64Slot>() == 16);
            assert!(size_of::<Int64Int32CountSlot>() == 24);
        }

        let session = VortexSession::default();
        let mut vctx = session.create_execution_ctx();
        let ctx = SessionContext::new();
        let task_ctx = ctx.task_ctx();
        let metrics = ExecutionPlanMetricsSet::new();

        // 10,000 unique Int64 keys + NULLs + skewed duplicates (forces adaptive
        // switch to ScatteredI64 and 32-way L3 sub-bucket Phase 2 merge on 1 partition!).
        let mut keys: Vec<Option<i64>> = Vec::with_capacity(11_000);
        for i in 0_i64..10_000 {
            keys.push(Some(i));
        }
        // Skewed counts for Top-K testing + 7 NULLs.
        for _ in 0..7 {
            keys.push(None);
        }
        for rank in 0_i64..20 {
            for _ in 0..(25 - rank) {
                keys.push(Some(rank));
            }
        }
        let k1s: Vec<Option<i32>> = keys
            .iter()
            .enumerate()
            .map(|(idx, k)| {
                if idx % 17 == 0 {
                    None
                } else {
                    Some(i32::try_from(k.unwrap_or(0) % 97).expect("i32"))
                }
            })
            .collect();

        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("k0", DataType::Int64, true),
                Field::new("k1", DataType::Int32, true),
            ])),
            vec![
                Arc::new(Int64Array::from(keys.clone())),
                Arc::new(Int32Array::from(k1s.clone())),
            ],
        )
        .expect("batch");

        ctx.register_batch("t_one_hop", batch.clone())
            .expect("register");

        // 1. SingleInt64 + CountOnly (full, Top-K count DESC, Top-K key ASC NULLS FIRST) + Empty.
        let single_shape = KeyShape::SingleInt64 { col_idx: 0 };
        let count_schema = Arc::new(Schema::new(vec![
            Field::new("k0", DataType::Int64, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let empty_schema = Arc::new(Schema::new(vec![Field::new("k0", DataType::Int64, true)]));

        // Full CountOnly over 1 partition (guaranteed > ADAPTIVE_SCATTER_THRESHOLD -> ScatteredI64!).
        let phase2_before = SINGLE_I64_ONE_HOP_PHASE2_CALLS.load(Relaxed);
        let mut worker = WorkerState::new(&single_shape, &AggMode::CountOnly, 1, &task_ctx, 0);
        worker
            .ingest_batch(
                VortexScanBatch::Arrow(batch.clone()),
                &single_shape,
                &AggMode::CountOnly,
                &mut vctx,
            )
            .expect("ingest");
        let WorkerState::Fixed { shards, .. } = worker else {
            panic!("expected Fixed");
        };
        assert!(
            matches!(shards[0], FixedPhase1Shard::ScatteredI64 { .. }),
            "10,000 unique SingleInt64 keys MUST transition to ScatteredI64"
        );
        let got_full: Vec<RecordBatch> = stream_phase2_fixed(
            shards,
            Vec::new(),
            single_shape.clone(),
            AggMode::CountOnly,
            None,
            Arc::clone(&count_schema),
            Arc::clone(&task_ctx),
            0,
            BaselineMetrics::new(&metrics, 0),
        )
        .try_collect()
        .await
        .expect("p2 full");
        assert!(
            SINGLE_I64_ONE_HOP_PHASE2_CALLS.load(Relaxed) > phase2_before,
            "SingleInt64 Phase 2 MUST run the 1-hop SingleI64Table path"
        );

        let expected_full = ctx
            .sql("SELECT k0, COUNT(*) AS c FROM t_one_hop GROUP BY k0")
            .await
            .expect("sql")
            .collect()
            .await
            .expect("collect");
        assert_eq!(
            canonical_sorted_rows(&got_full),
            canonical_sorted_rows(&expected_full),
            "1-hop SingleI64Table full CountOnly (with NULLs + scatter) must match DataFusion SQL"
        );

        // Top-K count DESC LIMIT 10 (Q15 shape).
        let mut worker = WorkerState::new(&single_shape, &AggMode::CountOnly, 1, &task_ctx, 1);
        worker
            .ingest_batch(
                VortexScanBatch::Arrow(batch.clone()),
                &single_shape,
                &AggMode::CountOnly,
                &mut vctx,
            )
            .expect("ingest");
        let WorkerState::Fixed { shards, .. } = worker else {
            panic!("expected Fixed");
        };
        let got_top_count: Vec<RecordBatch> = stream_phase2_fixed(
            shards,
            Vec::new(),
            single_shape.clone(),
            AggMode::CountOnly,
            Some(TopKSpec {
                sort_col_idx: 1,
                descending: true,
                nulls_first: false,
                limit: 10,
            }),
            Arc::clone(&count_schema),
            Arc::clone(&task_ctx),
            0,
            BaselineMetrics::new(&metrics, 1),
        )
        .try_collect()
        .await
        .expect("p2 top count");
        let expected_top_count = ctx
            .sql("SELECT k0, COUNT(*) AS c FROM t_one_hop GROUP BY k0 ORDER BY c DESC LIMIT 10")
            .await
            .expect("sql")
            .collect()
            .await
            .expect("collect");
        assert_eq!(
            canonical_sorted_rows(&got_top_count),
            canonical_sorted_rows(&expected_top_count),
            "1-hop SingleI64Table Top-K count DESC must match DataFusion SQL"
        );

        // Top-K key ASC NULLS FIRST LIMIT 12.
        let mut worker = WorkerState::new(&single_shape, &AggMode::CountOnly, 1, &task_ctx, 2);
        worker
            .ingest_batch(
                VortexScanBatch::Arrow(batch.clone()),
                &single_shape,
                &AggMode::CountOnly,
                &mut vctx,
            )
            .expect("ingest");
        let WorkerState::Fixed { shards, .. } = worker else {
            panic!("expected Fixed");
        };
        let got_top_key: Vec<RecordBatch> = stream_phase2_fixed(
            shards,
            Vec::new(),
            single_shape.clone(),
            AggMode::CountOnly,
            Some(TopKSpec {
                sort_col_idx: 0,
                descending: false,
                nulls_first: true,
                limit: 12,
            }),
            Arc::clone(&count_schema),
            Arc::clone(&task_ctx),
            0,
            BaselineMetrics::new(&metrics, 2),
        )
        .try_collect()
        .await
        .expect("p2 top key");
        let expected_top_key = ctx
            .sql("SELECT k0, COUNT(*) AS c FROM t_one_hop GROUP BY k0 ORDER BY k0 ASC NULLS FIRST LIMIT 12")
            .await
            .expect("sql")
            .collect()
            .await
            .expect("collect");
        assert_eq!(
            canonical_sorted_rows(&got_top_key),
            canonical_sorted_rows(&expected_top_key),
            "1-hop SingleI64Table Top-K key ASC NULLS FIRST must match DataFusion SQL"
        );

        // AggMode::Empty (Q04 DISTINCT shape).
        let mut worker = WorkerState::new(&single_shape, &AggMode::Empty, 1, &task_ctx, 3);
        worker
            .ingest_batch(
                VortexScanBatch::Arrow(batch.clone()),
                &single_shape,
                &AggMode::Empty,
                &mut vctx,
            )
            .expect("ingest");
        let WorkerState::Fixed { shards, .. } = worker else {
            panic!("expected Fixed");
        };
        let got_distinct: Vec<RecordBatch> = stream_phase2_fixed(
            shards,
            Vec::new(),
            single_shape,
            AggMode::Empty,
            None,
            empty_schema,
            Arc::clone(&task_ctx),
            0,
            BaselineMetrics::new(&metrics, 3),
        )
        .try_collect()
        .await
        .expect("p2 distinct");
        let expected_distinct = ctx
            .sql("SELECT DISTINCT k0 FROM t_one_hop")
            .await
            .expect("sql")
            .collect()
            .await
            .expect("collect");
        assert_eq!(
            canonical_sorted_rows(&got_distinct),
            canonical_sorted_rows(&expected_distinct),
            "1-hop SingleI64Table DISTINCT (with NULLs + scatter) must match DataFusion SQL"
        );

        // 2. Int64Int32 + CountOnly (Q08 shape) over 1-hop 24-byte Int64Int32CountTable.
        let i64_i32_shape = KeyShape::Int64Int32 {
            i64_col: 0,
            i32_src: Int32KeySource::Column(1),
            output_order: [KeySlot::Int64, KeySlot::Int32],
        };
        let i64_i32_schema = Arc::new(Schema::new(vec![
            Field::new("k0", DataType::Int64, true),
            Field::new("k1", DataType::Int32, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let mut worker = WorkerState::new(&i64_i32_shape, &AggMode::CountOnly, 1, &task_ctx, 4);
        worker
            .ingest_batch(
                VortexScanBatch::Arrow(batch),
                &i64_i32_shape,
                &AggMode::CountOnly,
                &mut vctx,
            )
            .expect("ingest q08");
        let WorkerState::Fixed { shards, .. } = worker else {
            panic!("expected Fixed");
        };
        assert!(
            matches!(shards[0], FixedPhase1Shard::ScatteredI64I32Count { .. }),
            "10,000 unique (i64, i32) keys MUST transition to ScatteredI64I32Count"
        );
        let got_q08: Vec<RecordBatch> = stream_phase2_fixed(
            shards,
            Vec::new(),
            i64_i32_shape,
            AggMode::CountOnly,
            None,
            i64_i32_schema,
            task_ctx,
            0,
            BaselineMetrics::new(&metrics, 4),
        )
        .try_collect()
        .await
        .expect("p2 q08");
        let expected_q08 = ctx
            .sql("SELECT k0, k1, COUNT(*) AS c FROM t_one_hop GROUP BY k0, k1")
            .await
            .expect("sql")
            .collect()
            .await
            .expect("collect");
        assert_eq!(
            canonical_sorted_rows(&got_q08),
            canonical_sorted_rows(&expected_q08),
            "1-hop Int64Int32CountTable CountOnly (with NULLs + scatter) must match DataFusion SQL"
        );
    }
}
