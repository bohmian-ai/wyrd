use super::{
    ARC_OWNER_RUN_VEC_INNER_BYTES, AggregateOutputMode, Arc, ArenaStr, BYTE_HASHER_SEED,
    BoundedTopKHeap, ByteArena, CancelOnDropGuard, CancellationToken, DENSE_INT_GROUP_LIMIT,
    DataFusionError, DataFusionResult, DedupContext, DictDistinctPair, DictDistinctPartitionChunks,
    DictOwnerRuns, DictRegistry, DictRiderChunk, DistinctLayout, DistinctPair,
    DistinctPartitionChunks, DistinctScalar, DistinctStreamSet, DistinctTopKSpec,
    FusedDistinctAggregator, FusedDistinctSpec, FusedGroupKey, FusedReservation, GlobalDictEntry,
    GroupFoldScratch, GroupReservations, GroupedMergePlan, GroupedMergeResources, GroupedMergeSpec,
    HashSet, IngestBudget, IngestReservationPool, Int64GroupKey, LocalByteHasher, MemoryPool,
    MergeGroupKey, MergeTable, MergedGroup, MixedColumn, Mutex, OWNER_CHILDREN, OwnerRunKey,
    OwnerRunRef, PairScratch, PartitionMergeContext, PartitionPlan, PayloadStats, RecordBatch,
    RetainedMergeGroups, RetainedMergeOutput, RiderChunk, RiderKind, RiderState, T1_DEFAULT_BYTES,
    TrackedReservation, TypedDictDistinctStream, acquire_distinct_merge_grant, append_blocks,
    collect_worker_results_prefer_root_cause, convert_int64_merged_groups_admitted,
    count_owner_run_entries_for_partition, dedup_global_dict_with_owner_runs,
    dedup_global_mixed_bytes, emit_dict_merged_batch, emit_merged_batch,
    extend_admitted_merged_groups, grouped_merge_grant, hashset_owner_run_key_bytes,
    merge_directory, merge_partition, merged_groups_bytes, owner_region_retained_bytes_for_sizes,
    push_admitted_vec_with, run_dict_grouped_merge, schedule_vec, vec_growth_bytes_for,
};
#[cfg(any(test, feature = "test-support"))]
use super::{AtomicUsize, Ordering};
#[cfg(test)]
use super::{ORDINARY_FOLDS, SCRATCH_BUILDS};

/// One global distinct partition work item for parallel merge.
pub(super) enum GlobalDistinctWorkItem {
    /// Standard typed distinct partition chunks (`I32`/`I64`/`U64`/`ArenaStr`).
    Standard(usize, DistinctPartitionChunks<()>),
    /// Pre-bucketed immutable [`DictOwnerRuns`] for one partition (optionally
    /// combined with dynamic [`GlobalDictEntry`] chunks from uncached dicts).
    OwnerRuns {
        /// Distinct aggregate column index.
        d_idx: usize,
        /// Radix partition index `0..partition_plan.num_partitions`.
        part_idx: usize,
        /// Shared deduplicated list of `(dict_id, Arc<DictOwnerRuns>)` across workers.
        runs: Arc<Vec<(u32, Arc<DictOwnerRuns>)>>,
        /// Optional dynamic dictionary blocks from uncached/fallback slices.
        dict_blocks: Vec<Vec<GlobalDictEntry>>,
    },
    /// Mixed partition combining dictionary entries (dynamic and/or owner runs)
    /// and arena-backed byte pairs.
    MixedBytes {
        /// Distinct aggregate column index.
        d_idx: usize,
        /// Radix partition index `0..partition_plan.num_partitions`.
        part_idx: usize,
        /// Shared deduplicated list of `(dict_id, Arc<DictOwnerRuns>)` across workers.
        runs: Arc<Vec<(u32, Arc<DictOwnerRuns>)>>,
        /// Dynamic dictionary blocks.
        dict_blocks: Vec<Vec<GlobalDictEntry>>,
        /// Arena-backed byte pairs.
        arena_blocks: Vec<Vec<DistinctPair<(), ArenaStr>>>,
    },
}

/// Return payload of one parallel global distinct merge worker paired with
/// its live reservation covering emitted `Partial` distinct values.
pub(super) type GlobalMergeWorkerOut = (Vec<u64>, Vec<Vec<DistinctScalar>>, TrackedReservation);

/// One grouped radix partition's combined worker rider and distinct chunks.
pub(super) type GroupedPartitionWork<K> =
    (Vec<RiderChunk<K>>, Vec<(usize, DistinctPartitionChunks<K>)>);

/// Return payload of one parallel grouped radix partition merge worker.
type GroupedMergeWorkerOut<K> = (Vec<MergedGroup<K>>, GroupReservations);

/// Owns work slots through dispatch or result slots through consolidation.
pub(super) struct MergeQueue<T> {
    /// Scheduled work or joined outputs in consumption order.
    pub(super) items: Vec<T>,
    /// Covers the vector, including overlapping buffers during growth.
    charge: TrackedReservation,
}

impl<T> MergeQueue<T> {
    /// Reserves known scheduling capacity before allocating it.
    ///
    /// # Errors
    /// Returns the pool refusal before any work is moved.
    pub(super) fn new(pool: &Arc<dyn MemoryPool>, capacity: usize) -> DataFusionResult<Self> {
        let mut charge = TrackedReservation::new("FusedDistinct::queue", pool);
        Ok(Self {
            items: schedule_vec(&mut charge, capacity)?,
            charge,
        })
    }

    /// Adds one populated global route without reserving unoccupied routes.
    ///
    /// # Errors
    /// Refusal preserves all previously queued work.
    pub(super) fn push(&mut self, item: T) -> DataFusionResult<()> {
        self.charge.reserve_list(&mut self.items, 1)?;
        self.items.push(item);
        Ok(())
    }
}

/// Runs `work_items` across up to `target_partitions.max(1).min(work_items.len())`
/// bounded workers pulling dynamically from a shared work queue: inline on the
/// current thread when `num_merge_workers == 1`, or via `std::thread::scope`
/// when `num_merge_workers > 1`. Cancels sibling workers immediately on the
/// first error and joins every worker cleanly before returning.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation, lock poison, or
/// worker panic, or propagates any worker error.
pub(super) fn run_bounded_merge_workers_sync<Work, Out, WorkerFn>(
    work_items: MergeQueue<Work>,
    target_partitions: usize,
    cancel: Option<&CancellationToken>,
    task_label: &'static str,
    worker_fn: WorkerFn,
) -> DataFusionResult<MergeQueue<Out>>
where
    Work: Send,
    Out: Send,
    WorkerFn:
        Fn(&Mutex<std::vec::IntoIter<Work>>, CancellationToken) -> DataFusionResult<Out> + Sync,
{
    let MergeQueue {
        items: work_items,
        mut charge,
    } = work_items;

    if !work_items.is_empty() && cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let num_merge_workers = target_partitions.max(1).min(work_items.len());
    let mut output_charge = charge.split(0);
    let mut outputs = MergeQueue {
        items: schedule_vec(&mut output_charge, num_merge_workers)?,
        charge: output_charge,
    };
    if num_merge_workers == 0 {
        return Ok(outputs);
    }
    let queue = Mutex::new(work_items.into_iter());
    let child_cancel = match cancel {
        Some(parent) => parent.child_token(),
        None => CancellationToken::new(),
    };
    let _cancel_on_drop = CancelOnDropGuard(child_cancel.clone());

    if num_merge_workers == 1 {
        outputs.items.push(worker_fn(&queue, child_cancel)?);
        return Ok(outputs);
    }

    std::thread::scope(|s| {
        let mut handles = schedule_vec(&mut charge, num_merge_workers)?;
        for _ in 0..num_merge_workers {
            let queue = &queue;
            let cancel_c = child_cancel.clone();
            let worker_fn_ref = &worker_fn;
            handles.push(s.spawn(move || {
                let res = worker_fn_ref(queue, cancel_c.clone());
                if res.is_err() {
                    cancel_c.cancel();
                }
                res
            }));
        }
        collect_worker_results_prefer_root_cause(
            handles.into_iter().map(|h| {
                h.join().map_err(|_| {
                    child_cancel.cancel();
                    DataFusionError::Execution(format!("{task_label} worker panicked"))
                })?
            }),
            |out| outputs.items.push(out),
        )
    })?;
    Ok(outputs)
}

