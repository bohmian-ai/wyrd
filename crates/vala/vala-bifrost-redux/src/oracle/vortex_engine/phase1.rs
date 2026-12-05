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

use super::agg_state::{AccSlot, AggKind, ScatterSpec, TypedScatterCol};
use super::count_distinct::{
    DISTINCT_PARTITIONS, DistinctChunkAny, DistinctPartitionChunks, DistinctStreamAny,
    DistinctValKind, GroupKey,
};
use super::german_str::{GermanStr, SharedBorrowedDicts, StrArena, StrStore, mix_u64, table_hash};
use super::key_layout::{FixedKeySchema, KeyLayout};
use super::unordered_limit::LockedKeys;
use super::vector::{DecodedSegment, WorkerScratch, resolve_str_segment};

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
    /// Lazily initialized Arrow `RowConverter` for `RowBytes` key layouts.
    pub(crate) row_converter: Option<arrow::row::RowConverter>,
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
            rle_last: None,
            scattered_mode: false,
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
        l2.saturating_add(flushed)
            .saturating_add(scatter)
            .saturating_add(distinct)
    }

    /// Ingests one row `(key, hash)` from `seg` at `row`.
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

        // 1. Feed isolated COUNT(DISTINCT) streams (strictly separate from SUM/COUNT/AVG).
        for ds in &mut self.distinct_streams {
            ds.ingest_row(key, hash, seg, row, scratch)?;
        }

        // 2. Feed main L2 table or 16-way scatter.
        if !self.scattered_mode {
            let slot_idx =
                self.l2_get_or_insert(key, hash, aggs, scratch.local_dicts, scratch.arena);
            if self.num_aggs > 0 {
                let base = slot_idx * self.num_aggs;
                for (ai, kind) in aggs.iter().enumerate() {
                    self.l2_accs[base + ai].update_from_segment(kind, seg, row, scratch)?;
                }
            }
            if self.l2_keys.len() >= PHASE1_L2_MAX_ENTRIES {
                self.flush_l2_to_parts();
                self.scattered_mode = true;
            }
            return Ok(());
        }

        // Scattered mode: 16 L1/TLB-resident partition streams.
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
        dicts: &[Arc<vortex::array::arrays::VarBinViewArray>],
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

    /// Flushes any remaining L2 entries, tags all arena-backed [`GermanStr`]s with
    /// `worker_idx`, and returns the 16-partition chunks for Phase 2 handoff.
    pub(crate) fn finish(mut self, worker_idx: u16, aggs: &[AggKind]) -> FinishedWorkerParts<K> {
        self.flush_l2_to_parts();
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
    /// Single `GermanStr` (or `RowBytes`) key state.
    GermanStr(WorkerKeyState<GermanStr>),
    /// `FixedPlusStr` with lazy empty-varlen (`""`) split structurally distinct from `NULL`.
    FixedPlusStr {
        /// Main `(u64, GermanStr)` state for `NULL` and non-empty strings.
        main: WorkerKeyState<(u64, GermanStr)>,
        /// Lazily allocated pure-`u64` state allocated ONLY when `""` is observed.
        empty_str: Option<Box<WorkerKeyState<u64>>>,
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
                for r in 0..seg.len {
                    for (ai, kind) in aggs.iter().enumerate() {
                        accs[ai].update_from_segment(kind, seg, r, scratch)?;
                    }
                    for ds in distinct.iter_mut() {
                        ds.ingest_row((), 0, seg, r, scratch)?;
                    }
                }
            }
            (Self::FixedU32(state), KeyLayout::FixedU32(schema)) => {
                ingest_fixed_segment(
                    state,
                    schema,
                    seg,
                    aggs,
                    scatter_spec,
                    scratch,
                    &mut bufs.fixed_keys,
                    |w| {
                        let k = u32::try_from(w).expect("FixedU32 fits in u32");
                        (k, mix_u64(u64::from(k)))
                    },
                )?;
            }
            (Self::FixedU64(state), KeyLayout::FixedU64(schema)) => {
                ingest_fixed_segment(
                    state,
                    schema,
                    seg,
                    aggs,
                    scatter_spec,
                    scratch,
                    &mut bufs.fixed_keys,
                    |w| {
                        let k = u64::try_from(w).expect("FixedU64 fits in u64");
                        (k, mix_u64(k))
                    },
                )?;
            }
            (Self::FixedU128(state), KeyLayout::FixedU128(schema)) => {
                ingest_fixed_segment(
                    state,
                    schema,
                    seg,
                    aggs,
                    scatter_spec,
                    scratch,
                    &mut bufs.fixed_keys,
                    |k| (k, super::german_str::mix_u128(k)),
                )?;
            }
            (Self::GermanStr(state), KeyLayout::GermanStr(schema)) => {
                resolve_str_segment(
                    &seg.columns[schema.proj_col],
                    seg.len,
                    scratch,
                    &mut bufs.str_keys,
                )?;
                for (r, &(gs, h)) in bufs.str_keys.iter().enumerate() {
                    state.ingest_row((gs, h), (seg, r), (aggs, scatter_spec), scratch)?;
                }
            }
            (Self::GermanStr(state), KeyLayout::RowBytes(schema)) => {
                let converter = if let Some(c) = bufs.row_converter.as_ref() {
                    c
                } else {
                    bufs.row_converter = Some(schema.converter()?);
                    bufs.row_converter.as_ref().expect("just initialized")
                };
                let keys = schema.encode_segment(seg, converter, scratch.arena, scratch.ctx)?;
                for (r, gs) in keys.into_iter().enumerate() {
                    let h = StrStore::single(&[], scratch.arena.as_slice())
                        .hash_with(gs, scratch.hasher);
                    state.ingest_row((gs, h), (seg, r), (aggs, scatter_spec), scratch)?;
                }
            }
            (Self::FixedPlusStr { main, empty_str }, KeyLayout::FixedPlusStr(schema)) => {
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
                    let fixed = u64::try_from(bufs.fixed_keys[r])
                        .expect("FixedPlusStr fixed key fits in u64");
                    let (gs, sh) = bufs.str_keys[r];
                    if gs.is_empty_non_null() {
                        // Lazily split non-null `""` into pure-u64 state (structurally disjoint from NULL).
                        let es = empty_str.get_or_insert_with(|| {
                            Box::new(WorkerKeyState::new(aggs, scatter_spec, false))
                        });
                        es.ingest_row(
                            (fixed, mix_u64(fixed)),
                            (seg, r),
                            (aggs, scatter_spec),
                            scratch,
                        )?;
                    } else {
                        let h = mix_u64(fixed) ^ sh.rotate_left(17);
                        main.ingest_row(((fixed, gs), h), (seg, r), (aggs, scatter_spec), scratch)?;
                    }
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
    fixed_buf: &mut Vec<u128>,
    map_word: impl Fn(u128) -> (K, u64),
) -> DataFusionResult<()> {
    schema.pack_segment_u128(seg, scratch.dict_cache, scratch.ctx, fixed_buf)?;
    for (r, &w) in fixed_buf.iter().enumerate() {
        let kh = map_word(w);
        state.ingest_row(kh, (seg, r), (aggs, scatter_spec), scratch)?;
    }
    Ok(())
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
                let fixed =
                    u64::try_from(bufs.fixed_keys[r]).expect("FixedPlusStr fixed fits in u64");
                let (gs, sh) = bufs.str_keys[r];
                let h = mix_u64(fixed) ^ sh.rotate_left(17);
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
    /// 16 partitions of `GermanStr` (or `RowBytes`) keys.
    GermanStr([PartitionSlot<GermanStr>; NUM_PARTITIONS]),
    /// 16 partitions of `FixedPlusStr` (`main` + lazy `empty_str` pure-`u64` partitions).
    FixedPlusStr {
        /// Non-empty and `NULL` string key partitions.
        main: [PartitionSlot<(u64, GermanStr)>; NUM_PARTITIONS],
        /// Lazily populated non-null `""` pure-`u64` partitions.
        empty_str: Box<[PartitionSlot<u64>; NUM_PARTITIONS]>,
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
