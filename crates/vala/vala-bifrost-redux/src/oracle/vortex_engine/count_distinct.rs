//! Unified `COUNT(DISTINCT col)` engine over `i32`, `i64`, and [`GermanStr`].
//!
//! Supports both:
//! - **Global `COUNT(DISTINCT col)`** (`K = ()`): partitions distinct values
//!   across [`DISTINCT_PARTITIONS`] radix partitions and deduplicates each with
//!   adaptive 64-way L2 sub-buckets.
//! - **Grouped `GROUP BY g, COUNT(DISTINCT col)`** (with any [`GroupKey`] `K`,
//!   standalone or mixed with `SUM`/`COUNT`/`AVG`): partitions `(g, val)` pairs
//!   by `hash(g) & (DISTINCT_PARTITIONS - 1)` so every pair lands in the exact
//!   same merge partition as group `g`'s non-distinct accumulators, and
//!   supports merge sub-bucketing by
//!   `(hash(g) >> DISTINCT_PARTITIONS.trailing_zeros()) & sb_mask` for
//!   high-cardinality partitions.
//!
//! SQL semantics enforced by construction:
//! - `NULL` values are excluded before entering the dedup stream (groups with
//!   only `NULL` distinct inputs still appear in the group table with count `0`).
//! - Non-null empty strings `""` are included and counted as a distinct value.
//! - 1-register consecutive-run dedup runs on the isolated distinct stream
//!   without ever affecting co-occurring `SUM`/`COUNT`/`AVG` accumulators.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use arrow::datatypes::DataType;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::physical_expr_common::binary_view_map::{FlatTagTable, prefetch_slice_element};
use vortex::dtype::PType;

use super::agg_state::RowSelection;
use super::german_str::{
    GermanStr, HashedGermanStr, StrArena, StrOutputDecoder, StrStore, mix_u64, table_hash,
};
use super::ingest::SegmentWorkBufs;
use super::key_layout::{GroupKey, is_str_or_bin_type, redecode_hashed_german_str};
use super::memory::{IngestReservationPool, ScatterAccounting, TrackedReservation};
use super::partitions::RadixSplitSpec;
use super::vector::{
    DecodedSegment, VortexColumn, WorkerScratch, resolve_i64_segment, resolve_str_segment,
    visit_dict_codes,
};

/// Number of ingest radix partitions (matching `partitions::NUM_PARTITIONS`).
pub(crate) const DISTINCT_PARTITIONS: usize = 32;

/// Fixed block capacity for zero-realloc Phase 1 chunked distinct streams.
const DISTINCT_BLOCK_CAP: usize = 8_192;

/// Number of entries in each worker's L1/L2-resident direct-mapped `(K, V)`
/// deduplication filter (power of two).
const DISTINCT_FILTER_SIZE: usize = 4_096;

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

/// Maximum worker threads used for parallel 64-sub-bucket distinct dedup.
const DISTINCT_PARALLEL_MAX_THREADS: usize = 8;

/// Compact native distinct value trait eliminating enum tag padding in ingest
/// and merge buffers (`i32`: 4 B, `i64`: 8 B, `GermanStr`: 16 B).
pub(crate) trait DistinctValue: Copy + Send + Sync + 'static {
    /// Whether deduplication tables should store a side `u64` hash for `Self`.
    ///
    /// `false` for fixed-width integers (`i32`, `i64`) whose hash is a 3-cycle
    /// `mix_u64`; `true` for variable-length [`HashedGermanStr`].
    const STORES_HASH: bool = false;

    /// Zero/placeholder value used to initialize stack SWWC staging and
    /// direct-mapped dedup filter slots without `unsafe`.
    const ZERO: Self;

    /// Computes the 64-bit hash of `self` consistently with `hasher`.
    fn hash_val(self, store: &StrStore<'_>, hasher: &LocalByteHasher) -> u64;

    /// Computes a fast 64-bit hash of `self` for indexing the worker-local
    /// direct-mapped dedup filter without touching string storage.
    fn filter_hash(self, precomputed_hash: u64) -> u64;

    /// Returns `true` when `self` and `other` represent the same distinct value.
    fn eq_val(self, other: Self, store: &StrStore<'_>) -> bool;

    /// Tags any arena-backed [`GermanStr`] with `worker_idx`.
    fn tag_arena_id(self, worker_idx: u16) -> Self;
}

impl DistinctValue for i32 {
    const ZERO: Self = 0;

    #[inline]
    fn hash_val(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        mix_u64(u64::from(self.cast_unsigned()))
    }
    #[inline]
    fn filter_hash(self, _precomputed_hash: u64) -> u64 {
        mix_u64(u64::from(self.cast_unsigned()))
    }
    #[inline]
    fn eq_val(self, other: Self, _store: &StrStore<'_>) -> bool {
        self == other
    }
    #[inline]
    fn tag_arena_id(self, _worker_idx: u16) -> Self {
        self
    }
}

impl DistinctValue for i64 {
    const ZERO: Self = 0;

    #[inline]
    fn hash_val(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        mix_u64(self.cast_unsigned())
    }
    #[inline]
    fn filter_hash(self, _precomputed_hash: u64) -> u64 {
        mix_u64(self.cast_unsigned())
    }
    #[inline]
    fn eq_val(self, other: Self, _store: &StrStore<'_>) -> bool {
        self == other
    }
    #[inline]
    fn tag_arena_id(self, _worker_idx: u16) -> Self {
        self
    }
}

impl DistinctValue for HashedGermanStr {
    const STORES_HASH: bool = false;
    const ZERO: Self = Self {
        str: GermanStr::NULL,
        hash: 0,
    };

    #[inline]
    fn hash_val(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        self.hash
    }
    #[inline]
    fn filter_hash(self, _precomputed_hash: u64) -> u64 {
        self.hash
    }
    #[inline]
    fn eq_val(self, other: Self, store: &StrStore<'_>) -> bool {
        self.hash == other.hash && store.eq(self.str, other.str)
    }
    #[inline]
    fn tag_arena_id(self, worker_idx: u16) -> Self {
        self.with_arena_id(worker_idx)
    }
}

/// Physical value representation for a `COUNT(DISTINCT col)` input column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DistinctValKind {
    /// 32-bit signed integer (`Int8`, `Int16`, `Int32`, `UInt8`, `UInt16`, `Date32`).
    I32,
    /// 64-bit signed/unsigned integer (`Int64`, `UInt32`, `UInt64`, `Date64`, `Timestamp`).
    I64,
    /// String or binary value represented as [`GermanStr`].
    Str,
}

impl DistinctValKind {
    /// Maps an Arrow [`DataType`] to a [`DistinctValKind`], or `None` if unsupported.
    pub(crate) fn from_data_type(dt: &DataType) -> Option<Self> {
        if is_str_or_bin_type(dt) {
            return Some(Self::Str);
        }
        match dt {
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::UInt8
            | DataType::UInt16
            | DataType::Date32 => Some(Self::I32),
            DataType::Int64
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Date64
            | DataType::Timestamp(_, _) => Some(Self::I64),
            _ => None,
        }
    }
}

/// One entry in a worker's 4,096-slot direct-mapped `(K, V)` dedup filter.
///
/// Overwriting a slot never requires eviction: the displaced pair was already
/// scattered on its first insertion, so this cache only filters repeat pairs
/// in L1/L2 before touching radix scatter buffers.
#[derive(Clone, Copy)]
struct DedupFilterSlot<K, V> {
    /// `true` once this slot holds a previously scattered `(key, val)` pair.
    occupied: bool,
    /// Cached group key.
    key: K,
    /// Cached distinct value.
    val: V,
}