/// Observes partition admission and worker scratch reuse in grouped merges.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
pub(crate) struct GroupedMergeDiagnostics {
    /// Actual working bytes granted to the dictionary phase before workers start.
    #[cfg(test)]
    pub(super) dict_grant_bytes: AtomicUsize,
    /// Completed dictionary leaves offered to the worker heap.
    #[cfg(test)]
    pub(super) dict_top_k_leaves: AtomicUsize,
    /// Populated partitions claimed by workers.
    #[cfg(test)]
    pub(crate) partitions: AtomicUsize,
    /// Workers funded for independent partitions.
    pub(super) owners: AtomicUsize,
    /// Pair tables constructed while folding partitions.
    #[cfg(test)]
    pub(super) scratch_builds: AtomicUsize,
    /// Composite groups folded across completed prefixes.
    pub(crate) composite_groups_folded: AtomicUsize,
    /// Composite unique non-null `(group, value)` pairs folded across owners.
    pub(crate) composite_unique_pairs: AtomicUsize,
    /// Global allocator calls observed during compact composite candidate visits.
    pub(crate) composite_candidate_allocations: AtomicUsize,
    /// Maximum worker-local compact Top-K heap length observed.
    pub(crate) composite_max_worker_heap_len: AtomicUsize,
    /// Maximum final compact Top-K heap length observed.
    pub(crate) composite_max_final_heap_len: AtomicUsize,
    /// Winning composite string representatives materialized at output.
    pub(crate) composite_winner_strings: AtomicUsize,
}

