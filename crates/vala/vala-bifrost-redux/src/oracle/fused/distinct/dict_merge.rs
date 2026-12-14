use super::{
    AggregateOutputMode, Arc, BYTE_HASHER_SEED, ByteArena, CancellationToken, DataFusionError,
    DataFusionResult, DedupContext, DictBoundedTopKHeap, DictCodeRef, DictComparisonScratch,
    DictDedupScratch, DictDistinctPair, DictDistinctPartitionChunks, DictFoldScratch,
    DictLocalGroupCounts, DictLocalGroupValues, DictMergedGroup, DictOwnerFoldConfig, DictRegistry,
    DictRiderChunk, DistinctExecutionMetrics, DistinctOwnerFilter, DistinctScalar,
    DistinctTopKSpec, DistinctValue, FlatTagTable, GroupReservations, IngestReservationPool,
    LocalByteHasher, MemoryPool, MergePhaseGrant, MergeQueue, OwnerAssignment, OwnerFoldConfig,
    OwnerRegionShare, PairScratch, PartitionPlan, PayloadStats, RiderKind, RiderState,
    ScheduledMergePlan, SizedPartitionWork, SubSplitFilter, TrackedReservation,
    accumulate_vec_realloc_peak, acquire_scheduled_merge_plan, assign_partitions_descending,
    dedup_dict_partition_counts_reusing, dict_merged_groups_bytes, estimate_dict_pair_region_bytes,
    estimate_flat_tag_table_bytes, extend_dict_groups, flat_tag_table_next_growth_peak,
    fold_dict_owner_region_subsplit, max_fitting_owner_entries, push_admitted_vec_with,
    release_rider_list, run_assigned_merge_workers_sync, schedule_vec, table_hash,
};
#[cfg(test)]
use super::{
    DICT_EMITTED_GROUP_BATCHES, DICT_MERGE_TABLE_FOLD_LOOKUPS, ORDINARY_FOLDS,
    OWNER_TABLE_GROWTH_EVENTS, SCRATCH_BUILDS,
};
#[cfg(any(test, feature = "test-support"))]
use super::{GroupedMergeDiagnostics, Ordering};

/// Initial slot floor for lazy-growing reusable dictionary merge tables when
/// pair count exceeds likely group cardinality.
const DICT_OWNER_TABLE_INIT_CAP: usize = 4_096;

/// Partition-local merge table combining [`DictRiderChunk`]s and deduplicated
/// distinct counts/values for [`DictCodeRef`] group keys.
pub(super) struct DictMergeTable {
    /// Active group prefix during bounded source replay.
    prefix: Option<SubSplitFilter>,
    /// Maximum distinct groups admitted for the active partition leaf before
    /// triggering 8-way prefix refinement.
    max_groups: usize,
    /// A new group would exceed this prefix's admitted capacity.
    overflowed: bool,
    /// Open-addressed hash table mapping `group_hash -> dense slot`.
    table: FlatTagTable<u32>,
    /// Unique dictionary group keys in this partition.
    keys: Vec<DictCodeRef>,
    /// Cached 64-bit group hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Flat row-major merged ordinary rider states (`keys.len() * num_riders`).
    riders: Vec<RiderState>,
    /// Flat row-major accumulated distinct counts (`keys.len() * num_distincts`).
    distinct_counts: Vec<u64>,
    /// Flat row-major accumulated distinct values (`keys.len() * num_distincts`),
    /// populated only in `Partial` mode.
    distinct_values: Vec<Vec<DistinctScalar>>,
    /// Number of distinct columns.
    num_distincts: usize,
    /// Number of ordinary riders.
    num_riders: usize,
    /// Whether `distinct_values` is populated (`Partial` mode).
    collect_values: bool,
    /// Running total of heap bytes inside inner `distinct_values` vectors and
    /// their [`DistinctScalar`] payloads, keeping [`Self::allocated_bytes`]
    /// `O(1)`.
    distinct_val_bytes: usize,
    /// Reusable left/right front-coded comparison scratch owned by this table.
    cmp_scratch: DictComparisonScratch,
    /// Number of governed reservation growth calls triggered during
    /// [`Self::try_probe_or_insert`] (tests only; verifies logarithmic growth).
    #[cfg(test)]
    pub(super) reservation_grows: usize,
    /// Number of actual group-table lookup invocations executed via
    /// [`Self::try_probe_or_insert`] (tests only).
    #[cfg(test)]
    group_table_lookups: usize,
    /// Unique pairs inserted during the currently active prefix (tests only;
    /// published only when the prefix completes without overflowing).
    #[cfg(test)]
    prefix_unique_pairs: usize,
    /// Number of times retained [`FlatTagTable`] control storage was actually
    /// cleared on a non-empty table (tests only).
    #[cfg(test)]
    control_clears: usize,
}

impl DictMergeTable {
    /// Counts the table and simultaneous output copies needed to drain a complete leaf.
    fn working_bytes(n: usize, riders: usize, distincts: usize, partial: bool) -> usize {
        Self::estimate_capacity_bytes(n, riders, distincts, partial)
            .saturating_add(n.saturating_mul(Self::output_width(riders, distincts, partial)))
    }

    /// Includes the group spine and copied flat vectors. Scalar payloads move by ownership.
    fn output_width(riders: usize, distincts: usize, partial: bool) -> usize {
        size_of::<DictMergedGroup>()
            .saturating_add(riders.saturating_mul(size_of::<RiderState>()))
            .saturating_add(distincts.saturating_mul(size_of::<u64>()))
            .saturating_add(if partial {
                distincts.saturating_mul(size_of::<Vec<DistinctScalar>>())
            } else {
                0
            })
    }

    /// Returns `true` when this table's column layout matches the requested
    /// rider count, distinct count, and `Partial` value-collection mode.
    #[inline]
    #[must_use]
    const fn matches_layout(
        &self,
        num_riders: usize,
        num_distincts: usize,
        collect_values: bool,
    ) -> bool {
        self.num_riders == num_riders
            && self.num_distincts == num_distincts
            && self.collect_values == collect_values
    }

    /// Sets the maximum groups admitted per leaf for the active partition.
    #[inline]
    fn set_max_groups(&mut self, max_groups: usize) {
        self.max_groups = max_groups.max(1);
    }

    /// Resets a completed or overflowing leaf while retaining its admitted
    /// allocations, skipping control-byte clears when the table is already
    /// empty.
    fn clear(&mut self) {
        self.overflowed = false;
        #[cfg(test)]
        {
            self.prefix_unique_pairs = 0;
        }
        if self.keys.is_empty() {
            debug_assert!(self.table.is_empty());
            self.distinct_val_bytes = 0;
            return;
        }
        #[cfg(test)]
        {
            self.control_clears = self.control_clears.saturating_add(1);
        }
        self.table.clear();
        self.keys.clear();
        self.hashes.clear();
        self.riders.clear();
        self.distinct_counts.clear();
        self.distinct_values.clear();
        self.distinct_val_bytes = 0;
    }

    /// Returns the number of times retained control storage was actually
    /// cleared on a non-empty table (tests only).
    #[cfg(test)]
    #[must_use]
    pub(super) const fn control_clears(&self) -> usize {
        self.control_clears
    }

