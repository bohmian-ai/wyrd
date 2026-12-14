/// Number of disjoint child routes exposed by each 8-way [`SubSplitFilter`]
/// refinement.
const CHILD_ROUTES: usize = 8;

/// Initial slot floor for lazy-growing reusable direct merge tables when
/// incoming distinct-pair counts exceed likely group cardinality. Keeps the
/// opening table L2-resident and lets rare high-cardinality partitions grow
/// lazily once and stay warm for subsequent partitions on the same owner.
const DIRECT_OWNER_TABLE_INIT_CAP: usize = 4_096;

/// Admitted capacity and budget parameters for one partition merge.
struct PartitionMergeAdmission {
    /// Total incoming rider rows across all chunks.
    total_rows: usize,
    /// Total incoming distinct pairs across all chunks.
    total_pairs: usize,
    /// Whether `Partial` mode must retain distinct values rather than counts.
    collect_values: bool,
    /// Effective Top-K bound (`None` in `Partial` mode).
    effective_top_k: Option<DistinctTopKSpec>,
    /// Half-share table budget in bytes.
    table_budget: usize,
    /// Maximum groups admitted by `table_budget` alone.
    owner_max_groups: usize,
    /// Effective per-leaf group cap after applying `direct_threshold`.
    max_groups: usize,
    /// Conservative upper bound on distinct groups in this partition.
    group_bound: usize,
    /// Direct-path upper group bound.
    direct_init_cap: usize,
    /// Direct-path opening table capacity when allocating a fresh owner table.
    direct_start_cap: usize,
    /// Direct-path estimated table allocation in bytes.
    direct_est_bytes: usize,
}

impl PartitionMergeAdmission {
    /// Returns `true` when the entire partition fits in one direct merge table.
    #[inline]
    fn fits_direct(&self) -> bool {
        self.group_bound <= self.max_groups && self.direct_est_bytes <= self.table_budget
    }
}

/// Outcome of the admission phase for [`merge_partition_impl`].
enum PartitionAdmissionOutcome {
    /// No rider rows and no distinct pairs arrived.
    Empty,
    /// `LIMIT 0` short-circuit; caller must release source chunks and return empty.
    ZeroLimit,
    /// Partition is non-empty and admitted for direct or bounded owner folding.
    Ready(PartitionMergeAdmission),
}

/// Builds an empty [`MergedPartition`] tied to `memory_pool`.
fn empty_merged_partition<K: MergeGroupKey>(
    memory_pool: &Arc<dyn MemoryPool>,
) -> MergedPartition<K> {
    MergedPartition {
        groups: Vec::new(),
        reservations: GroupReservations::new(memory_pool),
        #[cfg(test)]
        split_diag: MergeSplitDiagnostics::default(),
    }
}

/// Phase 1 (admission): checks cancellation, detects empty / `LIMIT 0`
/// partitions, and computes the bounded group capacity and direct-fit estimate.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or
/// [`DataFusionError::ResourcesExhausted`] if the owner share cannot fit one group.
fn admit_partition_merge<K: MergeGroupKey>(
    rider_chunks: &[RiderChunk<K>],
    distinct_chunks: &[(usize, DistinctPartitionChunks<K>)],
    ctx: &PartitionMergeContext<'_>,
    direct_threshold: Option<usize>,
) -> DataFusionResult<PartitionAdmissionOutcome> {
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_rows: usize = rider_chunks.iter().map(RiderChunk::len).sum();
    let total_pairs: usize = distinct_chunks.iter().map(|(_, c)| c.total_pairs()).sum();
    if total_rows == 0 && total_pairs == 0 {
        return Ok(PartitionAdmissionOutcome::Empty);
    }

    let collect_values = ctx.mode.is_partial();
    let effective_top_k = if collect_values { None } else { ctx.top_k };
    if let Some(tk) = effective_top_k
        && tk.limit == 0
    {
        return Ok(PartitionAdmissionOutcome::ZeroLimit);
    }

    let table_budget = (ctx.owner_share.bytes() / 2).max(1);
    let owner_max_groups = owner_region_max_groups::<K>(
        ctx.rider_kinds.len(),
        ctx.num_distincts,
        collect_values,
        table_budget,
    )
    .ok_or_else(|| {
        DataFusionError::ResourcesExhausted("group owner cannot fit one group".to_owned())
    })?;
    let max_groups = owner_max_groups
        .min(direct_threshold.unwrap_or(owner_max_groups).max(1))
        .max(1);

    let group_bound = total_rows.saturating_add(total_pairs);
    let direct_init_cap = group_bound.min(max_groups);
    let direct_start_cap = if direct_threshold.is_some() {
        direct_init_cap
    } else {
        total_rows
            .max(DIRECT_OWNER_TABLE_INIT_CAP)
            .min(direct_init_cap)
    };
    let direct_est_bytes = MergeTable::<K>::estimate_capacity_bytes(
        direct_init_cap,
        ctx.rider_kinds.len(),
        ctx.num_distincts,
        collect_values,
    );
    Ok(PartitionAdmissionOutcome::Ready(PartitionMergeAdmission {
        total_rows,
        total_pairs,
        collect_values,
        effective_top_k,
        table_budget,
        owner_max_groups,
        max_groups,
        group_bound,
        direct_init_cap,
        direct_start_cap,
        direct_est_bytes,
    }))
}

