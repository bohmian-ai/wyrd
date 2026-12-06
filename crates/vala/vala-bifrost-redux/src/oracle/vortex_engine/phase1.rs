//! Phase 1 of the 2-level cache-aware radix aggregation engine.
//!
//! Each pinned worker executes on its own local state:
//! - Maintains 1 L2-resident `FlatTagTable<u32>` (`<= 16,384` entries) plus
//!   1-register consecutive-key RLE.
//! - On overflow (`>= 16,384` entries), flushes the L2 table into pre-aggregated
//!   per-partition chunks and switches to scattering directly into **16
//!   L1/TLB-resident partition streams** (`keys: Vec<K>` with NO 8 B hash —
//!   recomputed in ~3 cycles — plus deduplicated native-width SoA
//!   [`TypedScatterCol`]s; `COUNT(*)` scatters `0 B/row`).
//! - Resolves segment-level fixed-width key slices and string dictionaries ONCE
//!   per segment outside the row loop, and caches `local_dicts` per worker
//!   (refreshing only on dictionary miss).
//! - Charges DataFusion's `MemoryPool` at [`MEMORY_SYNC_GRANULARITY`] (`1 MiB`)
//!   and transfers every worker's [`TrackedReservation`] into [`Phase1Output`]
//!   so Phase 1 buffers remain accounted until Phase 2 drains and drops them.

use std::sync::{Arc, Mutex};

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;

use super::agg_state::{
    AccSlot, AggKind, PreResolvedDictAgg, ResolvedScatterCol, ScatterSpec, TypedScatterCol,
};
use super::count_distinct::{
    DISTINCT_PARTITIONS, DistinctChunkAny, DistinctPartitionChunks, DistinctStreamAny,
    DistinctValKind, GroupKey,
};
use super::german_str::{
    BorrowedDict, GermanStr, HashedGermanStr, SharedBorrowedDicts, StrArena, StrOutputDecoder,
    StrStore, hash_opt_bytes, mix_u64, mix_u128, table_hash,
};
use super::key_layout::KeyLayout;
use super::unordered_limit::LockedKeys;
use super::vector::{
    DecodedSegment, DictCodes, VortexColumn, WorkerScratch, read_str_col_row, resolve_str_segment,
    visit_dict_codes,
};

/// Number of Phase 1 L1/TLB-resident radix partitions.
pub(crate) const NUM_PARTITIONS: usize = DISTINCT_PARTITIONS;

/// Fixed block capacity for zero-realloc Phase 1 chunked scatter buffers.
pub(crate) const SCATTER_BLOCK_CAP: usize = 8_192;

/// Maximum entries held in a worker's single L2-resident pre-aggregation table
/// before switching to 16-way L1/TLB-resident scatter.
pub(crate) const PHASE1_L2_MAX_ENTRIES: usize = 16_384;

/// Memory reservation sync granularity (`1 MiB`) to avoid global pool lock
/// contention while still catching tight OOM limits immediately on first growth.
pub(crate) const MEMORY_SYNC_GRANULARITY: usize = 1024 * 1024;

/// Phase 2 per-partition mutex slot for one key type `K`.
pub(crate) type PartitionSlot<K> = Mutex<Option<PartitionInput<K>>>;

/// Phase 2 global `COUNT(DISTINCT)` partition slot.
pub(crate) type GlobalDistinctSlot = Mutex<Option<Vec<(usize, DistinctPartitionChunks<()>)>>>;

/// Target dictionary set for cross-segment L1 same-dict pre-aggregation.
///
/// While consecutive segments share the exact same `(key_values, agg_values...)`
/// dictionaries (by [`vortex::array::ArrayRef::ptr_eq`]), `dict_counts` and
/// `active_codes` accumulate across segments and flush into
/// `WorkerKeyState<HashedGermanStr>` **once per dictionary** instead of once
/// per segment (collapsing repeated L2 probes, `CachedStrDict::resolve`, and
/// `MIN`/`MAX` byte comparisons by ~50–100× on queries like `Q28`).
pub(crate) struct PendingDictTarget {
    /// Group-key dictionary values array.
    pub(crate) key_values: vortex::array::ArrayRef,
    /// Per-aggregate dictionary values (`Some(values)` for Dict-backed aggs,
    /// `None` for `CountStar` / `CountDistinct`).
    pub(crate) agg_values: Vec<Option<vortex::array::ArrayRef>>,
    /// Whether all aggregates are `CountStar`.
    pub(crate) is_count_star_only: bool,
    /// Cumulative null-code row count across consecutive segments of this dict.
    pub(crate) null_count: u64,
}

impl PendingDictTarget {
    /// Returns `true` when `seg`'s key and aggregate dictionary values are
    /// pointer-identical to this pending target.
    fn matches(
        &self,
        key_values: &vortex::array::ArrayRef,
        is_count_star_only: bool,
        aggs: &[AggKind],
        seg: &DecodedSegment,
    ) -> bool {
        if self.is_count_star_only != is_count_star_only
            || !vortex::array::ArrayRef::ptr_eq(&self.key_values, key_values)
        {
            return false;
        }
        if is_count_star_only {
            return true;
        }
        if self.agg_values.len() != aggs.len() {
            return false;
        }
        for (slot, agg) in self.agg_values.iter().zip(aggs.iter()) {
            match (slot, agg.proj_col()) {
                (None, None) => {}
                (Some(prev_vals), Some(proj_col)) => {
                    let VortexColumn::Dict { values, .. } = &seg.columns[proj_col] else {
                        return false;
                    };
                    if !vortex::array::ArrayRef::ptr_eq(prev_vals, values) {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        true
    }

    /// Captures the dictionary value handles for a new pending target.
    fn from_segment(
        key_values: &vortex::array::ArrayRef,
        is_count_star_only: bool,
        aggs: &[AggKind],
        seg: &DecodedSegment,
    ) -> Self {
        let agg_values = if is_count_star_only {
            Vec::new()
        } else {
            aggs.iter()
                .map(|agg| {
                    agg.proj_col().and_then(|proj_col| {
                        if let VortexColumn::Dict { values, .. } = &seg.columns[proj_col] {
                            Some(values.clone())
                        } else {
                            None
                        }
                    })
                })
                .collect()
        };
        Self {
            key_values: key_values.clone(),
            agg_values,
            is_count_star_only,
            null_count: 0,
        }
    }
}

/// Reusable per-worker segment scratch buffers hoisted across segments to avoid
/// per-segment `Vec` allocations.
#[derive(Default)]
pub(crate) struct SegmentScratchBufs {
    /// Packed `u128` fixed-width keys for the current segment.
    pub(crate) fixed_keys: Vec<u128>,
    /// Resolved `(GermanStr, hash)` pairs for the current segment.
    pub(crate) str_keys: Vec<(GermanStr, u64)>,
    /// Auxiliary resolved `(GermanStr, hash)` buffer for distinct/agg columns.
    pub(crate) aux_str_buf: Vec<(GermanStr, u64)>,
    /// Reusable `i64` segment buffer.
    pub(crate) i64_buf: Vec<i64>,
    /// Reusable `u64` segment buffer.
    pub(crate) u64_buf: Vec<u64>,
    /// Reusable `f64` segment buffer.
    pub(crate) f64_buf: Vec<f64>,
    /// Reusable validity flag buffer (`0`/`1`).
    pub(crate) valid_buf: Vec<u8>,
    /// Generation-stamped dictionary code dedup table for `COUNT(DISTINCT dict)`.
    pub(crate) seen_gen: Vec<u32>,
    /// Monotonic generation counter for [`Self::seen_gen`].
    pub(crate) gen_counter: u32,
    /// L1 cross-segment dictionary code counts for `GROUP BY dict_str`.
    pub(crate) dict_counts: Vec<u64>,
    /// Active dictionary codes touched in the current pending dictionary run.
    pub(crate) active_codes: Vec<u32>,
    /// Active cross-segment dictionary pre-aggregation target (flushed on dict switch or worker end).
    pub(crate) pending_dict_target: Option<PendingDictTarget>,
    /// Reusable resolved same-dict runs `(key, active_idx_opt, count)` for L1 co-pre-agg.
    pub(crate) resolved_dict_runs: Vec<(HashedGermanStr, Option<usize>, u64)>,
    /// Reusable pre-resolved per-aggregate dictionary values for L1 co-pre-agg.
    pub(crate) pre_resolved_dict_aggs: Vec<PreResolvedDictAgg>,
    /// Reusable `(u32, hash)` key buffer for `FixedU32` segments.
    pub(crate) u32_khs: Vec<(u32, u64)>,
    /// Reusable `(u64, hash)` key buffer for `FixedU64` segments.
    pub(crate) u64_khs: Vec<(u64, u64)>,
    /// Reusable `(u128, hash)` key buffer for `FixedU128` segments.
    pub(crate) u128_khs: Vec<(u128, u64)>,
    /// Reusable `(HashedGermanStr, hash)` key buffer for `GermanStr`/`RowBytes` segments.
    pub(crate) str_khs: Vec<(HashedGermanStr, u64)>,
    /// Reusable `((u128, HashedGermanStr), hash)` key buffer for `FixedPlusStr` segments.
    pub(crate) fixed_str_khs: Vec<((u128, HashedGermanStr), u64)>,
    /// Reusable partition index buffer (`0..16`) for monomorphized Phase 1 column scatter.
    pub(crate) part_indices: Vec<u8>,
    /// Reusable probed L2 group slot indices for agg-outer, row-inner L2 updates.
    pub(crate) l2_slot_indices: Vec<u32>,
    /// Reusable validity buffer for single-column `NULL` side-accumulator key packing.
    pub(crate) key_valid_buf: Vec<u8>,
    /// Reusable selected row indices buffer A (non-null keys or `FixedPlusStr` main rows).
    pub(crate) row_indices_a: Vec<u32>,
    /// Reusable selected row indices buffer B (`NULL` keys or `FixedPlusStr` empty-string rows).
    pub(crate) row_indices_b: Vec<u32>,
    /// Pre-resolved segment scatter columns (initialized once from `ScatterSpec`).
    pub(crate) resolved_scatter: Vec<ResolvedScatterCol>,
    /// Lazily initialized Arrow `RowConverter` for `RowBytes` key layouts.
    pub(crate) row_converter: Option<arrow::row::RowConverter>,
}

impl SegmentScratchBufs {
    /// Estimates heap bytes currently retained by all reusable scratch vectors.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let scatter_bytes: usize = self
            .resolved_scatter
            .iter()
            .map(ResolvedScatterCol::allocated_bytes)
            .sum();
        let pre_resolved_bytes: usize = self
            .pre_resolved_dict_aggs
            .capacity()
            .saturating_mul(size_of::<PreResolvedDictAgg>())
            .saturating_add(
                self.pre_resolved_dict_aggs
                    .iter()
                    .map(PreResolvedDictAgg::allocated_bytes)
                    .sum::<usize>(),
            );
        (self.fixed_keys.capacity() * size_of::<u128>())
            .saturating_add(self.str_keys.capacity() * size_of::<(GermanStr, u64)>())
            .saturating_add(self.aux_str_buf.capacity() * size_of::<(GermanStr, u64)>())
            .saturating_add(self.i64_buf.capacity() * size_of::<i64>())
            .saturating_add(self.u64_buf.capacity() * size_of::<u64>())
            .saturating_add(self.f64_buf.capacity() * size_of::<f64>())
            .saturating_add(self.valid_buf.capacity())
            .saturating_add(self.seen_gen.capacity() * size_of::<u32>())
            .saturating_add(self.dict_counts.capacity() * size_of::<u64>())
            .saturating_add(self.active_codes.capacity() * size_of::<u32>())
            .saturating_add(
                self.resolved_dict_runs.capacity()
                    * size_of::<(HashedGermanStr, Option<usize>, u64)>(),
            )
            .saturating_add(self.u32_khs.capacity() * size_of::<(u32, u64)>())
            .saturating_add(self.u64_khs.capacity() * size_of::<(u64, u64)>())
            .saturating_add(self.u128_khs.capacity() * size_of::<(u128, u64)>())
            .saturating_add(self.str_khs.capacity() * size_of::<(HashedGermanStr, u64)>())
            .saturating_add(
                self.fixed_str_khs.capacity() * size_of::<((u128, HashedGermanStr), u64)>(),
            )
            .saturating_add(self.part_indices.capacity())
            .saturating_add(self.l2_slot_indices.capacity() * size_of::<u32>())
            .saturating_add(self.key_valid_buf.capacity())
            .saturating_add(self.row_indices_a.capacity() * size_of::<u32>())
            .saturating_add(self.row_indices_b.capacity() * size_of::<u32>())
            .saturating_add(pre_resolved_bytes)
            .saturating_add(scatter_bytes)
    }

    /// Ensures `resolved_scatter` matches `scatter_spec` and resolves all
    /// scatter columns for `seg` in one segment-level pass.
    fn resolve_scatter_for_segment(
        &mut self,
        seg: &DecodedSegment,
        scatter_spec: &ScatterSpec,
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        if self.resolved_scatter.len() != scatter_spec.cols.len() {
            self.resolved_scatter = scatter_spec
                .cols
                .iter()
                .map(|&(_, kind)| ResolvedScatterCol::new(kind))
                .collect();
        }
        for (ci, &(proj_col, _)) in scatter_spec.cols.iter().enumerate() {
            self.resolved_scatter[ci].resolve_from_segment(seg, proj_col, scratch)?;
        }
        Ok(())
    }
}

/// Tracks worker/partition heap usage and syncs against a DataFusion [`MemoryReservation`]
/// at [`MEMORY_SYNC_GRANULARITY`].
pub(crate) struct TrackedReservation {
    reservation: MemoryReservation,
    reserved: usize,
}

impl TrackedReservation {
    /// Creates a new [`TrackedReservation`] registered with `pool`.
    pub(crate) fn new(name: impl Into<String>, pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            reservation: MemoryConsumer::new(name.into()).register(pool),
            reserved: 0,
        }
    }

    /// Syncs `current_bytes` against the pool whenever the delta reaches
    /// [`MEMORY_SYNC_GRANULARITY`] or on the first non-zero allocation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    pub(crate) fn sync(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        if current_bytes > self.reserved {
            let delta = current_bytes - self.reserved;
            if self.reserved == 0 || delta >= MEMORY_SYNC_GRANULARITY {
                self.reservation.try_grow(delta)?;
                self.reserved = current_bytes;
            }
        } else if self.reserved - current_bytes >= MEMORY_SYNC_GRANULARITY {
            let delta = self.reserved - current_bytes;
            self.reservation.shrink(delta);
            self.reserved = current_bytes;
        }
        Ok(())
    }

    /// Forces an exact sync to `current_bytes` (used at phase boundaries).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    pub(crate) fn sync_exact(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        if current_bytes > self.reserved {
            self.reservation.try_grow(current_bytes - self.reserved)?;
            self.reserved = current_bytes;
        } else if current_bytes < self.reserved {
            self.reservation.shrink(self.reserved - current_bytes);
            self.reserved = current_bytes;
        }
        Ok(())
    }

    /// Shrinks up to `bytes` from this reservation, returning the actual number
    /// of bytes shrunk.
    pub(crate) fn shrink_up_to(&mut self, bytes: usize) -> usize {
        let delta = self.reserved.min(bytes);
        if delta > 0 {
            self.reservation.shrink(delta);
            self.reserved -= delta;
        }
        delta
    }
}