    /// Returns the number of distinct groups currently stored in this table.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(super) fn len(&self) -> usize {
        self.keys.len()
    }

    /// Accepts duplicates at capacity and reports a new group for subdivision before growth.
    ///
    /// # Errors
    ///
    /// Returns an admission error if inserting a group exceeds the reservation,
    /// or propagates front-coded resolution errors.
    ///
    /// # Panics
    ///
    /// Panics if the group index exceeds the table's u32 representation.
    fn try_leaf_slot(
        &mut self,
        key: DictCodeRef,
        hash: u64,
        riders: &[RiderKind],
        dicts: &DictRegistry,
        (tracked, base_bytes): (&mut TrackedReservation, usize),
    ) -> DataFusionResult<Option<usize>> {
        if self.prefix.is_some() && self.keys.len() >= self.max_groups {
            let keys_ref = &self.keys;
            let hashes_ref = &self.hashes;
            let cmp_scratch = &mut self.cmp_scratch;
            let mut eq_err: Option<DataFusionError> = None;
            let slot = self.table.find(table_hash(hash), |&idx| {
                if eq_err.is_some() {
                    return false;
                }
                let s = idx as usize;
                if hashes_ref[s] != hash {
                    return false;
                }
                match dicts.try_eq_ref(keys_ref[s], key, cmp_scratch) {
                    Ok(equal) => equal,
                    Err(err) => {
                        eq_err = Some(err);
                        false
                    }
                }
            });
            if let Some(err) = eq_err {
                return Err(err);
            }
            self.overflowed |= slot.is_none();
            return Ok(slot.map(|&idx| idx as usize));
        }
        match self.try_probe_or_insert(key, hash, riders, dicts, tracked, base_bytes) {
            Ok(slot) => Ok(Some(slot)),
            Err(DataFusionError::ResourcesExhausted(_))
                if !self.keys.is_empty() && self.prefix.is_some_and(SubSplitFilter::can_refine) =>
            {
                #[cfg(test)]
                {
                    self.group_table_lookups = self.group_table_lookups.saturating_sub(1);
                }
                self.overflowed = true;
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    /// Estimates heap bytes required by [`Self::with_capacity`].
    pub(super) fn estimate_capacity_bytes(
        init_cap: usize,
        num_riders: usize,
        num_distincts: usize,
        collect_values: bool,
    ) -> usize {
        let table_est = estimate_flat_tag_table_bytes(init_cap);
        let key_bytes = init_cap.saturating_mul(size_of::<DictCodeRef>());
        let hash_bytes = init_cap.saturating_mul(size_of::<u64>());
        let rider_bytes = init_cap
            .saturating_mul(num_riders)
            .saturating_mul(size_of::<RiderState>());
        let distinct_count_bytes = init_cap
            .saturating_mul(num_distincts)
            .saturating_mul(size_of::<u64>());
        let distinct_val_bytes = if collect_values {
            init_cap
                .saturating_mul(num_distincts)
                .saturating_mul(size_of::<Vec<DistinctScalar>>())
        } else {
            0
        };
        table_est
            .saturating_add(key_bytes)
            .saturating_add(hash_bytes)
            .saturating_add(rider_bytes)
            .saturating_add(distinct_count_bytes)
            .saturating_add(distinct_val_bytes)
    }

    /// Creates a [`DictMergeTable`] pre-sized for `init_cap` groups with flat
    /// row-major rider and distinct-count storage.
    pub(super) fn with_capacity(
        init_cap: usize,
        num_riders: usize,
        num_distincts: usize,
        collect_values: bool,
    ) -> Self {
        Self {
            prefix: None,
            max_groups: init_cap.max(1),
            overflowed: false,
            table: FlatTagTable::with_capacity(init_cap),
            keys: Vec::with_capacity(init_cap),
            hashes: Vec::with_capacity(init_cap),
            riders: Vec::with_capacity(init_cap.saturating_mul(num_riders)),
            distinct_counts: Vec::with_capacity(init_cap.saturating_mul(num_distincts)),
            distinct_values: if collect_values {
                Vec::with_capacity(init_cap.saturating_mul(num_distincts))
            } else {
                Vec::new()
            },
            num_distincts,
            num_riders,
            collect_values,
            distinct_val_bytes: 0,
            cmp_scratch: DictComparisonScratch::new(),
            #[cfg(test)]
            reservation_grows: 0,
            #[cfg(test)]
            group_table_lookups: 0,
            #[cfg(test)]
            prefix_unique_pairs: 0,
            #[cfg(test)]
            control_clears: 0,
        }
    }

    /// Returns the total number of actual [`DictMergeTable`] group-table
    /// lookups recorded on this table (tests only).
    #[cfg(test)]
    #[must_use]
    const fn group_table_lookups(&self) -> usize {
        self.group_table_lookups
    }

    /// Returns heap bytes currently retained by this merge table in `O(1)`.
    #[inline]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(
                self.keys
                    .capacity()
                    .saturating_mul(size_of::<DictCodeRef>()),
            )
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(
                self.riders
                    .capacity()
                    .saturating_mul(size_of::<RiderState>()),
            )
            .saturating_add(
                self.distinct_counts
                    .capacity()
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(
                self.distinct_values
                    .capacity()
                    .saturating_mul(size_of::<Vec<DistinctScalar>>()),
            )
            .saturating_add(self.distinct_val_bytes)
    }

    /// Estimates the exact transient peak bytes above [`Self::allocated_bytes`]
    /// if inserting one new group triggers [`FlatTagTable`] growth or
    /// sequential geometric resizing of any flat storage vector, capturing
    /// simultaneous `old + next` buffer overlap while each container
    /// reallocates. Returns `0` on the steady-state fast path when spare
    /// capacity exists.
    #[inline]
    pub(super) fn next_insert_peak_growth_bytes(&self) -> usize {
        let mut running_net = 0usize;
        let mut peak_delta = 0usize;
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        if table_peak > 0 {
            let old_table = self.table.allocation_size();
            peak_delta = table_peak;
            running_net = table_peak.saturating_sub(old_table);
        }
        accumulate_vec_realloc_peak(&self.keys, 1, &mut running_net, &mut peak_delta);
        accumulate_vec_realloc_peak(&self.hashes, 1, &mut running_net, &mut peak_delta);
        accumulate_vec_realloc_peak(
            &self.riders,
            self.num_riders,
            &mut running_net,
            &mut peak_delta,
        );
        accumulate_vec_realloc_peak(
            &self.distinct_counts,
            self.num_distincts,
            &mut running_net,
            &mut peak_delta,
        );
        if self.collect_values {
            accumulate_vec_realloc_peak(
                &self.distinct_values,
                self.num_distincts,
                &mut running_net,
                &mut peak_delta,
            );
        }
        peak_delta
    }

    /// Probes or inserts `(key, hash)`, pre-admitting any table/vector growth
    /// only when a geometric resize is actually required.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in a single partition exceeds
    /// `u32::MAX`.
    #[inline]
    pub(super) fn try_probe_or_insert(
        &mut self,
        key: DictCodeRef,
        hash: u64,
        rider_kinds: &[RiderKind],
        dicts: &DictRegistry,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<usize> {
        #[cfg(test)]
        {
            self.group_table_lookups = self.group_table_lookups.saturating_add(1);
        }
        let th = table_hash(hash);
        let keys_ref = &self.keys;
        let hashes_ref = &self.hashes;
        let cmp_scratch = &mut self.cmp_scratch;
        let mut eq_err: Option<DataFusionError> = None;
        let found = self.table.find(th, |&idx| {
            if eq_err.is_some() {
                return false;
            }
            let s = idx as usize;
            if hashes_ref[s] != hash {
                return false;
            }
            match dicts.try_eq_ref(keys_ref[s], key, cmp_scratch) {
                Ok(equal) => equal,
                Err(err) => {
                    eq_err = Some(err);
                    false
                }
            }
        });
        if let Some(err) = eq_err {
            return Err(err);
        }
        if let Some(&slot_u32) = found {
            return Ok(slot_u32 as usize);
        }
        let total_peak = self.next_insert_peak_growth_bytes();
        if total_peak > 0 {
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(total_peak),
            )?;
            #[cfg(test)]
            {
                self.reservation_grows = self.reservation_grows.saturating_add(1);
            }
        }
        let next_idx = u32::try_from(self.keys.len()).expect("merge group count fits in u32");
        let hashes_ref = &self.hashes;
        let _ = self.table.get_or_insert_with(
            th,
            |_| false,
            |&s| table_hash(hashes_ref[s as usize]),
            || next_idx,
        );
        let slot = next_idx as usize;
        self.keys.push(key);
        self.hashes.push(hash);
        if total_peak > 0 {
            if !rider_kinds.is_empty() {
                self.riders.reserve(rider_kinds.len());
            }
            if self.num_distincts > 0 {
                self.distinct_counts.reserve(self.num_distincts);
            }
        }
        for k in rider_kinds {
            self.riders.push(RiderState::for_kind(k));
        }
        self.distinct_counts
            .resize(self.distinct_counts.len() + self.num_distincts, 0);
        if self.collect_values && self.num_distincts > 0 {
            if total_peak > 0 {
                self.distinct_values.reserve(self.num_distincts);
            }
            for _ in 0..self.num_distincts {
                self.distinct_values.push(Vec::new());
            }
        }
        if total_peak > 0 {
            tracked.sync_exact(base_bytes.saturating_add(self.allocated_bytes()))?;
        }
        Ok(slot)
    }

    /// Merges riders matching the active prefix and stops at the first group overflow.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on cancellation.
    fn merge_rider_chunk(
        &mut self,
        chunk: &DictRiderChunk,
        rider_kinds: &[RiderKind],
        dicts: &DictRegistry,
        tracked: &mut TrackedReservation,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let num_riders = self.num_riders;
        for i in 0..chunk.len() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if self
                .prefix
                .is_some_and(|prefix| !prefix.matches(chunk.hashes[i]))
            {
                continue;
            }
            let Some(slot) = self.try_leaf_slot(
                chunk.keys[i],
                chunk.hashes[i],
                rider_kinds,
                dicts,
                (tracked, 0),
            )?
            else {
                break;
            };
            let dst_base = slot * num_riders;
            let src_base = i * chunk.num_riders;
            for ri in 0..num_riders {
                self.riders[dst_base + ri].merge_from(&chunk.riders[src_base + ri]);
            }
        }
        Ok(())
    }

    /// Adds `delta` to group `slot`'s distinct count for `distinct_idx`.
    #[inline]
    pub(super) fn add_distinct_count(&mut self, slot: usize, distinct_idx: usize, delta: u64) {
        let idx = slot * self.num_distincts + distinct_idx;
        self.distinct_counts[idx] = self.distinct_counts[idx].saturating_add(delta);
    }

    /// Appends one unique [`DistinctScalar`] whose owned heap payload is
    /// already charged inside `pending_payload_bytes` on `tracked`,
    /// pre-admitting only destination vector reallocation peak and transferring
    /// payload ownership into `self.distinct_val_bytes` without transient
    /// double-charging.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    fn try_add_distinct_value_precharged(
        &mut self,
        slot: usize,
        distinct_idx: usize,
        scalar: DistinctScalar,
        tracked: &mut TrackedReservation,
        pending_payload_bytes: &mut usize,
    ) -> DataFusionResult<()> {
        let idx = slot * self.num_distincts + distinct_idx;
        let payload_bytes = scalar.extra_heap_bytes();
        let base = (*pending_payload_bytes)
            .saturating_add(self.allocated_bytes() - self.distinct_val_bytes);
        push_admitted_vec_with(
            &mut self.distinct_values[idx],
            0,
            &mut self.distinct_val_bytes,
            base,
            tracked,
            || scalar,
        )?;
        *pending_payload_bytes = pending_payload_bytes.saturating_sub(payload_bytes);
        self.distinct_val_bytes = self.distinct_val_bytes.saturating_add(payload_bytes);
        self.distinct_counts[idx] = self.distinct_counts[idx].saturating_add(1);
        Ok(())
    }
}

/// Compact 16-byte Top-K candidate for count-only, single-DISTINCT dictionary
/// or composite leaves, avoiding per-group `Vec<u64>` / `Vec<RiderState>`
/// allocations for losing groups.
#[derive(Clone, Copy, Debug)]
pub(super) struct CompositeCountWinner {
    /// Retained dictionary or composite group identity handle.
    pub(super) key: DictCodeRef,
    /// Exact folded `COUNT(DISTINCT)` value for this group.
    pub(super) count: u64,
}

/// Fallibly compares two [`CompositeCountWinner`] candidates in desired SQL
/// output order (`Less` means `a` ranks better than `b`).
///
/// # Errors
///
/// Returns [`DataFusionError`] if lazy front-coded resolution fails or exceeds
/// the query memory pool.
#[inline]
fn try_cmp_composite_count_winner(
    a: CompositeCountWinner,
    b: CompositeCountWinner,
    spec: DistinctTopKSpec,
    dicts: &DictRegistry,
    scratch: &mut DictComparisonScratch,
) -> DataFusionResult<std::cmp::Ordering> {
    let primary = {
        let ord = a.count.cmp(&b.count);
        if spec.descending { ord.reverse() } else { ord }
    };
    if primary != std::cmp::Ordering::Equal {
        return Ok(primary);
    }
    let (key_desc, key_nulls_first) = spec.key_tie_break.unwrap_or((false, false));
    dicts.try_cmp_ref(a.key, b.key, key_desc, key_nulls_first, scratch)
}