/// Transfers retained direct-path group output reservations into
/// [`GroupReservations`] without double-charging `Partial` scalar payloads.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if pool admission fails.
fn settle_direct_output_reservations<K: MergeGroupKey>(
    final_groups: &Vec<MergedGroup<K>>,
    mut tracked: TrackedReservation,
    val_res: Option<TrackedReservation>,
    ctx: &PartitionMergeContext<'_>,
) -> DataFusionResult<GroupReservations> {
    let retained_bytes = merged_groups_bytes(final_groups);
    if ctx.phase_grant.is_some() || val_res.is_none() {
        tracked.transfer_retained_groups(retained_bytes, ctx.memory_pool)?;
        drop(val_res);
        return GroupReservations::single(ctx.memory_pool, tracked);
    }
    let Some(vr) = val_res else {
        return GroupReservations::single(ctx.memory_pool, tracked);
    };
    let rest = retained_bytes.saturating_sub(vr.reserved_bytes());
    tracked.sync_exact(rest)?;
    let mut reservations = GroupReservations::with_capacity(ctx.memory_pool, 2)?;
    reservations.push(tracked)?;
    reservations.push(vr)?;
    Ok(reservations)
}

/// Phase 2 (direct fold): folds a partition that fits in one reusable owner
/// [`MergeTable`] directly without radix sub-splitting, then applies optional
/// Top-K pruning.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if any allocation exceeds
/// `ctx.memory_pool` or [`DataFusionError::Execution`] on cancellation.
fn merge_partition_direct<K: MergeGroupKey>(
    mut rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ctx: &PartitionMergeContext<'_>,
    admission: &PartitionMergeAdmission,
    mut tracked: TrackedReservation,
    scratch: &mut GroupFoldScratch<K>,
) -> DataFusionResult<MergedPartition<K>> {
    let init_cap = admission.direct_init_cap;
    let (mut table, mut table_tracked) = scratch.take_or_admit_owner_table(
        admission.direct_start_cap,
        admission.table_budget,
        None,
        ctx,
    )?;
    let mut prev_alloc = table.allocated_bytes();

    for chunk in rider_chunks.drain(..) {
        if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let freed = chunk.allocated_bytes();
        table.merge_rider_chunk(&chunk, ctx, &mut table_tracked, 0, &mut prev_alloc)?;
        drop(chunk);
        if let Some(ingest) = ctx.ingest_res {
            ingest.release(freed);
        }
    }
    release_rider_list(rider_chunks, 0, ctx.ingest_res);

    fold_direct_distinct_chunks(
        distinct_chunks,
        init_cap,
        &mut table,
        ctx,
        (&mut table_tracked, scratch),
    )?;
    #[cfg(test)]
    let direct_diag = MergeSplitDiagnostics {
        radix_splits: 0,
        max_split_depth: 0,
        max_leaf_table_cap: table.keys_capacity(),
        used_parallel: false,
        min_leaf_base_bytes: None,
        post_dedup_group_reprobes: table.post_dedup_group_reprobes(),
        group_table_lookups: table.group_table_lookups(),
    };
    let (out, val_res) =
        table.try_drain_groups_transfer(&mut table_tracked, &mut tracked, 0, ctx.cancel)?;
    scratch.return_owner_table(table, table_tracked);
    let final_groups = if let Some(tk) = admission.effective_top_k {
        let out_bytes = merged_groups_bytes(&out);
        let mut heap = BoundedTopKHeap::try_new(
            tk,
            ctx.arena,
            out.len(),
            ctx.heap_budget(),
            &mut tracked,
            out_bytes,
        )?;
        heap.try_offer_all(out, &mut tracked, out_bytes, ctx.cancel)?;
        heap.try_into_sorted_groups(&mut tracked, ctx.cancel)?
    } else {
        out
    };
    let reservations = settle_direct_output_reservations(&final_groups, tracked, val_res, ctx)?;
    Ok(MergedPartition {
        groups: final_groups,
        reservations,
        #[cfg(test)]
        split_diag: direct_diag,
    })
}

