use super::{
    Arc, BinaryHeap, COMPACT_FALLBACK_DICT_SLOT, CancellationToken, CompactBoundedIngestStatus,
    CompactGlobalCountFloor, CompactHashBucket, CompactHashBucketTable, CompactHashSubSplit,
    CompactPartitionBlocks, CompactResolveScratch, CompactTopKCandidate, CompactWorkerRegistry,
    DataFusionError, DataFusionResult, DictTopKSpec, DictValuesSlice, FusedReservation, HashMap,
    INLINE_STR_MAX, MemoryPool, Ordering, RADIX_CANCEL_POLL_MASK, ReverseCountCandidate,
    compact_candidates_allocated_bytes, estimate_compact_hash_table_bytes, prefetch_slice_element,
};
#[cfg(test)]
use super::{
    AtomicOrdering, CompactHashBucketTableCounters, CompactTopKRenderMetrics,
    record_front_coded_restart_metric,
};

impl Default for CompactHashBucketTable {
    fn default() -> Self {
        Self::new()
    }
}

impl CompactHashBucketTable {
    /// Creates an empty hash-bucket table with zero initial allocation.
    #[must_use]
    pub fn new() -> Self {
        Self {
            slots: Vec::new(),
            occupied: 0,
            growth_limit: 0,
            current_gen: 1,
            explicit_bounded: false,
            overflowed: false,
            resolve_scratch: CompactResolveScratch::default(),
            #[cfg(test)]
            ingest_table_growths: 0,
            #[cfg(test)]
            relocated_live_buckets: 0,
            #[cfg(test)]
            partition_clear_slot_writes: 0,
            #[cfg(test)]
            overflow_subdivisions: 0,
            #[cfg(test)]
            table_allocation_bytes: 0,
            #[cfg(test)]
            grow_count: 0,
            #[cfg(test)]
            clear_full_fills: 0,
            #[cfg(test)]
            resolve_slot_scans: 0,
            #[cfg(test)]
            resolve_rounds: 0,
            #[cfg(test)]
            mid_merge_byte_eq_comparisons: 0,
        }
    }

    /// Computes the power-of-two bucket capacity with 70% load-factor headroom
    /// for `expected_unique_keys`, returning `None` on `usize` overflow.
    #[inline]
    #[must_use]
    pub fn bounded_capacity_for_keys(expected_unique_keys: usize) -> Option<usize> {
        if expected_unique_keys == 0 {
            return Some(0);
        }
        let with_headroom = expected_unique_keys.checked_mul(10)?.div_ceil(7).max(16);
        with_headroom.checked_next_power_of_two()
    }

    /// Pre-sizes this table up front as a bounded open-addressed table sized
    /// for `expected_unique_keys` (power-of-two capacity with 70% load-factor
    /// headroom, e.g. `65_536` unique keys -> `131_072` buckets, `4_194_304`
    /// bytes).
    ///
    /// When the table already holds at least the required bucket capacity, this
    /// is a zero-allocation warm reuse no-op (`table_allocation_bytes` unchanged).
    /// Otherwise, any prior slot buffer is released before allocating the new
    /// capacity so old and new tables never coexist and zero live buckets are
    /// relocated.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if capacity computation
    /// overflows `usize`, `reservation` rejects the requested bytes, or
    /// fallible allocation fails.
    pub fn reserve_bounded(
        &mut self,
        expected_unique_keys: usize,
        reservation: &mut FusedReservation,
        external_bytes: usize,
    ) -> DataFusionResult<()> {
        self.explicit_bounded = true;
        let target_cap = Self::bounded_capacity_for_keys(expected_unique_keys).ok_or_else(|| {
            DataFusionError::ResourcesExhausted(format!(
                "CompactHashBucketTable bounded capacity overflow for {expected_unique_keys} keys"
            ))
        })?;
        if target_cap == 0 || self.slots.len() >= target_cap {
            return Ok(());
        }
        self.reserve_exact_bounded_cap(target_cap, reservation, external_bytes)
    }