/// Bounded max-heap of [`CompositeCountWinner`]s (worst retained winner at
/// index `0`) that caps initial pre-admission at [`Self::INITIAL_PREALLOC_CAP`]
/// (zero allocations during candidate offers when `limit + offset <=
/// INITIAL_PREALLOC_CAP`), grows lazily with pre-admission before reallocation,
/// and propagates fallible front-coded tie-break errors.
pub(super) struct CompositeCountTopKHeap<'a> {
    /// Bounded binary max-heap (`len <= keep`).
    heap: Vec<CompositeCountWinner>,
    /// Maximum winners retained (`limit + offset`).
    keep: usize,
    /// Active Top-K specification.
    spec: DistinctTopKSpec,
    /// Shared dictionary registry for equal-count tie-breaks.
    dicts: &'a DictRegistry,
    /// Reusable left/right front-coded comparison scratch.
    scratch: DictComparisonScratch,
    /// Optional query-local counter incremented once per materialized winner
    /// `distinct_counts` vector inside [`Self::try_into_final_groups`].
    #[cfg(test)]
    winner_vectors_materialized: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

impl<'a> CompositeCountTopKHeap<'a> {
    /// Maximum initial winner slots pre-admitted before growing lazily toward
    /// `limit + offset`, matching `StreamingTopK::INITIAL_HEAP_PREALLOC_CAP`.
    pub(super) const INITIAL_PREALLOC_CAP: usize = 1_024;

    /// Pre-admits and allocates up to `(limit + offset).min(INITIAL_PREALLOC_CAP)`
    /// compact winner slots for this [`CompositeCountTopKHeap`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the initial
    /// heap exceeds `res`.
    pub(super) fn try_new(
        spec: DistinctTopKSpec,
        dicts: &'a DictRegistry,
        res: &mut TrackedReservation,
    ) -> DataFusionResult<Self> {
        Self::try_new_with_cap(spec, dicts, Self::INITIAL_PREALLOC_CAP, res)
    }

    /// Pre-admits and allocates up to
    /// `(limit + offset).min(INITIAL_PREALLOC_CAP).min(cap_hint)` compact
    /// winner slots so small partitions never over-allocate against a tightly
    /// sized merge phase grant.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the initial
    /// heap exceeds `res`.
    pub(super) fn try_new_with_cap(
        spec: DistinctTopKSpec,
        dicts: &'a DictRegistry,
        cap_hint: usize,
        res: &mut TrackedReservation,
    ) -> DataFusionResult<Self> {
        let keep = spec.limit.saturating_add(spec.offset);
        let init_cap = keep.min(Self::INITIAL_PREALLOC_CAP).min(cap_hint);
        let bytes = init_cap
            .checked_mul(size_of::<CompositeCountWinner>())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted("winner heap size overflow".into())
            })?;
        if bytes > 0 {
            res.try_grow_to(bytes)?;
        }
        Ok(Self {
            heap: Vec::with_capacity(init_cap),
            keep,
            spec,
            dicts,
            scratch: DictComparisonScratch::new(),
            #[cfg(test)]
            winner_vectors_materialized: None,
        })
    }

    /// Pre-admits the transient reallocation peak (`old + new`) and grows the
    /// winner buffer geometrically up to `self.keep`, syncing `res` to the
    /// retained capacity afterwards.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on arithmetic overflow,
    /// memory-pool refusal, or allocator failure before mutating heap elements.
    fn try_grow_heap(&mut self, res: &mut TrackedReservation) -> DataFusionResult<()> {
        let cur_cap = self.heap.capacity();
        let next_cap = cur_cap.saturating_mul(2).max(16).min(self.keep);
        let add = next_cap.saturating_sub(self.heap.len());
        let cur_bytes = cur_cap
            .checked_mul(size_of::<CompositeCountWinner>())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted("winner heap size overflow".to_owned())
            })?;
        let next_bytes = next_cap
            .checked_mul(size_of::<CompositeCountWinner>())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted("winner heap size overflow".to_owned())
            })?;
        let peak_bytes = cur_bytes.checked_add(next_bytes).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("winner heap growth overflow".to_owned())
        })?;
        res.try_grow_to(peak_bytes)?;
        if self.heap.try_reserve_exact(add).is_err() {
            let _ = res.sync_exact(cur_bytes);
            return Err(DataFusionError::ResourcesExhausted(
                "winner heap allocation failed".to_owned(),
            ));
        }
        let actual_bytes = self
            .heap
            .capacity()
            .checked_mul(size_of::<CompositeCountWinner>())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted("winner heap size overflow".to_owned())
            })?;
        res.sync_exact(actual_bytes)?;
        Ok(())
    }

    /// Attaches a query-local counter incremented at the exact winner-vector
    /// materialization site inside [`Self::try_into_final_groups`].
    #[cfg(test)]
    pub(super) fn with_materialization_counter(
        mut self,
        counter: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        self.winner_vectors_materialized = Some(counter);
        self
    }

    /// Returns the number of currently retained winners.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    pub(super) fn len(&self) -> usize {
        self.heap.len()
    }

    /// Offers one compact candidate, pre-admitting lazy growth only when the
    /// heap is below `keep` and has reached its current capacity.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if lazy heap growth
    /// exceeds `res`, or propagates front-coded resolution errors on
    /// equal-count tie-breaks.
    #[inline]
    pub(super) fn try_offer(
        &mut self,
        cand: CompositeCountWinner,
        res: &mut TrackedReservation,
    ) -> DataFusionResult<()> {
        if self.keep == 0 {
            return Ok(());
        }
        if self.heap.len() < self.keep {
            if self.heap.len() == self.heap.capacity() {
                self.try_grow_heap(res)?;
            }
            let mut idx = self.heap.len();
            self.heap.push(cand);
            while idx > 0 {
                let parent = (idx - 1) / 2;
                if try_cmp_composite_count_winner(
                    self.heap[idx],
                    self.heap[parent],
                    self.spec,
                    self.dicts,
                    &mut self.scratch,
                )? == std::cmp::Ordering::Greater
                {
                    self.heap.swap(idx, parent);
                    idx = parent;
                } else {
                    break;
                }
            }
            return Ok(());
        }
        if try_cmp_composite_count_winner(
            cand,
            self.heap[0],
            self.spec,
            self.dicts,
            &mut self.scratch,
        )? == std::cmp::Ordering::Less
        {
            self.heap[0] = cand;
            let len = self.heap.len();
            self.try_sift_down(0, len)?;
        }
        Ok(())
    }

    /// Restores the max-heap invariant starting at `idx` within `len`.
    ///
    /// # Errors
    ///
    /// Propagates lazy front-coded dictionary resolution errors from winner
    /// comparisons.
    #[inline]
    fn try_sift_down(&mut self, mut idx: usize, len: usize) -> DataFusionResult<()> {
        loop {
            let left = 2 * idx + 1;
            if left >= len {
                break;
            }
            let right = left + 1;
            let mut worst = left;
            if right < len
                && try_cmp_composite_count_winner(
                    self.heap[right],
                    self.heap[left],
                    self.spec,
                    self.dicts,
                    &mut self.scratch,
                )? == std::cmp::Ordering::Greater
            {
                worst = right;
            }
            if try_cmp_composite_count_winner(
                self.heap[worst],
                self.heap[idx],
                self.spec,
                self.dicts,
                &mut self.scratch,
            )? == std::cmp::Ordering::Greater
            {
                self.heap.swap(idx, worst);
                idx = worst;
            } else {
                break;
            }
        }
        Ok(())
    }

    /// Sorts `self.heap` in-place into best-first SQL order via fallible
    /// heap-sort (zero extra allocation), polling `cancel` every 4,096 steps.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered, or
    /// propagates lazy front-coded dictionary resolution errors from sifting.
    fn try_sort_in_place(&mut self, cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
        let mut end = self.heap.len();
        let mut steps = 0usize;
        while end > 1 {
            if steps.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            steps = steps.wrapping_add(1);
            end -= 1;
            self.heap.swap(0, end);
            self.try_sift_down(0, end)?;
        }
        Ok(())
    }

    /// Consumes the heap and returns retained winners in best-first order.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// front-coded tie-break resolution errors.
    fn try_into_sorted_winners(
        mut self,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Vec<CompositeCountWinner>> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        self.try_sort_in_place(cancel)?;
        Ok(self.heap)
    }

    /// Pre-admits the `retained + output` peak, sorts the retained winners
    /// fallibly, materializes ONLY the `<= limit` surviving [`DictMergedGroup`]s,
    /// retains the heap charge until its backing is dropped, and reconciles
    /// `reservation` to `dict_merged_groups_bytes(&groups)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on overflow or OOM,
    /// [`DataFusionError::Execution`] on cancellation, or propagates
    /// front-coded tie-break resolution errors.
    pub(super) fn try_into_final_groups(
        mut self,
        reservation: &mut TrackedReservation,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Vec<DictMergedGroup>> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let count = self
            .heap
            .len()
            .saturating_sub(self.spec.offset)
            .min(self.spec.limit);
        let retained = self
            .heap
            .capacity()
            .checked_mul(size_of::<CompositeCountWinner>())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted("winner heap size overflow".to_owned())
            })?;
        let output = count
            .checked_mul(size_of::<DictMergedGroup>() + size_of::<u64>())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted("winner output size overflow".to_owned())
            })?;
        let peak = retained.checked_add(output).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("winner conversion peak overflow".to_owned())
        })?;
        reservation.try_grow_to(peak)?;

        self.try_sort_in_place(cancel)?;
        let mut groups = Vec::with_capacity(count);
        for (i, w) in self
            .heap
            .iter()
            .skip(self.spec.offset)
            .take(self.spec.limit)
            .enumerate()
        {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            #[cfg(test)]
            if let Some(counter) = self.winner_vectors_materialized.as_ref() {
                counter.fetch_add(1, Ordering::Relaxed);
            }
            groups.push(DictMergedGroup {
                key: w.key,
                distinct_counts: vec![w.count],
                distinct_values: Vec::new(),
                riders: Vec::new(),
            });
        }
        drop(self);
        reservation.sync_exact(dict_merged_groups_bytes(&groups))?;
        Ok(groups)
    }
}

