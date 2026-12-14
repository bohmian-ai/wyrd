/// Execution context for [`merge_partials_parallel_radix`].
struct RadixMergeCtx<'a> {
    /// Immutable grouped-scan specification.
    spec: &'a Arc<FusedDictGroupSpec>,
    /// Configured parallel worker budget (`target_partitions`).
    target_partitions: usize,
    /// Optional count-descending Top-K contract.
    top_k: Option<DictTopKSpec>,
    /// Optional `HAVING COUNT(*) >= min_count` lower bound.
    having_count_floor: Option<DictHavingCountFloor>,
    /// Optional REQ-011 work-diagnostic counters.
    work_diag: Option<&'a DictWorkDiagnosticCounts>,
    /// Optional cooperative cancellation token.
    cancel: Option<&'a CancellationToken>,
    /// Query memory pool governing scatter and merge reservations.
    pool: &'a Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// Optional barrier awaited by merge workers after admitting destination
    /// memory so tests can trigger in-flight radix merge cancellation.
    #[cfg(test)]
    merge_barrier: Option<Arc<tokio::sync::Barrier>>,
    /// Optional diagnostic counters proving destination table reuse and
    /// recursive subdivision in unit tests.
    #[cfg(test)]
    merge_stats: Option<Arc<RadixMergeStats>>,
}

/// Target destination byte budget per radix partition before increasing
/// partition fanout beyond `target_partitions` for full-output merges.
const TARGET_RADIX_PART_BYTES: usize = 16 * 1024 * 1024;

/// Tighter per-partition byte target when immediate per-partition Top-K
/// pruning is active, keeping simultaneous worker destination memory small
/// even when the underlying memory pool reports an unknown limit.
const TARGET_TOPK_RADIX_PART_BYTES: usize = 4 * 1024 * 1024;

/// Floor on per-partition byte target for initial radix fanout so small inputs
/// or tight pools do not over-fragment into thousands of empty partitions.
const MIN_RADIX_PART_BYTES: usize = 256 * 1024;

/// Minimum working-memory slice per merge worker before reducing merge
/// concurrency below `target_partitions` under a tight finite memory pool.
const MIN_MERGE_DEST_BYTES: usize = 64 * 1024;

/// Minimum entries in a radix leaf before stopping recursive in-place
/// subdivision (prevents degenerate 1-row batches while keeping leaf working
/// sets tiny).
const MIN_SUBDIV_ENTRIES: usize = 64;

/// Maximum radix partition fanout (bounding scatter bucket headers to `<= 96 KiB`).
const MAX_RADIX_PARTITIONS: usize = 4_096;

/// Starting bit position (`24`) for radix partitioning and recursive
/// subdivision on cached 64-bit hashes.
///
/// Strictly disjoint from `FlatTagTable`'s 7-bit SIMD H2 tag (`hash >> 57`,
/// bits `57..=63`) and from low bucket-index bits (`0..24`, up to 16M buckets),
/// preserving full 7-bit H2 SIMD filtering at every partition fanout
/// (`1..=4,096`).
const RADIX_HASH_BIT_OFFSET: u32 = 24;

/// Exclusive upper bit bound (`57`) for radix partitioning and recursive
/// subdivision, guaranteeing bits `57..=63` (`hash >> 57`) are never
/// constrained by partition index or subdivision depth.
const RADIX_HASH_BIT_END: u32 = 57;

/// Maximum number of disjoint hash bits available for initial radix
/// partitioning plus recursive subdivision (`57 - 24 = 33` bits).
const RADIX_HASH_MAX_BITS: u32 = RADIX_HASH_BIT_END - RADIX_HASH_BIT_OFFSET;

const _: () = {
    const FLAT_TAG_TABLE_H1_BIT_END: u32 = 16;
    const FLAT_TAG_TABLE_H2_BIT_START: u32 = 57;

    assert!(MAX_RADIX_PARTITIONS.is_power_of_two());
    assert!(RADIX_HASH_BIT_OFFSET >= FLAT_TAG_TABLE_H1_BIT_END);
    assert!(RADIX_HASH_BIT_END <= FLAT_TAG_TABLE_H2_BIT_START);
    assert!(RADIX_HASH_BIT_OFFSET + MAX_RADIX_PARTITIONS.trailing_zeros() <= RADIX_HASH_BIT_END);
    assert!(RADIX_HASH_BIT_OFFSET + RADIX_HASH_MAX_BITS == RADIX_HASH_BIT_END);
};

/// Maps a 64-bit cached key `hash` to its radix partition bucket in
/// `0..num_parts` (`num_parts` power-of-two `<= MAX_RADIX_PARTITIONS`) using
/// disjoint middle bits starting at [`RADIX_HASH_BIT_OFFSET`], never
/// constraining `FlatTagTable`'s H2 tag (`hash >> 57`).
#[inline]
#[must_use]
fn radix_partition_index(hash: u64, num_parts: usize) -> usize {
    if num_parts <= 1 {
        return 0;
    }
    let mask = u64::try_from(num_parts - 1).unwrap_or(0);
    usize::try_from((hash >> RADIX_HASH_BIT_OFFSET) & mask).unwrap_or(0)
}

