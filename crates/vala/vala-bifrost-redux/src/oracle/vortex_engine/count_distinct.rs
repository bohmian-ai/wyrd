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

use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryPool, MemoryReservation};
use datafusion::physical_expr_common::binary_view_map::{FlatTagTable, prefetch_slice_element};

use super::german_str::{
    GermanStr, HashedGermanStr, StrArena, StrOutputDecoder, StrStore, hash_opt_bytes, mix_u64,
    mix_u128, table_hash,
};
use super::key_layout::is_str_or_bin_type;
use super::phase1::{Phase1ReservationPool, TrackedReservation};
use super::vector::{
    DecodedSegment, VortexColumn, WorkerScratch, read_dict_code, resolve_i64_segment,
    resolve_str_segment,
};

/// Number of Phase 1 radix partitions (matching `phase1::NUM_PARTITIONS`).
pub(crate) const DISTINCT_PARTITIONS: usize = 16;

/// Direct probe threshold before splitting a partition's distinct pairs into 64
/// L2-resident sub-buckets.
const DISTINCT_DIRECT_THRESHOLD: usize = 32_768;

/// Number of L2-resident sub-buckets for high-cardinality distinct dedup.
const DISTINCT_SUB_BUCKETS: usize = 64;

/// Orthogonal group-key trait shared by [`super::phase1`], [`super::phase2`],
/// and [`DistinctWorkerStream`].
pub(crate) trait GroupKey: Copy + Default + Send + Sync + 'static {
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
    const STORES_HASH: bool = true;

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
    const STORES_HASH: bool = true;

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
/// and concrete compact value type `V`.
pub(crate) struct DistinctWorkerStream<K: GroupKey, V: DistinctValue> {
    /// Whether this stream is for a global (`Empty` key) `COUNT(DISTINCT)`.
    is_global: bool,
    /// 1-register consecutive-run deduplication register.
    last: Option<(K, V)>,
    /// 16 partition buffers holding deduplicated `(group_key, val)` pairs.
    parts: [Vec<(K, V)>; DISTINCT_PARTITIONS],
}

impl<K: GroupKey, V: DistinctValue> DistinctWorkerStream<K, V> {
    /// Creates an empty isolated distinct stream.
    #[must_use]
    fn new(is_global: bool) -> Self {
        Self {
            is_global,
            last: None,
            parts: std::array::from_fn(|_| Vec::new()),
        }
    }

    /// Pushes one non-null `(group_key, val)` pair with 1-register consecutive-run
    /// deduplication.
    #[inline]
    fn push(&mut self, group_key: K, group_hash: u64, val: V, val_hash: u64, store: &StrStore<'_>) {
        if let Some((lk, lv)) = self.last
            && lk.eq_key(group_key, store)
            && lv.eq_val(val, store)
        {
            return;
        }
        self.last = Some((group_key, val));
        let part_idx = if self.is_global {
            usize::try_from(val_hash & ((DISTINCT_PARTITIONS - 1) as u64))
                .expect("partition index fits in usize")
        } else {
            usize::try_from(group_hash & ((DISTINCT_PARTITIONS - 1) as u64))
                .expect("partition index fits in usize")
        };
        self.parts[part_idx].push((group_key, val));
    }

    /// Returns total heap bytes reserved across all 16 partition buffers.
    fn allocated_bytes(&self) -> usize {
        self.parts
            .iter()
            .map(|p| p.capacity() * size_of::<(K, V)>())
            .sum()
    }

