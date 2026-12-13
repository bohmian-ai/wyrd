use super::{
    AggregateOutputMode, Arc, ArenaStr, BYTE_HASHER_SEED, ByteArena, CancellationToken,
    DICT_LOCAL_SLOT_CACHE_SLOTS, DataFusionError, DataFusionResult, DedupContext,
    DictBoundedTopKHeap, DictCodeRef, DictCodeSlotEntry, DictDedupScratch, DictDistinctPair,
    DictDistinctPartitionChunks, DictFoldScratch, DictLocalGroupValues, DictMergedGroup,
    DictOwnerFoldConfig, DictRegistry, DictRiderChunk, DistinctOwnerFilter, DistinctScalar,
    DistinctTopKSpec, DistinctValue, FlatTagTable, GroupReservations, GroupedMergePlan,
    IngestReservationPool, LocalByteHasher, MemoryPool, MergePhaseGrant, MergeQueue,
    OwnerFoldConfig, OwnerRegionShare, PairScratch, PartitionPlan, PayloadStats, RiderKind,
    RiderState, SubSplitFilter, TrackedReservation, dedup_dict_partition_counts,
    dict_merged_groups_bytes, estimate_flat_tag_table_bytes, extend_dict_groups,
    flat_tag_table_next_growth_peak, fold_dict_owner_region_subsplit, grouped_merge_grant,
    max_fitting_owner_entries, owner_region_retained_bytes_for_sizes, push_admitted_vec_with,
    release_rider_list, run_bounded_merge_workers_sync, schedule_vec, table_hash,
    vec_growth_bytes_for,
};
#[cfg(test)]
use super::{
    DICT_EMITTED_GROUP_BATCHES, DICT_MERGE_TABLE_FOLD_LOOKUPS, GroupedMergeDiagnostics,
    ORDINARY_FOLDS, OWNER_TABLE_GROWTH_EVENTS, Ordering, SCRATCH_BUILDS,
};

/// Partition-local merge table combining [`DictRiderChunk`]s and deduplicated
/// distinct counts/values for [`DictCodeRef`] group keys.
pub(super) struct DictMergeTable {
    /// Active group prefix during bounded source replay.
    prefix: Option<SubSplitFilter>,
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
    /// Number of governed reservation growth calls triggered during
    /// [`Self::try_probe_or_insert`] (tests only; verifies logarithmic growth).
    #[cfg(test)]
    pub(super) reservation_grows: usize,
    /// Number of actual group-table lookup invocations executed via
    /// [`Self::try_probe_or_insert`] (tests only).
    #[cfg(test)]
    group_table_lookups: usize,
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

    /// Resets a completed or overflowing leaf while retaining its admitted allocations.
    fn clear(&mut self) {
        self.table.clear();
        self.keys.clear();
        self.hashes.clear();
        self.riders.clear();
        self.distinct_counts.clear();
        self.distinct_values.clear();
        self.distinct_val_bytes = 0;
        self.overflowed = false;
    }

