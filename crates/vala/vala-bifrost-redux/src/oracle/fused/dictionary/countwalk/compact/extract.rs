//! Sparse touched-bucket and branchless dense candidate extraction passes for
//! [`CompactHashBucketTable`].

use super::table::{CandidateCountState, CandidatePressureCtx, CompactCandidateExtractCtx};
use super::{
    Arc, BinaryHeap, COMPACT_FALLBACK_DICT_SLOT, CancellationToken, CompactGlobalCountFloor,
    CompactHashBucketTable, CompactTopKCandidate, CompactWorkerRegistry, DataFusionError,
    DataFusionResult, DictValuesSlice, FusedReservation, HashMap, HashSet, INLINE_STR_MAX,
    MemoryPool, RADIX_CANCEL_POLL_MASK, estimate_compact_hash_table_bytes, prefetch_slice_element,
};
#[cfg(test)]
use super::{AtomicOrdering, CompactTopKRenderMetrics};

/// Lookahead distance (in touched slot indices) for software-pipelined bucket
/// prefetching during sparse extraction passes.
const SPARSE_SLOT_PREFETCH_DIST: usize = 8;

/// Incremental state for Round 1 top-`batch_size` bucket selection across both
/// sparse touched-slot enumeration and dense slot-table scans.
struct Round1ScanState {
    /// Maximum number of candidate buckets retained in Round 1.
    batch_size: usize,
    /// Minimum surviving count floor (`max(local, global)`), refreshed on chunk
    /// boundaries.
    min_floor: u64,
    /// Smallest count currently inside `cand_heap` once full.
    heap_floor: u64,
    /// Highest count seen among eligible live buckets excluded from `cand_heap`.
    max_remaining: u64,
    /// Whether `cand_heap` has reached `batch_size`.
    heap_full: bool,
    /// Active fast-reject count threshold (`min_floor` while filling, or
    /// `min_floor.max(max_remaining.saturating_add(1))` once full).
    fast_threshold: u64,
}

impl Round1ScanState {
    /// Creates an empty Round 1 scan state seeded with `batch_size` and
    /// `min_floor`.
    #[inline]
    const fn new(batch_size: usize, min_floor: u64) -> Self {
        Self {
            batch_size,
            min_floor,
            heap_floor: 0,
            max_remaining: 0,
            heap_full: false,
            fast_threshold: min_floor,
        }
    }

    /// Recomputes [`Self::fast_threshold`] after `min_floor`, `heap_full`, or
    /// `max_remaining` changes.
    #[inline]
    fn recompute_fast_threshold(&mut self) {
        self.fast_threshold = if self.heap_full {
            self.min_floor.max(self.max_remaining.saturating_add(1))
        } else {
            self.min_floor
        };
    }

    /// Refreshes [`Self::min_floor`] from `global_floor` at chunk boundaries so
    /// concurrently discovered higher global floors tighten pruning mid-scan.
    #[inline]
    fn refresh_floor(&mut self, global_floor: Option<&CompactGlobalCountFloor>) {
        if let Some(gf) = global_floor {
            let g = gf.floor();
            if g > self.min_floor {
                self.min_floor = g;
                self.recompute_fast_threshold();
            }
        }
    }

    /// Returns `true` when neither `cand_heap` nor [`Self::max_remaining`] can
    /// change for any further `u64` count.
    #[inline]
    const fn saturated(&self) -> bool {
        self.heap_full && self.max_remaining == u64::MAX
    }

    /// Incorporates one live bucket with `cnt >= self.fast_threshold` into
    /// `cand_heap` or advances [`Self::max_remaining`].
    #[inline]
    fn offer_eligible(
        &mut self,
        cnt: u64,
        hash: u64,
        slot_idx: usize,
        cand_heap: &mut BinaryHeap<std::cmp::Reverse<(u64, u64, usize)>>,
    ) {
        if !self.heap_full {
            cand_heap.push(std::cmp::Reverse((cnt, hash, slot_idx)));
            if cand_heap.len() == self.batch_size {
                self.heap_full = true;
                self.heap_floor = cand_heap.peek().map_or(0, |r| r.0.0);
                self.recompute_fast_threshold();
            }
        } else if cnt <= self.heap_floor {
            if cnt > self.max_remaining {
                self.max_remaining = cnt;
                self.recompute_fast_threshold();
            }
        } else {
            if let Some(std::cmp::Reverse((evicted_cnt, _, _))) = cand_heap.pop()
                && evicted_cnt > self.max_remaining
            {
                self.max_remaining = evicted_cnt;
            }
            cand_heap.push(std::cmp::Reverse((cnt, hash, slot_idx)));
            self.heap_floor = cand_heap.peek().map_or(0, |r| r.0.0);
            self.recompute_fast_threshold();
        }
    }
}