/// Thread-safe holder for Phase 1 worker [`TrackedReservation`]s that shrinks
/// incrementally as Phase 2 drains and drops Phase 1 chunks.
pub(crate) struct Phase1ReservationPool {
    reservations: Mutex<Vec<TrackedReservation>>,
}

impl Phase1ReservationPool {
    /// Creates a new [`Phase1ReservationPool`] owning all workers' Phase 1 reservations.
    #[must_use]
    pub(crate) fn new(reservations: Vec<TrackedReservation>) -> Self {
        Self {
            reservations: Mutex::new(reservations),
        }
    }

    /// Releases up to `bytes` from the remaining Phase 1 reservations as Phase 2
    /// stream-frees drained worker chunks.
    pub(crate) fn release(&self, mut bytes: usize) {
        if bytes == 0 {
            return;
        }
        if let Ok(mut guard) = self.reservations.lock() {
            for res in guard.iter_mut() {
                if bytes == 0 {
                    break;
                }
                bytes -= res.shrink_up_to(bytes);
            }
        }
    }
}

/// Pre-aggregated `(keys, accs)` chunk flushed from a worker's Phase 1 L2 table.
pub(crate) struct FlushedPart<K: GroupKey> {
    /// Distinct group keys in this chunk.
    pub(crate) keys: Vec<K>,
    /// Flat row-major accumulator slots (`keys.len() * num_aggs`).
    pub(crate) accs: Vec<AccSlot>,
}

impl<K: GroupKey> FlushedPart<K> {
    /// Clears buffered keys and accumulators while retaining vector capacities.
    #[inline]
    pub(crate) fn clear(&mut self) {
        self.keys.clear();
        self.accs.clear();
    }

    /// Estimates heap bytes retained by this flushed chunk.
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.keys.capacity() * size_of::<K>() + self.accs.capacity() * size_of::<AccSlot>()
    }
}

/// Raw scattered partition stream from one worker (NO 8 B hash — recomputed in Phase 2).
pub(crate) struct PartitionScatter<K: GroupKey> {
    /// Scattered group keys.
    pub(crate) keys: Vec<K>,
    /// Optional RLE run lengths (used when `cols.is_empty()` and consecutive keys repeat).
    pub(crate) run_lens: Vec<u16>,
    /// Deduplicated native-width SoA input columns (`empty` for `COUNT(*)` / `DISTINCT`).
    pub(crate) cols: Vec<TypedScatterCol>,
}

impl<K: GroupKey> PartitionScatter<K> {
    /// Creates an empty [`PartitionScatter`] matching `spec`.
    pub(crate) fn new(spec: &ScatterSpec) -> Self {
        Self {
            keys: Vec::new(),
            run_lens: Vec::new(),
            cols: spec.new_empty_cols(),
        }
    }

    /// Creates a pre-allocated [`PartitionScatter`] with capacity `cap` matching
    /// `template`'s column schema (zero doubling reallocations during Phase 1).
    pub(crate) fn with_capacity_like(template: &Self, cap: usize) -> Self {
        let mut cols = Vec::with_capacity(template.cols.len());
        for col in &template.cols {
            let mut c = col.new_empty_like();
            c.reserve(cap);
            cols.push(c);
        }
        Self {
            keys: Vec::with_capacity(cap),
            run_lens: if template.cols.is_empty() {
                Vec::with_capacity(cap)
            } else {
                Vec::new()
            },
            cols,
        }
    }

    /// Clears buffered keys, run lengths, and columns while retaining capacities
    /// for cross-partition reuse in Phase 2.
    #[inline]
    pub(crate) fn clear(&mut self) {
        self.keys.clear();
        self.run_lens.clear();
        for c in &mut self.cols {
            c.clear();
        }
    }

    /// Estimates heap bytes retained by this scatter buffer.
    pub(crate) fn allocated_bytes(&self) -> usize {
        let col_bytes: usize = self.cols.iter().map(TypedScatterCol::allocated_bytes).sum();
        self.keys.capacity() * size_of::<K>()
            + self.run_lens.capacity() * size_of::<u16>()
            + col_bytes
    }

    /// Tags all arena-backed [`GermanStr`]s in `keys` and `cols` with `worker_idx`.
    fn tag_arena_id(&mut self, worker_idx: u16) {
        for k in &mut self.keys {
            *k = k.tag_arena_id(worker_idx);
        }
        for c in &mut self.cols {
            c.tag_arena_id(worker_idx);
        }
    }
}

/// All Phase 1 chunks belonging to one partition `p ∈ 0..16` for key type `K`.
pub(crate) struct PartitionInput<K: GroupKey> {
    /// Pre-aggregated chunks from workers' L2 tables.
    pub(crate) flushed: Vec<FlushedPart<K>>,
    /// Raw scattered chunks from workers that overflowed L2.
    pub(crate) scattered: Vec<PartitionScatter<K>>,
    /// Grouped `COUNT(DISTINCT)` chunks routed to this partition by
    /// `group_hash & 15`, paired with `(agg_idx, chunks, total_pairs_across_all_parts)`.
    pub(crate) distinct: Vec<(usize, DistinctPartitionChunks<K>, usize)>,
    /// Optional 1-slot `NULL` side accumulator for single-column nullable fixed
    /// keys (`FixedU32`/`FixedU64`), populated only on partition `0`.
    pub(crate) null_acc: Option<Vec<AccSlot>>,
    /// Optional `COUNT(DISTINCT)` chunks for the single-column `NULL` side group,
    /// populated only on partition `0`.
    pub(crate) null_distinct: Vec<(usize, DistinctPartitionChunks<()>)>,
}

impl<K: GroupKey> Default for PartitionInput<K> {
    fn default() -> Self {
        Self {
            flushed: Vec::new(),
            scattered: Vec::new(),
            distinct: Vec::new(),
            null_acc: None,
            null_distinct: Vec::new(),
        }
    }
}

/// Worker-local Phase 1 state for a generic [`GroupKey`] `K`.
pub(crate) struct WorkerKeyState<K: GroupKey> {
    /// Single L2-resident pre-aggregation table (`<= PHASE1_L2_MAX_ENTRIES`).
    l2_table: FlatTagTable<u32>,
    l2_keys: Vec<K>,
    l2_hashes: Vec<u64>,
    l2_accs: Vec<AccSlot>,
    /// 1-register consecutive-key RLE `(last_key, last_slot)`.
    rle_last: Option<(K, usize)>,
    /// Whether this worker has overflowed L2 and is now scattering to 16 partitions.
    scattered_mode: bool,
    /// Pre-aggregated flushed chunks per partition (populated when L2 overflows or finishes).
    flushed_parts: [Vec<FlushedPart<K>>; NUM_PARTITIONS],
    /// Completed fixed-capacity raw scatter blocks per partition (zero-realloc).
    completed_scatter_parts: [Vec<PartitionScatter<K>>; NUM_PARTITIONS],
    /// Active L1/TLB-resident raw scatter block per partition.
    scatter_parts: [PartitionScatter<K>; NUM_PARTITIONS],
    /// Isolated `COUNT(DISTINCT)` streams (one per `AggKind::CountDistinct`).
    distinct_streams: Vec<DistinctStreamAny<K>>,
    /// Lazily allocated 1-slot side accumulator for single-column `NULL` fixed keys.
    null_acc: Option<Vec<AccSlot>>,
    /// Lazily allocated `COUNT(DISTINCT)` streams for the single-column `NULL` key.
    null_distinct: Vec<DistinctStreamAny<()>>,
    /// Number of aggregates.
    num_aggs: usize,
}

/// Finished Phase 1 partition chunks for one worker and key type `K`.
pub(crate) struct FinishedWorkerParts<K: GroupKey> {
    /// Pre-aggregated flushed chunks per partition.
    pub(crate) flushed: [Vec<FlushedPart<K>>; NUM_PARTITIONS],
    /// Raw scattered block lists per partition.
    pub(crate) scattered: [Vec<PartitionScatter<K>>; NUM_PARTITIONS],
    /// Skew-free `pair_hash`-partitioned grouped `COUNT(DISTINCT)` chunks.
    pub(crate) distinct: Vec<(usize, [DistinctChunkAny<K>; NUM_PARTITIONS])>,
    /// Optional 1-slot `NULL` side accumulator for single-column nullable fixed keys.
    pub(crate) null_acc: Option<Vec<AccSlot>>,
    /// Optional `COUNT(DISTINCT)` chunks for the single-column `NULL` side group.
    pub(crate) null_distinct: Vec<(usize, [DistinctChunkAny<()>; NUM_PARTITIONS])>,
}

impl<K: GroupKey> WorkerKeyState<K> {
    /// Creates a new Phase 1 worker state for `aggs` and `scatter_spec`.
    pub(crate) fn new(aggs: &[AggKind], scatter_spec: &ScatterSpec, is_global: bool) -> Self {
        let mut distinct_streams = Vec::new();
        for (agg_idx, agg) in aggs.iter().enumerate() {
            if let AggKind::CountDistinct {
                proj_col,
                input_type,
            } = agg
                && let Some(val_kind) = DistinctValKind::from_data_type(input_type)
            {
                distinct_streams.push(DistinctStreamAny::new(
                    agg_idx, *proj_col, val_kind, is_global,
                ));
            }
        }
        Self {
            l2_table: FlatTagTable::new(),
            l2_keys: Vec::new(),
            l2_hashes: Vec::new(),
            l2_accs: Vec::new(),
            rle_last: None,
            scattered_mode: false,
            flushed_parts: std::array::from_fn(|_| Vec::new()),
            completed_scatter_parts: std::array::from_fn(|_| Vec::new()),
            scatter_parts: std::array::from_fn(|_| PartitionScatter::new(scatter_spec)),
            distinct_streams,
            null_acc: None,
            null_distinct: Vec::new(),
            num_aggs: aggs.len(),
        }
    }

    /// Scatters one count-only row (`scattered_mode == true`, `scatter_spec.cols.is_empty()`)
    /// directly into the 16-partition RLE scatter buffers, rolling blocks only
    /// when `keys.len() == keys.capacity()`.
    #[inline]
    fn scatter_count_only_row(&mut self, key: K, hash: u64, store: &StrStore<'_>) {
        let p = usize::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
            .expect("partition index fits in usize");
        let part = &mut self.scatter_parts[p];
        if let Some(&last_k) = part.keys.last()
            && !part.run_lens.is_empty()
            && last_k.eq_key(key, store)
        {
            let last_rl = part.run_lens.last_mut().expect("non-empty run_lens");
            if *last_rl < u16::MAX {
                *last_rl += 1;
                return;
            }
        }
        if part.keys.len() == part.keys.capacity() {
            self.roll_scatter_block(p, 1);
        }
        let part = &mut self.scatter_parts[p];
        part.keys.push(key);
        part.run_lens.push(1);
    }

    /// Ingests one count-only row (`scatter_spec.cols.is_empty()`, no `COUNT(DISTINCT)`)
    /// into L2 or the 16-partition RLE scatter buffers.
    #[inline]
    fn ingest_count_only_row(
        &mut self,
        key: K,
        hash: u64,
        aggs: &[AggKind],
        local_dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        if !self.scattered_mode {
            let slot_idx = self.l2_get_or_insert(key, hash, aggs, local_dicts, arena);
            if self.num_aggs > 0 {
                let base = slot_idx * self.num_aggs;
                for ai in 0..self.num_aggs {
                    self.l2_accs[base + ai].add_count(1);
                }
            }
            if self.l2_keys.len() >= PHASE1_L2_MAX_ENTRIES {
                self.flush_l2_to_parts(false);
                self.scattered_mode = true;
            }
            return;
        }
        let store = StrStore::single(local_dicts, arena.as_slice());
        self.scatter_count_only_row(key, hash, &store);
    }

