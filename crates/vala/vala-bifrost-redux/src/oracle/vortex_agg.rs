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
use datafusion::common::runtime::SpawnedTask;
use datafusion::common::tree_node::{TreeNode as _, TreeNodeRecursion};
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::datasource::source::DataSourceExec;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryReservation};
use datafusion::physical_expr::expressions::{CastExpr, Column, Literal};
use datafusion::physical_expr::{EquivalenceProperties, PhysicalExpr, ScalarFunctionExpr};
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
use vortex::mask::Mask;
use vortex_datafusion::{VortexScanBatch, VortexSource};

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

/// Whether `fuse_vortex_aggregates` fuses single-key (`SingleInt64`,
/// `SingleUtf8View`) and global (`Empty`) aggregates.
///
/// Composite shapes (`Int64Int32`, `Int64Utf8View`, `Int64Int32Utf8View`) are
/// always fused; single-key and global shapes are deferred to DataFusion's
/// SIMD/AMAC engine until compressed-domain encoding support lands.
const FUSE_SINGLE_KEY_AND_GLOBAL: bool = false;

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

/// Fast 16-byte dual-lane byte-slice hash with 2× instruction-level parallelism.
#[inline]
fn hash_bytes(bytes: &[u8]) -> u64 {
    const K1: u64 = 0x517c_c1b7_2722_0a95;
    const K2: u64 = 0x9e37_79b9_7f4a_7c15;
    let len = bytes.len();
    let mut h0 = (len as u64).wrapping_mul(K2);
    if len <= 8 {
        if len == 0 {
            return mix64(h0);
        }
        let mut word = 0_u64;
        for (i, &b) in bytes.iter().enumerate() {
            word |= u64::from(b) << (i * 8);
        }
        return mix64((h0 ^ word).wrapping_mul(K1));
    }
    let mut h1 = (len as u64).wrapping_mul(K1);
    let (chunks16, rem16) = bytes.as_chunks::<16>();
    for chunk in chunks16 {
        let w0 = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        let w1 = u64::from_le_bytes([
            chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14], chunk[15],
        ]);
        h0 = (h0.rotate_left(5) ^ w0).wrapping_mul(K1);
        h1 = (h1.rotate_left(7) ^ w1).wrapping_mul(K2);
    }
    let (chunks8, rem) = rem16.as_chunks::<8>();
    for chunk in chunks8 {
        let word = u64::from_le_bytes(*chunk);
        h0 = (h0.rotate_left(5) ^ word).wrapping_mul(K1);
    }
    if !rem.is_empty() {
        let mut tail = 0_u64;
        for (i, &b) in rem.iter().enumerate() {
            tail |= u64::from(b) << (i * 8);
        }
        h1 = (h1.rotate_left(7) ^ tail).wrapping_mul(K2);
    }
    mix64(h0 ^ h1.rotate_left(31))
}