impl CompactHashBucketTable {
    /// Enumerates ONLY live touched slots (`self.touched_slots`) for Round 1
    /// candidate selection when sparse, avoiding empty-slot scanning completely.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation.
    fn scan_round1_sparse(
        &mut self,
        state: &mut Round1ScanState,
        global_floor: Option<&CompactGlobalCountFloor>,
        cancel: Option<&CancellationToken>,
        #[cfg(test)] render_metrics: Option<&CompactTopKRenderMetrics>,
    ) -> DataFusionResult<()> {
        let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);
        let current_gen = self.current_gen;
        let slots = self.slots.as_slice();
        let touched = self.touched_slots.as_slice();
        #[cfg(test)]
        {
            self.sparse_extract_passes = self.sparse_extract_passes.saturating_add(1);
            self.extract_slots_visited = self.extract_slots_visited.saturating_add(touched.len());
            let count_elim = render_metrics.is_some();
            for chunk in touched.chunks(poll_chunk) {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                state.refresh_floor(global_floor);
                if !count_elim && state.saturated() {
                    break;
                }
                let chunk_len = chunk.len();
                for i in 0..chunk_len {
                    let pf_i = i + SPARSE_SLOT_PREFETCH_DIST;
                    if pf_i < chunk_len {
                        prefetch_slice_element(slots, chunk[pf_i] as usize);
                    }
                    let slot_idx = chunk[i] as usize;
                    let bucket = &slots[slot_idx];
                    debug_assert_eq!(bucket.generation, current_gen);
                    let cnt = bucket.total_count;
                    if cnt < state.fast_threshold {
                        if cnt < state.min_floor
                            && let Some(m) = render_metrics
                        {
                            m.globally_eliminated_candidates
                                .fetch_add(1, AtomicOrdering::Relaxed);
                        }
                        continue;
                    }
                    state.offer_eligible(
                        cnt,
                        bucket.hash,
                        slot_idx,
                        &mut self.resolve_scratch.cand_heap,
                    );
                }
            }
            Ok(())
        }
        #[cfg(not(test))]
        {
            for chunk in touched.chunks(poll_chunk) {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                state.refresh_floor(global_floor);
                if state.saturated() {
                    break;
                }
                let chunk_len = chunk.len();
                let mut fast_threshold = state.fast_threshold;
                for i in 0..chunk_len {
                    let pf_i = i + SPARSE_SLOT_PREFETCH_DIST;
                    if pf_i < chunk_len {
                        prefetch_slice_element(slots, chunk[pf_i] as usize);
                    }
                    let slot_idx = chunk[i] as usize;
                    let bucket = &slots[slot_idx];
                    debug_assert_eq!(bucket.generation, current_gen);
                    let cnt = bucket.total_count;
                    if cnt >= fast_threshold {
                        state.offer_eligible(
                            cnt,
                            bucket.hash,
                            slot_idx,
                            &mut self.resolve_scratch.cand_heap,
                        );
                        fast_threshold = state.fast_threshold;
                    }
                }
            }
            Ok(())
        }
    }

    /// Scans `self.slots` sequentially in chunks for Round 1 when dense,
    /// combining generation and dynamic count-threshold checks branchlessly so
    /// high-cardinality dense tables avoid 50%-mispredicted occupancy branches.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation.
    fn scan_round1_dense(
        &mut self,
        state: &mut Round1ScanState,
        global_floor: Option<&CompactGlobalCountFloor>,
        cancel: Option<&CancellationToken>,
        #[cfg(test)] render_metrics: Option<&CompactTopKRenderMetrics>,
    ) -> DataFusionResult<()> {
        let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);
        let current_gen = self.current_gen;
        let slots = self.slots.as_slice();
        #[cfg(test)]
        {
            self.extract_slots_visited = self.extract_slots_visited.saturating_add(slots.len());
            if let Some(m) = render_metrics {
                for (chunk_idx, chunk) in slots.chunks(poll_chunk).enumerate() {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    state.refresh_floor(global_floor);
                    let base = chunk_idx * poll_chunk;
                    for (offset, bucket) in chunk.iter().enumerate() {
                        if bucket.generation != current_gen {
                            continue;
                        }
                        let cnt = bucket.total_count;
                        if cnt < state.min_floor {
                            m.globally_eliminated_candidates
                                .fetch_add(1, AtomicOrdering::Relaxed);
                            continue;
                        }
                        if cnt >= state.fast_threshold {
                            state.offer_eligible(
                                cnt,
                                bucket.hash,
                                base + offset,
                                &mut self.resolve_scratch.cand_heap,
                            );
                        }
                    }
                }
                return Ok(());
            }
        }
        for (chunk_idx, chunk) in slots.chunks(poll_chunk).enumerate() {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            state.refresh_floor(global_floor);
            if state.saturated() {
                break;
            }
            let base = chunk_idx * poll_chunk;
            let mut fast_threshold = state.fast_threshold;
            for (offset, bucket) in chunk.iter().enumerate() {
                if bucket.total_count >= fast_threshold && bucket.generation == current_gen {
                    state.offer_eligible(
                        bucket.total_count,
                        bucket.hash,
                        base + offset,
                        &mut self.resolve_scratch.cand_heap,
                    );
                    fast_threshold = state.fast_threshold;
                }
            }
        }
        Ok(())
    }

    /// Scans live buckets of the current generation into
    /// `self.resolve_scratch.cand_heap`, keeping the highest `batch_size`
    /// buckets at or above `min_floor` and returning `max_remaining_unresolved`.
    ///
    /// Uses sparse touched-slot enumeration when [`Self::touched_slots`] is
    /// complete, falling back to chunked branchless dense scanning otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation.
    fn scan_round1_top_buckets(
        &mut self,
        batch_size: usize,
        min_floor: u64,
        global_floor: Option<&CompactGlobalCountFloor>,
        cancel: Option<&CancellationToken>,
        #[cfg(test)] render_metrics: Option<&CompactTopKRenderMetrics>,
    ) -> DataFusionResult<u64> {
        #[cfg(test)]
        {
            self.resolve_slot_scans = self.resolve_slot_scans.saturating_add(1);
        }
        let mut state = Round1ScanState::new(batch_size, min_floor);
        #[cfg(test)]
        let metrics_active = render_metrics.is_some();
        #[cfg(not(test))]
        let metrics_active = false;
        if self.has_complete_touched_slots() {
            self.scan_round1_sparse(
                &mut state,
                global_floor,
                cancel,
                #[cfg(test)]
                render_metrics,
            )?;
            return Ok(state.max_remaining);
        }
        if !metrics_active && self.can_use_hot_slots_round1(min_floor, batch_size) {
            self.scan_round1_sparse(
                &mut state,
                global_floor,
                cancel,
                #[cfg(test)]
                render_metrics,
            )?;
            let excluded_upper = if state.min_floor >= self.hot_floor {
                0
            } else {
                self.hot_floor.saturating_sub(1)
            };
            return Ok(state.max_remaining.max(excluded_upper));
        }
        self.scan_round1_dense(
            &mut state,
            global_floor,
            cancel,
            #[cfg(test)]
            render_metrics,
        )?;
        Ok(state.max_remaining)
    }

    /// Collects Round 2 remaining buckets by enumerating only
    /// [`Self::touched_slots`] when sparse.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or
    /// [`DataFusionError::ResourcesExhausted`] if scratch growth fails.
    fn scan_remaining_sparse(
        &mut self,
        mut cur_floor: u64,
        max_remaining_unresolved: u64,
        has_boundary_hashes: bool,
        global_floor: Option<&CompactGlobalCountFloor>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);
        let current_gen = self.current_gen;
        #[cfg(test)]
        {
            self.sparse_extract_passes = self.sparse_extract_passes.saturating_add(1);
            self.extract_slots_visited = self
                .extract_slots_visited
                .saturating_add(self.touched_slots.len());
        }
        for chunk in self.touched_slots.chunks(poll_chunk) {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if let Some(gf) = global_floor {
                cur_floor = cur_floor.max(gf.floor());
                if cur_floor > max_remaining_unresolved {
                    break;
                }
            }
            let chunk_len = chunk.len();
            for i in 0..chunk_len {
                let pf_i = i + SPARSE_SLOT_PREFETCH_DIST;
                if pf_i < chunk_len {
                    prefetch_slice_element(&self.slots, chunk[pf_i] as usize);
                }
                let slot_idx = chunk[i] as usize;
                let bucket = &self.slots[slot_idx];
                debug_assert_eq!(bucket.generation, current_gen);
                let cnt = bucket.total_count;
                if cnt < cur_floor || cnt > max_remaining_unresolved {
                    continue;
                }
                if has_boundary_hashes
                    && cnt == max_remaining_unresolved
                    && self
                        .resolve_scratch
                        .round1_boundary_hashes
                        .contains(&bucket.hash)
                {
                    continue;
                }
                self.resolve_scratch
                    .push_remaining((cnt, bucket.hash, slot_idx))?;
            }
        }
        Ok(())
    }

    /// Collects Round 2 remaining buckets by scanning [`Self::slots`] in chunks
    /// with branchless generation and range filtering when dense.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or
    /// [`DataFusionError::ResourcesExhausted`] if scratch growth fails.
    fn scan_remaining_dense(
        &mut self,
        mut cur_floor: u64,
        max_remaining_unresolved: u64,
        has_boundary_hashes: bool,
        global_floor: Option<&CompactGlobalCountFloor>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);
        let current_gen = self.current_gen;
        #[cfg(test)]
        {
            self.extract_slots_visited =
                self.extract_slots_visited.saturating_add(self.slots.len());
        }
        for (chunk_idx, chunk) in self.slots.chunks(poll_chunk).enumerate() {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if let Some(gf) = global_floor {
                cur_floor = cur_floor.max(gf.floor());
                if cur_floor > max_remaining_unresolved {
                    break;
                }
            }
            let base = chunk_idx * poll_chunk;
            for (offset, bucket) in chunk.iter().enumerate() {
                let cnt = bucket.total_count;
                if cnt >= cur_floor
                    && cnt <= max_remaining_unresolved
                    && bucket.generation == current_gen
                {
                    if has_boundary_hashes
                        && cnt == max_remaining_unresolved
                        && self
                            .resolve_scratch
                            .round1_boundary_hashes
                            .contains(&bucket.hash)
                    {
                        continue;
                    }
                    self.resolve_scratch
                        .push_remaining((cnt, bucket.hash, base + offset))?;
                }
            }
        }
        Ok(())
    }

    /// Scans live buckets in `[floor_after_round1, max_remaining_unresolved]`
    /// that were not already processed in Round 1 into
    /// `self.resolve_scratch.remaining`, sorted descending by count.
    ///
    /// Enumerates [`Self::touched_slots`] directly when sparse and refreshes
    /// `global_floor` at chunk boundaries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// [`DataFusionError::ResourcesExhausted`] if scratch growth fails.
    fn scan_remaining_buckets(
        &mut self,
        cur_floor: u64,
        max_remaining_unresolved: u64,
        global_floor: Option<&CompactGlobalCountFloor>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let boundary_count = self
            .resolve_scratch
            .batch
            .iter()
            .filter(|&&(cnt, _, _)| cnt == max_remaining_unresolved)
            .count();
        if boundary_count > 0 {
            self.resolve_scratch
                .ensure_boundary_hashes_capacity(boundary_count)?;
            let scratch = &mut self.resolve_scratch;
            for &(cnt, hash, _) in &scratch.batch {
                if cnt == max_remaining_unresolved {
                    scratch.round1_boundary_hashes.insert(hash);
                }
            }
        }

        #[cfg(test)]
        {
            self.resolve_slot_scans = self.resolve_slot_scans.saturating_add(1);
        }
        let has_boundary_hashes = boundary_count > 0;
        if self.can_use_hot_slots_remaining(cur_floor) {
            self.scan_remaining_sparse(
                cur_floor,
                max_remaining_unresolved,
                has_boundary_hashes,
                global_floor,
                cancel,
            )?;
        } else {
            self.scan_remaining_dense(
                cur_floor,
                max_remaining_unresolved,
                has_boundary_hashes,
                global_floor,
                cancel,
            )?;
        }
        self.resolve_scratch
            .remaining
            .sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        Ok(())
    }

    /// Extracts count-Top-K [`super::CompactTopKCandidate`]s from the live
    /// buckets of the current generation into `cand_state`, pruning buckets
    /// strictly below `cand_state.effective_floor()` with zero string decoding.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, memory-pool refusal, or dictionary lookup
    /// errors.
    pub(super) fn extract_current_generation_into_candidates(
        &mut self,
        ctx: &mut CompactCandidateExtractCtx<'_>,
        cand_state: &mut CandidateCountState<'_>,
    ) -> DataFusionResult<()> {
        let cancel = ctx.cancel;
        let limit = cand_state.limit;
        self.resolve_scratch.prepare_for_pool(ctx.pool)?;

        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let gf_val = ctx.global_floor.map_or(0, CompactGlobalCountFloor::floor);
        self.last_known_global_floor = self.last_known_global_floor.max(gf_val);
        let round1_min_floor = cand_state.effective_floor().max(gf_val);
        if self.max_bucket_count < round1_min_floor {
            #[cfg(test)]
            if let Some(m) = ctx.render_metrics {
                m.globally_eliminated_candidates
                    .fetch_add(self.occupied, AtomicOrdering::Relaxed);
            }
            return Ok(());
        }
        let mut batch_size = limit.max(16).saturating_mul(2).min(self.occupied);
        let cand_heap_cap = batch_size.saturating_add(1);
        self.resolve_scratch
            .ensure_round1_capacity(cand_heap_cap, batch_size)?;

        let max_remaining_unresolved = self.scan_round1_top_buckets(
            batch_size,
            round1_min_floor,
            ctx.global_floor,
            cancel,
            #[cfg(test)]
            ctx.render_metrics,
        )?;
        if self.resolve_scratch.cand_heap.is_empty() {
            return Ok(());
        }

        self.resolve_scratch.batch.clear();
        self.resolve_scratch.batch.extend(
            self.resolve_scratch
                .cand_heap
                .drain()
                .map(|std::cmp::Reverse(entry)| entry),
        );
        self.resolve_scratch
            .batch
            .sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        let base_bytes = self.resolve_scratch.base_allocated_bytes();
        let proved_done = self.extract_scratch_round(ctx, None, base_bytes, cand_state)?;
        let floor_after_round1 = cand_state.effective_floor();
        let done_after_round1 = proved_done
            || max_remaining_unresolved == 0
            || max_remaining_unresolved < floor_after_round1;
        if done_after_round1 {
            return Ok(());
        }

        self.scan_remaining_buckets(
            floor_after_round1,
            max_remaining_unresolved,
            ctx.global_floor,
            cancel,
        )?;
        let base_bytes = self.resolve_scratch.base_allocated_bytes();
        let total_remaining = self.resolve_scratch.remaining.len();
        let mut cursor = 0_usize;
        while cursor < total_remaining {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if self.resolve_scratch.remaining[cursor].0 < cand_state.effective_floor() {
                break;
            }
            batch_size = batch_size.saturating_mul(2).min(total_remaining - cursor);
            let end = cursor.saturating_add(batch_size).min(total_remaining);
            if self.extract_scratch_round(ctx, Some(cursor..end), base_bytes, cand_state)? {
                break;
            }
            cursor = end;
        }
        Ok(())
    }
}