/// Returns the 64-bit hash bit position for recursive subdivision step
/// `used_bits` (`0..RADIX_HASH_MAX_BITS`), strictly within
/// `RADIX_HASH_BIT_OFFSET..RADIX_HASH_BIT_END`.
#[inline]
#[must_use]
const fn radix_subdiv_bit_pos(used_bits: u32) -> u32 {
    RADIX_HASH_BIT_OFFSET + used_bits
}

/// Cooperative cancellation poll stride inside scatter loops (`4096 - 1`).
const SCATTER_CANCEL_POLL_MASK: usize = 4_095;

/// Partitions `selected` in-place into `[0..mid]` (`bit == 0`) and `[mid..]`
/// (`bit == 1`) on bit `bit_pos` of each entry's cached 64-bit hash with zero
/// heap allocations, polling `cancel` cooperatively every 4,096 steps.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
fn partition_selected_in_place(
    sources: &[DictGroupAccumulator],
    selected: &mut [(u32, u32)],
    bit_pos: u32,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<usize> {
    let mut lo = 0_usize;
    let mut hi = selected.len();
    let mut steps = 0_usize;
    while lo < hi {
        if (steps & SCATTER_CANCEL_POLL_MASK) == 0
            && cancel.is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        steps = steps.saturating_add(1);
        let (src_u32, grp_u32) = selected[lo];
        let hash = sources[src_u32 as usize].group_hash(grp_u32 as usize);
        if ((hash >> bit_pos) & 1) == 0 {
            lo += 1;
        } else {
            hi -= 1;
            selected.swap(lo, hi);
        }
    }
    Ok(lo)
}

/// Output produced by one bounded radix merge worker.
enum MergeWorkerOutput {
    /// Compacted `<= limit` Top-K winner accumulator + its reservation.
    TopK(Option<Box<(DictGroupAccumulator, FusedReservation)>>),
    /// Immediately emitted key-disjoint [`RecordBatch`]es for full-output mode
    /// paired with their query-owned [`FusedReservation`].
    Batches(Vec<RecordBatch>, FusedReservation),
}

/// Owned radix scatter bucket slot claimed exclusively by one merge worker.
type RadixBucketSlot = std::sync::Mutex<Option<Vec<(u32, u32)>>>;

/// Per-worker reusable merge state passed through [`merge_partition_bounded`].
struct MergeWorkerState<'a> {
    /// Immutable worker-local partial accumulators being merged.
    sources: &'a [DictGroupAccumulator],
    /// Immutable grouped-scan specification.
    spec: &'a FusedDictGroupSpec,
    /// Optional per-partition Top-K spec (`None` in full-output / `Partial` mode).
    per_part_top_k: Option<DictTopKSpec>,
    /// Optional per-partition `HAVING COUNT(*) >= min_count` lower bound
    /// (`None` in `Partial` mode).
    per_part_having_floor: Option<DictHavingCountFloor>,
    /// Optional REQ-011 work-diagnostic counters.
    work_diag: Option<&'a DictWorkDiagnosticCounts>,
    /// Optional cooperative cancellation token.
    cancel: Option<&'a CancellationToken>,
    /// Query memory pool.
    pool: &'a Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// Maximum working-memory slice for [`Self::dest_acc`] before recursively
    /// subdividing `selected` in-place on the next hash bit.
    worker_budget: usize,
    /// Single bounded destination accumulator reused across all radix
    /// partitions and sub-partitions claimed by this worker.
    dest_acc: DictGroupAccumulator,
    /// Flat generation-stamped dictionary-slot remap scratch reused across all
    /// partitions and sub-partitions claimed by this worker.
    slot_remap: MergeSlotRemapScratch,
    /// Query-owned reservation backing [`Self::dest_acc`] and [`Self::slot_remap`].
    dest_res: FusedReservation,
    /// Worker-local compacted Top-K accumulator (used only when
    /// `per_part_top_k.is_some()`).
    worker_winners: Option<(DictGroupAccumulator, FusedReservation)>,
    /// Immediately emitted key-disjoint output batches (used only when
    /// `per_part_top_k.is_none()`).
    local_batches: Vec<RecordBatch>,
    /// Query-owned reservation retaining [`Self::local_batches`] bytes until
    /// handed to the output stream and yielded/dropped.
    local_batches_res: FusedReservation,
    /// Total Arrow memory bytes currently charged on [`Self::local_batches_res`].
    local_batches_bytes: usize,
    /// Optional test statistics collector.
    #[cfg(test)]
    stats: Option<&'a RadixMergeStats>,
}