    /// Tags all arena-backed [`GermanStr`]s in all 16 partitions with `worker_idx`
    /// and returns the 16 partition chunks for Phase 2 handoff.
    fn finish(mut self, worker_idx: u16) -> [Vec<(K, V)>; DISTINCT_PARTITIONS] {
        for part in &mut self.parts {
            for (k, v) in part.iter_mut() {
                *k = k.tag_arena_id(worker_idx);
                *v = v.tag_arena_id(worker_idx);
            }
        }
        self.parts
    }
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
                            let vh = mix_u64(u64::from(i.cast_unsigned()));
                            stream.push(gk, gh, i, vh, &store);
                        }
                    }
                } else {
                    for (&(gk, gh), &v) in keys_and_hashes.iter().zip(i64_buf.iter()) {
                        let i = i32::try_from(v).unwrap_or(0);
                        let vh = mix_u64(u64::from(i.cast_unsigned()));
                        stream.push(gk, gh, i, vh, &store);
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
                            let vh = mix_u64(v.cast_unsigned());
                            stream.push(gk, gh, v, vh, &store);
                        }
                    }
                } else {
                    for (&(gk, gh), &v) in keys_and_hashes.iter().zip(i64_buf.iter()) {
                        let vh = mix_u64(v.cast_unsigned());
                        stream.push(gk, gh, v, vh, &store);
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

    /// Returns total heap bytes reserved across all 16 partition buffers.
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::I32 { stream, .. } => stream.allocated_bytes(),
            Self::I64 { stream, .. } => stream.allocated_bytes(),
            Self::Str { stream, .. } => stream.allocated_bytes(),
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
                            for r in 0..len {
                                let code = read_dict_code(codes, off + r);
                                if seen_gen[code] != cur_gen {
                                    seen_gen[code] = cur_gen;
                                    let (gs, vh) = cached.resolve(code, hasher);
                                    if !gs.is_null() {
                                        str_buf.push((gs, vh));
                                    }
                                }
                            }
                        } else {
                            for r in 0..len {
                                let idx = off + r;
                                if codes_validity.value(idx) {
                                    let code = read_dict_code(codes, idx);
                                    if seen_gen[code] != cur_gen {
                                        seen_gen[code] = cur_gen;
                                        let (gs, vh) = cached.resolve(code, hasher);
                                        if !gs.is_null() {
                                            str_buf.push((gs, vh));
                                        }
                                    }
                                }
                            }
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

/// One worker's finished distinct chunk for one partition `p`.
pub(crate) enum DistinctChunkAny<K: GroupKey> {
    /// 32-bit integer pairs.
    I32(Vec<(K, i32)>),
    /// 64-bit integer pairs.
    I64(Vec<(K, i64)>),
    /// [`HashedGermanStr`] pairs.
    Str(Vec<(K, HashedGermanStr)>),
}

impl<K: GroupKey> DistinctChunkAny<K> {
    /// Returns `true` if this chunk has no pairs.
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
            DistinctChunkAny::I32(v) => Self::I32(vec![v]),
            DistinctChunkAny::I64(v) => Self::I64(vec![v]),
            DistinctChunkAny::Str(v) => Self::Str(vec![v]),
        }
    }

    /// Appends another worker's chunk of the same distinct value kind.
    pub(crate) fn push_chunk(&mut self, chunk: DistinctChunkAny<K>) {
        match (self, chunk) {
            (Self::I32(chunks), DistinctChunkAny::I32(v)) => chunks.push(v),
            (Self::I64(chunks), DistinctChunkAny::I64(v)) => chunks.push(v),
            (Self::Str(chunks), DistinctChunkAny::Str(v)) => chunks.push(v),
            _ => unreachable!("mismatched DistinctChunkAny variant for same aggregate"),
        }
    }

    /// Deduplicates all `(group_key, val)` pairs in `self`, invoking `on_unique(group_key)`
    /// once per unique pair.
    ///
    /// Charges actual vector `capacity()` (including `hashes`) against `memory_pool`
    /// and releases drained Phase 1 chunk reservations via `phase1_res` when provided.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::common::DataFusionError::ResourcesExhausted`] if memory reservation hits the pool limit.
    pub(crate) fn dedup(
        self,
        store: &StrStore<'_>,
        hasher: &LocalByteHasher,
        memory_pool: &Arc<dyn MemoryPool>,
        phase1_res: Option<&Phase1ReservationPool>,
        on_unique: impl FnMut(K) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        match self {
            Self::I32(chunks) => {
                dedup_partition_pairs(chunks, store, hasher, memory_pool, phase1_res, on_unique)
            }
            Self::I64(chunks) => {
                dedup_partition_pairs(chunks, store, hasher, memory_pool, phase1_res, on_unique)
            }
            Self::Str(chunks) => {
                dedup_partition_pairs(chunks, store, hasher, memory_pool, phase1_res, on_unique)
            }
        }
    }

    /// Scatters all `(group_key, val)` pairs into `num_sub_buckets` L2-resident
    /// sub-buckets keyed by `(group_hash >> 4) & (num_sub_buckets - 1)` while
    /// stream-freeing each Phase 1 worker chunk and releasing its Phase 1 reservation.
    ///
    /// Returns `(sub_buckets, reserved_bytes)` so the caller shrinks `reservation`
    /// once the sub-buckets have been consumed.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::common::DataFusionError::ResourcesExhausted`] if `reservation` hits the pool limit.
    pub(crate) fn scatter_by_group_sub_bucket(
        self,
        num_sub_buckets: usize,
        store: &StrStore<'_>,
        hasher: &LocalByteHasher,
        reservation: &mut MemoryReservation,
        phase1_res: &Phase1ReservationPool,
    ) -> DataFusionResult<(Vec<Self>, usize)> {
        match self {
            Self::I32(chunks) => {
                let (sbs, bytes) = scatter_pairs_by_group_sb(
                    chunks,
                    num_sub_buckets,
                    store,
                    hasher,
                    reservation,
                    phase1_res,
                )?;
                Ok((sbs.into_iter().map(|v| Self::I32(vec![v])).collect(), bytes))
            }
            Self::I64(chunks) => {
                let (sbs, bytes) = scatter_pairs_by_group_sb(
                    chunks,
                    num_sub_buckets,
                    store,
                    hasher,
                    reservation,
                    phase1_res,
                )?;
                Ok((sbs.into_iter().map(|v| Self::I64(vec![v])).collect(), bytes))
            }
            Self::Str(chunks) => {
                let (sbs, bytes) = scatter_pairs_by_group_sb(
                    chunks,
                    num_sub_buckets,
                    store,
                    hasher,
                    reservation,
                    phase1_res,
                )?;
                Ok((sbs.into_iter().map(|v| Self::Str(vec![v])).collect(), bytes))
            }
        }
    }
}