    /// Allocates an exact power-of-two bounded bucket array of `target_cap`
    /// slots, releasing any smaller prior buffer first so old and new tables
    /// never overlap and zero live buckets are relocated.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if byte calculation
    /// overflows, `reservation` rejects the requested bytes, or allocation
    /// fails.
    fn reserve_exact_bounded_cap(
        &mut self,
        target_cap: usize,
        reservation: &mut FusedReservation,
        external_bytes: usize,
    ) -> DataFusionResult<()> {
        debug_assert!(target_cap.is_power_of_two());
        let new_bytes = target_cap
            .checked_mul(size_of::<CompactHashBucket>())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted(format!(
                    "CompactHashBucketTable storage byte overflow for {target_cap} buckets"
                ))
            })?;

        if !self.slots.is_empty() {
            self.slots = Vec::new();
            self.occupied = 0;
            self.growth_limit = 0;
            self.current_gen = 1;
            self.overflowed = false;
            reservation.sync_exact(external_bytes)?;
        }

        reservation.sync_exact(external_bytes.saturating_add(new_bytes))?;
        let mut new_slots: Vec<CompactHashBucket> = Vec::new();
        if let Err(e) = new_slots.try_reserve_exact(target_cap) {
            let _ = reservation.sync_exact(external_bytes);
            return Err(DataFusionError::ResourcesExhausted(format!(
                "CompactHashBucketTable bounded allocation failed for {target_cap} slots: {e}"
            )));
        }
        new_slots.resize(target_cap, CompactHashBucket::default());
        self.slots = new_slots;
        self.occupied = 0;
        self.growth_limit = target_cap.saturating_mul(7) / 10;
        self.current_gen = 1;
        self.overflowed = false;
        #[cfg(test)]
        {
            self.table_allocation_bytes = self.table_allocation_bytes.saturating_add(new_bytes);
        }
        reservation.sync_exact(external_bytes.saturating_add(self.allocated_bytes()))?;
        Ok(())
    }

    /// Pre-sizes this table up front for `expected_unique_keys` (with a
    /// `1_024`-slot / 32 KiB floor), stepping down by powers of two if the
    /// memory pool rejects the full target capacity so tight-pool partitions
    /// run inside the largest fitting bounded table and subdivide on overflow.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if even the minimum
    /// `1_024`-slot (32 KiB) bounded table cannot be admitted by `reservation`.
    fn reserve_bounded_fitting_pool(
        &mut self,
        expected_unique_keys: usize,
        reservation: &mut FusedReservation,
        external_bytes: usize,
    ) -> DataFusionResult<()> {
        /// Minimum bounded bucket capacity (32 KiB) used by implicit
        /// production partition sizing.
        const COMPACT_MIN_BOUNDED_SLOTS: usize = 1_024;
        /// Key count corresponding to `COMPACT_MIN_BOUNDED_SLOTS` at 70% load.
        const COMPACT_MIN_BOUNDED_KEYS: usize = 700;

        let (keys, target_cap) = match Self::bounded_capacity_for_keys(
            expected_unique_keys.max(COMPACT_MIN_BOUNDED_KEYS),
        ) {
            Some(cap) if cap >= COMPACT_MIN_BOUNDED_SLOTS => {
                (expected_unique_keys.max(COMPACT_MIN_BOUNDED_KEYS), cap)
            }
            _ => (COMPACT_MIN_BOUNDED_KEYS, COMPACT_MIN_BOUNDED_SLOTS),
        };
        if self.slots.len() >= target_cap {
            return Ok(());
        }

        if !self.slots.is_empty() {
            self.slots = Vec::new();
            self.occupied = 0;
            self.growth_limit = 0;
            self.current_gen = 1;
            self.overflowed = false;
            reservation.sync_exact(external_bytes)?;
        }

        let mut cap = target_cap;
        loop {
            let attempt = if cap == target_cap {
                let res = self.reserve_bounded(keys, reservation, external_bytes);
                self.explicit_bounded = false;
                res
            } else {
                self.reserve_exact_bounded_cap(cap, reservation, external_bytes)
            };
            match attempt {
                Ok(()) => return Ok(()),
                Err(DataFusionError::ResourcesExhausted(_)) if cap > COMPACT_MIN_BOUNDED_SLOTS => {
                    cap = (cap / 2).max(COMPACT_MIN_BOUNDED_SLOTS);
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Estimates distinct hash cardinality for `part_chunks` in `O(1)` stack
    /// memory (zero heap allocations) using a strided 256-record sample and a
    /// Good-Turing singleton estimator so high-duplication partitions stay
    /// compact while high-cardinality partitions pre-size accurately in one
    /// upfront bounded allocation.
    #[must_use]
    fn estimate_partition_unique_keys(
        part_chunks: &[(u32, CompactPartitionBlocks)],
        total_records: usize,
    ) -> usize {
        const SAMPLE_LIMIT: usize = 256;
        const SET_CAP: usize = 512;
        const SET_MASK: usize = SET_CAP - 1;

        let mut seen_hashes = [0_u64; SET_CAP];
        // 0 = empty, 1 = seen once (singleton), 2 = seen >= 2 times.
        let mut seen_state = [0_u8; SET_CAP];
        let mut zero_state = 0_u8;
        let mut sample_seen = 0_usize;
        let mut sample_unique = 0_usize;
        let mut singletons = 0_usize;

        let stride = (total_records / SAMPLE_LIMIT).max(1);
        let mut skip = 0_usize;

        'outer: for (_, part_blocks) in part_chunks {
            for block in part_blocks.blocks() {
                let block_len = block.len();
                if skip >= block_len {
                    skip -= block_len;
                    continue;
                }
                let mut idx_in_block = skip;
                while idx_in_block < block_len {
                    let rec = block[idx_in_block];
                    idx_in_block = idx_in_block.saturating_add(stride);
                    if rec.count == 0 {
                        continue;
                    }
                    sample_seen += 1;
                    if rec.hash == 0 {
                        if zero_state == 0 {
                            zero_state = 1;
                            sample_unique += 1;
                            singletons += 1;
                        } else if zero_state == 1 {
                            zero_state = 2;
                            singletons -= 1;
                        }
                    } else {
                        let mut slot = usize::try_from(rec.hash).unwrap_or(0) & SET_MASK;
                        loop {
                            let st = seen_state[slot];
                            if st == 0 {
                                seen_hashes[slot] = rec.hash;
                                seen_state[slot] = 1;
                                sample_unique += 1;
                                singletons += 1;
                                break;
                            }
                            if seen_hashes[slot] == rec.hash {
                                if st == 1 {
                                    seen_state[slot] = 2;
                                    singletons -= 1;
                                }
                                break;
                            }
                            slot = (slot + 1) & SET_MASK;
                        }
                    }
                    if sample_seen >= SAMPLE_LIMIT {
                        break 'outer;
                    }
                }
                skip = idx_in_block.saturating_sub(block_len);
            }
        }

        if sample_seen == 0 {
            return 0;
        }
        if total_records <= sample_seen || singletons == 0 {
            return sample_unique;
        }
        let remaining = total_records.saturating_sub(sample_seen);
        let est_unseen =
            (singletons as u128).saturating_mul(remaining as u128) / (sample_seen as u128);
        let est = sample_unique.saturating_add(usize::try_from(est_unseen).unwrap_or(remaining));
        est.clamp(sample_unique, total_records)
    }

    /// Resets all cumulative diagnostic counters (`ingest_table_growths`,
    /// `relocated_live_buckets`, `partition_clear_slot_writes`,
    /// `overflow_subdivisions`, and `table_allocation_bytes`) to zero without
    /// altering table storage or live buckets.
    #[cfg(test)]
    #[inline]
    pub(crate) fn reset_counters(&mut self) {
        self.ingest_table_growths = 0;
        self.relocated_live_buckets = 0;
        self.partition_clear_slot_writes = 0;
        self.overflow_subdivisions = 0;
        self.table_allocation_bytes = 0;
    }

    /// Returns a snapshot of all diagnostic and storage counters.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn counters(&self) -> CompactHashBucketTableCounters {
        CompactHashBucketTableCounters {
            ingest_table_growths: self.ingest_table_growths,
            relocated_live_buckets: self.relocated_live_buckets,
            partition_clear_slot_writes: self.partition_clear_slot_writes,
            overflow_subdivisions: self.overflow_subdivisions,
            bucket_capacity: self.bucket_capacity(),
            bucket_storage_bytes: self.bucket_storage_bytes(),
            table_allocation_bytes: self.table_allocation_bytes,
        }
    }

    /// Returns the number of mid-ingest table growths since construction or
    /// [`Self::reset_counters`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn ingest_table_growths(&self) -> usize {
        self.ingest_table_growths
    }

    /// Returns the number of live 32-byte buckets relocated during table
    /// growths since construction or [`Self::reset_counters`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn relocated_live_buckets(&self) -> usize {
        self.relocated_live_buckets
    }

    /// Returns the number of bucket slots overwritten by partition clears since
    /// construction or [`Self::reset_counters`] (`0` on normal O(1) generation
    /// clears).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn partition_clear_slot_writes(&self) -> usize {
        self.partition_clear_slot_writes
    }

    /// Returns the number of bounded-table overflow subdivisions since
    /// construction or [`Self::reset_counters`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn overflow_subdivisions(&self) -> usize {
        self.overflow_subdivisions
    }

    /// Returns the current power-of-two bucket slot capacity.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn bucket_capacity(&self) -> usize {
        self.slots.len()
    }

    /// Returns the current bucket slot array storage in bytes
    /// (`32 * bucket_capacity`).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn bucket_storage_bytes(&self) -> usize {
        self.slots
            .len()
            .saturating_mul(size_of::<CompactHashBucket>())
    }

    /// Returns cumulative newly allocated bucket-storage bytes since
    /// construction or [`Self::reset_counters`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn table_allocation_bytes(&self) -> usize {
        self.table_allocation_bytes
    }

    /// Returns the number of mid-merge byte-equality comparisons performed by
    /// the most recent [`Self::extract_top_k_candidates_with_ctx`] call (`0`
    /// under the unified 128-bit `Fp128` merge path).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn mid_merge_byte_eq_comparisons(&self) -> usize {
        self.mid_merge_byte_eq_comparisons
    }

    /// Returns the number of live occupied buckets in the current generation.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn occupied(&self) -> usize {
        self.occupied
    }

    /// Invokes `visit(hash, total_count)` for every live bucket
    /// (`generation == self.current_gen`) currently stored in this table.
    #[cfg(test)]
    pub(crate) fn for_each_live_bucket(&self, mut visit: impl FnMut(u64, u64)) {
        let current_gen = self.current_gen;
        for bucket in &self.slots {
            if bucket.generation == current_gen {
                visit(bucket.hash, bucket.total_count);
            }
        }
    }

    /// Returns exact heap bytes currently allocated by [`Self::slots`].
    #[inline]
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.slots
            .capacity()
            .saturating_mul(size_of::<CompactHashBucket>())
    }

    /// Logically clears all slots in `O(1)` by advancing [`Self::current_gen`]
    /// while retaining the backing allocation for reuse across subsequent radix
    /// partitions.
    ///
    /// Only falls back to zero-filling [`Self::slots`] on `u32::MAX -> 0`
    /// generation wraparound (once per `2^32 - 1` non-empty clears).
    pub(crate) fn clear_retain_capacity(&mut self) {
        if self.occupied == 0 {
            return;
        }
        self.occupied = 0;
        self.current_gen = self.current_gen.wrapping_add(1);
        if self.current_gen == 0 {
            self.current_gen = 1;
            self.slots.fill(CompactHashBucket::default());
            #[cfg(test)]
            {
                self.partition_clear_slot_writes = self
                    .partition_clear_slot_writes
                    .saturating_add(self.slots.len());
                self.clear_full_fills = self.clear_full_fills.saturating_add(1);
            }
        }
    }

    /// Pre-sizes (if not already sized for the partition's estimated distinct
    /// cardinality) and ingests `part_chunks` into this bounded open-addressed
    /// table with zero mid-ingest reallocation or bucket relocation.
    ///
    /// When the partition's distinct hashes exceed [`Self::growth_limit`] (for
    /// example under a tight memory pool or an explicitly pinned small bounded
    /// capacity), records [`Self::overflowed`] `= true` instead of reallocating
    /// in-place so [`Self::extract_top_k_candidates_with_ctx`] automatically
    /// subdivides the partition via [`Self::fold_partition_bounded`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or
    /// [`DataFusionError::ResourcesExhausted`] if upfront bounded table
    /// admission fails.
    pub(crate) fn ingest_partition(
        &mut self,
        part_chunks: &[(u32, CompactPartitionBlocks)],
        reservation: &mut FusedReservation,
        external_bytes: usize,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        self.overflowed = false;
        let total_records: usize = part_chunks.iter().map(|(_, blocks)| blocks.len).sum();
        if total_records == 0 {
            self.clear_retain_capacity();
            return Ok(());
        }
        if !self.explicit_bounded {
            let est_keys = Self::estimate_partition_unique_keys(part_chunks, total_records);
            if est_keys == 0 {
                self.clear_retain_capacity();
                return Ok(());
            }
            self.reserve_bounded_fitting_pool(est_keys, reservation, external_bytes)?;
        }
        match self.try_ingest_partition_bounded(
            part_chunks,
            CompactHashSubSplit::default(),
            cancel,
        )? {
            CompactBoundedIngestStatus::Complete { .. } => {
                self.overflowed = false;
            }
            CompactBoundedIngestStatus::Overflowed { .. } => {
                self.overflowed = true;
            }
        }
        Ok(())
    }

    /// Attempts to ingest all records in `part_chunks` matching `split` into
    /// this pre-sized bounded table without reallocating or relocating live
    /// buckets.
    ///
    /// Returns [`CompactBoundedIngestStatus::Complete`] when every matching
    /// non-zero record fits within [`Self::growth_limit`], or
    /// [`CompactBoundedIngestStatus::Overflowed`] as soon as a new distinct
    /// hash would exceed [`Self::growth_limit`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    pub(crate) fn try_ingest_partition_bounded(
        &mut self,
        part_chunks: &[(u32, CompactPartitionBlocks)],
        split: CompactHashSubSplit,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<CompactBoundedIngestStatus> {
        if split.depth == 0 {
            self.ingest_bounded_impl::<false>(part_chunks, split, cancel)
        } else {
            self.ingest_bounded_impl::<true>(part_chunks, split, cancel)
        }
    }

    /// Const-specialized inner loop for [`Self::try_ingest_partition_bounded`]
    /// so the common `split.depth == 0` path incurs zero route-hash mixing
    /// overhead.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    fn ingest_bounded_impl<const FILTERED: bool>(
        &mut self,
        part_chunks: &[(u32, CompactPartitionBlocks)],
        split: CompactHashSubSplit,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<CompactBoundedIngestStatus> {
        /// Lookahead distance (in compact hash records) for software-pipelined
        /// L3/DRAM bucket prefetching during bounded partition ingest.
        const INGEST_PREFETCH_DIST: usize = 8;

        self.clear_retain_capacity();
        let current_gen = self.current_gen;
        let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);

        if self.slots.is_empty() || self.growth_limit == 0 {
            for (_, part_blocks) in part_chunks {
                for block in part_blocks.blocks() {
                    for chunk in block.chunks(poll_chunk) {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        for &rec in chunk {
                            if rec.count == 0 {
                                continue;
                            }
                            if FILTERED && !split.matches(rec.hash) {
                                continue;
                            }
                            return Ok(CompactBoundedIngestStatus::Overflowed {
                                folded_records: 0,
                                occupied: 0,
                            });
                        }
                    }
                }
            }
            return Ok(CompactBoundedIngestStatus::Complete { folded_records: 0 });
        }

        let slots = self.slots.as_mut_slice();
        let mask = slots.len() - 1;
        let growth_limit = self.growth_limit;
        let mut occupied = 0_usize;
        let mut folded_records = 0_usize;

        for &(worker_idx, ref part_blocks) in part_chunks {
            let (first_worker_u16, init_contrib_count) = match u16::try_from(worker_idx) {
                Ok(w16) => (w16, 1_u16),
                Err(_) => (0, 2_u16),
            };
            for block in part_blocks.blocks() {
                for chunk in block.chunks(poll_chunk) {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        self.occupied = occupied;
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    let chunk_len = chunk.len();
                    for i in 0..chunk_len {
                        let pf_i = i + INGEST_PREFETCH_DIST;
                        if pf_i < chunk_len {
                            let pf_idx = usize::try_from(chunk[pf_i].hash).unwrap_or(0) & mask;
                            prefetch_slice_element(slots, pf_idx);
                        }
                        let rec = chunk[i];
                        if rec.count == 0 {
                            continue;
                        }
                        if FILTERED && !split.matches(rec.hash) {
                            continue;
                        }
                        let mut idx = usize::try_from(rec.hash).unwrap_or(0) & mask;
                        loop {
                            let slot = &mut slots[idx];
                            if slot.generation != current_gen {
                                if occupied >= growth_limit {
                                    self.occupied = occupied;
                                    return Ok(CompactBoundedIngestStatus::Overflowed {
                                        folded_records,
                                        occupied,
                                    });
                                }
                                slot.generation = current_gen;
                                slot.hash = rec.hash;
                                slot.total_count = rec.count;
                                slot.first_dict_slot = rec.dict_slot;
                                slot.first_code = rec.code;
                                slot.first_worker_idx = first_worker_u16;
                                slot.contrib_count = init_contrib_count;
                                occupied = occupied.saturating_add(1);
                                break;
                            }
                            if slot.hash == rec.hash {
                                slot.total_count = slot.total_count.saturating_add(rec.count);
                                if slot.contrib_count == 1 {
                                    let diff = (u32::from(slot.first_worker_idx) ^ worker_idx)
                                        | (slot.first_dict_slot ^ rec.dict_slot)
                                        | (slot.first_code ^ rec.code);
                                    if diff != 0 {
                                        slot.contrib_count = 2;
                                    }
                                }
                                break;
                            }
                            idx = (idx + 1) & mask;
                        }
                        folded_records = folded_records.saturating_add(1);
                    }
                }
            }
        }
        self.occupied = occupied;
        Ok(CompactBoundedIngestStatus::Complete { folded_records })
    }

    /// Folds `part_chunks` into this pre-sized bounded table, automatically
    /// subdividing the hash space on overflow instead of reallocating or
    /// relocating live buckets in-place.
    ///
    /// For every leaf sub-partition that fits within [`Self::growth_limit`],
    /// invokes `on_leaf(self, split)` while that leaf's exact aggregated
    /// buckets are live in `self`. Every distinct hash in `part_chunks` belongs
    /// to exactly one leaf sub-partition, preserving exact aggregate counts and
    /// sums across all leaves.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] if the table has zero bounded
    /// capacity or subdivision depth is exhausted, or propagates any error
    /// returned by `on_leaf`.
    pub(crate) fn fold_partition_bounded<F>(
        &mut self,
        part_chunks: &[(u32, CompactPartitionBlocks)],
        cancel: Option<&CancellationToken>,
        mut on_leaf: F,
    ) -> DataFusionResult<()>
    where
        F: FnMut(&mut Self, CompactHashSubSplit) -> DataFusionResult<()>,
    {
        if self.slots.is_empty() || self.growth_limit == 0 {
            return Err(DataFusionError::ResourcesExhausted(
                "CompactHashBucketTable::fold_partition_bounded requires non-zero bounded capacity"
                    .to_owned(),
            ));
        }
        self.overflowed = false;
        // Binary DFS over at most 63 route bits requires at most 64 stack
        // entries, avoiding any heap allocation during overflow subdivision.
        let mut stack = [CompactHashSubSplit::default(); 65];
        let mut top = 1_usize;
        while top > 0 {
            top -= 1;
            let split = stack[top];
            match self.try_ingest_partition_bounded(part_chunks, split, cancel)? {
                CompactBoundedIngestStatus::Complete { .. } => {
                    on_leaf(self, split)?;
                }
                CompactBoundedIngestStatus::Overflowed { .. } => {
                    #[cfg(test)]
                    {
                        self.overflow_subdivisions = self.overflow_subdivisions.saturating_add(1);
                    }
                    let [left, right] = split.split_children().ok_or_else(|| {
                        DataFusionError::ResourcesExhausted(
                            "CompactHashBucketTable overflow subdivision depth exhausted"
                                .to_owned(),
                        )
                    })?;
                    stack[top] = right;
                    top += 1;
                    stack[top] = left;
                    top += 1;
                }
            }
        }
        Ok(())
    }

    /// Extracts lightweight unrendered [`CompactTopKCandidate`] representatives
    /// for this partition's count-descending Top-`K` without resolving owned
    /// output string payloads per partition.
    ///
    /// Candidates strictly below the partition's `K`-th count or below the
    /// shared [`CompactGlobalCountFloor`] are eliminated with zero string
    /// decoding. Exact multi-source counts are unified via 128-bit
    /// fingerprints (`Fp128`) without resolving front-coded string bytes.
    /// Candidates tied at the partition's `K`-th count boundary are retained
    /// as lightweight 24-byte representatives up to `max(2 * K, 64)` (`O(K)`);
    /// if a partition's tie tail reaches `max(2 * K, 64)` or exceeds the
    /// memory pool, bounded `O(log K)` local lexical tie compaction runs via a
    /// governed worst-first binary heap without emitting owned output payloads.
    ///
    /// On any error (memory refusal, cancellation, or lookup failure), all
    /// retained scratch reservations are released before returning so
    /// `pool.reserved()` settles cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] if candidate scratch or output
    /// storage exceeds `ctx.pool`, or [`DataFusionError::Internal`] /
    /// [`DataFusionError::External`] if dictionary lookup fails.
    pub(crate) fn extract_top_k_candidates_with_ctx(
        &mut self,
        ctx: CompactCandidateExtractCtx<'_>,
    ) -> DataFusionResult<(Vec<CompactTopKCandidate>, FusedReservation)> {
        let res = self.extract_top_k_candidates_inner(ctx);
        if res.is_err() {
            self.resolve_scratch.release();
        }
        res
    }

    /// Inner implementation of [`Self::extract_top_k_candidates_with_ctx`]
    /// whose errors trigger scratch cleanup in the outer wrapper.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, memory-pool refusal, or dictionary lookup
    /// errors.
    fn extract_top_k_candidates_inner(
        &mut self,
        mut ctx: CompactCandidateExtractCtx<'_>,
    ) -> DataFusionResult<(Vec<CompactTopKCandidate>, FusedReservation)> {
        #[cfg(test)]
        {
            self.resolve_slot_scans = 0;
            self.resolve_rounds = 0;
            self.mid_merge_byte_eq_comparisons = 0;
        }
        let mut cands_res =
            FusedReservation::new("FusedDictGroupExec[compact_candidates]", ctx.pool);
        let limit = ctx.spec.limit;
        if limit == 0 || (!self.overflowed && self.occupied == 0) {
            return Ok((Vec::new(), cands_res));
        }
        let (key_descending, _) = ctx.spec.key_tie_break.unwrap_or((false, false));
        let effective_limit = if self.overflowed {
            limit
        } else {
            limit.min(self.occupied)
        };
        let above_cap = effective_limit.saturating_add(1);
        let above_bytes = above_cap.saturating_mul(size_of::<ReverseCountCandidate>());
        cands_res.sync_exact(above_bytes)?;
        let mut above_buf: Vec<ReverseCountCandidate> = Vec::new();
        above_buf.try_reserve_exact(above_cap).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!(
                "CompactTopKCandidate heap allocation failed: {e}"
            ))
        })?;
        let mut cand_state = CandidateCountState {
            above: BinaryHeap::from(above_buf),
            tied: Vec::new(),
            above_bytes,
            floor_count: 0,
            have_full_k: false,
            limit,
            key_descending,
            global_floor: ctx.global_floor,
            reservation: &mut cands_res,
        };

        if self.overflowed {
            self.overflowed = false;
            let part_chunks = ctx.part_chunks;
            let cancel = ctx.cancel;
            let mut leaf_ctx = CompactCandidateExtractCtx {
                part_chunks,
                workers: ctx.workers,
                spec: ctx.spec,
                global_floor: ctx.global_floor,
                cancel,
                pool: ctx.pool,
                exec_ctx: ctx.exec_ctx.take(),
                #[cfg(test)]
                render_metrics: ctx.render_metrics,
            };
            self.fold_partition_bounded(part_chunks, cancel, |leaf_table, _split| {
                if leaf_table.occupied == 0 {
                    return Ok(());
                }
                leaf_table
                    .extract_current_generation_into_candidates(&mut leaf_ctx, &mut cand_state)
            })?;
        } else {
            self.extract_current_generation_into_candidates(&mut ctx, &mut cand_state)?;
        }

        let candidates = cand_state.into_candidates(
            #[cfg(test)]
            ctx.render_metrics,
        )?;
        cands_res.sync_exact(compact_candidates_allocated_bytes(&candidates))?;
        Ok((candidates, cands_res))
    }

    /// Extracts count-Top-K [`CompactTopKCandidate`]s from the live buckets of
    /// the current generation into `cand_state`, pruning buckets strictly below
    /// `cand_state.effective_floor()` with zero string decoding.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, memory-pool refusal, or dictionary lookup
    /// errors.
    fn extract_current_generation_into_candidates(
        &mut self,
        ctx: &mut CompactCandidateExtractCtx<'_>,
        cand_state: &mut CandidateCountState<'_>,
    ) -> DataFusionResult<()> {
        let part_chunks = ctx.part_chunks;
        let workers = ctx.workers;
        let cancel = ctx.cancel;
        let pool = ctx.pool;
        let limit = cand_state.limit;
        self.resolve_scratch.prepare_for_pool(pool)?;

        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let mut batch_size = limit.max(16).saturating_mul(2).min(self.occupied);
        let cand_heap_cap = batch_size.saturating_add(1);
        self.resolve_scratch
            .ensure_round1_capacity(cand_heap_cap, batch_size)?;

        #[cfg(test)]
        {
            self.resolve_slot_scans = self.resolve_slot_scans.saturating_add(1);
        }
        let current_gen = self.current_gen;
        let round1_min_floor = cand_state.effective_floor();
        let mut max_remaining_unresolved = 0_u64;
        let mut heap_floor = 0_u64;
        let mut heap_full = false;
        for (slot_idx, bucket) in self.slots.iter().enumerate() {
            if (slot_idx & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if bucket.generation != current_gen {
                continue;
            }
            let cnt = bucket.total_count;
            if cnt < round1_min_floor {
                #[cfg(test)]
                if let Some(m) = ctx.render_metrics {
                    m.globally_eliminated_candidates
                        .fetch_add(1, AtomicOrdering::Relaxed);
                }
                continue;
            }
            if !heap_full {
                self.resolve_scratch.cand_heap.push(std::cmp::Reverse((
                    cnt,
                    bucket.hash,
                    slot_idx,
                )));
                if self.resolve_scratch.cand_heap.len() == batch_size {
                    heap_full = true;
                    heap_floor = self.resolve_scratch.cand_heap.peek().map_or(0, |r| r.0.0);
                }
            } else if cnt <= heap_floor {
                if cnt > max_remaining_unresolved {
                    max_remaining_unresolved = cnt;
                }
            } else {
                if let Some(std::cmp::Reverse((evicted_cnt, _, _))) =
                    self.resolve_scratch.cand_heap.pop()
                    && evicted_cnt > max_remaining_unresolved
                {
                    max_remaining_unresolved = evicted_cnt;
                }
                self.resolve_scratch.cand_heap.push(std::cmp::Reverse((
                    cnt,
                    bucket.hash,
                    slot_idx,
                )));
                heap_floor = self.resolve_scratch.cand_heap.peek().map_or(0, |r| r.0.0);
            }
        }

        if !self.resolve_scratch.cand_heap.is_empty() {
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
            let input = CompactResolveSliceInput {
                slots: &self.slots,
                part_chunks,
                workers,
                cancel,
            };
            let proved_done = {
                let scratch = &mut self.resolve_scratch;
                let scratch_res = scratch.reservation.as_mut().ok_or_else(|| {
                    DataFusionError::Internal("missing compact resolve scratch reservation".into())
                })?;
                let mut multi = CompactMultiSourceScratch {
                    multi_map: &mut scratch.multi_map,
                    multi_contribs: &mut scratch.multi_contribs,
                    multi_contrib_cap_bytes: &mut scratch.multi_contrib_cap_bytes,
                    block_buf: &mut scratch.block_buf,
                    exec_ctx: ctx.exec_ctx.as_deref_mut(),
                    base_scratch_bytes: base_bytes,
                    scratch_res,
                };
                Self::extract_candidate_slice(
                    &input,
                    &scratch.batch,
                    &mut multi,
                    cand_state,
                    #[cfg(test)]
                    ctx.render_metrics,
                )?
            };
            #[cfg(test)]
            {
                self.resolve_rounds = self.resolve_rounds.saturating_add(1);
            }

            let floor_after_round1 = cand_state.effective_floor();
            let done_after_round1 = proved_done
                || max_remaining_unresolved == 0
                || max_remaining_unresolved < floor_after_round1;

            if !done_after_round1 {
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
                for (slot_idx, bucket) in self.slots.iter().enumerate() {
                    if (slot_idx & RADIX_CANCEL_POLL_MASK) == 0
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    if bucket.generation != current_gen {
                        continue;
                    }
                    let cnt = bucket.total_count;
                    if cnt < floor_after_round1 || cnt > max_remaining_unresolved {
                        continue;
                    }
                    if cnt == max_remaining_unresolved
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
                self.resolve_scratch
                    .remaining
                    .sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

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
                    let proved = {
                        let scratch = &mut self.resolve_scratch;
                        let scratch_res = scratch.reservation.as_mut().ok_or_else(|| {
                            DataFusionError::Internal(
                                "missing compact resolve scratch reservation".into(),
                            )
                        })?;
                        let mut multi = CompactMultiSourceScratch {
                            multi_map: &mut scratch.multi_map,
                            multi_contribs: &mut scratch.multi_contribs,
                            multi_contrib_cap_bytes: &mut scratch.multi_contrib_cap_bytes,
                            block_buf: &mut scratch.block_buf,
                            exec_ctx: ctx.exec_ctx.as_deref_mut(),
                            base_scratch_bytes: base_bytes,
                            scratch_res,
                        };
                        Self::extract_candidate_slice(
                            &input,
                            &scratch.remaining[cursor..end],
                            &mut multi,
                            cand_state,
                            #[cfg(test)]
                            ctx.render_metrics,
                        )?
                    };
                    #[cfg(test)]
                    {
                        self.resolve_rounds = self.resolve_rounds.saturating_add(1);
                    }
                    if proved {
                        break;
                    }
                    cursor = end;
                }
            }
        }
        Ok(())
    }

    /// Processes one descending slice of `(total_count, hash, slot_idx)`
    /// buckets into lightweight [`CompactTopKCandidate`]s via Phase A (inline
    /// single-source provenance with zero rescan and zero string decoding) and
    /// Phase B (single pass over `part_chunks` with unified 128-bit `Fp128`
    /// disambiguation and zero owned string payload allocation).
    ///
    /// Returns `Ok(true)` when early floor pruning proves no lower-count
    /// bucket can enter the Top-K.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] if scratch or candidate storage
    /// exceeds the memory pool, or [`DataFusionError::Internal`] if dictionary
    /// lookup fails.
    fn extract_candidate_slice(
        input: &CompactResolveSliceInput<'_>,
        candidates: &[(u64, u64, usize)],
        multi: &mut CompactMultiSourceScratch<'_>,
        cand_state: &mut CandidateCountState<'_>,
        #[cfg(test)] render_metrics: Option<&CompactTopKRenderMetrics>,
    ) -> DataFusionResult<bool> {
        let slots = input.slots;
        let part_chunks = input.part_chunks;
        let workers = input.workers;
        let cancel = input.cancel;
        let multi_map = &mut *multi.multi_map;
        let multi_contribs = &mut *multi.multi_contribs;
        let multi_contrib_cap_bytes = &mut *multi.multi_contrib_cap_bytes;
        let block_buf = &mut *multi.block_buf;
        let mut exec_ctx = multi.exec_ctx.as_deref_mut();
        let base_scratch_bytes = multi.base_scratch_bytes;
        let scratch_res = &mut *multi.scratch_res;
        let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);

        let phase_a_other_bytes = base_scratch_bytes
            .saturating_add(estimate_compact_hash_table_bytes(
                multi_map.capacity(),
                size_of::<(u64, usize)>(),
            ))
            .saturating_add(
                multi_contribs
                    .capacity()
                    .saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>()),
            )
            .saturating_add(*multi_contrib_cap_bytes);

        // Phase A: leading single-source (`contrib_count == 1`) buckets emit
        // lightweight representatives directly with ZERO rescan and ZERO string
        // resolution.
        let mut proved_done = false;
        let mut next_idx = 0_usize;
        while next_idx < candidates.len() {
            let (bucket_total_count, _, slot_idx) = candidates[next_idx];
            if bucket_total_count < cand_state.effective_floor() {
                proved_done = true;
                break;
            }
            let bucket = &slots[slot_idx];
            if bucket.contrib_count != 1 {
                break;
            }
            let cand = CompactTopKCandidate {
                count: bucket.total_count,
                worker_idx: u32::from(bucket.first_worker_idx),
                dict_slot: bucket.first_dict_slot,
                code: bucket.first_code,
            };
            let mut pressure = CandidatePressureCtx {
                workers,
                block_buf,
                exec_ctx: exec_ctx.as_deref_mut(),
                scratch_res,
                scratch_other_bytes: phase_a_other_bytes,
                #[cfg(test)]
                render_metrics,
            };
            cand_state.push_candidate(cand, &mut pressure)?;
            next_idx += 1;
        }

        if proved_done || next_idx >= candidates.len() {
            return Ok(proved_done);
        }

        // Phase B: collect multi-source contributions for remaining buckets at
        // or above the current floor.
        let cur_threshold = cand_state.effective_floor();
        let mut multi_count = 0_usize;
        let mut single_multi_hash = 0_u64;
        for &(bucket_total_count, bucket_hash, slot_idx) in &candidates[next_idx..] {
            if bucket_total_count < cur_threshold {
                break;
            }
            if slots[slot_idx].contrib_count > 1 {
                single_multi_hash = bucket_hash;
                multi_count += 1;
            }
        }

        if multi_count > 0 {
            multi_map.clear();
            for v in multi_contribs.iter_mut() {
                v.clear();
            }

            if multi_count > 1 && multi_map.capacity() < multi_count {
                let target_cap = multi_count.max(16).next_power_of_two();
                let add_peak =
                    estimate_compact_hash_table_bytes(target_cap, size_of::<(u64, usize)>());
                let cur_total = base_scratch_bytes
                    .saturating_add(block_buf.capacity())
                    .saturating_add(estimate_compact_hash_table_bytes(
                        multi_map.capacity(),
                        size_of::<(u64, usize)>(),
                    ))
                    .saturating_add(
                        multi_contribs
                            .capacity()
                            .saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>()),
                    )
                    .saturating_add(*multi_contrib_cap_bytes);
                scratch_res.sync_exact(cur_total.saturating_add(add_peak))?;
                multi_map.reserve(target_cap);
            }
            if multi_contribs.len() < multi_count {
                if multi_contribs.capacity() < multi_count {
                    let add_peak =
                        multi_count.saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>());
                    let cur_total = base_scratch_bytes
                        .saturating_add(block_buf.capacity())
                        .saturating_add(estimate_compact_hash_table_bytes(
                            multi_map.capacity(),
                            size_of::<(u64, usize)>(),
                        ))
                        .saturating_add(
                            multi_contribs
                                .capacity()
                                .saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>()),
                        )
                        .saturating_add(*multi_contrib_cap_bytes);
                    scratch_res.sync_exact(cur_total.saturating_add(add_peak))?;
                    multi_contribs
                        .try_reserve_exact(multi_count - multi_contribs.len())
                        .map_err(|e| {
                            DataFusionError::ResourcesExhausted(format!(
                                "compact multi-contrib spine allocation failed: {e}"
                            ))
                        })?;
                }
                multi_contribs.resize_with(multi_count, Vec::new);
            }

            let multi_fixed_bytes = base_scratch_bytes
                .saturating_add(block_buf.capacity())
                .saturating_add(estimate_compact_hash_table_bytes(
                    multi_map.capacity(),
                    size_of::<(u64, usize)>(),
                ))
                .saturating_add(
                    multi_contribs
                        .capacity()
                        .saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>()),
                );
            scratch_res.sync_exact(multi_fixed_bytes.saturating_add(*multi_contrib_cap_bytes))?;

            let mut bloom = [0_u64; 4];
            if multi_count > 1 {
                let mut m_idx = 0_usize;
                for &(bucket_total_count, bucket_hash, slot_idx) in &candidates[next_idx..] {
                    if bucket_total_count < cur_threshold {
                        break;
                    }
                    if slots[slot_idx].contrib_count > 1 {
                        multi_map.insert(bucket_hash, m_idx);
                        let bit1 = usize::try_from(bucket_hash & 255).unwrap_or(0);
                        let bit2 = usize::try_from((bucket_hash >> 16) & 255).unwrap_or(0);
                        bloom[bit1 >> 6] |= 1_u64 << (bit1 & 63);
                        bloom[bit2 >> 6] |= 1_u64 << (bit2 & 63);
                        m_idx += 1;
                    }
                }
            }

            if multi_count == 1 {
                let slot_vec = &mut multi_contribs[0];
                for &(worker_idx, ref part_blocks) in part_chunks {
                    for block in part_blocks.blocks() {
                        for chunk in block.chunks(poll_chunk) {
                            if cancel.is_some_and(CancellationToken::is_cancelled) {
                                return Err(DataFusionError::Execution(
                                    "query cancelled".to_owned(),
                                ));
                            }
                            for &rec in chunk {
                                if rec.hash != single_multi_hash {
                                    continue;
                                }
                                if slot_vec.len() == slot_vec.capacity() {
                                    let old_cap = slot_vec.capacity();
                                    let new_cap = if old_cap == 0 {
                                        4
                                    } else {
                                        old_cap.saturating_mul(2)
                                    };
                                    let peak_add =
                                        new_cap.saturating_mul(size_of::<(u32, u32, u32, u64)>());
                                    scratch_res.sync_exact(
                                        multi_fixed_bytes
                                            .saturating_add(*multi_contrib_cap_bytes)
                                            .saturating_add(peak_add),
                                    )?;
                                    slot_vec.try_reserve_exact(new_cap - old_cap).map_err(|e| {
                                        DataFusionError::ResourcesExhausted(format!(
                                            "compact contribution list allocation failed: {e}"
                                        ))
                                    })?;
                                    let delta_bytes = slot_vec
                                        .capacity()
                                        .saturating_sub(old_cap)
                                        .saturating_mul(size_of::<(u32, u32, u32, u64)>());
                                    *multi_contrib_cap_bytes =
                                        multi_contrib_cap_bytes.saturating_add(delta_bytes);
                                    scratch_res.sync_exact(
                                        multi_fixed_bytes.saturating_add(*multi_contrib_cap_bytes),
                                    )?;
                                }
                                slot_vec.push((worker_idx, rec.dict_slot, rec.code, rec.count));
                            }
                        }
                    }
                }
            } else {
                for &(worker_idx, ref part_blocks) in part_chunks {
                    for block in part_blocks.blocks() {
                        for chunk in block.chunks(poll_chunk) {
                            if cancel.is_some_and(CancellationToken::is_cancelled) {
                                return Err(DataFusionError::Execution(
                                    "query cancelled".to_owned(),
                                ));
                            }
                            for &rec in chunk {
                                let bit1 = usize::try_from(rec.hash & 255).unwrap_or(0);
                                let bit2 = usize::try_from((rec.hash >> 16) & 255).unwrap_or(0);
                                if (bloom[bit1 >> 6] & (1_u64 << (bit1 & 63))) == 0
                                    || (bloom[bit2 >> 6] & (1_u64 << (bit2 & 63))) == 0
                                {
                                    continue;
                                }
                                if let Some(&target_idx) = multi_map.get(&rec.hash) {
                                    let slot_vec = &mut multi_contribs[target_idx];
                                    if slot_vec.len() == slot_vec.capacity() {
                                        let old_cap = slot_vec.capacity();
                                        let new_cap = if old_cap == 0 {
                                            4
                                        } else {
                                            old_cap.saturating_mul(2)
                                        };
                                        let peak_add =
                                            new_cap
                                                .saturating_mul(size_of::<(u32, u32, u32, u64)>());
                                        scratch_res.sync_exact(
                                            multi_fixed_bytes
                                                .saturating_add(*multi_contrib_cap_bytes)
                                                .saturating_add(peak_add),
                                        )?;
                                        slot_vec.try_reserve_exact(new_cap - old_cap).map_err(
                                            |e| {
                                                DataFusionError::ResourcesExhausted(format!(
                                                    "compact contribution list allocation failed: {e}"
                                                ))
                                            },
                                        )?;
                                        let delta_bytes = slot_vec
                                            .capacity()
                                            .saturating_sub(old_cap)
                                            .saturating_mul(size_of::<(u32, u32, u32, u64)>());
                                        *multi_contrib_cap_bytes =
                                            multi_contrib_cap_bytes.saturating_add(delta_bytes);
                                        scratch_res.sync_exact(
                                            multi_fixed_bytes
                                                .saturating_add(*multi_contrib_cap_bytes),
                                        )?;
                                    }
                                    slot_vec.push((worker_idx, rec.dict_slot, rec.code, rec.count));
                                }
                            }
                        }
                    }
                }
            }
        }

        let current_scratch_bytes = base_scratch_bytes
            .saturating_add(estimate_compact_hash_table_bytes(
                multi_map.capacity(),
                size_of::<(u64, usize)>(),
            ))
            .saturating_add(
                multi_contribs
                    .capacity()
                    .saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>()),
            )
            .saturating_add(*multi_contrib_cap_bytes);

        for &(bucket_total_count, bucket_hash, slot_idx) in &candidates[next_idx..] {
            if bucket_total_count < cand_state.effective_floor() {
                proved_done = true;
                break;
            }
            let bucket = &slots[slot_idx];
            if bucket.contrib_count == 1 {
                let mut pressure = CandidatePressureCtx {
                    workers,
                    block_buf,
                    exec_ctx: exec_ctx.as_deref_mut(),
                    scratch_res,
                    scratch_other_bytes: current_scratch_bytes,
                    #[cfg(test)]
                    render_metrics,
                };
                cand_state.push_candidate(
                    CompactTopKCandidate {
                        count: bucket.total_count,
                        worker_idx: u32::from(bucket.first_worker_idx),
                        dict_slot: bucket.first_dict_slot,
                        code: bucket.first_code,
                    },
                    &mut pressure,
                )?;
                continue;
            }
            let target_idx = if multi_count == 1 {
                0
            } else {
                multi_map[&bucket_hash]
            };
            let contribs = &multi_contribs[target_idx];
            if contribs.len() == 1 {
                let (w_idx, dict_slot, code, cnt) = contribs[0];
                let mut pressure = CandidatePressureCtx {
                    workers,
                    block_buf,
                    exec_ctx: exec_ctx.as_deref_mut(),
                    scratch_res,
                    scratch_other_bytes: current_scratch_bytes,
                    #[cfg(test)]
                    render_metrics,
                };
                cand_state.push_candidate(
                    CompactTopKCandidate {
                        count: cnt,
                        worker_idx: w_idx,
                        dict_slot,
                        code,
                    },
                    &mut pressure,
                )?;
            } else {
                let fp128_of = |w_idx: u32,
                                dict_slot: u32,
                                code: u32|
                 -> DataFusionResult<([u64; 2], bool)> {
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
                };

                let (first_w, first_slot, first_code, first_cnt) = contribs[0];
                let (first_fp, mut rep_is_fp) = fp128_of(first_w, first_slot, first_code)?;
                let mut rep = (first_w, first_slot, first_code);
                let mut all_same_fp128 = true;
                let mut summed_cnt = first_cnt;
                for &(w_idx, dict_slot, code, cnt) in &contribs[1..] {
                    let (fp, is_fp) = fp128_of(w_idx, dict_slot, code)?;
                    if fp != first_fp {
                        all_same_fp128 = false;
                        break;
                    }
                    if rep_is_fp && !is_fp {
                        rep = (w_idx, dict_slot, code);
                        rep_is_fp = false;
                    }
                    summed_cnt = summed_cnt.saturating_add(cnt);
                }

                if all_same_fp128 {
                    if summed_cnt >= cand_state.effective_floor() {
                        let mut pressure = CandidatePressureCtx {
                            workers,
                            block_buf,
                            exec_ctx: exec_ctx.as_deref_mut(),
                            scratch_res,
                            scratch_other_bytes: current_scratch_bytes,
                            #[cfg(test)]
                            render_metrics,
                        };
                        cand_state.push_candidate(
                            CompactTopKCandidate {
                                count: summed_cnt,
                                worker_idx: rep.0,
                                dict_slot: rep.1,
                                code: rep.2,
                            },
                            &mut pressure,
                        )?;
                    }
                } else {
                    let fp_map_bytes = estimate_compact_hash_table_bytes(
                        contribs.len(),
                        size_of::<([u64; 2], (u32, u32, u32, u64, bool))>(),
                    );
                    scratch_res.sync_exact(
                        current_scratch_bytes
                            .saturating_add(block_buf.capacity())
                            .saturating_add(fp_map_bytes),
                    )?;
                    let mut fp_groups: HashMap<[u64; 2], (u32, u32, u32, u64, bool)> =
                        HashMap::with_capacity(contribs.len());
                    for &(w_idx, dict_slot, code, cnt) in contribs {
                        let (fp, is_fp) = fp128_of(w_idx, dict_slot, code)?;
                        fp_groups
                            .entry(fp)
                            .and_modify(|e| {
                                e.3 = e.3.saturating_add(cnt);
                                if e.4 && !is_fp {
                                    e.0 = w_idx;
                                    e.1 = dict_slot;
                                    e.2 = code;
                                    e.4 = false;
                                }
                            })
                            .or_insert((w_idx, dict_slot, code, cnt, is_fp));
                    }
                    let fp_scratch_bytes = current_scratch_bytes.saturating_add(fp_map_bytes);
                    for (_, (rep_w, rep_slot, rep_code, exact_cnt, _)) in fp_groups {
                        if exact_cnt < cand_state.effective_floor() {
                            continue;
                        }
                        let mut pressure = CandidatePressureCtx {
                            workers,
                            block_buf,
                            exec_ctx: exec_ctx.as_deref_mut(),
                            scratch_res,
                            scratch_other_bytes: fp_scratch_bytes,
                            #[cfg(test)]
                            render_metrics,
                        };
                        cand_state.push_candidate(
                            CompactTopKCandidate {
                                count: exact_cnt,
                                worker_idx: rep_w,
                                dict_slot: rep_slot,
                                code: rep_code,
                            },
                            &mut pressure,
                        )?;
                    }
                    scratch_res
                        .sync_exact(current_scratch_bytes.saturating_add(block_buf.capacity()))?;
                }
            }
        }

        Ok(proved_done)
    }
}