/// Folds `distinct_chunks` into a direct-path [`MergeTable`] using parallel
/// owner-dedup when eligible or single-pass filtered folding otherwise.
///
/// # Errors
///
/// Propagates admission, cancellation, or direct capacity overflow errors.
fn fold_direct_distinct_chunks<K: MergeGroupKey>(
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    init_cap: usize,
    table: &mut MergeTable<K>,
    ctx: &PartitionMergeContext<'_>,
    (tracked, scratch): (&mut TrackedReservation, &mut GroupFoldScratch<K>),
) -> DataFusionResult<()> {
    if ctx.max_dedup_threads > 1
        && !distinct_chunks
            .iter()
            .any(|(_, c)| matches!(c, DistinctPartitionChunks::Mixed(_)))
    {
        for (index, chunks) in distinct_chunks {
            chunks.fold_into_merge_table(
                index,
                table,
                ctx,
                (tracked, 0),
                scratch,
                #[cfg(test)]
                (0, None),
            )?;
        }
    } else {
        for (index, chunks) in &distinct_chunks {
            if !chunks.fold_filtered_into_merge_table(
                *index,
                (ctx.partition_plan.root_sub_split(), init_cap),
                table,
                ctx,
                (tracked, 0),
                scratch,
            )? {
                return Err(DataFusionError::ResourcesExhausted(
                    "direct group capacity exceeded".to_owned(),
                ));
            }
        }
        release_partition_source_chunks(Vec::new(), distinct_chunks, ctx.ingest_res);
    }
    Ok(())
}

/// Mutable state owned by the root bounded source-run fold attempt and carried
/// into serial refinement when parallel child dispatch is not taken.
struct RootFoldState<'arena, K: MergeGroupKey> {
    /// Serial fold context derived from the partition context.
    fold_ctx: PartitionMergeContext<'arena>,
    /// Bounded leaf merge table reused across serial refinements.
    table: MergeTable<K>,
    /// Optional bounded Top-K heap retaining winners across leaves.
    serial_heap: Option<BoundedTopKHeap<'arena, K>>,
    /// Accumulated finalized groups when `serial_heap` is `None`.
    all_groups: Vec<MergedGroup<K>>,
    /// Tracked heap bytes for `serial_heap` or `all_groups`.
    all_groups_bytes: usize,
    /// Test-only split diagnostics accumulated during folding.
    #[cfg(test)]
    split_diag: MergeSplitDiagnostics,
}

/// Phase 3 (root fold): attempts to fold the entire partition at the root
/// [`SubSplitFilter`] within `admission.max_groups` without physical scatter.
///
/// Returns `(root_state, complete)` where `complete == false` signals group
/// capacity overflow requiring either parallel child dispatch or serial
/// 8-way refinement.
///
/// # Errors
///
/// Propagates admission and cancellation failures.
fn try_root_fold<'arena, K: MergeGroupKey>(
    rider_chunks: &[RiderChunk<K>],
    distinct_chunks: &[(usize, DistinctPartitionChunks<K>)],
    ctx: &PartitionMergeContext<'arena>,
    admission: &PartitionMergeAdmission,
    table: MergeTable<K>,
    (tracked, scratch): (&mut TrackedReservation, &mut GroupFoldScratch<K>),
) -> DataFusionResult<(RootFoldState<'arena, K>, bool)> {
    let root_filter = ctx.partition_plan.root_sub_split();
    let fold_ctx = PartitionMergeContext {
        rider_kinds: ctx.rider_kinds,
        num_distincts: ctx.num_distincts,
        mode: ctx.mode,
        arena: ctx.arena,
        hasher: ctx.hasher,
        memory_pool: ctx.memory_pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: ctx.cancel,
        top_k: admission.effective_top_k,
        partition_plan: ctx.partition_plan,
        owner_share: ctx.owner_share,
        phase_grant: ctx.phase_grant,
    };

    let serial_heap = admission
        .effective_top_k
        .map(|tk| {
            BoundedTopKHeap::try_new(
                tk,
                ctx.arena,
                admission.total_rows.saturating_add(admission.total_pairs),
                ctx.heap_budget(),
                tracked,
                table.allocated_bytes(),
            )
        })
        .transpose()?;
    let all_groups_bytes = serial_heap
        .as_ref()
        .map_or(0, BoundedTopKHeap::allocated_bytes);
    let mut state = RootFoldState {
        fold_ctx,
        table,
        serial_heap,
        all_groups: Vec::new(),
        all_groups_bytes,
        #[cfg(test)]
        split_diag: MergeSplitDiagnostics::default(),
    };
    let mut sink = SourceFoldSink {
        scratch,
        table: &mut state.table,
        heap: state.serial_heap.as_mut(),
        groups: &mut state.all_groups,
        groups_bytes: &mut state.all_groups_bytes,
        tracked,
        #[cfg(test)]
        split_diag: &mut state.split_diag,
    };
    let complete = try_fold_grouped_source_runs(
        rider_chunks,
        distinct_chunks,
        (root_filter, admission.max_groups),
        &state.fold_ctx,
        &mut sink,
    )?;
    Ok((state, complete))
}

/// Returns `true` when an overflowed root fold may fan out its 8 child routes
/// across parallel worker threads within `ctx.owner_share`.
fn should_parallel_refine_children<K: MergeGroupKey>(
    ctx: &PartitionMergeContext<'_>,
    admission: &PartitionMergeAdmission,
    root_filter: SubSplitFilter,
    parallel_threshold: Option<usize>,
) -> bool {
    ctx.max_dedup_threads > 1
        && root_filter.can_refine()
        && parallel_threshold.map_or_else(
            || {
                ctx.owner_share
                    .sub_share(ctx.max_dedup_threads.min(CHILD_ROUTES))
                    .bytes()
                    / 2
                    >= MergeTable::<K>::working_bytes(
                        1,
                        ctx.rider_kinds.len(),
                        ctx.num_distincts,
                        admission.collect_values,
                    )
            },
            |threshold| admission.group_bound >= threshold,
        )
}