    /// Fused single-pass scatter for `FixedU32`/`FixedU64`/`FixedU128` when
    /// `self.scattered_mode && self.distinct_streams.is_empty()` and the segment
    /// has zero nulls: hashes `raw_keys` in registers directly into
    /// `part_indices` / `scatter_parts` without materializing intermediate
    /// `u32_khs` / `u64_khs` / `u128_khs`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if scatter column resolution fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "generic fused fixed-key scatter helper reusing worker scratch buffers"
    )]
    pub(crate) fn scatter_fixed_segment_fused(
        &mut self,
        raw_keys: &[u128],
        seg: &DecodedSegment,
        scatter_spec: &ScatterSpec,
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut SegmentScratchBufs,
        extract_key: impl Fn(u128) -> K,
        hash_key: impl Fn(K) -> u64,
    ) -> DataFusionResult<()> {
        if scatter_spec.cols.is_empty() {
            let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
            for &w in raw_keys {
                let key = extract_key(w);
                let hash = hash_key(key);
                self.scatter_count_only_row(key, hash, &store);
            }
            return Ok(());
        }
        bufs.resolve_scatter_for_segment(seg, scatter_spec, scratch)?;
        bufs.part_indices.clear();
        bufs.part_indices.reserve(raw_keys.len());
        let mut part_counts = [0usize; NUM_PARTITIONS];
        for &w in raw_keys {
            let key = extract_key(w);
            let h = hash_key(key);
            let p = u8::try_from(h & ((NUM_PARTITIONS - 1) as u64))
                .expect("partition index fits in u8");
            bufs.part_indices.push(p);
            part_counts[usize::from(p)] += 1;
        }
        for (p, &cnt) in part_counts.iter().enumerate() {
            if cnt > 0 {
                self.roll_scatter_block(p, cnt);
            }
        }
        for (&w, &p) in raw_keys.iter().zip(bufs.part_indices.iter()) {
            self.scatter_parts[usize::from(p)].keys.push(extract_key(w));
        }
        for (ci, resolved) in bufs.resolved_scatter.iter().enumerate() {
            resolved.scatter_by_indices(0, &bufs.part_indices, &mut self.scatter_parts, ci);
        }
        Ok(())
    }

    /// Ensures partition `p`'s active scatter block has room for at least `needed`
    /// additional rows without reallocating, archiving the previous block into
    /// `completed_scatter_parts[p]` when full.
    #[inline]
    fn roll_scatter_block(&mut self, p: usize, needed: usize) {
        let cur = &mut self.scatter_parts[p];
        if cur.keys.len().saturating_add(needed) > cur.keys.capacity() {
            let cap = SCATTER_BLOCK_CAP.max(needed);
            let fresh = PartitionScatter::with_capacity_like(cur, cap);
            let prev = std::mem::replace(cur, fresh);
            if !prev.keys.is_empty() {
                self.completed_scatter_parts[p].push(prev);
            }
        }
    }

    /// Estimates heap bytes currently held by this worker state.
    pub(crate) fn allocated_bytes(&self) -> usize {
        let l2 = self.l2_table.allocation_size()
            + self.l2_keys.capacity() * size_of::<K>()
            + self.l2_hashes.capacity() * size_of::<u64>()
            + self.l2_accs.capacity() * size_of::<AccSlot>();
        let flushed: usize = self
            .flushed_parts
            .iter()
            .flat_map(|v| v.iter())
            .map(FlushedPart::allocated_bytes)
            .sum();
        let completed_scatter: usize = self
            .completed_scatter_parts
            .iter()
            .flat_map(|v| v.iter())
            .map(PartitionScatter::allocated_bytes)
            .sum();
        let active_scatter: usize = self
            .scatter_parts
            .iter()
            .map(PartitionScatter::allocated_bytes)
            .sum();
        let distinct: usize = self
            .distinct_streams
            .iter()
            .map(DistinctStreamAny::allocated_bytes)
            .sum();
        let null_side: usize = self
            .null_acc
            .as_ref()
            .map_or(0, |v| v.capacity() * size_of::<AccSlot>())
            .saturating_add(
                self.null_distinct
                    .iter()
                    .map(DistinctStreamAny::allocated_bytes)
                    .sum::<usize>(),
            );
        l2.saturating_add(flushed)
            .saturating_add(completed_scatter)
            .saturating_add(active_scatter)
            .saturating_add(distinct)
            .saturating_add(null_side)
    }

    /// Registers a group key whose only aggregates are `COUNT(DISTINCT)` and
    /// whose distinct input was SQL `NULL`, ensuring all-NULL groups still emit
    /// `COUNT(DISTINCT) = 0` without mutating any accumulator slots.
    #[inline]
    fn register_distinct_null_group_key(
        &mut self,
        key: K,
        hash: u64,
        aggs: &[AggKind],
        local_dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        if !self.scattered_mode {
            let _ = self.l2_get_or_insert(key, hash, aggs, local_dicts, arena);
            if self.l2_keys.len() >= PHASE1_L2_MAX_ENTRIES {
                self.flush_l2_to_parts(false);
                self.scattered_mode = true;
            }
            return;
        }
        let store = StrStore::single(local_dicts, arena.as_slice());
        self.scatter_count_only_row(key, hash, &store);
    }

    /// Ingests an entire segment of `(key, hash)` pairs, hoisting `COUNT(DISTINCT)`
    /// and scatter-column dictionary decoding outside the row loop.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reading aggregate inputs or dictionary decoding fails.
    pub(crate) fn ingest_segment_rows(
        &mut self,
        keys_and_hashes: &[(K, u64)],
        seg: &DecodedSegment,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut SegmentScratchBufs,
    ) -> DataFusionResult<()> {
        let distinct_only = !aggs.is_empty() && aggs.iter().all(AggKind::is_count_distinct);
        let mut null_positions: Vec<usize> = Vec::new();
        // 1. Feed isolated COUNT(DISTINCT) streams in one segment-level pass.
        for (idx, ds) in self.distinct_streams.iter_mut().enumerate() {
            let track = (distinct_only && idx == 0).then_some(&mut null_positions);
            ds.ingest_segment_grouped(
                keys_and_hashes,
                seg,
                scratch,
                &mut bufs.i64_buf,
                &mut bufs.valid_buf,
                &mut bufs.aux_str_buf,
                track,
            )?;
        }
        if distinct_only {
            for pos in null_positions {
                let (key, hash) = keys_and_hashes[pos];
                self.register_distinct_null_group_key(
                    key,
                    hash,
                    aggs,
                    scratch.local_dicts,
                    scratch.arena,
                );
            }
            return Ok(());
        }

        // 2. Process rows in L2 mode until segment ends or L2 overflows,
        //    resolving scatter columns ONCE per segment for zero per-row dispatch.
        let mut start_row = 0usize;
        let mut resolved_ready = false;
        if !self.scattered_mode {
            if self.num_aggs > 0 && !scatter_spec.cols.is_empty() {
                bufs.resolve_scatter_for_segment(seg, scatter_spec, scratch)?;
                resolved_ready = true;
            }
            if self.num_aggs > 1 {
                bufs.l2_slot_indices.clear();
                bufs.l2_slot_indices.reserve(keys_and_hashes.len());
                let mut overflowed = false;
                for (r, &(key, hash)) in keys_and_hashes.iter().enumerate() {
                    let slot_idx =
                        self.l2_get_or_insert(key, hash, aggs, scratch.local_dicts, scratch.arena);
                    bufs.l2_slot_indices
                        .push(u32::try_from(slot_idx).expect("L2 slot fits in u32"));
                    start_row = r + 1;
                    if self.l2_keys.len() >= PHASE1_L2_MAX_ENTRIES {
                        overflowed = true;
                        break;
                    }
                }
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                for (ai, kind) in aggs.iter().enumerate() {
                    if kind.is_count_distinct() {
                        continue;
                    }
                    let col = scatter_spec.agg_to_col[ai].map(|ci| &bufs.resolved_scatter[ci]);
                    AccSlot::update_l2_column_from_resolved(
                        &mut self.l2_accs,
                        self.num_aggs,
                        ai,
                        kind,
                        col,
                        &bufs.l2_slot_indices,
                        None,
                        &store,
                    );
                }
                if overflowed {
                    self.flush_l2_to_parts(false);
                    self.scattered_mode = true;
                }
            } else {
                for (r, &(key, hash)) in keys_and_hashes.iter().enumerate() {
                    let slot_idx =
                        self.l2_get_or_insert(key, hash, aggs, scratch.local_dicts, scratch.arena);
                    if self.num_aggs > 0 {
                        let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                        let col = scatter_spec.agg_to_col[0].map(|ci| &bufs.resolved_scatter[ci]);
                        self.l2_accs[slot_idx].update_from_resolved(&aggs[0], col, r, &store);
                    }
                    start_row = r + 1;
                    if self.l2_keys.len() >= PHASE1_L2_MAX_ENTRIES {
                        self.flush_l2_to_parts(false);
                        self.scattered_mode = true;
                        break;
                    }
                }
            }
            if !self.scattered_mode || start_row >= keys_and_hashes.len() {
                return Ok(());
            }
        }

        // 3. Scattered mode: reuse segment-resolved scatter columns (or resolve once)
        //    and scatter each column with a single hoisted variant + nullability loop!
        if scatter_spec.cols.is_empty() {
            let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
            for &(key, hash) in &keys_and_hashes[start_row..] {
                let p = usize::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
                    .expect("partition index fits in usize");
                let part = &mut self.scatter_parts[p];
                if let Some(&last_k) = part.keys.last()
                    && !part.run_lens.is_empty()
                    && last_k.eq_key(key, &store)
                {
                    let last_rl = part.run_lens.last_mut().expect("non-empty run_lens");
                    if *last_rl < u16::MAX {
                        *last_rl += 1;
                        continue;
                    }
                }
                if part.keys.len() == part.keys.capacity() {
                    self.roll_scatter_block(p, 1);
                }
                let part = &mut self.scatter_parts[p];
                part.keys.push(key);
                part.run_lens.push(1);
            }
        } else {
            if !resolved_ready {
                bufs.resolve_scatter_for_segment(seg, scatter_spec, scratch)?;
            }
            let tail = &keys_and_hashes[start_row..];
            bufs.part_indices.clear();
            bufs.part_indices.reserve(tail.len());
            let mut part_counts = [0usize; NUM_PARTITIONS];
            for &(_, hash) in tail {
                let p = u8::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
                    .expect("partition index fits in u8");
                bufs.part_indices.push(p);
                part_counts[usize::from(p)] += 1;
            }
            for (p, &cnt) in part_counts.iter().enumerate() {
                if cnt > 0 {
                    self.roll_scatter_block(p, cnt);
                }
            }
            for (&(key, _), &p) in tail.iter().zip(bufs.part_indices.iter()) {
                self.scatter_parts[usize::from(p)].keys.push(key);
            }
            for (ci, resolved) in bufs.resolved_scatter.iter().enumerate() {
                resolved.scatter_by_indices(
                    start_row,
                    &bufs.part_indices,
                    &mut self.scatter_parts,
                    ci,
                );
            }
        }
        Ok(())
    }

    /// Ingests a selected subset of segment rows (`row_indices` aligned with
    /// `keys_and_hashes`) using vectorized segment-resolved L2 updates and
    /// zero-realloc chunked monomorphized scatter.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reading aggregate inputs or dictionary decoding fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "batched subset ingestion reusing worker scratch and resolved scatter columns"
    )]
    pub(crate) fn ingest_segment_subset(
        &mut self,
        row_indices: &[u32],
        keys_and_hashes: &[(K, u64)],
        seg: &DecodedSegment,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut SegmentScratchBufs,
        mut resolved_ready: bool,
    ) -> DataFusionResult<()> {
        if row_indices.is_empty() {
            return Ok(());
        }
        let distinct_only = !aggs.is_empty() && aggs.iter().all(AggKind::is_count_distinct);
        let mut null_positions: Vec<usize> = Vec::new();
        for (idx, ds) in self.distinct_streams.iter_mut().enumerate() {
            let track = (distinct_only && idx == 0).then_some(&mut null_positions);
            ds.ingest_segment_grouped_subset(
                row_indices,
                keys_and_hashes,
                seg,
                scratch,
                &mut bufs.i64_buf,
                &mut bufs.valid_buf,
                &mut bufs.aux_str_buf,
                track,
            )?;
        }
        if distinct_only {
            for pos in null_positions {
                let (key, hash) = keys_and_hashes[pos];
                self.register_distinct_null_group_key(
                    key,
                    hash,
                    aggs,
                    scratch.local_dicts,
                    scratch.arena,
                );
            }
            return Ok(());
        }

        let mut start_idx = 0usize;
        if !self.scattered_mode {
            if !resolved_ready && self.num_aggs > 0 && !scatter_spec.cols.is_empty() {
                bufs.resolve_scatter_for_segment(seg, scatter_spec, scratch)?;
                resolved_ready = true;
            }
            if self.num_aggs > 1 {
                bufs.l2_slot_indices.clear();
                bufs.l2_slot_indices.reserve(row_indices.len());
                let mut overflowed = false;
                for (idx, &(key, hash)) in keys_and_hashes.iter().enumerate() {
                    let slot_idx =
                        self.l2_get_or_insert(key, hash, aggs, scratch.local_dicts, scratch.arena);
                    bufs.l2_slot_indices
                        .push(u32::try_from(slot_idx).expect("L2 slot fits in u32"));
                    start_idx = idx + 1;
                    if self.l2_keys.len() >= PHASE1_L2_MAX_ENTRIES {
                        overflowed = true;
                        break;
                    }
                }
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                for (ai, kind) in aggs.iter().enumerate() {
                    if kind.is_count_distinct() {
                        continue;
                    }
                    let col = scatter_spec.agg_to_col[ai].map(|ci| &bufs.resolved_scatter[ci]);
                    AccSlot::update_l2_column_from_resolved(
                        &mut self.l2_accs,
                        self.num_aggs,
                        ai,
                        kind,
                        col,
                        &bufs.l2_slot_indices,
                        Some(&row_indices[..start_idx]),
                        &store,
                    );
                }
                if overflowed {
                    self.flush_l2_to_parts(false);
                    self.scattered_mode = true;
                }
            } else {
                for (idx, (&r, &(key, hash))) in
                    row_indices.iter().zip(keys_and_hashes.iter()).enumerate()
                {
                    let slot_idx =
                        self.l2_get_or_insert(key, hash, aggs, scratch.local_dicts, scratch.arena);
                    if self.num_aggs > 0 {
                        let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                        let col = scatter_spec.agg_to_col[0].map(|ci| &bufs.resolved_scatter[ci]);
                        self.l2_accs[slot_idx]
                            .update_from_resolved(&aggs[0], col, r as usize, &store);
                    }
                    start_idx = idx + 1;
                    if self.l2_keys.len() >= PHASE1_L2_MAX_ENTRIES {
                        self.flush_l2_to_parts(false);
                        self.scattered_mode = true;
                        break;
                    }
                }
            }
            if !self.scattered_mode || start_idx >= row_indices.len() {
                return Ok(());
            }
        }

        let tail_rows = &row_indices[start_idx..];
        let tail_khs = &keys_and_hashes[start_idx..];
        if scatter_spec.cols.is_empty() {
            let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
            for &(key, hash) in tail_khs {
                let p = usize::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
                    .expect("partition index fits in usize");
                let part = &mut self.scatter_parts[p];
                if let Some(&last_k) = part.keys.last()
                    && !part.run_lens.is_empty()
                    && last_k.eq_key(key, &store)
                {
                    let last_rl = part.run_lens.last_mut().expect("non-empty run_lens");
                    if *last_rl < u16::MAX {
                        *last_rl += 1;
                        continue;
                    }
                }
                if part.keys.len() == part.keys.capacity() {
                    self.roll_scatter_block(p, 1);
                }
                let part = &mut self.scatter_parts[p];
                part.keys.push(key);
                part.run_lens.push(1);
            }
        } else {
            if !resolved_ready {
                bufs.resolve_scatter_for_segment(seg, scatter_spec, scratch)?;
            }
            bufs.part_indices.clear();
            bufs.part_indices.reserve(tail_khs.len());
            let mut part_counts = [0usize; NUM_PARTITIONS];
            for &(_, hash) in tail_khs {
                let p = u8::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
                    .expect("partition index fits in u8");
                bufs.part_indices.push(p);
                part_counts[usize::from(p)] += 1;
            }
            for (p, &cnt) in part_counts.iter().enumerate() {
                if cnt > 0 {
                    self.roll_scatter_block(p, cnt);
                }
            }
            for (&(key, _), &p) in tail_khs.iter().zip(bufs.part_indices.iter()) {
                self.scatter_parts[usize::from(p)].keys.push(key);
            }
            for (ci, resolved) in bufs.resolved_scatter.iter().enumerate() {
                resolved.scatter_by_row_indices(
                    tail_rows,
                    &bufs.part_indices,
                    &mut self.scatter_parts,
                    ci,
                );
            }
        }
        Ok(())
    }

    /// Accumulates `NULL`-key rows for single-column nullable fixed keys into the
    /// dedicated 1-slot `null_acc` (and optional `null_distinct` streams).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reading aggregate inputs or dictionary decoding fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "single-column NULL side-accumulator ingestion reusing resolved scatter columns"
    )]
    pub(crate) fn ingest_null_rows(
        &mut self,
        null_rows: &[u32],
        seg: &DecodedSegment,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut SegmentScratchBufs,
        resolved_ready: bool,
    ) -> DataFusionResult<()> {
        if null_rows.is_empty() {
            return Ok(());
        }
        if self.null_acc.is_none() {
            self.null_acc = Some(aggs.iter().map(AccSlot::init).collect());
            for (agg_idx, agg) in aggs.iter().enumerate() {
                if let AggKind::CountDistinct {
                    proj_col,
                    input_type,
                } = agg
                    && let Some(val_kind) = DistinctValKind::from_data_type(input_type)
                {
                    self.null_distinct
                        .push(DistinctStreamAny::new(agg_idx, *proj_col, val_kind, true));
                }
            }
        }
        if !resolved_ready && self.num_aggs > 0 && !scatter_spec.cols.is_empty() {
            bufs.resolve_scatter_for_segment(seg, scatter_spec, scratch)?;
        }
        let accs = self.null_acc.as_mut().expect("null_acc initialized");
        let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
        for &r in null_rows {
            let r = r as usize;
            for (ai, kind) in aggs.iter().enumerate() {
                let col = scatter_spec.agg_to_col[ai].map(|ci| &bufs.resolved_scatter[ci]);
                accs[ai].update_from_resolved(kind, col, r, &store);
            }
        }
        for ds in &mut self.null_distinct {
            ds.ingest_segment_global_subset(
                null_rows,
                seg,
                scratch,
                &mut bufs.i64_buf,
                &mut bufs.valid_buf,
                &mut bufs.aux_str_buf,
            )?;
        }
        Ok(())
    }

    /// Ingests one pre-aggregated dictionary code run `(key, hash, active_idx, count)`
    /// into the worker's L2 table (reusing L2 allocations on flush), updating every
    /// aggregate slot from `pre_resolved` with zero per-code dictionary lookups.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal hot-path pre-resolved dict co-pre-agg helper"
    )]
    pub(crate) fn ingest_pre_resolved_dict_run(
        &mut self,
        key_hash: (K, u64),
        active_idx: Option<usize>,
        count: u64,
        aggs: &[AggKind],
        pre_resolved: &[PreResolvedDictAgg],
        dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        let (key, hash) = key_hash;
        if count == 0 {
            return;
        }
        let slot_idx = self.l2_get_or_insert(key, hash, aggs, dicts, arena);
        if self.num_aggs > 0 {
            let base = slot_idx * self.num_aggs;
            if let Some(aidx) = active_idx {
                let store = StrStore::single(dicts, arena.as_slice());
                for (ai, pre) in pre_resolved.iter().enumerate() {
                    self.l2_accs[base + ai].update_from_pre_resolved_dict(pre, aidx, count, &store);
                }
            } else {
                // Null dictionary code: only CountStar increments; all other aggs ignore NULL.
                for (ai, kind) in aggs.iter().enumerate() {
                    if matches!(kind, AggKind::CountStar) {
                        self.l2_accs[base + ai].add_count(count);
                    }
                }
            }
        }
        if self.l2_keys.len() >= PHASE1_L2_MAX_ENTRIES {
            self.flush_l2_to_parts(true);
        }
    }

    /// Ingests a pre-aggregated run `(key, hash, count)` for count-star / empty
    /// aggregates (used by L1 single-column dictionary code pre-aggregation).
    #[inline]
    pub(crate) fn ingest_count_run(
        &mut self,
        key: K,
        hash: u64,
        mut count: u64,
        aggs: &[AggKind],
        dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        if count == 0 {
            return;
        }
        if !self.scattered_mode {
            let slot_idx = self.l2_get_or_insert(key, hash, aggs, dicts, arena);
            if self.num_aggs > 0 {
                let base = slot_idx * self.num_aggs;
                for ai in 0..self.num_aggs {
                    self.l2_accs[base + ai].add_count(count);
                }
            }
            if self.l2_keys.len() >= PHASE1_L2_MAX_ENTRIES {
                self.flush_l2_to_parts(false);
                self.scattered_mode = true;
            }
            return;
        }
        let p = usize::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
            .expect("partition index fits in usize");
        while count > 0 {
            let chunk = u16::try_from(count.min(u64::from(u16::MAX))).expect("clamped to u16");
            if self.scatter_parts[p].keys.len() == self.scatter_parts[p].keys.capacity() {
                self.roll_scatter_block(p, 1);
            }
            let part = &mut self.scatter_parts[p];
            part.keys.push(key);
            part.run_lens.push(chunk);
            count -= u64::from(chunk);
        }
    }

    /// Probes or inserts `(key, hash)` in the worker's L2 pre-aggregation table,
    /// using the 1-register RLE cache first.
    #[inline]
    fn l2_get_or_insert(
        &mut self,
        key: K,
        hash: u64,
        aggs: &[AggKind],
        dicts: &[BorrowedDict],
        arena: &StrArena,
    ) -> usize {
        let store = StrStore::single(dicts, arena.as_slice());
        if let Some((last_k, last_slot)) = self.rle_last
            && last_k.eq_key(key, &store)
        {
            return last_slot;
        }
        let th = table_hash(hash);
        let next_idx = u32::try_from(self.l2_keys.len()).expect("L2 keys fit in u32");
        let keys_ref: &[K] = &self.l2_keys;
        let hashes_ref: &[u64] = &self.l2_hashes;
        let (&mut idx, inserted) = self.l2_table.get_or_insert_with(
            th,
            |&slot| {
                let s = slot as usize;
                hashes_ref[s] == hash && keys_ref[s].eq_key(key, &store)
            },
            |&slot| table_hash(hashes_ref[slot as usize]),
            || next_idx,
        );
        if inserted {
            self.l2_keys.push(key);
            self.l2_hashes.push(hash);
            for kind in aggs {
                self.l2_accs.push(AccSlot::init(kind));
            }
        }
        let slot = idx as usize;
        self.rle_last = Some((key, slot));
        slot
    }

    /// Flushes the worker's L2 table into per-partition [`FlushedPart`] chunks.
    ///
    /// When `keep_alloc` is `true`, retains the L2 table and vector capacities
    /// via `.clear()` so repeated L2 flushes avoid reallocation churn.
    fn flush_l2_to_parts(&mut self, keep_alloc: bool) {
        if self.l2_keys.is_empty() {
            return;
        }
        let mut by_part: [FlushedPart<K>; NUM_PARTITIONS] = std::array::from_fn(|_| FlushedPart {
            keys: Vec::new(),
            accs: Vec::new(),
        });
        for (i, (&k, &h)) in self.l2_keys.iter().zip(&self.l2_hashes).enumerate() {
            let p = usize::try_from(h & ((NUM_PARTITIONS - 1) as u64))
                .expect("partition index fits in usize");
            by_part[p].keys.push(k);
            if self.num_aggs > 0 {
                let base = i * self.num_aggs;
                by_part[p]
                    .accs
                    .extend_from_slice(&self.l2_accs[base..base + self.num_aggs]);
            }
        }
        for (p, chunk) in by_part.into_iter().enumerate() {
            if !chunk.keys.is_empty() {
                self.flushed_parts[p].push(chunk);
            }
        }
        if keep_alloc {
            self.l2_table.clear();
            self.l2_keys.clear();
            self.l2_hashes.clear();
            self.l2_accs.clear();
        } else {
            self.l2_table = FlatTagTable::new();
            self.l2_keys = Vec::new();
            self.l2_hashes = Vec::new();
            self.l2_accs = Vec::new();
        }
        self.rle_last = None;
    }

    /// Decodes any compressed `OnPair` [`GermanStr`] keys or distinct values inside
    /// this worker's already-flushed state into `arena` (tagged with `arena_id`) and
    /// re-routes moved rows to their true UTF-8 radix partition `0..16`, adding
    /// `extra_base_bytes` (e.g. `FixedPlusStr::empty_str`) to every reservation sync.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if `OnPair` decompression or memory reservation fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal mixed-dict reconciliation helper tracking exact worker reservation"
    )]
    pub(crate) fn redecode_compressed<'a>(
        &mut self,
        store: &StrStore<'a>,
        decoder: &mut StrOutputDecoder<'a>,
        arena: &mut StrArena,
        arena_id: u16,
        hasher: &LocalByteHasher,
        tracked: &mut TrackedReservation,
        extra_base_bytes: usize,
    ) -> DataFusionResult<()> {
        let num_aggs = self.num_aggs;
        let mut moved_flushed: [Vec<FlushedPart<K>>; NUM_PARTITIONS] =
            std::array::from_fn(|_| Vec::new());
        let mut moved_scattered: [Vec<PartitionScatter<K>>; NUM_PARTITIONS] =
            std::array::from_fn(|_| Vec::new());

        // 1. Flushed L2 chunks.
        for (p, chunks) in self.flushed_parts.iter_mut().enumerate() {
            for chunk in chunks.iter_mut() {
                let mut by_part: [FlushedPart<K>; NUM_PARTITIONS] =
                    std::array::from_fn(|_| FlushedPart {
                        keys: Vec::new(),
                        accs: Vec::new(),
                    });
                let mut any_moved = false;
                let mut kept_keys = Vec::new();
                let mut kept_accs = Vec::new();
                for i in 0..chunk.keys.len() {
                    let k = chunk.keys[i];
                    let (new_k, new_h, changed) =
                        k.redecode_compressed(store, decoder, arena, arena_id, hasher)?;
                    let dst_p = if changed {
                        usize::try_from(new_h & ((NUM_PARTITIONS - 1) as u64))
                            .expect("partition index fits in usize")
                    } else {
                        p
                    };
                    if dst_p != p {
                        if !any_moved {
                            kept_keys.extend_from_slice(&chunk.keys[..i]);
                            if num_aggs > 0 {
                                kept_accs.extend_from_slice(&chunk.accs[..i * num_aggs]);
                            }
                            any_moved = true;
                        }
                        by_part[dst_p].keys.push(new_k);
                        if num_aggs > 0 {
                            let base = i * num_aggs;
                            by_part[dst_p]
                                .accs
                                .extend_from_slice(&chunk.accs[base..base + num_aggs]);
                        }
                    } else if any_moved {
                        kept_keys.push(new_k);
                        if num_aggs > 0 {
                            let base = i * num_aggs;
                            kept_accs.extend_from_slice(&chunk.accs[base..base + num_aggs]);
                        }
                    } else if changed {
                        chunk.keys[i] = new_k;
                    }
                }
                if any_moved {
                    chunk.keys = kept_keys;
                    chunk.accs = kept_accs;
                    for (dst_p, fp) in by_part.into_iter().enumerate() {
                        if !fp.keys.is_empty() {
                            moved_flushed[dst_p].push(fp);
                        }
                    }
                }
            }
        }
        for (dst_p, chunks) in moved_flushed.into_iter().enumerate() {
            self.flushed_parts[dst_p].extend(chunks);
        }
        tracked.sync(
            self.allocated_bytes()
                .saturating_add(arena.allocated_bytes())
                .saturating_add(extra_base_bytes),
        )?;

        // 2. Completed + active scatter blocks (syncing incrementally per block).
        let mut moved_scattered_bytes = 0usize;
        for p in 0..NUM_PARTITIONS {
            let block_count = self.completed_scatter_parts[p].len();
            for bi in 0..block_count {
                redecode_scatter_block(
                    p,
                    &mut self.completed_scatter_parts[p][bi],
                    &mut moved_scattered,
                    &mut moved_scattered_bytes,
                    store,
                    decoder,
                    arena,
                    arena_id,
                    hasher,
                )?;
                tracked.sync(
                    self.allocated_bytes()
                        .saturating_add(moved_scattered_bytes)
                        .saturating_add(arena.allocated_bytes())
                        .saturating_add(extra_base_bytes),
                )?;
            }
        }
        for p in 0..NUM_PARTITIONS {
            redecode_scatter_block(
                p,
                &mut self.scatter_parts[p],
                &mut moved_scattered,
                &mut moved_scattered_bytes,
                store,
                decoder,
                arena,
                arena_id,
                hasher,
            )?;
            tracked.sync(
                self.allocated_bytes()
                    .saturating_add(moved_scattered_bytes)
                    .saturating_add(arena.allocated_bytes())
                    .saturating_add(extra_base_bytes),
            )?;
        }
        for (dst_p, blocks) in moved_scattered.into_iter().enumerate() {
            self.completed_scatter_parts[dst_p].extend(blocks);
        }
        tracked.sync(
            self.allocated_bytes()
                .saturating_add(arena.allocated_bytes())
                .saturating_add(extra_base_bytes),
        )?;

        // 3. Grouped COUNT(DISTINCT) streams (syncing incrementally per stream).
        let ds_count = self.distinct_streams.len();
        for di in 0..ds_count {
            self.distinct_streams[di]
                .redecode_compressed(store, decoder, arena, arena_id, hasher)?;
            tracked.sync(
                self.allocated_bytes()
                    .saturating_add(arena.allocated_bytes())
                    .saturating_add(extra_base_bytes),
            )?;
        }
        let nd_count = self.null_distinct.len();
        for di in 0..nd_count {
            self.null_distinct[di]
                .redecode_compressed_global(store, decoder, arena, arena_id, hasher)?;
            tracked.sync(
                self.allocated_bytes()
                    .saturating_add(arena.allocated_bytes())
                    .saturating_add(extra_base_bytes),
            )?;
        }
        tracked.sync_exact(
            self.allocated_bytes()
                .saturating_add(arena.allocated_bytes())
                .saturating_add(extra_base_bytes),
        )
    }

    /// Flushes any remaining L2 entries, tags all arena-backed [`GermanStr`]s with
    /// `worker_idx`, and returns the 16-partition chunks for Phase 2 handoff.
    pub(crate) fn finish(mut self, worker_idx: u16, aggs: &[AggKind]) -> FinishedWorkerParts<K> {
        self.flush_l2_to_parts(false);
        for part_chunks in &mut self.flushed_parts {
            for chunk in part_chunks.iter_mut() {
                for k in &mut chunk.keys {
                    *k = k.tag_arena_id(worker_idx);
                }
                if self.num_aggs > 0 {
                    for g in 0..chunk.keys.len() {
                        let base = g * self.num_aggs;
                        for (ai, kind) in aggs.iter().enumerate() {
                            chunk.accs[base + ai].tag_arena_id(kind, worker_idx);
                        }
                    }
                }
            }
        }
        for (p, mut active) in self.scatter_parts.into_iter().enumerate() {
            for sp in &mut self.completed_scatter_parts[p] {
                sp.tag_arena_id(worker_idx);
            }
            if !active.keys.is_empty() {
                active.tag_arena_id(worker_idx);
                self.completed_scatter_parts[p].push(active);
            }
        }
        let distinct_out = self
            .distinct_streams
            .into_iter()
            .map(|ds| ds.finish(worker_idx))
            .collect();
        if let Some(accs) = self.null_acc.as_mut() {
            for (ai, kind) in aggs.iter().enumerate() {
                accs[ai].tag_arena_id(kind, worker_idx);
            }
        }
        let null_distinct_out = self
            .null_distinct
            .into_iter()
            .map(|ds| ds.finish(worker_idx))
            .collect();
        FinishedWorkerParts {
            flushed: self.flushed_parts,
            scattered: self.completed_scatter_parts,
            distinct: distinct_out,
            null_acc: self.null_acc,
            null_distinct: null_distinct_out,
        }
    }
}