/// Reusable, memory-reserved scratch state owned by [`CompactHashBucketTable`]
/// and reused across resolution rounds and across radix partitions on one merge
/// worker.
///
/// Field declaration order drops all owned heap containers BEFORE dropping
/// [`Self::reservation`], ensuring heap memory is freed before the
/// corresponding `MemoryPool` charge is released.
#[derive(Default)]
pub(super) struct CompactResolveScratch {
    /// Reusable min-heap buffer for Round 1 top-`batch_size` candidate
    /// selection (`Reverse((total_count, hash, slot_idx))`).
    pub(super) cand_heap: BinaryHeap<std::cmp::Reverse<(u64, u64, usize)>>,
    /// Reusable sorted candidate batch `(total_count, hash, slot_idx)` for
    /// Round 1.
    pub(super) batch: Vec<(u64, u64, usize)>,
    /// Reusable sorted list of remaining unresolved candidates
    /// `(total_count, hash, slot_idx)` populated at most once per partition
    /// when Round 1 does not prove completion, eliminating full-table slot
    /// rescans on Rounds 2..N.
    pub(super) remaining: Vec<(u64, u64, usize)>,
    /// Boundary hashes (`total_count == max_remaining_unresolved`) resolved in
    /// Round 1, consulted only once during the Round 2 filtered scan.
    pub(super) round1_boundary_hashes: HashSet<u64>,
    /// Reusable `hash -> multi_contribs index` lookup table for Phase B
    /// multi-source candidate collection.
    pub(super) multi_map: HashMap<u64, usize>,
    /// Reusable per-candidate contribution lists for Phase B (inner `Vec`
    /// capacities are retained across rounds and partitions).
    pub(super) multi_contribs: Vec<Vec<(u32, u32, u32, u64)>>,
    /// Incremental sum of `v.capacity() * size_of::<(u32, u32, u32, u64)>()`
    /// across all inner vectors in [`Self::multi_contribs`].
    pub(super) multi_contrib_cap_bytes: usize,
    /// Reusable governed byte buffer for deferred single-block front-coded
    /// dictionary resolution via `resolve_entry_bytes_into`.
    pub(super) block_buf: Vec<u8>,
    /// Pool identity to which [`Self::reservation`] is currently bound.
    pub(super) pool: Option<Arc<dyn MemoryPool>>,
    /// Continuous memory reservation covering all heap buffers in this struct.
    pub(super) reservation: Option<FusedReservation>,
    /// Diagnostic count of backing-capacity growths for `cand_heap` / `batch`
    /// (for verifying cross-round and cross-partition scratch reuse in tests).
    #[cfg(test)]
    pub(super) alloc_count: usize,
}