impl MergeWorkerState<'_> {
    /// Syncs [`Self::dest_res`] to the exact live bytes of [`Self::dest_acc`]
    /// plus [`Self::slot_remap`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
    /// rejects the reservation adjustment.
    fn sync_dest_res(&mut self) -> DataFusionResult<()> {
        self.dest_res.sync_exact(
            self.dest_acc
                .allocated_bytes()
                .saturating_add(self.slot_remap.allocated_bytes()),
        )
    }
}

/// Attempts to split `selected` in-place on the first disjoint hash bit in
/// `used_bits..RADIX_HASH_MAX_BITS` that produces two non-empty halves, then
/// recursively merges both halves via [`merge_partition_bounded`].
///
/// Returns `Ok(true)` if a split occurred and both halves completed, or
/// `Ok(false)` if no remaining hash bit could partition `selected`.
///
/// # Errors
///
/// Propagates cancellation, memory exhaustion, or merge/emission errors from
/// either recursive half.
fn try_subdivide_and_merge(
    selected: &mut [(u32, u32)],
    used_bits: u32,
    #[cfg(test)] depth: usize,
    state: &mut MergeWorkerState<'_>,
) -> DataFusionResult<bool> {
    if selected.len() <= MIN_SUBDIV_ENTRIES || used_bits >= RADIX_HASH_MAX_BITS {
        return Ok(false);
    }
    let mut cur_bits = used_bits;
    while cur_bits < RADIX_HASH_MAX_BITS {
        let bit_pos = radix_subdiv_bit_pos(cur_bits);
        cur_bits += 1;
        let mid = partition_selected_in_place(state.sources, selected, bit_pos, state.cancel)?;
        if mid > 0 && mid < selected.len() {
            #[cfg(test)]
            if let Some(stats) = state.stats {
                stats.subdivisions.fetch_add(1, Ordering::Relaxed);
                stats.max_depth.fetch_max(depth + 1, Ordering::Relaxed);
            }
            let (left, right) = selected.split_at_mut(mid);
            merge_partition_bounded(
                left,
                cur_bits,
                #[cfg(test)]
                (depth + 1),
                state,
            )?;
            merge_partition_bounded(
                right,
                cur_bits,
                #[cfg(test)]
                (depth + 1),
                state,
            )?;
            return Ok(true);
        }
    }
    Ok(false)
}

