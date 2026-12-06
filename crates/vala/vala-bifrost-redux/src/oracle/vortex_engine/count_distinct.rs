//! Unified `COUNT(DISTINCT col)` engine over `i32`, `i64`, and [`GermanStr`].
//!
//! Supports both:
//! - **Global `COUNT(DISTINCT col)`** (`K = ()`): partitions distinct values
//!   across 16 radix partitions and deduplicates each with adaptive 64-way L2
//!   sub-buckets.
//! - **Grouped `GROUP BY g, COUNT(DISTINCT col)`** (with any [`GroupKey`] `K`,
//!   standalone or mixed with `SUM`/`COUNT`/`AVG`): partitions `(g, val)` pairs
//!   by `hash(g) & 15` so every pair lands in the exact same Phase 2 partition
//!   as group `g`'s non-distinct accumulators, and supports Phase 2 sub-bucketing
//!   by `(hash(g) >> 4) & sb_mask` for high-cardinality partitions.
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

use super::german_str::{
    GermanStr, HashedGermanStr, StrArena, StrOutputDecoder, StrStore, hash_opt_bytes, mix_u64,
    mix_u128, table_hash,
};
use super::key_layout::is_str_or_bin_type;
use super::phase1::{Phase1ReservationPool, TrackedReservation};
use super::vector::{
    DecodedSegment, VortexColumn, WorkerScratch, resolve_i64_segment, resolve_str_segment,
    visit_dict_codes,
};

/// Number of Phase 1 radix partitions (matching `phase1::NUM_PARTITIONS`).
pub(crate) const DISTINCT_PARTITIONS: usize = 16;

/// Fixed block capacity for zero-realloc Phase 1 chunked distinct streams.
const DISTINCT_BLOCK_CAP: usize = 8_192;

/// Direct probe threshold before splitting a partition's distinct pairs into 64
/// L2-resident sub-buckets.
const DISTINCT_DIRECT_THRESHOLD: usize = 32_768;

/// Number of L2-resident sub-buckets for high-cardinality distinct dedup.
const DISTINCT_SUB_BUCKETS: usize = 64;

/// Minimum pair count in a single partition before deduplicating its 64
/// sub-buckets in parallel across worker threads.
const DISTINCT_PARALLEL_THRESHOLD: usize = 512_000;

/// Maximum worker threads used for parallel 64-sub-bucket distinct dedup.
const DISTINCT_PARALLEL_MAX_THREADS: usize = 8;

/// Orthogonal group-key trait shared by [`super::phase1`], [`super::phase2`],
/// and [`DistinctWorkerStream`].
pub(crate) trait GroupKey: Copy + Send + Sync + 'static {
    /// Whether `Phase2Table<Self>` should store a side `hashes: Vec<u64>` array.
    ///
    /// `false` for fixed-width integer keys (`u32`, `u64`, `u128`) whose hash is
    /// 3 cycles (`mix_u64`/`mix_u128`), saving ~33% table memory on `u128` keys.
    /// `true` for variable-length string keys.
    const STORES_HASH: bool = false;

    /// Computes the 64-bit hash of `self` using `store` and `hasher`.
    fn hash_key(self, store: &StrStore<'_>, hasher: &LocalByteHasher) -> u64;

    /// Returns `true` when `self` and `other` represent the same SQL group key.
    fn eq_key(self, other: Self, store: &StrStore<'_>) -> bool;

    /// Tags any Phase 1 local arena reference inside `self` with `worker_idx`.
    fn tag_arena_id(self, worker_idx: u16) -> Self;

    /// Decodes any compressed `OnPair` [`GermanStr`] inside `self` to canonical
    /// UTF-8 in `arena` (tagged with `arena_id`) and recomputes its 64-bit hash.
    ///
    /// Returns `(redecoded_key, new_hash, was_compressed)`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if single-row `OnPair` decoding fails.
    #[inline]
    fn redecode_compressed<'a>(
        self,
        _store: &StrStore<'a>,
        _decoder: &mut StrOutputDecoder<'a>,
        _arena: &mut StrArena,
        _arena_id: u16,
        _hasher: &LocalByteHasher,
    ) -> DataFusionResult<(Self, u64, bool)> {
        Ok((self, 0, false))
    }
}

/// Decodes a single [`HashedGermanStr`] to canonical UTF-8 in `arena` when it
/// references a compressed `OnPair` dictionary entry.
///
/// Returns `(redecoded, was_compressed)`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if single-row `OnPair` decoding fails.
#[inline]
pub(crate) fn redecode_hashed_german_str<'a>(
    v: HashedGermanStr,
    store: &StrStore<'a>,
    decoder: &mut StrOutputDecoder<'a>,
    arena: &mut StrArena,
    arena_id: u16,
    hasher: &LocalByteHasher,
) -> DataFusionResult<(HashedGermanStr, bool)> {
    if !v.str.is_compressed_ref() {
        return Ok((v, false));
    }
    let (new_gs, new_hash) = decoder.with_decoded_bytes(store, v.str, |opt| {
        let gs = GermanStr::from_opt_bytes_in_arena(opt, arena).with_arena_id(arena_id);
        let h = hash_opt_bytes(hasher, opt);
        (gs, h)
    })?;
    Ok((HashedGermanStr::new(new_gs, new_hash), true))
}