/// Re-decodes compressed `OnPair` keys inside one [`PartitionScatter`] block
/// belonging to partition `p`, appending any moved rows into `moved_scattered`
/// and adding their heap bytes to `moved_scattered_bytes`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if `OnPair` decompression fails.
#[expect(
    clippy::too_many_arguments,
    reason = "internal per-block scatter redecode helper"
)]
fn redecode_scatter_block<'a, K: GroupKey>(
    p: usize,
    sp: &mut PartitionScatter<K>,
    moved_scattered: &mut [Vec<PartitionScatter<K>>; NUM_PARTITIONS],
    moved_scattered_bytes: &mut usize,
    store: &StrStore<'a>,
    decoder: &mut StrOutputDecoder<'a>,
    arena: &mut StrArena,
    arena_id: u16,
    hasher: &LocalByteHasher,
) -> DataFusionResult<()> {
    if sp.keys.is_empty() {
        return Ok(());
    }
    let mut by_part: [PartitionScatter<K>; NUM_PARTITIONS] =
        std::array::from_fn(|_| PartitionScatter {
            keys: Vec::new(),
            run_lens: Vec::new(),
            cols: sp
                .cols
                .iter()
                .map(TypedScatterCol::new_empty_like)
                .collect(),
        });
    let mut any_moved = false;
    let mut kept_keys = Vec::new();
    let mut kept_run_lens = Vec::new();
    let mut kept_cols: Vec<TypedScatterCol> = Vec::new();
    let has_rle = !sp.run_lens.is_empty();
    for i in 0..sp.keys.len() {
        let k = sp.keys[i];
        let (new_k, new_h, changed) =
            k.redecode_compressed(store, decoder, arena, arena_id, hasher)?;
        let dst_p = if changed {
            usize::try_from(new_h & ((NUM_PARTITIONS - 1) as u64))
                .expect("partition index fits in usize")
        } else {
            p
        };
        if dst_p != p {
            if !any_moved {
                kept_keys.extend_from_slice(&sp.keys[..i]);
                if has_rle {
                    kept_run_lens.extend_from_slice(&sp.run_lens[..i]);
                }
                kept_cols = sp
                    .cols
                    .iter()
                    .map(TypedScatterCol::new_empty_like)
                    .collect();
                for r in 0..i {
                    for (ci, col) in kept_cols.iter_mut().enumerate() {
                        col.push_row_from(&sp.cols[ci], r);
                    }
                }
                any_moved = true;
            }
            by_part[dst_p].keys.push(new_k);
            if has_rle {
                by_part[dst_p].run_lens.push(sp.run_lens[i]);
            }
            for (ci, col) in by_part[dst_p].cols.iter_mut().enumerate() {
                col.push_row_from(&sp.cols[ci], i);
            }
        } else if any_moved {
            kept_keys.push(new_k);
            if has_rle {
                kept_run_lens.push(sp.run_lens[i]);
            }
            for (ci, col) in kept_cols.iter_mut().enumerate() {
                col.push_row_from(&sp.cols[ci], i);
            }
        } else if changed {
            sp.keys[i] = new_k;
        }
    }
    if any_moved {
        sp.keys = kept_keys;
        sp.run_lens = kept_run_lens;
        sp.cols = kept_cols;
        for (dst_p, msp) in by_part.into_iter().enumerate() {
            if !msp.keys.is_empty() {
                *moved_scattered_bytes =
                    moved_scattered_bytes.saturating_add(msp.allocated_bytes());
                moved_scattered[dst_p].push(msp);
            }
        }
    }
    Ok(())
}

