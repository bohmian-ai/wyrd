//! Worker-local L2 pre-aggregation table and 32-way L1/TLB-resident scatter
//! lifecycle for generic [`GroupKey`] types.

use datafusion::error::Result as DataFusionResult;
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;

use super::super::agg_state::{
    AccSlot, AggKind, PreResolvedDictAgg, ResolvedSegment, RowSelection, ScatterSpec,
};
use super::super::count_distinct::{DistinctChunkAny, DistinctStreamAny, DistinctValKind};
use super::super::german_str::{BorrowedDict, StrArena, StrStore, mix_u64, mix_u128, table_hash};
use super::super::key_layout::GroupKey;
use super::super::memory::TrackedReservation;
use super::super::partitions::{FlushedPart, NUM_PARTITIONS, PartitionScatter, SCATTER_BLOCK_CAP};
use super::super::vector::WorkerScratch;
use super::dictionary::RedecodeCtx;
use super::{INGEST_L2_MAX_ENTRIES, SegmentWorkBufs};

/// Fixed-width integer [`GroupKey`] supporting static extraction from packed
/// `u128` words and register-only hashing.
pub(crate) trait FixedIntKey: GroupKey + Eq {
    /// Extracts `Self` from a packed `u128` key word.
    fn from_u128_word(word: u128) -> Self;

    /// Computes the 64-bit hash of `self` without touching string storage.
    fn hash_fixed(self) -> u64;
}

impl FixedIntKey for u32 {
    #[inline]
    fn from_u128_word(word: u128) -> Self {
        Self::try_from(word).expect("FixedU32 key fits in u32")
    }

    #[inline]
    fn hash_fixed(self) -> u64 {
        mix_u64(u64::from(self))
    }
}

impl FixedIntKey for u64 {
    #[inline]
    fn from_u128_word(word: u128) -> Self {
        Self::try_from(word).expect("FixedU64 key fits in u64")
    }

    #[inline]
    fn hash_fixed(self) -> u64 {
        mix_u64(self)
    }
}

impl FixedIntKey for u128 {
    #[inline]
    fn from_u128_word(word: u128) -> Self {
        word
    }

    #[inline]
    fn hash_fixed(self) -> u64 {
        mix_u128(self)
    }
}

/// Burst width for ingest stack-resident SWWC staging (`32 × 4 × 16 B = 2 KiB`
/// for `u128`, flushing one full 64 B cache line per radix partition).
pub(crate) const INGEST_SWWC_BURST: usize = 4;

/// Stack-resident 32-way software write-combining (SWWC) staging buffer for
/// non-RLE key scatter (such as inline-payload `u128` scatter), flushing
/// 4-key (64 B for `u128`) cache-line bursts into [`WorkerKeyState`].
pub(crate) struct IngestSwwcStage<K: GroupKey> {
    /// Per-partition staged keys (`32 × 4`).
    buf: [[K; INGEST_SWWC_BURST]; NUM_PARTITIONS],
    /// Number of staged keys in each partition (`0..INGEST_SWWC_BURST`).
    lens: [u8; NUM_PARTITIONS],
}

impl<K: GroupKey> IngestSwwcStage<K> {
    /// Creates an empty stack-resident [`IngestSwwcStage`].
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            buf: [[K::ZERO; INGEST_SWWC_BURST]; NUM_PARTITIONS],
            lens: [0; NUM_PARTITIONS],
        }
    }

    /// Stages one key routed by `hash` into its partition slot, flushing a
    /// full [`INGEST_SWWC_BURST`]-key burst to `state` when the slot fills.
    #[inline]
    pub(crate) fn push(&mut self, key: K, hash: u64, state: &mut WorkerKeyState<K>) {
        let p = usize::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
            .expect("partition index fits in usize");
        let cur = usize::from(self.lens[p]);
        self.buf[p][cur] = key;
        if cur + 1 == INGEST_SWWC_BURST {
            state.push_scatter_keys_burst(p, &self.buf[p]);
            self.lens[p] = 0;
        } else {
            self.lens[p] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }

    /// Flushes all partial-burst remainders into `state`.
    #[inline]
    pub(crate) fn flush(self, state: &mut WorkerKeyState<K>) {
        for (p, &cnt) in self.lens.iter().enumerate() {
            let n = usize::from(cnt);
            if n > 0 {
                state.push_scatter_keys_burst(p, &self.buf[p][..n]);
            }
        }
    }
}