/// Borrowed rider and distinct partition chunks passed to parallel child
/// merge workers.
type ParallelChildChunks<'a, K> = (
    &'a [RiderChunk<K>],
    &'a [(usize, DistinctPartitionChunks<K>)],
);

/// Executes one parallel owner-fold worker pulling disjoint child routes from
/// `next_slice` until all [`CHILD_ROUTES`] routes are claimed or cancelled.
///
/// # Errors
///
/// Propagates cancellation, route-bit exhaustion, and admission errors.
fn run_parallel_child_worker<K: MergeGroupKey>(
    w_idx: usize,
    (riders_ref, distincts_ref): ParallelChildChunks<'_, K>,
    (root_filter, sub_max_groups, expected_per_worker): (SubSplitFilter, usize, usize),
    sub_ctx: &PartitionMergeContext<'_>,
    next_slice: &AtomicUsize,
) -> DataFusionResult<ParallelSubBucketOut<K>> {
    let mut w_tracked = TrackedReservation::for_merge_work(
        format!("FusedDistinct::merge_owner_slice[{w_idx}]"),
        sub_ctx.memory_pool,
        sub_ctx.phase_grant,
    );
    let mut table = admitted_table(sub_max_groups, sub_ctx, &mut w_tracked)?;
    let mut local_heap = sub_ctx
        .top_k
        .map(|tk| {
            BoundedTopKHeap::try_new(
                tk,
                sub_ctx.arena,
                expected_per_worker,
                sub_ctx.heap_budget(),
                &mut w_tracked,
                table.allocated_bytes(),
            )
        })
        .transpose()?;
    let mut local_groups = Vec::new();
    let mut local_groups_bytes = local_heap
        .as_ref()
        .map_or(0, BoundedTopKHeap::allocated_bytes);
    #[cfg(test)]
    let mut w_diag = MergeSplitDiagnostics::default();
    let mut scratch = GroupFoldScratch::new(distincts_ref, sub_ctx.owner_share);
    loop {
        if sub_ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let slice_idx = next_slice.fetch_add(1, AtomicOrdering::Relaxed);
        if slice_idx >= CHILD_ROUTES {
            break;
        }
        let child_filter = root_filter.refine_child(slice_idx as u64);
        let mut sink = SourceFoldSink {
            scratch: &mut scratch,
            table: &mut table,
            heap: local_heap.as_mut(),
            groups: &mut local_groups,
            groups_bytes: &mut local_groups_bytes,
            tracked: &mut w_tracked,
            #[cfg(test)]
            split_diag: &mut w_diag,
        };
        fold_grouped_source_runs_subsplit(
            riders_ref,
            distincts_ref,
            (child_filter, sub_max_groups, 1),
            sub_ctx,
            &mut sink,
        )?;
    }
    let child_telemetry = scratch.drain_telemetry();
    drop(scratch);
    drop(table);
    if let Some(heap) = local_heap {
        local_groups = heap.try_into_sorted_groups(&mut w_tracked, sub_ctx.cancel)?;
    }
    let out_bytes = merged_groups_bytes(&local_groups);
    w_tracked.transfer_retained_groups(out_bytes, sub_ctx.memory_pool)?;
    #[cfg(test)]
    {
        Ok((local_groups, w_tracked, child_telemetry, w_diag))
    }
    #[cfg(not(test))]
    {
        Ok((local_groups, w_tracked, child_telemetry))
    }
}

/// Completed parallel worker outputs awaiting settlement.
type CompletedChildOutputs<K> = [Option<(Vec<MergedGroup<K>>, TrackedReservation)>; CHILD_ROUTES];