impl CompactResolveScratch {
    /// Releases all retained scratch buffers and drops the bound
    /// [`FusedReservation`], immediately returning all reserved bytes to the
    /// memory pool.
    pub(super) fn release(&mut self) {
        self.cand_heap = BinaryHeap::new();
        self.batch = Vec::new();
        self.remaining = Vec::new();
        self.round1_boundary_hashes = HashSet::new();
        self.multi_map = HashMap::new();
        self.multi_contribs = Vec::new();
        self.multi_contrib_cap_bytes = 0;
        self.block_buf = Vec::new();
        self.reservation = None;
        self.pool = None;
    }

    /// Returns exact heap bytes currently retained by the non-Phase-B scratch
    /// buffers (`cand_heap`, `batch`, `remaining`, `round1_boundary_hashes`).
    #[inline]
    #[must_use]
    pub(super) fn base_allocated_bytes(&self) -> usize {
        self.cand_heap
            .capacity()
            .saturating_mul(size_of::<std::cmp::Reverse<(u64, u64, usize)>>())
            .saturating_add(
                self.batch
                    .capacity()
                    .saturating_mul(size_of::<(u64, u64, usize)>()),
            )
            .saturating_add(
                self.remaining
                    .capacity()
                    .saturating_mul(size_of::<(u64, u64, usize)>()),
            )
            .saturating_add(estimate_compact_hash_table_bytes(
                self.round1_boundary_hashes.capacity(),
                size_of::<u64>(),
            ))
    }