/// Fast hash for an optional byte slice (`None` maps to a distinct sentinel).
#[inline]
fn hash_opt_bytes(bytes: Option<&[u8]>) -> u64 {
    match bytes {
        Some(b) => hash_bytes(b),
        None => 0x243f_6a88_85a3_08d3,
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

/// Decoded integer column over a single Vortex chunk or Arrow `RecordBatch`.
enum DecodedIntCol {
    /// Constant value across all rows in the chunk (`O(1)`).
    Constant(Option<i64>),
    /// Dictionary-encoded integers (`O(|dict|)` values + codes).
    Dict {
        values: Vec<Option<i64>>,
        codes: Vec<Option<u32>>,
    },
    /// Flat primitive `Int16` array with optional validity mask.
    Int16 {
        values: Vec<i16>,
        validity: Option<Vec<bool>>,
    },
    /// Flat primitive `Int32` array with optional validity mask.
    Int32 {
        values: Vec<i32>,
        validity: Option<Vec<bool>>,
    },
    /// Flat primitive `Int64` array with optional validity mask.
    Int64 {
        values: Vec<i64>,
        validity: Option<Vec<bool>>,
    },
}

impl DecodedIntCol {
    /// Returns the optional `i64` value at `row`.
    #[inline]
    fn get_i64(&self, row: usize) -> Option<i64> {
        match self {
            Self::Constant(v) => *v,
            Self::Dict { values, codes } => codes[row].and_then(|c| values[c as usize]),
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

/// Converts a Vortex `Mask` to `Option<Vec<bool>>` (`None` when all valid).
fn mask_to_opt_bools(mask: &Mask, len: usize) -> Option<Vec<bool>> {
    match mask {
        Mask::AllTrue(_) => None,
        Mask::AllFalse(_) => Some(vec![false; len]),
        Mask::Values(values) => {
            let mut out = Vec::with_capacity(len);
            let bits = values.bit_buffer();
            for i in 0..len {
                out.push(bits.value(i));
            }
            Some(out)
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
    let mask = prim
        .validity()
        .and_then(|v| v.execute_mask(prim.len(), ctx))
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let validity = mask_to_opt_bools(&mask, prim.len());
    match prim.ptype() {
        PType::I16 => Ok(DecodedIntCol::Int16 {
            values: prim.as_slice::<i16>().to_vec(),
            validity,
        }),
        PType::I32 => Ok(DecodedIntCol::Int32 {
            values: prim.as_slice::<i32>().to_vec(),
            validity,
        }),
        PType::I64 => Ok(DecodedIntCol::Int64 {
            values: prim.as_slice::<i64>().to_vec(),
            validity,
        }),
        other => Err(DataFusionError::Execution(format!(
            "unsupported Vortex primitive integer ptype: {other:?}"
        ))),
    }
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
                        AggOp::Sum { .. } => {
                            if let Some(col) = &agg_cols[i] {
                                match col {
                                    DecodedIntCol::Constant(v) => {
                                        self.slots[i].accumulate_constant(*op, *v, num_rows as u64);
                                    }
                                    DecodedIntCol::Int16 {
                                        values,
                                        validity: None,
                                    } => {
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
                                    }
                                    DecodedIntCol::Int32 {
                                        values,
                                        validity: None,
                                    } => {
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
                                    }
                                    DecodedIntCol::Int64 {
                                        values,
                                        validity: None,
                                    } => {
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
                                    }
                                    _ => {
                                        for r in 0..num_rows {
                                            self.slots[i].accumulate_row(*op, col.get_i64(r));
                                        }
                                    }
                                }
                            }
                        }
                        AggOp::Avg { .. } => {
                            if let Some(col) = &agg_cols[i] {
                                match col {
                                    DecodedIntCol::Constant(v) => {
                                        self.slots[i].accumulate_constant(*op, *v, num_rows as u64);
                                    }
                                    DecodedIntCol::Int16 {
                                        values,
                                        validity: None,
                                    } => {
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
                                    }
                                    DecodedIntCol::Int32 {
                                        values,
                                        validity: None,
                                    } => {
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
                                    }
                                    DecodedIntCol::Int64 {
                                        values,
                                        validity: None,
                                    } => {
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
                                    }
                                    _ => {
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

/// Open-addressing hash table for fixed-width keys using compact 4-byte
/// `buckets: Vec<u32>` indexing into dense `entries: Vec<FixedEntry>` so the
/// probe array stays L3-resident across all 32 sub-buckets.
struct FixedHashTable {
    buckets: Vec<u32>,
    entries: Vec<FixedEntry>,
    acc_slots: Vec<AccSlot>,
    num_aggs: usize,
}

impl FixedHashTable {
    /// Creates an empty hash table configured for `agg_mode`.
    fn new(agg_mode: &AggMode) -> Self {
        Self {
            buckets: Vec::new(),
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

    /// Resets buckets, entries, and accumulators in place so the table can be
    /// reused across all 32 L3-resident sub-buckets.
    fn clear_for_reuse(&mut self) {
        self.buckets.fill(u32::MAX);
        self.entries.clear();
        self.acc_slots.clear();
    }

    /// Returns total heap bytes currently reserved by this table's buffers.
    fn allocated_bytes(&self) -> usize {
        self.buckets.capacity() * size_of::<u32>()
            + self.entries.capacity() * size_of::<FixedEntry>()
            + self.acc_slots.capacity() * size_of::<AccSlot>()
    }

    /// Doubles the bucket array when load factor reaches 0.7.
    #[inline]
    fn maybe_grow(&mut self) {
        let len = self.entries.len();
        let cap = self.buckets.len();
        if cap == 0 || (len + 1) * 10 >= cap * 7 {
            let new_cap = if cap == 0 { 64 } else { cap * 2 };
            let mask = new_cap - 1;
            let mut new_buckets = vec![u32::MAX; new_cap];
            for (idx, entry) in self.entries.iter().enumerate() {
                let mut slot = hash_to_bucket(entry.hash, new_cap);
                while new_buckets[slot] != u32::MAX {
                    slot = (slot + 1) & mask;
                }
                new_buckets[slot] = u32::try_from(idx).expect("group count fits in u32");
            }
            self.buckets = new_buckets;
        }
    }

    /// Finds or inserts `key` with precomputed `hash`, returning the entry
    /// index in `self.entries`.
    #[inline]
    fn get_or_insert(&mut self, hash: u64, key: FixedKey, is_general: bool) -> usize {
        self.maybe_grow();
        let cap = self.buckets.len();
        let mask = cap - 1;
        let mut slot = hash_to_bucket(hash, cap);
        loop {
            let entry_idx = self.buckets[slot];
            if entry_idx == u32::MAX {
                let new_idx = self.entries.len();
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
                self.buckets[slot] = u32::try_from(new_idx).expect("group count fits in u32");
                return new_idx;
            }
            let existing = &self.entries[entry_idx as usize];
            if existing.hash == hash && existing.key == key {
                return entry_idx as usize;
            }
            slot = (slot + 1) & mask;
        }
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

    /// Checks whether a `Table` shard has crossed the high-cardinality
    /// threshold and transitions it to 32-way L3-resident flat scatter.
    fn maybe_switch_to_scatter(&mut self, agg_mode: &AggMode, single_i64_compact: bool) {
        let should_switch = match self {
            Self::Table { table, rows_seen } => {
                table.len() >= ADAPTIVE_SCATTER_THRESHOLD && (table.len() as u64) * 2 > *rows_seen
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
                if table.len() == ADAPTIVE_SCATTER_THRESHOLD {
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
                    null_bits: 0,
                });
            }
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
                if table.len() == ADAPTIVE_SCATTER_THRESHOLD {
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

/// Phase 1 local partitioned hash table for string-keyed shapes.
struct LocalStrHashTable {
    buckets: Vec<u32>,
    entries: Vec<StrEntry<LocalStrKey>>,
    acc_slots: Vec<AccSlot>,
    arena: Vec<u8>,
    num_aggs: usize,
}

impl LocalStrHashTable {
    /// Creates an empty Phase 1 local string-keyed hash table.
    fn new(agg_mode: &AggMode) -> Self {
        Self {
            buckets: Vec::new(),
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
        self.buckets.fill(u32::MAX);
        self.entries.clear();
        self.acc_slots.clear();
        self.arena.clear();
    }

    /// Returns total heap bytes allocated by this table and its string arena.
    fn allocated_bytes(&self) -> usize {
        self.buckets.capacity() * size_of::<u32>()
            + self.entries.capacity() * size_of::<StrEntry<LocalStrKey>>()
            + self.acc_slots.capacity() * size_of::<AccSlot>()
            + self.arena.capacity()
    }

    /// Doubles the bucket array when load factor reaches 0.7.
    #[inline]
    fn maybe_grow(&mut self) {
        let len = self.entries.len();
        let cap = self.buckets.len();
        if cap == 0 || (len + 1) * 10 >= cap * 7 {
            let new_cap = if cap == 0 { 64 } else { cap * 2 };
            let mask = new_cap - 1;
            let mut new_buckets = vec![u32::MAX; new_cap];
            for (idx, entry) in self.entries.iter().enumerate() {
                let mut slot = hash_to_bucket(entry.hash, new_cap);
                while new_buckets[slot] != u32::MAX {
                    slot = (slot + 1) & mask;
                }
                new_buckets[slot] = u32::try_from(idx).expect("group count fits in u32");
            }
            self.buckets = new_buckets;
        }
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
        self.maybe_grow();
        let cap = self.buckets.len();
        let mask = cap - 1;
        let mut slot = hash_to_bucket(hash, cap);
        loop {
            let entry_idx = self.buckets[slot];
            if entry_idx == u32::MAX {
                let str_key = LocalStrKey::from_opt_bytes(str_bytes, &mut self.arena);
                let new_idx = self.entries.len();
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
                self.buckets[slot] = u32::try_from(new_idx).expect("group count fits in u32");
                return new_idx;
            }
            let existing = &self.entries[entry_idx as usize];
            if existing.hash == hash
                && existing.key.k0 == fixed.k0
                && existing.key.k1 == fixed.k1
                && existing.key.null_bits == fixed.null_bits
                && existing.key.str_key.as_bytes(&self.arena) == str_bytes
            {
                return entry_idx as usize;
            }
            slot = (slot + 1) & mask;
        }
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
        agg_cols: &[Option<DecodedIntCol>],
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
}

/// Phase 2 zero-copy merged hash table for string-keyed shapes.
struct MergedStrHashTable {
    buckets: Vec<u32>,
    entries: Vec<StrEntry<MergedStrKey>>,
    acc_slots: Vec<AccSlot>,
    arenas: Vec<Vec<u8>>,
    num_aggs: usize,
}

impl MergedStrHashTable {
    /// Creates a Phase 2 merged table owning the Phase 1 worker string arenas.
    fn new(agg_mode: &AggMode, arenas: Vec<Vec<u8>>, estimated_entries: usize) -> Self {
        let cap = (estimated_entries.saturating_mul(2))
            .next_power_of_two()
            .max(64);
        let num_aggs = match agg_mode {
            AggMode::Empty | AggMode::CountOnly => 0,
            AggMode::General(ops) => ops.len(),
        };
        Self {
            buckets: vec![u32::MAX; cap],
            entries: Vec::with_capacity(estimated_entries),
            acc_slots: Vec::with_capacity(estimated_entries.saturating_mul(num_aggs)),
            arenas,
            num_aggs,
        }
    }

    /// Resets entries, accumulators, and buckets in place so the table can be
    /// reused across all 32 L3-resident sub-buckets without freeing or
    /// reallocating large buffers.
    fn clear_for_reuse(&mut self) {
        self.buckets.fill(u32::MAX);
        self.entries.clear();
        self.acc_slots.clear();
    }

    /// Returns bytes allocated solely by the Phase 2 hash table structures
    /// (`buckets`, `entries`, `acc_slots`), excluding `arenas` which remain
    /// accounted under the transferred Phase 1 [`MemoryReservation`]s.
    fn table_only_allocated_bytes(&self) -> usize {
        self.buckets.capacity() * size_of::<u32>()
            + self.entries.capacity() * size_of::<StrEntry<MergedStrKey>>()
            + self.acc_slots.capacity() * size_of::<AccSlot>()
    }

    /// Doubles the bucket array when load factor reaches 0.7.
    #[inline]
    fn maybe_grow(&mut self) {
        let len = self.entries.len();
        let cap = self.buckets.len();
        if (len + 1) * 10 >= cap * 7 {
            let new_cap = (cap * 2).max(64);
            let mask = new_cap - 1;
            let mut new_buckets = vec![u32::MAX; new_cap];
            for (idx, entry) in self.entries.iter().enumerate() {
                let mut slot = hash_to_bucket(entry.hash, new_cap);
                while new_buckets[slot] != u32::MAX {
                    slot = (slot + 1) & mask;
                }
                new_buckets[slot] = u32::try_from(idx).expect("group count fits in u32");
            }
            self.buckets = new_buckets;
        }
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
        self.maybe_grow();
        let merged_str = entry.key.str_key.into_merged(worker_idx);
        let cap = self.buckets.len();
        let mask = cap - 1;
        let mut slot = hash_to_bucket(entry.hash, cap);
        loop {
            let existing_idx = self.buckets[slot];
            if existing_idx == u32::MAX {
                let new_idx = self.entries.len();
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
                self.buckets[slot] = u32::try_from(new_idx).expect("group count fits in u32");
                return;
            }
            let existing = &mut self.entries[existing_idx as usize];
            if existing.hash == entry.hash
                && existing.key.k0 == entry.key.k0
                && existing.key.k1 == entry.key.k1
                && existing.key.null_bits == entry.key.null_bits
                && existing.key.str_key.as_bytes(&self.arenas) == merged_str.as_bytes(&self.arenas)
            {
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
                return;
            }
            slot = (slot + 1) & mask;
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
) {
    if l2_table.entries.is_empty() {
        return;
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

/// Per-worker Phase 1 accumulator state.
enum WorkerState {
    Global(GlobalAcc),
    Fixed {
        shards: Vec<FixedPhase1Shard>,
        reservation: MemoryReservation,
    },
    Str {
        /// Single L2-resident pre-aggregation table (~512 KB, flushed at
        /// [`PHASE1_STR_L2_FLUSH_ENTRIES`]).
        l2_table: LocalStrHashTable,
        /// `P` output partition buffers receiving flushed unique entries.
        parts: Vec<FlushedStrPart>,
        reservation: MemoryReservation,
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
                    .map(|_| FixedPhase1Shard::new(agg_mode))
                    .collect();
                let reservation =
                    MemoryConsumer::new(format!("VortexAggregateExec[p1:{worker_idx}]"))
                        .register(context.memory_pool());
                Self::Fixed {
                    shards,
                    reservation,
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
                    l2_table,
                    parts,
                    reservation,
                }
            }
        }
    }

    /// Updates the worker's [`MemoryReservation`] to match current allocations.
    fn sync_memory(&mut self) -> DataFusionResult<()> {
        match self {
            Self::Global(_) => Ok(()),
            Self::Fixed {
                shards,
                reservation,
            } => {
                let bytes: usize = shards.iter().map(FixedPhase1Shard::allocated_bytes).sum();
                reservation.try_resize(bytes)
            }
            Self::Str {
                l2_table,
                parts,
                reservation,
            } => {
                let parts_bytes: usize = parts.iter().map(FlushedStrPart::allocated_bytes).sum();
                reservation.try_resize(l2_table.allocated_bytes() + parts_bytes)
            }
        }
    }

    /// Flushes any remaining L2-resident string entries into the `P` output
    /// partition buffers at worker EOF and updates the memory reservation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the final partition
    /// buffer growth exceeds the memory pool.
    fn finish(&mut self, agg_mode: &AggMode) -> DataFusionResult<()> {
        if let Self::Str {
            l2_table, parts, ..
        } = self
        {
            flush_l2_str_to_parts(l2_table, parts, agg_mode);
            *l2_table = LocalStrHashTable::new(agg_mode);
            self.sync_memory()?;
        }
        Ok(())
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
                // preserving all child column encodings such as DictArray and BitPacked).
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
                        if let Self::Global(acc) = self {
                            acc.accumulate_batch(num_rows, agg_mode, &agg_cols);
                        }
                    }
                    KeyShape::SingleInt64 { col_idx } => {
                        let k0_col = decode_vortex_int_col(&fields[*col_idx], ctx)?;
                        self.ingest_single_i64(num_rows, &k0_col, agg_mode, &agg_cols);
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
                        let str_col = decode_vortex_str_col(&fields[*col_idx], ctx)?;
                        self.ingest_single_str(num_rows, &str_col, agg_mode, &agg_cols);
                    }
                    KeyShape::Int64Utf8View {
                        i64_col, str_col, ..
                    } => {
                        let k0_col = decode_vortex_int_col(&fields[*i64_col], ctx)?;
                        let s_col = decode_vortex_str_col(&fields[*str_col], ctx)?;
                        self.ingest_i64_str(num_rows, &k0_col, &s_col, agg_mode, &agg_cols);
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
                        let s_col = decode_vortex_str_col(&fields[*str_col], ctx)?;
                        self.ingest_i64_i32_str(
                            num_rows,
                            (&k0_col, &k1_col, *i32_src),
                            &s_col,
                            agg_mode,
                            &agg_cols,
                        );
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
                        self.ingest_single_str(num_rows, &str_col, agg_mode, &agg_cols);
                    }
                    KeyShape::Int64Utf8View {
                        i64_col, str_col, ..
                    } => {
                        let k0_col = decode_arrow_int_col(&batch, *i64_col)?;
                        let s_col = decode_arrow_str_col(&batch, *str_col)?;
                        self.ingest_i64_str(num_rows, &k0_col, &s_col, agg_mode, &agg_cols);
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
                        );
                    }
                }
            }
        }
        self.sync_memory()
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
        // Tight non-null slice fast path for SingleInt64 + CountOnly / Empty (`Q04`, `Q15`),
        // using compact 16-byte `SingleI64ScatterRow`s when scattered.
        if let DecodedIntCol::Int64 {
            values,
            validity: None,
        } = k0_col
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
        // Tight non-null fast path for Q32 (`(i64, i32)` + `COUNT(*), SUM(i16), AVG(i16)`).
        if matches!(i32_src, Int32KeySource::Column(_))
            && let DecodedIntCol::Int64 {
                values: k0_vals,
                validity: None,
            } = k0_col
            && let DecodedIntCol::Int32 {
                values: k1_vals,
                validity: None,
            } = k1_col
            && let AggMode::General(ops) = agg_mode
        {
            let non_count_cols: Vec<&[i16]> = agg_cols
                .iter()
                .filter_map(|opt| match opt {
                    Some(DecodedIntCol::Int16 {
                        values,
                        validity: None,
                    }) => Some(values.as_slice()),
                    _ => None,
                })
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

    /// Ingests a decoded `SingleUtf8View` batch into the worker's single
    /// L2-resident pre-aggregation table, exploiting `ConstantArray` and
    /// `DictArray` fast paths and flushing to `parts` at
    /// [`PHASE1_STR_L2_FLUSH_ENTRIES`].
    fn ingest_single_str(
        &mut self,
        num_rows: usize,
        str_col: &DecodedStrCol<'_>,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
    ) {
        let Self::Str {
            l2_table, parts, ..
        } = self
        else {
            return;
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
                let hash = hash_opt_bytes(bytes);
                if matches!(agg_mode, AggMode::Empty) {
                    let _ = l2_table.get_or_insert(hash, empty_fixed, bytes, false);
                } else {
                    l2_table.add_count(hash, empty_fixed, bytes, num_rows);
                }
                if l2_table.entries.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                    flush_l2_str_to_parts(l2_table, parts, agg_mode);
                }
            }
            // O(|dict|) DictArray fast path: count occurrences per code first,
            // then hash and insert each referenced dictionary value ONCE!
            DecodedStrCol::Dict {
                values,
                values_validity,
                codes,
            } if matches!(agg_mode, AggMode::Empty | AggMode::CountOnly) => {
                let dict_len = values.len();
                let mut code_counts = vec![0_usize; dict_len + 1];
                for code_opt in codes {
                    match code_opt {
                        Some(c) => {
                            let idx = *c as usize;
                            if values_validity.value(idx) {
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
                for (idx, &cnt) in code_counts[..dict_len].iter().enumerate() {
                    if cnt == 0 {
                        continue;
                    }
                    let bytes = Some(varbinview_bytes_at(values, idx));
                    let hash = hash_opt_bytes(bytes);
                    if matches!(agg_mode, AggMode::Empty) {
                        let _ = l2_table.get_or_insert(hash, empty_fixed, bytes, false);
                    } else {
                        l2_table.add_count(hash, empty_fixed, bytes, cnt);
                    }
                    if l2_table.entries.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                        flush_l2_str_to_parts(l2_table, parts, agg_mode);
                    }
                }
                let null_cnt = code_counts[dict_len];
                if null_cnt > 0 {
                    let hash = hash_opt_bytes(None);
                    if matches!(agg_mode, AggMode::Empty) {
                        let _ = l2_table.get_or_insert(hash, empty_fixed, None, false);
                    } else {
                        l2_table.add_count(hash, empty_fixed, None, null_cnt);
                    }
                    if l2_table.entries.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                        flush_l2_str_to_parts(l2_table, parts, agg_mode);
                    }
                }
            }
            // DictArray with General aggs: pre-hash dictionary values ONCE!
            DecodedStrCol::Dict {
                values,
                values_validity,
                codes,
            } => {
                let dict_len = values.len();
                let mut val_hashes = Vec::with_capacity(dict_len);
                for idx in 0..dict_len {
                    let h = if values_validity.value(idx) {
                        hash_bytes(varbinview_bytes_at(values, idx))
                    } else {
                        hash_opt_bytes(None)
                    };
                    val_hashes.push(h);
                }
                let null_hash = hash_opt_bytes(None);
                for (r, code_opt) in codes.iter().enumerate() {
                    let (hash, bytes) = match code_opt {
                        Some(c) if values_validity.value(*c as usize) => {
                            let idx = *c as usize;
                            (val_hashes[idx], Some(varbinview_bytes_at(values, idx)))
                        }
                        _ => (null_hash, None),
                    };
                    l2_table.add_row(hash, empty_fixed, bytes, agg_mode, agg_cols, r);
                    if l2_table.entries.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                        flush_l2_str_to_parts(l2_table, parts, agg_mode);
                    }
                }
            }
            _ => {
                for r in 0..num_rows {
                    let bytes = str_col.get_bytes(r);
                    let hash = hash_opt_bytes(bytes);
                    l2_table.add_row(hash, empty_fixed, bytes, agg_mode, agg_cols, r);
                    if l2_table.entries.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                        flush_l2_str_to_parts(l2_table, parts, agg_mode);
                    }
                }
            }
        }
    }

    /// Ingests a decoded `Int64Utf8View` batch into the L2-resident table,
    /// pre-hashing `DictArray` values once per chunk.
    fn ingest_i64_str(
        &mut self,
        num_rows: usize,
        k0_col: &DecodedIntCol,
        str_col: &DecodedStrCol<'_>,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
    ) {
        let Self::Str {
            l2_table, parts, ..
        } = self
        else {
            return;
        };
        match str_col {
            // Pre-hash dictionary string values ONCE in O(|dict|)!
            DecodedStrCol::Dict {
                values,
                values_validity,
                codes,
            } => {
                let dict_len = values.len();
                let mut val_hashes = Vec::with_capacity(dict_len);
                for idx in 0..dict_len {
                    let h = if values_validity.value(idx) {
                        hash_bytes(varbinview_bytes_at(values, idx))
                    } else {
                        hash_opt_bytes(None)
                    };
                    val_hashes.push(h);
                }
                let null_hash = hash_opt_bytes(None);
                for (r, code_opt) in codes.iter().enumerate() {
                    let v0 = k0_col.get_i64(r);
                    let fk = FixedKey::from_i64(v0);
                    let (sh, bytes) = match code_opt {
                        Some(c) if values_validity.value(*c as usize) => {
                            let idx = *c as usize;
                            (val_hashes[idx], Some(varbinview_bytes_at(values, idx)))
                        }
                        _ => (null_hash, None),
                    };
                    let hash = combine_hashes(hash_opt_i64(v0), sh);
                    l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
                    if l2_table.entries.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                        flush_l2_str_to_parts(l2_table, parts, agg_mode);
                    }
                }
            }
            DecodedStrCol::Constant(opt) => {
                let bytes = opt.as_deref();
                let sh = hash_opt_bytes(bytes);
                for r in 0..num_rows {
                    let v0 = k0_col.get_i64(r);
                    let fk = FixedKey::from_i64(v0);
                    let hash = combine_hashes(hash_opt_i64(v0), sh);
                    l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
                    if l2_table.entries.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                        flush_l2_str_to_parts(l2_table, parts, agg_mode);
                    }
                }
            }
            _ => {
                for r in 0..num_rows {
                    let v0 = k0_col.get_i64(r);
                    let fk = FixedKey::from_i64(v0);
                    let bytes = str_col.get_bytes(r);
                    let hash = combine_hashes(hash_opt_i64(v0), hash_opt_bytes(bytes));
                    l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
                    if l2_table.entries.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                        flush_l2_str_to_parts(l2_table, parts, agg_mode);
                    }
                }
            }
        }
    }

    /// Ingests a decoded `Int64Int32Utf8View` batch into the L2-resident table,
    /// pre-hashing `DictArray` values once per chunk.
    fn ingest_i64_i32_str(
        &mut self,
        num_rows: usize,
        int_cols: (&DecodedIntCol, &DecodedIntCol, Int32KeySource),
        str_col: &DecodedStrCol<'_>,
        agg_mode: &AggMode,
        agg_cols: &[Option<DecodedIntCol>],
    ) {
        let (k0_col, k1_col, i32_src) = int_cols;
        let Self::Str {
            l2_table, parts, ..
        } = self
        else {
            return;
        };
        match str_col {
            DecodedStrCol::Dict {
                values,
                values_validity,
                codes,
            } => {
                let dict_len = values.len();
                let mut val_hashes = Vec::with_capacity(dict_len);
                for idx in 0..dict_len {
                    let h = if values_validity.value(idx) {
                        hash_bytes(varbinview_bytes_at(values, idx))
                    } else {
                        hash_opt_bytes(None)
                    };
                    val_hashes.push(h);
                }
                let null_hash = hash_opt_bytes(None);
                for (r, code_opt) in codes.iter().enumerate() {
                    let fk =
                        FixedKey::from_i64_i32(k0_col.get_i64(r), k1_col.get_i32_key(r, i32_src));
                    let (sh, bytes) = match code_opt {
                        Some(c) if values_validity.value(*c as usize) => {
                            let idx = *c as usize;
                            (val_hashes[idx], Some(varbinview_bytes_at(values, idx)))
                        }
                        _ => (null_hash, None),
                    };
                    let hash = combine_hashes(hash_i64_i32(fk.k0, fk.k1, fk.null_bits), sh);
                    l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
                    if l2_table.entries.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                        flush_l2_str_to_parts(l2_table, parts, agg_mode);
                    }
                }
            }
            DecodedStrCol::Constant(opt) => {
                let bytes = opt.as_deref();
                let sh = hash_opt_bytes(bytes);
                for r in 0..num_rows {
                    let fk =
                        FixedKey::from_i64_i32(k0_col.get_i64(r), k1_col.get_i32_key(r, i32_src));
                    let hash = combine_hashes(hash_i64_i32(fk.k0, fk.k1, fk.null_bits), sh);
                    l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
                    if l2_table.entries.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                        flush_l2_str_to_parts(l2_table, parts, agg_mode);
                    }
                }
            }
            _ => {
                for r in 0..num_rows {
                    let fk =
                        FixedKey::from_i64_i32(k0_col.get_i64(r), k1_col.get_i32_key(r, i32_src));
                    let bytes = str_col.get_bytes(r);
                    let hash = combine_hashes(
                        hash_i64_i32(fk.k0, fk.k1, fk.null_bits),
                        hash_opt_bytes(bytes),
                    );
                    l2_table.add_row(hash, fk, bytes, agg_mode, agg_cols, r);
                    if l2_table.entries.len() >= PHASE1_STR_L2_FLUSH_ENTRIES {
                        flush_l2_str_to_parts(l2_table, parts, agg_mode);
                    }
                }
            }
        }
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
                            for r in rows {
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
                            for r in rows {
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
                                for r in rows {
                                    table.insert_empty(r.hash, r.fixed_key());
                                    processed += 1;
                                    if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                        tokio::task::consume_budget().await;
                                    }
                                }
                            }
                            AggMode::CountOnly => {
                                for r in rows {
                                    table.insert_count(r.hash, r.fixed_key(), 1);
                                    processed += 1;
                                    if processed.is_multiple_of(PHASE2_YIELD_STRIDE) {
                                        tokio::task::consume_budget().await;
                                    }
                                }
                            }
                            AggMode::General(ops) => match sub_vals {
                                ScatterVals::None => {
                                    for r in rows {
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
                let worker_idx = u32::try_from(worker_idx).expect("worker count fits in u32");
                for entry in shard.entries {
                    merged.merge_entry(worker_idx, entry, &agg_mode, &shard.acc_slots);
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
            for &(w_idx, e_idx) in refs {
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
    if !allow_single_and_global
        && matches!(
            key_shape,
            KeyShape::Empty | KeyShape::SingleInt64 { .. } | KeyShape::SingleUtf8View { .. }
        )
    {
        return None;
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

            // Verify production fusion policy: composite shapes (Q16, Q17, Q18, Q32)
            // fuse to `VortexAggregateExec`, while single-key/global shapes defer to DataFusion.
            let prod_plan = fuse_vortex_aggregates(Arc::clone(&baseline_plan));
            let prod_explain = displayable(prod_plan.as_ref()).indent(true).to_string();
            let expect_prod_fused = matches!(
                label,
                "Q16_i64_str_topk"
                    | "Q17_i64_str_filter"
                    | "Q18_i64_minute_str_topk"
                    | "Q32_i64_i32_multi_agg"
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
}