impl GroupKey for () {
    #[inline]
    fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        0
    }
    #[inline]
    fn eq_key(self, _other: Self, _store: &StrStore<'_>) -> bool {
        true
    }
    #[inline]
    fn tag_arena_id(self, _worker_idx: u16) -> Self {}
}

impl GroupKey for u32 {
    #[inline]
    fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        mix_u64(u64::from(self))
    }
    #[inline]
    fn eq_key(self, other: Self, _store: &StrStore<'_>) -> bool {
        self == other
    }
    #[inline]
    fn tag_arena_id(self, _worker_idx: u16) -> Self {
        self
    }
}

impl GroupKey for u64 {
    #[inline]
    fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        mix_u64(self)
    }
    #[inline]
    fn eq_key(self, other: Self, _store: &StrStore<'_>) -> bool {
        self == other
    }
    #[inline]
    fn tag_arena_id(self, _worker_idx: u16) -> Self {
        self
    }
}

impl GroupKey for u128 {
    #[inline]
    fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        mix_u128(self)
    }
    #[inline]
    fn eq_key(self, other: Self, _store: &StrStore<'_>) -> bool {
        self == other
    }
    #[inline]
    fn tag_arena_id(self, _worker_idx: u16) -> Self {
        self
    }
}

impl GroupKey for HashedGermanStr {
    const STORES_HASH: bool = false;

    #[inline]
    fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        self.hash
    }
    #[inline]
    fn eq_key(self, other: Self, store: &StrStore<'_>) -> bool {
        self.hash == other.hash && store.eq(self.str, other.str)
    }
    #[inline]
    fn tag_arena_id(self, worker_idx: u16) -> Self {
        self.with_arena_id(worker_idx)
    }
    #[inline]
    fn redecode_compressed<'a>(
        self,
        store: &StrStore<'a>,
        decoder: &mut StrOutputDecoder<'a>,
        arena: &mut StrArena,
        arena_id: u16,
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<(Self, u64, bool)> {
        let (new_v, changed) =
            redecode_hashed_german_str(self, store, decoder, arena, arena_id, hasher)?;
        Ok((new_v, new_v.hash, changed))
    }
}

impl GroupKey for (u128, HashedGermanStr) {
    const STORES_HASH: bool = false;

    #[inline]
    fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        mix_u128(self.0) ^ self.1.hash.rotate_left(17)
    }
    #[inline]
    fn eq_key(self, other: Self, store: &StrStore<'_>) -> bool {
        self.0 == other.0 && self.1.hash == other.1.hash && store.eq(self.1.str, other.1.str)
    }
    #[inline]
    fn tag_arena_id(self, worker_idx: u16) -> Self {
        (self.0, self.1.with_arena_id(worker_idx))
    }
    #[inline]
    fn redecode_compressed<'a>(
        self,
        store: &StrStore<'a>,
        decoder: &mut StrOutputDecoder<'a>,
        arena: &mut StrArena,
        arena_id: u16,
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<(Self, u64, bool)> {
        let (new_s, changed) =
            redecode_hashed_german_str(self.1, store, decoder, arena, arena_id, hasher)?;
        let h = mix_u128(self.0) ^ new_s.hash.rotate_left(17);
        Ok(((self.0, new_s), h, changed))
    }
}