    /// Returns exact heap bytes currently retained by Phase B multi-source
    /// scratch buffers (`multi_map`, outer `multi_contribs`, and inner
    /// contribution vectors).
    #[inline]
    #[must_use]
    pub(super) fn multi_allocated_bytes(&self) -> usize {
        estimate_compact_hash_table_bytes(self.multi_map.capacity(), size_of::<(u64, usize)>())
            .saturating_add(
                self.multi_contribs
                    .capacity()
                    .saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>()),
            )
            .saturating_add(self.multi_contrib_cap_bytes)
    }

    /// Returns total heap bytes currently retained by all scratch buffers.
    #[inline]
    #[must_use]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.base_allocated_bytes()
            .saturating_add(self.multi_allocated_bytes())
            .saturating_add(self.block_buf.capacity())
    }

    /// Prepares this scratch state for a new resolution call on `pool`,
    /// clearing logical contents while retaining backing capacities whenever
    /// `pool` matches the previously bound pool.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if syncing the retained
    /// reservation against `pool` fails.
    pub(super) fn prepare_for_pool(&mut self, pool: &Arc<dyn MemoryPool>) -> DataFusionResult<()> {
        if self.pool.as_ref().is_none_or(|p| !Arc::ptr_eq(p, pool)) {
            self.release();
            self.pool = Some(Arc::clone(pool));
            self.reservation = Some(FusedReservation::new(
                "FusedDictGroupExec[compact_resolve]",
                pool,
            ));
        } else {
            self.cand_heap.clear();
            self.batch.clear();
            self.remaining.clear();
            self.round1_boundary_hashes.clear();
            self.multi_map.clear();
            for v in &mut self.multi_contribs {
                v.clear();
            }
            self.block_buf.clear();
        }
        let cur = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(cur)?;
        }
        Ok(())
    }

    /// Ensures [`Self::cand_heap`] and [`Self::batch`] have capacity for at
    /// least `cand_heap_cap` and `batch_cap` elements respectively,
    /// pre-admitting reallocation peak bytes BEFORE allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission or
    /// fallible allocation fails.
    fn ensure_round1_capacity(
        &mut self,
        cand_heap_cap: usize,
        batch_cap: usize,
    ) -> DataFusionResult<()> {
        if self.cand_heap.capacity() < cand_heap_cap {
            let add_peak =
                cand_heap_cap.saturating_mul(size_of::<std::cmp::Reverse<(u64, u64, usize)>>());
            let cur = self.allocated_bytes();
            if let Some(res) = self.reservation.as_mut() {
                res.sync_exact(cur.saturating_add(add_peak))?;
            }
            let mut buf = std::mem::take(&mut self.cand_heap).into_vec();
            buf.clear();
            buf.try_reserve_exact(cand_heap_cap).map_err(|e| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact candidate heap allocation failed: {e}"
                ))
            })?;
            self.cand_heap = BinaryHeap::from(buf);
            #[cfg(test)]
            {
                self.alloc_count = self.alloc_count.saturating_add(1);
            }
            let after = self.allocated_bytes();
            if let Some(res) = self.reservation.as_mut() {
                res.sync_exact(after)?;
            }
        }
        if self.batch.capacity() < batch_cap {
            let add_peak = batch_cap.saturating_mul(size_of::<(u64, u64, usize)>());
            let cur = self.allocated_bytes();
            if let Some(res) = self.reservation.as_mut() {
                res.sync_exact(cur.saturating_add(add_peak))?;
            }
            self.batch.clear();
            self.batch.try_reserve_exact(batch_cap).map_err(|e| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact candidate batch allocation failed: {e}"
                ))
            })?;
            #[cfg(test)]
            {
                self.alloc_count = self.alloc_count.saturating_add(1);
            }
            let after = self.allocated_bytes();
            if let Some(res) = self.reservation.as_mut() {
                res.sync_exact(after)?;
            }
        }
        Ok(())
    }

    /// Ensures [`Self::round1_boundary_hashes`] can hold at least `needed`
    /// hashes without rehashing, pre-admitting peak bytes BEFORE growing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission
    /// fails.
    fn ensure_boundary_hashes_capacity(&mut self, needed: usize) -> DataFusionResult<()> {
        if needed <= self.round1_boundary_hashes.capacity() {
            return Ok(());
        }
        let target_cap = needed.max(16).next_power_of_two();
        let add_peak = estimate_compact_hash_table_bytes(target_cap, size_of::<u64>());
        let cur = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(cur.saturating_add(add_peak))?;
        }
        self.round1_boundary_hashes
            .reserve(target_cap.saturating_sub(self.round1_boundary_hashes.len()));
        let after = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(after)?;
        }
        Ok(())
    }

    /// Appends `entry` to [`Self::remaining`], pre-admitting geometric growth
    /// peak bytes BEFORE reallocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission or
    /// fallible allocation fails.
    #[inline]
    fn push_remaining(&mut self, entry: (u64, u64, usize)) -> DataFusionResult<()> {
        if self.remaining.len() == self.remaining.capacity() {
            self.grow_remaining()?;
        }
        self.remaining.push(entry);
        Ok(())
    }

    /// Cold path that doubles [`Self::remaining`] capacity after pre-admitting
    /// old + new buffer overlap on [`Self::reservation`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission or
    /// fallible allocation fails.
    #[cold]
    #[inline(never)]
    fn grow_remaining(&mut self) -> DataFusionResult<()> {
        let old_cap = self.remaining.capacity();
        let new_cap = if old_cap == 0 {
            64
        } else {
            old_cap.saturating_mul(2)
        };
        let add_peak = new_cap.saturating_mul(size_of::<(u64, u64, usize)>());
        let cur = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(cur.saturating_add(add_peak))?;
        }
        self.remaining
            .try_reserve_exact(new_cap - old_cap)
            .map_err(|e| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact remaining-candidate allocation failed: {e}"
                ))
            })?;
        let after = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(after)?;
        }
        Ok(())
    }
}

