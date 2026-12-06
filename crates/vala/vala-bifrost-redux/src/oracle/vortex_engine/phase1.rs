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

use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;

use super::agg_state::{AccSlot, AggKind, ResolvedScatterCol, ScatterSpec, TypedScatterCol};
use super::count_distinct::{
    DISTINCT_PARTITIONS, DistinctChunkAny, DistinctPartitionChunks, DistinctStreamAny,
    DistinctValKind, GroupKey,
};
use super::german_str::{
    BorrowedDict, GermanStr, HashedGermanStr, SharedBorrowedDicts, StrArena, StrStore,
    hash_opt_bytes, mix_u64, mix_u128, table_hash,
};
use super::key_layout::{FixedKeySchema, KeyLayout};
use super::unordered_limit::LockedKeys;
use super::vector::{
    DecodedSegment, VortexColumn, WorkerScratch, read_dict_code, resolve_str_segment,
};

/// Number of Phase 1 L1/TLB-resident radix partitions.
pub(crate) const NUM_PARTITIONS: usize = DISTINCT_PARTITIONS;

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
    /// L1 per-segment dictionary code counts for `GROUP BY dict_str, COUNT(*)`.
    pub(crate) dict_counts: Vec<u32>,
    /// Active dictionary codes touched in the current segment.
    pub(crate) active_codes: Vec<u32>,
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
        (self.fixed_keys.capacity() * size_of::<u128>())
            .saturating_add(self.str_keys.capacity() * size_of::<(GermanStr, u64)>())
            .saturating_add(self.aux_str_buf.capacity() * size_of::<(GermanStr, u64)>())
            .saturating_add(self.i64_buf.capacity() * size_of::<i64>())
            .saturating_add(self.u64_buf.capacity() * size_of::<u64>())
            .saturating_add(self.f64_buf.capacity() * size_of::<f64>())
            .saturating_add(self.valid_buf.capacity())
            .saturating_add(self.seen_gen.capacity() * size_of::<u32>())
            .saturating_add(self.dict_counts.capacity() * size_of::<u32>())
            .saturating_add(self.active_codes.capacity() * size_of::<u32>())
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

    /// Returns a mutable reference to the underlying [`MemoryReservation`].
    pub(crate) fn inner_mut(&mut self) -> &mut MemoryReservation {
        &mut self.reservation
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
    /// Isolated `COUNT(DISTINCT)` pair chunks per distinct aggregate index.
    pub(crate) distinct: Vec<(usize, DistinctPartitionChunks<K>)>,
}

impl<K: GroupKey> Default for PartitionInput<K> {
    fn default() -> Self {
        Self {
            flushed: Vec::new(),
            scattered: Vec::new(),
            distinct: Vec::new(),
        }
    }
}

/// Number of slots in the fixed-size direct-mapped L2 Heavy-Hitter Cache (power of two).
const L2_HH_SLOTS: usize = 16_384;
/// Bitmask for indexing [`L2_HH_SLOTS`].
const L2_HH_MASK: usize = L2_HH_SLOTS - 1;

/// Execution mode for a worker's Phase 1 [`WorkerKeyState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase1Mode {
    /// Initial L2-resident hash table (`<= PHASE1_L2_MAX_ENTRIES`), measuring
    /// hit rate to select `HeavyHitter` vs `Scattered` on overflow.
    L2Table,
    /// Fixed-size 16,384-slot direct-mapped L2 Heavy-Hitter Cache for power-law
    /// workloads (`>= 5%` hit rate during initial fill).
    HeavyHitter,
    /// Direct 16-way radix scatter for near-unique workloads (`< 5%` hit rate).
    Scattered,
}

/// Fixed-size 16,384-slot direct-mapped L2 Heavy-Hitter Cache for power-law
/// high-cardinality workloads.
///
/// Indexed by `(hash as usize) & L2_HH_MASK`: hits accumulate directly in L2
/// in ~2 ns; collisions evict the displaced occupied slot to `flushed_parts[p]`
/// and install the incoming key in its place.
struct DirectMappedL2Cache<K: GroupKey> {
    /// Occupancy byte per slot (`0` = empty, `1` = occupied).
    occupied: Vec<u8>,
    /// Key stored in each slot (valid only when `occupied[slot] != 0`).
    keys: Vec<K>,
    /// 64-bit hash stored in each slot (valid only when `occupied[slot] != 0`).
    hashes: Vec<u64>,
    /// Flat row-major accumulator slots (`L2_HH_SLOTS * num_aggs`).
    accs: Vec<AccSlot>,
    /// Number of aggregates per group.
    num_aggs: usize,
}