/// Compact native distinct value trait eliminating enum tag padding in Phase 1
/// and Phase 2 buffers (`i32`: 4 B, `i64`: 8 B, `GermanStr`: 16 B).
pub(crate) trait DistinctValue: Copy + Send + Sync + 'static {
    /// Whether deduplication tables should store a side `u64` hash for `Self`.
    ///
    /// `false` for fixed-width integers (`i32`, `i64`) whose hash is a 3-cycle
    /// `mix_u64`; `true` for variable-length [`HashedGermanStr`].
    const STORES_HASH: bool = false;

    /// Computes the 64-bit hash of `self` consistently with `hasher`.
    fn hash_val(self, store: &StrStore<'_>, hasher: &LocalByteHasher) -> u64;

    /// Returns `true` when `self` and `other` represent the same distinct value.
    fn eq_val(self, other: Self, store: &StrStore<'_>) -> bool;

    /// Tags any arena-backed [`GermanStr`] with `worker_idx`.
    fn tag_arena_id(self, worker_idx: u16) -> Self;
}

impl DistinctValue for i32 {
    #[inline]
    fn hash_val(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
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
    #[inline]
    fn hash_val(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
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

    #[inline]
    fn hash_val(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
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

/// One Phase 1 worker's isolated `COUNT(DISTINCT)` stream for a single aggregate
/// and concrete compact value type `V`, using fixed-capacity 8,192-entry blocks
/// for zero doubling reallocations and skew-free `pair_hash` partitioning.
pub(crate) struct DistinctWorkerStream<K: GroupKey, V: DistinctValue> {
    /// Whether this stream is for a global (`Empty` key) `COUNT(DISTINCT)`.
    is_global: bool,
    /// 1-register consecutive-run deduplication register.
    last: Option<(K, V)>,
    /// Completed fixed-capacity blocks per distinct partition.
    completed_parts: [Vec<Vec<(K, V)>>; DISTINCT_PARTITIONS],
    /// Active fixed-capacity block per distinct partition (lazily allocated on first push).
    active_parts: [Vec<(K, V)>; DISTINCT_PARTITIONS],
}

impl<K: GroupKey, V: DistinctValue> DistinctWorkerStream<K, V> {
    /// Creates an empty isolated distinct stream.
    #[must_use]
    fn new(is_global: bool) -> Self {
        Self {
            is_global,
            last: None,
            completed_parts: std::array::from_fn(|_| Vec::new()),
            active_parts: std::array::from_fn(|_| Vec::new()),
        }
    }

    /// Pushes one non-null `(group_key, val)` pair with 1-register consecutive-run
    /// deduplication into a fixed-capacity block partitioned by `val_hash & 15`
    /// (global) or skew-free `pair_hash(group_hash, val_hash) & 15` (grouped).
    #[inline]
    fn push(&mut self, group_key: K, group_hash: u64, val: V, val_hash: u64, store: &StrStore<'_>) {
        if let Some((lk, lv)) = self.last
            && lk.eq_key(group_key, store)
            && lv.eq_val(val, store)
        {
            return;
        }
        self.last = Some((group_key, val));
        let part_hash = if self.is_global {
            val_hash
        } else {
            group_hash ^ val_hash.rotate_left(19)
        };
        let part_idx = usize::try_from(part_hash & ((DISTINCT_PARTITIONS - 1) as u64))
            .expect("partition index fits in usize");
        let active = &mut self.active_parts[part_idx];
        if active.len() == active.capacity() {
            let fresh = Vec::with_capacity(DISTINCT_BLOCK_CAP);
            let prev = std::mem::replace(active, fresh);
            if !prev.is_empty() {
                self.completed_parts[part_idx].push(prev);
            }
        }
        active.push((group_key, val));
    }

    /// Returns total heap bytes reserved across all 16 partition block lists.
    fn allocated_bytes(&self) -> usize {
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
        completed.saturating_add(active)
    }

    /// Tags all arena-backed [`GermanStr`]s in all 16 partitions with `worker_idx`
    /// and returns the 16 partition block lists for Phase 2 handoff.
    fn finish(mut self, worker_idx: u16) -> [Vec<Vec<(K, V)>>; DISTINCT_PARTITIONS] {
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
fn redecode_grouped_stream<'a, K: GroupKey, V: DistinctValue>(
    stream: &mut DistinctWorkerStream<K, V>,
    store: &StrStore<'a>,
    decoder: &mut StrOutputDecoder<'a>,
    arena: &mut StrArena,
    arena_id: u16,
    hasher: &LocalByteHasher,
) -> DataFusionResult<()> {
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
                let vh = v.hash_val(store, hasher);
                usize::try_from((new_h ^ vh.rotate_left(19)) & ((DISTINCT_PARTITIONS - 1) as u64))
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

    /// Ingests an entire [`DecodedSegment`] for grouped `COUNT(DISTINCT)` using
    /// pre-resolved per-row `(group_key, group_hash)` pairs, hoisting
    /// `VortexColumn` and `DictValuesCache` lookup outside the row loop.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
    pub(crate) fn ingest_segment_grouped(
        &mut self,
        keys_and_hashes: &[(K, u64)],
        seg: &DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        i64_buf: &mut Vec<i64>,
        valid_buf: &mut Vec<u8>,
        str_buf: &mut Vec<(GermanStr, u64)>,
    ) -> DataFusionResult<()> {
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
                    i64_buf,
                    valid_buf,
                )?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                if has_nulls {
                    for (r, &(gk, gh)) in keys_and_hashes.iter().enumerate() {
                        if valid_buf[r] != 0 {
                            let i = i32::try_from(i64_buf[r]).unwrap_or(0);
                            stream.push(gk, gh, i, mix_u64(u64::from(i.cast_unsigned())), &store);
                        }
                    }
                } else {
                    for (&(gk, gh), &v) in keys_and_hashes.iter().zip(i64_buf.iter()) {
                        let i = i32::try_from(v).unwrap_or(0);
                        stream.push(gk, gh, i, mix_u64(u64::from(i.cast_unsigned())), &store);
                    }
                }
            }
            Self::I64 {
                proj_col, stream, ..
            } => {
                let has_nulls = resolve_i64_segment(
                    &seg.columns[*proj_col],
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    i64_buf,
                    valid_buf,
                )?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                if has_nulls {
                    for (r, &(gk, gh)) in keys_and_hashes.iter().enumerate() {
                        if valid_buf[r] != 0 {
                            let v = i64_buf[r];
                            stream.push(gk, gh, v, mix_u64(v.cast_unsigned()), &store);
                        }
                    }
                } else {
                    for (&(gk, gh), &v) in keys_and_hashes.iter().zip(i64_buf.iter()) {
                        stream.push(gk, gh, v, mix_u64(v.cast_unsigned()), &store);
                    }
                }
            }
            Self::Str {
                proj_col, stream, ..
            } => {
                resolve_str_segment(&seg.columns[*proj_col], len, scratch, str_buf)?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                for (&(gk, gh), &(gs, vh)) in keys_and_hashes.iter().zip(str_buf.iter()) {
                    if !gs.is_null() {
                        stream.push(gk, gh, HashedGermanStr::new(gs, vh), vh, &store);
                    }
                }
            }
        }
        Ok(())
    }

    /// Ingests a selected subset of segment rows `row_indices` with aligned
    /// `keys_and_hashes` for grouped `COUNT(DISTINCT)`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "segment-level grouped distinct subset ingestion reusing worker scratch buffers"
    )]
    pub(crate) fn ingest_segment_grouped_subset(
        &mut self,
        row_indices: &[u32],
        keys_and_hashes: &[(K, u64)],
        seg: &DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        i64_buf: &mut Vec<i64>,
        valid_buf: &mut Vec<u8>,
        str_buf: &mut Vec<(GermanStr, u64)>,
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
                    i64_buf,
                    valid_buf,
                )?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                if has_nulls {
                    for (&r, &(gk, gh)) in row_indices.iter().zip(keys_and_hashes.iter()) {
                        let r = r as usize;
                        if valid_buf[r] != 0 {
                            let i = i32::try_from(i64_buf[r]).unwrap_or(0);
                            stream.push(gk, gh, i, mix_u64(u64::from(i.cast_unsigned())), &store);
                        }
                    }
                } else {
                    for (&r, &(gk, gh)) in row_indices.iter().zip(keys_and_hashes.iter()) {
                        let i = i32::try_from(i64_buf[r as usize]).unwrap_or(0);
                        stream.push(gk, gh, i, mix_u64(u64::from(i.cast_unsigned())), &store);
                    }
                }
            }
            Self::I64 {
                proj_col, stream, ..
            } => {
                let has_nulls = resolve_i64_segment(
                    &seg.columns[*proj_col],
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    i64_buf,
                    valid_buf,
                )?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                if has_nulls {
                    for (&r, &(gk, gh)) in row_indices.iter().zip(keys_and_hashes.iter()) {
                        let r = r as usize;
                        if valid_buf[r] != 0 {
                            let v = i64_buf[r];
                            stream.push(gk, gh, v, mix_u64(v.cast_unsigned()), &store);
                        }
                    }
                } else {
                    for (&r, &(gk, gh)) in row_indices.iter().zip(keys_and_hashes.iter()) {
                        let v = i64_buf[r as usize];
                        stream.push(gk, gh, v, mix_u64(v.cast_unsigned()), &store);
                    }
                }
            }
            Self::Str {
                proj_col, stream, ..
            } => {
                resolve_str_segment(&seg.columns[*proj_col], len, scratch, str_buf)?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                for (&r, &(gk, gh)) in row_indices.iter().zip(keys_and_hashes.iter()) {
                    let (gs, vh) = str_buf[r as usize];
                    if !gs.is_null() {
                        stream.push(gk, gh, HashedGermanStr::new(gs, vh), vh, &store);
                    }
                }
            }
        }
        Ok(())
    }

    /// Returns total heap bytes reserved across all 16 partition buffers.
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::I32 { stream, .. } => stream.allocated_bytes(),
            Self::I64 { stream, .. } => stream.allocated_bytes(),
            Self::Str { stream, .. } => stream.allocated_bytes(),
        }
    }

    /// Decodes any compressed `OnPair` [`GermanStr`] keys or values inside this
    /// worker stream into `arena` (tagged with `arena_id`) and re-routes moved
    /// entries to their true UTF-8 radix partition `0..16`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if `OnPair` decompression fails.
    pub(crate) fn redecode_compressed<'a>(
        &mut self,
        store: &StrStore<'a>,
        decoder: &mut StrOutputDecoder<'a>,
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
                        let dst_p = if k_changed || v_changed {
                            let kh = if k_changed {
                                new_h
                            } else {
                                new_k.hash_key(store, hasher)
                            };
                            usize::try_from(
                                (kh ^ new_v.hash.rotate_left(19))
                                    & ((DISTINCT_PARTITIONS - 1) as u64),
                            )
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

    /// Tags all arena-backed [`GermanStr`]s and returns `(agg_idx, [chunk; 16])`.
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
    /// dict-code deduplication via generation-stamped `seen_gen` BEFORE hashing or
    /// scattering, collapsing repeated dictionary codes (e.g. 88% `""`) to 1 entry
    /// per unique code per segment.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "segment-level global distinct ingestion reusing worker scratch buffers"
    )]
    pub(crate) fn ingest_segment_global(
        &mut self,
        seg: &DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        seen_gen: &mut Vec<u32>,
        gen_counter: &mut u32,
        i64_buf: &mut Vec<i64>,
        valid_buf: &mut Vec<u8>,
        str_buf: &mut Vec<(GermanStr, u64)>,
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
                    offset,
                    ..
                } = &seg.columns[*proj_col]
                {
                    let off = *offset;
                    let hasher = scratch.hasher;
                    str_buf.clear();
                    {
                        let cached = scratch.get_or_decode_str(values)?;
                        let dict_len = cached.len();
                        let cur_gen = next_seen_gen(seen_gen, gen_counter, dict_len);
                        if codes_validity.all_true() {
                            visit_dict_codes(codes, off, len, |_, code| {
                                if seen_gen[code] != cur_gen {
                                    seen_gen[code] = cur_gen;
                                    let (gs, vh) = cached.resolve(code, hasher);
                                    if !gs.is_null() {
                                        str_buf.push((gs, vh));
                                    }
                                }
                            });
                        } else {
                            visit_dict_codes(codes, off, len, |r, code| {
                                if codes_validity.value(off + r) && seen_gen[code] != cur_gen {
                                    seen_gen[code] = cur_gen;
                                    let (gs, vh) = cached.resolve(code, hasher);
                                    if !gs.is_null() {
                                        str_buf.push((gs, vh));
                                    }
                                }
                            });
                        }
                    }
                    let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                    for &(gs, vh) in str_buf.iter() {
                        stream.push((), 0, HashedGermanStr::new(gs, vh), vh, &store);
                    }
                    return Ok(());
                }
                resolve_str_segment(&seg.columns[*proj_col], len, scratch, str_buf)?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                for &(gs, vh) in str_buf.iter() {
                    if !gs.is_null() {
                        stream.push((), 0, HashedGermanStr::new(gs, vh), vh, &store);
                    }
                }
            }
            Self::I32 {
                proj_col, stream, ..
            } => {
                let has_nulls = resolve_i64_segment(
                    &seg.columns[*proj_col],
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    i64_buf,
                    valid_buf,
                )?;
                let empty_store = StrStore::new(&[], &[]);
                if has_nulls {
                    for (r, &v) in i64_buf.iter().enumerate() {
                        if valid_buf[r] != 0 {
                            let i = i32::try_from(v).unwrap_or(0);
                            stream.push(
                                (),
                                0,
                                i,
                                mix_u64(u64::from(i.cast_unsigned())),
                                &empty_store,
                            );
                        }
                    }
                } else {
                    for &v in i64_buf.iter() {
                        let i = i32::try_from(v).unwrap_or(0);
                        stream.push(
                            (),
                            0,
                            i,
                            mix_u64(u64::from(i.cast_unsigned())),
                            &empty_store,
                        );
                    }
                }
            }
            Self::I64 {
                proj_col, stream, ..
            } => {
                let has_nulls = resolve_i64_segment(
                    &seg.columns[*proj_col],
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    i64_buf,
                    valid_buf,
                )?;
                let empty_store = StrStore::new(&[], &[]);
                if has_nulls {
                    for (r, &v) in i64_buf.iter().enumerate() {
                        if valid_buf[r] != 0 {
                            stream.push((), 0, v, mix_u64(v.cast_unsigned()), &empty_store);
                        }
                    }
                } else {
                    for &v in i64_buf.iter() {
                        stream.push((), 0, v, mix_u64(v.cast_unsigned()), &empty_store);
                    }
                }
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
        i64_buf: &mut Vec<i64>,
        valid_buf: &mut Vec<u8>,
        str_buf: &mut Vec<(GermanStr, u64)>,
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
                    i64_buf,
                    valid_buf,
                )?;
                let empty_store = StrStore::new(&[], &[]);
                for &r in row_indices {
                    let r = r as usize;
                    if !has_nulls || valid_buf[r] != 0 {
                        let i = i32::try_from(i64_buf[r]).unwrap_or(0);
                        stream.push(
                            (),
                            0,
                            i,
                            mix_u64(u64::from(i.cast_unsigned())),
                            &empty_store,
                        );
                    }
                }
            }
            Self::I64 {
                proj_col, stream, ..
            } => {
                let has_nulls = resolve_i64_segment(
                    &seg.columns[*proj_col],
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    i64_buf,
                    valid_buf,
                )?;
                let empty_store = StrStore::new(&[], &[]);
                for &r in row_indices {
                    let r = r as usize;
                    if !has_nulls || valid_buf[r] != 0 {
                        let v = i64_buf[r];
                        stream.push((), 0, v, mix_u64(v.cast_unsigned()), &empty_store);
                    }
                }
            }
            Self::Str {
                proj_col, stream, ..
            } => {
                resolve_str_segment(&seg.columns[*proj_col], len, scratch, str_buf)?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                for &r in row_indices {
                    let (gs, vh) = str_buf[r as usize];
                    if !gs.is_null() {
                        stream.push((), 0, HashedGermanStr::new(gs, vh), vh, &store);
                    }
                }
            }
        }
        Ok(())
    }

    /// Decodes any compressed `OnPair` [`GermanStr`] values inside this global
    /// `COUNT(DISTINCT)` stream into `arena` (tagged with `arena_id`) and
    /// re-routes moved entries to their true UTF-8 value-hash partition `0..16`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if `OnPair` decompression fails.
    pub(crate) fn redecode_compressed_global<'a>(
        &mut self,
        store: &StrStore<'a>,
        decoder: &mut StrOutputDecoder<'a>,
        arena: &mut StrArena,
        arena_id: u16,
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<()> {
        if let Self::Str { stream, .. } = self {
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

/// Advances the generation stamp for O(1) per-segment dictionary code dedup
/// without zeroing `seen_gen` on every segment.
#[inline]
fn next_seen_gen(seen_gen: &mut Vec<u32>, gen_counter: &mut u32, dict_len: usize) -> u32 {
    if seen_gen.len() < dict_len {
        seen_gen.resize(dict_len, 0);
    }
    *gen_counter = gen_counter.wrapping_add(1);
    if *gen_counter == 0 {
        seen_gen.fill(0);
        *gen_counter = 1;
    }
    *gen_counter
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
    pub(crate) fn push_chunk(&mut self, chunk: DistinctChunkAny<K>) {
        match (self, chunk) {
            (Self::I32(chunks), DistinctChunkAny::I32(v)) => chunks.extend(v),
            (Self::I64(chunks), DistinctChunkAny::I64(v)) => chunks.extend(v),
            (Self::Str(chunks), DistinctChunkAny::Str(v)) => chunks.extend(v),
            _ => unreachable!("mismatched DistinctChunkAny variant for same aggregate"),
        }
    }

    /// Deduplicates all `(group_key, val)` pairs in `self`, invoking
    /// `on_unique_count(group_key, delta)` with batched unique counts per group.
    ///
    /// Charges actual vector `capacity()` against `memory_pool`, releases
    /// drained Phase 1 chunk reservations via `phase1_res` when provided, and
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
        phase1_res: Option<&Phase1ReservationPool>,
        on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        self.dedup_with_threshold(
            store,
            hasher,
            memory_pool,
            phase1_res,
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
        phase1_res: Option<&Phase1ReservationPool>,
        parallel_threshold: usize,
        on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        match self {
            Self::I32(chunks) => dedup_partition_pairs(
                chunks,
                store,
                hasher,
                memory_pool,
                phase1_res,
                parallel_threshold,
                on_unique_count,
            ),
            Self::I64(chunks) => dedup_partition_pairs(
                chunks,
                store,
                hasher,
                memory_pool,
                phase1_res,
                parallel_threshold,
                on_unique_count,
            ),
            Self::Str(chunks) => dedup_partition_pairs(
                chunks,
                store,
                hasher,
                memory_pool,
                phase1_res,
                parallel_threshold,
                on_unique_count,
            ),
        }
    }
}

/// Compact thread-local accumulator for batching per-group unique counts before
/// merging into `Phase2Table`, avoiding millions of redundant outer table probes.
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

/// Deduplicates one sub-bucket slice `bucket` into `local_counts` using reusable
/// `table`/`seen`/`seen_hashes`/`hashes`, omitting `seen_hashes` when
/// `K::STORES_HASH || V::STORES_HASH` is `false`, and calling `tracked.sync`
/// only when heap capacity actually increases.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `tracked.sync` fails.
#[expect(
    clippy::too_many_arguments,
    reason = "internal hot-path sub-bucket dedup helper avoiding per-bucket allocations"
)]
fn dedup_bucket_into_local<K: GroupKey, V: DistinctValue>(
    bucket: &[(K, V)],
    table: &mut FlatTagTable<u32>,
    seen: &mut Vec<(K, V)>,
    seen_hashes: &mut Vec<u64>,
    hashes: &mut Vec<u64>,
    local_counts: &mut LocalGroupCounts<K>,
    store: &StrStore<'_>,
    hasher: &LocalByteHasher,
    tracked: &mut TrackedReservation,
    base_bytes: usize,
) -> DataFusionResult<()> {
    let pair_stores_hash = K::STORES_HASH || V::STORES_HASH;
    table.clear();
    seen.clear();
    seen_hashes.clear();
    hashes.clear();
    hashes.reserve(bucket.len());
    for &(k, v) in bucket {
        hashes.push(pair_hash(k, v, store, hasher));
    }

    let calc_alloc = |t: &FlatTagTable<u32>,
                      s: &Vec<(K, V)>,
                      sh: &Vec<u64>,
                      hs: &Vec<u64>,
                      lc: &LocalGroupCounts<K>| {
        base_bytes
            .saturating_add(hs.capacity() * size_of::<u64>())
            .saturating_add(t.allocation_size())
            .saturating_add(s.capacity() * size_of::<(K, V)>())
            .saturating_add(sh.capacity() * size_of::<u64>())
            .saturating_add(lc.allocated_bytes())
    };
    let mut prev_alloc = calc_alloc(table, seen, seen_hashes, hashes, local_counts);
    tracked.sync(prev_alloc)?;

    for (i, &(k, v)) in bucket.iter().enumerate() {
        if i + 8 < hashes.len() {
            table.prefetch(table_hash(hashes[i + 8]));
            prefetch_slice_element(bucket, i + 8);
        }
        let h = hashes[i];
        let th = table_hash(h);
        let next_idx = u32::try_from(seen.len()).expect("distinct count fits in u32");
        let seen_ref: &[(K, V)] = seen;
        let seen_hashes_ref: &[u64] = seen_hashes;
        let (_, inserted) = table.get_or_insert_with(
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
            seen.push((k, v));
            if pair_stores_hash {
                seen_hashes.push(h);
            }
            local_counts.add_one(k, store, hasher);
            let cur_alloc = calc_alloc(table, seen, seen_hashes, hashes, local_counts);
            if cur_alloc > prev_alloc {
                prev_alloc = cur_alloc;
                tracked.sync(cur_alloc)?;
            }
        }
    }
    Ok(())
}

