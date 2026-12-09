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

use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryBuilder, BinaryViewArray, BinaryViewBuilder, Date32Array,
    Date64Array, DictionaryArray, Float32Array, Float64Array, Int8Array, Int16Array, Int32Array,
    Int64Array, LargeBinaryArray, LargeBinaryBuilder, LargeStringArray, LargeStringBuilder,
    ListBuilder, PrimitiveArray, RecordBatch, StringArray, StringBuilder, StringViewArray,
    StringViewBuilder, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array,
    UInt64Array,
};
use arrow::datatypes::{
    ArrowDictionaryKeyType, DataType, Date32Type, Date64Type, Field, Int8Type, Int16Type,
    Int32Type, Int64Type, Schema, SchemaRef, TimeUnit, TimestampMicrosecondType,
    TimestampMillisecondType, TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type,
    UInt32Type, UInt64Type,
};
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::physical_expr_common::binary_view_map::{FlatTagTable, prefetch_slice_element};
use datafusion::physical_plan::metrics::Count;
use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
use vortex::mask::Mask;

use crate::storage::file_cache::FlatDict;

use super::merge::{
    ArenaStr, BYTE_HASHER_SEED, ByteArena, FusedGroupKey, IngestReservationPool, MergeGroupKey,
    MergedGroup, NUM_PARTITIONS, PartitionMergeContext, RadixSplitSpec, RiderChunk, RiderKind,
    RiderState, ScatterAccounting, TrackedReservation, merge_partition, merged_groups_bytes,
    mix_u64, table_hash,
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

/// Compact native distinct value trait eliminating enum tag padding in ingest
/// and merge buffers.
pub(crate) trait DistinctValue: Copy + Send + Sync + 'static {
    /// Whether deduplication tables should store a side `u64` hash for `Self`.
    const STORES_HASH: bool = false;

    /// Zero/placeholder value used to initialize stack SWWC staging slots
    /// without `unsafe`.
    const ZERO: Self;

    /// Computes the 64-bit hash of `self` consistently with `hasher`.
    fn hash_val(self, arena: &ByteArena, hasher: &LocalByteHasher) -> u64;

    /// Returns `true` when `self` and `other` represent the same distinct value.
    fn eq_val(self, other: Self, arena: &ByteArena) -> bool;

    /// Materializes `self` into an owned [`DistinctScalar`] for `Partial`
    /// state emission and cross-partition handoff.
    fn to_scalar(self, arena: &ByteArena) -> DistinctScalar;
}

impl DistinctValue for i32 {
    const ZERO: Self = 0;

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

    #[inline]
    fn hash_val(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        self.hash
    }

    #[inline]
    fn eq_val(self, other: Self, arena: &ByteArena) -> bool {
        arena.eq_str(self, other)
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

/// Stack-resident 32-way software write-combining (SWWC) staging buffer for
/// [`DistinctWorkerStream`], flushing [`DISTINCT_SWWC_BURST`]-entry bursts per
/// radix partition.
pub(crate) struct DistinctSwwcStage<K: MergeGroupKey, V: DistinctValue> {
    /// Per-partition staged `(K, V)` pairs (`32 × 4`).
    buf: [[(K, V); DISTINCT_SWWC_BURST]; DISTINCT_PARTITIONS],
    /// Number of staged entries in each partition (`0..DISTINCT_SWWC_BURST`).
    lens: [u8; DISTINCT_PARTITIONS],
}

impl<K: MergeGroupKey, V: DistinctValue> DistinctSwwcStage<K, V> {
    /// Creates an empty stack-resident [`DistinctSwwcStage`].
    #[inline]
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            buf: [[(K::ZERO, V::ZERO); DISTINCT_SWWC_BURST]; DISTINCT_PARTITIONS],
            lens: [0; DISTINCT_PARTITIONS],
        }
    }

    /// Deduplicates `(group_key, val)` against `stream`'s 1-register
    /// consecutive-run cache, staging surviving pairs into the partition's SWWC
    /// slot and flushing full bursts into `stream`.
    ///
    /// This consecutive-run filter runs exclusively on the isolated distinct
    /// stream and never affects co-occurring rider accumulators.
    ///
    /// # Panics
    ///
    /// Never panics because `DISTINCT_PARTITIONS` and `DISTINCT_SWWC_BURST`
    /// are compile-time constants fitting in `usize` and `u8`.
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
        let part_idx = usize::try_from(part_hash & ((DISTINCT_PARTITIONS - 1) as u64))
            .expect("partition index fits in usize");
        let cur = usize::from(self.lens[part_idx]);
        self.buf[part_idx][cur] = (group_key, val);
        if cur + 1 == DISTINCT_SWWC_BURST {
            stream.push_burst(part_idx, &self.buf[part_idx]);
            self.lens[part_idx] = 0;
        } else {
            self.lens[part_idx] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }

    /// Flushes all partial-burst remainders into `stream`.
    #[inline]
    pub(crate) fn flush(self, stream: &mut DistinctWorkerStream<K, V>) {
        for (p, &cnt) in self.lens.iter().enumerate() {
            let n = usize::from(cnt);
            if n > 0 {
                stream.push_burst(p, &self.buf[p][..n]);
            }
        }
    }
}

/// One worker's isolated `COUNT(DISTINCT)` stream for a single distinct
/// aggregate and concrete value type `V`, using fixed-capacity 8,192-entry
/// blocks per radix partition.
pub(crate) struct DistinctWorkerStream<K: MergeGroupKey, V: DistinctValue> {
    /// Whether this stream is for a global (`Empty` key) `COUNT(DISTINCT)`.
    is_global: bool,
    /// 1-register consecutive-run deduplication register.
    last: Option<(K, V)>,
    /// Completed fixed-capacity blocks per distinct partition.
    completed_parts: [Vec<Vec<(K, V)>>; DISTINCT_PARTITIONS],
    /// Active fixed-capacity block per distinct partition.
    active_parts: [Vec<(K, V)>; DISTINCT_PARTITIONS],
}

impl<K: MergeGroupKey, V: DistinctValue> DistinctWorkerStream<K, V> {
    /// Creates an empty isolated distinct stream.
    #[must_use]
    pub(crate) fn new(is_global: bool) -> Self {
        Self {
            is_global,
            last: None,
            completed_parts: std::array::from_fn(|_| Vec::new()),
            active_parts: std::array::from_fn(|_| Vec::new()),
        }
    }

    /// Appends a burst of `(K, V)` pairs to partition `part_idx`, rolling a new
    /// fixed-capacity block when the active block would overflow.
    #[inline]
    fn push_burst(&mut self, part_idx: usize, pairs: &[(K, V)]) {
        let active = &mut self.active_parts[part_idx];
        if active.len().saturating_add(pairs.len()) > active.capacity() {
            let fresh = Vec::with_capacity(DISTINCT_BLOCK_CAP.max(pairs.len()));
            let prev = std::mem::replace(active, fresh);
            if !prev.is_empty() {
                self.completed_parts[part_idx].push(prev);
            }
        }
        active.extend_from_slice(pairs);
    }

    /// Returns total heap bytes reserved across all `DISTINCT_PARTITIONS`
    /// partition block lists.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let completed: usize = self
            .completed_parts
            .iter()
            .flat_map(|blocks| blocks.iter())
            .map(|b| b.capacity().saturating_mul(size_of::<(K, V)>()))
            .sum();
        let active: usize = self
            .active_parts
            .iter()
            .map(|b| b.capacity().saturating_mul(size_of::<(K, V)>()))
            .sum();
        completed.saturating_add(active)
    }

    /// Finalizes all partitions and returns their block lists for merge handoff.
    pub(crate) fn finish(mut self) -> [Vec<Vec<(K, V)>>; DISTINCT_PARTITIONS] {
        for (p, active) in self.active_parts.into_iter().enumerate() {
            if !active.is_empty() {
                self.completed_parts[p].push(active);
            }
        }
        self.completed_parts
    }
}

/// Partition-scoped chunks of `(group_key, distinct_val)` pairs handed from
/// ingest to radix merge and deduplication.
pub(crate) enum DistinctPartitionChunks<K: MergeGroupKey> {
    /// 32-bit signed integer distinct pairs.
    I32(Vec<Vec<(K, i32)>>),
    /// 64-bit signed integer distinct pairs.
    I64(Vec<Vec<(K, i64)>>),
    /// 64-bit unsigned integer distinct pairs.
    U64(Vec<Vec<(K, u64)>>),
    /// Arena-backed byte-slice distinct pairs.
    Bytes(Vec<Vec<(K, ArenaStr)>>),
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
                .map(|c| c.capacity().saturating_mul(size_of::<(K, i32)>()))
                .sum(),
            Self::I64(chunks) => chunks
                .iter()
                .map(|c| c.capacity().saturating_mul(size_of::<(K, i64)>()))
                .sum(),
            Self::U64(chunks) => chunks
                .iter()
                .map(|c| c.capacity().saturating_mul(size_of::<(K, u64)>()))
                .sum(),
            Self::Bytes(chunks) => chunks
                .iter()
                .map(|c| c.capacity().saturating_mul(size_of::<(K, ArenaStr)>()))
                .sum(),
        }
    }

    /// Scatters all pairs in `self` into `spec.num_buckets` power-of-two radix
    /// sub-buckets by `(group_hash >> spec.shift) & (num_buckets - 1)`,
    /// releasing drained ingest chunks through `accounting`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if sub-bucket allocation
    /// exceeds `accounting.tracked`.
    pub(crate) fn scatter_by_group_bits(
        self,
        spec: RadixSplitSpec,
        arena: &ByteArena,
        hasher: &LocalByteHasher,
        accounting: &mut ScatterAccounting<'_>,
    ) -> DataFusionResult<(Vec<Self>, usize)> {
        match self {
            Self::I32(chunks) => {
                let (buckets, bytes) =
                    scatter_typed_distinct_by_bits(chunks, spec, arena, hasher, accounting)?;
                Ok((
                    buckets
                        .into_iter()
                        .map(|b| Self::I32(if b.is_empty() { Vec::new() } else { vec![b] }))
                        .collect(),
                    bytes,
                ))
            }
            Self::I64(chunks) => {
                let (buckets, bytes) =
                    scatter_typed_distinct_by_bits(chunks, spec, arena, hasher, accounting)?;
                Ok((
                    buckets
                        .into_iter()
                        .map(|b| Self::I64(if b.is_empty() { Vec::new() } else { vec![b] }))
                        .collect(),
                    bytes,
                ))
            }
            Self::U64(chunks) => {
                let (buckets, bytes) =
                    scatter_typed_distinct_by_bits(chunks, spec, arena, hasher, accounting)?;
                Ok((
                    buckets
                        .into_iter()
                        .map(|b| Self::U64(if b.is_empty() { Vec::new() } else { vec![b] }))
                        .collect(),
                    bytes,
                ))
            }
            Self::Bytes(chunks) => {
                let (buckets, bytes) =
                    scatter_typed_distinct_by_bits(chunks, spec, arena, hasher, accounting)?;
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

    /// Deduplicates all `(group_key, val)` pairs in `self` and invokes
    /// `on_unique_count(group_key, delta)` with batched unique counts per group
    /// for `Single`/`Final` execution.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds `memory_pool`.
    pub(crate) fn dedup_counts(
        self,
        arena: &ByteArena,
        hasher: &LocalByteHasher,
        memory_pool: &Arc<dyn MemoryPool>,
        ingest_res: Option<&IngestReservationPool>,
        on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        match self {
            Self::I32(chunks) => dedup_partition_counts(
                chunks,
                arena,
                hasher,
                memory_pool,
                ingest_res,
                on_unique_count,
            ),
            Self::I64(chunks) => dedup_partition_counts(
                chunks,
                arena,
                hasher,
                memory_pool,
                ingest_res,
                on_unique_count,
            ),
            Self::U64(chunks) => dedup_partition_counts(
                chunks,
                arena,
                hasher,
                memory_pool,
                ingest_res,
                on_unique_count,
            ),
            Self::Bytes(chunks) => dedup_partition_counts(
                chunks,
                arena,
                hasher,
                memory_pool,
                ingest_res,
                on_unique_count,
            ),
        }
    }

    /// Deduplicates all `(group_key, val)` pairs in `self` and invokes
    /// `on_unique_value(group_key, scalar)` for each unique pair for `Partial`
    /// state emission.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds `memory_pool`.
    pub(crate) fn dedup_values(
        self,
        arena: &ByteArena,
        hasher: &LocalByteHasher,
        memory_pool: &Arc<dyn MemoryPool>,
        ingest_res: Option<&IngestReservationPool>,
        on_unique_value: impl FnMut(K, DistinctScalar) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        match self {
            Self::I32(chunks) => dedup_partition_values(
                chunks,
                arena,
                hasher,
                memory_pool,
                ingest_res,
                on_unique_value,
            ),
            Self::I64(chunks) => dedup_partition_values(
                chunks,
                arena,
                hasher,
                memory_pool,
                ingest_res,
                on_unique_value,
            ),
            Self::U64(chunks) => dedup_partition_values(
                chunks,
                arena,
                hasher,
                memory_pool,
                ingest_res,
                on_unique_value,
            ),
            Self::Bytes(chunks) => dedup_partition_values(
                chunks,
                arena,
                hasher,
                memory_pool,
                ingest_res,
                on_unique_value,
            ),
        }
    }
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
        }
    }

    /// Increments the unique count for `key` by `1`.
    #[inline]
    fn add_one(&mut self, key: K, arena: &ByteArena, hasher: &LocalByteHasher) {
        if let Some((last_k, last_slot)) = self.last
            && last_k.eq_key(key, arena)
        {
            self.counts[last_slot] += 1;
            return;
        }
        let h = key.hash_key(arena, hasher);
        let th = table_hash(h);
        let next_idx = u32::try_from(self.keys.len()).expect("local group count fits in u32");
        let keys_ref: &[K] = &self.keys;
        let hashes_ref: &[u64] = &self.hashes;
        let (&mut idx, inserted) = self.table.get_or_insert_with(
            th,
            |&slot| {
                let s = slot as usize;
                hashes_ref[s] == h && keys_ref[s].eq_key(key, arena)
            },
            |&slot| table_hash(hashes_ref[slot as usize]),
            || next_idx,
        );
        let slot = idx as usize;
        if inserted {
            self.keys.push(key);
            self.hashes.push(h);
            self.counts.push(1);
        } else {
            self.counts[slot] += 1;
        }
        self.last = Some((key, slot));
    }

    /// Estimates heap bytes retained by this accumulator.
    fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(self.keys.capacity().saturating_mul(size_of::<K>()))
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.counts.capacity().saturating_mul(size_of::<u64>()))
    }

    /// Emits all accumulated `(key, count)` pairs into `on_unique_count`.
    fn emit_into(
        self,
        mut on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        for (k, c) in self.keys.into_iter().zip(self.counts) {
            on_unique_count(k, c)?;
        }
        Ok(())
    }
}