/// Stack-resident 32-way SWWC staging buffer for pre-collapsed `(key, run_len)`
/// RLE runs, flushing [`INGEST_SWWC_BURST`]-entry bursts directly into
/// [`WorkerKeyState::push_scatter_rle_burst`] with zero per-bucket equality
/// checks.
pub(crate) struct IngestSwwcRunStage<K: GroupKey> {
    /// Per-partition staged keys (`32 × 4`).
    buf: [[K; INGEST_SWWC_BURST]; NUM_PARTITIONS],
    /// Per-partition staged RLE run lengths (`32 × 4`).
    rle_lens: [[u16; INGEST_SWWC_BURST]; NUM_PARTITIONS],
    /// Number of staged entries in each partition (`0..INGEST_SWWC_BURST`).
    lens: [u8; NUM_PARTITIONS],
}

impl<K: GroupKey> IngestSwwcRunStage<K> {
    /// Creates an empty stack-resident [`IngestSwwcRunStage`].
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            buf: [[K::ZERO; INGEST_SWWC_BURST]; NUM_PARTITIONS],
            rle_lens: [[0; INGEST_SWWC_BURST]; NUM_PARTITIONS],
            lens: [0; NUM_PARTITIONS],
        }
    }

    /// Stages one pre-collapsed `(key, run_len)` run routed by `hash`, flushing
    /// a full [`INGEST_SWWC_BURST`]-entry burst to `state` when the slot fills.
    #[inline]
    pub(crate) fn push_run(
        &mut self,
        key: K,
        hash: u64,
        run_len: u16,
        state: &mut WorkerKeyState<K>,
    ) {
        let p = usize::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
            .expect("partition index fits in usize");
        let cur = usize::from(self.lens[p]);
        self.buf[p][cur] = key;
        self.rle_lens[p][cur] = run_len;
        if cur + 1 == INGEST_SWWC_BURST {
            state.push_scatter_rle_burst(p, &self.buf[p], &self.rle_lens[p]);
            self.lens[p] = 0;
        } else {
            self.lens[p] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }

    /// Flushes all partial-burst remainders into `state`.
    #[inline]
    pub(crate) fn flush(self, state: &mut WorkerKeyState<K>) {
        for (p, &cnt) in self.lens.iter().enumerate() {
            let n = usize::from(cnt);
            if n > 0 {
                state.push_scatter_rle_burst(p, &self.buf[p][..n], &self.rle_lens[p][..n]);
            }
        }
    }
}

/// Stack-resident 32-way SWWC staging buffer with L1 consecutive-key RLE
/// collapsing for count-only (`cols.is_empty()`) ingest scatter.
pub(crate) struct IngestRleSwwcStage<K: GroupKey> {
    /// Per-partition staged keys (`32 × 4`).
    buf: [[K; INGEST_SWWC_BURST]; NUM_PARTITIONS],
    /// Per-partition staged RLE run lengths (`32 × 4`).
    rle_lens: [[u16; INGEST_SWWC_BURST]; NUM_PARTITIONS],
    /// Number of staged entries in each partition (`0..INGEST_SWWC_BURST`).
    lens: [u8; NUM_PARTITIONS],
}

impl<K: GroupKey> IngestRleSwwcStage<K> {
    /// Creates an empty stack-resident [`IngestRleSwwcStage`].
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            buf: [[K::ZERO; INGEST_SWWC_BURST]; NUM_PARTITIONS],
            rle_lens: [[0; INGEST_SWWC_BURST]; NUM_PARTITIONS],
            lens: [0; NUM_PARTITIONS],
        }
    }

    /// Stages one count-only row routed by `hash`, collapsing consecutive
    /// identical keys in L1 and flushing [`INGEST_SWWC_BURST`]-entry bursts
    /// into `state`.
    #[inline]
    pub(crate) fn push(
        &mut self,
        key: K,
        hash: u64,
        store: &StrStore<'_>,
        state: &mut WorkerKeyState<K>,
    ) {
        let p = usize::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
            .expect("partition index fits in usize");
        let cur = usize::from(self.lens[p]);
        if cur > 0
            && self.buf[p][cur - 1].eq_key(key, store)
            && self.rle_lens[p][cur - 1] < u16::MAX
        {
            self.rle_lens[p][cur - 1] += 1;
            return;
        }
        self.buf[p][cur] = key;
        self.rle_lens[p][cur] = 1;
        if cur + 1 == INGEST_SWWC_BURST {
            state.push_scatter_rle_burst(p, &self.buf[p], &self.rle_lens[p]);
            self.lens[p] = 0;
        } else {
            self.lens[p] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }

    /// Flushes all partial-burst remainders into `state`.
    #[inline]
    pub(crate) fn flush(self, state: &mut WorkerKeyState<K>) {
        for (p, &cnt) in self.lens.iter().enumerate() {
            let n = usize::from(cnt);
            if n > 0 {
                state.push_scatter_rle_burst(p, &self.buf[p][..n], &self.rle_lens[p][..n]);
            }
        }
    }
}