/// Schedules whole partitions largest first. A worker folds the root before
/// handing any overflow to child owners and retains only its Top-K winners when requested.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or merge failure.
pub(super) fn run_grouped_merge<K: MergeGroupKey>(
    part_riders: Vec<Vec<RiderChunk<K>>>,
    part_distincts: Vec<Vec<Option<DistinctPartitionChunks<K>>>>,
    indices: TrackedReservation,
    merge_spec: GroupedMergeSpec,
    merge_resources: GroupedMergeResources<'_>,
) -> DataFusionResult<(Vec<MergedGroup<K>>, GroupReservations)> {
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
    let mut schedule = TrackedReservation::new("FusedDistinct::schedule", &memory_pool);
    let mut staging = TrackedReservation::new("FusedDistinct::schedule_staging", &memory_pool);
    let mut sized_parts: Vec<(usize, usize, GroupedPartitionWork<K>)> =
        schedule_vec(&mut staging, part_riders.len())?;
    for (rcs, dcs) in part_riders.into_iter().zip(part_distincts) {
        let mut distinct_vec: Vec<(usize, DistinctPartitionChunks<K>)> =
            schedule_vec(&mut schedule, dcs.iter().flatten().count())?;
        distinct_vec.extend(
            dcs.into_iter()
                .enumerate()
                .filter_map(|(i, c)| c.map(|v| (i, v))),
        );
        if !rcs.is_empty() || !distinct_vec.is_empty() {
            let pairs = distinct_vec.iter().map(|(_, c)| c.total_pairs()).sum();
            let rows = rcs.iter().map(RiderChunk::len).sum();
            sized_parts.push((pairs, rows, (rcs, distinct_vec)));
        }
    }
    drop(indices);
    sized_parts.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let group_bytes =
        |n| MergeTable::<K>::working_bytes(n, rider_kinds.len(), num_distincts, mode.is_partial());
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
                    size_of::<DistinctPair<K, ArenaStr>>(),
                    size_of::<K>(),
                    DENSE_INT_GROUP_LIMIT * size_of::<u32>(),
                )
                .saturating_add(payload.largest)
            },
            payload.total,
        ),
        effective_top_k.map(|tk| (tk, BoundedTopKHeap::<K>::entry_bytes())),
    )?;
    #[cfg(any(test, feature = "test-support"))]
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

    // Enforce one query-wide CPU worker budget:
    // num_merge_workers * inner_dedup_threads <= cpu_budget.
    let num_merge_workers = phase_grant.active_owners();
    let inner_dedup_threads = (cpu_budget / num_merge_workers).max(1);
    let arena_c = Arc::clone(&arena);
    let pool_c = Arc::clone(&memory_pool);
    let ingest_c = Arc::clone(&ingest_pool);
    let rider_kinds_c = Arc::clone(&rider_kinds);
    let phase_grant_c = phase_grant;
    #[cfg(test)]
    let diagnostics_c = diagnostics.clone();
    let mut worker_outputs: MergeQueue<GroupedMergeWorkerOut<K>> = run_bounded_merge_workers_sync(
        work_items,
        num_merge_workers,
        cancel,
        "grouped distinct merge",
        move |queue, cancel_c| {
            let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
            let ctx = PartitionMergeContext {
                rider_kinds: &rider_kinds_c,
                num_distincts,
                mode,
                arena: &arena_c,
                hasher: &hasher,
                memory_pool: &pool_c,
                ingest_res: Some(&ingest_c),
                max_dedup_threads: inner_dedup_threads,
                cancel: Some(&cancel_c),
                top_k: effective_top_k,
                partition_plan,
                owner_share,
                phase_grant: Some(&phase_grant_c),
            };
            let mut topk_res = effective_top_k
                .map(|_| TrackedReservation::within_grant(Arc::clone(&phase_grant_c)));
            let mut topk_heap = effective_top_k
                .zip(topk_res.as_mut())
                .map(|(tk, res)| {
                    BoundedTopKHeap::try_new(
                        tk,
                        &arena_c,
                        heap_capacity,
                        phase_grant_c.owner_share().bytes(),
                        res,
                        0,
                    )
                })
                .transpose()?;
            let mut local_groups = Vec::new();
            let mut local_res = GroupReservations::new(&pool_c);
            let mut local_spine_res =
                TrackedReservation::new("FusedDistinct::worker_groups_spine", &pool_c);
            let mut scratch =
                GroupFoldScratch::with_payload(sizes, owner_share.bytes() / 2, payload.largest);
            loop {
                if cancel_c.is_cancelled() {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let Some(item) = queue
                    .lock()
                    .map_err(|_| DataFusionError::Execution("merge queue lock poisoned".into()))?
                    .next()
                else {
                    break;
                };
                let (rc, dc) = item;
                #[cfg(test)]
                {
                    ORDINARY_FOLDS.set(ORDINARY_FOLDS.get() + 1);
                    if let Some(diag) = &diagnostics_c {
                        diag.partitions.fetch_add(1, Ordering::Relaxed);
                    }
                }
                #[cfg(test)]
                let before = SCRATCH_BUILDS.get();
                let (p_groups, reservations) =
                    merge_partition(&mut scratch, rc, dc, &ctx)?.into_parts();
                #[cfg(test)]
                if let Some(diag) = &diagnostics_c {
                    diag.scratch_builds
                        .fetch_add(SCRATCH_BUILDS.get() - before, Ordering::Relaxed);
                }
                if let (Some(heap), Some(res)) = (&mut topk_heap, &mut topk_res) {
                    heap.try_offer_all(p_groups, res, 0, Some(&cancel_c))?;
                    // Sync bounded Top-K reservation BEFORE dropping full partition reservation.
                    res.sync_exact(heap.allocated_bytes())?;
                    drop(reservations);
                } else {
                    extend_admitted_merged_groups(
                        &mut local_groups,
                        &mut local_res,
                        &mut local_spine_res,
                        p_groups,
                        reservations,
                    )?;
                }
            }
            if let (Some(heap), Some(mut res)) = (topk_heap, topk_res) {
                let kept = heap.try_into_sorted_groups(&mut res, Some(&cancel_c))?;
                res.transfer_retained_groups(merged_groups_bytes(&kept), &pool_c)?;
                let retained = GroupReservations::single(&pool_c, res)?;
                return Ok((kept, retained));
            }
            if local_spine_res.reserved_bytes() > 0 {
                local_res.push(local_spine_res)?;
            }
            Ok((local_groups, local_res))
        },
    )?;
    drop(schedule);

    if let Some(tk) = effective_top_k {
        let mut final_res = TrackedReservation::new("FusedDistinct::final_top_k", &memory_pool);
        let expected = worker_outputs
            .items
            .iter()
            .map(|(groups, _)| groups.len())
            .sum();
        let mut final_heap =
            BoundedTopKHeap::try_new(tk, &arena, expected, owner_share.bytes(), &mut final_res, 0)?;
        for (lg, lr) in worker_outputs.items.drain(..) {
            final_heap.try_offer_all(lg, &mut final_res, 0, cancel)?;
            drop(lr);
        }
        let winning = final_heap.try_into_final_groups(&mut final_res, cancel)?;
        final_res.sync_exact(merged_groups_bytes(&winning))?;
        return Ok((winning, GroupReservations::single(&memory_pool, final_res)?));
    }

    if worker_outputs.items.len() == 1 {
        let Some((lg, lr)) = worker_outputs.items.pop() else {
            return Ok((Vec::new(), GroupReservations::new(&memory_pool)));
        };
        return Ok((lg, lr));
    }

    let total_groups: usize = worker_outputs.items.iter().map(|(lg, _)| lg.len()).sum();
    let mut combined_spine_res =
        TrackedReservation::new("FusedDistinct::combined_groups_spine", &memory_pool);
    combined_spine_res.try_grow_to(total_groups.saturating_mul(size_of::<MergedGroup<K>>()))?;
    let mut all_groups = Vec::with_capacity(total_groups);
    let slots = worker_outputs
        .items
        .iter()
        .map(|(_, r)| r.len())
        .sum::<usize>()
        + 1;
    let mut group_reservations = GroupReservations::with_capacity(&memory_pool, slots)?;
    for (lg, mut lr) in worker_outputs.items.drain(..) {
        let dropped_spine = lg.capacity().saturating_mul(size_of::<MergedGroup<K>>());
        all_groups.extend(lg);
        lr.release_spine(dropped_spine);
        group_reservations.append(lr)?;
    }
    combined_spine_res.sync_exact(
        all_groups
            .capacity()
            .saturating_mul(size_of::<MergedGroup<K>>()),
    )?;
    if combined_spine_res.reserved_bytes() > 0 {
        group_reservations.push(combined_spine_res)?;
    }
    Ok((all_groups, group_reservations))
}

/// Merges `W` worker-local [`FusedDistinctAggregator`] states in parallel
/// across bounded `tokio::task::JoinSet` workers (`W_merge <= target_partitions`)
/// and emits the final or partial [`RecordBatch`] paired with its live output
/// [`FusedReservation`].
///
/// - Combines worker [`ByteArena`]s in `O(W)` with zero byte copies.
/// - Retains arena reservation ownership continuously through batch emission
///   with zero release/reacquire gap, and returns the output batch
///   [`FusedReservation`] so the caller's stream retains it until emitted or
///   dropped.
/// - When `top_k` is `Some` (in `Single`/`Final` mode only), feeds each
///   completed hash partition's folded groups straight into a bounded
///   per-partition Top-K heap (`limit + offset`), drops the full partition
///   immediately, merges the bounded heaps, and emits only the winning
///   `<= limit` rows.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, task join failure, UTF-8
/// validation error, or Arrow batch construction error.
pub(crate) async fn merge_workers_parallel(
    spec: FusedDistinctSpec,
    workers: Vec<FusedDistinctAggregator>,
    mode: AggregateOutputMode,
    memory_pool: Arc<dyn MemoryPool>,
    target_partitions: usize,
    cancel: Option<&CancellationToken>,
    top_k: Option<DistinctTopKSpec>,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    merge_workers_parallel_impl(
        spec,
        workers,
        mode,
        memory_pool,
        target_partitions,
        cancel,
        top_k,
        #[cfg(any(test, feature = "test-support"))]
        None,
    )
    .await
}