    /// Accepts duplicates at capacity and reports a new group for subdivision before growth.
    ///
    /// # Errors
    ///
    /// Returns an admission error if inserting a group exceeds the reservation.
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
        tracked: &mut TrackedReservation,
    ) -> DataFusionResult<Option<usize>> {
        if self.prefix.is_some() && self.keys.len() == self.keys.capacity() {
            let slot = self.table.find(table_hash(hash), |&idx| {
                self.hashes[idx as usize] == hash && dicts.eq_ref(self.keys[idx as usize], key)
            });
            self.overflowed |= slot.is_none();
            return Ok(slot.map(|&idx| idx as usize));
        }
        self.try_probe_or_insert(key, hash, riders, dicts, tracked, 0)
            .map(Some)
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
            #[cfg(test)]
            reservation_grows: 0,
            #[cfg(test)]
            group_table_lookups: 0,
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

    /// Estimates `(table_peak, vec_growth)` if inserting one new group triggers
    /// [`FlatTagTable`] growth or geometric resizing of any flat storage vector.
    /// Returns `(0, 0)` on the steady-state fast path when spare capacity exists.
    #[inline]
    fn next_insert_peak_growth_bytes(&self) -> (usize, usize) {
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let mut vec_growth = vec_growth_bytes_for(&self.keys, 1)
            .saturating_add(vec_growth_bytes_for(&self.hashes, 1))
            .saturating_add(vec_growth_bytes_for(&self.riders, self.num_riders))
            .saturating_add(vec_growth_bytes_for(
                &self.distinct_counts,
                self.num_distincts,
            ));
        if self.collect_values {
            vec_growth = vec_growth.saturating_add(vec_growth_bytes_for(
                &self.distinct_values,
                self.num_distincts,
            ));
        }
        (table_peak, vec_growth)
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
        let (table_peak, vec_growth) = self.next_insert_peak_growth_bytes();
        let total_peak = table_peak.saturating_add(vec_growth);
        let mut old_table_bytes = 0usize;
        if total_peak > 0 {
            let keys_ref = &self.keys;
            let hashes_ref = &self.hashes;
            if let Some(&slot_u32) = self.table.find(th, |&idx| {
                let s = idx as usize;
                hashes_ref[s] == hash && dicts.eq_ref(keys_ref[s], key)
            }) {
                return Ok(slot_u32 as usize);
            }
            old_table_bytes = self.table.allocation_size();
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
        let keys_ref = &self.keys;
        let hashes_ref = &self.hashes;
        let (&mut idx, inserted) = self.table.get_or_insert_with(
            th,
            |&s| {
                let si = s as usize;
                hashes_ref[si] == hash && dicts.eq_ref(keys_ref[si], key)
            },
            |&s| table_hash(hashes_ref[s as usize]),
            || next_idx,
        );
        let slot = idx as usize;
        if inserted {
            self.keys.push(key);
            self.hashes.push(hash);
            for k in rider_kinds {
                self.riders.push(RiderState::for_kind(k));
            }
            for _ in 0..self.num_distincts {
                self.distinct_counts.push(0);
                if self.collect_values {
                    self.distinct_values.push(Vec::new());
                }
            }
            if table_peak > 0 && old_table_bytes > 0 {
                tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))?;
            }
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
            let Some(slot) =
                self.try_leaf_slot(chunk.keys[i], chunk.hashes[i], rider_kinds, dicts, tracked)?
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

    /// Appends one unique [`DistinctScalar`] into group `slot` for `Partial`
    /// mode, pre-admitting vector growth and scalar heap bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    fn try_add_distinct_value(
        &mut self,
        slot: usize,
        distinct_idx: usize,
        scalar: DistinctScalar,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        let idx = slot * self.num_distincts + distinct_idx;
        let base = base_bytes.saturating_add(self.allocated_bytes() - self.distinct_val_bytes);
        push_admitted_vec_with(
            &mut self.distinct_values[idx],
            scalar.extra_heap_bytes(),
            &mut self.distinct_val_bytes,
            base,
            tracked,
            || scalar,
        )?;
        self.distinct_counts[idx] = self.distinct_counts[idx].saturating_add(1);
        Ok(())
    }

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
#[expect(
    clippy::too_many_arguments,
    reason = "batched dict fold passing chunks, distinct index, merge table, riders, dicts, dedup ctx, and table reservation"
)]
pub(super) fn fold_dict_partition_into_table<V: DistinctValue>(
    chunks: &[Vec<DictDistinctPair<V>>],
    filter: DistinctOwnerFilter,
    scratch: &mut PairScratch<DictDedupScratch<V>>,
    d_idx: usize,
    table: &mut DictMergeTable,
    rider_kinds: &[RiderKind],
    collect_values: bool,
    dicts: &DictRegistry,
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

    if !collect_values {
        dedup_dict_partition_counts(chunks, filter, scratch, dicts, ctx, |gk, gh, delta| {
            let Some(slot) = table.try_leaf_slot(gk, gh, rider_kinds, dicts, table_tracked)? else {
                return Ok(());
            };
            table.add_distinct_count(slot, d_idx, delta);
            #[cfg(test)]
            DICT_EMITTED_GROUP_BATCHES.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })?;
        #[cfg(test)]
        {
            let fold_lookups = table.group_table_lookups().saturating_sub(lookups_before);
            DICT_MERGE_TABLE_FOLD_LOOKUPS.fetch_add(fold_lookups, Ordering::Relaxed);
        }
        return Ok(());
    }

    let owner_region_bytes = scratch.budget;
    let (dedup, dedup_tracked) = scratch.dictionary(ctx.memory_pool, ctx.phase_grant, true)?;
    #[cfg(test)]
    let alloc_after_init = dedup.allocated_bytes();
    let fold_cfg = OwnerFoldConfig {
        arena: ctx.arena,
        hasher: ctx.hasher,
        cancel: ctx.cancel,
        max_pair_slots: dedup.seen.capacity(),
        filter_by_group_hash: false,
        partial_region_bytes: Some(owner_region_bytes),
    };
    let dict_cfg = DictOwnerFoldConfig {
        cfg: fold_cfg,
        dicts,
    };
    let mut acc_bytes = 0usize;
    let fold_res = fold_dict_owner_region_subsplit(
        chunks,
        filter,
        &dict_cfg,
        dedup,
        dedup_tracked,
        &mut acc_bytes,
        &mut |pairs, tr, dedup_bytes| {
            let mut leaf_values = DictLocalGroupValues::new();
            for &entry in pairs {
                let payload = entry.val.scalar_extra_heap_bytes(ctx.arena);
                leaf_values.try_add_value(
                    entry.key,
                    payload,
                    || entry.val.to_scalar(ctx.arena),
                    dicts,
                    ctx.hasher,
                    tr,
                    dedup_bytes,
                )?;
            }
            leaf_values.release_cache();
            leaf_values.emit_into(ctx.cancel, |gk, gh, scalars| {
                let Some(slot) = table.try_leaf_slot(gk, gh, rider_kinds, dicts, table_tracked)?
                else {
                    return Ok(());
                };
                #[cfg(test)]
                DICT_EMITTED_GROUP_BATCHES.fetch_add(1, Ordering::Relaxed);
                for scalar in scalars {
                    let payload_bytes = scalar.extra_heap_bytes();
                    table.try_add_distinct_value(slot, d_idx, scalar, table_tracked, 0)?;
                    if payload_bytes > 0 {
                        tr.shrink_up_to(payload_bytes);
                    }
                }
                Ok(())
            })?;
            tr.sync_exact(dedup_bytes)?;
            Ok(0)
        },
    );
    #[cfg(test)]
    if dedup.allocated_bytes() > alloc_after_init {
        OWNER_TABLE_GROWTH_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
    fold_res?;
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
    let mut tracked = TrackedReservation::for_merge_work(
        "FusedDistinct::merge_dict_partition",
        ctx.memory_pool,
        ctx.phase_grant,
    );
    tracked.sync_exact(DictMergeTable::estimate_capacity_bytes(
        capacity,
        riders,
        ctx.num_distincts,
        partial,
    ))?;
    let mut table = DictMergeTable::with_capacity(capacity, riders, ctx.num_distincts, partial);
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
        table.clear();
        table.prefix = Some(prefix);
        tracked.sync_exact(table.allocated_bytes())?;
        for chunk in &rider_chunks {
            table.merge_rider_chunk(chunk, ctx.rider_kinds, ctx.dicts, &mut tracked, ctx.cancel)?;
            if table.overflowed {
                break;
            }
        }
        let filter = if prefix.bits == 0 {
            DistinctOwnerFilter::root(plan.radix_shift())
        } else {
            DistinctOwnerFilter::with_group_and_root_pair(prefix, plan.radix_shift())
        };
        for &(idx, ref chunks) in &distinct_chunks {
            if table.overflowed {
                break;
            }
            match chunks {
                DictDistinctPartitionChunks::I32(runs) => fold_dict_partition_into_table(
                    runs,
                    filter,
                    &mut scratch.i32s,
                    idx,
                    &mut table,
                    ctx.rider_kinds,
                    partial,
                    ctx.dicts,
                    &dedup,
                    &mut tracked,
                )?,
                DictDistinctPartitionChunks::I64(runs) => fold_dict_partition_into_table(
                    runs,
                    filter,
                    &mut scratch.i64s,
                    idx,
                    &mut table,
                    ctx.rider_kinds,
                    partial,
                    ctx.dicts,
                    &dedup,
                    &mut tracked,
                )?,
                DictDistinctPartitionChunks::U64(runs) => fold_dict_partition_into_table(
                    runs,
                    filter,
                    &mut scratch.u64s,
                    idx,
                    &mut table,
                    ctx.rider_kinds,
                    partial,
                    ctx.dicts,
                    &dedup,
                    &mut tracked,
                )?,
                DictDistinctPartitionChunks::Bytes(runs) => fold_dict_partition_into_table(
                    runs,
                    filter,
                    &mut scratch.bytes,
                    idx,
                    &mut table,
                    ctx.rider_kinds,
                    partial,
                    ctx.dicts,
                    &dedup,
                    &mut tracked,
                )?,
            }
        }
        if table.overflowed {
            if !prefix.can_refine() {
                return Err(DataFusionError::ResourcesExhausted(
                    "dictionary group route bits exhausted".to_owned(),
                ));
            }
            next = Some(prefix.refine_child(0));
        } else {
            if !table.keys.is_empty() {
                emit(table.try_drain_groups(&mut tracked, ctx.cancel)?)?;
            }
            next = prefix.next_after_subtree();
        }
    }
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
    #[cfg(test)]
    pub(super) diagnostics: Option<Arc<GroupedMergeDiagnostics>>,
}