/// Borrowed execution context for
/// [`CompactHashBucketTable::extract_top_k_candidates_with_ctx`].
pub(crate) struct CompactCandidateExtractCtx<'a> {
    /// Worker-partitioned compact record blocks for one owner radix partition.
    pub(crate) part_chunks: &'a [(u32, CompactPartitionBlocks)],
    /// Per-worker dictionary/fallback registries.
    pub(crate) workers: &'a [CompactWorkerRegistry],
    /// Validated count-descending Top-K specification.
    pub(crate) spec: DictTopKSpec,
    /// Optional shared global `K`-th count lower bound across radix partitions.
    pub(crate) global_floor: Option<&'a CompactGlobalCountFloor>,
    /// Optional cooperative cancellation token.
    pub(crate) cancel: Option<&'a CancellationToken>,
    /// Query memory pool.
    pub(crate) pool: &'a Arc<dyn MemoryPool>,
    /// Optional caller-owned Vortex execution context.
    pub(crate) exec_ctx: Option<&'a mut vortex::array::ExecutionCtx>,
    /// Optional test-only render and tie-decoding metrics.
    #[cfg(test)]
    pub(crate) render_metrics: Option<&'a CompactTopKRenderMetrics>,
}

/// Borrowed resources used only when [`CandidateCountState::push_tied`] must
/// compact an oversized partition tie tail under memory-pool pressure.
struct CandidatePressureCtx<'a> {
    /// Per-worker dictionary/fallback registries.
    workers: &'a [CompactWorkerRegistry],
    /// Reusable governed byte buffer for single-block front-coded decoding.
    block_buf: &'a mut Vec<u8>,
    /// Optional Vortex execution context.
    exec_ctx: Option<&'a mut vortex::array::ExecutionCtx>,
    /// Scratch reservation covering `block_buf`.
    scratch_res: &'a mut FusedReservation,
    /// Fixed byte total of non-`block_buf` scratch containers.
    scratch_other_bytes: usize,
    /// Optional test-only render and tie-decoding metrics.
    #[cfg(test)]
    render_metrics: Option<&'a CompactTopKRenderMetrics>,
}