/// Sink for completed prefixes in [`merge_dict_partition`].
enum DictPartitionSink<'a> {
    /// Full [`DictMergedGroup`] drain (riders, Partial, multi-distinct, or unordered).
    Groups(&'a mut dyn FnMut(Vec<DictMergedGroup>) -> DataFusionResult<()>),
    /// Allocation-free compact count visitor for count-only single-DISTINCT Top-K.
    CompactCounts(&'a mut dyn FnMut(CompositeCountWinner) -> DataFusionResult<()>),
}

impl DictMergeTable {
    /// Visits every completed count-only, single-DISTINCT group directly from
    /// table slots without constructing per-group vectors, polling `cancel`
    /// every 4,096 slots.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates any
    /// error returned by `visit`.
    fn visit_composite_counts(
        &self,
        cancel: Option<&CancellationToken>,
        mut visit: impl FnMut(CompositeCountWinner) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        debug_assert_eq!(self.num_distincts, 1);
        debug_assert_eq!(self.num_riders, 0);
        debug_assert!(!self.collect_values);
        for slot in 0..self.keys.len() {
            if slot.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            visit(CompositeCountWinner {
                key: self.keys[slot],
                count: self.distinct_counts[slot],
            })?;
        }
        Ok(())
    }
}

impl DictMergeTable {
    /// Drains all merged groups from this table into a `Vec<DictMergedGroup>`,
    /// pre-admitting output container and per-group slice allocations before
    /// copying. Retains the cleared table for the next group prefix.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on cancellation.
    pub(super) fn try_drain_groups(
        &mut self,
        tracked: &mut TrackedReservation,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Vec<DictMergedGroup>> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let n = self.keys.len();
        let num_riders = self.num_riders;
        let num_distincts = self.num_distincts;
        let per_group_copy = Self::output_width(num_riders, num_distincts, self.collect_values);
        let drain_peak = n.saturating_mul(per_group_copy);
        if drain_peak > 0 {
            tracked.try_grow_to(self.allocated_bytes().saturating_add(drain_peak))?;
        }
        let mut out = Vec::with_capacity(n);
        for slot in 0..n {
            if slot.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let r_start = slot * num_riders;
            let riders = self.riders[r_start..r_start + num_riders].to_vec();
            let d_start = slot * num_distincts;
            let distinct_counts = self.distinct_counts[d_start..d_start + num_distincts].to_vec();
            let distinct_values = if self.collect_values {
                self.distinct_values[d_start..d_start + num_distincts]
                    .iter_mut()
                    .map(std::mem::take)
                    .collect()
            } else {
                Vec::new()
            };
            out.push(DictMergedGroup {
                key: self.keys[slot],
                distinct_counts,
                distinct_values,
                riders,
            });
        }
        self.clear();
        Ok(out)
    }
    /// Derives the active [`DistinctOwnerFilter`] from this table's bounded
    /// group prefix and `plan`.
    #[inline]
    fn owner_filter(&self, plan: PartitionPlan) -> DistinctOwnerFilter {
        match self.prefix {
            Some(prefix) if prefix.bits > 0 => {
                DistinctOwnerFilter::with_group_and_root_pair(prefix, plan.radix_shift())
            }
            _ => DistinctOwnerFilter::root(plan.radix_shift()),
        }
    }

    /// Folds deduplicated count deltas for distinct lane `d_idx` into `self`
    /// when `self.collect_values` is `false`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
    /// [`DataFusionError::Execution`] on cancellation, or propagates
    /// front-coded dictionary resolution errors.
    fn fold_distinct_counts<V: DistinctValue>(
        &mut self,
        chunks: &[Vec<DictDistinctPair<V>>],
        (scratch, local_counts): (
            &mut PairScratch<DictDedupScratch<V>>,
            &mut Option<(DictLocalGroupCounts, TrackedReservation)>,
        ),
        d_idx: usize,
        merge_ctx: &DictMergeContext<'_>,
        ctx: &DedupContext<'_>,
        table_tracked: &mut TrackedReservation,
    ) -> DataFusionResult<()> {
        let filter = self.owner_filter(ctx.partition_plan);
        let inserted = dedup_dict_partition_counts_reusing(
            chunks,
            filter,
            (scratch, local_counts),
            merge_ctx.dicts,
            ctx,
            |gk, gh, delta| {
                let Some(slot) = self.try_leaf_slot(
                    gk,
                    gh,
                    merge_ctx.rider_kinds,
                    merge_ctx.dicts,
                    (table_tracked, 0),
                )?
                else {
                    return Ok(());
                };
                self.add_distinct_count(slot, d_idx, delta);
                #[cfg(test)]
                DICT_EMITTED_GROUP_BATCHES.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        )?;
        #[cfg(test)]
        {
            self.prefix_unique_pairs = self.prefix_unique_pairs.saturating_add(inserted);
        }
        #[cfg(not(test))]
        let _ = inserted;
        Ok(())
    }

    /// Materializes one deduplicated leaf of `Partial` values into
    /// `leaf_values` with owned scalar heap payloads charged directly on
    /// `table_tracked`, then emits each group into `self` with zero transient
    /// payload double-charging and guaranteed reservation cleanup on error or
    /// leaf overflow.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
    /// [`DataFusionError::Execution`] on cancellation, or propagates
    /// front-coded dictionary resolution errors.
    fn fold_distinct_value_leaf<V: DistinctValue>(
        &mut self,
        (pairs, cmp_scratch): (&[DictDistinctPair<V>], &mut DictComparisonScratch),
        (leaf_values, values_tracked): (&mut DictLocalGroupValues, &mut TrackedReservation),
        (d_idx, dict_cfg, merge_ctx): (usize, &DictOwnerFoldConfig<'_>, &DictMergeContext<'_>),
        table_tracked: &mut TrackedReservation,
    ) -> DataFusionResult<()> {
        let table_base = self.allocated_bytes();
        let mut pending_payload_bytes = 0usize;
        let leaf_res: DataFusionResult<()> = (|| {
            for &entry in pairs {
                leaf_values.try_add_value_transfer(
                    entry,
                    dict_cfg,
                    cmp_scratch,
                    (values_tracked, 0),
                    (table_tracked, table_base, &mut pending_payload_bytes),
                )?;
            }
            leaf_values.emit_and_clear(dict_cfg.cfg.cancel, |gk, gh, scalars| {
                let scalars_vec_bytes = scalars
                    .capacity()
                    .saturating_mul(size_of::<DistinctScalar>());
                let slot = if self.overflowed {
                    None
                } else {
                    self.try_leaf_slot(
                        gk,
                        gh,
                        merge_ctx.rider_kinds,
                        merge_ctx.dicts,
                        (table_tracked, pending_payload_bytes),
                    )?
                };
                let Some(slot) = slot else {
                    let scalars_payload_bytes: usize =
                        scalars.iter().map(DistinctScalar::extra_heap_bytes).sum();
                    drop(scalars);
                    pending_payload_bytes =
                        pending_payload_bytes.saturating_sub(scalars_payload_bytes);
                    if scalars_payload_bytes > 0 {
                        table_tracked.shrink_up_to(scalars_payload_bytes);
                    }
                    if scalars_vec_bytes > 0 {
                        values_tracked.shrink_up_to(scalars_vec_bytes);
                    }
                    return Ok(());
                };
                #[cfg(test)]
                DICT_EMITTED_GROUP_BATCHES.fetch_add(1, Ordering::Relaxed);
                for scalar in scalars {
                    self.try_add_distinct_value_precharged(
                        slot,
                        d_idx,
                        scalar,
                        table_tracked,
                        &mut pending_payload_bytes,
                    )?;
                }
                if scalars_vec_bytes > 0 {
                    values_tracked.shrink_up_to(scalars_vec_bytes);
                }
                Ok(())
            })
        })();
        if leaf_res.is_err() {
            leaf_values.clear_entries();
            let _ = table_tracked.sync_exact(self.allocated_bytes());
        }
        let _ = values_tracked.sync_exact(leaf_values.allocated_bytes());
        leaf_res?;
        table_tracked.sync_exact(self.allocated_bytes())?;
        Ok(())
    }

    /// Folds deduplicated scalar value lists for distinct lane `d_idx` into
    /// `self` when `self.collect_values` is `true` (`Partial` mode).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
    /// [`DataFusionError::Execution`] on cancellation, or propagates
    /// front-coded dictionary resolution errors.
    fn fold_distinct_values<V: DistinctValue>(
        &mut self,
        chunks: &[Vec<DictDistinctPair<V>>],
        (scratch, local_values): (
            &mut PairScratch<DictDedupScratch<V>>,
            &mut Option<(DictLocalGroupValues, TrackedReservation)>,
        ),
        d_idx: usize,
        merge_ctx: &DictMergeContext<'_>,
        ctx: &DedupContext<'_>,
        table_tracked: &mut TrackedReservation,
    ) -> DataFusionResult<()> {
        let filter = self.owner_filter(ctx.partition_plan);
        let owner_region_bytes = scratch.budget;
        let slot_cache_bytes = scratch.slot_cache_bytes(true);
        let (dedup, dedup_tracked) = scratch.dictionary(ctx.memory_pool, ctx.phase_grant, true)?;
        #[cfg(test)]
        let alloc_after_init = dedup.allocated_bytes();
        let fold_cfg = OwnerFoldConfig {
            arena: ctx.arena,
            hasher: ctx.hasher,
            cancel: ctx.cancel,
            max_pair_slots: dedup.bounded_capacity(),
            filter_by_group_hash: false,
            partial_region_bytes: Some(owner_region_bytes),
        };
        let dict_cfg = DictOwnerFoldConfig {
            cfg: fold_cfg,
            dicts: merge_ctx.dicts,
            slot_cache_bytes,
        };
        let mut acc_bytes = 0usize;
        let fold_res = fold_dict_owner_region_subsplit(
            chunks,
            filter,
            &dict_cfg,
            dedup,
            dedup_tracked,
            &mut acc_bytes,
            &mut |pairs, cmp_scratch, _tr, dedup_bytes| {
                #[cfg(test)]
                {
                    self.prefix_unique_pairs = self.prefix_unique_pairs.saturating_add(pairs.len());
                }
                let (leaf_values, values_tracked) = local_values.get_or_insert_with(|| {
                    (
                        DictLocalGroupValues::with_region_budget(
                            owner_region_bytes.saturating_sub(dedup_bytes),
                            slot_cache_bytes,
                        ),
                        TrackedReservation::for_merge_work(
                            "FusedDistinct::dict_local_group_values",
                            ctx.memory_pool,
                            ctx.phase_grant,
                        ),
                    )
                });
                leaf_values.prepare_for_leaf(
                    owner_region_bytes,
                    slot_cache_bytes,
                    dedup_bytes,
                    values_tracked,
                )?;
                self.fold_distinct_value_leaf(
                    (pairs, cmp_scratch),
                    (leaf_values, values_tracked),
                    (d_idx, &dict_cfg, merge_ctx),
                    table_tracked,
                )?;
                Ok(0)
            },
        );
        #[cfg(test)]
        if dedup.allocated_bytes() > alloc_after_init {
            OWNER_TABLE_GROWTH_EVENTS.fetch_add(1, Ordering::Relaxed);
        }
        fold_res
    }
}

/// Deduplicates one partition of [`DictDistinctPair<V>`] chunks, batches
/// surviving unique pairs by [`DictCodeRef`] group key, and folds each group
/// batch into `table` with one [`DictMergeTable::try_probe_or_insert`] lookup
/// per emitted group batch rather than per surviving pair.
///
/// Retains exact collision verification (`dicts.eq_ref` + `val.eq_val`) and
/// refines the pair prefix independently inside each selected group prefix.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
#[cfg(test)]
pub(super) fn fold_dict_partition_into_table<V: DistinctValue>(
    chunks: &[Vec<DictDistinctPair<V>>],
    scratch: &mut PairScratch<DictDedupScratch<V>>,
    d_idx: usize,
    table: &mut DictMergeTable,
    merge_ctx: &DictMergeContext<'_>,
    ctx: &DedupContext<'_>,
    table_tracked: &mut TrackedReservation,
) -> DataFusionResult<()> {
    let mut local_counts = None;
    let mut local_values = None;
    fold_dict_partition_into_table_reusing(
        chunks,
        (scratch, &mut local_counts, &mut local_values),
        d_idx,
        table,
        merge_ctx,
        ctx,
        table_tracked,
    )
}

/// Reusable local count batcher and its live reservation.
type LocalCountsSlot = Option<(DictLocalGroupCounts, TrackedReservation)>;

/// Reusable `Partial` local value batcher and its live reservation.
type LocalValuesSlot = Option<(DictLocalGroupValues, TrackedReservation)>;

/// Borrowed pair dedup lane plus reusable local group-batching slots.
type DictFoldLanes<'a, V> = (
    &'a mut PairScratch<DictDedupScratch<V>>,
    &'a mut LocalCountsSlot,
    &'a mut LocalValuesSlot,
);

/// Internal reusable-batcher implementation behind
/// [`fold_dict_partition_into_table`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
fn fold_dict_partition_into_table_reusing<V: DistinctValue>(
    chunks: &[Vec<DictDistinctPair<V>>],
    (scratch, local_counts, local_values): DictFoldLanes<'_, V>,
    d_idx: usize,
    table: &mut DictMergeTable,
    merge_ctx: &DictMergeContext<'_>,
    ctx: &DedupContext<'_>,
    table_tracked: &mut TrackedReservation,
) -> DataFusionResult<()> {
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    if total_pairs == 0 {
        return Ok(());
    }

    #[cfg(test)]
    let lookups_before = table.group_table_lookups();

    if table.collect_values {
        table.fold_distinct_values(
            chunks,
            (scratch, local_values),
            d_idx,
            merge_ctx,
            ctx,
            table_tracked,
        )?;
    } else {
        table.fold_distinct_counts(
            chunks,
            (scratch, local_counts),
            d_idx,
            merge_ctx,
            ctx,
            table_tracked,
        )?;
    }
    #[cfg(test)]
    {
        let fold_lookups = table.group_table_lookups().saturating_sub(lookups_before);
        DICT_MERGE_TABLE_FOLD_LOOKUPS.fetch_add(fold_lookups, Ordering::Relaxed);
    }
    Ok(())
}

/// Folds immutable dictionary runs by group prefix, emitting only complete leaves.
/// Both rider and pair scans use the canonical group hash, including across dictionaries.
///
/// # Errors
///
/// Returns an admission error if one group cannot fit or route bits run out,
/// and propagates cancellation and output errors.
///
/// # Panics
///
/// Panics on invalid column indices or dictionary codes from ingest.
pub(super) fn merge_dict_partition(
    rider_chunks: Vec<DictRiderChunk>,
    distinct_chunks: Vec<(usize, DictDistinctPartitionChunks)>,
    ctx: &DictMergeContext<'_>,
    plan: PartitionPlan,
    scratch: &mut DictFoldScratch,
    mut emit: impl FnMut(Vec<DictMergedGroup>) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    merge_dict_partition_with_sink(
        rider_chunks,
        distinct_chunks,
        ctx,
        plan,
        scratch,
        DictPartitionSink::Groups(&mut emit),
    )
}

/// Folds one `prefix` slice across `chunks` into `table`, stopping early when
/// `table.overflowed` triggers refinement.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, memory-pool refusal, or
/// front-coded dictionary resolution failure.
fn fold_dict_prefix_once(
    prefix: super::SubSplitFilter,
    chunks: (&[DictRiderChunk], &[(usize, DictDistinctPartitionChunks)]),
    ctx: &DictMergeContext<'_>,
    dedup: &DedupContext<'_>,
    state: (
        &mut DictMergeTable,
        &mut DictFoldScratch,
        &mut TrackedReservation,
    ),
) -> DataFusionResult<()> {
    let (rider_chunks, distinct_chunks) = chunks;
    let (table, scratch, tracked) = state;
    table.clear();
    table.prefix = Some(prefix);
    tracked.sync_exact(table.allocated_bytes())?;
    for chunk in rider_chunks {
        table.merge_rider_chunk(chunk, ctx.rider_kinds, ctx.dicts, tracked, ctx.cancel)?;
        if table.overflowed {
            return Ok(());
        }
    }
    for &(idx, ref chunks) in distinct_chunks {
        if table.overflowed {
            break;
        }
        match chunks {
            DictDistinctPartitionChunks::I32(runs) => fold_dict_partition_into_table_reusing(
                runs,
                (
                    &mut scratch.i32s,
                    &mut scratch.local_counts,
                    &mut scratch.local_values,
                ),
                idx,
                table,
                ctx,
                dedup,
                tracked,
            )?,
            DictDistinctPartitionChunks::I64(runs) => fold_dict_partition_into_table_reusing(
                runs,
                (
                    &mut scratch.i64s,
                    &mut scratch.local_counts,
                    &mut scratch.local_values,
                ),
                idx,
                table,
                ctx,
                dedup,
                tracked,
            )?,
            DictDistinctPartitionChunks::U64(runs) => fold_dict_partition_into_table_reusing(
                runs,
                (
                    &mut scratch.u64s,
                    &mut scratch.local_counts,
                    &mut scratch.local_values,
                ),
                idx,
                table,
                ctx,
                dedup,
                tracked,
            )?,
            DictDistinctPartitionChunks::Bytes(runs) => fold_dict_partition_into_table_reusing(
                runs,
                (
                    &mut scratch.bytes,
                    &mut scratch.local_counts,
                    &mut scratch.local_values,
                ),
                idx,
                table,
                ctx,
                dedup,
                tracked,
            )?,
        }
    }
    Ok(())
}

/// Emits a completed, non-overflowed dictionary leaf through `sink`, recording
/// test diagnostics and clearing `table` for the next prefix.
///
/// # Errors
///
/// Propagates drain, cancellation, front-coded resolution, and sink errors.
fn emit_completed_dict_leaf(
    table: &mut DictMergeTable,
    tracked: &mut TrackedReservation,
    ctx: &DictMergeContext<'_>,
    sink: &mut DictPartitionSink<'_>,
) -> DataFusionResult<()> {
    #[cfg(test)]
    if let Some(diag) = ctx.diagnostics {
        diag.composite_unique_pairs
            .fetch_add(table.prefix_unique_pairs, Ordering::Relaxed);
    }
    if table.keys.is_empty() {
        return Ok(());
    }
    match sink {
        DictPartitionSink::Groups(emit) => {
            emit(table.try_drain_groups(tracked, ctx.cancel)?)?;
            tracked.sync_exact(table.allocated_bytes())?;
        }
        DictPartitionSink::CompactCounts(visit) => {
            #[cfg(test)]
            if let Some(diag) = ctx.diagnostics {
                diag.dict_top_k_leaves.fetch_add(1, Ordering::Relaxed);
            }
            table.visit_composite_counts(ctx.cancel, visit)?;
            table.clear();
        }
    }
    Ok(())
}

/// Takes this worker's reusable admitted [`DictMergeTable`] when its layout and
/// byte budget match, or pre-admits and allocates a fresh table sized to
/// `init_cap` with leaf cap `max_groups`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if admitting the table
/// exceeds `ctx.memory_pool` or `ctx.phase_grant`.
fn take_or_admit_dict_owner_table(
    scratch: &mut DictFoldScratch,
    init_cap: usize,
    max_groups: usize,
    budget: usize,
    ctx: &DictMergeContext<'_>,
) -> DataFusionResult<(DictMergeTable, TrackedReservation)> {
    let riders = ctx.rider_kinds.len();
    let partial = ctx.mode.is_partial();
    if let Some((mut table, mut tracked)) = scratch.owner_table.take() {
        if table.matches_layout(riders, ctx.num_distincts, partial)
            && table.allocated_bytes() <= budget
        {
            debug_assert!(table.keys.is_empty());
            table.overflowed = false;
            table.set_max_groups(max_groups);
            tracked.sync_exact(table.allocated_bytes())?;
            return Ok((table, tracked));
        }
        drop((table, tracked));
    }
    let mut tracked = TrackedReservation::for_merge_work(
        "FusedDistinct::merge_dict_partition",
        ctx.memory_pool,
        ctx.phase_grant,
    );
    tracked.sync_exact(DictMergeTable::estimate_capacity_bytes(
        init_cap,
        riders,
        ctx.num_distincts,
        partial,
    ))?;
    let mut table = DictMergeTable::with_capacity(init_cap, riders, ctx.num_distincts, partial);
    table.set_max_groups(max_groups);
    tracked.sync_exact(table.allocated_bytes())?;
    Ok((table, tracked))
}

/// Core bounded prefix-folding engine for dictionary and composite partitions,
/// emitting completed prefixes through `sink`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if a single group cannot fit
/// or route bits are exhausted, [`DataFusionError::Execution`] on cancellation,
/// or propagates front-coded resolution and sink errors.
fn merge_dict_partition_with_sink(
    rider_chunks: Vec<DictRiderChunk>,
    distinct_chunks: Vec<(usize, DictDistinctPartitionChunks)>,
    ctx: &DictMergeContext<'_>,
    plan: PartitionPlan,
    scratch: &mut DictFoldScratch,
    mut sink: DictPartitionSink<'_>,
) -> DataFusionResult<()> {
    let rows: usize = rider_chunks.iter().map(DictRiderChunk::len).sum();
    let pairs: usize = distinct_chunks.iter().map(|(_, c)| c.total_pairs()).sum();
    let expected = rows.saturating_add(pairs);
    let partial = ctx.mode.is_partial();
    let riders = ctx.rider_kinds.len();
    let budget = ctx.owner_share.bytes() / 2;
    let capacity = max_fitting_owner_entries(budget, expected, |n| {
        DictMergeTable::working_bytes(n, riders, ctx.num_distincts, partial)
    })
    .ok_or_else(|| {
        DataFusionError::ResourcesExhausted("dictionary owner cannot fit one group".to_owned())
    })?;
    let init_cap = rows.max(DICT_OWNER_TABLE_INIT_CAP).min(capacity);
    let (mut table, mut tracked) =
        take_or_admit_dict_owner_table(scratch, init_cap, capacity, budget, ctx)?;
    let dedup = DedupContext {
        arena: ctx.arena,
        hasher: ctx.hasher,
        memory_pool: ctx.memory_pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: ctx.cancel,
        partition_plan: plan,
        owner_share: ctx.owner_share.sub_share(2),
        phase_grant: ctx.phase_grant,
        #[cfg(test)]
        workers_probe: None,
    };
    let mut next = Some(plan.root_sub_split());
    while let Some(prefix) = next {
        if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        fold_dict_prefix_once(
            prefix,
            (&rider_chunks, &distinct_chunks),
            ctx,
            &dedup,
            (&mut table, scratch, &mut tracked),
        )?;
        if table.overflowed {
            if !prefix.can_refine() {
                return Err(DataFusionError::ResourcesExhausted(
                    "dictionary group route bits exhausted".to_owned(),
                ));
            }
            next = Some(prefix.refine_child(0));
        } else {
            emit_completed_dict_leaf(&mut table, &mut tracked, ctx, &mut sink)?;
            next = prefix.next_after_subtree();
        }
    }
    table.prefix = None;
    table.clear();
    let _ = tracked.sync_exact(table.allocated_bytes());
    scratch.owner_table = Some((table, tracked));
    let freed = rider_chunks
        .iter()
        .map(DictRiderChunk::allocated_bytes)
        .sum::<usize>()
        .saturating_add(
            distinct_chunks
                .iter()
                .map(|(_, chunks)| chunks.allocated_bytes())
                .sum(),
        );
    drop(distinct_chunks);
    release_rider_list(rider_chunks, freed, ctx.ingest_res);
    Ok(())
}

/// Shared physical inputs and live admission for dictionary merge workers.
pub(super) struct DictMergeContext<'a> {
    /// Ordinary rider aggregate kinds for this partition.
    pub(super) rider_kinds: &'a [RiderKind],
    /// Number of distinct aggregate columns.
    pub(super) num_distincts: usize,
    /// Single/Final vs Partial output mode.
    pub(super) mode: AggregateOutputMode,
    /// Shared byte arena backing string/binary distinct values.
    pub(super) arena: &'a ByteArena,
    /// Shared immutable dictionary registry.
    pub(super) dicts: &'a DictRegistry,
    /// Fixed-seed byte hasher.
    pub(super) hasher: &'a LocalByteHasher,
    /// Query memory pool.
    pub(super) memory_pool: &'a Arc<dyn MemoryPool>,
    /// Optional ingest reservation pool credited when rider chunks drain.
    pub(super) ingest_res: Option<&'a IngestReservationPool>,
    /// Optional cancellation token.
    pub(super) cancel: Option<&'a CancellationToken>,
    /// Immutable per-owner working-set share derived from the phase grant.
    pub(super) owner_share: OwnerRegionShare,
    /// Live phase-owned merge grant governing working-set allocations.
    pub(super) phase_grant: Option<&'a Arc<MergePhaseGrant>>,
    /// Optional merge diagnostics for publishing completed-prefix work (tests only).
    #[cfg(test)]
    pub(super) diagnostics: Option<&'a GroupedMergeDiagnostics>,
}