/// Schedules whole dictionary partitions largest first. Only a full table refines a route.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or merge failure.
pub(super) fn run_dict_grouped_merge(
    part_riders: Vec<Vec<DictRiderChunk>>,
    part_distincts: Vec<Vec<Option<DictDistinctPartitionChunks>>>,
    indices: TrackedReservation,
    merge_spec: GroupedMergeSpec,
    merge_resources: GroupedMergeResources<'_>,
    dicts: Arc<DictRegistry>,
) -> DataFusionResult<(Vec<DictMergedGroup>, GroupReservations)> {
    type DictGroupedPartitionWork = (
        Vec<DictRiderChunk>,
        Vec<(usize, DictDistinctPartitionChunks)>,
    );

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
        #[cfg(test)]
        diagnostics,
    } = merge_resources;
    let mut schedule = TrackedReservation::new("FusedDistinct::schedule", &memory_pool);
    let mut staging = TrackedReservation::new("FusedDistinct::schedule_staging", &memory_pool);
    let mut sized_parts: Vec<(usize, usize, DictGroupedPartitionWork)> =
        schedule_vec(&mut staging, part_riders.len())?;
    for (rcs, dcs) in part_riders.into_iter().zip(part_distincts) {
        let mut distinct_vec: Vec<(usize, DictDistinctPartitionChunks)> =
            schedule_vec(&mut schedule, dcs.iter().flatten().count())?;
        distinct_vec.extend(
            dcs.into_iter()
                .enumerate()
                .filter_map(|(i, c)| c.map(|v| (i, v))),
        );
        if !rcs.is_empty() || !distinct_vec.is_empty() {
            let pairs = distinct_vec.iter().map(|(_, c)| c.total_pairs()).sum();
            let rows = rcs.iter().map(DictRiderChunk::len).sum();
            sized_parts.push((pairs, rows, (rcs, distinct_vec)));
        }
    }
    drop(indices);
    sized_parts.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let group_bytes =
        |n| DictMergeTable::working_bytes(n, rider_kinds.len(), num_distincts, mode.is_partial());
    let GroupedMergePlan {
        grant: phase_grant,
        share: owner_share,
        heap_capacity,
    } = grouped_merge_grant(
        &memory_pool,
        &sized_parts,
        cpu_budget,
        group_bytes,
        (
            |n| {
                owner_region_retained_bytes_for_sizes(
                    n,
                    size_of::<DictDistinctPair<ArenaStr>>(),
                    size_of::<DictCodeRef>(),
                    DICT_LOCAL_SLOT_CACHE_SLOTS * size_of::<DictCodeSlotEntry>(),
                )
                .saturating_add(payload.largest)
            },
            payload.total,
        ),
        effective_top_k.map(|tk| (tk, DictBoundedTopKHeap::entry_bytes())),
    )?;
    #[cfg(test)]
    if let Some(diag) = &diagnostics {
        diag.dict_grant_bytes
            .store(phase_grant.admitted_bytes(), Ordering::Relaxed);
    }
    #[cfg(test)]
    if let Some(diag) = &diagnostics {
        diag.owners
            .store(phase_grant.active_owners(), Ordering::Relaxed);
    }
    let mut work_items = MergeQueue::new(&memory_pool, sized_parts.len())?;
    let mut sizes = [0; 4];
    for (_, _, part) in sized_parts {
        for (_, column) in &part.1 {
            column.include_layout(&mut sizes);
        }
        work_items.push(part)?;
    }
    drop(staging);
    if work_items.items.is_empty() {
        return Ok((Vec::new(), GroupReservations::new(&memory_pool)));
    }

    let num_merge_workers = phase_grant.active_owners();
    let arena_c = Arc::clone(&arena);
    let dicts_c = Arc::clone(&dicts);
    let pool_c = Arc::clone(&memory_pool);
    let ingest_c = Arc::clone(&ingest_pool);
    let rider_kinds_c = Arc::clone(&rider_kinds);
    let phase_grant_c = phase_grant;
    #[cfg(test)]
    let diagnostics_c = diagnostics.clone();

    let mut worker_outputs: MergeQueue<(Vec<DictMergedGroup>, GroupReservations)> =
        run_bounded_merge_workers_sync(
            work_items,
            num_merge_workers,
            cancel,
            "dict grouped distinct merge",
            move |queue, cancel_c| {
                let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                let mut local_groups: Vec<DictMergedGroup> = Vec::new();
                let mut local_output_res =
                    TrackedReservation::new("FusedDistinct::dict_worker_output", &pool_c);
                let mut topk_res = effective_top_k
                    .map(|_| TrackedReservation::within_grant(Arc::clone(&phase_grant_c)));
                let mut topk_heap = effective_top_k
                    .zip(topk_res.as_mut())
                    .map(|(tk, res)| {
                        DictBoundedTopKHeap::try_new(
                            tk,
                            &dicts_c,
                            heap_capacity,
                            phase_grant_c.owner_share().bytes(),
                            res,
                            0,
                        )
                    })
                    .transpose()?;
                let mut scratch =
                    DictFoldScratch::with_payload(sizes, owner_share.bytes() / 2, payload.largest);

                loop {
                    if cancel_c.is_cancelled() {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    let Some(item) = queue
                        .lock()
                        .map_err(|_| {
                            DataFusionError::Execution("merge queue lock poisoned".into())
                        })?
                        .next()
                    else {
                        break;
                    };

                    let stream_ctx = DictMergeContext {
                        rider_kinds: &rider_kinds_c,
                        num_distincts,
                        mode,
                        arena: &arena_c,
                        dicts: &dicts_c,
                        hasher: &hasher,
                        memory_pool: &pool_c,
                        ingest_res: Some(&ingest_c),
                        cancel: Some(&cancel_c),
                        owner_share,
                        phase_grant: Some(&phase_grant_c),
                    };

                    let emit = |merged_groups: Vec<DictMergedGroup>| -> DataFusionResult<()> {
                        if let (Some(heap), Some(res)) = (topk_heap.as_mut(), topk_res.as_mut()) {
                            #[cfg(test)]
                            if let Some(diag) = &diagnostics_c {
                                diag.dict_top_k_leaves.fetch_add(1, Ordering::Relaxed);
                            }
                            heap.try_offer_all(merged_groups, res, 0, Some(&cancel_c))?;
                            res.sync_exact(heap.allocated_bytes())?;
                        } else if !merged_groups.is_empty() {
                            extend_dict_groups(
                                &mut local_groups,
                                merged_groups,
                                &mut local_output_res,
                            )?;
                        }
                        Ok(())
                    };
                    let (rc, dc) = item;
                    #[cfg(test)]
                    let before = SCRATCH_BUILDS.get();
                    #[cfg(test)]
                    ORDINARY_FOLDS.set(ORDINARY_FOLDS.get() + 1);
                    merge_dict_partition(rc, dc, &stream_ctx, partition_plan, &mut scratch, emit)?;
                    #[cfg(test)]
                    if let Some(diag) = &diagnostics_c {
                        diag.partitions.fetch_add(1, Ordering::Relaxed);
                        diag.scratch_builds
                            .fetch_add(SCRATCH_BUILDS.get() - before, Ordering::Relaxed);
                    }
                }

                if let (Some(heap), Some(mut res)) = (topk_heap, topk_res) {
                    let winners = heap.try_into_sorted_groups(Some(&cancel_c))?;
                    res.transfer_retained_groups(dict_merged_groups_bytes(&winners), &pool_c)?;
                    let retained = GroupReservations::single(&pool_c, res)?;
                    Ok((winners, retained))
                } else {
                    let retained = if local_output_res.reserved_bytes() > 0 {
                        GroupReservations::single(&pool_c, local_output_res)?
                    } else {
                        GroupReservations::new(&pool_c)
                    };
                    Ok((local_groups, retained))
                }
            },
        )?;
    drop(schedule);

    if let Some(tk) = effective_top_k {
        let mut final_res =
            TrackedReservation::new("FusedDistinct::dict_final_top_k", &memory_pool);
        let expected = worker_outputs
            .items
            .iter()
            .map(|(groups, _)| groups.len())
            .sum();
        let mut final_heap = DictBoundedTopKHeap::try_new(
            tk,
            &dicts,
            expected,
            owner_share.bytes(),
            &mut final_res,
            0,
        )?;
        for (lg, w_res) in worker_outputs.items.drain(..) {
            final_heap.try_offer_all(lg, &mut final_res, 0, cancel)?;
            drop(w_res);
            final_res.sync(final_heap.allocated_bytes())?;
        }
        let winners = final_heap.try_into_final_groups(cancel)?;
        final_res.sync_exact(dict_merged_groups_bytes(&winners))?;
        return Ok((winners, GroupReservations::single(&memory_pool, final_res)?));
    }

    let total_groups: usize = worker_outputs.items.iter().map(|(lg, _)| lg.len()).sum();
    let mut combined_spine_res =
        TrackedReservation::new("FusedDistinct::dict_combined_spine", &memory_pool);
    combined_spine_res.try_grow_to(total_groups.saturating_mul(size_of::<DictMergedGroup>()))?;
    let mut all_groups = Vec::with_capacity(total_groups);
    let slots = worker_outputs
        .items
        .iter()
        .map(|(_, r)| r.len())
        .sum::<usize>()
        + 1;
    let mut group_reservations = GroupReservations::with_capacity(&memory_pool, slots)?;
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