/// Phase 4 (child dispatch): divides the owner share across scoped worker
/// threads, runs all 8 child routes in parallel, releases source chunks, and
/// returns the collected worker outputs preferring the root-cause error.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if a sub-owner cannot fit
/// one group or any worker hits memory exhaustion, or
/// [`DataFusionError::Execution`] on cancellation or worker panic.
fn dispatch_parallel_child_folds<K: MergeGroupKey>(
    rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ctx: &PartitionMergeContext<'_>,
    admission: &PartitionMergeAdmission,
    direct_threshold: Option<usize>,
    #[cfg(test)] split_diag: &mut MergeSplitDiagnostics,
) -> DataFusionResult<(
    CompletedChildOutputs<K>,
    usize,
    super::distinct::metrics::OwnerFoldTelemetry,
)> {
    let root_filter = ctx.partition_plan.root_sub_split();
    let num_threads = ctx.max_dedup_threads.min(CHILD_ROUTES);
    let next_slice = AtomicUsize::new(0);
    let local_cancel = match ctx.cancel {
        Some(parent) => parent.child_token(),
        None => CancellationToken::new(),
    };
    let sub_share = ctx.owner_share.sub_share(num_threads);
    let sub_table_budget = (sub_share.bytes() / 2).max(1);
    let sub_max_groups = owner_region_max_groups::<K>(
        ctx.rider_kinds.len(),
        ctx.num_distincts,
        admission.collect_values,
        sub_table_budget,
    )
    .ok_or_else(|| {
        DataFusionError::ResourcesExhausted("group sub-owner cannot fit one group".to_owned())
    })?
    .min(
        direct_threshold
            .unwrap_or(admission.owner_max_groups)
            .max(1),
    )
    .max(1);
    let sub_ctx = PartitionMergeContext {
        rider_kinds: ctx.rider_kinds,
        num_distincts: ctx.num_distincts,
        mode: ctx.mode,
        arena: ctx.arena,
        hasher: ctx.hasher,
        memory_pool: ctx.memory_pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: Some(&local_cancel),
        top_k: admission.effective_top_k,
        partition_plan: ctx.partition_plan,
        owner_share: sub_share,
        phase_grant: ctx.phase_grant,
    };
    let expected_per_worker = admission.group_bound.div_ceil(num_threads);
    let mut completed = std::array::from_fn::<_, CHILD_ROUTES, _>(|_| None);
    let mut count = 0;
    let mut child_telemetry = super::distinct::metrics::OwnerFoldTelemetry::default();
    let result = std::thread::scope(|s| {
        let handles = std::array::from_fn::<_, CHILD_ROUTES, _>(|w_idx| {
            (w_idx < num_threads).then(|| {
                let riders_ref = &rider_chunks;
                let distincts_ref = &distinct_chunks;
                let next_slice = &next_slice;
                let sub_ctx = &sub_ctx;
                let local_cancel = &local_cancel;
                s.spawn(move || {
                    let res = run_parallel_child_worker(
                        w_idx,
                        (riders_ref, distincts_ref),
                        (root_filter, sub_max_groups, expected_per_worker),
                        sub_ctx,
                        next_slice,
                    );
                    if res.is_err() {
                        local_cancel.cancel();
                    }
                    res
                })
            })
        });
        super::distinct::collect_worker_results_prefer_root_cause(
            handles.into_iter().flatten().map(|h| {
                h.join().map_err(|_| {
                    local_cancel.cancel();
                    DataFusionError::Execution("owner-fold merge thread panicked".to_owned())
                })?
            }),
            |out| {
                #[cfg(test)]
                let out = {
                    let (groups, reservation, w_telemetry, diag) = out;
                    child_telemetry.merge_from(w_telemetry);
                    split_diag.merge_from(diag);
                    (groups, reservation)
                };
                #[cfg(not(test))]
                let out = {
                    let (groups, reservation, w_telemetry) = out;
                    child_telemetry.merge_from(w_telemetry);
                    (groups, reservation)
                };
                completed[count] = Some(out);
                count += 1;
            },
        )
    });
    release_partition_source_chunks(rider_chunks, distinct_chunks, ctx.ingest_res);
    result?;
    Ok((completed, count, child_telemetry))
}

/// Phase 5 (child settlement): merges completed parallel worker outputs via a
/// bounded Top-K heap or a pooled spine vector while reconciling reservations.
///
/// # Errors
///
/// Propagates admission and cancellation errors during Top-K or spine merge.
fn settle_parallel_children<K: MergeGroupKey>(
    completed: CompletedChildOutputs<K>,
    count: usize,
    ctx: &PartitionMergeContext<'_>,
    effective_top_k: Option<DistinctTopKSpec>,
    mut tracked: TrackedReservation,
    #[cfg(test)] split_diag: MergeSplitDiagnostics,
) -> DataFusionResult<MergedPartition<K>> {
    if let Some(tk) = effective_top_k {
        let expected = completed
            .iter()
            .flatten()
            .map(|(groups, _)| groups.len())
            .sum();
        let mut merged_heap =
            BoundedTopKHeap::try_new(tk, ctx.arena, expected, ctx.heap_budget(), &mut tracked, 0)?;
        for (groups, w_res) in completed.into_iter().flatten() {
            merged_heap.try_offer_all(groups, &mut tracked, 0, ctx.cancel)?;
            drop(w_res);
        }
        let out_groups = merged_heap.try_into_sorted_groups(&mut tracked, ctx.cancel)?;
        tracked.transfer_retained_groups(merged_groups_bytes(&out_groups), ctx.memory_pool)?;
        let reservations = GroupReservations::single(ctx.memory_pool, tracked)?;
        return Ok(MergedPartition {
            groups: out_groups,
            reservations,
            #[cfg(test)]
            split_diag,
        });
    }

    let total_groups: usize = completed.iter().flatten().map(|(g, _)| g.len()).sum();
    let (merge_depot, merge_pool) = RegionDepot::for_pool(Arc::clone(ctx.memory_pool));
    let mut all_groups_pooled = PooledVec::<MergedGroup<K>>::try_take(
        &merge_depot,
        total_groups,
        "FusedDistinct::merge_groups_spine",
        &merge_pool,
    )?;
    let mut worker_reservations = GroupReservations::with_capacity(ctx.memory_pool, count + 1)?;
    for (groups, mut w_res) in completed.into_iter().flatten() {
        let dropped_spine = groups
            .capacity()
            .saturating_mul(size_of::<MergedGroup<K>>());
        all_groups_pooled.extend_within_capacity(groups);
        w_res.sync_exact(w_res.reserved_bytes().saturating_sub(dropped_spine))?;
        if w_res.reserved_bytes() > 0 {
            worker_reservations.push(w_res)?;
        }
    }
    let (all_groups, spine_res) = all_groups_pooled.into_parts();
    if let Some(res) = spine_res
        && res.reserved_bytes() > 0
    {
        worker_reservations.push(res)?;
    }
    let _ = tracked.sync_exact(0);
    Ok(MergedPartition {
        groups: all_groups,
        reservations: worker_reservations,
        #[cfg(test)]
        split_diag,
    })
}