/// Bounded worst-first heap entry pairing owned tie-break key bytes with its
/// lightweight [`CompactTopKCandidate`] during memory-pressure local tie
/// compaction.
struct CompactTieHeapEntry {
    /// Owned key bytes used strictly for `O(log K)` lexical tie comparison.
    key_bytes: Vec<u8>,
    /// Underlying lightweight candidate representative.
    candidate: CompactTopKCandidate,
    /// Secondary key sort direction (`true` = `DESC`, `false` = `ASC`).
    key_descending: bool,
}

impl CompactTieHeapEntry {
    /// Orders entries so the **worst** retained tie candidate compares greatest
    /// and sits at `BinaryHeap::peek`.
    #[inline]
    fn cmp_worst_first(&self, other: &Self) -> Ordering {
        if self.key_descending {
            other.key_bytes.cmp(&self.key_bytes)
        } else {
            self.key_bytes.cmp(&other.key_bytes)
        }
    }
}

impl PartialEq for CompactTieHeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_worst_first(other) == Ordering::Equal
    }
}

impl Eq for CompactTieHeapEntry {}

impl PartialOrd for CompactTieHeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CompactTieHeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_worst_first(other)
    }
}

/// Bounded per-partition count-only Top-K collector retaining all candidates
/// strictly above the partition's `K`-th count (`above`, size `< limit`) plus
/// candidates tied at the partition's `K`-th count (`tied`, strictly bounded
/// to `max(2 * limit, 64)`).
///
/// While `tied.len() < max(2 * limit, 64)` and within the memory pool, tied
/// candidates are carried without string decoding into global count reduction.
/// Once `tied.len()` reaches `max(2 * limit, 64)` (or if the memory pool
/// rejects growth earlier), [`Self::push_tied`] performs bounded `O(log K)`
/// local lexical tie compaction via a worst-first binary heap with every heap,
/// payload, overlap, and scratch allocation pre-admitted on the memory
/// reservation before allocating.
struct CandidateCountState<'a> {
    /// Min-heap of candidates strictly above `floor_count` (or all candidates
    /// before `have_full_k` is reached).
    above: BinaryHeap<ReverseCountCandidate>,
    /// Candidates tied at `floor_count` once `have_full_k == true`.
    tied: Vec<CompactTopKCandidate>,
    /// Pre-admitted backing byte charge for [`Self::above`].
    above_bytes: usize,
    /// Partition-local `K`-th largest count once `have_full_k == true`.
    floor_count: u64,
    /// Whether at least `limit` candidates have been observed in this partition.
    have_full_k: bool,
    /// Maximum winners to retain (`spec.limit`).
    limit: usize,
    /// Secondary key sort direction (`true` = `DESC`, `false` = `ASC`), used
    /// when local `O(log K)` tie compaction triggers at `max(2 * limit, 64)`
    /// or under memory-pool pressure.
    key_descending: bool,
    /// Optional shared global count floor across parallel partitions.
    global_floor: Option<&'a CompactGlobalCountFloor>,
    /// Continuous memory reservation covering [`Self::above`] and [`Self::tied`].
    reservation: &'a mut FusedReservation,
}