impl<K: GroupKey> DirectMappedL2Cache<K> {
    /// Allocates an empty 16,384-slot direct-mapped L2 Heavy-Hitter Cache.
    fn new(aggs: &[AggKind]) -> Self {
        let num_aggs = aggs.len();
        let mut accs = Vec::with_capacity(L2_HH_SLOTS * num_aggs);
        if num_aggs > 0 {
            for _ in 0..L2_HH_SLOTS {
                for kind in aggs {
                    accs.push(AccSlot::init(kind));
                }
            }
        }
        Self {
            occupied: vec![0u8; L2_HH_SLOTS],
            keys: vec![K::default(); L2_HH_SLOTS],
            hashes: vec![0u64; L2_HH_SLOTS],
            accs,
            num_aggs,
        }
    }

    /// Estimates heap bytes retained by this fixed-size cache.
    fn allocated_bytes(&self) -> usize {
        self.occupied.capacity()
            + self.keys.capacity() * size_of::<K>()
            + self.hashes.capacity() * size_of::<u64>()
            + self.accs.capacity() * size_of::<AccSlot>()
    }

    /// Probes `slot = (hash as usize) & L2_HH_MASK`. On a hit returns `slot`;
    /// on a miss evicts any occupied displaced entry to `flushed_parts[p]` and
    /// installs `(key, hash)` with freshly initialized accumulators.
    #[inline]
    fn probe_or_evict(
        &mut self,
        key: K,
        hash: u64,
        aggs: &[AggKind],
        store: &StrStore<'_>,
        flushed_parts: &mut [Vec<FlushedPart<K>>; NUM_PARTITIONS],
    ) -> usize {
        let slot = usize::try_from(hash & (L2_HH_MASK as u64)).expect("L2_HH_MASK fits in usize");
        if self.occupied[slot] != 0 {
            if self.hashes[slot] == hash && self.keys[slot].eq_key(key, store) {
                return slot;
            }
            // Collision: evict displaced entry into its partition's flushed buffer.
            let ev_hash = self.hashes[slot];
            let ev_p = usize::try_from(ev_hash & ((NUM_PARTITIONS - 1) as u64))
                .expect("partition index fits in usize");
            if flushed_parts[ev_p].is_empty() {
                flushed_parts[ev_p].push(FlushedPart {
                    keys: Vec::new(),
                    accs: Vec::new(),
                });
            }
            let dst = flushed_parts[ev_p].last_mut().expect("non-empty");
            dst.keys.push(self.keys[slot]);
            if self.num_aggs > 0 {
                let base = slot * self.num_aggs;
                dst.accs
                    .extend_from_slice(&self.accs[base..base + self.num_aggs]);
                for (ai, kind) in aggs.iter().enumerate() {
                    self.accs[base + ai] = AccSlot::init(kind);
                }
            }
            self.keys[slot] = key;
            self.hashes[slot] = hash;
            return slot;
        }
        self.occupied[slot] = 1;
        self.keys[slot] = key;
        self.hashes[slot] = hash;
        if self.num_aggs > 0 {
            let base = slot * self.num_aggs;
            for (ai, kind) in aggs.iter().enumerate() {
                self.accs[base + ai] = AccSlot::init(kind);
            }
        }
        slot
    }