/// Reusable deduplication scratch owning the open-addressed pair table,
/// distinct-pair vectors, and per-bucket hash buffer.
struct DistinctDedupScratch<K: MergeGroupKey, V: DistinctValue> {
    /// Open-addressed hash table mapping `table_hash(pair_hash)` to index in `seen`.
    table: FlatTagTable<u32>,
    /// Distinct `(group_key, distinct_val)` pairs observed in the active bucket.
    seen: Vec<(K, V)>,
    /// Optional 64-bit pair hashes parallel to `seen`.
    seen_hashes: Vec<u64>,
    /// Reusable precomputed hashes for 8-ahead prefetching.
    hashes: Vec<u64>,
}

impl<K: MergeGroupKey, V: DistinctValue> DistinctDedupScratch<K, V> {
    /// Creates an empty [`DistinctDedupScratch`].
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            seen: Vec::new(),
            seen_hashes: Vec::new(),
            hashes: Vec::new(),
        }
    }

    /// Estimates heap bytes required by [`Self::with_capacity`] so callers can
    /// reserve memory against the query pool before allocating.
    fn estimate_capacity_bytes(init_cap: usize) -> usize {
        let pair_stores_hash = K::STORES_HASH || V::STORES_HASH;
        let table_est = init_cap.saturating_mul(8);
        let seen_bytes = init_cap.saturating_mul(size_of::<(K, V)>());
        let hash_bytes = if pair_stores_hash {
            init_cap.saturating_mul(size_of::<u64>())
        } else {
            0
        };
        table_est
            .saturating_add(seen_bytes)
            .saturating_add(hash_bytes)
    }

    /// Creates a [`DistinctDedupScratch`] pre-sized for `init_cap` distinct pairs.
    fn with_capacity(init_cap: usize) -> Self {
        let pair_stores_hash = K::STORES_HASH || V::STORES_HASH;
        Self {
            table: FlatTagTable::with_capacity(init_cap),
            seen: Vec::with_capacity(init_cap),
            seen_hashes: if pair_stores_hash {
                Vec::with_capacity(init_cap)
            } else {
                Vec::new()
            },
            hashes: Vec::new(),
        }
    }

    /// Clears all buffered entries while retaining capacities.
    fn reset(&mut self) {
        self.table.clear();
        self.seen.clear();
        self.seen_hashes.clear();
        self.hashes.clear();
    }

    /// Estimates heap bytes currently retained by this scratch owner.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(self.seen.capacity().saturating_mul(size_of::<(K, V)>()))
            .saturating_add(self.seen_hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
    }

    /// Inserts `(k, v)` with precomputed 64-bit hash `h` into the pair table,
    /// returning `true` when the pair was newly inserted.
    #[inline]
    fn insert_pair(
        &mut self,
        k: K,
        v: V,
        h: u64,
        arena: &ByteArena,
        hasher: &LocalByteHasher,
    ) -> bool {
        let pair_stores_hash = K::STORES_HASH || V::STORES_HASH;
        let th = table_hash(h);
        let next_idx = u32::try_from(self.seen.len()).expect("distinct count fits in u32");
        let seen_ref: &[(K, V)] = &self.seen;
        let seen_hashes_ref: &[u64] = &self.seen_hashes;
        let (_, inserted) = self.table.get_or_insert_with(
            th,
            |&idx| {
                let s = idx as usize;
                let (ek, ev) = seen_ref[s];
                if pair_stores_hash {
                    seen_hashes_ref[s] == h && ek.eq_key(k, arena) && ev.eq_val(v, arena)
                } else {
                    ek.eq_key(k, arena) && ev.eq_val(v, arena)
                }
            },
            |&idx| {
                let s = idx as usize;
                if pair_stores_hash {
                    table_hash(seen_hashes_ref[s])
                } else {
                    let (ek, ev) = seen_ref[s];
                    table_hash(pair_hash(ek, ev, arena, hasher))
                }
            },
            || next_idx,
        );
        if inserted {
            self.seen.push((k, v));
            if pair_stores_hash {
                self.seen_hashes.push(h);
            }
        }
        inserted
    }

    /// Deduplicates one sub-bucket slice `bucket` into `on_new_pair`, syncing
    /// `tracked` whenever heap capacity grows.
    fn dedup_bucket_with(
        &mut self,
        bucket: &[(K, V)],
        arena: &ByteArena,
        hasher: &LocalByteHasher,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        mut on_new_pair: impl FnMut(K, V) -> DataFusionResult<usize>,
    ) -> DataFusionResult<()> {
        self.reset();
        self.hashes.reserve(bucket.len());
        for &(k, v) in bucket {
            self.hashes.push(pair_hash(k, v, arena, hasher));
        }

        let mut prev_alloc = base_bytes.saturating_add(self.allocated_bytes());
        tracked.sync(prev_alloc)?;

        for (i, &(k, v)) in bucket.iter().enumerate() {
            if i + 8 < self.hashes.len() {
                self.table.prefetch(table_hash(self.hashes[i + 8]));
                prefetch_slice_element(bucket, i + 8);
            }
            let h = self.hashes[i];
            if self.insert_pair(k, v, h, arena, hasher) {
                let extra = on_new_pair(k, v)?;
                let cur_alloc = base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(extra);
                if cur_alloc > prev_alloc {
                    prev_alloc = cur_alloc;
                    tracked.sync(cur_alloc)?;
                }
            }
        }
        Ok(())
    }
}

/// Deduplicates partition chunks and emits batched per-group unique counts.
fn dedup_partition_counts<K: MergeGroupKey, V: DistinctValue>(
    mut chunks: Vec<Vec<(K, V)>>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    memory_pool: &Arc<dyn MemoryPool>,
    ingest_res: Option<&IngestReservationPool>,
    on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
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
        let mut prev_alloc = dedup.allocated_bytes();
        tracked.sync(prev_alloc)?;

        for chunk in chunks.drain(..) {
            let freed = chunk.capacity().saturating_mul(size_of::<(K, V)>());
            for (k, v) in chunk {
                let h = pair_hash(k, v, arena, hasher);
                if dedup.insert_pair(k, v, h, arena, hasher) {
                    local_counts.add_one(k, arena, hasher);
                    let cur_alloc = dedup
                        .allocated_bytes()
                        .saturating_add(local_counts.allocated_bytes());
                    if cur_alloc > prev_alloc {
                        prev_alloc = cur_alloc;
                        tracked.sync(cur_alloc)?;
                    }
                }
            }
            if let Some(p1) = ingest_res {
                p1.release(freed);
            }
        }
        local_counts.emit_into(on_unique_count)?;
        tracked.sync_exact(0)?;
        return Ok(());
    }

    let (mut sub_buckets, sb_bytes) = scatter_into_dedup_sub_buckets(
        chunks,
        total_pairs,
        arena,
        hasher,
        &mut tracked,
        ingest_res,
    )?;
    let mut remaining_sb_bytes = sb_bytes;
    let mut dedup = DistinctDedupScratch::new();
    let mut local_counts = LocalGroupCounts::new();
    for bucket in sub_buckets.drain(..) {
        let bucket_cap_bytes = bucket.capacity().saturating_mul(size_of::<(K, V)>());
        if bucket.is_empty() {
            remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
            continue;
        }
        dedup.dedup_bucket_with(
            &bucket,
            arena,
            hasher,
            &mut tracked,
            remaining_sb_bytes,
            |k, _v| {
                local_counts.add_one(k, arena, hasher);
                Ok(local_counts.allocated_bytes())
            },
        )?;
        remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
    }
    local_counts.emit_into(on_unique_count)?;
    tracked.sync_exact(0)?;
    Ok(())
}

/// Deduplicates partition chunks and emits each unique `(group_key, scalar)`
/// pair for `Partial` state construction.
fn dedup_partition_values<K: MergeGroupKey, V: DistinctValue>(
    mut chunks: Vec<Vec<(K, V)>>,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    memory_pool: &Arc<dyn MemoryPool>,
    ingest_res: Option<&IngestReservationPool>,
    mut on_unique_value: impl FnMut(K, DistinctScalar) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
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
        let mut prev_alloc = dedup.allocated_bytes();
        tracked.sync(prev_alloc)?;

        for chunk in chunks.drain(..) {
            let freed = chunk.capacity().saturating_mul(size_of::<(K, V)>());
            for (k, v) in chunk {
                let h = pair_hash(k, v, arena, hasher);
                if dedup.insert_pair(k, v, h, arena, hasher) {
                    on_unique_value(k, v.to_scalar(arena))?;
                    let cur_alloc = dedup.allocated_bytes();
                    if cur_alloc > prev_alloc {
                        prev_alloc = cur_alloc;
                        tracked.sync(cur_alloc)?;
                    }
                }
            }
            if let Some(p1) = ingest_res {
                p1.release(freed);
            }
        }
        tracked.sync_exact(0)?;
        return Ok(());
    }

    let (mut sub_buckets, sb_bytes) = scatter_into_dedup_sub_buckets(
        chunks,
        total_pairs,
        arena,
        hasher,
        &mut tracked,
        ingest_res,
    )?;
    let mut remaining_sb_bytes = sb_bytes;
    let mut dedup = DistinctDedupScratch::new();
    for bucket in sub_buckets.drain(..) {
        let bucket_cap_bytes = bucket.capacity().saturating_mul(size_of::<(K, V)>());
        if bucket.is_empty() {
            remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
            continue;
        }
        dedup.dedup_bucket_with(
            &bucket,
            arena,
            hasher,
            &mut tracked,
            remaining_sb_bytes,
            |k, v| {
                on_unique_value(k, v.to_scalar(arena))?;
                Ok(0)
            },
        )?;
        remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
    }
    tracked.sync_exact(0)?;
    Ok(())
}