/// Narrow `u64` or wide `u128` worker state for `FixedPlusStr`'s empty-string
/// (`""`) split, using `u64` whenever `fixed_schema.total_bits <= 64` to halve
/// key bandwidth on empty-string-heavy queries.
pub(crate) enum EmptyStrKeyState {
    /// Packed fixed key fits in `<= 64` bits.
    U64(WorkerKeyState<u64>),
    /// Packed fixed key requires `65..=128` bits.
    U128(WorkerKeyState<u128>),
}

impl EmptyStrKeyState {
    /// Creates an empty-string side state matching `narrow_u64`.
    fn new(narrow_u64: bool, aggs: &[AggKind], scatter_spec: &ScatterSpec) -> Self {
        if narrow_u64 {
            Self::U64(WorkerKeyState::new(aggs, scatter_spec, false))
        } else {
            Self::U128(WorkerKeyState::new(aggs, scatter_spec, false))
        }
    }

    /// Flushes L2 pre-aggregation table into partitioned `flushed_parts`.
    fn flush_l2_to_parts(&mut self, keep_l2_cap: bool) {
        match self {
            Self::U64(s) => s.flush_l2_to_parts(keep_l2_cap),
            Self::U128(s) => s.flush_l2_to_parts(keep_l2_cap),
        }
    }

    /// Estimates heap bytes retained by this empty-string side state.
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::U64(s) => s.allocated_bytes(),
            Self::U128(s) => s.allocated_bytes(),
        }
    }
}

/// Narrow `u64` or wide `u128` Phase 1 partition slots for `FixedPlusStr`'s
/// empty-string (`""`) side.
pub(crate) enum EmptyStrPhase1Parts {
    /// 64-bit empty-string side partitions (`total_bits <= 64`).
    U64(Box<[PartitionSlot<u64>; NUM_PARTITIONS]>),
    /// 128-bit empty-string side partitions (`total_bits > 64`).
    U128(Box<[PartitionSlot<u128>; NUM_PARTITIONS]>),
}

/// Unified Phase 1 worker state across all 7 orthogonal [`KeyLayout`]s and
/// optional [`LockedKeys`] semi-join mode.
pub(crate) enum WorkerState {
    /// Global aggregation (0 GROUP BY keys).
    Empty {
        /// Single global accumulator row (`len == aggs.len()`).
        accs: Vec<AccSlot>,
        /// Isolated global `COUNT(DISTINCT)` streams (partitioned by value hash).
        distinct: Vec<DistinctStreamAny<()>>,
    },
    /// `u32` fixed-width key state.
    FixedU32(WorkerKeyState<u32>),
    /// `u64` fixed-width key state.
    FixedU64(WorkerKeyState<u64>),
    /// `u128` fixed-width key state.
    FixedU128(WorkerKeyState<u128>),
    /// Single [`HashedGermanStr`] (or `RowBytes`) key state.
    GermanStr(WorkerKeyState<HashedGermanStr>),
    /// `FixedPlusStr` with lazy empty-varlen (`""`) split structurally distinct from `NULL`.
    FixedPlusStr {
        /// Main `(u128, HashedGermanStr)` state for `NULL` and non-empty strings.
        main: WorkerKeyState<(u128, HashedGermanStr)>,
        /// Lazily allocated pure-fixed (`u64` when `<= 64` bits, else `u128`) state
        /// allocated ONLY when `""` is observed.
        empty_str: Option<Box<EmptyStrKeyState>>,
    },
    /// Semi-join locked-keys mode (`K` fixed slots indexed `0..K`).
    Locked {
        /// Shared immutable locked keys.
        locked: Arc<LockedKeys>,
        /// Flat accumulator slots (`K * num_aggs`).
        accs: Vec<AccSlot>,
        /// Per-slot presence flag (`true` if at least 1 row matched this locked key).
        seen: Vec<bool>,
    },
}

impl WorkerState {
    /// Flushes any pending cross-segment L1 dictionary pre-aggregation accumulated
    /// in `bufs` into `self`.
    ///
    /// Must be called after the worker's final segment (before `dict_cache.clear()`
    /// and `flush_l2()`), and is automatically called on dictionary switch or
    /// fallback to row-wise ingestion.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
    pub(crate) fn flush_pending_dict_pre_agg(
        &mut self,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut SegmentScratchBufs,
    ) -> DataFusionResult<()> {
        let Some(target) = bufs.pending_dict_target.take() else {
            return Ok(());
        };
        let Self::GermanStr(state) = self else {
            for &c32 in &bufs.active_codes {
                bufs.dict_counts[c32 as usize] = 0;
            }
            bufs.active_codes.clear();
            return Ok(());
        };
        flush_pending_dict_target_into(state, &target, aggs, scratch, bufs)
    }

    /// Flushes any remaining L2 pre-aggregation tables into partitioned `flushed_parts`
    /// and releases L2 heap buffers so `allocated_bytes()` matches the handoff state.
    pub(crate) fn flush_l2(&mut self) {
        match self {
            Self::Empty { .. } | Self::Locked { .. } => {}
            Self::FixedU32(s) => s.flush_l2_to_parts(false),
            Self::FixedU64(s) => s.flush_l2_to_parts(false),
            Self::FixedU128(s) => s.flush_l2_to_parts(false),
            Self::GermanStr(s) => s.flush_l2_to_parts(false),
            Self::FixedPlusStr { main, empty_str } => {
                main.flush_l2_to_parts(false);
                if let Some(es) = empty_str.as_mut() {
                    es.flush_l2_to_parts(false);
                }
            }
        }
    }