/// Aggregate layout, output requirements, and partition sizing for a grouped merge.
pub(super) struct GroupedMergeSpec {
    /// Aggregate kinds carried alongside distinct columns.
    pub(super) rider_kinds: Arc<Vec<RiderKind>>,
    /// Number of distinct columns in each partition.
    pub(super) num_distincts: usize,
    /// Selects partial values or final counts.
    pub(super) mode: AggregateOutputMode,
    /// Optional ordering and limit for local winners.
    pub(super) effective_top_k: Option<DistinctTopKSpec>,
    /// Hash routing used to build the input partitions.
    pub(super) partition_plan: PartitionPlan,
    /// Input statistics used to size the merge grant.
    pub(super) payload: PayloadStats,
}

/// Storage and execution limits shared by grouped merge workers.
pub(super) struct GroupedMergeResources<'a> {
    /// Storage for variable-width values.
    pub(super) arena: Arc<ByteArena>,
    /// Query pool charged for merge allocations.
    pub(super) memory_pool: Arc<dyn MemoryPool>,
    /// Reservations released as input chunks drain.
    pub(super) ingest_pool: Arc<IngestReservationPool>,
    /// Maximum number of concurrent merge workers.
    pub(super) cpu_budget: usize,
    /// Query cancellation signal shared by workers.
    pub(super) cancel: Option<&'a CancellationToken>,
    /// Optional merge counters for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) diagnostics: Option<Arc<GroupedMergeDiagnostics>>,
}