    /// Drains all occupied slots into `flushed_parts` at worker completion.
    fn drain_to_parts(&mut self, flushed_parts: &mut [Vec<FlushedPart<K>>; NUM_PARTITIONS]) {
        for slot in 0..L2_HH_SLOTS {
            if self.occupied[slot] == 0 {
                continue;
            }
            let h = self.hashes[slot];
            let p = usize::try_from(h & ((NUM_PARTITIONS - 1) as u64))
                .expect("partition index fits in usize");
            if flushed_parts[p].is_empty() {
                flushed_parts[p].push(FlushedPart {
                    keys: Vec::new(),
                    accs: Vec::new(),
                });
            }
            let dst = flushed_parts[p].last_mut().expect("non-empty");
            dst.keys.push(self.keys[slot]);
            if self.num_aggs > 0 {
                let base = slot * self.num_aggs;
                dst.accs
                    .extend_from_slice(&self.accs[base..base + self.num_aggs]);
            }
            self.occupied[slot] = 0;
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
    /// Probe/hit counters during initial `l2_table` fill for adaptive mode selection.
    l2_probes: u64,
    l2_hits: u64,
    /// 1-register consecutive-key RLE `(last_key, last_slot)`.
    rle_last: Option<(K, usize)>,
    /// Current Phase 1 execution mode (`L2Table`, `HeavyHitter`, or `Scattered`).
    mode: Phase1Mode,
    /// Optional 16,384-slot direct-mapped L2 Heavy-Hitter Cache (allocated only in `HeavyHitter` mode).
    hh_cache: Option<Box<DirectMappedL2Cache<K>>>,
    /// Pre-aggregated flushed chunks per partition (populated when L2 overflows, evicts, or finishes).
    flushed_parts: [Vec<FlushedPart<K>>; NUM_PARTITIONS],
    /// 16 L1/TLB-resident raw scatter streams.
    scatter_parts: [PartitionScatter<K>; NUM_PARTITIONS],
    /// Isolated `COUNT(DISTINCT)` streams (one per `AggKind::CountDistinct`).
    distinct_streams: Vec<DistinctStreamAny<K>>,
    /// Number of aggregates.
    num_aggs: usize,
}

/// Finished Phase 1 partition chunks for one worker and key type `K`.
pub(crate) type FinishedWorkerParts<K> = (
    [Vec<FlushedPart<K>>; NUM_PARTITIONS],
    [PartitionScatter<K>; NUM_PARTITIONS],
    Vec<(usize, [DistinctChunkAny<K>; NUM_PARTITIONS])>,
);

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
            l2_probes: 0,
            l2_hits: 0,
            rle_last: None,
            mode: Phase1Mode::L2Table,
            hh_cache: None,
            flushed_parts: std::array::from_fn(|_| Vec::new()),
            scatter_parts: std::array::from_fn(|_| PartitionScatter::new(scatter_spec)),
            distinct_streams,
            num_aggs: aggs.len(),
        }
    }

    /// Estimates heap bytes currently held by this worker state.
    pub(crate) fn allocated_bytes(&self) -> usize {
        let l2 = self.l2_table.allocation_size()
            + self.l2_keys.capacity() * size_of::<K>()
            + self.l2_hashes.capacity() * size_of::<u64>()
            + self.l2_accs.capacity() * size_of::<AccSlot>();
        let hh = self
            .hh_cache
            .as_deref()
            .map_or(0, DirectMappedL2Cache::allocated_bytes);
        let flushed: usize = self
            .flushed_parts
            .iter()
            .flat_map(|v| v.iter())
            .map(FlushedPart::allocated_bytes)
            .sum();
        let scatter: usize = self
            .scatter_parts
            .iter()
            .map(PartitionScatter::allocated_bytes)
            .sum();
        let distinct: usize = self
            .distinct_streams
            .iter()
            .map(DistinctStreamAny::allocated_bytes)
            .sum();
        l2.saturating_add(hh)
            .saturating_add(flushed)
            .saturating_add(scatter)
            .saturating_add(distinct)
    }

    /// Transitions out of `L2Table` mode on overflow: flushes `l2_table` and
    /// selects `Scattered` (`< 5%` hit rate) or `HeavyHitter` (`>= 5%` hit rate).
    fn on_l2_overflow(&mut self, aggs: &[AggKind]) {
        self.flush_l2_to_parts();
        if self.l2_hits.saturating_mul(20) < self.l2_probes {
            self.mode = Phase1Mode::Scattered;
        } else {
            self.hh_cache = Some(Box::new(DirectMappedL2Cache::new(aggs)));
            self.mode = Phase1Mode::HeavyHitter;
        }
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
        // 1. Feed isolated COUNT(DISTINCT) streams in one segment-level pass.
        for ds in &mut self.distinct_streams {
            ds.ingest_segment_grouped(
                keys_and_hashes,
                seg,
                scratch,
                &mut bufs.i64_buf,
                &mut bufs.valid_buf,
                &mut bufs.aux_str_buf,
            )?;
        }

        // 2. Process rows in L2Table mode until segment ends or L2 overflows.
        let mut start_row = 0usize;
        if self.mode == Phase1Mode::L2Table {
            for (r, &(key, hash)) in keys_and_hashes.iter().enumerate() {
                let slot_idx =
                    self.l2_get_or_insert(key, hash, aggs, scratch.local_dicts, scratch.arena);
                if self.num_aggs > 0 {
                    let base = slot_idx * self.num_aggs;
                    for (ai, kind) in aggs.iter().enumerate() {
                        self.l2_accs[base + ai].update_from_segment(kind, seg, r, scratch)?;
                    }
                }
                start_row = r + 1;
                if self.l2_keys.len() >= PHASE1_L2_MAX_ENTRIES {
                    self.on_l2_overflow(aggs);
                    break;
                }
            }
            if self.mode == Phase1Mode::L2Table || start_row >= keys_and_hashes.len() {
                return Ok(());
            }
        }

        // 2b. Fixed-size 16K direct-mapped L2 Heavy-Hitter Cache mode.
        if self.mode == Phase1Mode::HeavyHitter {
            let hh = self
                .hh_cache
                .as_deref_mut()
                .expect("hh_cache initialized in HeavyHitter mode");
            for (offset, &(key, hash)) in keys_and_hashes[start_row..].iter().enumerate() {
                let r = start_row + offset;
                let slot = {
                    let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                    hh.probe_or_evict(key, hash, aggs, &store, &mut self.flushed_parts)
                };
                if self.num_aggs > 0 {
                    let base = slot * self.num_aggs;
                    for (ai, kind) in aggs.iter().enumerate() {
                        hh.accs[base + ai].update_from_segment(kind, seg, r, scratch)?;
                    }
                }
            }
            return Ok(());
        }

        // 3. Scattered mode: resolve all scatter columns ONCE per segment!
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
                part.keys.push(key);
                part.run_lens.push(1);
            }
        } else {
            bufs.resolve_scatter_for_segment(seg, scatter_spec, scratch)?;
            for (offset, &(key, hash)) in keys_and_hashes[start_row..].iter().enumerate() {
                let r = start_row + offset;
                let p = usize::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
                    .expect("partition index fits in usize");
                let part = &mut self.scatter_parts[p];
                part.keys.push(key);
                for (ci, col) in part.cols.iter_mut().enumerate() {
                    col.push_from_resolved(&bufs.resolved_scatter[ci], r);
                }
            }
        }
        Ok(())
    }

    /// Ingests one pre-aggregated dictionary code run `(key, hash, code, count)`
    /// into the worker's L2 table (flushing to `flushed_parts` if L2 fills),
    /// updating every aggregate slot from the same dictionary at `code`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
    pub(crate) fn ingest_same_dict_code_run(
        &mut self,
        key_hash: (K, u64),
        code: Option<usize>,
        count: u64,
        seg: &DecodedSegment,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let (key, hash) = key_hash;
        if count == 0 {
            return Ok(());
        }
        if self.mode == Phase1Mode::HeavyHitter {
            let hh = self
                .hh_cache
                .as_deref_mut()
                .expect("hh_cache initialized in HeavyHitter mode");
            let slot = {
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                hh.probe_or_evict(key, hash, aggs, &store, &mut self.flushed_parts)
            };
            if self.num_aggs > 0 {
                let base = slot * self.num_aggs;
                if let Some(c) = code {
                    for (ai, kind) in aggs.iter().enumerate() {
                        hh.accs[base + ai].update_from_dict_entry(kind, seg, c, count, scratch)?;
                    }
                } else {
                    for (ai, kind) in aggs.iter().enumerate() {
                        if matches!(kind, AggKind::CountStar) {
                            hh.accs[base + ai].add_count(count);
                        }
                    }
                }
            }
            return Ok(());
        }
        let slot_idx = self.l2_get_or_insert(key, hash, aggs, scratch.local_dicts, scratch.arena);
        if self.num_aggs > 0 {
            let base = slot_idx * self.num_aggs;
            if let Some(c) = code {
                for (ai, kind) in aggs.iter().enumerate() {
                    self.l2_accs[base + ai].update_from_dict_entry(kind, seg, c, count, scratch)?;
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
            if self.mode == Phase1Mode::L2Table {
                self.on_l2_overflow(aggs);
            } else {
                self.flush_l2_to_parts();
            }
        }
        Ok(())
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
        match self.mode {
            Phase1Mode::L2Table => {
                let slot_idx = self.l2_get_or_insert(key, hash, aggs, dicts, arena);
                if self.num_aggs > 0 {
                    let base = slot_idx * self.num_aggs;
                    for ai in 0..self.num_aggs {
                        self.l2_accs[base + ai].add_count(count);
                    }
                }
                if self.l2_keys.len() >= PHASE1_L2_MAX_ENTRIES {
                    self.on_l2_overflow(aggs);
                }
                return;
            }
            Phase1Mode::HeavyHitter => {
                let hh = self
                    .hh_cache
                    .as_deref_mut()
                    .expect("hh_cache initialized in HeavyHitter mode");
                let store = StrStore::single(dicts, arena.as_slice());
                let slot = hh.probe_or_evict(key, hash, aggs, &store, &mut self.flushed_parts);
                if self.num_aggs > 0 {
                    let base = slot * self.num_aggs;
                    for ai in 0..self.num_aggs {
                        hh.accs[base + ai].add_count(count);
                    }
                }
                return;
            }
            Phase1Mode::Scattered => {}
        }
        let p = usize::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
            .expect("partition index fits in usize");
        let part = &mut self.scatter_parts[p];
        while count > 0 {
            let chunk = u16::try_from(count.min(u64::from(u16::MAX))).expect("clamped to u16");
            part.keys.push(key);
            part.run_lens.push(chunk);
            count -= u64::from(chunk);
        }
    }

    /// Ingests one row `(key, hash)` from `seg` at `row` (used for sparse subsets
    /// such as the `FixedPlusStr` empty-string split when mixed with non-empty rows).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reading aggregate inputs or dictionary decoding fails.
    #[inline]
    pub(crate) fn ingest_row(
        &mut self,
        key_hash: (K, u64),
        seg_row: (&DecodedSegment, usize),
        aggs_spec: (&[AggKind], &ScatterSpec),
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let (key, hash) = key_hash;
        let (seg, row) = seg_row;
        let (aggs, scatter_spec) = aggs_spec;

        match self.mode {
            Phase1Mode::L2Table => {
                let slot_idx =
                    self.l2_get_or_insert(key, hash, aggs, scratch.local_dicts, scratch.arena);
                if self.num_aggs > 0 {
                    let base = slot_idx * self.num_aggs;
                    for (ai, kind) in aggs.iter().enumerate() {
                        self.l2_accs[base + ai].update_from_segment(kind, seg, row, scratch)?;
                    }
                }
                if self.l2_keys.len() >= PHASE1_L2_MAX_ENTRIES {
                    self.on_l2_overflow(aggs);
                }
                return Ok(());
            }
            Phase1Mode::HeavyHitter => {
                let hh = self
                    .hh_cache
                    .as_deref_mut()
                    .expect("hh_cache initialized in HeavyHitter mode");
                let slot = {
                    let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                    hh.probe_or_evict(key, hash, aggs, &store, &mut self.flushed_parts)
                };
                if self.num_aggs > 0 {
                    let base = slot * self.num_aggs;
                    for (ai, kind) in aggs.iter().enumerate() {
                        hh.accs[base + ai].update_from_segment(kind, seg, row, scratch)?;
                    }
                }
                return Ok(());
            }
            Phase1Mode::Scattered => {}
        }

        let p = usize::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
            .expect("partition index fits in usize");
        let part = &mut self.scatter_parts[p];
        if scatter_spec.cols.is_empty() {
            if let Some(&last_k) = part.keys.last()
                && !part.run_lens.is_empty()
            {
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                if last_k.eq_key(key, &store) {
                    let last_rl = part.run_lens.last_mut().expect("non-empty run_lens");
                    if *last_rl < u16::MAX {
                        *last_rl += 1;
                        return Ok(());
                    }
                }
            }
            part.keys.push(key);
            part.run_lens.push(1);
        } else {
            part.keys.push(key);
            for (ci, &(proj_col, _)) in scatter_spec.cols.iter().enumerate() {
                part.cols[ci].push_from_segment(seg, proj_col, row, scratch)?;
            }
        }
        Ok(())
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
        self.l2_probes = self.l2_probes.saturating_add(1);
        let store = StrStore::single(dicts, arena.as_slice());
        if let Some((last_k, last_slot)) = self.rle_last
            && last_k.eq_key(key, &store)
        {
            self.l2_hits = self.l2_hits.saturating_add(1);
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
        } else {
            self.l2_hits = self.l2_hits.saturating_add(1);
        }
        let slot = idx as usize;
        self.rle_last = Some((key, slot));
        slot
    }

    /// Flushes the worker's L2 table into per-partition [`FlushedPart`] chunks.
    fn flush_l2_to_parts(&mut self) {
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
        self.l2_table = FlatTagTable::new();
        self.l2_keys = Vec::new();
        self.l2_hashes = Vec::new();
        self.l2_accs = Vec::new();
        self.rle_last = None;
    }

    /// Flushes `l2_table` and drains `hh_cache` into `flushed_parts` so any
    /// capacity growth is accounted in [`Self::allocated_bytes`] before final
    /// Phase 1 memory reservation sync.
    pub(crate) fn drain_l2_caches(&mut self) {
        self.flush_l2_to_parts();
        if let Some(mut hh) = self.hh_cache.take() {
            hh.drain_to_parts(&mut self.flushed_parts);
        }
    }

    /// Flushes any remaining L2 entries, tags all arena-backed [`GermanStr`]s with
    /// `worker_idx`, and returns the 16-partition chunks for Phase 2 handoff.
    pub(crate) fn finish(mut self, worker_idx: u16, aggs: &[AggKind]) -> FinishedWorkerParts<K> {
        self.drain_l2_caches();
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
        for sp in &mut self.scatter_parts {
            sp.tag_arena_id(worker_idx);
        }
        let distinct_out = self
            .distinct_streams
            .into_iter()
            .map(|ds| ds.finish(worker_idx))
            .collect();
        (self.flushed_parts, self.scatter_parts, distinct_out)
    }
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
        /// Lazily allocated pure-`u128` state allocated ONLY when `""` is observed.
        empty_str: Option<Box<WorkerKeyState<u128>>>,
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

    /// Drains any L2 hash tables and direct-mapped heavy-hitter caches into
    /// `flushed_parts` so final memory reservation sync accounts for drained
    /// partition buffer capacities before Phase 2 starts.
    pub(crate) fn drain_l2_caches(&mut self) {
        match self {
            Self::FixedU32(s) => s.drain_l2_caches(),
            Self::FixedU64(s) => s.drain_l2_caches(),
            Self::FixedU128(s) => s.drain_l2_caches(),
            Self::GermanStr(s) => s.drain_l2_caches(),
            Self::FixedPlusStr { main, empty_str } => {
                main.drain_l2_caches();
                if let Some(es) = empty_str.as_deref_mut() {
                    es.drain_l2_caches();
                }
            }
            Self::Empty { .. } | Self::Locked { .. } => {}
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
                        .map_or(0, WorkerKeyState::allocated_bytes)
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
                ingest_fixed_segment(state, schema, seg, aggs, scatter_spec, scratch, bufs, |w| {
                    let k = u32::try_from(w).expect("FixedU32 fits in u32");
                    (k, mix_u64(u64::from(k)))
                })?;
            }
            (Self::FixedU64(state), KeyLayout::FixedU64(schema)) => {
                ingest_fixed_segment(state, schema, seg, aggs, scatter_spec, scratch, bufs, |w| {
                    let k = u64::try_from(w).expect("FixedU64 fits in u64");
                    (k, mix_u64(k))
                })?;
            }
            (Self::FixedU128(state), KeyLayout::FixedU128(schema)) => {
                ingest_fixed_segment(state, schema, seg, aggs, scatter_spec, scratch, bufs, |k| {
                    (k, super::german_str::mix_u128(k))
                })?;
            }
            (Self::GermanStr(state), KeyLayout::GermanStr(schema)) => {
                // Fast L1 dict-code pre-aggregation (both CountStar-only and Same-Dict
                // Co-Pre-Aggregation where all aggregate inputs share the key's Dict codes!).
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
                        let hasher = scratch.hasher;
                        let dict_len = scratch.get_or_decode_str(values)?.len();
                        let max_dict = 262_144;
                        if dict_len <= max_dict {
                            if bufs.dict_counts.len() < dict_len {
                                bufs.dict_counts.resize(dict_len, 0);
                            }
                            bufs.active_codes.clear();
                            let mut null_count = 0u64;
                            if codes_validity.all_true() {
                                for r in 0..seg.len {
                                    let code = read_dict_code(codes, off + r);
                                    if bufs.dict_counts[code] == 0 {
                                        bufs.active_codes.push(
                                            u32::try_from(code).expect("dict code fits in u32"),
                                        );
                                    }
                                    bufs.dict_counts[code] += 1;
                                }
                            } else {
                                for r in 0..seg.len {
                                    let idx = off + r;
                                    if codes_validity.value(idx) {
                                        let code = read_dict_code(codes, idx);
                                        if bufs.dict_counts[code] == 0 {
                                            bufs.active_codes.push(
                                                u32::try_from(code).expect("dict code fits in u32"),
                                            );
                                        }
                                        bufs.dict_counts[code] += 1;
                                    } else {
                                        null_count += 1;
                                    }
                                }
                            }
                            let mut resolved_runs: Vec<(HashedGermanStr, Option<usize>, u64)> =
                                Vec::with_capacity(bufs.active_codes.len() + 1);
                            {
                                let cached = scratch.get_or_decode_str(values)?;
                                for &c32 in &bufs.active_codes {
                                    let c = c32 as usize;
                                    let cnt = u64::from(bufs.dict_counts[c]);
                                    bufs.dict_counts[c] = 0;
                                    let (gs, h) = cached.resolve(c, hasher);
                                    resolved_runs.push((HashedGermanStr::new(gs, h), Some(c), cnt));
                                }
                            }
                            if null_count > 0 {
                                let nh = hash_opt_bytes(hasher, None);
                                resolved_runs.push((
                                    HashedGermanStr::new(GermanStr::NULL, nh),
                                    None,
                                    null_count,
                                ));
                            }
                            if is_count_star_only {
                                for (hk, _, cnt) in resolved_runs {
                                    state.ingest_count_run(
                                        hk,
                                        hk.hash,
                                        cnt,
                                        aggs,
                                        scratch.local_dicts,
                                        scratch.arena,
                                    );
                                }
                            } else {
                                for (hk, code_opt, cnt) in resolved_runs {
                                    state.ingest_same_dict_code_run(
                                        (hk, hk.hash),
                                        code_opt,
                                        cnt,
                                        seg,
                                        aggs,
                                        scratch,
                                    )?;
                                }
                            }
                            return Ok(());
                        }
                    }
                }
                resolve_str_segment(
                    &seg.columns[schema.proj_col],
                    seg.len,
                    scratch,
                    &mut bufs.str_keys,
                )?;
                let khs: Vec<(HashedGermanStr, u64)> = bufs
                    .str_keys
                    .iter()
                    .map(|&(gs, h)| (HashedGermanStr::new(gs, h), h))
                    .collect();
                state.ingest_segment_rows(&khs, seg, aggs, scatter_spec, scratch, bufs)?;
            }
            (Self::GermanStr(state), KeyLayout::RowBytes(schema)) => {
                let converter = if let Some(c) = bufs.row_converter.as_ref() {
                    c
                } else {
                    bufs.row_converter = Some(schema.converter()?);
                    bufs.row_converter.as_ref().expect("just initialized")
                };
                let keys = schema.encode_segment(seg, converter, scratch.arena, scratch.ctx)?;
                let khs: Vec<(HashedGermanStr, u64)> = keys
                    .into_iter()
                    .map(|gs| {
                        let h = StrStore::single(&[], scratch.arena.as_slice())
                            .hash_with(gs, scratch.hasher);
                        (HashedGermanStr::new(gs, h), h)
                    })
                    .collect();
                state.ingest_segment_rows(&khs, seg, aggs, scatter_spec, scratch, bufs)?;
            }
            (Self::FixedPlusStr { main, empty_str }, KeyLayout::FixedPlusStr(schema)) => {
                schema.fixed_schema.pack_segment_u128(
                    seg,
                    scratch.dict_cache,
                    scratch.ctx,
                    &mut bufs.fixed_keys,
                )?;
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
                    let hasher = scratch.hasher;
                    let null_hash = hash_opt_bytes(hasher, None);
                    bufs.str_keys.clear();
                    bufs.str_keys.reserve(seg.len);
                    {
                        let cached = scratch.get_or_decode_str(values)?;
                        if codes_validity.all_true() {
                            for r in 0..seg.len {
                                let code = read_dict_code(codes, off + r);
                                if cached.is_empty_str_code(code) {
                                    bufs.str_keys.push((GermanStr::EMPTY, 0));
                                } else {
                                    bufs.str_keys.push(cached.resolve(code, hasher));
                                }
                            }
                        } else {
                            for r in 0..seg.len {
                                let idx = off + r;
                                if codes_validity.value(idx) {
                                    let code = read_dict_code(codes, idx);
                                    if cached.is_empty_str_code(code) {
                                        bufs.str_keys.push((GermanStr::EMPTY, 0));
                                    } else {
                                        bufs.str_keys.push(cached.resolve(code, hasher));
                                    }
                                } else {
                                    bufs.str_keys.push((GermanStr::NULL, null_hash));
                                }
                            }
                        }
                    }
                    for r in 0..seg.len {
                        let fixed = bufs.fixed_keys[r];
                        let (gs, sh) = bufs.str_keys[r];
                        if gs.is_empty_non_null() {
                            let es = empty_str.get_or_insert_with(|| {
                                Box::new(WorkerKeyState::new(aggs, scatter_spec, false))
                            });
                            es.ingest_row(
                                (fixed, mix_u128(fixed)),
                                (seg, r),
                                (aggs, scatter_spec),
                                scratch,
                            )?;
                        } else {
                            let h = mix_u128(fixed) ^ sh.rotate_left(17);
                            main.ingest_row(
                                ((fixed, HashedGermanStr::new(gs, sh)), h),
                                (seg, r),
                                (aggs, scatter_spec),
                                scratch,
                            )?;
                        }
                    }
                    return Ok(());
                }
                resolve_str_segment(
                    &seg.columns[schema.str_col.proj_col],
                    seg.len,
                    scratch,
                    &mut bufs.str_keys,
                )?;
                if main.distinct_streams.is_empty() {
                    for r in 0..seg.len {
                        let fixed = bufs.fixed_keys[r];
                        let (gs, sh) = bufs.str_keys[r];
                        if gs.is_empty_non_null() {
                            let es = empty_str.get_or_insert_with(|| {
                                Box::new(WorkerKeyState::new(aggs, scatter_spec, false))
                            });
                            es.ingest_row(
                                (fixed, mix_u128(fixed)),
                                (seg, r),
                                (aggs, scatter_spec),
                                scratch,
                            )?;
                        } else {
                            let h = mix_u128(fixed) ^ sh.rotate_left(17);
                            main.ingest_row(
                                ((fixed, HashedGermanStr::new(gs, sh)), h),
                                (seg, r),
                                (aggs, scatter_spec),
                                scratch,
                            )?;
                        }
                    }
                } else {
                    let khs: Vec<((u128, HashedGermanStr), u64)> = (0..seg.len)
                        .map(|r| {
                            let fixed = bufs.fixed_keys[r];
                            let (gs, sh) = bufs.str_keys[r];
                            let h = mix_u128(fixed) ^ sh.rotate_left(17);
                            ((fixed, HashedGermanStr::new(gs, sh)), h)
                        })
                        .collect();
                    main.ingest_segment_rows(&khs, seg, aggs, scatter_spec, scratch, bufs)?;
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

/// Returns `true` when every non-`CountStar` aggregate in `aggs` reads from a
/// [`VortexColumn::Dict`] sharing the exact same `codes` buffer, `offset`, and
/// `codes_validity` as the group key's dictionary column.
fn aggs_share_same_dict(
    aggs: &[AggKind],
    seg: &DecodedSegment,
    key_codes: &vortex::array::arrays::PrimitiveArray,
    key_offset: usize,
    key_validity: &vortex::mask::Mask,
) -> bool {
    let key_ptr = prim_data_ptr(key_codes);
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
        let same_buf = codes.ptype() == key_codes.ptype()
            && codes.len() == key_codes.len()
            && prim_data_ptr(codes) == key_ptr;
        if !same_buf || *offset != key_offset || codes_validity != key_validity {
            return false;
        }
    }
    true
}

/// Returns the raw data pointer address of a [`PrimitiveArray`]'s backing buffer
/// for identity comparison across shared dictionary code arrays.
#[inline]
fn prim_data_ptr(arr: &vortex::array::arrays::PrimitiveArray) -> usize {
    use vortex::dtype::PType;
    match arr.ptype() {
        PType::U8 => arr.as_slice::<u8>().as_ptr() as usize,
        PType::U16 => arr.as_slice::<u16>().as_ptr() as usize,
        PType::U32 => arr.as_slice::<u32>().as_ptr() as usize,
        PType::U64 => arr.as_slice::<u64>().as_ptr() as usize,
        PType::I8 => arr.as_slice::<i8>().as_ptr() as usize,
        PType::I16 => arr.as_slice::<i16>().as_ptr() as usize,
        PType::I32 => arr.as_slice::<i32>().as_ptr() as usize,
        PType::I64 => arr.as_slice::<i64>().as_ptr() as usize,
        _ => 0,
    }
}

/// Shared segment-level ingestion helper for `FixedU32`, `FixedU64`, and `FixedU128`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal generic helper over fixed-width key layouts"
)]
fn ingest_fixed_segment<K: GroupKey>(
    state: &mut WorkerKeyState<K>,
    schema: &FixedKeySchema,
    seg: &DecodedSegment,
    aggs: &[AggKind],
    scatter_spec: &ScatterSpec,
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
    map_word: impl Fn(u128) -> (K, u64),
) -> DataFusionResult<()> {
    schema.pack_segment_u128(seg, scratch.dict_cache, scratch.ctx, &mut bufs.fixed_keys)?;
    let khs: Vec<(K, u64)> = bufs.fixed_keys.iter().map(|&w| map_word(w)).collect();
    state.ingest_segment_rows(&khs, seg, aggs, scatter_spec, scratch, bufs)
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
            schema.pack_segment_u128(seg, scratch.dict_cache, scratch.ctx, &mut bufs.fixed_keys)?;
            for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                let k = u32::try_from(w).expect("FixedU32 fits in u32");
                if let Some(slot) = locked.lookup_u32(k) {
                    update_locked_slot(accs, seen, slot, num_aggs, aggs, seg, r, scratch)?;
                }
            }
        }
        KeyLayout::FixedU64(schema) => {
            schema.pack_segment_u128(seg, scratch.dict_cache, scratch.ctx, &mut bufs.fixed_keys)?;
            for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                let k = u64::try_from(w).expect("FixedU64 fits in u64");
                if let Some(slot) = locked.lookup_u64(k) {
                    update_locked_slot(accs, seen, slot, num_aggs, aggs, seg, r, scratch)?;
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
            resolve_str_segment(
                &seg.columns[schema.str_col.proj_col],
                seg.len,
                scratch,
                &mut bufs.str_keys,
            )?;
            for r in 0..seg.len {
                let fixed = bufs.fixed_keys[r];
                let (gs, sh) = bufs.str_keys[r];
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
    /// 16 partitions of `FixedPlusStr` (`main` + lazy `empty_str` pure-`u128` partitions).
    FixedPlusStr {
        /// Non-empty and `NULL` string key partitions.
        main: [PartitionSlot<(u128, HashedGermanStr)>; NUM_PARTITIONS],
        /// Lazily populated non-null `""` pure-`u128` partitions.
        empty_str: Box<[PartitionSlot<u128>; NUM_PARTITIONS]>,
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