    /// Re-decodes any compressed `OnPair` [`GermanStr`] keys or distinct values in
    /// this worker's state into `arena` (tagged with `arena_id`) and updates `tracked`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if `OnPair` decompression or memory reservation fails.
    pub(crate) fn redecode_compressed<'a>(
        &mut self,
        store: &StrStore<'a>,
        decoder: &mut StrOutputDecoder<'a>,
        arena: &mut StrArena,
        arena_id: u16,
        hasher: &LocalByteHasher,
        tracked: &mut TrackedReservation,
    ) -> DataFusionResult<()> {
        match self {
            Self::Empty { accs, distinct } => {
                let acc_bytes = accs.capacity() * size_of::<AccSlot>();
                for di in 0..distinct.len() {
                    distinct[di]
                        .redecode_compressed_global(store, decoder, arena, arena_id, hasher)?;
                    let dist_bytes: usize = distinct
                        .iter()
                        .map(DistinctStreamAny::allocated_bytes)
                        .sum();
                    tracked.sync(
                        acc_bytes
                            .saturating_add(dist_bytes)
                            .saturating_add(arena.allocated_bytes()),
                    )?;
                }
                tracked.sync_exact(
                    self.allocated_bytes()
                        .saturating_add(arena.allocated_bytes()),
                )
            }
            Self::FixedU32(s) => {
                s.redecode_compressed(store, decoder, arena, arena_id, hasher, tracked, 0)
            }
            Self::FixedU64(s) => {
                s.redecode_compressed(store, decoder, arena, arena_id, hasher, tracked, 0)
            }
            Self::FixedU128(s) => {
                s.redecode_compressed(store, decoder, arena, arena_id, hasher, tracked, 0)
            }
            Self::GermanStr(s) => {
                s.redecode_compressed(store, decoder, arena, arena_id, hasher, tracked, 0)
            }
            Self::FixedPlusStr { main, empty_str } => {
                let empty_bytes = empty_str
                    .as_deref()
                    .map_or(0, EmptyStrKeyState::allocated_bytes);
                main.redecode_compressed(
                    store,
                    decoder,
                    arena,
                    arena_id,
                    hasher,
                    tracked,
                    empty_bytes,
                )
            }
            Self::Locked { .. } => Ok(()),
        }
    }

    /// Creates a new worker state matching `layout`, `aggs`, `scatter_spec`, and
    /// optional `locked_keys`.
    pub(crate) fn new(
        layout: &KeyLayout,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        locked_keys: Option<Arc<LockedKeys>>,
    ) -> Self {
        if let Some(locked) = locked_keys {
            let k = locked.len();
            let mut accs = Vec::with_capacity(k * aggs.len());
            for _ in 0..k {
                for a in aggs {
                    accs.push(AccSlot::init(a));
                }
            }
            return Self::Locked {
                locked,
                accs,
                seen: vec![false; k],
            };
        }
        match layout {
            KeyLayout::Empty => {
                let mut distinct = Vec::new();
                for (agg_idx, agg) in aggs.iter().enumerate() {
                    if let AggKind::CountDistinct {
                        proj_col,
                        input_type,
                    } = agg
                        && let Some(val_kind) = DistinctValKind::from_data_type(input_type)
                    {
                        distinct.push(DistinctStreamAny::new(agg_idx, *proj_col, val_kind, true));
                    }
                }
                Self::Empty {
                    accs: aggs.iter().map(AccSlot::init).collect(),
                    distinct,
                }
            }
            KeyLayout::FixedU32(_) => {
                Self::FixedU32(WorkerKeyState::new(aggs, scatter_spec, false))
            }
            KeyLayout::FixedU64(_) => {
                Self::FixedU64(WorkerKeyState::new(aggs, scatter_spec, false))
            }
            KeyLayout::FixedU128(_) => {
                Self::FixedU128(WorkerKeyState::new(aggs, scatter_spec, false))
            }
            KeyLayout::GermanStr(_) | KeyLayout::RowBytes(_) => {
                Self::GermanStr(WorkerKeyState::new(aggs, scatter_spec, false))
            }
            KeyLayout::FixedPlusStr(_) => Self::FixedPlusStr {
                main: WorkerKeyState::new(aggs, scatter_spec, false),
                empty_str: None,
            },
        }
    }

    /// Estimates heap bytes retained by this worker state.
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::Empty { accs, distinct } => {
                accs.capacity() * size_of::<AccSlot>()
                    + distinct
                        .iter()
                        .map(DistinctStreamAny::allocated_bytes)
                        .sum::<usize>()
            }
            Self::FixedU32(s) => s.allocated_bytes(),
            Self::FixedU64(s) => s.allocated_bytes(),
            Self::FixedU128(s) => s.allocated_bytes(),
            Self::GermanStr(s) => s.allocated_bytes(),
            Self::FixedPlusStr { main, empty_str } => {
                main.allocated_bytes()
                    + empty_str
                        .as_deref()
                        .map_or(0, EmptyStrKeyState::allocated_bytes)
            }
            Self::Locked { accs, seen, .. } => {
                accs.capacity() * size_of::<AccSlot>() + seen.capacity()
            }
        }
    }

    /// Ingests an entire [`DecodedSegment`] into this worker state, resolving
    /// segment-level key views once outside the row loop.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if decoding, row conversion, or reservation fails.
    pub(crate) fn ingest_segment(
        &mut self,
        layout: &KeyLayout,
        seg: &DecodedSegment,
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut SegmentScratchBufs,
    ) -> DataFusionResult<()> {
        if seg.len == 0 {
            return Ok(());
        }
        match (self, layout) {
            (Self::Empty { accs, distinct }, KeyLayout::Empty) => {
                for (ai, kind) in aggs.iter().enumerate() {
                    accs[ai].update_from_segment_batch(kind, seg, scratch, bufs)?;
                }
                for ds in distinct.iter_mut() {
                    ds.ingest_segment_global(
                        seg,
                        scratch,
                        &mut bufs.seen_gen,
                        &mut bufs.gen_counter,
                        &mut bufs.i64_buf,
                        &mut bufs.valid_buf,
                        &mut bufs.aux_str_buf,
                    )?;
                }
            }
            (Self::FixedU32(state), KeyLayout::FixedU32(schema)) => {
                let has_nulls = schema.pack_segment_u128_with_nulls(
                    seg,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut bufs.fixed_keys,
                    &mut bufs.key_valid_buf,
                )?;
                let mut khs = std::mem::take(&mut bufs.u32_khs);
                khs.clear();
                if has_nulls {
                    let mut non_null_rows = std::mem::take(&mut bufs.row_indices_a);
                    let mut null_rows = std::mem::take(&mut bufs.row_indices_b);
                    non_null_rows.clear();
                    null_rows.clear();
                    khs.reserve(bufs.fixed_keys.len());
                    non_null_rows.reserve(bufs.fixed_keys.len());
                    for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                        let r32 = u32::try_from(r).expect("segment row fits in u32");
                        if bufs.key_valid_buf[r] != 0 {
                            let k = u32::try_from(w).expect("FixedU32 fits in u32");
                            khs.push((k, mix_u64(u64::from(k))));
                            non_null_rows.push(r32);
                        } else {
                            null_rows.push(r32);
                        }
                    }
                    let mut resolved_ready = false;
                    if !scatter_spec.cols.is_empty() && !aggs.is_empty() {
                        bufs.resolve_scatter_for_segment(seg, scatter_spec, scratch)?;
                        resolved_ready = true;
                    }
                    let res_nn = state.ingest_segment_subset(
                        &non_null_rows,
                        &khs,
                        seg,
                        aggs,
                        scatter_spec,
                        scratch,
                        bufs,
                        resolved_ready,
                    );
                    let res_null = if res_nn.is_ok() {
                        state.ingest_null_rows(
                            &null_rows,
                            seg,
                            aggs,
                            scatter_spec,
                            scratch,
                            bufs,
                            resolved_ready,
                        )
                    } else {
                        Ok(())
                    };
                    bufs.u32_khs = khs;
                    bufs.row_indices_a = non_null_rows;
                    bufs.row_indices_b = null_rows;
                    res_nn?;
                    res_null?;
                } else if state.scattered_mode && state.distinct_streams.is_empty() {
                    bufs.u32_khs = khs;
                    let fixed_keys = std::mem::take(&mut bufs.fixed_keys);
                    let res = state.scatter_fixed_segment_fused(
                        &fixed_keys,
                        seg,
                        scatter_spec,
                        scratch,
                        bufs,
                        |w| u32::try_from(w).expect("FixedU32 fits in u32"),
                        |k| mix_u64(u64::from(k)),
                    );
                    bufs.fixed_keys = fixed_keys;
                    res?;
                } else {
                    khs.reserve(bufs.fixed_keys.len());
                    for &w in &bufs.fixed_keys {
                        let k = u32::try_from(w).expect("FixedU32 fits in u32");
                        khs.push((k, mix_u64(u64::from(k))));
                    }
                    let res =
                        state.ingest_segment_rows(&khs, seg, aggs, scatter_spec, scratch, bufs);
                    bufs.u32_khs = khs;
                    res?;
                }
            }
            (Self::FixedU64(state), KeyLayout::FixedU64(schema)) => {
                let has_nulls = schema.pack_segment_u128_with_nulls(
                    seg,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut bufs.fixed_keys,
                    &mut bufs.key_valid_buf,
                )?;
                let mut khs = std::mem::take(&mut bufs.u64_khs);
                khs.clear();
                if has_nulls {
                    let mut non_null_rows = std::mem::take(&mut bufs.row_indices_a);
                    let mut null_rows = std::mem::take(&mut bufs.row_indices_b);
                    non_null_rows.clear();
                    null_rows.clear();
                    khs.reserve(bufs.fixed_keys.len());
                    non_null_rows.reserve(bufs.fixed_keys.len());
                    for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                        let r32 = u32::try_from(r).expect("segment row fits in u32");
                        if bufs.key_valid_buf[r] != 0 {
                            let k = u64::try_from(w).expect("FixedU64 fits in u64");
                            khs.push((k, mix_u64(k)));
                            non_null_rows.push(r32);
                        } else {
                            null_rows.push(r32);
                        }
                    }
                    let mut resolved_ready = false;
                    if !scatter_spec.cols.is_empty() && !aggs.is_empty() {
                        bufs.resolve_scatter_for_segment(seg, scatter_spec, scratch)?;
                        resolved_ready = true;
                    }
                    let res_nn = state.ingest_segment_subset(
                        &non_null_rows,
                        &khs,
                        seg,
                        aggs,
                        scatter_spec,
                        scratch,
                        bufs,
                        resolved_ready,
                    );
                    let res_null = if res_nn.is_ok() {
                        state.ingest_null_rows(
                            &null_rows,
                            seg,
                            aggs,
                            scatter_spec,
                            scratch,
                            bufs,
                            resolved_ready,
                        )
                    } else {
                        Ok(())
                    };
                    bufs.u64_khs = khs;
                    bufs.row_indices_a = non_null_rows;
                    bufs.row_indices_b = null_rows;
                    res_nn?;
                    res_null?;
                } else if state.scattered_mode && state.distinct_streams.is_empty() {
                    bufs.u64_khs = khs;
                    let fixed_keys = std::mem::take(&mut bufs.fixed_keys);
                    let res = state.scatter_fixed_segment_fused(
                        &fixed_keys,
                        seg,
                        scatter_spec,
                        scratch,
                        bufs,
                        |w| u64::try_from(w).expect("FixedU64 fits in u64"),
                        mix_u64,
                    );
                    bufs.fixed_keys = fixed_keys;
                    res?;
                } else {
                    khs.reserve(bufs.fixed_keys.len());
                    for &w in &bufs.fixed_keys {
                        let k = u64::try_from(w).expect("FixedU64 fits in u64");
                        khs.push((k, mix_u64(k)));
                    }
                    let res =
                        state.ingest_segment_rows(&khs, seg, aggs, scatter_spec, scratch, bufs);
                    bufs.u64_khs = khs;
                    res?;
                }
            }
            (Self::FixedU128(state), KeyLayout::FixedU128(schema)) => {
                schema.pack_segment_u128(
                    seg,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut bufs.fixed_keys,
                )?;
                if state.scattered_mode && state.distinct_streams.is_empty() {
                    let fixed_keys = std::mem::take(&mut bufs.fixed_keys);
                    let res = state.scatter_fixed_segment_fused(
                        &fixed_keys,
                        seg,
                        scatter_spec,
                        scratch,
                        bufs,
                        |w| w,
                        mix_u128,
                    );
                    bufs.fixed_keys = fixed_keys;
                    res?;
                } else {
                    let mut khs = std::mem::take(&mut bufs.u128_khs);
                    khs.clear();
                    khs.reserve(bufs.fixed_keys.len());
                    for &k in &bufs.fixed_keys {
                        khs.push((k, super::german_str::mix_u128(k)));
                    }
                    let res =
                        state.ingest_segment_rows(&khs, seg, aggs, scatter_spec, scratch, bufs);
                    bufs.u128_khs = khs;
                    res?;
                }
            }
            (Self::GermanStr(state), KeyLayout::GermanStr(schema)) => {
                // Cross-segment L1 dict-code pre-aggregation (both CountStar-only and
                // Same-Dict Co-Pre-Aggregation where all aggregate inputs share the key's
                // Dict codes). Accumulates counts across consecutive segments sharing the
                // exact same `(key_values, agg_values...)` dictionaries and flushes ONCE
                // per dictionary instead of once per segment.
                if state.distinct_streams.is_empty()
                    && let VortexColumn::Dict {
                        codes,
                        codes_validity,
                        values,
                        offset,
                        ..
                    } = &seg.columns[schema.proj_col]
                {
                    let is_count_star_only = aggs.iter().all(|a| matches!(a, AggKind::CountStar));
                    let all_same_dict = !is_count_star_only
                        && aggs_share_same_dict(aggs, seg, codes, *offset, codes_validity);
                    if is_count_star_only || all_same_dict {
                        let off = *offset;
                        let dict_len = values.len();
                        let max_dict = 262_144;
                        if dict_len <= max_dict {
                            let same_target = bufs
                                .pending_dict_target
                                .as_ref()
                                .is_some_and(|t| t.matches(values, is_count_star_only, aggs, seg));
                            if !same_target {
                                if let Some(prev) = bufs.pending_dict_target.take() {
                                    flush_pending_dict_target_into(
                                        state, &prev, aggs, scratch, bufs,
                                    )?;
                                }
                                bufs.pending_dict_target = Some(PendingDictTarget::from_segment(
                                    values,
                                    is_count_star_only,
                                    aggs,
                                    seg,
                                ));
                            }
                            if bufs.dict_counts.len() < dict_len {
                                bufs.dict_counts.resize(dict_len, 0);
                            }
                            let mut seg_nulls = 0u64;
                            if codes_validity.all_true() {
                                visit_dict_codes(codes, off, seg.len, scratch.ctx, |_, code| {
                                    if bufs.dict_counts[code] == 0 {
                                        bufs.active_codes.push(
                                            u32::try_from(code).expect("dict code fits in u32"),
                                        );
                                    }
                                    bufs.dict_counts[code] += 1;
                                })?;
                            } else {
                                visit_dict_codes(codes, off, seg.len, scratch.ctx, |r, code| {
                                    if codes_validity.value(off + r) {
                                        if bufs.dict_counts[code] == 0 {
                                            bufs.active_codes.push(
                                                u32::try_from(code).expect("dict code fits in u32"),
                                            );
                                        }
                                        bufs.dict_counts[code] += 1;
                                    } else {
                                        seg_nulls += 1;
                                    }
                                })?;
                            }
                            if let Some(t) = bufs.pending_dict_target.as_mut() {
                                t.null_count = t.null_count.saturating_add(seg_nulls);
                            }
                            return Ok(());
                        }
                    }
                }
                if let Some(prev) = bufs.pending_dict_target.take() {
                    flush_pending_dict_target_into(state, &prev, aggs, scratch, bufs)?;
                }
                resolve_str_segment(
                    &seg.columns[schema.proj_col],
                    seg.len,
                    scratch,
                    &mut bufs.str_keys,
                )?;
                let mut khs = std::mem::take(&mut bufs.str_khs);
                khs.clear();
                khs.reserve(bufs.str_keys.len());
                for &(gs, h) in &bufs.str_keys {
                    khs.push((HashedGermanStr::new(gs, h), h));
                }
                let res = state.ingest_segment_rows(&khs, seg, aggs, scatter_spec, scratch, bufs);
                bufs.str_khs = khs;
                res?;
            }
            (Self::GermanStr(state), KeyLayout::RowBytes(schema)) => {
                let converter = if let Some(c) = bufs.row_converter.as_ref() {
                    c
                } else {
                    bufs.row_converter = Some(schema.converter()?);
                    bufs.row_converter.as_ref().expect("just initialized")
                };
                let keys = schema.encode_segment(seg, converter, scratch.arena, scratch.ctx)?;
                let mut khs = std::mem::take(&mut bufs.str_khs);
                khs.clear();
                khs.reserve(keys.len());
                let empty_store = StrStore::single(&[], scratch.arena.as_slice());
                for gs in keys {
                    let h = empty_store.hash_with(gs, scratch.hasher);
                    khs.push((HashedGermanStr::new(gs, h), h));
                }
                let res = state.ingest_segment_rows(&khs, seg, aggs, scatter_spec, scratch, bufs);
                bufs.str_khs = khs;
                res?;
            }
            (Self::FixedPlusStr { main, empty_str }, KeyLayout::FixedPlusStr(schema)) => {
                schema.fixed_schema.pack_segment_u128(
                    seg,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut bufs.fixed_keys,
                )?;
                let narrow_empty = schema.fixed_schema.total_bits <= 64;
                let count_only = main.distinct_streams.is_empty() && scatter_spec.cols.is_empty();
                // Fast path when string column is a Dict and no CountDistinct: skip resolving/hashing `""` codes!
                if main.distinct_streams.is_empty()
                    && let VortexColumn::Dict {
                        codes,
                        codes_validity,
                        values,
                        offset,
                        ..
                    } = &seg.columns[schema.str_col.proj_col]
                {
                    let off = *offset;
                    if count_only {
                        let es = empty_str.get_or_insert_with(|| {
                            Box::new(EmptyStrKeyState::new(narrow_empty, aggs, scatter_spec))
                        });
                        match es.as_mut() {
                            EmptyStrKeyState::U64(es_u64) => {
                                ingest_fixed_plus_str_dict_count_only(
                                    main,
                                    es_u64,
                                    codes,
                                    codes_validity,
                                    values,
                                    off,
                                    seg.len,
                                    aggs,
                                    scratch,
                                    &bufs.fixed_keys,
                                    |w| u64::try_from(w).expect("FixedPlusStr fixed fits in u64"),
                                    mix_u64,
                                )?;
                            }
                            EmptyStrKeyState::U128(es_u128) => {
                                ingest_fixed_plus_str_dict_count_only(
                                    main,
                                    es_u128,
                                    codes,
                                    codes_validity,
                                    values,
                                    off,
                                    seg.len,
                                    aggs,
                                    scratch,
                                    &bufs.fixed_keys,
                                    |w| w,
                                    mix_u128,
                                )?;
                            }
                        }
                        return Ok(());
                    }
                    bufs.str_keys.clear();
                    bufs.str_keys.reserve(seg.len);
                    {
                        let (cached, ctx, hasher) = scratch.get_or_decode_str_with_ctx(values)?;
                        let null_hash = hash_opt_bytes(hasher, None);
                        let fast_empty = cached.fast_empty_str_code();
                        if codes_validity.all_true() {
                            if let Some(empty_code) = fast_empty {
                                visit_dict_codes(codes, off, seg.len, ctx, |_, code| {
                                    if code == empty_code {
                                        bufs.str_keys.push((GermanStr::EMPTY, 0));
                                    } else {
                                        bufs.str_keys.push(cached.resolve(code, hasher));
                                    }
                                })?;
                            } else {
                                visit_dict_codes(codes, off, seg.len, ctx, |_, code| {
                                    if cached.is_empty_str_code(code) {
                                        bufs.str_keys.push((GermanStr::EMPTY, 0));
                                    } else {
                                        bufs.str_keys.push(cached.resolve(code, hasher));
                                    }
                                })?;
                            }
                        } else {
                            visit_dict_codes(codes, off, seg.len, ctx, |r, code| {
                                if codes_validity.value(off + r) {
                                    if cached.is_empty_str_code(code) {
                                        bufs.str_keys.push((GermanStr::EMPTY, 0));
                                    } else {
                                        bufs.str_keys.push(cached.resolve(code, hasher));
                                    }
                                } else {
                                    bufs.str_keys.push((GermanStr::NULL, null_hash));
                                }
                            })?;
                        }
                    }
                    ingest_fixed_plus_str_batched(
                        main,
                        empty_str,
                        narrow_empty,
                        seg,
                        aggs,
                        scatter_spec,
                        scratch,
                        bufs,
                    )?;
                    return Ok(());
                }
                resolve_str_segment(
                    &seg.columns[schema.str_col.proj_col],
                    seg.len,
                    scratch,
                    &mut bufs.str_keys,
                )?;
                if count_only {
                    let es = empty_str.get_or_insert_with(|| {
                        Box::new(EmptyStrKeyState::new(narrow_empty, aggs, scatter_spec))
                    });
                    match es.as_mut() {
                        EmptyStrKeyState::U64(es_u64) => {
                            ingest_fixed_plus_str_resolved_count_only(
                                main,
                                es_u64,
                                aggs,
                                scratch,
                                &bufs.fixed_keys,
                                &bufs.str_keys,
                                |w| u64::try_from(w).expect("FixedPlusStr fixed fits in u64"),
                                mix_u64,
                            );
                        }
                        EmptyStrKeyState::U128(es_u128) => {
                            ingest_fixed_plus_str_resolved_count_only(
                                main,
                                es_u128,
                                aggs,
                                scratch,
                                &bufs.fixed_keys,
                                &bufs.str_keys,
                                |w| w,
                                mix_u128,
                            );
                        }
                    }
                } else if main.distinct_streams.is_empty() {
                    ingest_fixed_plus_str_batched(
                        main,
                        empty_str,
                        narrow_empty,
                        seg,
                        aggs,
                        scatter_spec,
                        scratch,
                        bufs,
                    )?;
                } else {
                    let mut khs = std::mem::take(&mut bufs.fixed_str_khs);
                    khs.clear();
                    khs.reserve(seg.len);
                    for r in 0..seg.len {
                        let fixed = bufs.fixed_keys[r];
                        let (gs, sh) = bufs.str_keys[r];
                        let h = mix_u128(fixed) ^ sh.rotate_left(17);
                        khs.push(((fixed, HashedGermanStr::new(gs, sh)), h));
                    }
                    let res =
                        main.ingest_segment_rows(&khs, seg, aggs, scatter_spec, scratch, bufs);
                    bufs.fixed_str_khs = khs;
                    res?;
                }
            }
            (Self::Locked { locked, accs, seen }, _) => {
                ingest_locked_segment(locked, accs, seen, layout, seg, aggs, scratch, bufs)?;
            }
            _ => unreachable!("mismatched WorkerState and KeyLayout"),
        }
        Ok(())
    }
}