/// Partition work unit consumed by grouped dictionary merge workers.
type DictGroupedPartitionWork = (
    Vec<DictRiderChunk>,
    Vec<(usize, DictDistinctPartitionChunks)>,
);

/// Shared scheduling inputs passed from [`run_dict_grouped_merge`] into the
/// compact Top-K or general dictionary merge execution lane.
struct DictMergeLaunch<'a> {
    /// Per-owner partition assignments sorted descending by admitted payload.
    owners: Vec<OwnerAssignment<DictGroupedPartitionWork>>,
    /// Per-owner working-set region shares.
    owner_shares: Vec<OwnerRegionShare>,
    /// Per-owner initial Top-K heap entry capacities.
    owner_heap_caps: Vec<usize>,
    /// Live schedule reservation dropped once workers finish.
    schedule: TrackedReservation,
    /// Admitted merge phase grant and active worker count.
    phase_grant: Arc<MergePhaseGrant>,
    /// Aggregate spec for the merge.
    rider_kinds: Arc<Vec<RiderKind>>,
    /// Number of distinct columns.
    num_distincts: usize,
    /// Single/Final vs Partial mode.
    mode: AggregateOutputMode,
    /// Optional Top-K spec.
    effective_top_k: Option<DistinctTopKSpec>,
    /// Partition plan used during ingest.
    partition_plan: PartitionPlan,
    /// Payload sizing statistics.
    payload: PayloadStats,
    /// Shared byte arena.
    arena: Arc<ByteArena>,
    /// Shared immutable dictionary registry.
    dicts: Arc<DictRegistry>,
    /// Query memory pool.
    memory_pool: Arc<dyn MemoryPool>,
    /// Ingest reservation pool credited as chunks drain.
    ingest_pool: Arc<IngestReservationPool>,
    /// Optional cancellation token.
    cancel: Option<&'a CancellationToken>,
    /// Optional execution telemetry sink.
    metrics: Option<Arc<DistinctExecutionMetrics>>,
    /// Optional diagnostics (tests only).
    #[cfg(any(test, feature = "test-support"))]
    diagnostics: Option<Arc<GroupedMergeDiagnostics>>,
}

/// Immutable worker environment cloned once into each dictionary merge thread.
#[derive(Clone)]
struct DictWorkerEnv {
    phase_grant: Arc<MergePhaseGrant>,
    rider_kinds: Arc<Vec<RiderKind>>,
    num_distincts: usize,
    mode: AggregateOutputMode,
    effective_top_k: Option<DistinctTopKSpec>,
    partition_plan: PartitionPlan,
    payload_largest: usize,
    arena: Arc<ByteArena>,
    dicts: Arc<DictRegistry>,
    memory_pool: Arc<dyn MemoryPool>,
    ingest_pool: Arc<IngestReservationPool>,
    metrics: Option<Arc<DistinctExecutionMetrics>>,
    #[cfg(any(test, feature = "test-support"))]
    diagnostics: Option<Arc<GroupedMergeDiagnostics>>,
}

