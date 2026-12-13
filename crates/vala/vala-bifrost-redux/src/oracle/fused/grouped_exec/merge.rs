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

    if state.slot_remap.is_empty() {
        let remap_bytes = MergeSlotRemapScratch::required_bytes(state.sources);
        if remap_bytes > 0 {
            state
                .dest_res
                .sync_exact(state.dest_acc.allocated_bytes().saturating_add(remap_bytes))?;
            state.slot_remap.prepare(state.sources);
            state.sync_dest_res()?;
        }
    }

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
        // When an outer `MemoryPool` wrapper reports `MemoryLimit::Unknown`
        // (or sibling workers transiently hold memory), react to
        // `ResourcesExhausted` by releasing any oversized retained table and
        // recursively subdividing `selected` in-place on the next hash bit.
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
        if !state.dest_acc.is_empty() {
            let mut compact_res =
                FusedReservation::new("FusedDictGroupExec[merge_winners]", state.pool);
            let compact = state.dest_acc.compact_to_top_k(
                tk,
                state.per_part_having_floor,
                Some(state.pool),
                &mut compact_res,
            )?;
            state.dest_acc.clear_retain_capacity();
            state.sync_dest_res()?;

            if !compact.is_empty() {
                match state.worker_winners.as_mut() {
                    None => {
                        // Hand off `compact` and its dedicated `compact_res`
                        // directly: zero uncharged gap and zero 2x double-charge.
                        state.worker_winners = Some((compact, compact_res));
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
                            let mut pruned_res = FusedReservation::new(
                                "FusedDictGroupExec[merge_winners]",
                                state.pool,
                            );
                            let pruned = winners_acc.compact_to_top_k(
                                tk,
                                state.per_part_having_floor,
                                Some(state.pool),
                                &mut pruned_res,
                            )?;
                            *winners_acc = pruned;
                            *winners_res = pruned_res;
                        }
                    }
                }
            }
        }
    } else {
        if !state.dest_acc.is_empty() {
            match state.dest_acc.emit_batch_with_reservation(
                &EmitBatchOpts {
                    output_schema: &state.spec.output_schema,
                    key_output_type: &state.spec.key_output_type,
                    output_mode: state.spec.output_mode,
                    top_k: None,
                    having_count_floor: state.per_part_having_floor,
                    work_diag: state.work_diag,
                },
                Some(state.pool),
                Some((&mut state.local_batches_res, state.local_batches_bytes)),
            ) {
                Ok(batch) => {
                    if batch.num_rows() > 0 {
                        state.local_batches_bytes = state
                            .local_batches_bytes
                            .saturating_add(batch.get_array_memory_size());
                        state.local_batches.push(batch);
                    }
                }
                Err(err) if matches!(err, DataFusionError::ResourcesExhausted(_)) => {
                    // Release this oversized destination table and subdivide
                    // `selected` so a smaller working table leaves room for
                    // emitted output batches under tight/opaque pools.
                    let next_budget = (est_bytes / 2).max(1);
                    state.dest_acc = DictGroupAccumulator::new(&state.spec.aggs);
                    state.sync_dest_res()?;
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
                    return Err(err);
                }
                Err(err) => return Err(err),
            }
        }
        state.dest_acc.clear_retain_capacity();
        state.sync_dest_res()?;
    }

    Ok(())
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
    let spec = ctx.spec;
    let target_partitions = ctx.target_partitions;
    let top_k = ctx.top_k;
    let having_count_floor = ctx.having_count_floor;
    let work_diag = ctx.work_diag;
    let cancel = ctx.cancel;
    let pool = ctx.pool;
    #[cfg(test)]
    let merge_barrier = ctx.merge_barrier;
    #[cfg(test)]
    let merge_stats = ctx.merge_stats;

    let per_part_top_k: Option<DictTopKSpec> = if spec.output_mode == AggregateOutputMode::Partial {
        None
    } else {
        top_k.filter(|tk| {
            spec.aggs.get(tk.count_agg_idx).is_some_and(|a| {
                matches!(
                    a,
                    DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol
                )
            })
        })
    };
    let per_part_having_floor: Option<DictHavingCountFloor> =
        if spec.output_mode == AggregateOutputMode::Partial {
            None
        } else {
            having_count_floor.filter(|floor| {
                spec.aggs.get(floor.count_agg_idx).is_some_and(|a| {
                    matches!(
                        a,
                        DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol
                    )
                })
            })
        };
    if per_part_top_k.is_some_and(|tk| tk.limit == 0) {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    let base_parts = target_partitions.max(1).next_power_of_two();
    let est_total_bytes: usize = partials.iter().map(|(acc, _)| acc.allocated_bytes()).sum();
    let target_part_bytes = match (per_part_top_k.is_some(), pool.memory_limit()) {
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

    // Count entries per radix partition first so scatter vectors are pre-admitted
    // and allocated with exact capacity (zero uncharged growth).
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
            let hash = acc.group_hash(idx);
            let p = radix_partition_index(hash, num_parts);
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
            let hash = acc.group_hash(grp_idx);
            let p = radix_partition_index(hash, num_parts);
            let grp_u32 = u32::try_from(grp_idx).expect("group index fits in u32");
            buckets[p].push((src_u32, grp_u32));
        }
        source_accs.push(acc);
        source_reservations.push(res);
    }

    let sources = Arc::new(source_accs);
    let non_empty_buckets: Vec<RadixBucketSlot> = buckets
        .into_iter()
        .filter(|b| !b.is_empty())
        .map(|b| std::sync::Mutex::new(Some(b)))
        .collect();
    let total_tasks = non_empty_buckets.len();
    if total_tasks == 0 {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }

    // Decouple merge concurrency and per-worker destination slice from raw
    // `target_partitions` when the query memory pool has a tight finite limit.
    let cap_dest_bytes = if per_part_top_k.is_some() {
        TARGET_TOPK_RADIX_PART_BYTES
    } else {
        TARGET_RADIX_PART_BYTES
    };
    let (merge_workers, worker_budget) = match pool.memory_limit() {
        MemoryLimit::Finite(limit) => {
            let avail = limit.saturating_sub(pool.reserved());
            let max_workers_by_mem = (avail / MIN_MERGE_DEST_BYTES).max(1);
            let workers = target_partitions
                .max(1)
                .min(total_tasks)
                .min(max_workers_by_mem);
            // Leave headroom for concurrent output batch retention (full-output
            // mode) or Top-K heap / winner compaction (`per_part_top_k` mode).
            let divisor = workers.saturating_mul(2).max(1);
            let budget = (avail / divisor).min(cap_dest_bytes);
            (workers, budget)
        }
        _ => (target_partitions.max(1).min(total_tasks), cap_dest_bytes),
    };
    #[cfg(test)]
    if let Some(ref stats) = merge_stats {
        stats
            .merge_workers_spawned
            .store(merge_workers, Ordering::Relaxed);
    }

    let merge_cancel = match cancel {
        Some(parent) => parent.child_token(),
        None => CancellationToken::new(),
    };
    let _merge_cancel_guard = CancelOnDropGuard(merge_cancel.clone());

    let shared_buckets = Arc::new(non_empty_buckets);
    let cursor = Arc::new(AtomicUsize::new(0));
    let mut join_set: JoinSet<DataFusionResult<MergeWorkerOutput>> = JoinSet::new();

    for worker_idx in 0..merge_workers {
        let sources_w = Arc::clone(&sources);
        let buckets_w = Arc::clone(&shared_buckets);
        let cursor_w = Arc::clone(&cursor);
        let spec_w = Arc::clone(spec);
        let work_diag_w = work_diag.cloned();
        let pool_w = Arc::clone(pool);
        let cancel_w = Some(merge_cancel.clone());
        #[cfg(test)]
        let merge_barrier_w = merge_barrier.clone();
        #[cfg(test)]
        let merge_stats_w = merge_stats.clone();

        join_set.spawn(async move {
            let mut state = MergeWorkerState {
                sources: &sources_w,
                spec: &spec_w,
                per_part_top_k,
                per_part_having_floor,
                work_diag: work_diag_w.as_ref(),
                cancel: cancel_w.as_ref(),
                pool: &pool_w,
                worker_budget,
                dest_acc: DictGroupAccumulator::new(&spec_w.aggs),
                slot_remap: MergeSlotRemapScratch::default(),
                dest_res: FusedReservation::new(
                    format!("FusedDictGroupExec[merge_dest:{worker_idx}]"),
                    &pool_w,
                ),
                worker_winners: None,
                local_batches: Vec::new(),
                local_batches_res: FusedReservation::new(
                    format!("FusedDictGroupExec[merge_out:{worker_idx}]"),
                    &pool_w,
                ),
                local_batches_bytes: 0,
                #[cfg(test)]
                stats: merge_stats_w.as_deref(),
            };
            #[cfg(test)]
            let mut barrier_hit = false;

            loop {
                if cancel_w
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let task_idx = cursor_w.fetch_add(1, Ordering::Relaxed);
                if task_idx >= buckets_w.len() {
                    break;
                }
                let mut selected = {
                    let mut guard = buckets_w[task_idx].lock().map_err(|_| {
                        DataFusionError::Internal("radix bucket mutex poisoned".to_owned())
                    })?;
                    guard.take().unwrap_or_default()
                };
                if selected.is_empty() {
                    continue;
                }

                #[cfg(test)]
                if let Some(ref barrier) = merge_barrier_w
                    && !barrier_hit
                {
                    barrier_hit = true;
                    let (est_bytes, _) =
                        DictGroupAccumulator::estimate_radix_dest_bytes_cancellable(
                            &sources_w,
                            &selected,
                            &spec_w.aggs,
                            cancel_w.as_ref(),
                        )?;
                    state.dest_res.sync_exact(est_bytes.min(worker_budget).max(1))?;
                    match &cancel_w {
                        Some(token) => tokio::select! {
                            biased;
                            () = token.cancelled() => {
                                return Err(DataFusionError::Execution("query cancelled".to_owned()));
                            }
                            _ = barrier.wait() => {}
                        },
                        None => {
                            let _ = barrier.wait().await;
                        }
                    }
                }

                merge_partition_bounded(
                    &mut selected,
                    initial_used_bits,
                    #[cfg(test)]
                    0,
                    &mut state,
                )?;
                drop(selected);
                tokio::task::yield_now().await;
            }

            // Release the reusable destination table, remap scratch, and
            // reservation BEFORE handing back compacted winners or emitted
            // batches.
            drop(state.dest_acc);
            drop(state.slot_remap);
            drop(state.dest_res);
            if per_part_top_k.is_some() {
                drop(state.local_batches_res);
                Ok(MergeWorkerOutput::TopK(state.worker_winners.map(Box::new)))
            } else {
                Ok(MergeWorkerOutput::Batches(
                    state.local_batches,
                    state.local_batches_res,
                ))
            }
        });
    }

    let mut merged_winners: Vec<DictGroupAccumulator> = Vec::new();
    let mut merged_reservations: Vec<FusedReservation> = Vec::new();
    let mut out_batches: Vec<RecordBatch> = Vec::new();
    let mut out_reservations: Vec<FusedReservation> = Vec::new();

    while let Some(joined) = tokio::select! {
        biased;
        () = merge_cancel.cancelled() => {
            abort_and_drain_join_set(&mut join_set).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = join_set.join_next() => res,
    } {
        let output = match joined {
            Ok(Ok(output)) => output,
            Ok(Err(err)) => {
                merge_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                merge_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "merge worker join error: {join_err}"
                )));
            }
        };
        match output {
            MergeWorkerOutput::TopK(Some(boxed)) => {
                let (acc, res) = *boxed;
                if !acc.is_empty() {
                    merged_winners.push(acc);
                    merged_reservations.push(res);
                }
            }
            MergeWorkerOutput::TopK(None) => {}
            MergeWorkerOutput::Batches(mut batches, res) => {
                out_batches.append(&mut batches);
                if res.reserved() > 0 {
                    out_reservations.push(res);
                }
            }
        }
    }

    // Release scatter buckets, worker-local source accumulators, and their
    // reservations now that all radix partitions are merged.
    drop(shared_buckets);
    drop(scatter_res);
    drop(sources);
    drop(source_reservations);

    if let Some(top_k_spec) = per_part_top_k {
        let mut output_res = FusedReservation::new("FusedDictGroupExec[output]", pool);
        let batch = DictGroupAccumulator::emit_top_k_from_partitions(
            &merged_winners,
            &EmitBatchOpts {
                output_schema: &spec.output_schema,
                key_output_type: &spec.key_output_type,
                output_mode: AggregateOutputMode::Final,
                top_k: Some(top_k_spec),
                having_count_floor: per_part_having_floor,
                work_diag,
            },
            Some(pool),
            Some((&mut output_res, 0)),
        )?;
        drop(merged_winners);
        drop(merged_reservations);
        return Ok(RetainedBatches::single(batch, output_res));
    }

    drop(merged_reservations);
    if out_batches.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&spec.output_schema)));
    }
    Ok(RetainedBatches::from_parts(out_batches, out_reservations))
}