/// Flushes accumulated cross-segment dictionary code counts for `target` into
/// `state`, resolving each active dictionary code and aggregate value **once
/// per dictionary** instead of once per segment.
///
/// Uses sequential ascending scan over `0..dict_len` when `>= 25%` of entries
/// are active (turning random DRAM misses into hardware-prefetched sequential
/// streams) and resolves directly from [`BorrowedDict`] without allocating
/// `CachedStrDict::lazy`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
fn flush_pending_dict_target_into(
    state: &mut WorkerKeyState<HashedGermanStr>,
    target: &PendingDictTarget,
    aggs: &[AggKind],
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    if bufs.active_codes.is_empty() && target.null_count == 0 {
        return Ok(());
    }
    let dict_len = target.key_values.len();
    let is_dense = bufs.active_codes.len().saturating_mul(4) >= dict_len;
    let (dict_slot, dict, validity) = scratch.resolve_str_dict_direct(&target.key_values)?;
    let hasher = scratch.hasher;
    let null_hash = hash_opt_bytes(hasher, None);
    let all_valid = validity.all_true();

    bufs.resolved_dict_runs.clear();
    bufs.resolved_dict_runs.reserve(bufs.active_codes.len() + 1);

    if is_dense {
        bufs.active_codes.clear();
        match &dict {
            BorrowedDict::Decoded(vbv) => {
                for c in 0..dict_len {
                    let cnt = bufs.dict_counts[c];
                    if cnt == 0 {
                        continue;
                    }
                    bufs.dict_counts[c] = 0;
                    let c32 = u32::try_from(c).expect("dict code fits in u32");
                    let aidx = bufs.active_codes.len();
                    bufs.active_codes.push(c32);
                    let (gs, h) = if all_valid || validity.value(c) {
                        let bytes = super::german_str::varbinview_bytes_at(vbv, c);
                        (
                            GermanStr::from_dict_entry(bytes, dict_slot, c32),
                            hash_opt_bytes(hasher, Some(bytes)),
                        )
                    } else {
                        (GermanStr::NULL, null_hash)
                    };
                    bufs.resolved_dict_runs
                        .push((HashedGermanStr::new(gs, h), Some(aidx), cnt));
                }
            }
            BorrowedDict::Compressed(comp) => {
                for c in 0..dict_len {
                    let cnt = bufs.dict_counts[c];
                    if cnt == 0 {
                        continue;
                    }
                    bufs.dict_counts[c] = 0;
                    let c32 = u32::try_from(c).expect("dict code fits in u32");
                    let aidx = bufs.active_codes.len();
                    bufs.active_codes.push(c32);
                    let (gs, h) = if all_valid || validity.value(c) {
                        let tok = comp.token_bytes_at(c);
                        (
                            GermanStr::from_compressed_dict_entry(tok, dict_slot, c32),
                            hash_opt_bytes(hasher, Some(tok)),
                        )
                    } else {
                        (GermanStr::NULL, null_hash)
                    };
                    bufs.resolved_dict_runs
                        .push((HashedGermanStr::new(gs, h), Some(aidx), cnt));
                }
            }
        }
    } else {
        match &dict {
            BorrowedDict::Decoded(vbv) => {
                for (aidx, &c32) in bufs.active_codes.iter().enumerate() {
                    let c = c32 as usize;
                    let cnt = bufs.dict_counts[c];
                    bufs.dict_counts[c] = 0;
                    let (gs, h) = if all_valid || validity.value(c) {
                        let bytes = super::german_str::varbinview_bytes_at(vbv, c);
                        (
                            GermanStr::from_dict_entry(bytes, dict_slot, c32),
                            hash_opt_bytes(hasher, Some(bytes)),
                        )
                    } else {
                        (GermanStr::NULL, null_hash)
                    };
                    bufs.resolved_dict_runs
                        .push((HashedGermanStr::new(gs, h), Some(aidx), cnt));
                }
            }
            BorrowedDict::Compressed(comp) => {
                for (aidx, &c32) in bufs.active_codes.iter().enumerate() {
                    let c = c32 as usize;
                    let cnt = bufs.dict_counts[c];
                    bufs.dict_counts[c] = 0;
                    let (gs, h) = if all_valid || validity.value(c) {
                        let tok = comp.token_bytes_at(c);
                        (
                            GermanStr::from_compressed_dict_entry(tok, dict_slot, c32),
                            hash_opt_bytes(hasher, Some(tok)),
                        )
                    } else {
                        (GermanStr::NULL, null_hash)
                    };
                    bufs.resolved_dict_runs
                        .push((HashedGermanStr::new(gs, h), Some(aidx), cnt));
                }
            }
        }
    }
    if target.null_count > 0 {
        bufs.resolved_dict_runs.push((
            HashedGermanStr::new(GermanStr::NULL, null_hash),
            None,
            target.null_count,
        ));
    }
    if target.is_count_star_only {
        for &(hk, _, cnt) in &bufs.resolved_dict_runs {
            state.ingest_count_run(hk, hk.hash, cnt, aggs, scratch.local_dicts, scratch.arena);
        }
    } else {
        if bufs.pre_resolved_dict_aggs.len() != aggs.len() {
            bufs.pre_resolved_dict_aggs =
                aggs.iter().map(PreResolvedDictAgg::new_for_kind).collect();
        }
        for ((pre, kind), vals_opt) in bufs
            .pre_resolved_dict_aggs
            .iter_mut()
            .zip(aggs.iter())
            .zip(target.agg_values.iter())
        {
            pre.refill_for_values(kind, vals_opt.as_ref(), &bufs.active_codes, scratch)?;
        }
        for &(hk, aidx_opt, cnt) in &bufs.resolved_dict_runs {
            state.ingest_pre_resolved_dict_run(
                (hk, hk.hash),
                aidx_opt,
                cnt,
                aggs,
                &bufs.pre_resolved_dict_aggs,
                scratch.local_dicts,
                scratch.arena,
            );
        }
    }
    bufs.active_codes.clear();
    Ok(())
}

/// Fused single-pass `FixedPlusStr` `COUNT(*)` Dict ingestion generic over
/// `EmptyStrKeyState`'s narrow `u64` or wide `u128` key type, hoisting both
/// `scattered_mode` and [`CachedStrDict::fast_empty_str_code`] outside
/// [`visit_dict_codes`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding or FastLanes code
/// unpacking fails.
#[expect(
    clippy::too_many_arguments,
    reason = "generic fused Dict count-only ingestion hoisting empty-code and scattered-mode checks"
)]
fn ingest_fixed_plus_str_dict_count_only<E: GroupKey>(
    main: &mut WorkerKeyState<(u128, HashedGermanStr)>,
    es: &mut WorkerKeyState<E>,
    codes: &DictCodes,
    codes_validity: &vortex::mask::Mask,
    values: &vortex::array::ArrayRef,
    off: usize,
    seg_len: usize,
    aggs: &[AggKind],
    scratch: &mut WorkerScratch<'_>,
    fixed_keys: &[u128],
    to_empty_key: impl Fn(u128) -> E,
    hash_empty_key: impl Fn(E) -> u64,
) -> DataFusionResult<()> {
    let (cached, was_hit) =
        scratch
            .dict_cache
            .get_or_decode_str(values, scratch.shared_dicts, scratch.ctx)?;
    if !was_hit || (cached.dict_slot as usize) >= scratch.local_dicts.len() {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }
    let local_dicts: &[BorrowedDict] = scratch.local_dicts.as_slice();
    let arena: &StrArena = scratch.arena;
    let hasher = scratch.hasher;
    let null_hash = hash_opt_bytes(hasher, None);
    let fast_empty = cached.fast_empty_str_code();
    if main.scattered_mode && es.scattered_mode {
        let store = StrStore::single(local_dicts, arena.as_slice());
        if codes_validity.all_true() {
            if let Some(empty_code) = fast_empty {
                visit_dict_codes(codes, off, seg_len, scratch.ctx, |r, code| {
                    let fixed = fixed_keys[r];
                    if code == empty_code {
                        let ek = to_empty_key(fixed);
                        es.scatter_count_only_row(ek, hash_empty_key(ek), &store);
                    } else {
                        let (gs, sh) = cached.resolve(code, hasher);
                        let h = mix_u128(fixed) ^ sh.rotate_left(17);
                        main.scatter_count_only_row(
                            (fixed, HashedGermanStr::new(gs, sh)),
                            h,
                            &store,
                        );
                    }
                })?;
            } else {
                visit_dict_codes(codes, off, seg_len, scratch.ctx, |r, code| {
                    let fixed = fixed_keys[r];
                    if cached.is_empty_str_code(code) {
                        let ek = to_empty_key(fixed);
                        es.scatter_count_only_row(ek, hash_empty_key(ek), &store);
                    } else {
                        let (gs, sh) = cached.resolve(code, hasher);
                        let h = mix_u128(fixed) ^ sh.rotate_left(17);
                        main.scatter_count_only_row(
                            (fixed, HashedGermanStr::new(gs, sh)),
                            h,
                            &store,
                        );
                    }
                })?;
            }
        } else {
            visit_dict_codes(codes, off, seg_len, scratch.ctx, |r, code| {
                let fixed = fixed_keys[r];
                if codes_validity.value(off + r) {
                    if cached.is_empty_str_code(code) {
                        let ek = to_empty_key(fixed);
                        es.scatter_count_only_row(ek, hash_empty_key(ek), &store);
                    } else {
                        let (gs, sh) = cached.resolve(code, hasher);
                        let h = mix_u128(fixed) ^ sh.rotate_left(17);
                        main.scatter_count_only_row(
                            (fixed, HashedGermanStr::new(gs, sh)),
                            h,
                            &store,
                        );
                    }
                } else {
                    let h = mix_u128(fixed) ^ null_hash.rotate_left(17);
                    main.scatter_count_only_row(
                        (fixed, HashedGermanStr::new(GermanStr::NULL, null_hash)),
                        h,
                        &store,
                    );
                }
            })?;
        }
    } else if codes_validity.all_true() {
        if let Some(empty_code) = fast_empty {
            visit_dict_codes(codes, off, seg_len, scratch.ctx, |r, code| {
                let fixed = fixed_keys[r];
                if code == empty_code {
                    let ek = to_empty_key(fixed);
                    es.ingest_count_only_row(ek, hash_empty_key(ek), aggs, local_dicts, arena);
                } else {
                    let (gs, sh) = cached.resolve(code, hasher);
                    let h = mix_u128(fixed) ^ sh.rotate_left(17);
                    main.ingest_count_only_row(
                        (fixed, HashedGermanStr::new(gs, sh)),
                        h,
                        aggs,
                        local_dicts,
                        arena,
                    );
                }
            })?;
        } else {
            visit_dict_codes(codes, off, seg_len, scratch.ctx, |r, code| {
                let fixed = fixed_keys[r];
                if cached.is_empty_str_code(code) {
                    let ek = to_empty_key(fixed);
                    es.ingest_count_only_row(ek, hash_empty_key(ek), aggs, local_dicts, arena);
                } else {
                    let (gs, sh) = cached.resolve(code, hasher);
                    let h = mix_u128(fixed) ^ sh.rotate_left(17);
                    main.ingest_count_only_row(
                        (fixed, HashedGermanStr::new(gs, sh)),
                        h,
                        aggs,
                        local_dicts,
                        arena,
                    );
                }
            })?;
        }
    } else {
        visit_dict_codes(codes, off, seg_len, scratch.ctx, |r, code| {
            let fixed = fixed_keys[r];
            if codes_validity.value(off + r) {
                if cached.is_empty_str_code(code) {
                    let ek = to_empty_key(fixed);
                    es.ingest_count_only_row(ek, hash_empty_key(ek), aggs, local_dicts, arena);
                } else {
                    let (gs, sh) = cached.resolve(code, hasher);
                    let h = mix_u128(fixed) ^ sh.rotate_left(17);
                    main.ingest_count_only_row(
                        (fixed, HashedGermanStr::new(gs, sh)),
                        h,
                        aggs,
                        local_dicts,
                        arena,
                    );
                }
            } else {
                let h = mix_u128(fixed) ^ null_hash.rotate_left(17);
                main.ingest_count_only_row(
                    (fixed, HashedGermanStr::new(GermanStr::NULL, null_hash)),
                    h,
                    aggs,
                    local_dicts,
                    arena,
                );
            }
        })?;
    }
    Ok(())
}