/// Completed ingest chunks extracted from one worker for handoff to the merge stage.
pub(crate) struct FinishedWorkerParts<K: GroupKey> {
    /// Pre-aggregated L2-flushed chunks per radix partition.
    pub(crate) flushed: [Vec<FlushedPart<K>>; NUM_PARTITIONS],
    /// Raw scattered chunks per radix partition.
    pub(crate) scattered: [Vec<PartitionScatter<K>>; NUM_PARTITIONS],
    /// Grouped `COUNT(DISTINCT)` chunks per aggregate index.
    pub(crate) distinct: Vec<(usize, [DistinctChunkAny<K>; NUM_PARTITIONS])>,
    /// Optional 1-slot `NULL` side accumulator for single-column nullable fixed keys.
    pub(crate) null_acc: Option<Vec<AccSlot>>,
    /// Optional global `COUNT(DISTINCT)` chunks for the single-column `NULL` side group.
    pub(crate) null_distinct: Vec<(usize, [DistinctChunkAny<()>; NUM_PARTITIONS])>,
}

/// Worker-local ingest state for a generic [`GroupKey`] `K`.
///
/// Begins in L2 pre-aggregation mode (`<= INGEST_L2_MAX_ENTRIES` distinct keys)
/// with a 1-register consecutive-key RLE cache. On overflow, transitions once
/// through [`Self::enter_scatter_mode`] into `NUM_PARTITIONS`-way L1/TLB-resident
/// chunked scatter streams.
pub(crate) struct WorkerKeyState<K: GroupKey> {
    /// Open-addressed L2 pre-aggregation table mapping `table_hash(h)` to slot index.
    l2_table: FlatTagTable<u32>,
    /// Distinct keys stored in the L2 pre-aggregation table.
    l2_keys: Vec<K>,
    /// Precomputed 64-bit hashes aligned with [`Self::l2_keys`].
    l2_hashes: Vec<u64>,
    /// Flat row-major L2 accumulator slots (`l2_keys.len() * num_aggs`).
    l2_accs: Vec<AccSlot>,
    /// 1-register consecutive-key RLE cache `(last_key, last_l2_slot)`.
    rle_last: Option<(K, usize)>,
    /// `true` once the L2 table overflowed and this worker switched to scatter mode.
    scattered_mode: bool,
    /// Pre-aggregated chunks flushed from L2 per radix partition.
    flushed_parts: [Vec<FlushedPart<K>>; NUM_PARTITIONS],
    /// Completed fixed-capacity scatter blocks per radix partition.
    completed_scatter_parts: [Vec<PartitionScatter<K>>; NUM_PARTITIONS],
    /// Active scatter block per radix partition.
    scatter_parts: [PartitionScatter<K>; NUM_PARTITIONS],
    /// Isolated grouped `COUNT(DISTINCT)` streams.
    distinct_streams: Vec<DistinctStreamAny<K>>,
    /// Dedicated 1-slot `NULL` side accumulator for single-column nullable fixed keys.
    null_acc: Option<Vec<AccSlot>>,
    /// Dedicated `COUNT(DISTINCT)` streams for the single-column `NULL` side group.
    null_distinct: Vec<DistinctStreamAny<()>>,
    /// Number of aggregate expressions per group (`aggs.len()`).
    num_aggs: usize,
}

impl<K: GroupKey> WorkerKeyState<K> {
    /// Creates a new [`WorkerKeyState`] for `aggs` and `scatter_spec`.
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

    /// Returns `true` when this worker has transitioned out of L2 pre-aggregation
    /// into partitioned scatter mode.
    #[inline]
    pub(crate) fn is_scattered(&self) -> bool {
        self.scattered_mode
    }