/// Phase 6 (serial finish): completes any remaining 8-way serial refinement,
/// releases source chunks, drains the optional Top-K heap, and transfers the
/// retained group reservation into the final [`MergedPartition`].
///
/// # Errors
///
/// Propagates route-bit exhaustion, cancellation, and admission errors.
fn finish_serial_partition_merge<K: MergeGroupKey>(
    rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    complete: bool,
    mut root_state: RootFoldState<'_, K>,
    (admission, ctx): (&PartitionMergeAdmission, &PartitionMergeContext<'_>),
    (mut tracked, scratch): (TrackedReservation, &mut GroupFoldScratch<K>),
) -> DataFusionResult<MergedPartition<K>> {
    if !complete {
        let root_filter = ctx.partition_plan.root_sub_split();
        let mut sink = SourceFoldSink {
            scratch,
            table: &mut root_state.table,
            heap: root_state.serial_heap.as_mut(),
            groups: &mut root_state.all_groups,
            groups_bytes: &mut root_state.all_groups_bytes,
            tracked: &mut tracked,
            #[cfg(test)]
            split_diag: &mut root_state.split_diag,
        };
        refine_grouped_source_runs(
            &rider_chunks,
            &distinct_chunks,
            (root_filter, admission.max_groups, 0),
            &root_state.fold_ctx,
            &mut sink,
        )?;
    }
    release_partition_source_chunks(rider_chunks, distinct_chunks, ctx.ingest_res);
    let table_bytes = root_state.table.allocated_bytes();
    if table_bytes <= tracked.reserved_bytes() {
        let table_res = tracked.split(table_bytes);
        scratch.return_owner_table(root_state.table, table_res);
    } else {
        drop(root_state.table);
    }
    let all_groups = match root_state.serial_heap {
        Some(heap) => heap.try_into_sorted_groups(&mut tracked, root_state.fold_ctx.cancel)?,
        None => root_state.all_groups,
    };
    tracked.transfer_retained_groups(merged_groups_bytes(&all_groups), ctx.memory_pool)?;
    let reservations = GroupReservations::single(ctx.memory_pool, tracked)?;
    Ok(MergedPartition {
        groups: all_groups,
        reservations,
        #[cfg(test)]
        split_diag: root_state.split_diag,
    })
}

/// Shared partition merge implementation parameterized by `direct_threshold`
/// and `parallel_threshold`.
///
/// # Errors
///
/// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if any
/// table, scatter bucket, or dedup allocation exceeds `ctx.memory_pool`.
fn merge_partition_impl<K: MergeGroupKey>(
    rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ctx: &PartitionMergeContext<'_>,
    direct_threshold: Option<usize>,
    parallel_threshold: Option<usize>,
    scratch: &mut GroupFoldScratch<K>,
) -> DataFusionResult<MergedPartition<K>> {
    let admission =
        match admit_partition_merge(&rider_chunks, &distinct_chunks, ctx, direct_threshold)? {
            PartitionAdmissionOutcome::Empty => return Ok(empty_merged_partition(ctx.memory_pool)),
            PartitionAdmissionOutcome::ZeroLimit => {
                release_partition_source_chunks(rider_chunks, distinct_chunks, ctx.ingest_res);
                return Ok(empty_merged_partition(ctx.memory_pool));
            }
            PartitionAdmissionOutcome::Ready(admission) => admission,
        };

    if admission.fits_direct() {
        let tracked = TrackedReservation::for_merge_work(
            "FusedDistinct::merge_partition",
            ctx.memory_pool,
            ctx.phase_grant,
        );
        return merge_partition_direct(
            rider_chunks,
            distinct_chunks,
            ctx,
            &admission,
            tracked,
            scratch,
        );
    }

    // Bounded source-run owner folding via progressive 8-way `SubSplitFilter`
    // refinement over the immutable ingest chunks — zero physical pair or
    // rider scatter. Reuse this owner's admitted merge table when compatible.
    let (table, mut tracked) = scratch.take_or_admit_owner_table(
        admission.max_groups,
        admission.table_budget,
        Some(admission.max_groups),
        ctx,
    )?;
    let (root_state, complete) = try_root_fold(
        &rider_chunks,
        &distinct_chunks,
        ctx,
        &admission,
        table,
        (&mut tracked, scratch),
    )?;
    let root_filter = ctx.partition_plan.root_sub_split();
    if !complete
        && should_parallel_refine_children::<K>(ctx, &admission, root_filter, parallel_threshold)
    {
        // Preserve root telemetry and return its backing before children divide its share.
        drop(root_state);
        scratch.release_tables();
        tracked.sync_exact(0)?;
        #[cfg(test)]
        let mut split_diag = MergeSplitDiagnostics {
            radix_splits: 1,
            max_split_depth: 1,
            max_leaf_table_cap: 0,
            used_parallel: true,
            min_leaf_base_bytes: None,
            post_dedup_group_reprobes: 0,
            group_table_lookups: 0,
        };
        let (completed, count, child_telemetry) = dispatch_parallel_child_folds(
            rider_chunks,
            distinct_chunks,
            ctx,
            &admission,
            direct_threshold,
            #[cfg(test)]
            &mut split_diag,
        )?;
        scratch.merge_child_telemetry(child_telemetry);
        return settle_parallel_children(
            completed,
            count,
            ctx,
            admission.effective_top_k,
            tracked,
            #[cfg(test)]
            split_diag,
        );
    }

    finish_serial_partition_merge(
        rider_chunks,
        distinct_chunks,
        complete,
        root_state,
        (&admission, ctx),
        (tracked, scratch),
    )
}

/// Output returned by one parallel owner-fold merge worker.
#[cfg(test)]
type ParallelSubBucketOut<K> = (
    Vec<MergedGroup<K>>,
    TrackedReservation,
    super::distinct::metrics::OwnerFoldTelemetry,
    MergeSplitDiagnostics,
);

/// Output returned by one parallel owner-fold merge worker.
#[cfg(not(test))]
type ParallelSubBucketOut<K> = (
    Vec<MergedGroup<K>>,
    TrackedReservation,
    super::distinct::metrics::OwnerFoldTelemetry,
);

/// Mutable merge sink threaded through [`fold_grouped_source_runs_subsplit`] so
/// parallel and serial bounded source-run owner folds share one implementation.
struct SourceFoldSink<'a, 'arena, K: MergeGroupKey> {
    /// Pair scratch retained across all group refinements owned by this worker.
    scratch: &'a mut GroupFoldScratch<K>,
    /// Reusable bounded leaf merge table.
    table: &'a mut MergeTable<K>,
    /// Optional bounded Top-K heap retaining `<= limit + offset` winners.
    heap: Option<&'a mut BoundedTopKHeap<'arena, K>>,
    /// Unbounded group accumulator used when `heap` is `None`.
    groups: &'a mut Vec<MergedGroup<K>>,
    /// Running heap byte total for `heap` (if `Some`) or `groups` (if `None`).
    groups_bytes: &'a mut usize,
    /// Live working-set reservation governing `table` and `heap`/`groups`.
    tracked: &'a mut TrackedReservation,
    /// Test-only split diagnostics accumulated across 8-way [`SubSplitFilter`]
    /// refinements and leaf folds.
    #[cfg(test)]
    split_diag: &'a mut MergeSplitDiagnostics,
}

/// Folds read-only `rider_chunks` and `distinct_chunks` whose group hash
/// matches `group_filter` directly into `sink.table` without exceeding
/// `max_groups`, recursively refining `group_filter` 8-way (`+3` hash bits per
/// level) on group-capacity overflow with zero physical pair or rider scatter.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if any table, dedup, or
/// output allocation exceeds `ctx.memory_pool` / `ctx.phase_grant`, or
/// [`DataFusionError::Execution`] on cancellation.
fn fold_grouped_source_runs_subsplit<'arena, K: MergeGroupKey>(
    rider_chunks: &[RiderChunk<K>],
    distinct_chunks: &[(usize, DistinctPartitionChunks<K>)],
    (group_filter, max_groups, depth): (SubSplitFilter, usize, u8),
    ctx: &PartitionMergeContext<'arena>,
    sink: &mut SourceFoldSink<'_, 'arena, K>,
) -> DataFusionResult<()> {
    if !try_fold_grouped_source_runs(
        rider_chunks,
        distinct_chunks,
        (group_filter, max_groups),
        ctx,
        sink,
    )? {
        refine_grouped_source_runs(
            rider_chunks,
            distinct_chunks,
            (group_filter, max_groups, depth),
            ctx,
            sink,
        )?;
    }
    Ok(())
}