/// Scattered per-sub-bucket `(K, V)` pairs returned by [`scatter_pairs_by_group_sb`].
type SubBucketPairs<K, V> = Vec<Vec<(K, V)>>;

/// Scatters `(K, V)` chunks by `(group_hash >> 4) & (num_sub_buckets - 1)` while
/// stream-freeing each Phase 1 chunk and charging actual sub-bucket `capacity()`.
fn scatter_pairs_by_group_sb<K: GroupKey, V: DistinctValue>(
    mut chunks: Vec<Vec<(K, V)>>,
    num_sub_buckets: usize,
    store: &StrStore<'_>,
    hasher: &LocalByteHasher,
    reservation: &mut MemoryReservation,
    phase1_res: &Phase1ReservationPool,
) -> DataFusionResult<(SubBucketPairs<K, V>, usize)> {
    let sb_mask = (num_sub_buckets - 1) as u64;
    let mut sbs: Vec<Vec<(K, V)>> = (0..num_sub_buckets).map(|_| Vec::new()).collect();
    let mut accounted = 0usize;
    for chunk in chunks.drain(..) {
        let freed = chunk.capacity() * size_of::<(K, V)>();
        for (k, v) in chunk {
            let gh = k.hash_key(store, hasher);
            let sb = usize::try_from((gh >> 4) & sb_mask).expect("sub-bucket index fits in usize");
            sbs[sb].push((k, v));
        }
        phase1_res.release(freed);
        let cur: usize = sbs.iter().map(|b| b.capacity() * size_of::<(K, V)>()).sum();
        if cur > accounted {
            reservation.try_grow(cur - accounted)?;
            accounted = cur;
        }
    }
    Ok((sbs, accounted))
}