    /// Returns `true` when this worker has no `COUNT(DISTINCT)` streams.
    #[inline]
    pub(crate) fn has_no_distinct_streams(&self) -> bool {
        self.distinct_streams.is_empty()
    }

    /// Appends pre-partitioned [`FlushedPart`] chunks (e.g. flushed from a
    /// `DenseU32Table`) into this worker's `flushed_parts`.
    pub(crate) fn push_flushed_parts(&mut self, by_part: [FlushedPart<K>; NUM_PARTITIONS]) {
        for (p, chunk) in by_part.into_iter().enumerate() {
            if !chunk.keys.is_empty() {
                self.flushed_parts[p].push(chunk);
            }
        }
    }

    /// Releases worker-local dedup caches on all grouped and `NULL`-side
    /// `COUNT(DISTINCT)` streams so merge handoff carries zero dead cache bytes.
    pub(crate) fn clear_distinct_dedup_caches(&mut self) {
        for ds in &mut self.distinct_streams {
            ds.clear_dedup_cache();
        }
        for ds in &mut self.null_distinct {
            ds.clear_dedup_cache();
        }
    }

    /// Feeds all grouped `COUNT(DISTINCT)` streams for a segment whose
    /// non-distinct aggregates are handled externally (e.g. by `DenseU32Table`).
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if distinct stream
    /// ingestion or dictionary decoding fails.
    pub(crate) fn ingest_distinct_streams(
        &mut self,
        keys_and_hashes: &[(K, u64)],
        selection: RowSelection<'_>,
        seg: &super::super::vector::DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        work: &mut SegmentWorkBufs,
    ) -> DataFusionResult<()> {
        for ds in &mut self.distinct_streams {
            ds.ingest_segment_grouped(keys_and_hashes, selection, seg, scratch, work, None)?;
        }
        Ok(())
    }

    /// Flushes the L2 table into per-partition [`FlushedPart`] chunks and
    /// transitions this worker into partitioned scatter mode.
    ///
    /// This is the single authoritative L2→scatter transition point, guaranteeing
    /// L2 entries are always flushed and L2 buffers released before scatter begins.
    #[inline]
    fn enter_scatter_mode(&mut self) {
        self.flush_l2_to_parts(false);
        self.scattered_mode = true;
    }

    /// Scatters one count-only row (`scattered_mode == true`, `cols.is_empty()`)
    /// directly into the `NUM_PARTITIONS`-way RLE scatter buffers, rolling blocks
    /// only when `keys.len() == keys.capacity()`.
    #[inline]
    pub(crate) fn scatter_count_only_row(&mut self, key: K, hash: u64, store: &StrStore<'_>) {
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
        if part.keys.len() == part.keys.capacity()
            || (!part.keys.is_empty() && part.run_lens.is_empty())
        {
            self.roll_scatter_block(p, 1, true);
        }
        let part = &mut self.scatter_parts[p];
        part.keys.push(key);
        part.run_lens.push(1);
    }

    /// Appends a non-RLE burst of `keys` to partition `p`, rolling the active
    /// scatter block if needed (or if the active block holds RLE `run_lens`)
    /// without allocating `run_lens`.
    #[inline]
    pub(crate) fn push_scatter_keys_burst(&mut self, p: usize, keys: &[K]) {
        let cur = &self.scatter_parts[p];
        if !cur.run_lens.is_empty()
            || cur.keys.len().saturating_add(keys.len()) > cur.keys.capacity()
        {
            self.roll_scatter_block(p, keys.len(), false);
        }
        self.scatter_parts[p].keys.extend_from_slice(keys);
    }

    /// Appends an RLE burst of `(keys, run_lens)` to partition `p`, rolling
    /// the active scatter block if needed (or if the active block is non-RLE).
    #[inline]
    pub(crate) fn push_scatter_rle_burst(&mut self, p: usize, keys: &[K], run_lens: &[u16]) {
        let cur = &self.scatter_parts[p];
        if (!cur.keys.is_empty() && cur.run_lens.is_empty())
            || cur.keys.len().saturating_add(keys.len()) > cur.keys.capacity()
        {
            self.roll_scatter_block(p, keys.len(), true);
        }
        let part = &mut self.scatter_parts[p];
        part.keys.extend_from_slice(keys);
        part.run_lens.extend_from_slice(run_lens);
    }