/// Stack-resident 32-way software write-combining (SWWC) staging buffer for
/// [`DistinctWorkerStream`], flushing [`DISTINCT_SWWC_BURST`]-entry bursts per
/// radix partition to reduce write-stream TLB/cacheline thrashing.
pub(crate) struct DistinctSwwcStage<K: GroupKey, V: DistinctValue> {
    /// Per-partition staged `(K, V)` pairs (`32 × 4`).
    buf: [[(K, V); DISTINCT_SWWC_BURST]; DISTINCT_PARTITIONS],
    /// Number of staged entries in each partition (`0..DISTINCT_SWWC_BURST`).
    lens: [u8; DISTINCT_PARTITIONS],
}

impl<K: GroupKey, V: DistinctValue> DistinctSwwcStage<K, V> {
    /// Creates an empty stack-resident [`DistinctSwwcStage`].
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            buf: [[(K::ZERO, V::ZERO); DISTINCT_SWWC_BURST]; DISTINCT_PARTITIONS],
            lens: [0; DISTINCT_PARTITIONS],
        }
    }

    /// Deduplicates `(group_key, val)` against `stream`'s 1-register RLE cache
    /// and 4,096-entry direct-mapped filter, staging surviving pairs into the
    /// partition's SWWC slot and flushing full [`DISTINCT_SWWC_BURST`] bursts
    /// into `stream`.
    #[inline]
    pub(crate) fn push(
        &mut self,
        group_key: K,
        group_hash: u64,
        val: V,
        val_hash: u64,
        store: &StrStore<'_>,
        stream: &mut DistinctWorkerStream<K, V>,
    ) {
        if let Some((lk, lv)) = stream.last
            && lk.eq_key(group_key, store)
            && lv.eq_val(val, store)
        {
            return;
        }
        stream.last = Some((group_key, val));
        let vh = val.filter_hash(val_hash);
        let pair_hash = if stream.is_global {
            vh
        } else {
            group_hash ^ vh.rotate_left(17)
        };
        let filter = stream.ensure_filter();
        let fidx = usize::try_from(pair_hash & ((DISTINCT_FILTER_SIZE - 1) as u64))
            .expect("filter index fits in usize");
        let slot = &mut filter[fidx];
        if slot.occupied && slot.key.eq_key(group_key, store) && slot.val.eq_val(val, store) {
            return;
        }
        *slot = DedupFilterSlot {
            occupied: true,
            key: group_key,
            val,
        };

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

/// One Phase 1 worker's isolated `COUNT(DISTINCT)` stream for a single aggregate
/// and concrete compact value type `V`, using a 4,096-entry direct-mapped
/// `(K, V)` dedup filter, stack-resident SWWC staging, and fixed-capacity
/// 8,192-entry blocks for zero doubling reallocations.
pub(crate) struct DistinctWorkerStream<K: GroupKey, V: DistinctValue> {
    /// Whether this stream is for a global (`Empty` key) `COUNT(DISTINCT)`.
    is_global: bool,
    /// 1-register consecutive-run deduplication register.
    last: Option<(K, V)>,
    /// Lazily allocated 4,096-entry direct-mapped `(K, V)` dedup filter.
    dedup_filter: Vec<DedupFilterSlot<K, V>>,
    /// Completed fixed-capacity blocks per distinct partition.
    completed_parts: [Vec<Vec<(K, V)>>; DISTINCT_PARTITIONS],
    /// Active fixed-capacity block per distinct partition (lazily allocated on first push).
    active_parts: [Vec<(K, V)>; DISTINCT_PARTITIONS],
}

impl<K: GroupKey, V: DistinctValue> DistinctWorkerStream<K, V> {
    /// Creates an empty isolated distinct stream.
    #[must_use]
    pub(crate) fn new(is_global: bool) -> Self {
        Self {
            is_global,
            last: None,
            dedup_filter: Vec::new(),
            completed_parts: std::array::from_fn(|_| Vec::new()),
            active_parts: std::array::from_fn(|_| Vec::new()),
        }
    }

    /// Lazily allocates and returns the 4,096-entry direct-mapped dedup filter.
    #[inline]
    fn ensure_filter(&mut self) -> &mut [DedupFilterSlot<K, V>] {
        if self.dedup_filter.is_empty() {
            self.dedup_filter.resize(
                DISTINCT_FILTER_SIZE,
                DedupFilterSlot {
                    occupied: false,
                    key: K::ZERO,
                    val: V::ZERO,
                },
            );
        }
        &mut self.dedup_filter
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

    /// Releases the worker-local dedup filter and 1-register RLE cache (called
    /// before compressed-string redecoding and at end of worker ingest).
    pub(crate) fn clear_dedup_cache(&mut self) {
        self.last = None;
        self.dedup_filter = Vec::new();
    }

    /// Returns total heap bytes reserved across all `DISTINCT_PARTITIONS`
    /// partition block lists and the worker-local dedup filter.
    pub(crate) fn allocated_bytes(&self) -> usize {
        let completed: usize = self
            .completed_parts
            .iter()
            .flat_map(|blocks| blocks.iter())
            .map(|b| b.capacity() * size_of::<(K, V)>())
            .sum();
        let active: usize = self
            .active_parts
            .iter()
            .map(|b| b.capacity() * size_of::<(K, V)>())
            .sum();
        let filter = self.dedup_filter.capacity() * size_of::<DedupFilterSlot<K, V>>();
        completed.saturating_add(active).saturating_add(filter)
    }

    /// Tags all arena-backed [`GermanStr`]s in all `DISTINCT_PARTITIONS`
    /// partitions with `worker_idx` and returns the partition block lists for
    /// merge handoff.
    pub(crate) fn finish(mut self, worker_idx: u16) -> [Vec<Vec<(K, V)>>; DISTINCT_PARTITIONS] {
        for (p, mut active) in self.active_parts.into_iter().enumerate() {
            for block in &mut self.completed_parts[p] {
                for (k, v) in block.iter_mut() {
                    *k = k.tag_arena_id(worker_idx);
                    *v = v.tag_arena_id(worker_idx);
                }
            }
            if !active.is_empty() {
                for (k, v) in &mut active {
                    *k = k.tag_arena_id(worker_idx);
                    *v = v.tag_arena_id(worker_idx);
                }
                self.completed_parts[p].push(active);
            }
        }
        self.completed_parts
    }
}

/// Re-decodes compressed `OnPair` [`GermanStr`] group keys inside a numeric
/// [`DistinctWorkerStream`], lazily allocating `kept` only when a pair changes
/// its skew-free `pair_hash` partition.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if `OnPair` decompression fails.
fn redecode_grouped_stream<K: GroupKey, V: DistinctValue>(
    stream: &mut DistinctWorkerStream<K, V>,
    store: &StrStore<'_>,
    decoder: &mut StrOutputDecoder,
    arena: &mut StrArena,
    arena_id: u16,
    hasher: &LocalByteHasher,
) -> DataFusionResult<()> {
    stream.clear_dedup_cache();
    let mut moved: [Vec<(K, V)>; DISTINCT_PARTITIONS] = std::array::from_fn(|_| Vec::new());
    let mut redecode_block = |p: usize, block: &mut Vec<(K, V)>| -> DataFusionResult<()> {
        if block.is_empty() {
            return Ok(());
        }
        let mut any_moved = false;
        let mut kept: Vec<(K, V)> = Vec::new();
        for i in 0..block.len() {
            let (k, v) = block[i];
            let (new_k, new_h, changed) =
                k.redecode_compressed(store, decoder, arena, arena_id, hasher)?;
            let dst_p = if changed {
                usize::try_from(new_h & ((DISTINCT_PARTITIONS - 1) as u64))
                    .expect("partition index fits in usize")
            } else {
                p
            };
            if dst_p != p {
                if !any_moved {
                    kept.reserve(block.len());
                    kept.extend_from_slice(&block[..i]);
                    any_moved = true;
                }
                moved[dst_p].push((new_k, v));
            } else if any_moved {
                kept.push((new_k, v));
            } else if changed {
                block[i] = (new_k, v);
            }
        }
        if any_moved {
            *block = kept;
        }
        Ok(())
    };
    for (p, blocks) in stream.completed_parts.iter_mut().enumerate() {
        for block in blocks.iter_mut() {
            redecode_block(p, block)?;
        }
    }
    for (p, active) in stream.active_parts.iter_mut().enumerate() {
        redecode_block(p, active)?;
    }
    for (dst_p, vec) in moved.into_iter().enumerate() {
        if !vec.is_empty() {
            stream.completed_parts[dst_p].push(vec);
        }
    }
    Ok(())
}

/// Typed wrapper over [`DistinctWorkerStream`] for one `COUNT(DISTINCT)` aggregate.
pub(crate) enum DistinctStreamAny<K: GroupKey> {
    /// 32-bit integer distinct stream.
    I32 {
        /// Aggregate index in `VortexAggregateExec::aggs`.
        agg_idx: usize,
        /// Projected input column index.
        proj_col: usize,
        /// Compact `(K, i32)` worker stream.
        stream: DistinctWorkerStream<K, i32>,
    },
    /// 64-bit integer distinct stream.
    I64 {
        /// Aggregate index in `VortexAggregateExec::aggs`.
        agg_idx: usize,
        /// Projected input column index.
        proj_col: usize,
        /// Compact `(K, i64)` worker stream.
        stream: DistinctWorkerStream<K, i64>,
    },
    /// [`HashedGermanStr`] distinct stream (precomputed hash avoids Phase 2 re-hashing).
    Str {
        /// Aggregate index in `VortexAggregateExec::aggs`.
        agg_idx: usize,
        /// Projected input column index.
        proj_col: usize,
        /// Compact `(K, HashedGermanStr)` worker stream.
        stream: DistinctWorkerStream<K, HashedGermanStr>,
    },
}

impl<K: GroupKey> DistinctStreamAny<K> {
    /// Creates a new typed distinct stream matching `val_kind`.
    #[must_use]
    pub(crate) fn new(
        agg_idx: usize,
        proj_col: usize,
        val_kind: DistinctValKind,
        is_global: bool,
    ) -> Self {
        match val_kind {
            DistinctValKind::I32 => Self::I32 {
                agg_idx,
                proj_col,
                stream: DistinctWorkerStream::new(is_global),
            },
            DistinctValKind::I64 => Self::I64 {
                agg_idx,
                proj_col,
                stream: DistinctWorkerStream::new(is_global),
            },
            DistinctValKind::Str => Self::Str {
                agg_idx,
                proj_col,
                stream: DistinctWorkerStream::new(is_global),
            },
        }
    }

    /// Ingests a dense or selected slice of [`DecodedSegment`] rows for grouped
    /// `COUNT(DISTINCT)` using pre-resolved per-row `(group_key, group_hash)`
    /// pairs, hoisting `VortexColumn` and `DictValuesCache` lookup outside the
    /// row loop.
    ///
    /// Preserves the distinction between selection position `pos` (recorded into
    /// `null_positions` when present) and source segment row index
    /// `selection.row_at(pos)`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
    pub(crate) fn ingest_segment_grouped(
        &mut self,
        keys_and_hashes: &[(K, u64)],
        selection: RowSelection<'_>,
        seg: &DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        work: &mut SegmentWorkBufs,
        mut null_positions: Option<&mut Vec<usize>>,
    ) -> DataFusionResult<()> {
        if keys_and_hashes.is_empty() {
            return Ok(());
        }
        let len = seg.len;
        match self {
            Self::I32 {
                proj_col, stream, ..
            } => {
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                let mut stage = DistinctSwwcStage::<K, i32>::new();
                if let VortexColumn::Primitive {
                    array,
                    validity,
                    offset,
                    ..
                } = &seg.columns[*proj_col]
                    && validity.all_true()
                    && array.ptype() == PType::I32
                {
                    let vals = &array.as_slice::<i32>()[*offset..*offset + len];
                    match selection {
                        RowSelection::Dense => {
                            for (&(gk, gh), &v) in keys_and_hashes.iter().zip(vals.iter()) {
                                stage.push(gk, gh, v, 0, &store, stream);
                            }
                        }
                        RowSelection::Selected(rows) => {
                            for (&(gk, gh), &r) in keys_and_hashes.iter().zip(rows.iter()) {
                                stage.push(gk, gh, vals[r as usize], 0, &store, stream);
                            }
                        }
                    }
                    stage.flush(stream);
                    return Ok(());
                }
                let has_nulls = resolve_i64_segment(
                    &seg.columns[*proj_col],
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut work.i64_buf,
                    &mut work.valid_buf,
                )?;
                if has_nulls {
                    for (pos, &(gk, gh)) in keys_and_hashes.iter().enumerate() {
                        let r = selection.row_at(pos);
                        if work.valid_buf[r] != 0 {
                            let i = i32::try_from(work.i64_buf[r]).unwrap_or(0);
                            stage.push(gk, gh, i, 0, &store, stream);
                        } else if let Some(out) = null_positions.as_deref_mut() {
                            out.push(pos);
                        }
                    }
                } else {
                    for (pos, &(gk, gh)) in keys_and_hashes.iter().enumerate() {
                        let i = i32::try_from(work.i64_buf[selection.row_at(pos)]).unwrap_or(0);
                        stage.push(gk, gh, i, 0, &store, stream);
                    }
                }
                stage.flush(stream);
            }
            Self::I64 {
                proj_col, stream, ..
            } => {
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                let mut stage = DistinctSwwcStage::<K, i64>::new();
                if let VortexColumn::Primitive {
                    array,
                    validity,
                    offset,
                    ..
                } = &seg.columns[*proj_col]
                    && validity.all_true()
                    && array.ptype() == PType::I64
                {
                    let vals = &array.as_slice::<i64>()[*offset..*offset + len];
                    match selection {
                        RowSelection::Dense => {
                            for (&(gk, gh), &v) in keys_and_hashes.iter().zip(vals.iter()) {
                                stage.push(gk, gh, v, 0, &store, stream);
                            }
                        }
                        RowSelection::Selected(rows) => {
                            for (&(gk, gh), &r) in keys_and_hashes.iter().zip(rows.iter()) {
                                stage.push(gk, gh, vals[r as usize], 0, &store, stream);
                            }
                        }
                    }
                    stage.flush(stream);
                    return Ok(());
                }
                let has_nulls = resolve_i64_segment(
                    &seg.columns[*proj_col],
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut work.i64_buf,
                    &mut work.valid_buf,
                )?;
                if has_nulls {
                    for (pos, &(gk, gh)) in keys_and_hashes.iter().enumerate() {
                        let r = selection.row_at(pos);
                        if work.valid_buf[r] != 0 {
                            stage.push(gk, gh, work.i64_buf[r], 0, &store, stream);
                        } else if let Some(out) = null_positions.as_deref_mut() {
                            out.push(pos);
                        }
                    }
                } else {
                    for (pos, &(gk, gh)) in keys_and_hashes.iter().enumerate() {
                        stage.push(
                            gk,
                            gh,
                            work.i64_buf[selection.row_at(pos)],
                            0,
                            &store,
                            stream,
                        );
                    }
                }
                stage.flush(stream);
            }
            Self::Str {
                proj_col, stream, ..
            } => {
                resolve_str_segment(&seg.columns[*proj_col], len, scratch, &mut work.aux_str_buf)?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                let mut stage = DistinctSwwcStage::<K, HashedGermanStr>::new();
                for (pos, &(gk, gh)) in keys_and_hashes.iter().enumerate() {
                    let (gs, vh) = work.aux_str_buf[selection.row_at(pos)];
                    if !gs.is_null() {
                        stage.push(gk, gh, HashedGermanStr::new(gs, vh), vh, &store, stream);
                    } else if let Some(out) = null_positions.as_deref_mut() {
                        out.push(pos);
                    }
                }
                stage.flush(stream);
            }
        }
        Ok(())
    }

    /// Releases the worker-local dedup filter and consecutive-run cache.
    pub(crate) fn clear_dedup_cache(&mut self) {
        match self {
            Self::I32 { stream, .. } => stream.clear_dedup_cache(),
            Self::I64 { stream, .. } => stream.clear_dedup_cache(),
            Self::Str { stream, .. } => stream.clear_dedup_cache(),
        }
    }

    /// Returns total heap bytes reserved across all `DISTINCT_PARTITIONS` partition buffers.
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::I32 { stream, .. } => stream.allocated_bytes(),
            Self::I64 { stream, .. } => stream.allocated_bytes(),
            Self::Str { stream, .. } => stream.allocated_bytes(),
        }
    }

    /// Decodes any compressed `OnPair` [`GermanStr`] keys or values inside this
    /// worker stream into `arena` (tagged with `arena_id`) and re-routes moved
    /// entries to their true UTF-8 radix partition `0..DISTINCT_PARTITIONS`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if `OnPair` decompression fails.
    pub(crate) fn redecode_compressed(
        &mut self,
        store: &StrStore<'_>,
        decoder: &mut StrOutputDecoder,
        arena: &mut StrArena,
        arena_id: u16,
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<()> {
        match self {
            Self::I32 { stream, .. } => {
                redecode_grouped_stream(stream, store, decoder, arena, arena_id, hasher)
            }
            Self::I64 { stream, .. } => {
                redecode_grouped_stream(stream, store, decoder, arena, arena_id, hasher)
            }
            Self::Str { stream, .. } => {
                stream.clear_dedup_cache();
                let mut moved: [Vec<(K, HashedGermanStr)>; DISTINCT_PARTITIONS] =
                    std::array::from_fn(|_| Vec::new());
                let mut redecode_block = |p: usize,
                                          block: &mut Vec<(K, HashedGermanStr)>|
                 -> DataFusionResult<()> {
                    if block.is_empty() {
                        return Ok(());
                    }
                    let mut any_moved = false;
                    let mut kept: Vec<(K, HashedGermanStr)> = Vec::new();
                    for i in 0..block.len() {
                        let (k, v) = block[i];
                        let (new_k, new_h, k_changed) =
                            k.redecode_compressed(store, decoder, arena, arena_id, hasher)?;
                        let (new_v, v_changed) =
                            redecode_hashed_german_str(v, store, decoder, arena, arena_id, hasher)?;
                        let dst_p = if k_changed {
                            usize::try_from(new_h & ((DISTINCT_PARTITIONS - 1) as u64))
                                .expect("partition index fits in usize")
                        } else {
                            p
                        };
                        if dst_p != p {
                            if !any_moved {
                                kept.reserve(block.len());
                                kept.extend_from_slice(&block[..i]);
                                any_moved = true;
                            }
                            moved[dst_p].push((new_k, new_v));
                        } else if any_moved {
                            kept.push((new_k, new_v));
                        } else if k_changed || v_changed {
                            block[i] = (new_k, new_v);
                        }
                    }
                    if any_moved {
                        *block = kept;
                    }
                    Ok(())
                };
                for (p, blocks) in stream.completed_parts.iter_mut().enumerate() {
                    for block in blocks.iter_mut() {
                        redecode_block(p, block)?;
                    }
                }
                for (p, active) in stream.active_parts.iter_mut().enumerate() {
                    redecode_block(p, active)?;
                }
                for (dst_p, vec) in moved.into_iter().enumerate() {
                    if !vec.is_empty() {
                        stream.completed_parts[dst_p].push(vec);
                    }
                }
                Ok(())
            }
        }
    }

    /// Tags all arena-backed [`GermanStr`]s and returns `(agg_idx, [chunk; DISTINCT_PARTITIONS])`.
    pub(crate) fn finish(
        self,
        worker_idx: u16,
    ) -> (usize, [DistinctChunkAny<K>; DISTINCT_PARTITIONS]) {
        match self {
            Self::I32 {
                agg_idx, stream, ..
            } => (
                agg_idx,
                stream.finish(worker_idx).map(DistinctChunkAny::I32),
            ),
            Self::I64 {
                agg_idx, stream, ..
            } => (
                agg_idx,
                stream.finish(worker_idx).map(DistinctChunkAny::I64),
            ),
            Self::Str {
                agg_idx, stream, ..
            } => (
                agg_idx,
                stream.finish(worker_idx).map(DistinctChunkAny::Str),
            ),
        }
    }
}

impl DistinctStreamAny<()> {
    /// Ingests an entire [`DecodedSegment`] for global (`Empty` key) `COUNT(DISTINCT)`.
    ///
    /// When the input column is a [`VortexColumn::Dict`], performs L1 per-segment
    /// dict-code deduplication via [`super::ingest::GenDedupTable`] BEFORE hashing
    /// or scattering, collapsing repeated dictionary codes (e.g. 88% `""`) to 1
    /// entry per unique code per segment.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
    pub(crate) fn ingest_segment_global(
        &mut self,
        seg: &DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        work: &mut SegmentWorkBufs,
    ) -> DataFusionResult<()> {
        let len = seg.len;
        match self {
            Self::Str {
                proj_col, stream, ..
            } => {
                if let VortexColumn::Dict {
                    codes,
                    codes_validity,
                    values,
                    compacted: None,
                    offset,
                    ..
                } = &seg.columns[*proj_col]
                {
                    let off = *offset;
                    work.aux_str_buf.clear();
                    {
                        let (cached, ctx, hasher) = scratch.get_or_decode_str_with_ctx(values)?;
                        let cur_gen = work.dict_dedup.next_gen(cached.len());
                        if codes_validity.all_true() {
                            visit_dict_codes(codes, off, len, ctx, |_, code| {
                                if work.dict_dedup.mark_if_new(code, cur_gen) {
                                    let (gs, vh) = cached.resolve(code, hasher);
                                    if !gs.is_null() {
                                        work.aux_str_buf.push((gs, vh));
                                    }
                                }
                            })?;
                        } else {
                            visit_dict_codes(codes, off, len, ctx, |r, code| {
                                if codes_validity.value(off + r)
                                    && work.dict_dedup.mark_if_new(code, cur_gen)
                                {
                                    let (gs, vh) = cached.resolve(code, hasher);
                                    if !gs.is_null() {
                                        work.aux_str_buf.push((gs, vh));
                                    }
                                }
                            })?;
                        }
                    }
                    let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                    let mut stage = DistinctSwwcStage::<(), HashedGermanStr>::new();
                    for &(gs, vh) in &work.aux_str_buf {
                        stage.push((), 0, HashedGermanStr::new(gs, vh), vh, &store, stream);
                    }
                    stage.flush(stream);
                    return Ok(());
                }
                resolve_str_segment(&seg.columns[*proj_col], len, scratch, &mut work.aux_str_buf)?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                let mut stage = DistinctSwwcStage::<(), HashedGermanStr>::new();
                for &(gs, vh) in &work.aux_str_buf {
                    if !gs.is_null() {
                        stage.push((), 0, HashedGermanStr::new(gs, vh), vh, &store, stream);
                    }
                }
                stage.flush(stream);
            }
            Self::I32 {
                proj_col, stream, ..
            } => {
                let empty_store = StrStore::new(&[], &[]);
                let mut stage = DistinctSwwcStage::<(), i32>::new();
                if let VortexColumn::Primitive {
                    array,
                    validity,
                    offset,
                    ..
                } = &seg.columns[*proj_col]
                    && validity.all_true()
                    && array.ptype() == PType::I32
                {
                    for &i in &array.as_slice::<i32>()[*offset..*offset + len] {
                        let vh = mix_u64(u64::from(i.cast_unsigned()));
                        stage.push((), 0, i, vh, &empty_store, stream);
                    }
                    stage.flush(stream);
                    return Ok(());
                }
                let has_nulls = resolve_i64_segment(
                    &seg.columns[*proj_col],
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut work.i64_buf,
                    &mut work.valid_buf,
                )?;
                if has_nulls {
                    for (r, &v) in work.i64_buf.iter().enumerate() {
                        if work.valid_buf[r] != 0 {
                            let i = i32::try_from(v).unwrap_or(0);
                            stage.push(
                                (),
                                0,
                                i,
                                mix_u64(u64::from(i.cast_unsigned())),
                                &empty_store,
                                stream,
                            );
                        }
                    }
                } else {
                    for &v in &work.i64_buf {
                        let i = i32::try_from(v).unwrap_or(0);
                        stage.push(
                            (),
                            0,
                            i,
                            mix_u64(u64::from(i.cast_unsigned())),
                            &empty_store,
                            stream,
                        );
                    }
                }
                stage.flush(stream);
            }
            Self::I64 {
                proj_col, stream, ..
            } => {
                let empty_store = StrStore::new(&[], &[]);
                let mut stage = DistinctSwwcStage::<(), i64>::new();
                if let VortexColumn::Primitive {
                    array,
                    validity,
                    offset,
                    ..
                } = &seg.columns[*proj_col]
                    && validity.all_true()
                    && array.ptype() == PType::I64
                {
                    for &v in &array.as_slice::<i64>()[*offset..*offset + len] {
                        stage.push((), 0, v, mix_u64(v.cast_unsigned()), &empty_store, stream);
                    }
                    stage.flush(stream);
                    return Ok(());
                }
                let has_nulls = resolve_i64_segment(
                    &seg.columns[*proj_col],
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut work.i64_buf,
                    &mut work.valid_buf,
                )?;
                if has_nulls {
                    for (r, &v) in work.i64_buf.iter().enumerate() {
                        if work.valid_buf[r] != 0 {
                            stage.push((), 0, v, mix_u64(v.cast_unsigned()), &empty_store, stream);
                        }
                    }
                } else {
                    for &v in &work.i64_buf {
                        stage.push((), 0, v, mix_u64(v.cast_unsigned()), &empty_store, stream);
                    }
                }
                stage.flush(stream);
            }
        }
        Ok(())
    }

    /// Ingests a selected subset of segment rows `row_indices` for a single-slot
    /// global / `NULL`-key `COUNT(DISTINCT)` stream.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
    pub(crate) fn ingest_segment_global_subset(
        &mut self,
        row_indices: &[u32],
        seg: &DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        work: &mut SegmentWorkBufs,
    ) -> DataFusionResult<()> {
        if row_indices.is_empty() {
            return Ok(());
        }
        let len = seg.len;
        match self {
            Self::I32 {
                proj_col, stream, ..
            } => {
                let has_nulls = resolve_i64_segment(
                    &seg.columns[*proj_col],
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut work.i64_buf,
                    &mut work.valid_buf,
                )?;
                let empty_store = StrStore::new(&[], &[]);
                let mut stage = DistinctSwwcStage::<(), i32>::new();
                for &r in row_indices {
                    let r = r as usize;
                    if !has_nulls || work.valid_buf[r] != 0 {
                        let i = i32::try_from(work.i64_buf[r]).unwrap_or(0);
                        stage.push(
                            (),
                            0,
                            i,
                            mix_u64(u64::from(i.cast_unsigned())),
                            &empty_store,
                            stream,
                        );
                    }
                }
                stage.flush(stream);
            }
            Self::I64 {
                proj_col, stream, ..
            } => {
                let has_nulls = resolve_i64_segment(
                    &seg.columns[*proj_col],
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut work.i64_buf,
                    &mut work.valid_buf,
                )?;
                let empty_store = StrStore::new(&[], &[]);
                let mut stage = DistinctSwwcStage::<(), i64>::new();
                for &r in row_indices {
                    let r = r as usize;
                    if !has_nulls || work.valid_buf[r] != 0 {
                        let v = work.i64_buf[r];
                        stage.push((), 0, v, mix_u64(v.cast_unsigned()), &empty_store, stream);
                    }
                }
                stage.flush(stream);
            }
            Self::Str {
                proj_col, stream, ..
            } => {
                resolve_str_segment(&seg.columns[*proj_col], len, scratch, &mut work.aux_str_buf)?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                let mut stage = DistinctSwwcStage::<(), HashedGermanStr>::new();
                for &r in row_indices {
                    let (gs, vh) = work.aux_str_buf[r as usize];
                    if !gs.is_null() {
                        stage.push((), 0, HashedGermanStr::new(gs, vh), vh, &store, stream);
                    }
                }
                stage.flush(stream);
            }
        }
        Ok(())
    }

    /// Decodes any compressed `OnPair` [`GermanStr`] values inside this global
    /// `COUNT(DISTINCT)` stream into `arena` (tagged with `arena_id`) and
    /// re-routes moved entries to their true UTF-8 value-hash partition
    /// `0..DISTINCT_PARTITIONS`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if `OnPair` decompression fails.
    pub(crate) fn redecode_compressed_global(
        &mut self,
        store: &StrStore<'_>,
        decoder: &mut StrOutputDecoder,
        arena: &mut StrArena,
        arena_id: u16,
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<()> {
        if let Self::Str { stream, .. } = self {
            stream.clear_dedup_cache();
            let mut moved: [Vec<((), HashedGermanStr)>; DISTINCT_PARTITIONS] =
                std::array::from_fn(|_| Vec::new());
            let mut redecode_block =
                |p: usize, block: &mut Vec<((), HashedGermanStr)>| -> DataFusionResult<()> {
                    if !block.iter().any(|((), v)| v.str.is_compressed_ref()) {
                        return Ok(());
                    }
                    let mut kept = Vec::with_capacity(block.len());
                    for &((), v) in block.iter() {
                        let (new_v, changed) =
                            redecode_hashed_german_str(v, store, decoder, arena, arena_id, hasher)?;
                        if changed {
                            let dst_p =
                                usize::try_from(new_v.hash & ((DISTINCT_PARTITIONS - 1) as u64))
                                    .expect("partition index fits in usize");
                            if dst_p == p {
                                kept.push(((), new_v));
                            } else {
                                moved[dst_p].push(((), new_v));
                            }
                        } else {
                            kept.push(((), v));
                        }
                    }
                    *block = kept;
                    Ok(())
                };
            for (p, blocks) in stream.completed_parts.iter_mut().enumerate() {
                for block in blocks.iter_mut() {
                    redecode_block(p, block)?;
                }
            }
            for (p, active) in stream.active_parts.iter_mut().enumerate() {
                redecode_block(p, active)?;
            }
            for (dst_p, vec) in moved.into_iter().enumerate() {
                if !vec.is_empty() {
                    stream.completed_parts[dst_p].push(vec);
                }
            }
        }
        Ok(())
    }
}

/// One worker's finished distinct block list for one partition `p`.
pub(crate) enum DistinctChunkAny<K: GroupKey> {
    /// 32-bit integer pair blocks.
    I32(Vec<Vec<(K, i32)>>),
    /// 64-bit integer pair blocks.
    I64(Vec<Vec<(K, i64)>>),
    /// [`HashedGermanStr`] pair blocks.
    Str(Vec<Vec<(K, HashedGermanStr)>>),
}

impl<K: GroupKey> DistinctChunkAny<K> {
    /// Returns `true` if this block list has no pairs.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::I32(v) => v.is_empty(),
            Self::I64(v) => v.is_empty(),
            Self::Str(v) => v.is_empty(),
        }
    }
}