/// Phase 2 radix deduplication over all Phase 1 chunks for one partition `p`,
/// invoking `on_unique(group_key)` once per unique `(group_key, val)`.
///
/// Charges actual vector `capacity()` (including `hashes`) in both direct and
/// 64-way radix paths, and releases drained Phase 1 chunk reservations.
fn dedup_partition_pairs<K: GroupKey, V: DistinctValue>(
    mut chunks: Vec<Vec<(K, V)>>,
    store: &StrStore<'_>,
    hasher: &LocalByteHasher,
    memory_pool: &Arc<dyn MemoryPool>,
    phase1_res: Option<&Phase1ReservationPool>,
    mut on_unique: impl FnMut(K) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    if total_pairs == 0 {
        return Ok(());
    }

    let mut tracked = TrackedReservation::new("VortexAggregateExec::distinct", memory_pool);

    if total_pairs <= DISTINCT_DIRECT_THRESHOLD {
        let init_cap = total_pairs.min(16_384);
        let mut table: FlatTagTable<u32> = FlatTagTable::with_capacity(init_cap);
        let mut seen: Vec<(K, V, u64)> = Vec::with_capacity(init_cap);
        tracked.sync(table.allocation_size() + seen.capacity() * size_of::<(K, V, u64)>())?;

        for chunk in chunks.drain(..) {
            let freed = chunk.capacity() * size_of::<(K, V)>();
            for (k, v) in chunk {
                let h = pair_hash(k, v, store, hasher);
                let th = table_hash(h);
                let next_idx = u32::try_from(seen.len()).expect("distinct count fits in u32");
                let seen_ref: &[(K, V, u64)] = &seen;
                let (_, inserted) = table.get_or_insert_with(
                    th,
                    |&idx| {
                        let (ek, ev, eh) = seen_ref[idx as usize];
                        eh == h && ek.eq_key(k, store) && ev.eq_val(v, store)
                    },
                    |&idx| table_hash(seen_ref[idx as usize].2),
                    || next_idx,
                );
                if inserted {
                    seen.push((k, v, h));
                    tracked.sync(
                        table.allocation_size() + seen.capacity() * size_of::<(K, V, u64)>(),
                    )?;
                    on_unique(k)?;
                }
            }
            if let Some(p1) = phase1_res {
                p1.release(freed);
            }
        }
        tracked.sync_exact(0)?;
        return Ok(());
    }

    // High-cardinality path: scatter into 64 L2-resident sub-buckets while
    // stream-freeing each Phase 1 worker chunk and charging actual capacity().
    let mut sub_buckets: Vec<Vec<(K, V)>> = (0..DISTINCT_SUB_BUCKETS).map(|_| Vec::new()).collect();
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
        let sb_bytes: usize = sub_buckets
            .iter()
            .map(|b| b.capacity() * size_of::<(K, V)>())
            .sum();
        tracked.sync(sb_bytes)?;
    }

    let mut remaining_sb_bytes: usize = sub_buckets
        .iter()
        .map(|b| b.capacity() * size_of::<(K, V)>())
        .sum();
    tracked.sync_exact(remaining_sb_bytes)?;

    // Reuse a single L2-resident FlatTagTable across all 64 sub-buckets.
    let mut table: FlatTagTable<u32> = FlatTagTable::new();
    let mut seen: Vec<(K, V, u64)> = Vec::new();
    let mut hashes: Vec<u64> = Vec::new();
    for bucket in sub_buckets.drain(..) {
        let bucket_cap_bytes = bucket.capacity() * size_of::<(K, V)>();
        if bucket.is_empty() {
            remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
            continue;
        }
        table.clear();
        seen.clear();
        hashes.clear();
        hashes.reserve(bucket.len());
        for &(k, v) in &bucket {
            hashes.push(pair_hash(k, v, store, hasher));
        }
        let hashes_bytes = hashes.capacity() * size_of::<u64>();
        tracked.sync(
            remaining_sb_bytes
                .saturating_add(hashes_bytes)
                .saturating_add(table.allocation_size())
                .saturating_add(seen.capacity() * size_of::<(K, V, u64)>()),
        )?;

        for (i, &(k, v)) in bucket.iter().enumerate() {
            if i + 8 < hashes.len() {
                table.prefetch(table_hash(hashes[i + 8]));
                prefetch_slice_element(&bucket, i + 8);
            }
            let h = hashes[i];
            let th = table_hash(h);
            let next_idx = u32::try_from(seen.len()).expect("distinct count fits in u32");
            let seen_ref: &[(K, V, u64)] = &seen;
            let (_, inserted) = table.get_or_insert_with(
                th,
                |&idx| {
                    let (ek, ev, eh) = seen_ref[idx as usize];
                    eh == h && ek.eq_key(k, store) && ev.eq_val(v, store)
                },
                |&idx| table_hash(seen_ref[idx as usize].2),
                || next_idx,
            );
            if inserted {
                seen.push((k, v, h));
                tracked.sync(
                    remaining_sb_bytes
                        .saturating_add(hashes_bytes)
                        .saturating_add(table.allocation_size())
                        .saturating_add(seen.capacity() * size_of::<(K, V, u64)>()),
                )?;
                on_unique(k)?;
            }
        }
        remaining_sb_bytes = remaining_sb_bytes.saturating_sub(bucket_cap_bytes);
    }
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