impl MergeWorkerState<'_> {
    /// Lazily prepares `self.slot_remap` against `self.sources`, pre-admitting
    /// its scratch footprint on `self.dest_res`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `self.dest_res`
    /// rejects the remap scratch reservation.
    fn ensure_slot_remap(&mut self) -> DataFusionResult<()> {
        if self.slot_remap.is_empty() {
            let remap_bytes = MergeSlotRemapScratch::required_bytes(self.sources);
            if remap_bytes > 0 {
                self.dest_res
                    .sync_exact(self.dest_acc.allocated_bytes().saturating_add(remap_bytes))?;
                self.slot_remap.prepare(self.sources);
                self.sync_dest_res()?;
            }
        }
        Ok(())
    }

    /// Compacts `self.dest_acc` to Top-K `tk`, resets `self.dest_acc` while
    /// retaining capacity, and folds the compacted winners into
    /// `self.worker_winners`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] or propagates any
    /// compaction/merge error.
    fn finish_top_k_partition(&mut self, tk: DictTopKSpec) -> DataFusionResult<()> {
        if self.dest_acc.is_empty() {
            return Ok(());
        }
        let mut compact_res = FusedReservation::new("FusedDictGroupExec[merge_winners]", self.pool);
        let compact = self.dest_acc.compact_to_top_k(
            tk,
            self.per_part_having_floor,
            Some(self.pool),
            &mut compact_res,
        )?;
        self.dest_acc.clear_retain_capacity();
        self.sync_dest_res()?;

        if compact.is_empty() {
            return Ok(());
        }
        match self.worker_winners.as_mut() {
            None => {
                // Hand off `compact` and its dedicated `compact_res` directly:
                // zero uncharged gap and zero 2x double-charge.
                self.worker_winners = Some((compact, compact_res));
            }
            Some((winners_acc, winners_res)) => {
                let compact_bytes = compact.allocated_bytes();
                let reg_growth = winners_acc
                    .registry_growth_bytes(compact.registry().dicts().len())
                    .saturating_add(compact.registry().varbinview_bytes());
                let ext_hint = if winners_acc.has_extremum() {
                    compact_bytes
                } else {
                    0
                };
                let merge_budget = winners_acc
                    .allocated_bytes()
                    .saturating_add(winners_acc.worst_case_growth_bytes_for_lengths(
                        compact.len(),
                        compact.out_of_line_key_lengths(),
                    ))
                    .saturating_add(reg_growth)
                    .saturating_add(ext_hint);
                winners_res.sync_exact(merge_budget)?;
                winners_acc.merge_from(compact)?;
                drop(compact_res);
                winners_res.sync_exact(winners_acc.allocated_bytes())?;
                if winners_acc.len() > tk.limit.saturating_mul(2) {
                    let mut pruned_res =
                        FusedReservation::new("FusedDictGroupExec[merge_winners]", self.pool);
                    let pruned = winners_acc.compact_to_top_k(
                        tk,
                        self.per_part_having_floor,
                        Some(self.pool),
                        &mut pruned_res,
                    )?;
                    *winners_acc = pruned;
                    *winners_res = pruned_res;
                }
            }
        }
        Ok(())
    }

    /// Emits `self.dest_acc` as a full-output batch, falling back to in-place
    /// subdivision if output admission hits `ResourcesExhausted`, then clears
    /// `self.dest_acc` retaining capacity.
    ///
    /// # Errors
    ///
    /// Propagates any cancellation, emission, or unrecoverable memory-pool
    /// error.
    fn finish_full_output_partition(
        &mut self,
        selected: &mut [(u32, u32)],
        used_bits: u32,
        est_bytes: usize,
        #[cfg(test)] depth: usize,
    ) -> DataFusionResult<()> {
        if !self.dest_acc.is_empty() {
            match self.dest_acc.emit_batch_with_reservation(
                &EmitBatchOpts {
                    output_schema: &self.spec.output_schema,
                    key_output_type: &self.spec.key_output_type,
                    output_mode: self.spec.output_mode,
                    top_k: None,
                    having_count_floor: self.per_part_having_floor,
                    work_diag: self.work_diag,
                },
                Some(self.pool),
                Some((&mut self.local_batches_res, self.local_batches_bytes)),
            ) {
                Ok(batch) => {
                    if batch.num_rows() > 0 {
                        self.local_batches_bytes = self
                            .local_batches_bytes
                            .saturating_add(batch.get_array_memory_size());
                        self.local_batches.push(batch);
                    }
                }
                Err(err) if matches!(err, DataFusionError::ResourcesExhausted(_)) => {
                    // Release this oversized destination table and subdivide
                    // `selected` so a smaller working table leaves room for
                    // emitted output batches under tight/opaque pools.
                    let next_budget = (est_bytes / 2).max(1);
                    self.dest_acc = DictGroupAccumulator::new(&self.spec.aggs);
                    self.sync_dest_res()?;
                    self.worker_budget = self.worker_budget.min(next_budget);
                    if try_subdivide_and_merge(
                        selected,
                        used_bits,
                        #[cfg(test)]
                        depth,
                        self,
                    )? {
                        return Ok(());
                    }
                    return Err(err);
                }
                Err(err) => return Err(err),
            }
        }
        self.dest_acc.clear_retain_capacity();
        self.sync_dest_res()
    }
}

/// Merges `selected` into `state.dest_acc`, recursively subdividing `selected`
/// in-place on successive bits of each group's cached 64-bit hash whenever the
/// estimated destination size exceeds `state.worker_budget`.
///
/// After each key-disjoint leaf partition finishes merging, compacts Top-K
/// winners (or emits the finished [`RecordBatch`] in full-output mode) and
/// calls [`DictGroupAccumulator::clear_retain_capacity`] so `state.dest_acc` is
/// reused across every partition without reallocating.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::ResourcesExhausted`] if the memory pool rejects
/// pre-admission, or propagates any merge/emission error.
fn merge_partition_bounded(
    selected: &mut [(u32, u32)],
    used_bits: u32,
    #[cfg(test)] depth: usize,
    state: &mut MergeWorkerState<'_>,
) -> DataFusionResult<()> {
    if selected.is_empty() {
        return Ok(());
    }
    if state.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    state.ensure_slot_remap()?;
    let (est_bytes, arena_hint) = state.dest_acc.estimate_reused_dest_bytes_cancellable(
        state.sources,
        selected,
        &mut state.slot_remap,
        state.cancel,
    )?;

    // Recursively subdivide in-place (zero heap allocations) whenever this
    // partition's component-wise estimated working set exceeds this worker's
    // bounded slice.
    if est_bytes > state.worker_budget
        && try_subdivide_and_merge(
            selected,
            used_bits,
            #[cfg(test)]
            depth,
            state,
        )?
    {
        return Ok(());
    }

    // Leaf merge into this worker's single reused bounded destination table.
    // `est_bytes` is already the exact component-wise peak against retained
    // capacities of `state.dest_acc`.
    if let Err(err) = state.dest_res.sync_exact(est_bytes) {
        if matches!(err, DataFusionError::ResourcesExhausted(_)) {
            let next_budget = (est_bytes / 2).max(1);
            if state.dest_acc.allocated_bytes() > next_budget {
                state.dest_acc = DictGroupAccumulator::new(&state.spec.aggs);
                state.sync_dest_res()?;
            }
            state.worker_budget = state.worker_budget.min(next_budget);
            if try_subdivide_and_merge(
                selected,
                used_bits,
                #[cfg(test)]
                depth,
                state,
            )? {
                return Ok(());
            }
        }
        return Err(err);
    }

    let is_derived_fp = state.dest_acc.is_derived_fp()
        || state
            .sources
            .iter()
            .any(DictGroupAccumulator::is_derived_fp);
    let grew = state
        .dest_acc
        .reserve_for_empty_merge(selected.len(), arena_hint, is_derived_fp);
    #[cfg(test)]
    if let Some(stats) = state.stats {
        stats.leaf_merges.fetch_add(1, Ordering::Relaxed);
        if grew {
            stats.dest_table_grows.fetch_add(1, Ordering::Relaxed);
        }
    }
    #[cfg(not(test))]
    let _ = grew;

    state
        .dest_acc
        .merge_selected_from_cancellable_with_scratch(
            state.sources,
            selected,
            &mut state.slot_remap,
            state.cancel,
        )?;
    state.sync_dest_res()?;

    if let Some(tk) = state.per_part_top_k {
        state.finish_top_k_partition(tk)
    } else {
        state.finish_full_output_partition(
            selected,
            used_bits,
            est_bytes,
            #[cfg(test)]
            depth,
        )
    }
}