/// All Phase 1 worker chunks for one `(agg_idx, partition)` stored compactly
/// by concrete value type.
pub(crate) enum DistinctPartitionChunks<K: GroupKey> {
    /// 32-bit integer chunks.
    I32(Vec<Vec<(K, i32)>>),
    /// 64-bit integer chunks.
    I64(Vec<Vec<(K, i64)>>),
    /// [`HashedGermanStr`] chunks.
    Str(Vec<Vec<(K, HashedGermanStr)>>),
}

impl<K: GroupKey> DistinctPartitionChunks<K> {
    /// Creates a new [`DistinctPartitionChunks`] seeded with one [`DistinctChunkAny`].
    pub(crate) fn from_chunk(chunk: DistinctChunkAny<K>) -> Self {
        match chunk {
            DistinctChunkAny::I32(v) => Self::I32(v),
            DistinctChunkAny::I64(v) => Self::I64(v),
            DistinctChunkAny::Str(v) => Self::Str(v),
        }
    }

    /// Appends another worker's block list of the same distinct value kind.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `chunk` has a different
    /// [`DistinctChunkAny`] variant than `self`.
    pub(crate) fn try_push_chunk(&mut self, chunk: DistinctChunkAny<K>) -> DataFusionResult<()> {
        match (self, chunk) {
            (Self::I32(chunks), DistinctChunkAny::I32(v)) => {
                chunks.extend(v);
                Ok(())
            }
            (Self::I64(chunks), DistinctChunkAny::I64(v)) => {
                chunks.extend(v);
                Ok(())
            }
            (Self::Str(chunks), DistinctChunkAny::Str(v)) => {
                chunks.extend(v);
                Ok(())
            }
            _ => Err(DataFusionError::Internal(
                "mismatched DistinctChunkAny variant for same aggregate".to_owned(),
            )),
        }
    }