/// Scatters high-cardinality distinct chunks into 64 L2-resident sub-buckets
/// while stream-freeing drained ingest chunks.
fn scatter_into_dedup_sub_buckets<K: MergeGroupKey, V: DistinctValue>(
    mut chunks: DistinctPairBuckets<K, V>,
    total_pairs: usize,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    tracked: &mut TrackedReservation,
    ingest_res: Option<&IngestReservationPool>,
) -> DataFusionResult<(DistinctPairBuckets<K, V>, usize)> {
    let sb_init_cap = total_pairs.div_ceil(DISTINCT_SUB_BUCKETS);
    let est_sb_bytes = DISTINCT_SUB_BUCKETS
        .saturating_mul(sb_init_cap)
        .saturating_mul(size_of::<(K, V)>());
    tracked.sync_exact(est_sb_bytes)?;
    let mut sub_buckets: Vec<Vec<(K, V)>> = (0..DISTINCT_SUB_BUCKETS)
        .map(|_| Vec::with_capacity(sb_init_cap))
        .collect();
    let mut sb_bytes: usize = sub_buckets
        .iter()
        .map(|b| b.capacity().saturating_mul(size_of::<(K, V)>()))
        .sum();
    tracked.sync(sb_bytes)?;

    for chunk in chunks.drain(..) {
        let freed = chunk.capacity().saturating_mul(size_of::<(K, V)>());
        for (k, v) in chunk {
            let h = pair_hash(k, v, arena, hasher);
            let sb = usize::try_from(
                (h >> DISTINCT_PARTITIONS.trailing_zeros()) & ((DISTINCT_SUB_BUCKETS - 1) as u64),
            )
            .expect("sub-bucket index fits in usize");
            sub_buckets[sb].push((k, v));
        }
        if let Some(p1) = ingest_res {
            p1.release(freed);
        }
        sb_bytes = sub_buckets
            .iter()
            .map(|b| b.capacity().saturating_mul(size_of::<(K, V)>()))
            .sum();
        tracked.sync(sb_bytes)?;
    }
    tracked.sync_exact(sb_bytes)?;
    Ok((sub_buckets, sb_bytes))
}

/// Computes the combined 64-bit hash of `(group_key, distinct_val)`.
#[inline]
fn pair_hash<K: MergeGroupKey, V: DistinctValue>(
    k: K,
    v: V,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
) -> u64 {
    let kh = k.hash_key(arena, hasher);
    let vh = v.hash_val(arena, hasher);
    mix_u64(kh ^ vh.rotate_left(23).wrapping_add(0x9e37_79b9_7f4a_7c15))
}

/// Radix-scattered distinct `(group_key, val)` buckets.
type DistinctPairBuckets<K, V> = Vec<Vec<(K, V)>>;