/// Direct single-pass `FixedPlusStr` `COUNT(*)` ingestion over pre-resolved
/// `(fixed_keys, str_keys)` generic over `u64` / `u128` empty-string side state.
#[expect(
    clippy::too_many_arguments,
    reason = "generic resolved count-only ingestion for narrow u64 and wide u128 empty_str"
)]
fn ingest_fixed_plus_str_resolved_count_only<E: GroupKey>(
    main: &mut WorkerKeyState<(u128, HashedGermanStr)>,
    es: &mut WorkerKeyState<E>,
    aggs: &[AggKind],
    scratch: &WorkerScratch<'_>,
    fixed_keys: &[u128],
    str_keys: &[(GermanStr, u64)],
    to_empty_key: impl Fn(u128) -> E,
    hash_empty_key: impl Fn(E) -> u64,
) {
    if main.scattered_mode && es.scattered_mode {
        let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
        for (&fixed, &(gs, sh)) in fixed_keys.iter().zip(str_keys.iter()) {
            if gs.is_empty_non_null() {
                let ek = to_empty_key(fixed);
                es.scatter_count_only_row(ek, hash_empty_key(ek), &store);
            } else {
                let h = mix_u128(fixed) ^ sh.rotate_left(17);
                main.scatter_count_only_row((fixed, HashedGermanStr::new(gs, sh)), h, &store);
            }
        }
    } else {
        for (&fixed, &(gs, sh)) in fixed_keys.iter().zip(str_keys.iter()) {
            if gs.is_empty_non_null() {
                let ek = to_empty_key(fixed);
                es.ingest_count_only_row(
                    ek,
                    hash_empty_key(ek),
                    aggs,
                    scratch.local_dicts,
                    scratch.arena,
                );
            } else {
                let h = mix_u128(fixed) ^ sh.rotate_left(17);
                main.ingest_count_only_row(
                    (fixed, HashedGermanStr::new(gs, sh)),
                    h,
                    aggs,
                    scratch.local_dicts,
                    scratch.arena,
                );
            }
        }
    }
}

/// Batched `FixedPlusStr` ingestion splitting `""` rows vs non-empty/`NULL` rows
/// into reusable scratch buffers and driving vectorized `ingest_segment_subset`
/// (used when `!scatter_spec.cols.is_empty()`).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if scatter column resolution or dictionary decoding fails.
#[expect(
    clippy::too_many_arguments,
    reason = "batched FixedPlusStr split with narrow u64 / wide u128 empty_str dispatch"
)]
fn ingest_fixed_plus_str_batched(
    main: &mut WorkerKeyState<(u128, HashedGermanStr)>,
    empty_str: &mut Option<Box<EmptyStrKeyState>>,
    narrow_empty: bool,
    seg: &DecodedSegment,
    aggs: &[AggKind],
    scatter_spec: &ScatterSpec,
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    let mut main_khs = std::mem::take(&mut bufs.fixed_str_khs);
    let mut empty_khs_u64 = std::mem::take(&mut bufs.u64_khs);
    let mut empty_khs_u128 = std::mem::take(&mut bufs.u128_khs);
    let mut main_rows = std::mem::take(&mut bufs.row_indices_a);
    let mut empty_rows = std::mem::take(&mut bufs.row_indices_b);
    main_khs.clear();
    empty_khs_u64.clear();
    empty_khs_u128.clear();
    main_rows.clear();
    empty_rows.clear();
    for r in 0..seg.len {
        let fixed = bufs.fixed_keys[r];
        let (gs, sh) = bufs.str_keys[r];
        let r32 = u32::try_from(r).expect("segment row fits in u32");
        if gs.is_empty_non_null() {
            if narrow_empty {
                let k = u64::try_from(fixed).expect("FixedPlusStr fixed fits in u64");
                empty_khs_u64.push((k, mix_u64(k)));
            } else {
                empty_khs_u128.push((fixed, mix_u128(fixed)));
            }
            empty_rows.push(r32);
        } else {
            let h = mix_u128(fixed) ^ sh.rotate_left(17);
            main_khs.push(((fixed, HashedGermanStr::new(gs, sh)), h));
            main_rows.push(r32);
        }
    }

    let mut resolved_ready = false;
    if !scatter_spec.cols.is_empty() && !aggs.is_empty() {
        bufs.resolve_scatter_for_segment(seg, scatter_spec, scratch)?;
        resolved_ready = true;
    }

    let res_main = if main_rows.len() == seg.len {
        main.ingest_segment_rows(&main_khs, seg, aggs, scatter_spec, scratch, bufs)
    } else {
        main.ingest_segment_subset(
            &main_rows,
            &main_khs,
            seg,
            aggs,
            scatter_spec,
            scratch,
            bufs,
            resolved_ready,
        )
    };
    let res_empty = if res_main.is_ok() && !empty_rows.is_empty() {
        let es = empty_str.get_or_insert_with(|| {
            Box::new(EmptyStrKeyState::new(narrow_empty, aggs, scatter_spec))
        });
        match es.as_mut() {
            EmptyStrKeyState::U64(es_u64) => {
                if empty_rows.len() == seg.len {
                    es_u64.ingest_segment_rows(
                        &empty_khs_u64,
                        seg,
                        aggs,
                        scatter_spec,
                        scratch,
                        bufs,
                    )
                } else {
                    es_u64.ingest_segment_subset(
                        &empty_rows,
                        &empty_khs_u64,
                        seg,
                        aggs,
                        scatter_spec,
                        scratch,
                        bufs,
                        resolved_ready,
                    )
                }
            }
            EmptyStrKeyState::U128(es_u128) => {
                if empty_rows.len() == seg.len {
                    es_u128.ingest_segment_rows(
                        &empty_khs_u128,
                        seg,
                        aggs,
                        scatter_spec,
                        scratch,
                        bufs,
                    )
                } else {
                    es_u128.ingest_segment_subset(
                        &empty_rows,
                        &empty_khs_u128,
                        seg,
                        aggs,
                        scatter_spec,
                        scratch,
                        bufs,
                        resolved_ready,
                    )
                }
            }
        }
    } else {
        Ok(())
    };

    bufs.fixed_str_khs = main_khs;
    bufs.u64_khs = empty_khs_u64;
    bufs.u128_khs = empty_khs_u128;
    bufs.row_indices_a = main_rows;
    bufs.row_indices_b = empty_rows;
    res_main?;
    res_empty
}

/// Returns `true` when every non-`CountStar` aggregate in `aggs` reads from a
/// [`VortexColumn::Dict`] sharing the exact same `codes` buffer, `offset`, and
/// `codes_validity` as the group key's dictionary column.
fn aggs_share_same_dict(
    aggs: &[AggKind],
    seg: &DecodedSegment,
    key_codes: &DictCodes,
    key_offset: usize,
    key_validity: &vortex::mask::Mask,
) -> bool {
    for agg in aggs {
        let proj_col = match agg {
            AggKind::CountStar => continue,
            AggKind::CountDistinct { .. } => return false,
            AggKind::Count { proj_col, .. }
            | AggKind::Sum { proj_col, .. }
            | AggKind::Avg { proj_col, .. }
            | AggKind::Min { proj_col, .. }
            | AggKind::Max { proj_col, .. }
            | AggKind::MinBytes { proj_col, .. }
            | AggKind::MaxBytes { proj_col, .. } => *proj_col,
        };
        let VortexColumn::Dict {
            codes,
            codes_validity,
            offset,
            ..
        } = &seg.columns[proj_col]
        else {
            return false;
        };
        if !codes.same_source(key_codes) || *offset != key_offset || codes_validity != key_validity
        {
            return false;
        }
    }
    true
}

/// Ingests one segment in locked-key semi-join mode (`LIMIT K`), resolving keys
/// once per segment outside the row loop.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper for locked-key unordered LIMIT fast path"
)]
fn ingest_locked_segment(
    locked: &LockedKeys,
    accs: &mut [AccSlot],
    seen: &mut [bool],
    layout: &KeyLayout,
    seg: &DecodedSegment,
    aggs: &[AggKind],
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    if matches!(locked, LockedKeys::Empty) {
        return Ok(());
    }
    let num_aggs = aggs.len();
    match layout {
        KeyLayout::FixedU32(schema) => {
            let has_nulls = schema.pack_segment_u128_with_nulls(
                seg,
                scratch.dict_cache,
                scratch.ctx,
                &mut bufs.fixed_keys,
                &mut bufs.key_valid_buf,
            )?;
            if has_nulls {
                for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                    let found = if bufs.key_valid_buf[r] != 0 {
                        let k = u32::try_from(w).expect("FixedU32 fits in u32");
                        locked.lookup_u32(k)
                    } else {
                        locked.lookup_null_fixed()
                    };
                    if let Some(slot) = found {
                        update_locked_slot(accs, seen, slot, num_aggs, aggs, seg, r, scratch)?;
                    }
                }
            } else {
                for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                    let k = u32::try_from(w).expect("FixedU32 fits in u32");
                    if let Some(slot) = locked.lookup_u32(k) {
                        update_locked_slot(accs, seen, slot, num_aggs, aggs, seg, r, scratch)?;
                    }
                }
            }
        }
        KeyLayout::FixedU64(schema) => {
            let has_nulls = schema.pack_segment_u128_with_nulls(
                seg,
                scratch.dict_cache,
                scratch.ctx,
                &mut bufs.fixed_keys,
                &mut bufs.key_valid_buf,
            )?;
            if has_nulls {
                for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                    let found = if bufs.key_valid_buf[r] != 0 {
                        let k = u64::try_from(w).expect("FixedU64 fits in u64");
                        locked.lookup_u64(k)
                    } else {
                        locked.lookup_null_fixed()
                    };
                    if let Some(slot) = found {
                        update_locked_slot(accs, seen, slot, num_aggs, aggs, seg, r, scratch)?;
                    }
                }
            } else {
                for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                    let k = u64::try_from(w).expect("FixedU64 fits in u64");
                    if let Some(slot) = locked.lookup_u64(k) {
                        update_locked_slot(accs, seen, slot, num_aggs, aggs, seg, r, scratch)?;
                    }
                }
            }
        }
        KeyLayout::FixedU128(schema) => {
            schema.pack_segment_u128(seg, scratch.dict_cache, scratch.ctx, &mut bufs.fixed_keys)?;
            for (r, &k) in bufs.fixed_keys.iter().enumerate() {
                if let Some(slot) = locked.lookup_u128(k) {
                    update_locked_slot(accs, seen, slot, num_aggs, aggs, seg, r, scratch)?;
                }
            }
        }
        KeyLayout::GermanStr(schema) => {
            resolve_str_segment(
                &seg.columns[schema.proj_col],
                seg.len,
                scratch,
                &mut bufs.str_keys,
            )?;
            for (r, &(gs, h)) in bufs.str_keys.iter().enumerate() {
                let found = {
                    let wstore = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                    locked.lookup_str(h, gs, &wstore)
                };
                if let Some(slot) = found {
                    update_locked_slot(accs, seen, slot, num_aggs, aggs, seg, r, scratch)?;
                }
            }
        }
        KeyLayout::FixedPlusStr(schema) => {
            schema.fixed_schema.pack_segment_u128(
                seg,
                scratch.dict_cache,
                scratch.ctx,
                &mut bufs.fixed_keys,
            )?;
            let str_col = &seg.columns[schema.str_col.proj_col];
            for (r, &fixed) in bufs.fixed_keys.iter().enumerate() {
                if !locked.contains_fixed(fixed) {
                    continue;
                }
                let (gs, sh) = read_str_col_row(str_col, r, scratch)?;
                let h = mix_u128(fixed) ^ sh.rotate_left(17);
                let found = {
                    let wstore = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                    locked.lookup_fixed_plus_str(h, fixed, gs, &wstore)
                };
                if let Some(slot) = found {
                    update_locked_slot(accs, seen, slot, num_aggs, aggs, seg, r, scratch)?;
                }
            }
        }
        KeyLayout::Empty | KeyLayout::RowBytes(_) => {}
    }
    Ok(())
}

/// Updates all accumulator slots for one matched locked-key `slot` at `row`.
#[inline]
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper updating one locked-key accumulator slot"
)]
fn update_locked_slot(
    accs: &mut [AccSlot],
    seen: &mut [bool],
    slot: usize,
    num_aggs: usize,
    aggs: &[AggKind],
    seg: &DecodedSegment,
    row: usize,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<()> {
    seen[slot] = true;
    let base = slot * num_aggs;
    for (ai, kind) in aggs.iter().enumerate() {
        accs[base + ai].update_from_segment(kind, seg, row, scratch)?;
    }
    Ok(())
}

/// Completed Phase 1 output shared immutably across all Phase 2 output partitions.
///
/// Retains every worker's [`TrackedReservation`] in `worker_reservations` so
/// Phase 1 heap buffers stay charged against the [`MemoryPool`] until Phase 2
/// finishes and drops `Phase1Output`.
pub(crate) struct Phase1Output {
    /// Frozen shared borrowed dictionaries (retaining its single `MemoryReservation`).
    pub(crate) borrowed_dicts: Arc<SharedBorrowedDicts>,
    /// Per-worker immutable string arenas indexed by `worker_idx`.
    pub(crate) worker_arenas: Vec<Vec<u8>>,
    /// Layout-specific partitioned Phase 1 data (each partition wrapped in `Mutex<Option<...>>`
    /// so Phase 2 takes ownership and stream-frees chunks without cloning).
    pub(crate) data: Phase1Data,
    /// Total input rows scanned across all workers (used for `Empty` key empty-table semantics).
    pub(crate) total_rows: u64,
    /// Worker Phase 1 memory reservations shrunk incrementally as Phase 2 drains
    /// chunks and released completely when `Phase1Output` drops.
    pub(crate) phase1_reservations: Phase1ReservationPool,
}

/// Layout-specific partitioned Phase 1 handoff data.
pub(crate) enum Phase1Data {
    /// Global aggregation (`Empty` key): merged non-distinct slots + 16 global distinct partitions.
    Empty {
        /// Merged non-distinct accumulator slots across all workers.
        accs: Vec<AccSlot>,
        /// Per-partition global `COUNT(DISTINCT)` chunks.
        distinct_parts: [GlobalDistinctSlot; NUM_PARTITIONS],
    },
    /// 16 partitions of `u32` keys.
    FixedU32([PartitionSlot<u32>; NUM_PARTITIONS]),
    /// 16 partitions of `u64` keys.
    FixedU64([PartitionSlot<u64>; NUM_PARTITIONS]),
    /// 16 partitions of `u128` keys.
    FixedU128([PartitionSlot<u128>; NUM_PARTITIONS]),
    /// 16 partitions of [`HashedGermanStr`] (or `RowBytes`) keys.
    GermanStr([PartitionSlot<HashedGermanStr>; NUM_PARTITIONS]),
    /// `NUM_PARTITIONS` partitions of `FixedPlusStr` (`main` + lazy `empty_str`
    /// narrow `u64` or wide `u128` partitions).
    FixedPlusStr {
        /// Non-empty and `NULL` string key partitions.
        main: [PartitionSlot<(u128, HashedGermanStr)>; NUM_PARTITIONS],
        /// Lazily populated non-null `""` side partitions (`u64` when `total_bits <= 64`).
        empty_str: EmptyStrPhase1Parts,
    },
    /// Locked-keys unordered-LIMIT results already merged across all workers.
    Locked {
        /// Shared locked keys.
        locked: Arc<LockedKeys>,
        /// Merged accumulator slots (`K * num_aggs`).
        accs: Vec<AccSlot>,
        /// Per-key presence flags.
        seen: Vec<bool>,
    },
}