/// Replays a full group route over its disjoint children using the same backing.
///
/// # Errors
/// Propagates exhausted routing bits, cancellation and admission failures.
fn refine_grouped_source_runs<'arena, K: MergeGroupKey>(
    rider_chunks: &[RiderChunk<K>],
    distinct_chunks: &[(usize, DistinctPartitionChunks<K>)],
    (group_filter, max_groups, depth): (SubSplitFilter, usize, u8),
    ctx: &PartitionMergeContext<'arena>,
    sink: &mut SourceFoldSink<'_, 'arena, K>,
) -> DataFusionResult<()> {
    if !group_filter.can_refine() {
        return Err(DataFusionError::ResourcesExhausted(
            "group owner route bits exhausted".to_owned(),
        ));
    }
    sink.table.clear();
    let next_depth = depth.saturating_add(1);
    #[cfg(test)]
    {
        sink.split_diag.radix_splits = sink.split_diag.radix_splits.saturating_add(1);
        sink.split_diag.max_split_depth = sink.split_diag.max_split_depth.max(next_depth);
    }
    for sub in 0..8u64 {
        fold_grouped_source_runs_subsplit(
            rider_chunks,
            distinct_chunks,
            (group_filter.refine_child(sub), max_groups, next_depth),
            ctx,
            sink,
        )?;
    }
    Ok(())
}