/// Resolves per-partition Top-K and `HAVING` count-floor pushdowns that are
/// sound to apply independently on key-disjoint radix partitions.
fn resolve_radix_pushdowns(
    spec: &FusedDictGroupSpec,
    top_k: Option<DictTopKSpec>,
    having_count_floor: Option<DictHavingCountFloor>,
) -> (Option<DictTopKSpec>, Option<DictHavingCountFloor>) {
    if spec.output_mode == AggregateOutputMode::Partial {
        return (None, None);
    }
    let is_count_agg = |idx: usize| {
        spec.aggs.get(idx).is_some_and(|a| {
            matches!(
                a,
                DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol
            )
        })
    };
    (
        top_k.filter(|tk| is_count_agg(tk.count_agg_idx)),
        having_count_floor.filter(|floor| is_count_agg(floor.count_agg_idx)),
    )
}

/// Owned scattered radix buckets and source partial accumulators produced by
/// [`scatter_partials_into_radix_buckets`].
struct ScatteredRadixPartials {
    /// Number of hash bits already consumed by the top-level radix scatter.
    initial_used_bits: u32,
    /// Shared read-only slice of worker-local partial accumulators.
    sources: Arc<Vec<DictGroupAccumulator>>,
    /// Reservations keeping `sources` accounted until merge finishes.
    source_reservations: Vec<FusedReservation>,
    /// Reservation governing the scattered `(src_idx, grp_idx)` bucket vectors.
    scatter_res: FusedReservation,
    /// Non-empty radix buckets claimed dynamically by merge workers.
    non_empty_buckets: Vec<RadixBucketSlot>,
}