impl CandidateCountState<'_> {
    /// Returns the tightest sound lower bound on surviving counts: the maximum
    /// of the partition-local `K`-th count (once full) and the shared global
    /// `K`-th count lower bound.
    #[inline]
    fn effective_floor(&self) -> u64 {
        let local = if self.have_full_k {
            self.floor_count
        } else {
            0
        };
        let global = self.global_floor.map_or(0, CompactGlobalCountFloor::floor);
        local.max(global)
    }

    /// Returns the exact reserved byte total for [`Self::above`] plus
    /// [`Self::tied`].
    #[inline]
    fn total_bytes(&self) -> usize {
        self.above_bytes.saturating_add(
            self.tied
                .capacity()
                .saturating_mul(size_of::<CompactTopKCandidate>()),
        )
    }

    /// Inserts one exact `(count, worker_idx, dict_slot, code)` candidate into
    /// this partition's count-only state.
    ///
    /// Candidates strictly above or below `floor_count` perform zero string
    /// decoding. Candidates tied at `floor_count` are appended to [`Self::tied`]
    /// up to `max(2 * limit, 64)` (when within the memory pool), and otherwise
    /// compacted via bounded `O(log K)` local lexical tie compaction in
    /// `block_buf`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission
    /// fails, or propagates dictionary lookup errors during bounded tie
    /// compaction.
    fn push_candidate(
        &mut self,
        cand: CompactTopKCandidate,
        pressure: &mut CandidatePressureCtx<'_>,
    ) -> DataFusionResult<()> {
        if cand.count < self.effective_floor() {
            return Ok(());
        }

        if !self.have_full_k {
            self.ensure_above_slot()?;
            self.above.push(ReverseCountCandidate(cand));
            if self.above.len() == self.limit {
                self.have_full_k = true;
                self.floor_count = self.above.peek().map_or(0, |e| e.0.count);
                self.drain_floor_from_above()?;
            }
            return Ok(());
        }

        match cand.count.cmp(&self.floor_count) {
            Ordering::Less => Ok(()),
            Ordering::Equal => self.push_tied(cand, pressure),
            Ordering::Greater => {
                self.ensure_above_slot()?;
                self.above.push(ReverseCountCandidate(cand));
                if self.above.len() == self.limit {
                    self.tied.clear();
                    self.floor_count = self.above.peek().map_or(0, |e| e.0.count);
                    self.drain_floor_from_above()?;
                }
                Ok(())
            }
        }
    }

    /// Ensures [`Self::above`] has capacity for one additional entry (bounded
    /// by `limit + 1`), pre-admitting reallocation overlap
    /// (`self.above_bytes + next_above_bytes + tied_bytes`) on
    /// [`Self::reservation`] BEFORE calling `try_reserve_exact`, then settling
    /// back to exact allocated capacity afterward.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission or
    /// fallible allocation fails.
    fn ensure_above_slot(&mut self) -> DataFusionResult<()> {
        if self.above.len() < self.above.capacity() {
            return Ok(());
        }
        let target_cap = self
            .above
            .capacity()
            .saturating_mul(2)
            .max(self.above.len().saturating_add(1))
            .min(self.limit.saturating_add(1));
        let next_above_bytes = target_cap.saturating_mul(size_of::<ReverseCountCandidate>());
        let tied_bytes = self
            .tied
            .capacity()
            .saturating_mul(size_of::<CompactTopKCandidate>());
        self.reservation.sync_exact(
            self.above_bytes
                .saturating_add(next_above_bytes)
                .saturating_add(tied_bytes),
        )?;
        let mut buf = std::mem::take(&mut self.above).into_vec();
        let additional = target_cap.saturating_sub(buf.len());
        if let Err(e) = buf.try_reserve_exact(additional) {
            self.above = BinaryHeap::from(buf);
            let _ = self.reservation.sync_exact(self.total_bytes());
            return Err(DataFusionError::ResourcesExhausted(format!(
                "CompactTopKCandidate above heap allocation failed: {e}"
            )));
        }
        self.above = BinaryHeap::from(buf);
        self.above_bytes = self
            .above
            .capacity()
            .saturating_mul(size_of::<ReverseCountCandidate>());
        self.reservation.sync_exact(self.total_bytes())?;
        Ok(())
    }

    /// Moves all candidates in [`Self::above`] whose count equals
    /// [`Self::floor_count`] into [`Self::tied`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving [`Self::tied`]
    /// fails.
    fn drain_floor_from_above(&mut self) -> DataFusionResult<()> {
        let mut to_move = 0_usize;
        for entry in &self.above {
            if entry.0.count == self.floor_count {
                to_move = to_move.saturating_add(1);
            }
        }
        if to_move == 0 {
            return Ok(());
        }
        let needed_cap = self.tied.len().saturating_add(to_move);
        if needed_cap > self.tied.capacity() {
            let old_tied_bytes = self
                .tied
                .capacity()
                .saturating_mul(size_of::<CompactTopKCandidate>());
            let next_cap = needed_cap.max(self.tied.capacity().saturating_mul(2));
            let next_tied_bytes = next_cap.saturating_mul(size_of::<CompactTopKCandidate>());
            self.reservation.sync_exact(
                self.above_bytes
                    .saturating_add(old_tied_bytes)
                    .saturating_add(next_tied_bytes),
            )?;
            self.tied
                .try_reserve_exact(next_cap - self.tied.len())
                .map_err(|e| {
                    DataFusionError::ResourcesExhausted(format!(
                        "compact tied candidate allocation failed: {e}"
                    ))
                })?;
            self.reservation.sync_exact(self.total_bytes())?;
        }
        while self
            .above
            .peek()
            .is_some_and(|e| e.0.count == self.floor_count)
        {
            if let Some(entry) = self.above.pop() {
                self.tied.push(entry.0);
            }
        }
        Ok(())
    }

    /// Appends one `count == floor_count` candidate into [`Self::tied`],
    /// strictly bounding retained tie state to `max(2 * limit, 64)` (`O(K)`)
    /// by compacting through a governed `O(log K)` worst-first binary heap
    /// whenever the tie tail reaches that bound or the memory pool rejects
    /// growth.
    ///
    /// Every heap, payload, overlap, and scratch allocation is pre-admitted on
    /// [`Self::reservation`] and `pressure.scratch_res` BEFORE allocating; any
    /// refusal returns [`DataFusionError::ResourcesExhausted`] cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission
    /// fails even for bounded local compaction, or propagates lookup errors.
    fn push_tied(
        &mut self,
        cand: CompactTopKCandidate,
        pressure: &mut CandidatePressureCtx<'_>,
    ) -> DataFusionResult<()> {
        let max_tied_len = self.limit.saturating_mul(2).max(64);
        if self.tied.len() < max_tied_len {
            if self.tied.len() < self.tied.capacity() {
                self.tied.push(cand);
                return Ok(());
            }
            let old_cap = self.tied.capacity();
            let next_cap = if old_cap == 0 {
                self.limit.max(16).min(max_tied_len)
            } else {
                old_cap.saturating_mul(2).min(max_tied_len)
            };
            let old_tied_bytes = old_cap.saturating_mul(size_of::<CompactTopKCandidate>());
            let next_tied_bytes = next_cap.saturating_mul(size_of::<CompactTopKCandidate>());
            // Pre-admit reallocation overlap (`old_tied_bytes + next_tied_bytes`)
            // before growing `self.tied`.
            if self
                .reservation
                .sync_exact(
                    self.above_bytes
                        .saturating_add(old_tied_bytes)
                        .saturating_add(next_tied_bytes),
                )
                .is_ok()
            {
                self.tied
                    .try_reserve_exact(next_cap - self.tied.len())
                    .map_err(|e| {
                        DataFusionError::ResourcesExhausted(format!(
                            "compact tied candidate allocation failed: {e}"
                        ))
                    })?;
                self.tied.push(cand);
                self.reservation.sync_exact(self.total_bytes())?;
                return Ok(());
            }
        }

        // Memory pressure fallback: compact `tied` down to at most
        // `limit - above.len()` lexically best candidates using a governed
        // worst-first binary heap (`O(log K)` replacement).
        let needed = self.limit.saturating_sub(self.above.len());
        if needed == 0 {
            self.tied.clear();
            self.tied.shrink_to_fit();
            self.reservation.sync_exact(self.total_bytes())?;
            return Ok(());
        }
        if self.tied.len() <= needed {
            return Err(DataFusionError::ResourcesExhausted(
                "compact tied candidate buffer exceeded memory pool".to_owned(),
            ));
        }

        let old_tied = std::mem::take(&mut self.tied);
        let old_tied_live_bytes = old_tied
            .capacity()
            .saturating_mul(size_of::<CompactTopKCandidate>());
        let heap_cap = needed.saturating_add(1);
        let heap_bytes = heap_cap.saturating_mul(size_of::<CompactTieHeapEntry>());
        let fixed_bytes = self
            .above_bytes
            .saturating_add(old_tied_live_bytes)
            .saturating_add(heap_bytes);
        self.reservation.sync_exact(fixed_bytes)?;
        let mut heap_buf: Vec<CompactTieHeapEntry> = Vec::new();
        heap_buf.try_reserve_exact(heap_cap).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!(
                "compact local tie heap allocation failed: {e}"
            ))
        })?;
        let mut heap: BinaryHeap<CompactTieHeapEntry> = BinaryHeap::from(heap_buf);
        let mut payload_bytes = 0_usize;
        let key_desc = self.key_descending;

        for c in old_tied.iter().copied().chain(std::iter::once(cand)) {
            let mut inline_buf = [0_u8; INLINE_STR_MAX];
            let old_block_cap = pressure.block_buf.capacity();
            let scratch_other = pressure.scratch_other_bytes;
            let bytes = pressure.workers[c.worker_idx as usize].resolve_bytes_into(
                c.dict_slot,
                c.code,
                &mut inline_buf,
                pressure.block_buf,
                pressure.exec_ctx.as_deref_mut(),
                &mut |peak_block_bytes| {
                    pressure
                        .scratch_res
                        .sync_exact(scratch_other.saturating_add(peak_block_bytes))
                },
            )?;
            #[cfg(test)]
            if let Some(m) = pressure.render_metrics {
                m.tie_comparison_decodes
                    .fetch_add(1, AtomicOrdering::Relaxed);
                record_front_coded_restart_metric(pressure.workers, c.worker_idx, c.dict_slot, m);
            }
            let should_insert = if heap.len() < needed {
                true
            } else if let Some(worst) = heap.peek() {
                if key_desc {
                    bytes > worst.key_bytes.as_slice()
                } else {
                    bytes < worst.key_bytes.as_slice()
                }
            } else {
                false
            };
            if should_insert {
                // Pre-admit replacement payload overlap BEFORE allocating `key_bytes`.
                self.reservation.sync_exact(
                    fixed_bytes
                        .saturating_add(payload_bytes)
                        .saturating_add(bytes.len()),
                )?;
                let mut key_bytes = Vec::new();
                key_bytes.try_reserve_exact(bytes.len()).map_err(|e| {
                    DataFusionError::ResourcesExhausted(format!(
                        "compact local tie key allocation failed: {e}"
                    ))
                })?;
                key_bytes.extend_from_slice(bytes);
                let added_cap = key_bytes.capacity();
                if heap.len() == needed
                    && let Some(evicted) = heap.pop()
                {
                    payload_bytes = payload_bytes.saturating_sub(evicted.key_bytes.capacity());
                }
                payload_bytes = payload_bytes.saturating_add(added_cap);
                heap.push(CompactTieHeapEntry {
                    key_bytes,
                    candidate: c,
                    key_descending: key_desc,
                });
                self.reservation
                    .sync_exact(fixed_bytes.saturating_add(payload_bytes))?;
            }
            if pressure.block_buf.capacity() != old_block_cap {
                pressure
                    .scratch_res
                    .sync_exact(scratch_other.saturating_add(pressure.block_buf.capacity()))?;
            }
        }

        // Admit simultaneous overlap of `old_tied`, `heap`, and compacted `self.tied`
        // BEFORE allocating the compacted vector.
        let new_tied_len = heap.len();
        let new_tied_bytes = new_tied_len.saturating_mul(size_of::<CompactTopKCandidate>());
        self.reservation.sync_exact(
            fixed_bytes
                .saturating_add(payload_bytes)
                .saturating_add(new_tied_bytes),
        )?;
        let mut compacted = Vec::new();
        compacted.try_reserve_exact(new_tied_len).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!(
                "compact local tie output allocation failed: {e}"
            ))
        })?;
        for entry in heap {
            compacted.push(entry.candidate);
        }
        drop(old_tied);
        self.tied = compacted;
        self.reservation.sync_exact(self.total_bytes())?;
        Ok(())
    }

    /// Consumes this collector and returns the surviving lightweight
    /// [`CompactTopKCandidate`]s, pruning any entries that fell below
    /// [`CompactGlobalCountFloor`] while this partition ran.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if allocating the output
    /// candidate vector fails.
    fn into_candidates(
        mut self,
        #[cfg(test)] render_metrics: Option<&CompactTopKRenderMetrics>,
    ) -> DataFusionResult<Vec<CompactTopKCandidate>> {
        let g_floor = self.global_floor.map_or(0, CompactGlobalCountFloor::floor);
        if self.have_full_k && self.floor_count < g_floor {
            #[cfg(test)]
            if let Some(m) = render_metrics {
                m.globally_eliminated_candidates
                    .fetch_add(self.tied.len(), AtomicOrdering::Relaxed);
            }
            self.tied.clear();
        }
        let mut out = self.tied;
        let above_len = self.above.len();
        if above_len > 0 {
            let new_len = out.len().saturating_add(above_len);
            if new_len > out.capacity() {
                let old_out_bytes = out
                    .capacity()
                    .saturating_mul(size_of::<CompactTopKCandidate>());
                let next_out_bytes = new_len.saturating_mul(size_of::<CompactTopKCandidate>());
                // Pre-admit reallocation overlap (`old_out_bytes + next_out_bytes`)
                // before growing `out`, then settle to exact capacity afterward.
                self.reservation.sync_exact(
                    self.above_bytes
                        .saturating_add(old_out_bytes)
                        .saturating_add(next_out_bytes),
                )?;
                out.try_reserve_exact(new_len - out.len()).map_err(|e| {
                    DataFusionError::ResourcesExhausted(format!(
                        "compact partition candidate output allocation failed: {e}"
                    ))
                })?;
                self.reservation.sync_exact(
                    self.above_bytes
                        .saturating_add(compact_candidates_allocated_bytes(&out)),
                )?;
            }
            for entry in self.above {
                if entry.0.count >= g_floor {
                    out.push(entry.0);
                } else {
                    #[cfg(test)]
                    if let Some(m) = render_metrics {
                        m.globally_eliminated_candidates
                            .fetch_add(1, AtomicOrdering::Relaxed);
                    }
                }
            }
        }
        Ok(out)
    }
}