/// Shared async implementation of [`merge_workers_parallel`] delegating to the
/// single canonical [`merge_workers_to_retained`] engine on a blocking worker
/// thread and emitting the final Arrow [`RecordBatch`] while retaining backing
/// reservations continuously through emission.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, task join failure, UTF-8
/// validation error, or Arrow batch construction error.
#[cfg_attr(
    any(test, feature = "test-support"),
    expect(
        clippy::too_many_arguments,
        reason = "internal parallel merge implementation passing spec, workers, mode, pool, parallelism, cancel, Top-K, and test-only skew hooks"
    )
)]
pub(crate) async fn merge_workers_parallel_impl(
    spec: FusedDistinctSpec,
    workers: Vec<FusedDistinctAggregator>,
    mode: AggregateOutputMode,
    memory_pool: Arc<dyn MemoryPool>,
    target_partitions: usize,
    cancel: Option<&CancellationToken>,
    top_k: Option<DistinctTopKSpec>,
    #[cfg(any(test, feature = "test-support"))] diagnostics: Option<Arc<GroupedMergeDiagnostics>>,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let child_cancel = match cancel {
        Some(parent) => parent.child_token(),
        None => CancellationToken::new(),
    };
    let _cancel_on_drop = CancelOnDropGuard(child_cancel.clone());
    let cancel_for_task = child_cancel.clone();

    let mut handle = tokio::task::spawn_blocking(
        move || -> DataFusionResult<(RecordBatch, FusedReservation)> {
            #[cfg(any(test, feature = "test-support"))]
            let diag_for_emit = diagnostics.clone();
            let output = merge_workers_to_retained(
                spec.clone(),
                workers,
                mode,
                Arc::clone(&memory_pool),
                target_partitions,
                Some(&cancel_for_task),
                top_k,
                #[cfg(any(test, feature = "test-support"))]
                diagnostics,
            )?;
            let (batch, output_res) = match &output.groups {
                RetainedMergeGroups::Standard(gs) => emit_merged_batch(
                    &spec,
                    mode,
                    &output.arena,
                    gs,
                    &memory_pool,
                    Some(&cancel_for_task),
                )?,
                RetainedMergeGroups::Dict(gs) => emit_dict_merged_batch(
                    &spec,
                    mode,
                    &output.dicts,
                    gs,
                    &memory_pool,
                    Some(&cancel_for_task),
                    #[cfg(any(test, feature = "test-support"))]
                    diag_for_emit.as_deref(),
                )?,
            };
            drop(output);
            Ok((batch, output_res))
        },
    );

    match cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                child_cancel.cancel();
                let _ = (&mut handle).await;
                Err(DataFusionError::Execution("query cancelled".to_owned()))
            }
            res = &mut handle => res.map_err(|join_err| {
                DataFusionError::Execution(format!("distinct merge task failed: {join_err}"))
            })?,
        },
        None => handle.await.map_err(|join_err| {
            DataFusionError::Execution(format!("distinct merge task failed: {join_err}"))
        })?,
    }
}