/// Exact disambiguated group assembled while resolving multi-source
/// contributions in one 64-bit hash bucket.
struct ResolvedContribGroup {
    /// 128-bit fingerprint (`[fp_lo, fp_hi]`) filtering non-matching groups in
    /// `O(1)` before exact byte comparison.
    fp: [u64; 2],
    /// Representative provenance `(worker_idx, dict_slot, code)`.
    rep: (u32, u32, u32),
    /// Exact summed row count for this group.
    count: u64,
    /// `true` while [`Self::rep`] references a front-coded dictionary entry.
    rep_is_fp: bool,
    /// Intrusive linked-list link to the next group sharing [`Self::fp`]
    /// (populated only on 128-bit fingerprint collisions).
    next_same_fp: Option<usize>,
}

/// Resolves `(fp128, is_front_coded)` for a single worker contribution
/// `(w_idx, dict_slot, code)` without decoding front-coded string payloads.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if `dict_slot` or `code` is out of
/// bounds or resolves to `NULL`.
fn resolve_contrib_fp128(
    workers: &[CompactWorkerRegistry],
    w_idx: u32,
    dict_slot: u32,
    code: u32,
) -> DataFusionResult<([u64; 2], bool)> {
    if dict_slot == COMPACT_FALLBACK_DICT_SLOT {
        let mut inline_buf = [0_u8; INLINE_STR_MAX];
        let mut unused_block = Vec::new();
        let bytes = workers[w_idx as usize].resolve_bytes_into(
            dict_slot,
            code,
            &mut inline_buf,
            &mut unused_block,
            None,
            &mut |_| Ok(()),
        )?;
        return Ok((crate::oracle::vortex_scan::fp128_bytes(bytes), false));
    }
    let dict = workers[w_idx as usize]
        .registry
        .dicts()
        .get(dict_slot as usize)
        .ok_or_else(|| {
            DataFusionError::Internal(format!(
                "compact dict_slot {dict_slot} out of bounds for len={}",
                workers[w_idx as usize].registry.dicts().len()
            ))
        })?;
    match dict {
        DictValuesSlice::FrontCodedFingerprints(entry) => {
            let fp = entry.table.fp128(code).ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "compact front-coded fingerprint ({dict_slot}, {code}) is NULL or OOB"
                ))
            })?;
            Ok((fp, true))
        }
        DictValuesSlice::Flat(_) | DictValuesSlice::VarBinView { .. } => {
            let bytes = dict.get_opt_bytes(code)?.ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "compact dict record ({dict_slot}, {code}) resolved to NULL"
                ))
            })?;
            Ok((crate::oracle::vortex_scan::fp128_bytes(bytes), false))
        }
    }
}