/// Borrowed read-only inputs for
/// [`CompactHashBucketTable::extract_candidate_slice`].
struct CompactResolveSliceInput<'a> {
    /// Partition hash-bucket slot table.
    slots: &'a [CompactHashBucket],
    /// Worker-partitioned compact record blocks.
    part_chunks: &'a [(u32, CompactPartitionBlocks)],
    /// Per-worker dictionary/fallback registries.
    workers: &'a [CompactWorkerRegistry],
    /// Optional query cancellation token.
    cancel: Option<&'a CancellationToken>,
}

/// Borrowed mutable Phase B multi-source scratch views split out of
/// [`CompactResolveScratch`] so candidate slices can be borrowed simultaneously.
struct CompactMultiSourceScratch<'a> {
    /// Reusable `hash -> multi_contribs index` lookup table.
    multi_map: &'a mut HashMap<u64, usize>,
    /// Reusable per-candidate contribution lists.
    multi_contribs: &'a mut Vec<Vec<(u32, u32, u32, u64)>>,
    /// Incremental byte capacity sum across inner vectors of [`Self::multi_contribs`].
    multi_contrib_cap_bytes: &'a mut usize,
    /// Reusable governed byte buffer for deferred single-block front-coded
    /// dictionary resolution.
    block_buf: &'a mut Vec<u8>,
    /// Optional Vortex execution context for deferred single-block decoding.
    exec_ctx: Option<&'a mut vortex::array::ExecutionCtx>,
    /// Fixed byte total of non-Phase-B scratch containers held during the slice.
    base_scratch_bytes: usize,
    /// Continuous memory reservation covering all scratch containers.
    scratch_res: &'a mut FusedReservation,
}