/// Canonical merge implementation shared across width-1 synchronous callers
/// (`finish_final*`, `finish_partial*`), empty-input execution, and parallel
/// multi-worker execution (`merge_workers_parallel`).
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or merge failure.
#[cfg_attr(
    any(test, feature = "test-support"),
    expect(
        clippy::too_many_arguments,
        reason = "canonical merge implementation passing spec, workers, mode, pool, parallelism, cancel, Top-K, and test-only skew hooks"
    )
)]
pub(super) fn merge_workers_to_retained(
    spec: FusedDistinctSpec,
    mut workers: Vec<FusedDistinctAggregator>,
    mode: AggregateOutputMode,
    memory_pool: Arc<dyn MemoryPool>,
    target_partitions: usize,
    cancel: Option<&CancellationToken>,
    top_k: Option<DistinctTopKSpec>,
    #[cfg(any(test, feature = "test-support"))] diagnostics: Option<Arc<GroupedMergeDiagnostics>>,
) -> DataFusionResult<RetainedMergeOutput> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let num_distincts = spec.distincts.len();
    let effective_top_k = if mode.is_partial() { None } else { top_k };
    let rider_kinds: Arc<Vec<RiderKind>> =
        Arc::new(spec.riders.iter().map(|r| r.kind.clone()).collect());
    let cpu_budget = target_partitions.max(1);
    let mut total_consumed_rows = 0usize;
    let mut worker_arenas = Vec::with_capacity(workers.len());
    let mut worker_dicts = Vec::with_capacity(workers.len());
    let mut ingest_pool = IngestReservationPool::with_capacity(&memory_pool, workers.len())?;
    let mut worker_sets = Vec::with_capacity(workers.len());

    // If some workers stayed in zero-copy `GroupedDict` while others upgraded
    // to `Grouped` (e.g., mixed dictionary and non-dictionary spans), upgrade
    // the remaining `GroupedDict` workers BEFORE combining arenas.
    let any_arena_grouped = workers
        .iter()
        .any(|w| matches!(w.stream_set, DistinctStreamSet::Grouped { .. }));
    if any_arena_grouped {
        for w in &mut workers {
            w.ensure_arena_grouped()?;
        }
    }
    let partition_plan = workers
        .iter()
        .map(FusedDistinctAggregator::physical_plan)
        .min_by_key(PartitionPlan::num_partitions)
        .unwrap_or_else(|| PartitionPlan::for_estimate(0, 32, cpu_budget, 0, T1_DEFAULT_BYTES));
    let num_parts = partition_plan.num_partitions();

    let all_dict_grouped = !workers.is_empty()
        && workers
            .iter()
            .all(|w| matches!(w.stream_set, DistinctStreamSet::GroupedDict { .. }));

    let mut payload = PayloadStats::default();
    for w in &mut workers {
        if mode.is_partial() {
            w.stream_set.include_payload(&mut payload);
            for stream in &w.compact {
                if let TypedDictDistinctStream::Bytes(bytes) = stream {
                    payload.include(bytes.payload);
                }
            }
        }
        w.release_ingest_scratch()?;
    }
    let mut compact_charge = TrackedReservation::new("FusedDistinct::compact runs", &memory_pool);
    let mut compact_runs =
        FusedDistinctAggregator::compact_directory(&workers, &mut compact_charge)?;
    for w in workers {
        total_consumed_rows = total_consumed_rows.saturating_add(w.consumed_rows);
        worker_arenas.push(w.arena);
        worker_dicts.push(w.dict_registry);
        ingest_pool.push_worker(w.ingest_reservation);
        worker_sets.push(w.stream_set);
        if !w.compact.is_empty() {
            compact_runs.push(w.compact);
        }
    }

    let ingest_pool = Arc::new(ingest_pool);
    let mut arena = ByteArena::combine(worker_arenas);
    let dicts = match DictRegistry::try_combine(worker_dicts, &memory_pool, &ingest_pool) {
        Ok(combined) => Arc::new(combined),
        Err(err) => {
            drop(worker_sets);
            drop(compact_runs);
            drop(arena);
            drop(ingest_pool);
            return Err(err);
        }
    };
    if !compact_runs.is_empty() {
        arena.bind_group_dicts(Arc::clone(&dicts));
    }
    let arena = Arc::new(arena);
    let retained_backing_bytes = arena
        .allocated_bytes()
        .saturating_add(dicts.allocated_bytes());

    if total_consumed_rows == 0 || effective_top_k.is_some_and(|tk| tk.limit == 0) {
        drop(worker_sets);
        drop(compact_runs);
        ingest_pool.shrink_to(retained_backing_bytes);
        return Ok(RetainedMergeOutput {
            arena,
            dicts,
            groups: RetainedMergeGroups::Standard(Vec::new()),
            _arena_reservation: ingest_pool,
            _group_reservations: GroupReservations::new(&memory_pool),
        });
    }

    let mut handoff = TrackedReservation::new("FusedDistinct::merge directories", &memory_pool);
    if spec.is_global() {
        if effective_top_k.is_some_and(|tk| tk.offset >= 1) {
            drop(worker_sets);
            ingest_pool.shrink_to(retained_backing_bytes);
            return Ok(RetainedMergeOutput {
                arena,
                dicts,
                groups: RetainedMergeGroups::Standard(Vec::new()),
                _arena_reservation: ingest_pool,
                _group_reservations: GroupReservations::new(&memory_pool),
            });
        }
        let mut global_riders: Vec<RiderState> =
            rider_kinds.iter().map(RiderState::for_kind).collect();
        let mut combined_parts: Vec<Vec<Option<DistinctPartitionChunks<()>>>> =
            merge_directory(num_parts, num_distincts, &mut handoff, || {
                (0..num_distincts).map(|_| None).collect()
            })?;
        let mut combined_dict_parts: Vec<Vec<Vec<Vec<GlobalDictEntry>>>> =
            merge_directory(num_parts, num_distincts, &mut handoff, || {
                (0..num_distincts).map(|_| Vec::new()).collect()
            })?;
        let indices = handoff.split(handoff.reserved());
        let mut owner_runs_res =
            TrackedReservation::new("FusedDistinct::combined_owner_runs", &memory_pool);
        // Pre-admit both outer vectors BEFORE allocating them.
        let initial_outer_bytes = num_distincts
            .saturating_mul(size_of::<Vec<OwnerRunRef>>())
            .saturating_add(num_distincts.saturating_mul(size_of::<HashSet<OwnerRunKey>>()));
        owner_runs_res.try_grow_to(initial_outer_bytes)?;
        let mut combined_owner_runs: Vec<Vec<OwnerRunRef>> =
            (0..num_distincts).map(|_| Vec::new()).collect();
        let mut combined_owner_run_keys: Vec<HashSet<OwnerRunKey>> =
            (0..num_distincts).map(|_| HashSet::new()).collect();
        let mut combined_runs_bytes = combined_owner_runs
            .capacity()
            .saturating_mul(size_of::<Vec<OwnerRunRef>>())
            .saturating_add(
                combined_owner_run_keys
                    .capacity()
                    .saturating_mul(size_of::<HashSet<OwnerRunKey>>()),
            );
        owner_runs_res.try_grow_to(combined_runs_bytes)?;

        for set in worker_sets {
            let DistinctStreamSet::Global {
                riders,
                streams,
                dict_streams,
            } = set
            else {
                return Err(DataFusionError::Internal(
                    "expected Global stream set in global distinct merge".to_owned(),
                ));
            };
            for (dst, src) in global_riders.iter_mut().zip(riders.iter()) {
                dst.merge_from(src);
            }
            for (d_idx, stream) in streams.into_iter().enumerate() {
                let n = stream.visit_parts(|p, chunks| {
                    if chunks.total_pairs() == 0 {
                        return Ok(());
                    }
                    // Mixed files share the shorter low-bit prefix without copying pairs.
                    match &mut combined_parts[p % num_parts][d_idx] {
                        Some(existing) => {
                            existing.extend_from(chunks, &mut handoff, &ingest_pool)?;
                        }
                        slot @ None => *slot = Some(chunks),
                    }
                    Ok(())
                })?;
                ingest_pool.release(IngestBudget::directory_bytes::<Vec<()>>(n));
            }
            for (d_idx, dict_stream) in dict_streams.into_iter().enumerate() {
                let freed_run_tracking = dict_stream.owner_run_tracking_bytes();
                let (parts, runs) = dict_stream.finish();
                let directories = IngestBudget::directory_bytes::<Vec<()>>(parts.len());
                for (p, blocks) in parts.into_iter().enumerate() {
                    if !blocks.is_empty() {
                        let dst = &mut combined_dict_parts[p % num_parts][d_idx];
                        append_blocks(dst, blocks, &mut handoff, &ingest_pool)?;
                    }
                }
                ingest_pool.release(directories);
                let dst_runs = &mut combined_owner_runs[d_idx];
                let dst_keys = &mut combined_owner_run_keys[d_idx];
                for (dict_id, run) in runs {
                    let key = run.key();
                    if dst_keys.contains(&key) {
                        continue;
                    }
                    let vec_growth = vec_growth_bytes_for(dst_runs, 1);
                    let set_before = hashset_owner_run_key_bytes(dst_keys.capacity());
                    // Pre-admit full 2x replacement peak during hashbrown rehash.
                    let set_peak = if dst_keys.len() == dst_keys.capacity() {
                        let next_cap = dst_keys.capacity().saturating_mul(2).max(8);
                        hashset_owner_run_key_bytes(next_cap)
                    } else {
                        0
                    };
                    let growth = vec_growth.saturating_add(set_peak);
                    if growth > 0 {
                        owner_runs_res.try_grow_to(combined_runs_bytes.saturating_add(growth))?;
                    }
                    let vec_cap_before = dst_runs.capacity();
                    dst_keys.insert(key);
                    dst_runs.push((dict_id, run));
                    let vec_delta = dst_runs
                        .capacity()
                        .saturating_sub(vec_cap_before)
                        .saturating_mul(size_of::<OwnerRunRef>());
                    let set_after = hashset_owner_run_key_bytes(dst_keys.capacity());
                    let set_delta = set_after.saturating_sub(set_before);
                    combined_runs_bytes = combined_runs_bytes
                        .saturating_add(vec_delta)
                        .saturating_add(set_delta);
                }
                if freed_run_tracking > 0 {
                    ingest_pool.release(freed_run_tracking);
                }
            }
        }

        // Pre-admit exact `Arc<Vec<OwnerRunRef>>` backing (`size_of::<Vec<_>>() + 2 * usize`)
        // plus outer `Vec<Arc<...>>` capacity before dropping temporary key sets.
        let arc_overhead = num_distincts
            .saturating_mul(size_of::<Arc<Vec<OwnerRunRef>>>() + ARC_OWNER_RUN_VEC_INNER_BYTES);
        owner_runs_res.try_grow_to(combined_runs_bytes.saturating_add(arc_overhead))?;
        drop(combined_owner_run_keys);
        let shared_owner_runs: Vec<Arc<Vec<OwnerRunRef>>> =
            combined_owner_runs.into_iter().map(Arc::new).collect();
        let run_bytes = |runs: &Arc<Vec<OwnerRunRef>>| {
            runs.capacity() * size_of::<OwnerRunRef>() + ARC_OWNER_RUN_VEC_INNER_BYTES
        };
        owner_runs_res.sync_exact(
            shared_owner_runs.capacity() * size_of::<Arc<Vec<OwnerRunRef>>>()
                + shared_owner_runs.iter().map(run_bytes).sum::<usize>(),
        )?;

        let mut work_items = MergeQueue::new(&memory_pool, 0)?;
        for (part_idx, (arena_row, dict_row)) in combined_parts
            .into_iter()
            .zip(combined_dict_parts)
            .enumerate()
        {
            for (d_idx, (arena_opt, dict_blocks)) in arena_row.into_iter().zip(dict_row).enumerate()
            {
                let has_dict = dict_blocks.iter().any(|b| !b.is_empty());
                let runs_arc = &shared_owner_runs[d_idx];
                let has_runs =
                    count_owner_run_entries_for_partition(part_idx, partition_plan, runs_arc) > 0;
                if arena_opt.is_none() && !has_dict && !has_runs {
                    continue;
                }
                match (arena_opt, has_dict, has_runs) {
                    (Some(chunks), false, false) => {
                        work_items.push(GlobalDistinctWorkItem::Standard(d_idx, chunks))?;
                    }
                    (None, _, _) => {
                        work_items.push(GlobalDistinctWorkItem::OwnerRuns {
                            d_idx,
                            part_idx,
                            runs: Arc::clone(runs_arc),
                            dict_blocks,
                        })?;
                    }
                    (Some(DistinctPartitionChunks::Bytes(arena_blocks)), _, _) => {
                        work_items.push(GlobalDistinctWorkItem::MixedBytes {
                            d_idx,
                            part_idx,
                            runs: Arc::clone(runs_arc),
                            dict_blocks,
                            arena_blocks,
                        })?;
                    }
                    (Some(_), _, _) => {
                        return Err(DataFusionError::Internal(
                            "mixed global dict chunks paired with non-Bytes arena chunks"
                                .to_owned(),
                        ));
                    }
                }
            }
        }

        drop(indices);
        ingest_pool.push_reservation(handoff)?;
        // Only queued dictionary work retains run handles past this point.
        let retained_runs_bytes = shared_owner_runs
            .iter()
            .filter(|runs| Arc::strong_count(runs) > 1)
            .map(run_bytes)
            .sum();
        drop(shared_owner_runs);
        owner_runs_res.sync_exact(retained_runs_bytes)?;

        // Enforce one query-wide CPU worker budget:
        // num_merge_workers * inner_dedup_threads <= cpu_budget.
        let num_merge_workers = cpu_budget.min(work_items.items.len().max(1));
        let inner_dedup_threads = (cpu_budget / num_merge_workers).max(1);
        let mut sizes = [0; 4];
        let mut dict_size = 0;
        let mut mixed_size = 0;
        let mut total_pairs = 0usize;
        let PayloadStats {
            total: payload_bytes,
            largest: largest_payload,
        } = payload;
        for item in &work_items.items {
            let pairs = match item {
                GlobalDistinctWorkItem::Standard(_, chunks) => {
                    chunks.include_layout(&mut sizes);
                    chunks.total_pairs()
                }
                GlobalDistinctWorkItem::OwnerRuns {
                    part_idx,
                    runs,
                    dict_blocks,
                    ..
                } => {
                    let n = count_owner_run_entries_for_partition(*part_idx, partition_plan, runs)
                        .saturating_add(dict_blocks.iter().map(Vec::len).sum::<usize>());
                    dict_size = dict_size.max(n);
                    n
                }
                GlobalDistinctWorkItem::MixedBytes {
                    part_idx,
                    runs,
                    dict_blocks,
                    arena_blocks,
                    ..
                } => {
                    let n = count_owner_run_entries_for_partition(*part_idx, partition_plan, runs)
                        .saturating_add(dict_blocks.iter().map(Vec::len).sum::<usize>())
                        .saturating_add(arena_blocks.iter().map(Vec::len).sum::<usize>());
                    mixed_size = mixed_size.max(n);
                    n
                }
            };
            total_pairs = total_pairs.saturating_add(pairs);
        }
        let layouts = sizes.iter().filter(|&&n| n > 0).count()
            + usize::from(dict_size > 0)
            + usize::from(mixed_size > 0);
        let concurrent = num_merge_workers.saturating_mul(inner_dedup_threads.min(OWNER_CHILDREN));
        let estimated_global_bytes = total_pairs
            .saturating_mul(64)
            .max(num_merge_workers.saturating_mul(64 * 1024))
            .saturating_add(
                payload_bytes.max(
                    largest_payload
                        .saturating_mul(concurrent)
                        .saturating_mul(layouts),
                ),
            );
        let phase_grant = Arc::new(acquire_distinct_merge_grant(
            &memory_pool,
            "FusedDistinct::global_merge_grant",
            num_merge_workers,
            Some(estimated_global_bytes),
        )?);
        let owner_share = phase_grant.owner_share();

        let arena_c = Arc::clone(&arena);
        let dicts_c = Arc::clone(&dicts);
        let pool_c = Arc::clone(&memory_pool);
        let ingest_c = Arc::clone(&ingest_pool);
        let phase_grant_c = phase_grant;
        let mut worker_outputs: MergeQueue<GlobalMergeWorkerOut> = run_bounded_merge_workers_sync(
            work_items,
            num_merge_workers,
            cancel,
            "global distinct merge",
            move |queue, cancel_c| {
                let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
                let budget = owner_share.bytes() / layouts.max(1);
                let typed_budget = budget * sizes.iter().filter(|&&n| n > 0).count();
                let mut typed_scratch =
                    GroupFoldScratch::with_payload(sizes, typed_budget, largest_payload);
                let mut dict_scratch = PairScratch::new(dict_size, budget);
                let mut mixed_scratch = PairScratch::new(mixed_size, budget);
                let mut local_counts = vec![0u64; num_distincts];
                let mut local_values: Vec<Vec<DistinctScalar>> = if mode.is_partial() {
                    (0..num_distincts).map(|_| Vec::new()).collect()
                } else {
                    Vec::new()
                };
                let mut local_val_res =
                    TrackedReservation::new("FusedDistinct::global_partial_values", &pool_c);
                let mut local_val_bytes = 0usize;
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
                    let dedup_ctx = DedupContext {
                        arena: &arena_c,
                        hasher: &hasher,
                        memory_pool: &pool_c,
                        ingest_res: Some(&ingest_c),
                        max_dedup_threads: inner_dedup_threads,
                        cancel: Some(&cancel_c),
                        partition_plan,
                        owner_share,
                        phase_grant: Some(&phase_grant_c),
                        #[cfg(test)]
                        workers_probe: None,
                    };
                    match item {
                        GlobalDistinctWorkItem::Standard(d_idx, chunks) => {
                            #[cfg(test)]
                            ORDINARY_FOLDS.set(ORDINARY_FOLDS.get() + 1);
                            if mode.is_partial() {
                                chunks.dedup_values_with_scratch(
                                    &mut typed_scratch,
                                    &dedup_ctx,
                                    |(), scalar| {
                                        let extra = scalar.extra_heap_bytes();
                                        push_admitted_vec_with(
                                            &mut local_values[d_idx],
                                            extra,
                                            &mut local_val_bytes,
                                            0,
                                            &mut local_val_res,
                                            || scalar,
                                        )?;
                                        local_counts[d_idx] = local_counts[d_idx].saturating_add(1);
                                        Ok(())
                                    },
                                )?;
                            } else {
                                chunks.dedup_counts_with_scratch(
                                    &mut typed_scratch,
                                    &dedup_ctx,
                                    |(), delta| {
                                        local_counts[d_idx] =
                                            local_counts[d_idx].saturating_add(delta);
                                        Ok(())
                                    },
                                )?;
                            }
                        }
                        GlobalDistinctWorkItem::OwnerRuns {
                            d_idx,
                            part_idx,
                            runs,
                            dict_blocks,
                        } => {
                            #[cfg(test)]
                            ORDINARY_FOLDS.set(ORDINARY_FOLDS.get() + 1);
                            if mode.is_partial() {
                                let mut cb = |bytes: &[u8]| -> DataFusionResult<()> {
                                    let extra = bytes.len();
                                    push_admitted_vec_with(
                                        &mut local_values[d_idx],
                                        extra,
                                        &mut local_val_bytes,
                                        0,
                                        &mut local_val_res,
                                        || DistinctScalar::Bytes(bytes.to_vec()),
                                    )?;
                                    local_counts[d_idx] = local_counts[d_idx].saturating_add(1);
                                    Ok(())
                                };
                                let _ = dedup_global_dict_with_owner_runs(
                                    part_idx,
                                    &runs,
                                    dict_blocks,
                                    &dicts_c,
                                    &dedup_ctx,
                                    &mut dict_scratch,
                                    Some(&mut cb),
                                )?;
                            } else {
                                let delta = dedup_global_dict_with_owner_runs(
                                    part_idx,
                                    &runs,
                                    dict_blocks,
                                    &dicts_c,
                                    &dedup_ctx,
                                    &mut dict_scratch,
                                    None,
                                )?;
                                local_counts[d_idx] = local_counts[d_idx].saturating_add(delta);
                            }
                        }
                        GlobalDistinctWorkItem::MixedBytes {
                            d_idx,
                            part_idx,
                            runs,
                            dict_blocks,
                            arena_blocks,
                        } => {
                            if mode.is_partial() {
                                let delta = dedup_global_mixed_bytes(
                                    part_idx,
                                    &runs,
                                    (dict_blocks, arena_blocks),
                                    &dicts_c,
                                    &dedup_ctx,
                                    &mut mixed_scratch,
                                    |bytes| {
                                        let extra = bytes.len();
                                        push_admitted_vec_with(
                                            &mut local_values[d_idx],
                                            extra,
                                            &mut local_val_bytes,
                                            0,
                                            &mut local_val_res,
                                            || DistinctScalar::Bytes(bytes.to_vec()),
                                        )
                                    },
                                )?;
                                local_counts[d_idx] = local_counts[d_idx].saturating_add(delta);
                            } else {
                                let delta = dedup_global_mixed_bytes(
                                    part_idx,
                                    &runs,
                                    (dict_blocks, arena_blocks),
                                    &dicts_c,
                                    &dedup_ctx,
                                    &mut mixed_scratch,
                                    |_| Ok(()),
                                )?;
                                local_counts[d_idx] = local_counts[d_idx].saturating_add(delta);
                            }
                        }
                    }
                }
                local_val_res.sync_exact(local_val_bytes)?;
                Ok((local_counts, local_values, local_val_res))
            },
        )?;

        drop(owner_runs_res);
        ingest_pool.shrink_to(retained_backing_bytes);
        let mut global_counts = vec![0u64; num_distincts];
        let mut global_res = TrackedReservation::new("FusedDistinct::global_group", &memory_pool);
        let mut global_values: Vec<Vec<DistinctScalar>> = if mode.is_partial() {
            let mut per_distinct_lens = vec![0usize; num_distincts];
            for (_, lv, _) in &worker_outputs.items {
                for (d_idx, vals) in lv.iter().enumerate() {
                    per_distinct_lens[d_idx] = per_distinct_lens[d_idx].saturating_add(vals.len());
                }
            }
            let combined_outer_bytes: usize = per_distinct_lens
                .iter()
                .map(|&n| n.saturating_mul(size_of::<DistinctScalar>()))
                .sum();
            global_res.try_grow_to(combined_outer_bytes)?;
            per_distinct_lens
                .into_iter()
                .map(Vec::with_capacity)
                .collect()
        } else {
            Vec::new()
        };
        // Keep the reservation directory charged alongside the groups through emission.
        let mut global_val_reservations =
            GroupReservations::with_capacity(&memory_pool, worker_outputs.items.len() + 1)?;
        for (lc, lv, mut w_res) in worker_outputs.items.drain(..) {
            for (d_idx, cnt) in lc.into_iter().enumerate() {
                global_counts[d_idx] = global_counts[d_idx].saturating_add(cnt);
            }
            if mode.is_partial() {
                let mut dropped_outer_bytes = 0usize;
                for (d_idx, vals) in lv.into_iter().enumerate() {
                    dropped_outer_bytes = dropped_outer_bytes.saturating_add(
                        vals.capacity().saturating_mul(size_of::<DistinctScalar>()),
                    );
                    global_values[d_idx].extend(vals);
                }
                w_res.sync_exact(w_res.reserved_bytes().saturating_sub(dropped_outer_bytes))?;
            }
            if w_res.reserved_bytes() > 0 {
                global_val_reservations.push(w_res)?;
            }
        }

        drop(worker_outputs);
        let groups = vec![MergedGroup {
            key: FusedGroupKey::Empty,
            distinct_counts: global_counts,
            distinct_values: global_values,
            riders: global_riders,
        }];
        let retained_val_bytes = global_val_reservations.group_bytes();
        let remaining_group_bytes = merged_groups_bytes(&groups).saturating_sub(retained_val_bytes);
        global_res.sync_exact(remaining_group_bytes)?;
        if global_res.reserved_bytes() > 0 {
            global_val_reservations.push(global_res)?;
        }
        return Ok(RetainedMergeOutput {
            arena,
            dicts,
            groups: RetainedMergeGroups::Standard(groups),
            _arena_reservation: ingest_pool,
            _group_reservations: global_val_reservations,
        });
    }

    let is_int64_grouped = matches!(spec.layout(), DistinctLayout::Integer);

    let merge_spec = GroupedMergeSpec {
        rider_kinds,
        num_distincts,
        mode,
        effective_top_k,
        partition_plan,
        payload,
    };
    let merge_resources = GroupedMergeResources {
        arena: Arc::clone(&arena),
        memory_pool: Arc::clone(&memory_pool),
        ingest_pool: Arc::clone(&ingest_pool),
        cpu_budget,
        cancel,
        #[cfg(any(test, feature = "test-support"))]
        diagnostics,
    };

    if all_dict_grouped {
        let mut part_riders: Vec<Vec<DictRiderChunk>> =
            merge_directory(num_parts, 0, &mut handoff, Vec::new)?;
        let mut part_distincts: Vec<Vec<Option<DictDistinctPartitionChunks>>> =
            merge_directory(num_parts, num_distincts, &mut handoff, || {
                (0..num_distincts).map(|_| None).collect()
            })?;

        let indices = handoff.split(handoff.reserved());
        for set in worker_sets {
            let DistinctStreamSet::GroupedDict { groups, streams } = set else {
                return Err(DataFusionError::Internal(
                    "expected GroupedDict stream set in dictionary-grouped distinct merge"
                        .to_owned(),
                ));
            };
            for (p, rc) in groups
                .into_partitioned_rider_chunks(partition_plan, &memory_pool, &ingest_pool)?
                .into_iter()
                .enumerate()
            {
                if !rc.is_empty() {
                    handoff.reserve_list(&mut part_riders[p], 1)?;
                    part_riders[p].push(rc);
                }
            }
            ingest_pool.release(num_parts * size_of::<DictRiderChunk>());
            for (d_idx, stream) in streams.into_iter().enumerate() {
                let n = stream.visit_parts(|p, chunks| {
                    if chunks.total_pairs() == 0 {
                        return Ok(());
                    }
                    match &mut part_distincts[p % num_parts][d_idx] {
                        Some(existing) => {
                            existing.extend_from(chunks, &mut handoff, &ingest_pool)?;
                        }
                        slot @ None => *slot = Some(chunks),
                    }
                    Ok(())
                })?;
                ingest_pool.release(IngestBudget::directory_bytes::<Vec<DictDistinctPair<i64>>>(
                    n,
                ));
            }
        }

        ingest_pool.push_reservation(handoff)?;
        let (all_groups, group_reservations) = run_dict_grouped_merge(
            part_riders,
            part_distincts,
            indices,
            merge_spec,
            merge_resources,
            Arc::clone(&dicts),
        )?;

        // Retain dictionary & arena reservations continuously through emission.
        ingest_pool.shrink_to(retained_backing_bytes);
        return Ok(RetainedMergeOutput {
            arena,
            dicts,
            groups: RetainedMergeGroups::Dict(all_groups),
            _arena_reservation: ingest_pool,
            _group_reservations: group_reservations,
        });
    }

    let (all_groups, group_reservations) = if is_int64_grouped {
        let mut part_riders: Vec<Vec<RiderChunk<Int64GroupKey>>> =
            merge_directory(num_parts, 0, &mut handoff, Vec::new)?;
        let mut part_distincts: Vec<Vec<Option<DistinctPartitionChunks<Int64GroupKey>>>> =
            merge_directory(num_parts, num_distincts, &mut handoff, || {
                (0..num_distincts).map(|_| None).collect()
            })?;

        let indices = handoff.split(handoff.reserved());
        for set in worker_sets {
            let DistinctStreamSet::GroupedInt64 { groups, streams } = set else {
                return Err(DataFusionError::Internal(
                    "expected GroupedInt64 stream set in specialized int64 distinct merge"
                        .to_owned(),
                ));
            };
            for (p, rc) in groups
                .into_partitioned_rider_chunks(partition_plan, &memory_pool, &ingest_pool)?
                .into_iter()
                .enumerate()
            {
                if !rc.is_empty() {
                    handoff.reserve_list(&mut part_riders[p], 1)?;
                    part_riders[p].push(rc);
                }
            }
            ingest_pool.release(num_parts * size_of::<RiderChunk<Int64GroupKey>>());
            for (d_idx, stream) in streams.into_iter().enumerate() {
                let n = stream.visit_parts(|p, chunks| {
                    if chunks.total_pairs() == 0 {
                        return Ok(());
                    }
                    match &mut part_distincts[p % num_parts][d_idx] {
                        Some(existing) => {
                            existing.extend_from(chunks, &mut handoff, &ingest_pool)?;
                        }
                        slot @ None => *slot = Some(chunks),
                    }
                    Ok(())
                })?;
                ingest_pool.release(IngestBudget::directory_bytes::<Vec<()>>(n));
            }
        }

        ingest_pool.push_reservation(handoff)?;
        let (int_groups, reservations) = run_grouped_merge(
            part_riders,
            part_distincts,
            indices,
            merge_spec,
            merge_resources,
        )?;
        convert_int64_merged_groups_admitted(int_groups, reservations, &memory_pool)?
    } else {
        let mut part_riders: Vec<Vec<RiderChunk<FusedGroupKey>>> =
            merge_directory(num_parts, 0, &mut handoff, Vec::new)?;
        let mut part_distincts: Vec<Vec<Option<DistinctPartitionChunks<FusedGroupKey>>>> =
            merge_directory(num_parts, num_distincts, &mut handoff, || {
                (0..num_distincts).map(|_| None).collect()
            })?;

        let indices = handoff.split(handoff.reserved());
        for set in worker_sets {
            let DistinctStreamSet::Grouped { groups, streams } = set else {
                return Err(DataFusionError::Internal(
                    "expected Grouped stream set in grouped distinct merge".to_owned(),
                ));
            };
            for (p, rc) in groups
                .into_partitioned_rider_chunks(partition_plan, &memory_pool, &ingest_pool)?
                .into_iter()
                .enumerate()
            {
                if !rc.is_empty() {
                    handoff.reserve_list(&mut part_riders[p], 1)?;
                    part_riders[p].push(rc);
                }
            }
            ingest_pool.release(num_parts * size_of::<RiderChunk<FusedGroupKey>>());
            for (d_idx, stream) in streams.into_iter().enumerate() {
                let n = stream.visit_parts(|p, chunks| {
                    if chunks.total_pairs() == 0 {
                        return Ok(());
                    }
                    match &mut part_distincts[p % num_parts][d_idx] {
                        Some(existing) => {
                            existing.extend_from(chunks, &mut handoff, &ingest_pool)?;
                        }
                        slot @ None => *slot = Some(chunks),
                    }
                    Ok(())
                })?;
                ingest_pool.release(IngestBudget::directory_bytes::<Vec<()>>(n));
            }
        }

        for streams in compact_runs {
            let stream_bytes = streams.capacity() * size_of::<TypedDictDistinctStream>();
            for (d_idx, stream) in streams.into_iter().enumerate() {
                let n = stream.visit_parts(|p, compact| {
                    if compact.total_pairs() == 0 {
                        return Ok(());
                    }
                    let slot = &mut part_distincts[p % num_parts][d_idx];
                    if let Some(DistinctPartitionChunks::Mixed(m)) = slot {
                        m.compact.extend_from(compact, &mut handoff, &ingest_pool)?;
                    } else {
                        handoff.try_grow_to(
                            handoff.reserved() + size_of::<MixedColumn<FusedGroupKey>>(),
                        )?;
                        let native = slot.take().unwrap_or_else(|| match &compact {
                            DictDistinctPartitionChunks::I32(_) => {
                                DistinctPartitionChunks::I32(Vec::new())
                            }
                            DictDistinctPartitionChunks::I64(_) => {
                                DistinctPartitionChunks::I64(Vec::new())
                            }
                            DictDistinctPartitionChunks::U64(_) => {
                                DistinctPartitionChunks::U64(Vec::new())
                            }
                            DictDistinctPartitionChunks::Bytes(_) => {
                                DistinctPartitionChunks::Bytes(Vec::new())
                            }
                        });
                        *slot = Some(DistinctPartitionChunks::Mixed(Box::new(MixedColumn {
                            native,
                            compact,
                            resolve: ByteArena::dictionary_group,
                        })));
                    }
                    Ok(())
                })?;
                ingest_pool.release(IngestBudget::directory_bytes::<Vec<DictDistinctPair<i64>>>(
                    n,
                ));
            }
            ingest_pool.release(stream_bytes);
        }
        drop(compact_charge);

        ingest_pool.push_reservation(handoff)?;
        run_grouped_merge(
            part_riders,
            part_distincts,
            indices,
            merge_spec,
            merge_resources,
        )?
    };

    // Retain arena & dictionary reservation on `ingest_pool` continuously through emission.
    ingest_pool.shrink_to(retained_backing_bytes);
    Ok(RetainedMergeOutput {
        arena,
        dicts,
        groups: RetainedMergeGroups::Standard(all_groups),
        _arena_reservation: ingest_pool,
        _group_reservations: group_reservations,
    })
}
