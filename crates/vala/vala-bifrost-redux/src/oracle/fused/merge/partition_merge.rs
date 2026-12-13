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
    /// Each refinement exposes eight disjoint child routes.
    const CHILD_ROUTES: usize = 8;
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_rows: usize = rider_chunks.iter().map(RiderChunk::len).sum();
    let total_pairs: usize = distinct_chunks.iter().map(|(_, c)| c.total_pairs()).sum();
    let mut tracked = TrackedReservation::for_merge_work(
        "FusedDistinct::merge_partition",
        ctx.memory_pool,
        ctx.phase_grant,
    );
    if total_rows == 0 && total_pairs == 0 {
        return Ok(MergedPartition {
            groups: Vec::new(),
            reservations: GroupReservations::new(ctx.memory_pool),
            #[cfg(test)]
            split_diag: MergeSplitDiagnostics::default(),
        });
    }

    let collect_values = ctx.mode.is_partial();
    let effective_top_k = if collect_values { None } else { ctx.top_k };
    if let Some(tk) = effective_top_k
        && tk.limit == 0
    {
        release_partition_source_chunks(rider_chunks, distinct_chunks, ctx.ingest_res);
        return Ok(MergedPartition {
            groups: Vec::new(),
            reservations: GroupReservations::new(ctx.memory_pool),
            #[cfg(test)]
            split_diag: MergeSplitDiagnostics::default(),
        });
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
    let direct_est_bytes = MergeTable::<K>::estimate_capacity_bytes(
        direct_init_cap,
        ctx.rider_kinds.len(),
        ctx.num_distincts,
        collect_values,
    );
    if group_bound <= max_groups && direct_est_bytes <= table_budget {
        let init_cap = direct_init_cap;
        let est_bytes = direct_est_bytes;
        tracked.sync_exact(est_bytes)?;

        let mut table =
            MergeTable::with_capacity(init_cap, ctx.rider_kinds, ctx.num_distincts, collect_values);
        let mut prev_alloc = table.allocated_bytes();
        tracked.sync_exact(prev_alloc)?;

        let mut rider_chunks = rider_chunks;
        for chunk in rider_chunks.drain(..) {
            if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let freed = chunk.allocated_bytes();
            table.merge_rider_chunk(&chunk, ctx, &mut tracked, 0, &mut prev_alloc)?;
            drop(chunk);
            if let Some(ingest) = ctx.ingest_res {
                ingest.release(freed);
            }
        }

        release_rider_list(rider_chunks, 0, ctx.ingest_res);

        if ctx.max_dedup_threads > 1
            && !distinct_chunks
                .iter()
                .any(|(_, c)| matches!(c, DistinctPartitionChunks::Mixed(_)))
        {
            for (index, chunks) in distinct_chunks {
                chunks.fold_into_merge_table(
                    index,
                    &mut table,
                    ctx,
                    (&mut tracked, 0),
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
                    &mut table,
                    ctx,
                    (&mut tracked, 0),
                    scratch,
                )? {
                    return Err(DataFusionError::ResourcesExhausted(
                        "direct group capacity exceeded".to_owned(),
                    ));
                }
            }
            release_partition_source_chunks(Vec::new(), distinct_chunks, ctx.ingest_res);
        }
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
        let out = table.try_drain_groups(&mut tracked, 0, ctx.cancel)?;
        drop(table);
        let final_groups = if let Some(tk) = effective_top_k {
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
        tracked.transfer_retained_groups(merged_groups_bytes(&final_groups), ctx.memory_pool)?;
        let reservations = GroupReservations::single(ctx.memory_pool, tracked)?;
        return Ok(MergedPartition {
            groups: final_groups,
            reservations,
            #[cfg(test)]
            split_diag: direct_diag,
        });
    }

    // Bounded source-run owner folding via progressive 8-way `SubSplitFilter`
    // refinement over the immutable ingest chunks — zero physical pair or
    // rider scatter.
    #[cfg(test)]
    let mut split_diag = MergeSplitDiagnostics {
        radix_splits: 0,
        max_split_depth: 0,
        max_leaf_table_cap: 0,
        used_parallel: false,
        min_leaf_base_bytes: None,
        post_dedup_group_reprobes: 0,
        group_table_lookups: 0,
    };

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
        top_k: effective_top_k,
        partition_plan: ctx.partition_plan,
        owner_share: ctx.owner_share,
        phase_grant: ctx.phase_grant,
    };

    let mut table = admitted_table(max_groups, ctx, &mut tracked)?;
    let mut serial_heap = effective_top_k
        .map(|tk| {
            BoundedTopKHeap::try_new(
                tk,
                ctx.arena,
                total_rows.saturating_add(total_pairs),
                ctx.heap_budget(),
                &mut tracked,
                table.allocated_bytes(),
            )
        })
        .transpose()?;
    let mut all_groups = Vec::new();
    let mut all_groups_bytes = serial_heap
        .as_ref()
        .map_or(0, BoundedTopKHeap::allocated_bytes);
    let mut sink = SourceFoldSink {
        scratch,
        table: &mut table,
        heap: serial_heap.as_mut(),
        groups: &mut all_groups,
        groups_bytes: &mut all_groups_bytes,
        tracked: &mut tracked,
        #[cfg(test)]
        split_diag: &mut split_diag,
    };
    let complete = try_fold_grouped_source_runs(
        &rider_chunks,
        &distinct_chunks,
        (root_filter, max_groups),
        &fold_ctx,
        &mut sink,
    )?;
    if !complete
        && ctx.max_dedup_threads > 1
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
                        collect_values,
                    )
            },
            |threshold| total_rows.saturating_add(total_pairs) >= threshold,
        )
    {
        // Return the failed root's backing before the children divide its share.
        drop(table);
        drop(serial_heap);
        scratch.release_tables();
        tracked.sync_exact(0)?;
        #[cfg(test)]
        {
            split_diag.used_parallel = true;
            split_diag.radix_splits = 1;
            split_diag.max_split_depth = 1;
        }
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
            collect_values,
            sub_table_budget,
        )
        .ok_or_else(|| {
            DataFusionError::ResourcesExhausted("group sub-owner cannot fit one group".to_owned())
        })?
        .min(direct_threshold.unwrap_or(owner_max_groups).max(1))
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
            top_k: effective_top_k,
            partition_plan: ctx.partition_plan,
            owner_share: sub_share,
            phase_grant: ctx.phase_grant,
        };
        let mut completed = std::array::from_fn::<_, CHILD_ROUTES, _>(|_| None);
        let mut count = 0;
        let result = std::thread::scope(|s| {
            let handles = std::array::from_fn::<_, CHILD_ROUTES, _>(|w_idx| {
                (w_idx < num_threads).then(|| {
                    let riders_ref = &rider_chunks;
                    let distincts_ref = &distinct_chunks;
                    let next_slice = &next_slice;
                    let sub_ctx = &sub_ctx;
                    let local_cancel = &local_cancel;
                    s.spawn(move || {
                        let res = (|| -> DataFusionResult<ParallelSubBucketOut<K>> {
                            let mut w_tracked = TrackedReservation::for_merge_work(
                                format!("FusedDistinct::merge_owner_slice[{w_idx}]"),
                                sub_ctx.memory_pool,
                                sub_ctx.phase_grant,
                            );
                            let mut table =
                                admitted_table(sub_max_groups, sub_ctx, &mut w_tracked)?;
                            let mut local_heap = effective_top_k
                                .map(|tk| {
                                    BoundedTopKHeap::try_new(
                                        tk,
                                        sub_ctx.arena,
                                        total_rows
                                            .saturating_add(total_pairs)
                                            .div_ceil(num_threads),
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
                            let mut scratch =
                                GroupFoldScratch::new(distincts_ref, sub_ctx.owner_share);
                            loop {
                                if sub_ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                                    return Err(DataFusionError::Execution(
                                        "query cancelled".to_owned(),
                                    ));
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
                            drop(scratch);
                            drop(table);
                            if let Some(heap) = local_heap {
                                local_groups =
                                    heap.try_into_sorted_groups(&mut w_tracked, sub_ctx.cancel)?;
                            }
                            let out_bytes = merged_groups_bytes(&local_groups);
                            w_tracked.transfer_retained_groups(out_bytes, sub_ctx.memory_pool)?;
                            #[cfg(test)]
                            {
                                Ok((local_groups, w_tracked, w_diag))
                            }
                            #[cfg(not(test))]
                            {
                                Ok((local_groups, w_tracked))
                            }
                        })();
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
                        let (groups, reservation, diag) = out;
                        split_diag.merge_from(diag);
                        (groups, reservation)
                    };
                    completed[count] = Some(out);
                    count += 1;
                },
            )
        });
        release_partition_source_chunks(rider_chunks, distinct_chunks, ctx.ingest_res);
        result?;

        if let Some(tk) = effective_top_k {
            let expected = completed
                .iter()
                .flatten()
                .map(|(groups, _)| groups.len())
                .sum();
            let mut merged_heap = BoundedTopKHeap::try_new(
                tk,
                ctx.arena,
                expected,
                ctx.heap_budget(),
                &mut tracked,
                0,
            )?;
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
        return Ok(MergedPartition {
            groups: all_groups,
            reservations: worker_reservations,
            #[cfg(test)]
            split_diag,
        });
    }

    if !complete {
        refine_grouped_source_runs(
            &rider_chunks,
            &distinct_chunks,
            (root_filter, max_groups, 0),
            &fold_ctx,
            &mut sink,
        )?;
    }
    release_partition_source_chunks(rider_chunks, distinct_chunks, ctx.ingest_res);
    drop(table);
    if let Some(heap) = serial_heap {
        all_groups = heap.try_into_sorted_groups(&mut tracked, fold_ctx.cancel)?;
    }
    tracked.transfer_retained_groups(merged_groups_bytes(&all_groups), ctx.memory_pool)?;
    let reservations = GroupReservations::single(ctx.memory_pool, tracked)?;
    Ok(MergedPartition {
        groups: all_groups,
        reservations,
        #[cfg(test)]
        split_diag,
    })
}

/// Output returned by one parallel owner-fold merge worker.
#[cfg(test)]
type ParallelSubBucketOut<K> = (
    Vec<MergedGroup<K>>,
    TrackedReservation,
    MergeSplitDiagnostics,
);

/// Output returned by one parallel owner-fold merge worker.
#[cfg(not(test))]
type ParallelSubBucketOut<K> = (Vec<MergedGroup<K>>, TrackedReservation);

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