    /// Returns total number of `(group_key, distinct_val)` pairs across all chunks.
    pub(crate) fn total_pairs(&self) -> usize {
        match self {
            Self::I32(chunks) => chunks.iter().map(Vec::len).sum(),
            Self::I64(chunks) => chunks.iter().map(Vec::len).sum(),
            Self::Str(chunks) => chunks.iter().map(Vec::len).sum(),
        }
    }

    /// Returns `true` when this partition holds zero pairs.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.total_pairs() == 0
    }

    /// Estimates heap bytes reserved across all chunk vectors (including the
    /// outer chunk list capacity).
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::I32(chunks) => {
                let outer = chunks.capacity() * size_of::<Vec<(K, i32)>>();
                let inner: usize = chunks
                    .iter()
                    .map(|c| c.capacity() * size_of::<(K, i32)>())
                    .sum();
                outer.saturating_add(inner)
            }
            Self::I64(chunks) => {
                let outer = chunks.capacity() * size_of::<Vec<(K, i64)>>();
                let inner: usize = chunks
                    .iter()
                    .map(|c| c.capacity() * size_of::<(K, i64)>())
                    .sum();
                outer.saturating_add(inner)
            }
            Self::Str(chunks) => {
                let outer = chunks.capacity() * size_of::<Vec<(K, HashedGermanStr)>>();
                let inner: usize = chunks
                    .iter()
                    .map(|c| c.capacity() * size_of::<(K, HashedGermanStr)>())
                    .sum();
                outer.saturating_add(inner)
            }
        }
    }

    /// Scatters all `(group_key, val)` pairs into `spec.num_buckets`
    /// power-of-two sub-buckets by `(group_hash >> spec.shift) & (num_buckets - 1)`,
    /// releasing drained ingest chunks via `accounting.ingest_res` when present
    /// or subtracting local bytes from `accounting.base_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if sub-bucket allocation
    /// exceeds `accounting.tracked`.
    pub(crate) fn scatter_by_group_bits(
        self,
        spec: RadixSplitSpec,
        store: &StrStore<'_>,
        hasher: &LocalByteHasher,
        accounting: &mut ScatterAccounting<'_>,
    ) -> DataFusionResult<(Vec<Self>, usize)> {
        match self {
            Self::I32(chunks) => {
                let (buckets, bytes) =
                    scatter_typed_distinct_by_bits(chunks, spec, store, hasher, accounting)?;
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
                    scatter_typed_distinct_by_bits(chunks, spec, store, hasher, accounting)?;
                Ok((
                    buckets
                        .into_iter()
                        .map(|b| Self::I64(if b.is_empty() { Vec::new() } else { vec![b] }))
                        .collect(),
                    bytes,
                ))
            }
            Self::Str(chunks) => {
                let (buckets, bytes) =
                    scatter_typed_distinct_by_bits(chunks, spec, store, hasher, accounting)?;
                Ok((
                    buckets
                        .into_iter()
                        .map(|b| Self::Str(if b.is_empty() { Vec::new() } else { vec![b] }))
                        .collect(),
                    bytes,
                ))
            }
        }
    }

    /// Deduplicates all `(group_key, val)` pairs in `self`, invoking
    /// `on_unique_count(group_key, delta)` with batched unique counts per group.
    ///
    /// Charges actual vector `capacity()` against `memory_pool`, releases
    /// drained ingest chunk reservations via `ingest_res` when provided, and
    /// parallelizes 64-sub-bucket deduplication on skewed partitions (`>= 512K` pairs).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation hits the pool limit.
    pub(crate) fn dedup(
        self,
        store: &StrStore<'_>,
        hasher: &LocalByteHasher,
        memory_pool: &Arc<dyn MemoryPool>,
        ingest_res: Option<&IngestReservationPool>,
        on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        self.dedup_with_threshold(
            store,
            hasher,
            memory_pool,
            ingest_res,
            DISTINCT_PARALLEL_THRESHOLD,
            on_unique_count,
        )
    }

    /// Deduplicates all `(group_key, val)` pairs using an explicit
    /// `parallel_threshold` for deterministic testing of the parallel 64-sub-bucket path.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation hits the pool limit.
    pub(crate) fn dedup_with_threshold(
        self,
        store: &StrStore<'_>,
        hasher: &LocalByteHasher,
        memory_pool: &Arc<dyn MemoryPool>,
        ingest_res: Option<&IngestReservationPool>,
        parallel_threshold: usize,
        on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        match self {
            Self::I32(chunks) => dedup_partition_pairs(
                chunks,
                store,
                hasher,
                memory_pool,
                ingest_res,
                parallel_threshold,
                on_unique_count,
            ),
            Self::I64(chunks) => dedup_partition_pairs(
                chunks,
                store,
                hasher,
                memory_pool,
                ingest_res,
                parallel_threshold,
                on_unique_count,
            ),
            Self::Str(chunks) => dedup_partition_pairs(
                chunks,
                store,
                hasher,
                memory_pool,
                ingest_res,
                parallel_threshold,
                on_unique_count,
            ),
        }
    }
}

