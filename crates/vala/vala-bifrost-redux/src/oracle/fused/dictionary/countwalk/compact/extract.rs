//! Sparse touched-bucket and branchless dense candidate extraction passes for
//! [`CompactHashBucketTable`].

use super::table::{CandidateCountState, CompactCandidateExtractCtx};
#[cfg(test)]
use super::{AtomicOrdering, CompactTopKRenderMetrics};
use super::{
    BinaryHeap, CancellationToken, CompactGlobalCountFloor, CompactHashBucketTable,
    DataFusionError, DataFusionResult, RADIX_CANCEL_POLL_MASK, prefetch_slice_element,
};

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
        if self.has_complete_touched_slots() {
            self.scan_round1_sparse(
                &mut state,
                global_floor,
                cancel,
                #[cfg(test)]
                render_metrics,
            )?;
        } else {
            self.scan_round1_dense(
                &mut state,
                global_floor,
                cancel,
                #[cfg(test)]
                render_metrics,
            )?;
        }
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
        if self.has_complete_touched_slots() {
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
        let mut batch_size = limit.max(16).saturating_mul(2).min(self.occupied);
        let cand_heap_cap = batch_size.saturating_add(1);
        self.resolve_scratch
            .ensure_round1_capacity(cand_heap_cap, batch_size)?;

        let round1_min_floor = cand_state.effective_floor();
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