/// Verifies exact byte equality between two distinct contribution
/// representatives `(wa, slota, codea)` and `(wb, slotb, codeb)` that share a
/// 128-bit fingerprint, pre-admitting decode scratch growth against
/// `pressure.scratch_res`.
///
/// # Errors
///
/// Propagates memory-pool refusal or dictionary lookup/decoding errors.
fn contribs_equal_exact(
    lhs: (u32, u32, u32),
    rhs: (u32, u32, u32),
    rhs_buf: &mut Vec<u8>,
    extra_bytes: usize,
    pressure: &mut CandidatePressureCtx<'_>,
) -> DataFusionResult<bool> {
    if lhs == rhs {
        return Ok(true);
    }
    let mut lhs_inline = [0_u8; INLINE_STR_MAX];
    let mut rhs_inline = [0_u8; INLINE_STR_MAX];
    let fixed_bytes = pressure.scratch_other_bytes.saturating_add(extra_bytes);
    let rhs_cap = rhs_buf.capacity();
    let mut lhs_cap = pressure.block_buf.capacity();
    let lhs_bytes = pressure.workers[lhs.0 as usize].resolve_bytes_into(
        lhs.1,
        lhs.2,
        &mut lhs_inline,
        pressure.block_buf,
        pressure.exec_ctx.as_deref_mut(),
        &mut |peak_lhs| {
            lhs_cap = lhs_cap.max(peak_lhs);
            pressure
                .scratch_res
                .sync_exact(fixed_bytes.saturating_add(rhs_cap).saturating_add(peak_lhs))
        },
    )?;
    let rhs_bytes = pressure.workers[rhs.0 as usize].resolve_bytes_into(
        rhs.1,
        rhs.2,
        &mut rhs_inline,
        rhs_buf,
        pressure.exec_ctx.as_deref_mut(),
        &mut |peak_rhs| {
            pressure
                .scratch_res
                .sync_exact(fixed_bytes.saturating_add(lhs_cap).saturating_add(peak_rhs))
        },
    )?;
    let eq = lhs_bytes == rhs_bytes;
    pressure.scratch_res.sync_exact(
        fixed_bytes
            .saturating_add(pressure.block_buf.capacity())
            .saturating_add(rhs_buf.capacity()),
    )?;
    Ok(eq)
}