/// Scatters typed `(group_key, val)` chunks into `spec.num_buckets` power-of-two
/// radix buckets by `(group_hash >> spec.shift) & (num_buckets - 1)`, charging
/// bucket allocations against `accounting.tracked`.
fn scatter_typed_distinct_by_bits<K: MergeGroupKey, V: DistinctValue>(
    mut chunks: DistinctPairBuckets<K, V>,
    spec: RadixSplitSpec,
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    accounting: &mut ScatterAccounting<'_>,
) -> DataFusionResult<(DistinctPairBuckets<K, V>, usize)> {
    debug_assert!(spec.num_buckets.is_power_of_two());
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    let init_cap = if total_pairs > 0 {
        let base = total_pairs.div_ceil(spec.num_buckets);
        base + base / 16 + 32
    } else {
        0
    };
    let est_bucket_bytes = spec
        .num_buckets
        .saturating_mul(init_cap)
        .saturating_mul(size_of::<(K, V)>());
    accounting.sync_with(est_bucket_bytes)?;
    let mut buckets: Vec<Vec<(K, V)>> = (0..spec.num_buckets)
        .map(|_| Vec::with_capacity(init_cap))
        .collect();
    let mut bucket_bytes: usize = buckets
        .iter()
        .map(|b| b.capacity().saturating_mul(size_of::<(K, V)>()))
        .sum();
    accounting.sync_with(bucket_bytes)?;
    for chunk in chunks.drain(..) {
        let freed = chunk.capacity().saturating_mul(size_of::<(K, V)>());
        for (k, v) in chunk {
            let h = k.hash_key(arena, hasher);
            let b = spec.bucket_for_hash(h);
            buckets[b].push((k, v));
        }
        accounting.release_drained(freed);
        bucket_bytes = buckets
            .iter()
            .map(|b| b.capacity().saturating_mul(size_of::<(K, V)>()))
            .sum();
        accounting.sync_with(bucket_bytes)?;
    }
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

/// Typed per-distinct-aggregate stream wrapper owned by [`FusedDistinctAggregator`].
enum TypedDistinctStream {
    /// 32-bit signed integer distinct stream.
    I32(DistinctWorkerStream<FusedGroupKey, i32>),
    /// 64-bit signed integer distinct stream.
    I64(DistinctWorkerStream<FusedGroupKey, i64>),
    /// 64-bit unsigned integer distinct stream.
    U64(DistinctWorkerStream<FusedGroupKey, u64>),
    /// Arena-backed byte-slice distinct stream.
    Bytes(DistinctWorkerStream<FusedGroupKey, ArenaStr>),
}

impl TypedDistinctStream {
    /// Creates an empty typed distinct stream for `val_kind`.
    fn new(val_kind: DistinctValKind, is_global: bool) -> Self {
        match val_kind {
            DistinctValKind::I32 => Self::I32(DistinctWorkerStream::new(is_global)),
            DistinctValKind::I64 => Self::I64(DistinctWorkerStream::new(is_global)),
            DistinctValKind::U64 => Self::U64(DistinctWorkerStream::new(is_global)),
            DistinctValKind::Bytes => Self::Bytes(DistinctWorkerStream::new(is_global)),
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

    /// Finalizes this stream into per-partition [`DistinctPartitionChunks`].
    fn finish(self) -> [DistinctPartitionChunks<FusedGroupKey>; DISTINCT_PARTITIONS] {
        match self {
            Self::I32(s) => s.finish().map(DistinctPartitionChunks::I32),
            Self::I64(s) => s.finish().map(DistinctPartitionChunks::I64),
            Self::U64(s) => s.finish().map(DistinctPartitionChunks::U64),
            Self::Bytes(s) => s.finish().map(DistinctPartitionChunks::Bytes),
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
    /// Dictionary-encoded string/binary column backed by a retained [`FlatDict`]
    /// and prepared `u32` codes.
    DictFlatU32 {
        /// Contiguous flat dictionary values.
        flat: &'a FlatDict,
        /// Prepared `u32` code tile (validity already conjoined with ancestor struct).
        codes: PrimitiveTile<'a, u32>,
    },
    /// Dictionary-encoded string/binary column backed by a retained [`FlatDict`]
    /// and prepared `u16` codes.
    DictFlatU16 {
        /// Contiguous flat dictionary values.
        flat: &'a FlatDict,
        /// Prepared `u16` code tile (validity already conjoined with ancestor struct).
        codes: PrimitiveTile<'a, u16>,
    },
    /// Dictionary-encoded string/binary column backed by a retained [`FlatDict`]
    /// and prepared `u8` codes.
    DictFlatU8 {
        /// Contiguous flat dictionary values.
        flat: &'a FlatDict,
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
        /// Optional ancestor `StructArray` validity mask aligned to `array`.
        ancestor_mask: Option<&'a Mask>,
    },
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
            Self::Arrow {
                array,
                offset,
                ancestor_mask,
            } => {
                let idx = offset + row;
                ancestor_mask.is_some_and(|m| !m.value(idx)) || array.is_null(idx)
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
                ancestor_mask,
            } => {
                let idx = offset + row;
                if ancestor_mask.is_some_and(|m| !m.value(idx)) {
                    return Ok(None);
                }
                extract_i32_value(*array, idx)
            }
            _ => Err(DataFusionError::Execution(
                "unsupported tile column representation for i32 distinct value".to_owned(),
            )),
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
                ancestor_mask,
            } => {
                let idx = offset + row;
                if ancestor_mask.is_some_and(|m| !m.value(idx)) {
                    return Ok(None);
                }
                extract_i64_value(*array, idx)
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
                ancestor_mask,
            } => {
                let idx = offset + row;
                if ancestor_mask.is_some_and(|m| !m.value(idx)) {
                    return Ok(None);
                }
                extract_u64_value(*array, idx)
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
                ancestor_mask,
            } => {
                let idx = offset + row;
                if ancestor_mask.is_some_and(|m| !m.value(idx)) {
                    return Ok(None);
                }
                extract_f64_value(*array, idx)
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
            Self::DictFlatU32 { flat, codes } => extract_flat_dict_bytes(
                flat,
                tile_validity_is_valid(codes.validity, row),
                codes.values[row],
            ),
            Self::DictFlatU16 { flat, codes } => extract_flat_dict_bytes(
                flat,
                tile_validity_is_valid(codes.validity, row),
                u32::from(codes.values[row]),
            ),
            Self::DictFlatU8 { flat, codes } => extract_flat_dict_bytes(
                flat,
                tile_validity_is_valid(codes.validity, row),
                u32::from(codes.values[row]),
            ),
            Self::Arrow {
                array,
                offset,
                ancestor_mask,
            } => {
                let idx = offset + row;
                if ancestor_mask.is_some_and(|m| !m.value(idx)) {
                    return Ok(None);
                }
                extract_bytes_value(*array, idx)
            }
            _ => Err(DataFusionError::Execution(
                "unsupported tile column representation for bytes value".to_owned(),
            )),
        }
    }

    /// Extracts row `row` into a [`FusedGroupKey`], interning byte keys into `arena`.
    #[inline]
    fn extract_group_key(
        &self,
        row: usize,
        arena: &mut ByteArena,
        hasher: &LocalByteHasher,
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
            Self::DictFlatU32 { .. } | Self::DictFlatU16 { .. } | Self::DictFlatU8 { .. } => {
                match self.extract_bytes(row)? {
                    Some(bytes) => Ok(FusedGroupKey::Str(Some(arena.push_bytes(bytes, hasher)?))),
                    None => Ok(FusedGroupKey::Str(None)),
                }
            }
            Self::Arrow {
                array,
                offset,
                ancestor_mask,
            } => {
                let idx = offset + row;
                if ancestor_mask.is_some_and(|m| !m.value(idx)) {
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
                extract_group_key(*array, idx, arena, hasher)
            }
        }
    }
}

/// Merged output paired with its live [`TrackedReservation`]s so returned
/// groups and the backing [`ByteArena`] remain governed by the query memory
/// pool through final output batch emission.
struct RetainedMergeOutput {
    /// Backing byte arena for string/binary group keys.
    arena: ByteArena,
    /// Merged groups (consolidated to at most 1 row for global aggregates).
    groups: Vec<MergedGroup<FusedGroupKey>>,
    /// Live reservation covering [`Self::arena`] until drop.
    _arena_reservation: Option<TrackedReservation>,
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
    /// Live ingest memory reservation released on drop or handoff.
    ingest_reservation: TrackedReservation,
    /// Shared byte arena backing string/binary group keys and distinct values.
    arena: ByteArena,
    /// Fixed-seed byte hasher shared across ingest and merge.
    hasher: LocalByteHasher,
    /// Per-partition rider chunks preserving every selected row.
    rider_parts: [RiderChunk<FusedGroupKey>; NUM_PARTITIONS],
    /// Isolated per-distinct-aggregate streams.
    distinct_streams: Vec<TypedDistinctStream>,
    /// Reusable per-batch/tile group-key scratch buffer.
    row_keys_scratch: Vec<FusedGroupKey>,
    /// Reusable per-batch/tile group-hash scratch buffer.
    row_hashes_scratch: Vec<u64>,
    /// Reusable per-row rider scratch buffer.
    row_rider_scratch: Vec<RiderState>,
    /// Optional work-diagnostic counter for [`FUSED_DISTINCT_RIDER_ROWS_METRIC`].
    diag_rider_rows: Option<Count>,
    /// Total selected rows consumed by this aggregator.
    consumed_rows: usize,
}

impl FusedDistinctAggregator {
    /// Creates a new [`FusedDistinctAggregator`] governed by `memory_pool`.
    #[must_use]
    pub(crate) fn new(
        spec: FusedDistinctSpec,
        memory_pool: Arc<dyn MemoryPool>,
        diag_rider_rows: Option<Count>,
    ) -> Self {
        let is_global = spec.group_col.is_none();
        let num_riders = spec.riders.len();
        let distinct_streams = spec
            .distincts
            .iter()
            .map(|d| TypedDistinctStream::new(d.val_kind, is_global))
            .collect();
        let ingest_reservation = TrackedReservation::new("FusedDistinct::ingest", &memory_pool);
        Self {
            spec,
            memory_pool,
            ingest_reservation,
            arena: ByteArena::new(),
            hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            rider_parts: std::array::from_fn(|_| RiderChunk::new(num_riders)),
            distinct_streams,
            row_keys_scratch: Vec::new(),
            row_hashes_scratch: Vec::new(),
            row_rider_scratch: Vec::new(),
            diag_rider_rows,
            consumed_rows: 0,
        }
    }

    /// Returns total selected rows consumed by this aggregator.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn consumed_rows(&self) -> usize {
        self.consumed_rows
    }

    /// Estimates heap bytes currently held by this aggregator's ingest state
    /// and reusable scratch buffers.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let rider_bytes: usize = self
            .rider_parts
            .iter()
            .map(RiderChunk::allocated_bytes)
            .sum();
        let distinct_bytes: usize = self
            .distinct_streams
            .iter()
            .map(TypedDistinctStream::allocated_bytes)
            .sum();
        let scratch_bytes = self
            .row_keys_scratch
            .capacity()
            .saturating_mul(size_of::<FusedGroupKey>())
            .saturating_add(
                self.row_hashes_scratch
                    .capacity()
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(
                self.row_rider_scratch
                    .capacity()
                    .saturating_mul(size_of::<RiderState>()),
            );
        self.arena
            .allocated_bytes()
            .saturating_add(rider_bytes)
            .saturating_add(distinct_bytes)
            .saturating_add(scratch_bytes)
    }

    /// Reserves estimated scratch and ingest state capacity against
    /// [`Self::ingest_reservation`] BEFORE allocating for `num_rows`.
    fn reserve_before_ingest(&mut self, num_rows: usize) -> DataFusionResult<()> {
        let num_riders = self.spec.riders.len();
        let extra_keys = num_rows
            .saturating_sub(self.row_keys_scratch.capacity())
            .saturating_mul(size_of::<FusedGroupKey>());
        let extra_hashes = num_rows
            .saturating_sub(self.row_hashes_scratch.capacity())
            .saturating_mul(size_of::<u64>());
        let extra_rider_buf = num_riders
            .saturating_sub(self.row_rider_scratch.capacity())
            .saturating_mul(size_of::<RiderState>());
        let per_row_rider_growth = size_of::<FusedGroupKey>()
            .saturating_add(num_riders.saturating_mul(size_of::<RiderState>()));
        let rider_growth = num_rows.saturating_mul(per_row_rider_growth);
        let needed = self
            .allocated_bytes()
            .saturating_add(extra_keys)
            .saturating_add(extra_hashes)
            .saturating_add(extra_rider_buf)
            .saturating_add(rider_growth);
        self.ingest_reservation.sync_exact(needed)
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
    pub(crate) fn ingest_batch(&mut self, batch: &RecordBatch) -> DataFusionResult<()> {
        const STACK_COLS: usize = 16;
        let num_rows = batch.num_rows();
        if num_rows == 0 {
            return Ok(());
        }
        let num_cols = batch.num_columns();
        if num_cols <= STACK_COLS {
            let mut stack_cols: [Option<TileColumn<'_>>; STACK_COLS] = [const { None }; STACK_COLS];
            for (i, slot) in stack_cols.iter_mut().take(num_cols).enumerate() {
                *slot = Some(TileColumn::Arrow {
                    array: batch.column(i).as_ref(),
                    offset: 0,
                    ancestor_mask: None,
                });
            }
            return self.ingest_tile(num_rows, &stack_cols[..num_cols]);
        }
        let cols: Vec<Option<TileColumn<'_>>> = (0..num_cols)
            .map(|i| {
                Some(TileColumn::Arrow {
                    array: batch.column(i).as_ref(),
                    offset: 0,
                    ancestor_mask: None,
                })
            })
            .collect();
        self.ingest_tile(num_rows, &cols)
    }

    /// Ingests `num_rows` aligned rows from `cols` (indexed by raw scan schema
    /// column index) into the fused distinct and rider states.
    ///
    /// Reserves scratch and state capacity BEFORE allocating, preserves exact
    /// rider multiplicity on every row, and routes non-null distinct values to
    /// their isolated streams.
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

        // Reserve scratch + ingest growth BEFORE allocating.
        self.reserve_before_ingest(num_rows)?;

        let num_riders = self.spec.riders.len();
        self.row_keys_scratch.clear();
        self.row_hashes_scratch.clear();
        self.row_keys_scratch.reserve(num_rows);
        self.row_hashes_scratch.reserve(num_rows);
        self.row_rider_scratch.reserve(num_riders);

        if let Some((g_idx, _)) = &self.spec.group_col {
            let col = cols.get(*g_idx).and_then(Option::as_ref).ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "missing group column {g_idx} in fused distinct tile"
                ))
            })?;
            for r in 0..num_rows {
                let gk = col.extract_group_key(r, &mut self.arena, &self.hasher)?;
                let gh = gk.hash_key(&self.arena, &self.hasher);
                self.row_keys_scratch.push(gk);
                self.row_hashes_scratch.push(gh);
            }
        } else {
            self.row_keys_scratch.resize(num_rows, FusedGroupKey::Empty);
            self.row_hashes_scratch.resize(num_rows, 0);
        }

        // 1. Update ordinary riders for EVERY selected row (including repeated
        //    pairs and rows where distinct_key is NULL).
        for r in 0..num_rows {
            self.row_rider_scratch.clear();
            for rider_spec in &self.spec.riders {
                let state = extract_tile_rider_state(cols, r, rider_spec)?;
                self.row_rider_scratch.push(state);
            }
            let gk = self.row_keys_scratch[r];
            let gh = self.row_hashes_scratch[r];
            let p =
                usize::try_from(gh & ((NUM_PARTITIONS - 1) as u64)).expect("partition index fits");
            self.rider_parts[p].push_row(gk, &self.row_rider_scratch);
        }

        // 2. Push non-NULL distinct keys into each distinct aggregate's isolated stream.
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
            match &mut self.distinct_streams[d_idx] {
                TypedDistinctStream::I32(stream) => {
                    let mut stage = DistinctSwwcStage::new();
                    for r in 0..num_rows {
                        if let Some(val) = col.extract_i32(r)? {
                            let vh = val.hash_val(&self.arena, &self.hasher);
                            stage.push(
                                self.row_keys_scratch[r],
                                self.row_hashes_scratch[r],
                                val,
                                vh,
                                &self.arena,
                                stream,
                            );
                        }
                    }
                    stage.flush(stream);
                }
                TypedDistinctStream::I64(stream) => {
                    let mut stage = DistinctSwwcStage::new();
                    for r in 0..num_rows {
                        if let Some(val) = col.extract_i64(r)? {
                            let vh = val.hash_val(&self.arena, &self.hasher);
                            stage.push(
                                self.row_keys_scratch[r],
                                self.row_hashes_scratch[r],
                                val,
                                vh,
                                &self.arena,
                                stream,
                            );
                        }
                    }
                    stage.flush(stream);
                }
                TypedDistinctStream::U64(stream) => {
                    let mut stage = DistinctSwwcStage::new();
                    for r in 0..num_rows {
                        if let Some(val) = col.extract_u64(r)? {
                            let vh = val.hash_val(&self.arena, &self.hasher);
                            stage.push(
                                self.row_keys_scratch[r],
                                self.row_hashes_scratch[r],
                                val,
                                vh,
                                &self.arena,
                                stream,
                            );
                        }
                    }
                    stage.flush(stream);
                }
                TypedDistinctStream::Bytes(stream) => {
                    let mut stage = DistinctSwwcStage::new();
                    for r in 0..num_rows {
                        if let Some(bytes) = col.extract_bytes(r)? {
                            let interned = self.arena.push_bytes(bytes, &self.hasher)?;
                            stage.push(
                                self.row_keys_scratch[r],
                                self.row_hashes_scratch[r],
                                interned,
                                interned.hash,
                                &self.arena,
                                stream,
                            );
                        }
                    }
                    stage.flush(stream);
                }
            }
        }

        self.consumed_rows = self.consumed_rows.saturating_add(num_rows);
        if let Some(counter) = &self.diag_rider_rows {
            counter.add(num_rows);
        }

        let current_bytes = self.allocated_bytes();
        self.ingest_reservation.sync_exact(current_bytes)?;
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
                .sync_exact(self.allocated_bytes().saturating_add(group_rider_growth))?;
        }
        for group in partial.groups {
            if group.riders.len() != self.spec.riders.len()
                || group.distinct_values.len() != self.spec.distincts.len()
            {
                return Err(DataFusionError::Internal(
                    "mismatched partial distinct state arity".to_owned(),
                ));
            }
            let gk = intern_owned_group_key(&group.key, &mut self.arena, &self.hasher)?;
            let gh = gk.hash_key(&self.arena, &self.hasher);
            let p =
                usize::try_from(gh & ((NUM_PARTITIONS - 1) as u64)).expect("partition index fits");
            self.rider_parts[p].push_row(gk, &group.riders);

            for (d_idx, vals) in group.distinct_values.into_iter().enumerate() {
                match &mut self.distinct_streams[d_idx] {
                    TypedDistinctStream::I32(stream) => {
                        let mut stage = DistinctSwwcStage::new();
                        for v in vals {
                            let DistinctScalar::I32(i) = v else {
                                return Err(DataFusionError::Internal(
                                    "expected I32 DistinctScalar in partial merge".to_owned(),
                                ));
                            };
                            let vh = i.hash_val(&self.arena, &self.hasher);
                            stage.push(gk, gh, i, vh, &self.arena, stream);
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
                            let vh = i.hash_val(&self.arena, &self.hasher);
                            stage.push(gk, gh, i, vh, &self.arena, stream);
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
                            let vh = u.hash_val(&self.arena, &self.hasher);
                            stage.push(gk, gh, u, vh, &self.arena, stream);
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
                            let interned = self.arena.push_bytes(&b, &self.hasher)?;
                            stage.push(gk, gh, interned, interned.hash, &self.arena, stream);
                        }
                        stage.flush(stream);
                    }
                }
            }
        }
        let current_bytes = self.allocated_bytes();
        self.ingest_reservation.sync_exact(current_bytes)?;
        Ok(())
    }

    /// Runs radix merge across all partitions and produces [`PartialDistinctState`]
    /// for `Partial -> Final` handoff, releasing all reservations on completion.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory pool OOM.
    #[cfg(test)]
    pub(crate) fn finish_partial(self) -> DataFusionResult<PartialDistinctState> {
        let output = self.run_merge(AggregateOutputMode::Partial)?;
        let out_groups = output
            .groups
            .into_iter()
            .map(|g| PartialDistinctGroup {
                key: own_group_key(g.key, &output.arena),
                distinct_values: g.distinct_values,
                riders: g.riders,
            })
            .collect();
        drop(output.arena);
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
    pub(crate) fn finish_final(self) -> DataFusionResult<RecordBatch> {
        let spec = self.spec.clone();
        let mode = match spec.output_mode {
            AggregateOutputMode::Partial => AggregateOutputMode::Final,
            other => other,
        };
        let output = self.run_merge(mode)?;
        let batch = emit_merged_batch(&spec, mode, &output.arena, &output.groups)?;
        drop(output);
        Ok(batch)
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
    pub(crate) fn finish_partial_batch(self) -> DataFusionResult<RecordBatch> {
        let spec = self.spec.clone();
        let output = self.run_merge(AggregateOutputMode::Partial)?;
        let batch = emit_merged_batch(
            &spec,
            AggregateOutputMode::Partial,
            &output.arena,
            &output.groups,
        )?;
        drop(output);
        Ok(batch)
    }

    /// Internal radix-merge driver shared by `finish_partial`, `finish_final`,
    /// and `finish_partial_batch`.
    ///
    /// For global (`group_col.is_none()`) aggregates, distinct values were
    /// partitioned across `0..NUM_PARTITIONS` by `val_hash` while ordinary
    /// riders landed in partition `0`; this method consolidates all partition
    /// outputs into a single global [`MergedGroup`] before returning.
    fn run_merge(self, mode: AggregateOutputMode) -> DataFusionResult<RetainedMergeOutput> {
        let Self {
            spec,
            memory_pool,
            ingest_reservation,
            arena,
            hasher,
            rider_parts,
            distinct_streams,
            row_keys_scratch,
            row_hashes_scratch,
            row_rider_scratch,
            ..
        } = self;

        // Release reusable ingest scratch before merge begins.
        drop(row_keys_scratch);
        drop(row_hashes_scratch);
        drop(row_rider_scratch);

        let rider_kinds: Vec<RiderKind> = spec.riders.iter().map(|r| r.kind.clone()).collect();
        let num_distincts = spec.distincts.len();
        let ingest_pool = IngestReservationPool::new(vec![ingest_reservation]);

        let mut per_part_distincts: [Vec<(usize, DistinctPartitionChunks<FusedGroupKey>)>;
            NUM_PARTITIONS] = std::array::from_fn(|_| Vec::new());
        for (d_idx, stream) in distinct_streams.into_iter().enumerate() {
            let parts = stream.finish();
            for (p, chunks) in parts.into_iter().enumerate() {
                if chunks.total_pairs() > 0 {
                    per_part_distincts[p].push((d_idx, chunks));
                }
            }
        }

        let ctx = PartitionMergeContext {
            rider_kinds: &rider_kinds,
            num_distincts,
            mode,
            arena: &arena,
            hasher: &hasher,
            memory_pool: &memory_pool,
            ingest_res: Some(&ingest_pool),
        };

        let mut all_groups = Vec::new();
        let mut group_reservations: Vec<TrackedReservation> = Vec::new();
        for (rc, dc) in rider_parts.into_iter().zip(per_part_distincts) {
            let rider_chunks = if rc.is_empty() { Vec::new() } else { vec![rc] };
            let merged = merge_partition(rider_chunks, dc, &ctx)?;
            let (groups, reservation) = merged.into_parts();
            if !groups.is_empty() {
                all_groups.extend(groups);
                group_reservations.push(reservation);
            }
        }

        // Transfer arena reservation BEFORE dropping `ingest_pool` so `arena`
        // never becomes unreserved while still alive.
        let arena_bytes = arena.allocated_bytes();
        let arena_reservation = if arena_bytes > 0 {
            let mut arena_res = TrackedReservation::new("FusedDistinct::arena", &memory_pool);
            ingest_pool.release(arena_bytes);
            arena_res.sync_exact(arena_bytes)?;
            Some(arena_res)
        } else {
            None
        };
        drop(ingest_pool);

        // Consolidate global (`group_col.is_none()`) partition outputs into one
        // single global group: each distinct value hashed to exactly one
        // partition (`val_hash & 31`), so per-partition distinct counts sum and
        // per-partition deduplicated value sets are disjoint, while riders merge
        // associatively across partitions.
        if spec.group_col.is_none() && all_groups.len() > 1 {
            let mut global_counts = vec![0u64; num_distincts];
            let mut global_values: Vec<Vec<DistinctScalar>> = if mode.is_partial() {
                (0..num_distincts).map(|_| Vec::new()).collect()
            } else {
                Vec::new()
            };
            let mut global_riders: Vec<RiderState> =
                rider_kinds.iter().map(RiderState::for_kind).collect();

            for g in all_groups {
                for (d_idx, &cnt) in g.distinct_counts.iter().enumerate() {
                    global_counts[d_idx] = global_counts[d_idx].saturating_add(cnt);
                }
                if mode.is_partial() {
                    for (d_idx, vals) in g.distinct_values.into_iter().enumerate() {
                        global_values[d_idx].extend(vals);
                    }
                }
                for (r_idx, r_state) in g.riders.iter().enumerate() {
                    global_riders[r_idx].merge_from(r_state);
                }
            }

            all_groups = vec![MergedGroup {
                key: FusedGroupKey::Empty,
                distinct_counts: global_counts,
                distinct_values: global_values,
                riders: global_riders,
            }];

            // Replace partition group reservations with one reservation sized
            // to the consolidated global group (arena_reservation stays intact).
            group_reservations.clear();
            let mut global_res =
                TrackedReservation::new("FusedDistinct::global_group", &memory_pool);
            global_res.sync_exact(merged_groups_bytes(&all_groups))?;
            group_reservations.push(global_res);
        }

        Ok(RetainedMergeOutput {
            arena,
            groups: all_groups,
            _arena_reservation: arena_reservation,
            _group_reservations: group_reservations,
        })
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
/// arrays) into a [`FusedGroupKey`].
fn extract_group_key(
    array: &dyn Array,
    row: usize,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
) -> DataFusionResult<FusedGroupKey> {
    if let DataType::Dictionary(key_type, _) = array.data_type() {
        return extract_dict_group_key(array, key_type, row, arena, hasher);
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
        let interned = arena.push_bytes(bytes, hasher)?;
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
    key_type: &DataType,
    row: usize,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
) -> DataFusionResult<FusedGroupKey> {
    let (values, val_idx) = resolve_dict_entry(array, key_type, row)?;
    match val_idx {
        Some(idx) => extract_group_key(values.as_ref(), idx, arena, hasher),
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

/// Resolves `(values_array, Option<value_index>)` for `row` in a dictionary array.
fn resolve_dict_entry(
    array: &dyn Array,
    key_type: &DataType,
    row: usize,
) -> DataFusionResult<(ArrayRef, Option<usize>)> {
    fn resolve_typed<K: ArrowDictionaryKeyType>(
        array: &dyn Array,
        row: usize,
    ) -> DataFusionResult<(ArrayRef, Option<usize>)>
    where
        K::Native: TryInto<usize>,
    {
        let dict = array
            .as_any()
            .downcast_ref::<DictionaryArray<K>>()
            .ok_or_else(|| {
                DataFusionError::Internal("dictionary array key-type mismatch".to_owned())
            })?;
        let values = Arc::clone(dict.values());
        if dict.is_null(row) {
            return Ok((values, None));
        }
        let code = dict.keys().value(row);
        let idx = code
            .try_into()
            .map_err(|_| DataFusionError::Execution("negative dictionary key index".to_owned()))?;
        Ok((values, Some(idx)))
    }

    match key_type {
        DataType::Int8 => resolve_typed::<Int8Type>(array, row),
        DataType::Int16 => resolve_typed::<Int16Type>(array, row),
        DataType::Int32 => resolve_typed::<Int32Type>(array, row),
        DataType::Int64 => resolve_typed::<Int64Type>(array, row),
        DataType::UInt8 => resolve_typed::<UInt8Type>(array, row),
        DataType::UInt16 => resolve_typed::<UInt16Type>(array, row),
        DataType::UInt32 => resolve_typed::<UInt32Type>(array, row),
        DataType::UInt64 => resolve_typed::<UInt64Type>(array, row),
        other => Err(DataFusionError::Execution(format!(
            "unsupported dictionary key type: {other:?}"
        ))),
    }
}

/// Extracts a non-null `i32` value from `array` at `row`, unwrapping dictionary
/// encoding when present.
fn extract_i32_value(array: &dyn Array, row: usize) -> DataFusionResult<Option<i32>> {
    if let DataType::Dictionary(key_type, _) = array.data_type() {
        let (values, Some(idx)) = resolve_dict_entry(array, key_type, row)? else {
            return Ok(None);
        };
        return extract_i32_value(values.as_ref(), idx);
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
    if let DataType::Dictionary(key_type, _) = array.data_type() {
        let (values, Some(idx)) = resolve_dict_entry(array, key_type, row)? else {
            return Ok(None);
        };
        return extract_i64_value(values.as_ref(), idx);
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
    if let DataType::Dictionary(key_type, _) = array.data_type() {
        let (values, Some(idx)) = resolve_dict_entry(array, key_type, row)? else {
            return Ok(None);
        };
        return extract_u64_value(values.as_ref(), idx);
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
    if let DataType::Dictionary(key_type, _) = array.data_type() {
        let (values, Some(idx)) = resolve_dict_entry(array, key_type, row)? else {
            return Ok(None);
        };
        return extract_f64_value(values.as_ref(), idx);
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
    if let DataType::Dictionary(key_type, _) = array.data_type() {
        return extract_dict_bytes_value(array, key_type, row);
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

/// Resolves a dictionary-encoded string/binary entry at `row` without copying.
fn extract_dict_bytes_value<'a>(
    array: &'a dyn Array,
    key_type: &DataType,
    row: usize,
) -> DataFusionResult<Option<&'a [u8]>> {
    fn resolve_bytes<K: ArrowDictionaryKeyType>(
        array: &dyn Array,
        row: usize,
    ) -> DataFusionResult<Option<&[u8]>>
    where
        K::Native: TryInto<usize>,
    {
        let dict = array
            .as_any()
            .downcast_ref::<DictionaryArray<K>>()
            .ok_or_else(|| {
                DataFusionError::Internal("dictionary array key-type mismatch".to_owned())
            })?;
        if dict.is_null(row) {
            return Ok(None);
        }
        let idx =
            dict.keys().value(row).try_into().map_err(|_| {
                DataFusionError::Execution("negative dictionary key index".to_owned())
            })?;
        extract_bytes_value(dict.values().as_ref(), idx)
    }

    match key_type {
        DataType::Int8 => resolve_bytes::<Int8Type>(array, row),
        DataType::Int16 => resolve_bytes::<Int16Type>(array, row),
        DataType::Int32 => resolve_bytes::<Int32Type>(array, row),
        DataType::Int64 => resolve_bytes::<Int64Type>(array, row),
        DataType::UInt8 => resolve_bytes::<UInt8Type>(array, row),
        DataType::UInt16 => resolve_bytes::<UInt16Type>(array, row),
        DataType::UInt32 => resolve_bytes::<UInt32Type>(array, row),
        DataType::UInt64 => resolve_bytes::<UInt64Type>(array, row),
        other => Err(DataFusionError::Execution(format!(
            "unsupported dictionary key type: {other:?}"
        ))),
    }
}

/// Builds one row's [`RiderState`] contribution for `rider_spec` from a
/// slice of aligned [`TileColumn`]s.
fn extract_tile_rider_state(
    cols: &[Option<TileColumn<'_>>],
    row: usize,
    rider_spec: &RiderColSpec,
) -> DataFusionResult<RiderState> {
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
    match &rider_spec.kind {
        RiderKind::CountStar => Ok(RiderState::Count(1)),
        RiderKind::Count { .. } => {
            let col = get_col("COUNT(col)")?;
            Ok(RiderState::Count(i64::from(!col.is_null(row))))
        }
        RiderKind::Sum { output_type, .. } => {
            let col = get_col("SUM(col)")?;
            match output_type {
                DataType::UInt64 => match col.extract_u64(row)? {
                    Some(v) => Ok(RiderState::SumU64 {
                        sum: v,
                        has_value: true,
                    }),
                    None => Ok(RiderState::SumU64 {
                        sum: 0,
                        has_value: false,
                    }),
                },
                DataType::Float64 => match col.extract_f64(row)? {
                    Some(v) => Ok(RiderState::SumF64 {
                        sum: v,
                        has_value: true,
                    }),
                    None => Ok(RiderState::SumF64 {
                        sum: 0.0,
                        has_value: false,
                    }),
                },
                _ => match col.extract_i64(row)? {
                    Some(v) => Ok(RiderState::SumI64 {
                        sum: v,
                        has_value: true,
                    }),
                    None => Ok(RiderState::SumI64 {
                        sum: 0,
                        has_value: false,
                    }),
                },
            }
        }
        RiderKind::Avg { .. } => {
            let col = get_col("AVG(col)")?;
            match col.extract_f64(row)? {
                Some(v) => Ok(RiderState::Avg { sum: v, count: 1 }),
                None => Ok(RiderState::Avg { sum: 0.0, count: 0 }),
            }
        }
        RiderKind::Min { data_type } => {
            let col = get_col("MIN(col)")?;
            match data_type {
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                    match col.extract_u64(row)? {
                        Some(v) => Ok(RiderState::MinU64 {
                            value: v,
                            has_value: true,
                        }),
                        None => Ok(RiderState::MinU64 {
                            value: u64::MAX,
                            has_value: false,
                        }),
                    }
                }
                DataType::Float32 | DataType::Float64 => match col.extract_f64(row)? {
                    Some(v) => Ok(RiderState::MinF64 {
                        value: v,
                        has_value: true,
                    }),
                    None => Ok(RiderState::MinF64 {
                        value: f64::INFINITY,
                        has_value: false,
                    }),
                },
                _ => match col.extract_i64(row)? {
                    Some(v) => Ok(RiderState::MinI64 {
                        value: v,
                        has_value: true,
                    }),
                    None => Ok(RiderState::MinI64 {
                        value: i64::MAX,
                        has_value: false,
                    }),
                },
            }
        }
        RiderKind::Max { data_type } => {
            let col = get_col("MAX(col)")?;
            match data_type {
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                    match col.extract_u64(row)? {
                        Some(v) => Ok(RiderState::MaxU64 {
                            value: v,
                            has_value: true,
                        }),
                        None => Ok(RiderState::MaxU64 {
                            value: 0,
                            has_value: false,
                        }),
                    }
                }
                DataType::Float32 | DataType::Float64 => match col.extract_f64(row)? {
                    Some(v) => Ok(RiderState::MaxF64 {
                        value: v,
                        has_value: true,
                    }),
                    None => Ok(RiderState::MaxF64 {
                        value: f64::NEG_INFINITY,
                        has_value: false,
                    }),
                },
                _ => match col.extract_i64(row)? {
                    Some(v) => Ok(RiderState::MaxI64 {
                        value: v,
                        has_value: true,
                    }),
                    None => Ok(RiderState::MaxI64 {
                        value: i64::MIN,
                        has_value: false,
                    }),
                },
            }
        }
        RiderKind::MinBytes { .. } => {
            let col = get_col("MIN(bytes)")?;
            Ok(RiderState::MinBytes(
                col.extract_bytes(row)?.map(<[u8]>::to_vec),
            ))
        }
        RiderKind::MaxBytes { .. } => {
            let col = get_col("MAX(bytes)")?;
            Ok(RiderState::MaxBytes(
                col.extract_bytes(row)?.map(<[u8]>::to_vec),
            ))
        }
    }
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

/// Emits one Arrow [`RecordBatch`] from merged groups in either `Single`/`Final`
/// or `Partial` mode.
fn emit_merged_batch(
    spec: &FusedDistinctSpec,
    mode: AggregateOutputMode,
    arena: &ByteArena,
    groups: &[MergedGroup<FusedGroupKey>],
) -> DataFusionResult<RecordBatch> {
    let mut fields: Vec<Field> = Vec::new();
    let mut columns: Vec<ArrayRef> = Vec::new();

    if let Some((_, ref group_dt)) = spec.group_col {
        let logical_dt = match group_dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref().clone(),
            other => other.clone(),
        };
        fields.push(Field::new("group_key", logical_dt.clone(), true));
        columns.push(emit_group_key_column(&logical_dt, arena, groups)?);
    }

    for (d_idx, d_spec) in spec.distincts.iter().enumerate() {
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
            let counts: Vec<i64> = groups
                .iter()
                .map(|g| i64::try_from(g.distinct_counts[d_idx]).unwrap_or(i64::MAX))
                .collect();
            columns.push(Arc::new(Int64Array::from(counts)));
        }
    }

    for (r_idx, rider_spec) in spec.riders.iter().enumerate() {
        emit_rider_column(
            &rider_spec.kind,
            r_idx,
            mode,
            groups,
            &mut fields,
            &mut columns,
        )?;
    }

    let schema: SchemaRef = Arc::new(Schema::new(fields));
    RecordBatch::try_new(schema, columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Emits the group key column for `groups`.
fn emit_group_key_column(
    dt: &DataType,
    arena: &ByteArena,
    groups: &[MergedGroup<FusedGroupKey>],
) -> DataFusionResult<ArrayRef> {
    match dt {
        DataType::Utf8 => {
            let mut builder = StringBuilder::new();
            for g in groups {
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
            let mut builder = LargeStringBuilder::new();
            for g in groups {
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
            let mut builder = StringViewBuilder::new();
            for g in groups {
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
                    for g in groups {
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
                DataType::Binary => build_binary_keys!(BinaryBuilder::new()),
                DataType::LargeBinary => build_binary_keys!(LargeBinaryBuilder::new()),
                DataType::BinaryView => build_binary_keys!(BinaryViewBuilder::new()),
                _ => unreachable!("matched binary group key variants"),
            }
        }
        DataType::Int64 => {
            let vals: Vec<Option<i64>> = groups
                .iter()
                .map(|g| match g.key {
                    FusedGroupKey::Int64(v) => Ok(v),
                    other => Err(DataFusionError::Internal(format!(
                        "mismatched i64 group key {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int64Array::from(vals)))
        }
        DataType::Int32 => {
            let vals: Vec<Option<i32>> = groups
                .iter()
                .map(|g| match g.key {
                    FusedGroupKey::Int64(v) => Ok(v.map(|i| i32::try_from(i).unwrap_or(0))),
                    other => Err(DataFusionError::Internal(format!(
                        "mismatched i32 group key {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int32Array::from(vals)))
        }
        DataType::UInt64 => {
            let vals: Vec<Option<u64>> = groups
                .iter()
                .map(|g| match g.key {
                    FusedGroupKey::UInt64(v) => Ok(v),
                    other => Err(DataFusionError::Internal(format!(
                        "mismatched u64 group key {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt64Array::from(vals)))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported emitted group key type: {other:?}"
        ))),
    }
}

/// Emits one `Partial` `ListArray` column holding the deduplicated distinct
/// values for `distinct_idx` per group, preserving exact admitted Arrow element
/// types (narrow integers, dates/timestamps, and string/binary view/large types).
fn emit_partial_distinct_list(
    item_dt: &DataType,
    distinct_idx: usize,
    groups: &[MergedGroup<FusedGroupKey>],
) -> DataFusionResult<ArrayRef> {
    macro_rules! build_prim_list {
        ($arrow_ty:ty, $scalar_pat:ident, $convert:expr) => {{
            let mut builder = ListBuilder::new(PrimitiveArray::<$arrow_ty>::builder(0));
            for g in groups {
                for val in &g.distinct_values[distinct_idx] {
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
                PrimitiveArray::<$arrow_ty>::builder(0).with_data_type(item_dt.clone());
            let mut builder = ListBuilder::new(val_builder).with_field(Arc::new(Field::new(
                "item",
                item_dt.clone(),
                true,
            )));
            for g in groups {
                for val in &g.distinct_values[distinct_idx] {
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
            let mut builder = ListBuilder::new($builder);
            for g in groups {
                for val in &g.distinct_values[distinct_idx] {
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
            let mut builder = ListBuilder::new($builder);
            for g in groups {
                for val in &g.distinct_values[distinct_idx] {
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
        DataType::Utf8 => build_str_list!(StringBuilder::new()),
        DataType::LargeUtf8 => build_str_list!(LargeStringBuilder::new()),
        DataType::Utf8View => build_str_list!(StringViewBuilder::new()),
        DataType::Binary => build_bin_list!(BinaryBuilder::new()),
        DataType::LargeBinary => build_bin_list!(LargeBinaryBuilder::new()),
        DataType::BinaryView => build_bin_list!(BinaryViewBuilder::new()),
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
/// `Partial` mode).
fn emit_rider_column(
    kind: &RiderKind,
    rider_idx: usize,
    mode: AggregateOutputMode,
    groups: &[MergedGroup<FusedGroupKey>],
    fields: &mut Vec<Field>,
    columns: &mut Vec<ArrayRef>,
) -> DataFusionResult<()> {
    match kind {
        RiderKind::CountStar | RiderKind::Count { .. } => {
            fields.push(Field::new(
                format!("rider_{rider_idx}"),
                DataType::Int64,
                false,
            ));
            let vals: Vec<i64> = groups
                .iter()
                .map(|g| match g.riders[rider_idx] {
                    RiderState::Count(c) => Ok(c),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched count rider state: {other:?}"
                    ))),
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
                        .map(|g| match g.riders[rider_idx] {
                            RiderState::SumU64 { sum, has_value } => Ok(has_value.then_some(sum)),
                            ref other => Err(DataFusionError::Internal(format!(
                                "mismatched SumU64 state: {other:?}"
                            ))),
                        })
                        .collect::<DataFusionResult<_>>()?;
                    columns.push(Arc::new(UInt64Array::from(vals)));
                }
                DataType::Float64 => {
                    let vals: Vec<Option<f64>> = groups
                        .iter()
                        .map(|g| match g.riders[rider_idx] {
                            RiderState::SumF64 { sum, has_value } => Ok(has_value.then_some(sum)),
                            ref other => Err(DataFusionError::Internal(format!(
                                "mismatched SumF64 state: {other:?}"
                            ))),
                        })
                        .collect::<DataFusionResult<_>>()?;
                    columns.push(Arc::new(Float64Array::from(vals)));
                }
                _ => {
                    let vals: Vec<Option<i64>> = groups
                        .iter()
                        .map(|g| match g.riders[rider_idx] {
                            RiderState::SumI64 { sum, has_value } => Ok(has_value.then_some(sum)),
                            ref other => Err(DataFusionError::Internal(format!(
                                "mismatched SumI64 state: {other:?}"
                            ))),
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
                for g in groups {
                    match g.riders[rider_idx] {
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
                    .map(|g| match g.riders[rider_idx] {
                        RiderState::Avg { sum, count } => {
                            Ok((count > 0).then(|| sum / (count as f64)))
                        }
                        ref other => Err(DataFusionError::Internal(format!(
                            "mismatched Avg state: {other:?}"
                        ))),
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
            columns.push(emit_numeric_minmax_column(data_type, rider_idx, groups)?);
        }
        RiderKind::MinBytes { data_type } | RiderKind::MaxBytes { data_type } => {
            fields.push(Field::new(
                format!("rider_{rider_idx}"),
                data_type.clone(),
                true,
            ));
            columns.push(emit_bytes_minmax_column(data_type, rider_idx, groups)?);
        }
    }
    Ok(())
}

/// Emits an exact Arrow array for a numeric or temporal `MIN`/`MAX` rider
/// column matching the admitted input [`DataType`].
fn emit_numeric_minmax_column(
    dt: &DataType,
    rider_idx: usize,
    groups: &[MergedGroup<FusedGroupKey>],
) -> DataFusionResult<ArrayRef> {
    let extract_i64_opt = |g: &MergedGroup<FusedGroupKey>| match g.riders[rider_idx] {
        RiderState::MinI64 { value, has_value } | RiderState::MaxI64 { value, has_value } => {
            Ok(has_value.then_some(value))
        }
        ref other => Err(DataFusionError::Internal(format!(
            "mismatched i64 minmax state for {dt:?}: {other:?}"
        ))),
    };
    let extract_u64_opt = |g: &MergedGroup<FusedGroupKey>| match g.riders[rider_idx] {
        RiderState::MinU64 { value, has_value } | RiderState::MaxU64 { value, has_value } => {
            Ok(has_value.then_some(value))
        }
        ref other => Err(DataFusionError::Internal(format!(
            "mismatched u64 minmax state for {dt:?}: {other:?}"
        ))),
    };
    let extract_f64_opt = |g: &MergedGroup<FusedGroupKey>| match g.riders[rider_idx] {
        RiderState::MinF64 { value, has_value } | RiderState::MaxF64 { value, has_value } => {
            Ok(has_value.then_some(value))
        }
        ref other => Err(DataFusionError::Internal(format!(
            "mismatched f64 minmax state for {dt:?}: {other:?}"
        ))),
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

/// Extracts the byte slice from a `MinBytes` or `MaxBytes` rider state.
fn extract_bytes_rider(
    g: &MergedGroup<FusedGroupKey>,
    rider_idx: usize,
) -> DataFusionResult<Option<&[u8]>> {
    match &g.riders[rider_idx] {
        RiderState::MinBytes(v) | RiderState::MaxBytes(v) => Ok(v.as_deref()),
        other => Err(DataFusionError::Internal(format!(
            "mismatched bytes minmax state: {other:?}"
        ))),
    }
}

/// Emits a string or binary `MIN`/`MAX` column for `rider_idx`.
fn emit_bytes_minmax_column(
    dt: &DataType,
    rider_idx: usize,
    groups: &[MergedGroup<FusedGroupKey>],
) -> DataFusionResult<ArrayRef> {
    match dt {
        DataType::Utf8 => {
            let mut builder = StringBuilder::new();
            for g in groups {
                match extract_bytes_rider(g, rider_idx)? {
                    Some(b) => {
                        let s = std::str::from_utf8(b).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 rider value: {e}"))
                        })?;
                        builder.append_value(s);
                    }
                    None => builder.append_null(),
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::LargeUtf8 => {
            let mut builder = LargeStringBuilder::new();
            for g in groups {
                match extract_bytes_rider(g, rider_idx)? {
                    Some(b) => {
                        let s = std::str::from_utf8(b).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 rider value: {e}"))
                        })?;
                        builder.append_value(s);
                    }
                    None => builder.append_null(),
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Utf8View => {
            let mut builder = StringViewBuilder::new();
            for g in groups {
                match extract_bytes_rider(g, rider_idx)? {
                    Some(b) => {
                        let s = std::str::from_utf8(b).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 rider value: {e}"))
                        })?;
                        builder.append_value(s);
                    }
                    None => builder.append_null(),
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Binary => {
            let mut builder = BinaryBuilder::new();
            for g in groups {
                match extract_bytes_rider(g, rider_idx)? {
                    Some(b) => builder.append_value(b),
                    None => builder.append_null(),
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::LargeBinary => {
            let mut builder = LargeBinaryBuilder::new();
            for g in groups {
                match extract_bytes_rider(g, rider_idx)? {
                    Some(b) => builder.append_value(b),
                    None => builder.append_null(),
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::BinaryView => {
            let mut builder = BinaryViewBuilder::new();
            for g in groups {
                match extract_bytes_rider(g, rider_idx)? {
                    Some(b) => builder.append_value(b),
                    None => builder.append_null(),
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported bytes minmax rider type: {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow::array::{
        DictionaryArray, Float64Array, Int32Array, Int64Array, RecordBatch, StringArray,
    };
    use arrow::datatypes::{DataType, Field, Int32Type, Schema};
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::physical_plan::metrics::Count;

    use super::{
        DistinctColSpec, DistinctValKind, FUSED_DISTINCT_RIDER_ROWS_METRIC,
        FusedDistinctAggregator, FusedDistinctSpec, RiderColSpec,
    };
    use crate::oracle::fused::merge::RiderKind;
    use crate::oracle::fused::spec::AggregateOutputMode;

    fn make_acceptance_batches() -> (RecordBatch, RecordBatch) {
        let schema = Arc::new(Schema::new(vec![
            Field::new("grp", DataType::Utf8, true),
            Field::new("key", DataType::Utf8, true),
            Field::new("val", DataType::Int64, true),
        ]));
        // Input 1: (a, x, 10), (a, x, 20)
        let batch1 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec![Some("a"), Some("a")])),
                Arc::new(StringArray::from(vec![Some("x"), Some("x")])),
                Arc::new(Int64Array::from(vec![Some(10), Some(20)])),
            ],
        )
        .expect("batch1 valid");
        // Input 2: (a, y, 30), (a, NULL, 40), (b, NULL, 5)
        let batch2 = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(StringArray::from(vec![Some("a"), Some("a"), Some("b")])),
                Arc::new(StringArray::from(vec![Some("y"), None, None])),
                Arc::new(Int64Array::from(vec![Some(30), Some(40), Some(5)])),
            ],
        )
        .expect("batch2 valid");
        (batch1, batch2)
    }

    fn make_acceptance_spec(mode: AggregateOutputMode) -> FusedDistinctSpec {
        FusedDistinctSpec {
            group_col: Some((0, DataType::Utf8)),
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: DataType::Utf8,
                val_kind: DistinctValKind::Bytes,
            }],
            riders: vec![
                RiderColSpec {
                    col_idx: Some(2),
                    kind: RiderKind::Sum {
                        input_type: DataType::Int64,
                        output_type: DataType::Int64,
                    },
                },
                RiderColSpec {
                    col_idx: None,
                    kind: RiderKind::CountStar,
                },
                RiderColSpec {
                    col_idx: Some(2),
                    kind: RiderKind::Avg {
                        input_type: DataType::Int64,
                    },
                },
                RiderColSpec {
                    col_idx: Some(2),
                    kind: RiderKind::Count {
                        input_type: DataType::Int64,
                    },
                },
                RiderColSpec {
                    col_idx: Some(2),
                    kind: RiderKind::Min {
                        data_type: DataType::Int64,
                    },
                },
                RiderColSpec {
                    col_idx: Some(2),
                    kind: RiderKind::Max {
                        data_type: DataType::Int64,
                    },
                },
            ],
            output_mode: mode,
        }
    }

    type AcceptanceRow = (i64, i64, i64, f64, i64, i64, i64);

    fn collect_acceptance_results(batch: &RecordBatch) -> HashMap<String, AcceptanceRow> {
        let grps = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("grp string col");
        let dists = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count distinct col");
        let sums = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum col");
        let cnt_stars = batch
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count(*) col");
        let avgs = batch
            .column(4)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("avg col");
        let cnt_vals = batch
            .column(5)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count(val) col");
        let mins = batch
            .column(6)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("min col");
        let maxs = batch
            .column(7)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("max col");

        let mut map = HashMap::new();
        for r in 0..batch.num_rows() {
            map.insert(
                grps.value(r).to_owned(),
                (
                    dists.value(r),
                    sums.value(r),
                    cnt_stars.value(r),
                    avgs.value(r),
                    cnt_vals.value(r),
                    mins.value(r),
                    maxs.value(r),
                ),
            );
        }
        map
    }

    #[test]
    fn acceptance_3_4_single_and_partial_final() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let (batch1, batch2) = make_acceptance_batches();

        // 1. Single-stage execution over both inputs.
        let diag = Count::new();
        let mut single = FusedDistinctAggregator::new(
            make_acceptance_spec(AggregateOutputMode::Single),
            Arc::clone(&pool),
            Some(diag.clone()),
        );
        single.ingest_batch(&batch1).expect("ingest batch1");
        single.ingest_batch(&batch2).expect("ingest batch2");
        assert_eq!(single.consumed_rows(), 5);
        assert_eq!(diag.value(), 5);
        assert_eq!(
            FUSED_DISTINCT_RIDER_ROWS_METRIC,
            "fused_distinct_rider_rows"
        );

        let single_batch = single.finish_final().expect("finish single");
        let single_map = collect_acceptance_results(&single_batch);
        assert_eq!(single_map.len(), 2);
        // (a, 2, 100, 4, 25.0) + COUNT(val)=4, MIN=10, MAX=40
        assert_eq!(single_map.get("a"), Some(&(2, 100, 4, 25.0, 4, 10, 40)));
        // (b, 0, 5, 1, 5.0) + COUNT(val)=1, MIN=5, MAX=5
        assert_eq!(single_map.get("b"), Some(&(0, 5, 1, 5.0, 1, 5, 5)));
        assert_eq!(pool.reserved(), 0, "Single mode releases all reservations");

        // 2. Partial -> Final execution across two independent partial workers.
        let mut p1 = FusedDistinctAggregator::new(
            make_acceptance_spec(AggregateOutputMode::Partial),
            Arc::clone(&pool),
            None,
        );
        p1.ingest_batch(&batch1).expect("partial 1 ingest");
        let state1 = p1.finish_partial().expect("partial 1 finish");

        let mut p2 = FusedDistinctAggregator::new(
            make_acceptance_spec(AggregateOutputMode::Partial),
            Arc::clone(&pool),
            None,
        );
        p2.ingest_batch(&batch2).expect("partial 2 ingest");
        let state2 = p2.finish_partial().expect("partial 2 finish");

        let mut final_agg = FusedDistinctAggregator::new(
            make_acceptance_spec(AggregateOutputMode::Final),
            Arc::clone(&pool),
            None,
        );
        final_agg.merge_partial(state1).expect("merge partial 1");
        final_agg.merge_partial(state2).expect("merge partial 2");
        let final_batch = final_agg.finish_final().expect("finish final");
        let final_map = collect_acceptance_results(&final_batch);

        assert_eq!(final_map.len(), 2);
        assert_eq!(final_map.get("a"), Some(&(2, 100, 4, 25.0, 4, 10, 40)));
        assert_eq!(final_map.get("b"), Some(&(0, 5, 1, 5.0, 1, 5, 5)));
        assert_eq!(
            pool.reserved(),
            0,
            "Partial -> Final releases all reservations"
        );
    }

    #[test]
    fn dictionary_encoded_distinct_and_group_keys() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let dict_dt = DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8));
        assert_eq!(
            DistinctValKind::from_data_type(&dict_dt),
            Some(DistinctValKind::Bytes)
        );

        let schema = Arc::new(Schema::new(vec![
            Field::new("grp", dict_dt.clone(), true),
            Field::new("key", dict_dt.clone(), true),
            Field::new("val", DataType::Int64, true),
        ]));

        // Batch 1 dictionary: grp values ["a", "b"], key values ["x", "y"] -> "x" is code 0.
        let b1 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(
                    DictionaryArray::<Int32Type>::try_new(
                        Int32Array::from(vec![Some(0), Some(0)]),
                        Arc::new(StringArray::from(vec!["a", "b"])),
                    )
                    .expect("dict grp1"),
                ),
                Arc::new(
                    DictionaryArray::<Int32Type>::try_new(
                        Int32Array::from(vec![Some(0), Some(0)]),
                        Arc::new(StringArray::from(vec!["x", "y"])),
                    )
                    .expect("dict key1"),
                ),
                Arc::new(Int64Array::from(vec![Some(10), Some(20)])),
            ],
        )
        .expect("b1");

        // Batch 2 dictionary has REVERSED codes: grp ["b", "a"], key ["y", "x"] -> "x" is code 1!
        let b2 = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(
                    DictionaryArray::<Int32Type>::try_new(
                        Int32Array::from(vec![Some(1), Some(1), Some(0)]),
                        Arc::new(StringArray::from(vec!["b", "a"])),
                    )
                    .expect("dict grp2"),
                ),
                Arc::new(
                    DictionaryArray::<Int32Type>::try_new(
                        Int32Array::from(vec![Some(0), None, None]),
                        Arc::new(StringArray::from(vec!["y", "x"])),
                    )
                    .expect("dict key2"),
                ),
                Arc::new(Int64Array::from(vec![Some(30), Some(40), Some(5)])),
            ],
        )
        .expect("b2");

        let spec = FusedDistinctSpec {
            group_col: Some((0, dict_dt.clone())),
            distincts: vec![DistinctColSpec {
                col_idx: 1,
                data_type: dict_dt,
                val_kind: DistinctValKind::Bytes,
            }],
            riders: vec![
                RiderColSpec {
                    col_idx: Some(2),
                    kind: RiderKind::Sum {
                        input_type: DataType::Int64,
                        output_type: DataType::Int64,
                    },
                },
                RiderColSpec {
                    col_idx: None,
                    kind: RiderKind::CountStar,
                },
                RiderColSpec {
                    col_idx: Some(2),
                    kind: RiderKind::Avg {
                        input_type: DataType::Int64,
                    },
                },
            ],
            output_mode: AggregateOutputMode::Single,
        };

        let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
        agg.ingest_batch(&b1).expect("ingest b1");
        agg.ingest_batch(&b2).expect("ingest b2");
        let out = agg.finish_final().expect("finish");

        let grps = out
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("grp");
        let dists = out
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("dist");
        let sums = out
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum");
        let cnts = out
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");
        let avgs = out
            .column(4)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("avg");

        let mut results = HashMap::new();
        for r in 0..out.num_rows() {
            results.insert(
                grps.value(r).to_owned(),
                (dists.value(r), sums.value(r), cnts.value(r), avgs.value(r)),
            );
        }
        assert_eq!(results.get("a"), Some(&(2, 100, 4, 25.0)));
        assert_eq!(results.get("b"), Some(&(0, 5, 1, 5.0)));
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn multiple_distinct_domains_do_not_interfere() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let schema = Arc::new(Schema::new(vec![
            Field::new("grp", DataType::Utf8, true),
            Field::new("k_str", DataType::Utf8, true),
            Field::new("k_int", DataType::Int64, true),
            Field::new("val", DataType::Int64, true),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(StringArray::from(vec![Some("a"), Some("a"), Some("a")])),
                Arc::new(StringArray::from(vec![Some("x"), None, Some("x")])),
                Arc::new(Int64Array::from(vec![Some(1), Some(2), Some(3)])),
                Arc::new(Int64Array::from(vec![Some(10), Some(20), Some(30)])),
            ],
        )
        .expect("batch");

        let spec = FusedDistinctSpec {
            group_col: Some((0, DataType::Utf8)),
            distincts: vec![
                DistinctColSpec {
                    col_idx: 1,
                    data_type: DataType::Utf8,
                    val_kind: DistinctValKind::Bytes,
                },
                DistinctColSpec {
                    col_idx: 2,
                    data_type: DataType::Int64,
                    val_kind: DistinctValKind::I64,
                },
            ],
            riders: vec![RiderColSpec {
                col_idx: Some(3),
                kind: RiderKind::Sum {
                    input_type: DataType::Int64,
                    output_type: DataType::Int64,
                },
            }],
            output_mode: AggregateOutputMode::Single,
        };

        let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
        agg.ingest_batch(&batch).expect("ingest");
        let out = agg.finish_final().expect("finish");

        assert_eq!(out.num_rows(), 1);
        let d_str = out
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("d_str")
            .value(0);
        let d_int = out
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("d_int")
            .value(0);
        let sum = out
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum")
            .value(0);

        assert_eq!(d_str, 1, "k_str has 1 distinct non-null value ('x')");
        assert_eq!(d_int, 3, "k_int has 3 distinct non-null values (1, 2, 3)");
        assert_eq!(sum, 60, "SUM(val) sees all 3 rows");
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn distinct_oom_returns_error_and_releases_reservations() {
        // Tiny 128-byte pool forces OOM on ingest and must release all bytes on drop.
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
        let (batch1, _) = make_acceptance_batches();

        {
            let mut agg = FusedDistinctAggregator::new(
                make_acceptance_spec(AggregateOutputMode::Single),
                Arc::clone(&pool),
                None,
            );
            let err = agg
                .ingest_batch(&batch1)
                .expect_err("128-byte pool must reject ingest");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
        }
        assert_eq!(
            pool.reserved(),
            0,
            "all reservations must be released to 0 after OOM and drop"
        );
    }

    #[test]
    fn global_count_distinct_and_riders_single_and_partial_final() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int64, true),
            Field::new("v", DataType::Int64, true),
        ]));
        let batch1 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![Some(1)])),
                Arc::new(Int64Array::from(vec![Some(10)])),
            ],
        )
        .expect("batch1");
        let batch2 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![Some(2)])),
                Arc::new(Int64Array::from(vec![Some(20)])),
            ],
        )
        .expect("batch2");
        let combined = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![Some(1), Some(2)])),
                Arc::new(Int64Array::from(vec![Some(10), Some(20)])),
            ],
        )
        .expect("combined");

        let make_spec = |mode| FusedDistinctSpec {
            group_col: None,
            distincts: vec![DistinctColSpec {
                col_idx: 0,
                data_type: DataType::Int64,
                val_kind: DistinctValKind::I64,
            }],
            riders: vec![
                RiderColSpec {
                    col_idx: Some(1),
                    kind: RiderKind::Sum {
                        input_type: DataType::Int64,
                        output_type: DataType::Int64,
                    },
                },
                RiderColSpec {
                    col_idx: None,
                    kind: RiderKind::CountStar,
                },
            ],
            output_mode: mode,
        };

        // 1. Single mode over (1, 10), (2, 20) -> single global row (2, 30, 2).
        let mut single = FusedDistinctAggregator::new(
            make_spec(AggregateOutputMode::Single),
            Arc::clone(&pool),
            None,
        );
        single.ingest_batch(&combined).expect("single ingest");
        let single_out = single.finish_final().expect("single finish");
        assert_eq!(
            single_out.num_rows(),
            1,
            "global must emit 1 consolidated row"
        );
        assert_eq!(
            single_out
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("count distinct")
                .value(0),
            2
        );
        assert_eq!(
            single_out
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sum")
                .value(0),
            30
        );
        assert_eq!(
            single_out
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("count star")
                .value(0),
            2
        );
        assert_eq!(pool.reserved(), 0);

        // 2. Partial -> Final mode across two partial workers.
        let mut p1 = FusedDistinctAggregator::new(
            make_spec(AggregateOutputMode::Partial),
            Arc::clone(&pool),
            None,
        );
        p1.ingest_batch(&batch1).expect("p1 ingest");
        let s1 = p1.finish_partial().expect("p1 finish");
        assert_eq!(s1.groups.len(), 1);

        let mut p2 = FusedDistinctAggregator::new(
            make_spec(AggregateOutputMode::Partial),
            Arc::clone(&pool),
            None,
        );
        p2.ingest_batch(&batch2).expect("p2 ingest");
        let s2 = p2.finish_partial().expect("p2 finish");
        assert_eq!(s2.groups.len(), 1);

        let mut final_agg = FusedDistinctAggregator::new(
            make_spec(AggregateOutputMode::Final),
            Arc::clone(&pool),
            None,
        );
        final_agg.merge_partial(s1).expect("merge s1");
        final_agg.merge_partial(s2).expect("merge s2");
        let final_out = final_agg.finish_final().expect("final finish");
        assert_eq!(
            final_out.num_rows(),
            1,
            "global Partial->Final must emit 1 consolidated row"
        );
        assert_eq!(
            final_out
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("count distinct")
                .value(0),
            2
        );
        assert_eq!(
            final_out
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sum")
                .value(0),
            30
        );
        assert_eq!(
            final_out
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("count star")
                .value(0),
            2
        );
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn minmax_riders_emit_exact_admitted_arrow_types() {
        use arrow::array::{
            Date32Array, Date64Array, Float32Array, Int8Array, Int16Array,
            TimestampMicrosecondArray, UInt8Array, UInt16Array, UInt32Array,
        };
        use arrow::datatypes::TimeUnit;

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let ts_dt = DataType::Timestamp(TimeUnit::Microsecond, Some(Arc::from("UTC")));
        let schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int32, true),
            Field::new("c_i8", DataType::Int8, true),
            Field::new("c_i16", DataType::Int16, true),
            Field::new("c_i32", DataType::Int32, true),
            Field::new("c_u8", DataType::UInt8, true),
            Field::new("c_u16", DataType::UInt16, true),
            Field::new("c_u32", DataType::UInt32, true),
            Field::new("c_f32", DataType::Float32, true),
            Field::new("c_d32", DataType::Date32, true),
            Field::new("c_d64", DataType::Date64, true),
            Field::new("c_ts", ts_dt.clone(), true),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int32Array::from(vec![Some(1), Some(2)])),
                Arc::new(Int8Array::from(vec![Some(-5_i8), Some(7_i8)])),
                Arc::new(Int16Array::from(vec![Some(-100_i16), Some(200_i16)])),
                Arc::new(Int32Array::from(vec![Some(-1000_i32), Some(2000_i32)])),
                Arc::new(UInt8Array::from(vec![Some(3_u8), Some(9_u8)])),
                Arc::new(UInt16Array::from(vec![Some(30_u16), Some(90_u16)])),
                Arc::new(UInt32Array::from(vec![Some(300_u32), Some(900_u32)])),
                Arc::new(Float32Array::from(vec![Some(1.5_f32), Some(4.25_f32)])),
                Arc::new(Date32Array::from(vec![Some(19_000), Some(19_500)])),
                Arc::new(Date64Array::from(vec![Some(1_000_000), Some(2_000_000)])),
                Arc::new(
                    TimestampMicrosecondArray::from(vec![Some(100_i64), Some(500_i64)])
                        .with_timezone("UTC"),
                ),
            ],
        )
        .expect("batch");

        let spec = FusedDistinctSpec {
            group_col: None,
            distincts: vec![DistinctColSpec {
                col_idx: 0,
                data_type: DataType::Int32,
                val_kind: DistinctValKind::I32,
            }],
            riders: vec![
                RiderColSpec {
                    col_idx: Some(1),
                    kind: RiderKind::Min {
                        data_type: DataType::Int8,
                    },
                },
                RiderColSpec {
                    col_idx: Some(2),
                    kind: RiderKind::Max {
                        data_type: DataType::Int16,
                    },
                },
                RiderColSpec {
                    col_idx: Some(3),
                    kind: RiderKind::Min {
                        data_type: DataType::Int32,
                    },
                },
                RiderColSpec {
                    col_idx: Some(4),
                    kind: RiderKind::Min {
                        data_type: DataType::UInt8,
                    },
                },
                RiderColSpec {
                    col_idx: Some(5),
                    kind: RiderKind::Max {
                        data_type: DataType::UInt16,
                    },
                },
                RiderColSpec {
                    col_idx: Some(6),
                    kind: RiderKind::Max {
                        data_type: DataType::UInt32,
                    },
                },
                RiderColSpec {
                    col_idx: Some(7),
                    kind: RiderKind::Min {
                        data_type: DataType::Float32,
                    },
                },
                RiderColSpec {
                    col_idx: Some(8),
                    kind: RiderKind::Max {
                        data_type: DataType::Date32,
                    },
                },
                RiderColSpec {
                    col_idx: Some(9),
                    kind: RiderKind::Min {
                        data_type: DataType::Date64,
                    },
                },
                RiderColSpec {
                    col_idx: Some(10),
                    kind: RiderKind::Max {
                        data_type: ts_dt.clone(),
                    },
                },
            ],
            output_mode: AggregateOutputMode::Single,
        };

        let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
        agg.ingest_batch(&batch).expect("ingest");
        let out = agg.finish_final().expect("finish");

        assert_eq!(out.num_rows(), 1);
        assert_eq!(out.column(1).data_type(), &DataType::Int8);
        assert_eq!(
            out.column(1)
                .as_any()
                .downcast_ref::<Int8Array>()
                .expect("i8")
                .value(0),
            -5
        );
        assert_eq!(out.column(2).data_type(), &DataType::Int16);
        assert_eq!(
            out.column(2)
                .as_any()
                .downcast_ref::<Int16Array>()
                .expect("i16")
                .value(0),
            200
        );
        assert_eq!(out.column(3).data_type(), &DataType::Int32);
        assert_eq!(
            out.column(3)
                .as_any()
                .downcast_ref::<Int32Array>()
                .expect("i32")
                .value(0),
            -1000
        );
        assert_eq!(out.column(4).data_type(), &DataType::UInt8);
        assert_eq!(
            out.column(4)
                .as_any()
                .downcast_ref::<UInt8Array>()
                .expect("u8")
                .value(0),
            3
        );
        assert_eq!(out.column(5).data_type(), &DataType::UInt16);
        assert_eq!(
            out.column(5)
                .as_any()
                .downcast_ref::<UInt16Array>()
                .expect("u16")
                .value(0),
            90
        );
        assert_eq!(out.column(6).data_type(), &DataType::UInt32);
        assert_eq!(
            out.column(6)
                .as_any()
                .downcast_ref::<UInt32Array>()
                .expect("u32")
                .value(0),
            900
        );
        assert_eq!(out.column(7).data_type(), &DataType::Float32);
        assert_eq!(
            out.column(7)
                .as_any()
                .downcast_ref::<Float32Array>()
                .expect("f32")
                .value(0),
            1.5_f32
        );
        assert_eq!(out.column(8).data_type(), &DataType::Date32);
        assert_eq!(
            out.column(8)
                .as_any()
                .downcast_ref::<Date32Array>()
                .expect("d32")
                .value(0),
            19_500
        );
        assert_eq!(out.column(9).data_type(), &DataType::Date64);
        assert_eq!(
            out.column(9)
                .as_any()
                .downcast_ref::<Date64Array>()
                .expect("d64")
                .value(0),
            1_000_000
        );
        assert_eq!(out.column(10).data_type(), &ts_dt);
        assert_eq!(
            out.column(10)
                .as_any()
                .downcast_ref::<TimestampMicrosecondArray>()
                .expect("ts")
                .value(0),
            500
        );
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn partial_distinct_lists_preserve_exact_admitted_arrow_types() {
        use arrow::array::{
            BinaryViewArray, Date32Array, Int8Array, LargeBinaryArray, LargeStringArray,
            StringViewArray, TimestampNanosecondArray, UInt16Array, UInt32Array,
        };
        use arrow::datatypes::TimeUnit;

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let ts_dt = DataType::Timestamp(TimeUnit::Nanosecond, Some(Arc::from("UTC")));
        let schema = Arc::new(Schema::new(vec![
            Field::new("c_i8", DataType::Int8, true),
            Field::new("c_u16", DataType::UInt16, true),
            Field::new("c_u32", DataType::UInt32, true),
            Field::new("c_d32", DataType::Date32, true),
            Field::new("c_ts", ts_dt.clone(), true),
            Field::new("c_sv", DataType::Utf8View, true),
            Field::new("c_ls", DataType::LargeUtf8, true),
            Field::new("c_bv", DataType::BinaryView, true),
            Field::new("c_lb", DataType::LargeBinary, true),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int8Array::from(vec![Some(1_i8), Some(2_i8)])),
                Arc::new(UInt16Array::from(vec![Some(10_u16), Some(10_u16)])),
                Arc::new(UInt32Array::from(vec![Some(100_u32), Some(200_u32)])),
                Arc::new(Date32Array::from(vec![Some(19_000), Some(19_001)])),
                Arc::new(
                    TimestampNanosecondArray::from(vec![Some(10_i64), Some(20_i64)])
                        .with_timezone("UTC"),
                ),
                Arc::new(StringViewArray::from(vec![Some("a"), Some("b")])),
                Arc::new(LargeStringArray::from(vec![Some("x"), Some("y")])),
                Arc::new(BinaryViewArray::from(vec![
                    Some(b"b1".as_slice()),
                    Some(b"b2".as_slice()),
                ])),
                Arc::new(LargeBinaryArray::from(vec![
                    Some(b"l1".as_slice()),
                    Some(b"l2".as_slice()),
                ])),
            ],
        )
        .expect("batch");

        let expected_item_types = vec![
            DataType::Int8,
            DataType::UInt16,
            DataType::UInt32,
            DataType::Date32,
            ts_dt,
            DataType::Utf8View,
            DataType::LargeUtf8,
            DataType::BinaryView,
            DataType::LargeBinary,
        ];
        let distincts = expected_item_types
            .iter()
            .enumerate()
            .map(|(col_idx, dt)| DistinctColSpec {
                col_idx,
                data_type: dt.clone(),
                val_kind: DistinctValKind::from_data_type(dt).expect("admitted"),
            })
            .collect();

        let spec = FusedDistinctSpec {
            group_col: None,
            distincts,
            riders: vec![RiderColSpec {
                col_idx: None,
                kind: RiderKind::CountStar,
            }],
            output_mode: AggregateOutputMode::Partial,
        };

        let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
        agg.ingest_batch(&batch).expect("ingest");
        let partial_batch = agg.finish_partial_batch().expect("finish partial batch");

        assert_eq!(partial_batch.num_rows(), 1);
        for (i, expected_dt) in expected_item_types.iter().enumerate() {
            let DataType::List(field) = partial_batch.column(i).data_type() else {
                panic!(
                    "expected List column at {i}, got {:?}",
                    partial_batch.column(i).data_type()
                );
            };
            assert_eq!(
                field.data_type(),
                expected_dt,
                "partial distinct list {i} must preserve exact admitted element DataType"
            );
        }
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn merged_output_retains_reservation_until_dropped() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let (batch1, batch2) = make_acceptance_batches();

        let mut agg = FusedDistinctAggregator::new(
            make_acceptance_spec(AggregateOutputMode::Single),
            Arc::clone(&pool),
            None,
        );
        agg.ingest_batch(&batch1).expect("ingest batch1");
        agg.ingest_batch(&batch2).expect("ingest batch2");
        assert!(
            pool.reserved() > 0,
            "ingest state must hold a live reservation"
        );

        let output = agg
            .run_merge(AggregateOutputMode::Single)
            .expect("run_merge");
        assert!(
            !output.groups.is_empty() && pool.reserved() > 0,
            "returned groups and arena must retain their memory reservation until dropped"
        );
        drop(output);
        assert_eq!(
            pool.reserved(),
            0,
            "dropping RetainedMergeOutput releases all reservations"
        );
    }
}