    /// Ingests one count-only row (`scatter_spec.cols.is_empty()`, no `COUNT(DISTINCT)`)
    /// into L2 or the `NUM_PARTITIONS`-way RLE scatter buffers.
    #[inline]
    pub(crate) fn ingest_count_only_row(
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
            if self.l2_keys.len() >= INGEST_L2_MAX_ENTRIES {
                self.enter_scatter_mode();
            }
            return;
        }
        let store = StrStore::single(local_dicts, arena.as_slice());
        self.scatter_count_only_row(key, hash, &store);
    }

    /// Ensures partition `p`'s active scatter block has room for at least `needed`
    /// additional rows without reallocating and matches `with_rle` mode, archiving
    /// the previous block into `completed_scatter_parts[p]` when full or switching
    /// between RLE and non-RLE scatter.
    ///
    /// Uses progressive block sizing (`SCATTER_BLOCK_CAP * {1, 2, 4, 8}` up to
    /// `65_536` rows) so small/moderate queries keep low per-partition overhead
    /// while 100M-row scatter queries cut block-roll allocations and mimalloc
    /// page-extension churn by 4x–8x.
    #[inline]
    fn roll_scatter_block(&mut self, p: usize, needed: usize, with_rle: bool) {
        let cur = &mut self.scatter_parts[p];
        let mode_mismatch = !cur.keys.is_empty() && (cur.run_lens.is_empty() == with_rle);
        if mode_mismatch || cur.keys.len().saturating_add(needed) > cur.keys.capacity() {
            let block_cap = match self.completed_scatter_parts[p].len() {
                0 => SCATTER_BLOCK_CAP,
                1 => SCATTER_BLOCK_CAP * 2,
                2 => SCATTER_BLOCK_CAP * 4,
                _ => SCATTER_BLOCK_CAP * 8,
            };
            let cap = block_cap.max(needed);
            let fresh = PartitionScatter::with_capacity_like(cur, cap, with_rle);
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
            if self.l2_keys.len() >= INGEST_L2_MAX_ENTRIES {
                self.enter_scatter_mode();
            }
            return;
        }
        let store = StrStore::single(local_dicts, arena.as_slice());
        self.scatter_count_only_row(key, hash, &store);
    }

    /// Runs Phase 1 distinct-stream ingestion and L2 pre-aggregation over
    /// `keys_and_hashes`, returning the first row index `start_pos` that must
    /// be scattered (or `keys_and_hashes.len()` when all rows were consumed in
    /// L2 or `distinct_only` mode).
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if distinct stream
    /// ingestion or dictionary decoding fails.
    pub(crate) fn ingest_segment_l2_and_distinct(
        &mut self,
        keys_and_hashes: &[(K, u64)],
        selection: RowSelection<'_>,
        resolved: ResolvedSegment<'_>,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
        work: &mut SegmentWorkBufs,
    ) -> DataFusionResult<usize> {
        if keys_and_hashes.is_empty() {
            return Ok(0);
        }
        let distinct_only = !aggs.is_empty() && aggs.iter().all(AggKind::is_count_distinct);
        let mut null_positions: Vec<usize> = Vec::new();
        // 1. Feed isolated COUNT(DISTINCT) streams in one segment-level pass.
        for (idx, ds) in self.distinct_streams.iter_mut().enumerate() {
            let track = (distinct_only && idx == 0).then_some(&mut null_positions);
            ds.ingest_segment_grouped(
                keys_and_hashes,
                selection,
                resolved.seg,
                scratch,
                work,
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
            return Ok(keys_and_hashes.len());
        }

        // 2. Process rows in L2 mode until selection ends or L2 overflows.
        let mut start_pos = 0usize;
        if !self.scattered_mode {
            if self.num_aggs > 1 {
                work.l2_slot_indices.clear();
                work.l2_slot_indices.reserve(keys_and_hashes.len());
                let mut overflowed = false;
                for (pos, &(key, hash)) in keys_and_hashes.iter().enumerate() {
                    let slot_idx =
                        self.l2_get_or_insert(key, hash, aggs, scratch.local_dicts, scratch.arena);
                    work.l2_slot_indices
                        .push(u32::try_from(slot_idx).expect("L2 slot fits in u32"));
                    start_pos = pos + 1;
                    if self.l2_keys.len() >= INGEST_L2_MAX_ENTRIES {
                        overflowed = true;
                        break;
                    }
                }
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                AccSlot::update_l2_from_resolved(
                    &mut self.l2_accs,
                    aggs,
                    resolved,
                    &work.l2_slot_indices,
                    selection.prefix_slice(start_pos),
                    &store,
                );
                if overflowed {
                    self.enter_scatter_mode();
                }
            } else {
                for (pos, &(key, hash)) in keys_and_hashes.iter().enumerate() {
                    let slot_idx =
                        self.l2_get_or_insert(key, hash, aggs, scratch.local_dicts, scratch.arena);
                    if self.num_aggs > 0 {
                        let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                        let col = resolved.col_for_agg(0);
                        self.l2_accs[slot_idx].update_from_resolved(
                            &aggs[0],
                            col,
                            selection.row_at(pos),
                            &store,
                        );
                    }
                    start_pos = pos + 1;
                    if self.l2_keys.len() >= INGEST_L2_MAX_ENTRIES {
                        self.enter_scatter_mode();
                        break;
                    }
                }
            }
            if !self.scattered_mode || start_pos >= keys_and_hashes.len() {
                return Ok(keys_and_hashes.len());
            }
        }
        Ok(start_pos)
    }

    /// Unified segment ingestion core parameterized by [`RowSelection`] (dense
    /// `0..len` or filtered `&[u32]`), receiving an already-borrowed
    /// [`ResolvedSegment`] view.
    ///
    /// Preserves specialized contiguous vs selected scatter column operations
    /// and uses stack-resident [`IngestRleSwwcStage`] for count-only RLE scatter.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if distinct stream
    /// ingestion or dictionary decoding fails.
    pub(crate) fn ingest_segment_selection(
        &mut self,
        keys_and_hashes: &[(K, u64)],
        selection: RowSelection<'_>,
        resolved: ResolvedSegment<'_>,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
        work: &mut SegmentWorkBufs,
    ) -> DataFusionResult<()> {
        let start_pos = self.ingest_segment_l2_and_distinct(
            keys_and_hashes,
            selection,
            resolved,
            aggs,
            scratch,
            work,
        )?;
        if start_pos >= keys_and_hashes.len() {
            return Ok(());
        }

        // 3. Scattered mode: stack-staged count-only RLE or hoisted SoA column scatter.
        let tail_khs = &keys_and_hashes[start_pos..];
        if resolved.cols.is_empty() {
            let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
            let mut stage = IngestRleSwwcStage::<K>::new();
            for &(key, hash) in tail_khs {
                stage.push(key, hash, &store, self);
            }
            stage.flush(self);
        } else {
            work.part_indices.clear();
            work.part_indices.reserve(tail_khs.len());
            let mut part_counts = [0usize; NUM_PARTITIONS];
            for &(_, hash) in tail_khs {
                let p = u8::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
                    .expect("partition index fits in u8");
                work.part_indices.push(p);
                part_counts[usize::from(p)] += 1;
            }
            for (p, &cnt) in part_counts.iter().enumerate() {
                if cnt > 0 {
                    self.roll_scatter_block(p, cnt, false);
                }
            }
            for (&(key, _), &p) in tail_khs.iter().zip(work.part_indices.iter()) {
                self.scatter_parts[usize::from(p)].keys.push(key);
            }
            match selection {
                RowSelection::Dense => {
                    resolved.scatter_contiguous(
                        start_pos,
                        &work.part_indices,
                        &mut self.scatter_parts,
                    );
                }
                RowSelection::Selected(row_indices) => {
                    resolved.scatter_selected(
                        &row_indices[start_pos..],
                        &work.part_indices,
                        &mut self.scatter_parts,
                    );
                }
            }
        }
        Ok(())
    }

    /// Accumulates `NULL`-key rows for single-column nullable fixed keys into the
    /// dedicated 1-slot `null_acc` (and optional `null_distinct` streams) using
    /// the borrowed [`ResolvedSegment`] view.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if reading distinct
    /// inputs or dictionary decoding fails.
    pub(crate) fn ingest_null_rows(
        &mut self,
        null_rows: &[u32],
        resolved: ResolvedSegment<'_>,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
        work: &mut SegmentWorkBufs,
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
        let accs = self.null_acc.as_mut().expect("null_acc initialized");
        let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
        for &r in null_rows {
            let r = r as usize;
            for (ai, kind) in aggs.iter().enumerate() {
                let col = resolved.col_for_agg(ai);
                accs[ai].update_from_resolved(kind, col, r, &store);
            }
        }
        for ds in &mut self.null_distinct {
            ds.ingest_segment_global_subset(null_rows, resolved.seg, scratch, work)?;
        }
        Ok(())
    }

    /// Ingests one pre-aggregated dictionary code run `(key, hash)` with
    /// `(active_idx, count)` into the worker's L2 table (reusing L2 allocations
    /// on flush), updating every aggregate slot from `pre_resolved` with zero
    /// per-code dictionary lookups.
    pub(crate) fn ingest_pre_resolved_dict_run(
        &mut self,
        key_hash: (K, u64),
        run: (Option<usize>, u64),
        aggs: &[AggKind],
        pre_resolved: &[PreResolvedDictAgg],
        dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        let (key, hash) = key_hash;
        let (active_idx, count) = run;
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
        if self.l2_keys.len() >= INGEST_L2_MAX_ENTRIES {
            self.flush_l2_to_parts(true);
        }
    }

    /// Merges one pre-folded compacted group `(key, hash, folded)` into the
    /// worker's L2 table (flushing L2 if full), avoiding redundant hashing and
    /// L2 probes across raw dictionary codes that share the same evaluated key.
    pub(crate) fn ingest_pre_folded_accs(
        &mut self,
        key: K,
        hash: u64,
        folded: &[AccSlot],
        aggs: &[AggKind],
        dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        let slot_idx = self.l2_get_or_insert(key, hash, aggs, dicts, arena);
        if self.num_aggs > 0 {
            let base = slot_idx * self.num_aggs;
            let store = StrStore::single(dicts, arena.as_slice());
            for (ai, kind) in aggs.iter().enumerate() {
                self.l2_accs[base + ai].merge(kind, folded[ai], &store);
            }
        }
        if self.l2_keys.len() >= INGEST_L2_MAX_ENTRIES {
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
            if self.l2_keys.len() >= INGEST_L2_MAX_ENTRIES {
                self.enter_scatter_mode();
            }
            return;
        }
        let p = usize::try_from(hash & ((NUM_PARTITIONS - 1) as u64))
            .expect("partition index fits in usize");
        while count > 0 {
            let chunk = u16::try_from(count.min(u64::from(u16::MAX))).expect("clamped to u16");
            if self.scatter_parts[p].keys.len() == self.scatter_parts[p].keys.capacity() {
                self.roll_scatter_block(p, 1, true);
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
    pub(crate) fn flush_l2_to_parts(&mut self, keep_alloc: bool) {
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

    /// Decodes any compressed `OnPair` [`super::super::german_str::GermanStr`]
    /// keys or distinct values inside this worker's already-flushed state into
    /// `ctx.arena` (tagged with `ctx.arena_id`) and re-routes moved rows to
    /// their true UTF-8 radix partition `0..NUM_PARTITIONS`, adding
    /// `extra_base_bytes` to every reservation sync.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if `OnPair` decompression
    /// or memory reservation fails.
    pub(crate) fn redecode_compressed(
        &mut self,
        ctx: &mut RedecodeCtx<'_, '_>,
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
                    let (new_k, new_h, changed) = k.redecode_compressed(
                        ctx.store,
                        ctx.decoder,
                        ctx.arena,
                        ctx.arena_id,
                        ctx.hasher,
                    )?;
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
                .saturating_add(ctx.arena.allocated_bytes())
                .saturating_add(extra_base_bytes),
        )?;

        // 2. Completed + active scatter blocks (syncing incrementally per block).
        let mut moved_scattered_bytes = 0usize;
        for p in 0..NUM_PARTITIONS {
            let block_count = self.completed_scatter_parts[p].len();
            for bi in 0..block_count {
                ctx.redecode_scatter_block(
                    p,
                    &mut self.completed_scatter_parts[p][bi],
                    &mut moved_scattered,
                    &mut moved_scattered_bytes,
                )?;
                tracked.sync(
                    self.allocated_bytes()
                        .saturating_add(moved_scattered_bytes)
                        .saturating_add(ctx.arena.allocated_bytes())
                        .saturating_add(extra_base_bytes),
                )?;
            }
        }
        for p in 0..NUM_PARTITIONS {
            ctx.redecode_scatter_block(
                p,
                &mut self.scatter_parts[p],
                &mut moved_scattered,
                &mut moved_scattered_bytes,
            )?;
            tracked.sync(
                self.allocated_bytes()
                    .saturating_add(moved_scattered_bytes)
                    .saturating_add(ctx.arena.allocated_bytes())
                    .saturating_add(extra_base_bytes),
            )?;
        }
        for (dst_p, blocks) in moved_scattered.into_iter().enumerate() {
            self.completed_scatter_parts[dst_p].extend(blocks);
        }
        tracked.sync(
            self.allocated_bytes()
                .saturating_add(ctx.arena.allocated_bytes())
                .saturating_add(extra_base_bytes),
        )?;

        // 3. Grouped COUNT(DISTINCT) streams (syncing incrementally per stream).
        let ds_count = self.distinct_streams.len();
        for di in 0..ds_count {
            self.distinct_streams[di].redecode_compressed(
                ctx.store,
                ctx.decoder,
                ctx.arena,
                ctx.arena_id,
                ctx.hasher,
            )?;
            tracked.sync(
                self.allocated_bytes()
                    .saturating_add(ctx.arena.allocated_bytes())
                    .saturating_add(extra_base_bytes),
            )?;
        }
        let nd_count = self.null_distinct.len();
        for di in 0..nd_count {
            self.null_distinct[di].redecode_compressed_global(
                ctx.store,
                ctx.decoder,
                ctx.arena,
                ctx.arena_id,
                ctx.hasher,
            )?;
            tracked.sync(
                self.allocated_bytes()
                    .saturating_add(ctx.arena.allocated_bytes())
                    .saturating_add(extra_base_bytes),
            )?;
        }
        tracked.sync_exact(
            self.allocated_bytes()
                .saturating_add(ctx.arena.allocated_bytes())
                .saturating_add(extra_base_bytes),
        )
    }

    /// Flushes any remaining L2 entries, tags all arena-backed
    /// [`super::super::german_str::GermanStr`]s with `worker_idx`, and returns
    /// the `NUM_PARTITIONS` chunks for merge handoff.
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

impl<K: FixedIntKey> WorkerKeyState<K> {
    /// Fused single-pass scatter for `FixedU32`/`FixedU64`/`FixedU128` when
    /// `self.scattered_mode && self.distinct_streams.is_empty()` and the segment
    /// has zero nulls: hashes `raw_keys` in registers directly into
    /// `part_indices` / `scatter_parts` without materializing intermediate
    /// `(K, u64)` key-hash vectors.
    pub(crate) fn scatter_fixed_segment_fused(
        &mut self,
        raw_keys: &[u128],
        resolved: ResolvedSegment<'_>,
        scratch: &WorkerScratch<'_>,
        work: &mut SegmentWorkBufs,
    ) {
        if resolved.cols.is_empty() {
            let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
            let mut stage = IngestRleSwwcStage::<K>::new();
            for &w in raw_keys {
                let key = K::from_u128_word(w);
                stage.push(key, key.hash_fixed(), &store, self);
            }
            stage.flush(self);
            return;
        }
        work.part_indices.clear();
        work.part_indices.reserve(raw_keys.len());
        let mut part_counts = [0usize; NUM_PARTITIONS];
        for &w in raw_keys {
            let key = K::from_u128_word(w);
            let h = key.hash_fixed();
            let p = u8::try_from(h & ((NUM_PARTITIONS - 1) as u64))
                .expect("partition index fits in u8");
            work.part_indices.push(p);
            part_counts[usize::from(p)] += 1;
        }
        for (p, &cnt) in part_counts.iter().enumerate() {
            if cnt > 0 {
                self.roll_scatter_block(p, cnt, false);
            }
        }
        for (&w, &p) in raw_keys.iter().zip(work.part_indices.iter()) {
            self.scatter_parts[usize::from(p)]
                .keys
                .push(K::from_u128_word(w));
        }
        resolved.scatter_contiguous(0, &work.part_indices, &mut self.scatter_parts);
    }
}

impl WorkerKeyState<u128> {
    /// Single-pass stack-SWWC scatter for `FixedU128` with inline-packed
    /// aggregate payload in the high bits: hashes `w & key_mask` to choose the
    /// radix partition and flushes 64 B (4 × `u128`) cache-line bursts into
    /// `scatter_parts[p].keys` with zero `part_indices` or `run_lens`.
    pub(crate) fn scatter_inline_u128_segment(&mut self, packed_keys: &[u128], key_mask: u128) {
        let mut stage = IngestSwwcStage::<u128>::new();
        for &w in packed_keys {
            let h = mix_u128(w & key_mask);
            stage.push(w, h, self);
        }
        stage.flush(self);
    }
}