/// Compact thread-local accumulator for batching per-group unique counts before
/// merging into `MergeTable`, avoiding millions of redundant outer table probes.
struct LocalGroupCounts<K: GroupKey> {
    /// Open-addressed hash table mapping `(hash, key)` to slot index in `keys`/`counts`.
    table: FlatTagTable<u32>,
    /// Distinct group keys observed by this thread.
    keys: Vec<K>,
    /// Precomputed key hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Unique value counts parallel to `keys`.
    counts: Vec<u64>,
    /// One-slot MRU cache `(key, slot)` for consecutive identical group keys.
    last: Option<(K, usize)>,
}

impl<K: GroupKey> LocalGroupCounts<K> {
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
    fn add_one(&mut self, key: K, store: &StrStore<'_>, hasher: &LocalByteHasher) {
        if let Some((last_k, last_slot)) = self.last
            && last_k.eq_key(key, store)
        {
            self.counts[last_slot] += 1;
            return;
        }
        let h = key.hash_key(store, hasher);
        let th = table_hash(h);
        let next_idx = u32::try_from(self.keys.len()).expect("local group count fits in u32");
        let keys_ref: &[K] = &self.keys;
        let hashes_ref: &[u64] = &self.hashes;
        let (&mut idx, inserted) = self.table.get_or_insert_with(
            th,
            |&slot| {
                let s = slot as usize;
                hashes_ref[s] == h && keys_ref[s].eq_key(key, store)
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
        self.table.allocation_size()
            + self.keys.capacity() * size_of::<K>()
            + self.hashes.capacity() * size_of::<u64>()
            + self.counts.capacity() * size_of::<u64>()
    }

    /// Emits all accumulated `(key, count)` pairs into `on_unique_count`.
    ///
    /// # Errors
    ///
    /// Propagates any [`DataFusionError`] returned by `on_unique_count`.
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
///
/// Omits `seen_hashes` when `K::STORES_HASH || V::STORES_HASH` is `false`.
struct DistinctDedupScratch<K: GroupKey, V: DistinctValue> {
    /// Open-addressed hash table mapping `table_hash(pair_hash)` to index in `seen`.
    table: FlatTagTable<u32>,
    /// Distinct `(group_key, distinct_val)` pairs observed in the current bucket.
    seen: Vec<(K, V)>,
    /// Optional 64-bit pair hashes parallel to `seen` (populated only when `K` or `V` stores hashes).
    seen_hashes: Vec<u64>,
    /// Reusable precomputed hashes for the active sub-bucket (enabling 8-ahead prefetch).
    hashes: Vec<u64>,
}

impl<K: GroupKey, V: DistinctValue> DistinctDedupScratch<K, V> {
    /// Creates an empty [`DistinctDedupScratch`].
    fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            seen: Vec::new(),
            seen_hashes: Vec::new(),
            hashes: Vec::new(),
        }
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

    /// Clears all buffered entries while retaining vector and table capacities.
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
            .saturating_add(self.seen.capacity() * size_of::<(K, V)>())
            .saturating_add(self.seen_hashes.capacity() * size_of::<u64>())
            .saturating_add(self.hashes.capacity() * size_of::<u64>())
    }

    /// Inserts `(k, v)` with precomputed 64-bit hash `h` into the pair table,
    /// returning `true` when the pair was newly inserted.
    #[inline]
    fn insert_pair(
        &mut self,
        k: K,
        v: V,
        h: u64,
        store: &StrStore<'_>,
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
                    seen_hashes_ref[s] == h && ek.eq_key(k, store) && ev.eq_val(v, store)
                } else {
                    ek.eq_key(k, store) && ev.eq_val(v, store)
                }
            },
            |&idx| {
                let s = idx as usize;
                if pair_stores_hash {
                    table_hash(seen_hashes_ref[s])
                } else {
                    let (ek, ev) = seen_ref[s];
                    table_hash(pair_hash(ek, ev, store, hasher))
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

    /// Deduplicates one sub-bucket slice `bucket` into `local_counts`, calling
    /// `tracked.sync` only when heap capacity actually increases.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `tracked.sync` fails.
    fn dedup_bucket(
        &mut self,
        bucket: &[(K, V)],
        local_counts: &mut LocalGroupCounts<K>,
        store: &StrStore<'_>,
        hasher: &LocalByteHasher,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        self.reset();
        self.hashes.reserve(bucket.len());
        for &(k, v) in bucket {
            self.hashes.push(pair_hash(k, v, store, hasher));
        }

        let mut prev_alloc = base_bytes
            .saturating_add(self.allocated_bytes())
            .saturating_add(local_counts.allocated_bytes());
        tracked.sync(prev_alloc)?;

        for (i, &(k, v)) in bucket.iter().enumerate() {
            if i + 8 < self.hashes.len() {
                self.table.prefetch(table_hash(self.hashes[i + 8]));
                prefetch_slice_element(bucket, i + 8);
            }
            let h = self.hashes[i];
            if self.insert_pair(k, v, h, store, hasher) {
                local_counts.add_one(k, store, hasher);
                let cur_alloc = base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(local_counts.allocated_bytes());
                if cur_alloc > prev_alloc {
                    prev_alloc = cur_alloc;
                    tracked.sync(cur_alloc)?;
                }
            }
        }
        Ok(())
    }
}

/// Merge-stage radix deduplication over all ingest chunks for one partition `p`,
/// invoking `on_unique_count(group_key, count)` with batched per-group unique counts.
///
/// Charges actual vector `capacity()` against `memory_pool`, releases drained
/// ingest chunk reservations, omits `seen_hashes` for fixed integer pairs, and
/// parallelizes the 64 sub-buckets across up to 8 threads when
/// `total_pairs >= parallel_threshold`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation hits
/// the pool limit, or [`DataFusionError::Execution`] if a worker thread panics
/// or a sub-bucket lock is poisoned.
fn dedup_partition_pairs<K: GroupKey, V: DistinctValue>(
    mut chunks: Vec<Vec<(K, V)>>,
    store: &StrStore<'_>,
    hasher: &LocalByteHasher,
    memory_pool: &Arc<dyn MemoryPool>,
    ingest_res: Option<&IngestReservationPool>,
    parallel_threshold: usize,
    mut on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    if total_pairs == 0 {
        return Ok(());
    }

    let mut tracked = TrackedReservation::new("VortexAggregateExec::distinct", memory_pool);

    if total_pairs <= DISTINCT_DIRECT_THRESHOLD {
        let init_cap = total_pairs.min(16_384);
        let mut dedup = DistinctDedupScratch::with_capacity(init_cap);
        let mut local_counts = LocalGroupCounts::new();
        let mut prev_alloc = dedup.allocated_bytes();
        tracked.sync(prev_alloc)?;

        for chunk in chunks.drain(..) {
            let freed = chunk.capacity() * size_of::<(K, V)>();
            for (k, v) in chunk {
                let h = pair_hash(k, v, store, hasher);
                if dedup.insert_pair(k, v, h, store, hasher) {
                    local_counts.add_one(k, store, hasher);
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

    // High-cardinality path: pre-reserve 64 L2-resident sub-buckets while
    // stream-freeing each ingest worker chunk and charging actual capacity().
    let sb_init_cap = total_pairs.div_ceil(DISTINCT_SUB_BUCKETS);
    let mut sub_buckets: Vec<Vec<(K, V)>> = (0..DISTINCT_SUB_BUCKETS)
        .map(|_| Vec::with_capacity(sb_init_cap))
        .collect();
    let mut sb_bytes: usize = sub_buckets
        .iter()
        .map(|b| b.capacity() * size_of::<(K, V)>())
        .sum();
    tracked.sync(sb_bytes)?;

    for chunk in chunks.drain(..) {
        let freed = chunk.capacity() * size_of::<(K, V)>();
        for (k, v) in chunk {
            let h = pair_hash(k, v, store, hasher);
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
            .map(|b| b.capacity() * size_of::<(K, V)>())
            .sum();
        tracked.sync(sb_bytes)?;
    }
    tracked.sync_exact(sb_bytes)?;

    // Parallel 64-sub-bucket dedup for skewed high-cardinality partitions.
    let avail = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let num_workers = avail.clamp(1, DISTINCT_PARALLEL_MAX_THREADS);
    if total_pairs >= parallel_threshold && num_workers > 1 {
        type WorkerDedupResult<G> = DataFusionResult<(LocalGroupCounts<G>, TrackedReservation)>;
        let sb_slots: Vec<Mutex<Vec<(K, V)>>> = sub_buckets.into_iter().map(Mutex::new).collect();
        let sb_tracked = Mutex::new((tracked, sb_bytes));
        let next_sb = AtomicUsize::new(0);
        let worker_results: Vec<WorkerDedupResult<K>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..num_workers)
                .map(|w_idx| {
                    let sb_slots = &sb_slots;
                    let sb_tracked = &sb_tracked;
                    let next_sb = &next_sb;
                    s.spawn(move || -> WorkerDedupResult<K> {
                        let mut dedup = DistinctDedupScratch::new();
                        let mut local_counts = LocalGroupCounts::new();
                        let mut w_tracked = TrackedReservation::new(
                            format!("VortexAggregateExec::distinct_sb[{w_idx}]"),
                            memory_pool,
                        );
                        loop {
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
                            let bucket_cap_bytes = bucket.capacity() * size_of::<(K, V)>();
                            if !bucket.is_empty() {
                                dedup.dedup_bucket(
                                    &bucket,
                                    &mut local_counts,
                                    store,
                                    hasher,
                                    &mut w_tracked,
                                    0,
                                )?;
                            }
                            drop(bucket);
                            if bucket_cap_bytes > 0 {
                                let mut guard = sb_tracked.lock().map_err(|_| {
                                    DataFusionError::Execution(
                                        "distinct sub-bucket reservation lock poisoned".to_owned(),
                                    )
                                })?;
                                guard.1 = guard.1.saturating_sub(bucket_cap_bytes);
                                let rem = guard.1;
                                guard.0.sync_exact(rem)?;
                            }
                        }
                        drop(dedup);
                        w_tracked.sync_exact(local_counts.allocated_bytes())?;
                        Ok((local_counts, w_tracked))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().map_err(|_| {
                        DataFusionError::Execution("distinct worker thread panicked".to_owned())
                    })?
                })
                .collect()
        });
        drop(sb_slots);
        let (mut tracked, _) = sb_tracked.into_inner().map_err(|_| {
            DataFusionError::Execution("distinct sub-bucket reservation lock poisoned".to_owned())
        })?;
        tracked.sync_exact(0)?;
        for res in worker_results {
            let (local_counts, mut w_tracked) = res?;
            local_counts.emit_into(&mut on_unique_count)?;
            w_tracked.sync_exact(0)?;
        }
        return Ok(());
    }

    // Serial 64-sub-bucket path reusing a single L2-resident DistinctDedupScratch + LocalGroupCounts.
    let mut remaining_sb_bytes = sb_bytes;
    let mut dedup = DistinctDedupScratch::new();
    let mut local_counts = LocalGroupCounts::new();
    for bucket in sub_buckets.drain(..) {
        let bucket_cap_bytes = bucket.capacity() * size_of::<(K, V)>();
        if bucket.is_empty() {
            remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
            continue;
        }
        dedup.dedup_bucket(
            &bucket,
            &mut local_counts,
            store,
            hasher,
            &mut tracked,
            remaining_sb_bytes,
        )?;
        remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
    }
    local_counts.emit_into(on_unique_count)?;
    tracked.sync_exact(0)?;
    Ok(())
}

/// Computes the combined 64-bit hash of `(group_key, distinct_val)`.
#[inline]
fn pair_hash<K: GroupKey, V: DistinctValue>(
    k: K,
    v: V,
    store: &StrStore<'_>,
    hasher: &LocalByteHasher,
) -> u64 {
    let kh = k.hash_key(store, hasher);
    let vh = v.hash_val(store, hasher);
    mix_u64(kh ^ vh.rotate_left(23).wrapping_add(0x9e37_79b9_7f4a_7c15))
}

/// Radix-scattered distinct `(group_key, val)` buckets.
type DistinctPairBuckets<K, V> = Vec<Vec<(K, V)>>;

/// Scatters typed `(group_key, val)` chunks into `spec.num_buckets` power-of-two
/// radix buckets by `(group_hash >> spec.shift) & (num_buckets - 1)`, charging
/// bucket allocations against `accounting.tracked` and releasing drained chunks
/// through `accounting`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation fails.
fn scatter_typed_distinct_by_bits<K: GroupKey, V: DistinctValue>(
    mut chunks: DistinctPairBuckets<K, V>,
    spec: RadixSplitSpec,
    store: &StrStore<'_>,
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
    let mut buckets: Vec<Vec<(K, V)>> = (0..spec.num_buckets)
        .map(|_| Vec::with_capacity(init_cap))
        .collect();
    let mut bucket_bytes: usize = buckets
        .iter()
        .map(|b| b.capacity() * size_of::<(K, V)>())
        .sum();
    accounting.sync_with(bucket_bytes)?;
    for chunk in chunks.drain(..) {
        let freed = chunk.capacity() * size_of::<(K, V)>();
        for (k, v) in chunk {
            let h = k.hash_key(store, hasher);
            let b = spec.bucket_for_hash(h);
            buckets[b].push((k, v));
        }
        accounting.release_drained(freed);
        bucket_bytes = buckets
            .iter()
            .map(|b| b.capacity() * size_of::<(K, V)>())
            .sum();
        accounting.sync_with(bucket_bytes)?;
    }
    Ok((buckets, bucket_bytes))
}