impl DictWorkerEnv {
    fn from_launch(launch: &DictMergeLaunch<'_>) -> Self {
        Self {
            phase_grant: Arc::clone(&launch.phase_grant),
            rider_kinds: Arc::clone(&launch.rider_kinds),
            num_distincts: launch.num_distincts,
            mode: launch.mode,
            effective_top_k: launch.effective_top_k,
            partition_plan: launch.partition_plan,
            payload_largest: launch.payload.largest,
            arena: Arc::clone(&launch.arena),
            dicts: Arc::clone(&launch.dicts),
            memory_pool: Arc::clone(&launch.memory_pool),
            ingest_pool: Arc::clone(&launch.ingest_pool),
            metrics: launch.metrics.clone(),
            #[cfg(any(test, feature = "test-support"))]
            diagnostics: launch.diagnostics.clone(),
        }
    }

    fn merge_ctx<'a>(
        &'a self,
        owner_share: OwnerRegionShare,
        hasher: &'a LocalByteHasher,
        cancel: &'a CancellationToken,
    ) -> DictMergeContext<'a> {
        DictMergeContext {
            rider_kinds: &self.rider_kinds,
            num_distincts: self.num_distincts,
            mode: self.mode,
            arena: &self.arena,
            dicts: &self.dicts,
            hasher,
            memory_pool: &self.memory_pool,
            ingest_res: Some(&self.ingest_pool),
            cancel: Some(cancel),
            owner_share,
            phase_grant: Some(&self.phase_grant),
            #[cfg(test)]
            diagnostics: self.diagnostics.as_deref(),
        }
    }
}

/// Runs one worker thread for the compact count-only single-DISTINCT Top-K lane.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or partition merge failure.
fn run_compact_count_worker(
    env: &DictWorkerEnv,
    tk: DistinctTopKSpec,
    owner: OwnerAssignment<DictGroupedPartitionWork>,
    owner_share: OwnerRegionShare,
    heap_capacity: usize,
    cancel_c: &CancellationToken,
) -> DataFusionResult<(Vec<CompositeCountWinner>, TrackedReservation)> {
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut topk_res = TrackedReservation::within_grant(Arc::clone(&env.phase_grant));
    let mut topk_heap =
        CompositeCountTopKHeap::try_new_with_cap(tk, &env.dicts, heap_capacity, &mut topk_res)?;
    let owner_payload = if owner.layout_sizes[3] > 0 {
        env.payload_largest
    } else {
        0
    };
    let _rescatter_scope = super::global_dict::MergeRescatterScope::enter();
    let mut scratch =
        DictFoldScratch::with_payload(owner.layout_sizes, owner_share.bytes() / 2, owner_payload);
    for (rc, dc) in owner.partitions {
        if cancel_c.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let stream_ctx = env.merge_ctx(owner_share, &hasher, cancel_c);
        #[cfg(test)]
        let before = SCRATCH_BUILDS.get();
        #[cfg(test)]
        ORDINARY_FOLDS.set(ORDINARY_FOLDS.get() + 1);
        let mut visit = |w: CompositeCountWinner| -> DataFusionResult<()> {
            #[cfg(test)]
            let (offer_res, alloc_stats) =
                crate::oracle::fused::test_support::count_thread_allocation_stats(|| {
                    topk_heap.try_offer(w, &mut topk_res)
                });
            #[cfg(test)]
            offer_res?;
            #[cfg(not(test))]
            topk_heap.try_offer(w, &mut topk_res)?;
            #[cfg(any(test, feature = "test-support"))]
            if let Some(diag) = &env.diagnostics {
                diag.composite_groups_folded.fetch_add(1, Ordering::Relaxed);
                #[cfg(test)]
                diag.composite_candidate_allocations
                    .fetch_add(alloc_stats.total_calls(), Ordering::Relaxed);
                diag.composite_max_worker_heap_len
                    .fetch_max(topk_heap.len(), Ordering::Relaxed);
            }
            Ok(())
        };
        merge_dict_partition_with_sink(
            rc,
            dc,
            &stream_ctx,
            env.partition_plan,
            &mut scratch,
            DictPartitionSink::CompactCounts(&mut visit),
        )?;
        #[cfg(test)]
        if let Some(diag) = &env.diagnostics {
            diag.partitions.fetch_add(1, Ordering::Relaxed);
            diag.scratch_builds
                .fetch_add(SCRATCH_BUILDS.get() - before, Ordering::Relaxed);
        }
    }
    if let Some(ref m) = env.metrics {
        scratch.flush_metrics(m);
    }
    drop(scratch);
    let winners = topk_heap.try_into_sorted_winners(Some(cancel_c))?;
    topk_res.transfer_retained_groups(
        winners
            .capacity()
            .saturating_mul(size_of::<CompositeCountWinner>()),
        &env.memory_pool,
    )?;
    Ok((winners, topk_res))
}

/// Runs the compact count-only single-DISTINCT Top-K merge lane using
/// [`CompositeCountTopKHeap`] and pre-admitted final winner materialization.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Execution`] on cancellation, or propagates worker merge
/// and front-coded resolution errors.
fn run_compact_count_top_k_merge(
    launch: DictMergeLaunch<'_>,
    tk: DistinctTopKSpec,
) -> DataFusionResult<(Vec<DictMergedGroup>, GroupReservations)> {
    let env = DictWorkerEnv::from_launch(&launch);
    let mut worker_winners: MergeQueue<(Vec<CompositeCountWinner>, TrackedReservation)> =
        run_assigned_merge_workers_sync(
            launch.owners,
            launch.owner_shares,
            launch.owner_heap_caps,
            launch.cancel,
            "dict grouped distinct merge",
            &launch.memory_pool,
            move |owner, share, heap_cap, cancel_c| {
                run_compact_count_worker(&env, tk, owner, share, heap_cap, &cancel_c)
            },
        )?;
    drop(launch.schedule);

    if launch.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let mut final_res =
        TrackedReservation::new("FusedDistinct::dict_final_top_k", &launch.memory_pool);
    let mut final_heap = CompositeCountTopKHeap::try_new(tk, &launch.dicts, &mut final_res)?;
    let mut offered = 0usize;
    for (lw, w_res) in worker_winners.items.drain(..) {
        for w in lw {
            if offered.is_multiple_of(4_096)
                && launch.cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            offered = offered.wrapping_add(1);
            final_heap.try_offer(w, &mut final_res)?;
            #[cfg(any(test, feature = "test-support"))]
            if let Some(diag) = &launch.diagnostics {
                diag.composite_max_final_heap_len
                    .fetch_max(final_heap.len(), Ordering::Relaxed);
            }
        }
        drop(w_res);
    }
    let winners = final_heap.try_into_final_groups(&mut final_res, launch.cancel)?;
    Ok((
        winners,
        GroupReservations::single(&launch.memory_pool, final_res)?,
    ))
}

/// Runs one worker thread for the general dictionary merge lane.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or partition merge failure.
fn run_general_dict_worker(
    env: &DictWorkerEnv,
    owner: OwnerAssignment<DictGroupedPartitionWork>,
    owner_share: OwnerRegionShare,
    heap_capacity: usize,
    cancel_c: &CancellationToken,
) -> DataFusionResult<(Vec<DictMergedGroup>, GroupReservations)> {
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut local_groups: Vec<DictMergedGroup> = Vec::new();
    let mut local_output_res =
        TrackedReservation::new("FusedDistinct::dict_worker_output", &env.memory_pool);
    let mut topk_res = env
        .effective_top_k
        .map(|_| TrackedReservation::within_grant(Arc::clone(&env.phase_grant)));
    let mut topk_heap = env
        .effective_top_k
        .zip(topk_res.as_mut())
        .map(|(tk, res)| {
            DictBoundedTopKHeap::try_new(
                tk,
                &env.dicts,
                heap_capacity,
                env.phase_grant.owner_share().bytes(),
                res,
                0,
            )
        })
        .transpose()?;
    let owner_payload = if owner.layout_sizes[3] > 0 {
        env.payload_largest
    } else {
        0
    };
    let _rescatter_scope = super::global_dict::MergeRescatterScope::enter();
    let mut scratch =
        DictFoldScratch::with_payload(owner.layout_sizes, owner_share.bytes() / 2, owner_payload);
    for (rc, dc) in owner.partitions {
        if cancel_c.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let stream_ctx = env.merge_ctx(owner_share, &hasher, cancel_c);
        let emit = |merged_groups: Vec<DictMergedGroup>| -> DataFusionResult<()> {
            if let (Some(heap), Some(res)) = (topk_heap.as_mut(), topk_res.as_mut()) {
                #[cfg(test)]
                if let Some(diag) = &env.diagnostics {
                    diag.dict_top_k_leaves.fetch_add(1, Ordering::Relaxed);
                }
                heap.try_offer_all(merged_groups, res, 0, Some(cancel_c))?;
                res.sync_exact(heap.allocated_bytes())?;
            } else if !merged_groups.is_empty() {
                extend_dict_groups(&mut local_groups, merged_groups, &mut local_output_res)?;
            }
            Ok(())
        };
        #[cfg(test)]
        let before = SCRATCH_BUILDS.get();
        #[cfg(test)]
        ORDINARY_FOLDS.set(ORDINARY_FOLDS.get() + 1);
        merge_dict_partition(rc, dc, &stream_ctx, env.partition_plan, &mut scratch, emit)?;
        #[cfg(test)]
        if let Some(diag) = &env.diagnostics {
            diag.partitions.fetch_add(1, Ordering::Relaxed);
            diag.scratch_builds
                .fetch_add(SCRATCH_BUILDS.get() - before, Ordering::Relaxed);
        }
    }
    if let Some(ref m) = env.metrics {
        scratch.flush_metrics(m);
    }
    drop(scratch);
    if let (Some(heap), Some(mut res)) = (topk_heap, topk_res) {
        let winners = heap.try_into_sorted_groups(Some(cancel_c))?;
        res.transfer_retained_groups(dict_merged_groups_bytes(&winners), &env.memory_pool)?;
        Ok((winners, GroupReservations::single(&env.memory_pool, res)?))
    } else {
        let retained = if local_output_res.reserved_bytes() > 0 {
            GroupReservations::single(&env.memory_pool, local_output_res)?
        } else {
            GroupReservations::new(&env.memory_pool)
        };
        Ok((local_groups, retained))
    }
}