/// Phase 2 radix deduplication over all Phase 1 chunks for one partition `p`,
/// invoking `on_unique_count(group_key, count)` with batched per-group unique counts.
///
/// Charges actual vector `capacity()` against `memory_pool`, releases drained
/// Phase 1 chunk reservations, omits `seen_hashes` for fixed integer pairs, and
/// parallelizes the 64 sub-buckets across up to 8 threads when
/// `total_pairs >= parallel_threshold`.
fn dedup_partition_pairs<K: GroupKey, V: DistinctValue>(
    mut chunks: Vec<Vec<(K, V)>>,
    store: &StrStore<'_>,
    hasher: &LocalByteHasher,
    memory_pool: &Arc<dyn MemoryPool>,
    phase1_res: Option<&Phase1ReservationPool>,
    parallel_threshold: usize,
    mut on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    if total_pairs == 0 {
        return Ok(());
    }

    let pair_stores_hash = K::STORES_HASH || V::STORES_HASH;
    let mut tracked = TrackedReservation::new("VortexAggregateExec::distinct", memory_pool);

    if total_pairs <= DISTINCT_DIRECT_THRESHOLD {
        let init_cap = total_pairs.min(16_384);
        let mut table: FlatTagTable<u32> = FlatTagTable::with_capacity(init_cap);
        let mut seen: Vec<(K, V)> = Vec::with_capacity(init_cap);
        let mut seen_hashes: Vec<u64> = if pair_stores_hash {
            Vec::with_capacity(init_cap)
        } else {
            Vec::new()
        };
        let mut local_counts = LocalGroupCounts::new();
        let mut prev_alloc = table.allocation_size()
            + seen.capacity() * size_of::<(K, V)>()
            + seen_hashes.capacity() * size_of::<u64>();
        tracked.sync(prev_alloc)?;

        for chunk in chunks.drain(..) {
            let freed = chunk.capacity() * size_of::<(K, V)>();
            for (k, v) in chunk {
                let h = pair_hash(k, v, store, hasher);
                let th = table_hash(h);
                let next_idx = u32::try_from(seen.len()).expect("distinct count fits in u32");
                let seen_ref: &[(K, V)] = &seen;
                let seen_hashes_ref: &[u64] = &seen_hashes;
                let (_, inserted) = table.get_or_insert_with(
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
                    seen.push((k, v));
                    if pair_stores_hash {
                        seen_hashes.push(h);
                    }
                    local_counts.add_one(k, store, hasher);
                    let cur_alloc = table.allocation_size()
                        + seen.capacity() * size_of::<(K, V)>()
                        + seen_hashes.capacity() * size_of::<u64>()
                        + local_counts.allocated_bytes();
                    if cur_alloc > prev_alloc {
                        prev_alloc = cur_alloc;
                        tracked.sync(cur_alloc)?;
                    }
                }
            }
            if let Some(p1) = phase1_res {
                p1.release(freed);
            }
        }
        local_counts.emit_into(on_unique_count)?;
        tracked.sync_exact(0)?;
        return Ok(());
    }

    // High-cardinality path: pre-reserve 64 L2-resident sub-buckets while
    // stream-freeing each Phase 1 worker chunk and charging actual capacity().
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
            let sb = usize::try_from((h >> 4) & ((DISTINCT_SUB_BUCKETS - 1) as u64))
                .expect("sub-bucket index fits in usize");
            sub_buckets[sb].push((k, v));
        }
        if let Some(p1) = phase1_res {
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
                        let mut table: FlatTagTable<u32> = FlatTagTable::new();
                        let mut seen: Vec<(K, V)> = Vec::new();
                        let mut seen_hashes: Vec<u64> = Vec::new();
                        let mut hashes: Vec<u64> = Vec::new();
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
                                dedup_bucket_into_local(
                                    &bucket,
                                    &mut table,
                                    &mut seen,
                                    &mut seen_hashes,
                                    &mut hashes,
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
                        drop(table);
                        drop(seen);
                        drop(seen_hashes);
                        drop(hashes);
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

    // Serial 64-sub-bucket path reusing a single L2-resident FlatTagTable + LocalGroupCounts.
    let mut remaining_sb_bytes = sb_bytes;
    let mut table: FlatTagTable<u32> = FlatTagTable::new();
    let mut seen: Vec<(K, V)> = Vec::new();
    let mut seen_hashes: Vec<u64> = Vec::new();
    let mut hashes: Vec<u64> = Vec::new();
    let mut local_counts = LocalGroupCounts::new();
    for bucket in sub_buckets.drain(..) {
        let bucket_cap_bytes = bucket.capacity() * size_of::<(K, V)>();
        if bucket.is_empty() {
            remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
            continue;
        }
        dedup_bucket_into_local(
            &bucket,
            &mut table,
            &mut seen,
            &mut seen_hashes,
            &mut hashes,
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

/// Deduplicated per-group partial `(group_key, unique_count)` chunks routed to
/// each Phase 2 group-hash partition `0..16`.
pub(crate) type GroupedDistinctCounts<K> = [Vec<(usize, Vec<(K, u64)>)>; DISTINCT_PARTITIONS];

/// Deduplicates all skew-free `pair_hash`-partitioned grouped `COUNT(DISTINCT)`
/// chunks in parallel across up to 16 threads, stream-freeing Phase 1 distinct
/// chunks via `phase1_res` and scattering the tiny per-group `(K, delta)` counts
/// by `group_hash & 15` into Phase 2's 16 group partitions.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if memory reservation hits `memory_pool` or a
/// worker thread fails.
pub(crate) fn dedup_grouped_distinct_parallel<K: GroupKey>(
    raw_distinct: [Vec<(usize, DistinctPartitionChunks<K>)>; DISTINCT_PARTITIONS],
    store: &StrStore<'_>,
    hasher: &LocalByteHasher,
    memory_pool: &Arc<dyn MemoryPool>,
    phase1_res: &Phase1ReservationPool,
) -> DataFusionResult<(GroupedDistinctCounts<K>, Vec<TrackedReservation>)> {
    type DistinctWorkItem<G> = (usize, DistinctPartitionChunks<G>);
    type WorkerCountsResult<G> = DataFusionResult<(GroupedDistinctCounts<G>, TrackedReservation)>;
    let mut work_items: Vec<DistinctWorkItem<K>> = Vec::new();
    for part_items in raw_distinct {
        work_items.extend(part_items);
    }
    let mut out: GroupedDistinctCounts<K> = std::array::from_fn(|_| Vec::new());
    if work_items.is_empty() {
        return Ok((out, Vec::new()));
    }

    let avail = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let num_threads = work_items.len().min(avail).clamp(1, DISTINCT_PARTITIONS);

    let worker_outputs: Vec<WorkerCountsResult<K>> = if num_threads == 1 {
        let mut local: GroupedDistinctCounts<K> = std::array::from_fn(|_| Vec::new());
        let mut local_bytes = 0usize;
        let mut w_tracked = TrackedReservation::new(
            "VortexAggregateExec::grouped_distinct_counts[0]".to_owned(),
            memory_pool,
        );
        for (agg_idx, dchunks) in work_items {
            let mut by_part: [Vec<(K, u64)>; DISTINCT_PARTITIONS] =
                std::array::from_fn(|_| Vec::new());
            let mut by_part_bytes = 0usize;
            dchunks.dedup(store, hasher, memory_pool, Some(phase1_res), |k, delta| {
                let dst_p =
                    usize::try_from(k.hash_key(store, hasher) & ((DISTINCT_PARTITIONS - 1) as u64))
                        .expect("partition index fits in usize");
                let prev_cap = by_part[dst_p].capacity();
                by_part[dst_p].push((k, delta));
                let new_cap = by_part[dst_p].capacity();
                if new_cap > prev_cap {
                    by_part_bytes =
                        by_part_bytes.saturating_add((new_cap - prev_cap) * size_of::<(K, u64)>());
                    w_tracked.sync(local_bytes.saturating_add(by_part_bytes))?;
                }
                Ok(())
            })?;
            for (dst_p, vec) in by_part.into_iter().enumerate() {
                if !vec.is_empty() {
                    local_bytes =
                        local_bytes.saturating_add(vec.capacity() * size_of::<(K, u64)>());
                    local[dst_p].push((agg_idx, vec));
                }
            }
            w_tracked.sync(local_bytes)?;
        }
        w_tracked.sync_exact(local_bytes)?;
        vec![Ok((local, w_tracked))]
    } else {
        let slots: Vec<Mutex<Option<DistinctWorkItem<K>>>> = work_items
            .into_iter()
            .map(|item| Mutex::new(Some(item)))
            .collect();
        let next_idx = AtomicUsize::new(0);
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..num_threads)
                .map(|w_idx| {
                    let slots = &slots;
                    let next_idx = &next_idx;
                    s.spawn(move || -> WorkerCountsResult<K> {
                        let mut local: GroupedDistinctCounts<K> =
                            std::array::from_fn(|_| Vec::new());
                        let mut local_bytes = 0usize;
                        let mut w_tracked = TrackedReservation::new(
                            format!("VortexAggregateExec::grouped_distinct_counts[{w_idx}]"),
                            memory_pool,
                        );
                        loop {
                            let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                            if idx >= slots.len() {
                                break;
                            }
                            let item = slots[idx]
                                .lock()
                                .map_err(|_| {
                                    DataFusionError::Execution(
                                        "grouped distinct slot lock poisoned".to_owned(),
                                    )
                                })?
                                .take();
                            let Some((agg_idx, dchunks)) = item else {
                                continue;
                            };
                            let mut by_part: [Vec<(K, u64)>; DISTINCT_PARTITIONS] =
                                std::array::from_fn(|_| Vec::new());
                            let mut by_part_bytes = 0usize;
                            dchunks.dedup(
                                store,
                                hasher,
                                memory_pool,
                                Some(phase1_res),
                                |k, delta| {
                                    let dst_p = usize::try_from(
                                        k.hash_key(store, hasher)
                                            & ((DISTINCT_PARTITIONS - 1) as u64),
                                    )
                                    .expect("partition index fits in usize");
                                    let prev_cap = by_part[dst_p].capacity();
                                    by_part[dst_p].push((k, delta));
                                    let new_cap = by_part[dst_p].capacity();
                                    if new_cap > prev_cap {
                                        by_part_bytes = by_part_bytes.saturating_add(
                                            (new_cap - prev_cap) * size_of::<(K, u64)>(),
                                        );
                                        w_tracked
                                            .sync(local_bytes.saturating_add(by_part_bytes))?;
                                    }
                                    Ok(())
                                },
                            )?;
                            for (dst_p, vec) in by_part.into_iter().enumerate() {
                                if !vec.is_empty() {
                                    local_bytes = local_bytes
                                        .saturating_add(vec.capacity() * size_of::<(K, u64)>());
                                    local[dst_p].push((agg_idx, vec));
                                }
                            }
                            w_tracked.sync(local_bytes)?;
                        }
                        w_tracked.sync_exact(local_bytes)?;
                        Ok((local, w_tracked))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().map_err(|_| {
                        DataFusionError::Execution("grouped distinct thread panicked".to_owned())
                    })?
                })
                .collect()
        })
    };

    let mut reservations = Vec::with_capacity(worker_outputs.len());
    for res in worker_outputs {
        let (local, w_tracked) = res?;
        for (p, items) in local.into_iter().enumerate() {
            for (agg_idx, vec) in items {
                out[p].push((agg_idx, vec));
            }
        }
        reservations.push(w_tracked);
    }
    Ok((out, reservations))
}