/// Groups `contribs` into exact byte-verified [`ResolvedContribGroup`] buckets
/// using `fp128` pre-filtering and `contribs_equal_exact` verification on
/// cross-representative `fp128` matches.
///
/// # Errors
///
/// Propagates dictionary lookup/decoding errors or memory-pool refusal.
fn collect_exact_contrib_groups(
    contribs: &[(u32, u32, u32, u64)],
    use_map: bool,
    table_bytes: usize,
    pressure: &mut CandidatePressureCtx<'_>,
) -> DataFusionResult<Vec<ResolvedContribGroup>> {
    let mut groups: Vec<ResolvedContribGroup> = Vec::new();
    groups.try_reserve_exact(contribs.len()).map_err(|e| {
        DataFusionError::ResourcesExhausted(format!(
            "compact multi-contrib group buffer allocation failed: {e}"
        ))
    })?;
    let mut fp_heads: HashMap<[u64; 2], usize> = if use_map {
        HashMap::with_capacity(contribs.len())
    } else {
        HashMap::new()
    };
    let mut rhs_buf: Vec<u8> = Vec::new();
    for &(w_idx, dict_slot, code, cnt) in contribs {
        let rep = (w_idx, dict_slot, code);
        let (fp, is_fp) = resolve_contrib_fp128(pressure.workers, w_idx, dict_slot, code)?;
        let mut matched_idx: Option<usize> = None;
        if use_map {
            let mut cur = fp_heads.get(&fp).copied();
            while let Some(idx) = cur {
                if groups[idx].rep == rep
                    || contribs_equal_exact(
                        groups[idx].rep,
                        rep,
                        &mut rhs_buf,
                        table_bytes,
                        pressure,
                    )?
                {
                    matched_idx = Some(idx);
                    break;
                }
                cur = groups[idx].next_same_fp;
            }
        } else {
            for (idx, group) in groups.iter().enumerate() {
                if group.fp == fp
                    && (group.rep == rep
                        || contribs_equal_exact(
                            group.rep,
                            rep,
                            &mut rhs_buf,
                            table_bytes,
                            pressure,
                        )?)
                {
                    matched_idx = Some(idx);
                    break;
                }
            }
        }
        if let Some(idx) = matched_idx {
            let group = &mut groups[idx];
            group.count = group.count.saturating_add(cnt);
            if group.rep_is_fp && !is_fp {
                group.rep = rep;
                group.rep_is_fp = false;
            }
        } else {
            let new_idx = groups.len();
            let next_same_fp = if use_map {
                fp_heads.insert(fp, new_idx)
            } else {
                None
            };
            groups.push(ResolvedContribGroup {
                fp,
                rep,
                count: cnt,
                rep_is_fp: is_fp,
                next_same_fp,
            });
        }
    }
    drop(rhs_buf);
    drop(fp_heads);
    Ok(groups)
}

/// Disambiguates a multi-contribution bucket with exact provenance fast-path
/// and exact byte verification on cross-representative 128-bit `Fp128` matches,
/// pushing surviving candidates into `cand_state`.
///
/// # Errors
///
/// Propagates dictionary lookup/decoding errors or memory-pool refusal.
pub(super) fn resolve_multi_contribs_into_candidates(
    contribs: &[(u32, u32, u32, u64)],
    cand_state: &mut CandidateCountState<'_>,
    pressure: &mut CandidatePressureCtx<'_>,
) -> DataFusionResult<()> {
    if contribs.len() == 1 {
        let (w_idx, dict_slot, code, cnt) = contribs[0];
        return cand_state.push_candidate(
            CompactTopKCandidate {
                count: cnt,
                worker_idx: w_idx,
                dict_slot,
                code,
            },
            pressure,
        );
    }

    let (first_w, first_slot, first_code, first_cnt) = contribs[0];
    let first_rep = (first_w, first_slot, first_code);
    if contribs[1..]
        .iter()
        .all(|&(w, s, c, _)| (w, s, c) == first_rep)
    {
        let summed_cnt = contribs[1..]
            .iter()
            .fold(first_cnt, |acc, &(_, _, _, cnt)| acc.saturating_add(cnt));
        if summed_cnt >= cand_state.effective_floor() {
            cand_state.push_candidate(
                CompactTopKCandidate {
                    count: summed_cnt,
                    worker_idx: first_w,
                    dict_slot: first_slot,
                    code: first_code,
                },
                pressure,
            )?;
        }
        return Ok(());
    }

    let current_scratch_bytes = pressure.scratch_other_bytes;
    let use_map = contribs.len() > 16;
    let groups_bytes = contribs
        .len()
        .saturating_mul(size_of::<ResolvedContribGroup>());
    let map_bytes = if use_map {
        estimate_compact_hash_table_bytes(contribs.len(), size_of::<([u64; 2], usize)>())
    } else {
        0
    };
    let table_bytes = groups_bytes.saturating_add(map_bytes);
    pressure.scratch_res.sync_exact(
        current_scratch_bytes
            .saturating_add(pressure.block_buf.capacity())
            .saturating_add(table_bytes),
    )?;
    let groups = match collect_exact_contrib_groups(contribs, use_map, table_bytes, pressure) {
        Ok(g) => g,
        Err(err) => {
            let _ = pressure
                .scratch_res
                .sync_exact(current_scratch_bytes.saturating_add(pressure.block_buf.capacity()));
            return Err(err);
        }
    };

    pressure.scratch_other_bytes = current_scratch_bytes.saturating_add(groups_bytes);
    let _ = pressure.scratch_res.sync_exact(
        pressure
            .scratch_other_bytes
            .saturating_add(pressure.block_buf.capacity()),
    );
    let push_res: DataFusionResult<()> = (|| {
        for group in &groups {
            if group.count < cand_state.effective_floor() {
                continue;
            }
            cand_state.push_candidate(
                CompactTopKCandidate {
                    count: group.count,
                    worker_idx: group.rep.0,
                    dict_slot: group.rep.1,
                    code: group.rep.2,
                },
                pressure,
            )?;
        }
        Ok(())
    })();
    drop(groups);
    pressure.scratch_other_bytes = current_scratch_bytes;
    let _ = pressure
        .scratch_res
        .sync_exact(current_scratch_bytes.saturating_add(pressure.block_buf.capacity()));
    push_res
}