/// Finalizes bounded Top-K groups across worker outputs in the general lane.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM, cancellation, or tie-break decode failure.
fn finalize_general_top_k_groups(
    tk: DistinctTopKSpec,
    worker_outputs: &mut MergeQueue<(Vec<DictMergedGroup>, GroupReservations)>,
    dicts: &DictRegistry,
    owner_share_bytes: usize,
    memory_pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(Vec<DictMergedGroup>, GroupReservations)> {
    let mut final_res = TrackedReservation::new("FusedDistinct::dict_final_top_k", memory_pool);
    let expected = worker_outputs
        .items
        .iter()
        .map(|(groups, _)| groups.len())
        .sum();
    let mut final_heap =
        DictBoundedTopKHeap::try_new(tk, dicts, expected, owner_share_bytes, &mut final_res, 0)?;
    for (lg, w_res) in worker_outputs.items.drain(..) {
        final_heap.try_offer_all(lg, &mut final_res, 0, cancel)?;
        drop(w_res);
        final_res.sync(final_heap.allocated_bytes())?;
    }
    let winners = final_heap.try_into_final_groups(cancel)?;
    final_res.sync_exact(dict_merged_groups_bytes(&winners))?;
    Ok((winners, GroupReservations::single(memory_pool, final_res)?))
}

/// Runs the general dictionary merge lane (riders, `Partial`, multi-DISTINCT,
/// or unordered grouped DISTINCT) and combines worker outputs.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Execution`] on cancellation, or propagates worker merge
/// and front-coded resolution errors.
fn run_general_dict_merge(
    launch: DictMergeLaunch<'_>,
) -> DataFusionResult<(Vec<DictMergedGroup>, GroupReservations)> {
    let owner_share_bytes = launch.phase_grant.owner_share().bytes();
    let env = DictWorkerEnv::from_launch(&launch);
    let mut worker_outputs: MergeQueue<(Vec<DictMergedGroup>, GroupReservations)> =
        run_assigned_merge_workers_sync(
            launch.owners,
            launch.owner_shares,
            launch.owner_heap_caps,
            launch.cancel,
            "dict grouped distinct merge",
            &launch.memory_pool,
            move |owner, share, heap_cap, cancel_c| {
                run_general_dict_worker(&env, owner, share, heap_cap, &cancel_c)
            },
        )?;
    drop(launch.phase_grant);
    drop(launch.schedule);

    if let Some(tk) = launch.effective_top_k {
        return finalize_general_top_k_groups(
            tk,
            &mut worker_outputs,
            &launch.dicts,
            owner_share_bytes,
            &launch.memory_pool,
            launch.cancel,
        );
    }

    let total_groups: usize = worker_outputs.items.iter().map(|(lg, _)| lg.len()).sum();
    let mut combined_spine_res =
        TrackedReservation::new("FusedDistinct::dict_combined_spine", &launch.memory_pool);
    combined_spine_res.try_grow_to(total_groups.saturating_mul(size_of::<DictMergedGroup>()))?;
    let mut all_groups = Vec::with_capacity(total_groups);
    let slots = worker_outputs
        .items
        .iter()
        .map(|(_, r)| r.len())
        .sum::<usize>()
        + 1;
    let mut group_reservations = GroupReservations::with_capacity(&launch.memory_pool, slots)?;
    for (lg, mut res) in worker_outputs.items.drain(..) {
        let dropped_spine = lg.capacity().saturating_mul(size_of::<DictMergedGroup>());
        all_groups.extend(lg);
        res.release_spine(dropped_spine);
        group_reservations.append(res)?;
    }
    combined_spine_res.sync_exact(
        all_groups
            .capacity()
            .saturating_mul(size_of::<DictMergedGroup>()),
    )?;
    if combined_spine_res.reserved_bytes() > 0 {
        group_reservations.push(combined_spine_res)?;
    }
    Ok((all_groups, group_reservations))
}

/// Schedules whole dictionary partitions in descending admitted payload order
/// across least-loaded owners with exact per-layout scratch sizing.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or merge failure.
#[cfg(test)]
pub(super) fn run_dict_grouped_merge(
    part_riders: Vec<Vec<DictRiderChunk>>,
    part_distincts: Vec<Vec<Option<DictDistinctPartitionChunks>>>,
    indices: TrackedReservation,
    merge_spec: GroupedMergeSpec,
    merge_resources: GroupedMergeResources<'_>,
    dicts: Arc<DictRegistry>,
) -> DataFusionResult<(Vec<DictMergedGroup>, GroupReservations)> {
    run_dict_grouped_merge_with_metrics(
        part_riders,
        part_distincts,
        indices,
        merge_spec,
        merge_resources,
        dicts,
        None,
    )
}

/// Sizes non-empty dictionary partitions and packs their admitted work items
/// for descending payload scheduling.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if staging or schedule
/// vector admission fails.
fn build_sized_dict_partition_work(
    part_riders: Vec<Vec<DictRiderChunk>>,
    part_distincts: Vec<Vec<Option<DictDistinctPartitionChunks>>>,
    merge_spec: &GroupedMergeSpec,
    schedule: &mut TrackedReservation,
    staging: &mut TrackedReservation,
) -> DataFusionResult<Vec<SizedPartitionWork<DictGroupedPartitionWork>>> {
    let mut sized_parts: Vec<SizedPartitionWork<DictGroupedPartitionWork>> =
        schedule_vec(staging, part_riders.len())?;
    for (rcs, dcs) in part_riders.into_iter().zip(part_distincts) {
        let mut distinct_vec: Vec<(usize, DictDistinctPartitionChunks)> =
            schedule_vec(schedule, dcs.iter().flatten().count())?;
        distinct_vec.extend(
            dcs.into_iter()
                .enumerate()
                .filter_map(|(i, c)| c.map(|v| (i, v))),
        );
        if rcs.is_empty() && distinct_vec.is_empty() {
            continue;
        }
        let mut layout_sizes = [0usize; 4];
        let mut pairs = 0usize;
        let mut pair_bytes = 0usize;
        for (_, column) in &distinct_vec {
            column.include_layout(&mut layout_sizes);
            pairs = pairs.saturating_add(column.total_pairs());
            pair_bytes = pair_bytes.saturating_add(column.allocated_bytes());
        }
        let rows: usize = rcs.iter().map(DictRiderChunk::len).sum();
        let rider_bytes: usize = rcs.iter().map(DictRiderChunk::allocated_bytes).sum();
        let admitted_payload_bytes = pair_bytes.saturating_add(rider_bytes);
        let group_bytes = DictMergeTable::working_bytes(
            rows.max(pairs).max(1),
            merge_spec.rider_kinds.len(),
            merge_spec.num_distincts,
            merge_spec.mode.is_partial(),
        );
        let pair_region = estimate_dict_pair_region_bytes(layout_sizes, merge_spec.payload.largest);
        let simultaneous_bytes = group_bytes.max(pair_region).saturating_mul(2);
        sized_parts.push(SizedPartitionWork {
            admitted_payload_bytes,
            pairs,
            rows,
            layout_sizes,
            simultaneous_bytes,
            work: (rcs, distinct_vec),
        });
    }
    Ok(sized_parts)
}

/// Schedules whole dictionary partitions in descending admitted payload order
/// across least-loaded owners with exact active-layout scratch sizing and
/// optional [`DistinctExecutionMetrics`] recording.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or merge failure.
pub(super) fn run_dict_grouped_merge_with_metrics(
    part_riders: Vec<Vec<DictRiderChunk>>,
    part_distincts: Vec<Vec<Option<DictDistinctPartitionChunks>>>,
    indices: TrackedReservation,
    merge_spec: GroupedMergeSpec,
    merge_resources: GroupedMergeResources<'_>,
    dicts: Arc<DictRegistry>,
    metrics: Option<&Arc<DistinctExecutionMetrics>>,
) -> DataFusionResult<(Vec<DictMergedGroup>, GroupReservations)> {
    let mut schedule =
        TrackedReservation::new("FusedDistinct::schedule", &merge_resources.memory_pool);
    let mut staging = TrackedReservation::new(
        "FusedDistinct::schedule_staging",
        &merge_resources.memory_pool,
    );
    let sized_parts = build_sized_dict_partition_work(
        part_riders,
        part_distincts,
        &merge_spec,
        &mut schedule,
        &mut staging,
    )?;
    drop(indices);

    let GroupedMergeSpec {
        rider_kinds,
        num_distincts,
        mode,
        effective_top_k,
        partition_plan,
        payload,
    } = merge_spec;
    let GroupedMergeResources {
        arena,
        memory_pool,
        ingest_pool,
        cpu_budget,
        cancel,
        #[cfg(any(test, feature = "test-support"))]
        diagnostics,
    } = merge_resources;

    let owners = assign_partitions_descending(
        sized_parts,
        cpu_budget,
        &mut schedule,
        metrics.map(Arc::as_ref),
    )?;
    drop(staging);
    if owners.is_empty() {
        return Ok((Vec::new(), GroupReservations::new(&memory_pool)));
    }
    let ScheduledMergePlan {
        grant: phase_grant,
        owner_shares,
        owner_heap_caps,
    } = acquire_scheduled_merge_plan(
        &memory_pool,
        &owners,
        payload.total,
        effective_top_k.map(|tk| (tk, DictBoundedTopKHeap::entry_bytes())),
    )?;
    #[cfg(any(test, feature = "test-support"))]
    if let Some(diag) = &diagnostics {
        #[cfg(test)]
        diag.dict_grant_bytes
            .store(phase_grant.admitted_bytes(), Ordering::Relaxed);
        diag.owners
            .store(phase_grant.active_owners(), Ordering::Relaxed);
    }

    let compact_count_top_k = effective_top_k
        .filter(|_| rider_kinds.is_empty() && num_distincts == 1 && !mode.is_partial());
    let launch = DictMergeLaunch {
        owners,
        owner_shares,
        owner_heap_caps,
        schedule,
        phase_grant,
        rider_kinds,
        num_distincts,
        mode,
        effective_top_k,
        partition_plan,
        payload,
        arena,
        dicts,
        memory_pool,
        ingest_pool,
        cancel,
        metrics: metrics.cloned(),
        #[cfg(any(test, feature = "test-support"))]
        diagnostics,
    };
    if let Some(tk) = compact_count_top_k {
        run_compact_count_top_k_merge(launch, tk)
    } else {
        run_general_dict_merge(launch)
    }
}