/// Publishes a complete route or returns false on actual group-table overflow.
///
/// # Errors
/// Propagates cancellation and reservation failures without emitting partial groups.
fn try_fold_grouped_source_runs<'arena, K: MergeGroupKey>(
    rider_chunks: &[RiderChunk<K>],
    distinct_chunks: &[(usize, DistinctPartitionChunks<K>)],
    (group_filter, max_groups): (SubSplitFilter, usize),
    ctx: &PartitionMergeContext<'arena>,
    sink: &mut SourceFoldSink<'_, 'arena, K>,
) -> DataFusionResult<bool> {
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    sink.table.clear();
    let mut prev_alloc = sink.table.allocated_bytes();
    let base_bytes = *sink.groups_bytes;
    sink.tracked.sync(base_bytes.saturating_add(prev_alloc))?;

    for chunk in rider_chunks {
        if !sink.table.try_merge_rider_chunk_filtered(
            chunk,
            (group_filter, max_groups),
            ctx,
            sink.tracked,
            base_bytes,
            &mut prev_alloc,
        )? {
            return Ok(false);
        }
    }

    for (distinct_idx, dchunks) in distinct_chunks {
        if !dchunks.fold_filtered_into_merge_table(
            *distinct_idx,
            (group_filter, max_groups),
            sink.table,
            ctx,
            (sink.tracked, base_bytes),
            sink.scratch,
        )? {
            return Ok(false);
        }
    }

    if sink.table.is_empty() {
        return Ok(true);
    }

    #[cfg(test)]
    {
        sink.split_diag.max_leaf_table_cap = sink
            .split_diag
            .max_leaf_table_cap
            .max(sink.table.keys_capacity());
        sink.split_diag.min_leaf_base_bytes = Some(
            sink.split_diag
                .min_leaf_base_bytes
                .map_or(base_bytes, |prev| prev.min(base_bytes)),
        );
        sink.split_diag.post_dedup_group_reprobes = sink.table.post_dedup_group_reprobes();
        sink.split_diag.group_table_lookups = sink.table.group_table_lookups();
    }
    let drained = sink
        .table
        .try_drain_groups(sink.tracked, base_bytes, ctx.cancel)?;
    if let Some(heap) = sink.heap.as_deref_mut() {
        let drained_bytes = merged_groups_bytes(&drained);
        let base = drained_bytes.saturating_add(sink.table.allocated_bytes());
        heap.try_offer_all(drained, sink.tracked, base, ctx.cancel)?;
        *sink.groups_bytes = heap.allocated_bytes();
    } else {
        let drained_items_bytes: usize = drained.iter().map(MergedGroup::allocated_bytes).sum();
        let drained_spine_bytes = drained
            .capacity()
            .saturating_mul(size_of::<MergedGroup<K>>());
        let drained_inner_bytes = drained_items_bytes
            .saturating_sub(drained.len().saturating_mul(size_of::<MergedGroup<K>>()));
        let live = (*sink.groups_bytes)
            .saturating_add(sink.table.allocated_bytes())
            .saturating_add(drained_inner_bytes)
            .saturating_add(drained_spine_bytes);
        sink.tracked.sync_exact(live)?;
        let cap_before = sink.groups.capacity();
        sink.tracked.reserve_list(sink.groups, drained.len())?;
        sink.groups.extend(drained);
        let cap_delta = sink.groups.capacity().saturating_sub(cap_before);
        *sink.groups_bytes = sink
            .groups_bytes
            .saturating_add(drained_inner_bytes)
            .saturating_add(cap_delta.saturating_mul(size_of::<MergedGroup<K>>()));
    }
    sink.tracked.sync_exact(
        sink.table
            .allocated_bytes()
            .saturating_add(*sink.groups_bytes),
    )?;
    Ok(true)
}