/// Scatters worker-local partial accumulators into key-disjoint radix buckets
/// using cached 64-bit group hashes, pre-admitting exact scatter capacity on
/// `pool`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or
/// [`DataFusionError::ResourcesExhausted`] if scatter capacity exceeds `pool`.
///
/// # Panics
///
/// Panics if worker count or per-worker group count exceeds `u32::MAX`
/// (unreachable in memory).
fn scatter_partials_into_radix_buckets(
    partials: Vec<(DictGroupAccumulator, FusedReservation)>,
    target_partitions: usize,
    has_top_k: bool,
    cancel: Option<&CancellationToken>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<ScatteredRadixPartials> {
    let base_parts = target_partitions.max(1).next_power_of_two();
    let est_total_bytes: usize = partials.iter().map(|(acc, _)| acc.allocated_bytes()).sum();
    let target_part_bytes = match (has_top_k, pool.memory_limit()) {
        (true, MemoryLimit::Finite(limit)) => {
            let avail = limit.saturating_sub(pool.reserved());
            let slice = avail / target_partitions.max(1).saturating_mul(2);
            TARGET_TOPK_RADIX_PART_BYTES.min(slice.max(MIN_RADIX_PART_BYTES))
        }
        (true, _) => TARGET_TOPK_RADIX_PART_BYTES,
        (false, _) => TARGET_RADIX_PART_BYTES,
    };
    let byte_parts = est_total_bytes
        .div_ceil(target_part_bytes)
        .max(1)
        .next_power_of_two();
    let num_parts = base_parts.max(byte_parts).min(MAX_RADIX_PARTITIONS);
    let initial_used_bits = num_parts.trailing_zeros();

    let mut part_counts = vec![0_usize; num_parts];
    let mut total_entries = 0_usize;
    for (acc, _) in &partials {
        let acc_len = acc.len();
        total_entries = total_entries.saturating_add(acc_len);
        for idx in 0..acc_len {
            if (idx & SCATTER_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let p = radix_partition_index(acc.group_hash(idx), num_parts);
            part_counts[p] = part_counts[p].saturating_add(1);
        }
    }

    let mut scatter_res = FusedReservation::new("FusedDictGroupExec[radix_scatter]", pool);
    let scatter_bytes = total_entries
        .saturating_mul(size_of::<(u32, u32)>())
        .saturating_add(num_parts.saturating_mul(size_of::<Vec<(u32, u32)>>()));
    scatter_res.sync_exact(scatter_bytes)?;

    let mut source_accs: Vec<DictGroupAccumulator> = Vec::with_capacity(partials.len());
    let mut source_reservations: Vec<FusedReservation> = Vec::with_capacity(partials.len());
    let mut buckets: Vec<Vec<(u32, u32)>> =
        part_counts.into_iter().map(Vec::with_capacity).collect();

    for (src_idx, (acc, res)) in partials.into_iter().enumerate() {
        let src_u32 = u32::try_from(src_idx).expect("worker index fits in u32");
        let acc_len = acc.len();
        for grp_idx in 0..acc_len {
            if (grp_idx & SCATTER_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let p = radix_partition_index(acc.group_hash(grp_idx), num_parts);
            let grp_u32 = u32::try_from(grp_idx).expect("group index fits in u32");
            buckets[p].push((src_u32, grp_u32));
        }
        source_accs.push(acc);
        source_reservations.push(res);
    }

    let non_empty_buckets: Vec<RadixBucketSlot> = buckets
        .into_iter()
        .filter(|b| !b.is_empty())
        .map(|b| std::sync::Mutex::new(Some(b)))
        .collect();

    Ok(ScatteredRadixPartials {
        initial_used_bits,
        sources: Arc::new(source_accs),
        source_reservations,
        scatter_res,
        non_empty_buckets,
    })
}

/// Shared immutable state for parallel radix merge workers spawned by
/// [`merge_partials_parallel_radix`].
struct RadixMergeWorkerShared {
    /// Worker-local source partial accumulators.
    sources: Arc<Vec<DictGroupAccumulator>>,
    /// Non-empty radix buckets claimed via `cursor`.
    buckets: Arc<Vec<RadixBucketSlot>>,
    /// Next radix bucket index to claim.
    cursor: Arc<AtomicUsize>,
    /// Immutable grouped-scan specification.
    spec: Arc<FusedDictGroupSpec>,
    /// Optional per-partition Top-K spec.
    per_part_top_k: Option<DictTopKSpec>,
    /// Optional per-partition `HAVING` count floor.
    per_part_having_floor: Option<DictHavingCountFloor>,
    /// Optional REQ-011 work-diagnostic counters.
    work_diag: Option<DictWorkDiagnosticCounts>,
    /// Child cancellation token scoped to the merge phase.
    cancel: CancellationToken,
    /// Query memory pool.
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// Per-worker bounded destination working-set slice in bytes.
    worker_budget: usize,
    /// Number of hash bits already consumed by top-level scatter.
    initial_used_bits: u32,
    /// Optional test barrier synchronizing merge workers.
    #[cfg(test)]
    merge_barrier: Option<Arc<tokio::sync::Barrier>>,
    /// Optional test statistics recorder.
    #[cfg(test)]
    merge_stats: Option<Arc<RadixMergeStats>>,
}

/// Runs one radix merge worker, dynamically claiming buckets from
/// `shared.buckets`, merging each into a single reused bounded destination
/// table, and releasing destination scratch before returning winners/batches.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::Internal`] on mutex poisoning, or propagates any
/// memory-pool / merge / emission error.
async fn run_radix_merge_worker(
    worker_idx: usize,
    shared: Arc<RadixMergeWorkerShared>,
) -> DataFusionResult<MergeWorkerOutput> {
    let cancel_opt = Some(shared.cancel.clone());
    let mut state = MergeWorkerState {
        sources: &shared.sources,
        spec: &shared.spec,
        per_part_top_k: shared.per_part_top_k,
        per_part_having_floor: shared.per_part_having_floor,
        work_diag: shared.work_diag.as_ref(),
        cancel: cancel_opt.as_ref(),
        pool: &shared.pool,
        worker_budget: shared.worker_budget,
        dest_acc: DictGroupAccumulator::new(&shared.spec.aggs),
        slot_remap: MergeSlotRemapScratch::default(),
        dest_res: FusedReservation::new(
            format!("FusedDictGroupExec[merge_dest:{worker_idx}]"),
            &shared.pool,
        ),
        worker_winners: None,
        local_batches: Vec::new(),
        local_batches_res: FusedReservation::new(
            format!("FusedDictGroupExec[merge_out:{worker_idx}]"),
            &shared.pool,
        ),
        local_batches_bytes: 0,
        #[cfg(test)]
        stats: shared.merge_stats.as_deref(),
    };
    #[cfg(test)]
    let mut barrier_hit = false;

    loop {
        if shared.cancel.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let task_idx = shared.cursor.fetch_add(1, Ordering::Relaxed);
        if task_idx >= shared.buckets.len() {
            break;
        }
        let mut selected = {
            let mut guard = shared.buckets[task_idx]
                .lock()
                .map_err(|_| DataFusionError::Internal("radix bucket mutex poisoned".to_owned()))?;
            guard.take().unwrap_or_default()
        };
        if selected.is_empty() {
            continue;
        }

        #[cfg(test)]
        if let Some(ref barrier) = shared.merge_barrier
            && !barrier_hit
        {
            barrier_hit = true;
            let (est_bytes, _) = DictGroupAccumulator::estimate_radix_dest_bytes_cancellable(
                &shared.sources,
                &selected,
                &shared.spec.aggs,
                cancel_opt.as_ref(),
            )?;
            state
                .dest_res
                .sync_exact(est_bytes.min(shared.worker_budget).max(1))?;
            wait_worker_barrier(barrier, cancel_opt.as_ref()).await?;
        }

        merge_partition_bounded(
            &mut selected,
            shared.initial_used_bits,
            #[cfg(test)]
            0,
            &mut state,
        )?;
        drop(selected);
        tokio::task::yield_now().await;
    }

    // Release the reusable destination table, remap scratch, and reservation
    // BEFORE handing back compacted winners or emitted batches.
    drop(state.dest_acc);
    drop(state.slot_remap);
    drop(state.dest_res);
    if shared.per_part_top_k.is_some() {
        drop(state.local_batches_res);
        Ok(MergeWorkerOutput::TopK(state.worker_winners.map(Box::new)))
    } else {
        Ok(MergeWorkerOutput::Batches(
            state.local_batches,
            state.local_batches_res,
        ))
    }
}

/// Aggregated outputs collected from all radix merge workers.
struct CollectedRadixOutputs {
    /// Non-empty compacted Top-K winner accumulators across workers.
    merged_winners: Vec<DictGroupAccumulator>,
    /// Reservations governing `merged_winners`.
    merged_reservations: Vec<FusedReservation>,
    /// Emitted full-output record batches across workers.
    out_batches: Vec<RecordBatch>,
    /// Reservations governing `out_batches`.
    out_reservations: Vec<FusedReservation>,
}

/// Drains `join_set` of radix merge workers, aborting and draining siblings on
/// cancellation, error, or join failure.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or join failure, or
/// propagates the first worker error.
async fn collect_radix_merge_outputs(
    join_set: &mut JoinSet<DataFusionResult<MergeWorkerOutput>>,
    merge_cancel: &CancellationToken,
) -> DataFusionResult<CollectedRadixOutputs> {
    let mut out = CollectedRadixOutputs {
        merged_winners: Vec::new(),
        merged_reservations: Vec::new(),
        out_batches: Vec::new(),
        out_reservations: Vec::new(),
    };

    while let Some(joined) = tokio::select! {
        biased;
        () = merge_cancel.cancelled() => {
            abort_and_drain_join_set(join_set).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = join_set.join_next() => res,
    } {
        let output = match joined {
            Ok(Ok(output)) => output,
            Ok(Err(err)) => {
                merge_cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                merge_cancel.cancel();
                abort_and_drain_join_set(join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "merge worker join error: {join_err}"
                )));
            }
        };
        match output {
            MergeWorkerOutput::TopK(Some(boxed)) => {
                let (acc, res) = *boxed;
                if !acc.is_empty() {
                    out.merged_winners.push(acc);
                    out.merged_reservations.push(res);
                }
            }
            MergeWorkerOutput::TopK(None) => {}
            MergeWorkerOutput::Batches(mut batches, res) => {
                out.out_batches.append(&mut batches);
                if res.reserved() > 0 {
                    out.out_reservations.push(res);
                }
            }
        }
    }
    Ok(out)
}

/// Computes bounded merge worker count and per-worker destination slice budget
/// given `target_partitions`, `total_tasks`, and `pool`'s available memory.
fn compute_radix_merge_budget(
    target_partitions: usize,
    total_tasks: usize,
    has_top_k: bool,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> (usize, usize) {
    let cap_dest_bytes = if has_top_k {
        TARGET_TOPK_RADIX_PART_BYTES
    } else {
        TARGET_RADIX_PART_BYTES
    };
    match pool.memory_limit() {
        MemoryLimit::Finite(limit) => {
            let avail = limit.saturating_sub(pool.reserved());
            let max_workers_by_mem = (avail / MIN_MERGE_DEST_BYTES).max(1);
            let workers = target_partitions
                .max(1)
                .min(total_tasks)
                .min(max_workers_by_mem);
            let divisor = workers.saturating_mul(2).max(1);
            let budget = (avail / divisor).min(cap_dest_bytes);
            (workers, budget)
        }
        _ => (target_partitions.max(1).min(total_tasks), cap_dest_bytes),
    }
}

/// Merges `partials` in parallel across radix partitions keyed by disjoint
/// middle bits (`24..57`) of each group's cached 64-bit hash without
/// re-hashing strings or constraining `FlatTagTable`'s H2 tag (`hash >> 57`).
///
/// Each merge worker reuses **one** bounded destination table across all radix
/// partitions it claims (compacting Top-K winners or emitting finished
/// key-disjoint [`RecordBatch`]es and resetting via
/// [`DictGroupAccumulator::clear_retain_capacity`]). Whenever a partition
/// exceeds a worker's bounded working-memory slice, [`merge_partition_bounded`]
/// recursively subdivides it in-place on subsequent disjoint hash bits with
/// zero heap allocations, decoupling merge working-set cost from high thread
/// counts.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `ctx.pool` rejects
/// scatter, destination radix merge, or output batch pre-admission,
/// [`DataFusionError::Execution`] on cancellation or worker join failure, or
/// propagates any extremum/emission error.
///
/// # Panics
///
/// Panics if worker count or per-worker group count exceeds `u32::MAX`
/// (unreachable in memory).
async fn merge_partials_parallel_radix(
    partials: Vec<(DictGroupAccumulator, FusedReservation)>,
    ctx: RadixMergeCtx<'_>,
) -> DataFusionResult<RetainedBatches> {
    let (per_part_top_k, per_part_having_floor) =
        resolve_radix_pushdowns(ctx.spec, ctx.top_k, ctx.having_count_floor);
    if per_part_top_k.is_some_and(|tk| tk.limit == 0) {
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    }

    let scattered = scatter_partials_into_radix_buckets(
        partials,
        ctx.target_partitions,
        per_part_top_k.is_some(),
        ctx.cancel,
        ctx.pool,
    )?;
    let total_tasks = scattered.non_empty_buckets.len();
    if total_tasks == 0 {
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    }

    let (merge_workers, worker_budget) = compute_radix_merge_budget(
        ctx.target_partitions,
        total_tasks,
        per_part_top_k.is_some(),
        ctx.pool,
    );
    #[cfg(test)]
    if let Some(ref stats) = ctx.merge_stats {
        stats
            .merge_workers_spawned
            .store(merge_workers, Ordering::Relaxed);
    }

    let merge_cancel = match ctx.cancel {
        Some(parent) => parent.child_token(),
        None => CancellationToken::new(),
    };
    let _merge_cancel_guard = CancelOnDropGuard(merge_cancel.clone());

    let shared_worker = Arc::new(RadixMergeWorkerShared {
        sources: scattered.sources,
        buckets: Arc::new(scattered.non_empty_buckets),
        cursor: Arc::new(AtomicUsize::new(0)),
        spec: Arc::clone(ctx.spec),
        per_part_top_k,
        per_part_having_floor,
        work_diag: ctx.work_diag.cloned(),
        cancel: merge_cancel.clone(),
        pool: Arc::clone(ctx.pool),
        worker_budget,
        initial_used_bits: scattered.initial_used_bits,
        #[cfg(test)]
        merge_barrier: ctx.merge_barrier,
        #[cfg(test)]
        merge_stats: ctx.merge_stats,
    });

    let mut join_set: JoinSet<DataFusionResult<MergeWorkerOutput>> = JoinSet::new();
    for worker_idx in 0..merge_workers {
        join_set.spawn(run_radix_merge_worker(
            worker_idx,
            Arc::clone(&shared_worker),
        ));
    }

    let collected = collect_radix_merge_outputs(&mut join_set, &merge_cancel).await?;

    // Release scatter buckets, worker-local source accumulators, and their
    // reservations now that all radix partitions are merged.
    drop(shared_worker);
    drop(scattered.scatter_res);
    drop(scattered.source_reservations);

    if let Some(top_k_spec) = per_part_top_k {
        let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", ctx.pool);
        let batch = DictGroupAccumulator::emit_top_k_from_partitions(
            &collected.merged_winners,
            &EmitBatchOpts {
                output_schema: &ctx.spec.output_schema,
                key_output_type: &ctx.spec.key_output_type,
                output_mode: AggregateOutputMode::Final,
                top_k: Some(top_k_spec),
                having_count_floor: per_part_having_floor,
                work_diag: ctx.work_diag,
            },
            Some(ctx.pool),
            Some((&mut output_res, 0)),
        )?;
        drop(collected.merged_winners);
        drop(collected.merged_reservations);
        return Ok(RetainedBatches::single(batch, output_res));
    }

    drop(collected.merged_reservations);
    if collected.out_batches.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    }
    Ok(RetainedBatches::from_parts(
        collected.out_batches,
        collected.out_reservations,
    ))
}
