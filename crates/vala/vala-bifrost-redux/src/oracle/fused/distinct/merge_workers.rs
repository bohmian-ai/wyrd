use super::global_dict::{GlobalDictDedupScratch, MixedGlobalDedupScratch};
use super::{
    ARC_OWNER_RUN_VEC_INNER_BYTES, AggregateOutputMode, Arc, ArenaStr, BYTE_HASHER_SEED,
    BoundedTopKHeap, ByteArena, CancelOnDropGuard, CancellationToken, DataFusionError,
    DataFusionResult, DedupContext, DictDistinctPair, DictDistinctPartitionChunks, DictOwnerRuns,
    DictRegistry, DictRiderChunk, DistinctExecutionMetrics, DistinctLayout, DistinctPair,
    DistinctPartitionChunks, DistinctScalar, DistinctStreamSet, DistinctTopKSpec,
    FusedDistinctAggregator, FusedDistinctSpec, FusedGroupKey, FusedReservation, GlobalDictEntry,
    GroupFoldScratch, GroupReservations, GroupedMergeResources, GroupedMergeSpec, HashSet,
    IngestBudget, IngestReservationPool, Int64GroupKey, LocalByteHasher, MemoryPool, MergeGroupKey,
    MergePhaseGrant, MergeTable, MergedGroup, MixedColumn, Mutex, OWNER_CHILDREN, OwnerAssignment,
    OwnerRegionShare, OwnerRunKey, OwnerRunRef, PairScratch, PartitionMergeContext, PartitionPlan,
    PayloadStats, RecordBatch, RetainedMergeGroups, RetainedMergeOutput, RiderChunk, RiderKind,
    RiderState, ScheduledMergePlan, SizedPartitionWork, T1_DEFAULT_BYTES, TrackedReservation,
    TypedDictDistinctStream, acquire_distinct_merge_grant, acquire_scheduled_merge_plan,
    append_blocks, assign_partitions_descending, collect_worker_results_prefer_root_cause,
    count_owner_run_entries_for_partition, dedup_global_dict_with_owner_runs,
    dedup_global_mixed_bytes, emit_dict_merged_batch, emit_merged_batch,
    estimate_typed_pair_region_bytes, extend_admitted_merged_groups, hashset_owner_run_key_bytes,
    merge_directory, merge_partition, merged_groups_bytes, push_admitted_vec_with,
    run_assigned_merge_workers_sync, run_dict_grouped_merge_with_metrics, schedule_vec,
    vec_growth_bytes_for,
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

/// Schedules whole partitions in descending admitted payload order across
/// least-loaded owners with exact per-layout scratch sizing.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or merge failure.
#[cfg(test)]
pub(super) fn run_grouped_merge<K: MergeGroupKey>(
    part_riders: Vec<Vec<RiderChunk<K>>>,
    part_distincts: Vec<Vec<Option<DistinctPartitionChunks<K>>>>,
    indices: TrackedReservation,
    merge_spec: GroupedMergeSpec,
    merge_resources: GroupedMergeResources<'_>,
) -> DataFusionResult<(Vec<MergedGroup<K>>, GroupReservations)> {
    run_grouped_merge_with_metrics(
        part_riders,
        part_distincts,
        indices,
        merge_spec,
        merge_resources,
        None,
    )
}

/// Shared immutable state captured by each grouped-merge owner thread.
struct GroupedMergeOwnerShared {
    /// Ordinary rider aggregate kinds for each group.
    rider_kinds: Arc<Vec<RiderKind>>,
    /// Number of distinct aggregate columns.
    num_distincts: usize,
    /// Single/Final vs Partial aggregate mode.
    mode: AggregateOutputMode,
    /// Optional bounded Top-K specification (Final/Single only).
    effective_top_k: Option<DistinctTopKSpec>,
    /// Shared hash-partitioning plan.
    partition_plan: PartitionPlan,
    /// Largest single variable-width payload observed during ingest.
    largest_payload: usize,
    /// Inner owner-region dedup thread budget per merge worker.
    inner_dedup_threads: usize,
    /// Shared immutable byte arena.
    arena: Arc<ByteArena>,
    /// Query memory pool.
    memory_pool: Arc<dyn MemoryPool>,
    /// Shared ingest reservation pool drained as chunks are consumed.
    ingest_pool: Arc<IngestReservationPool>,
    /// Live phase-owned merge grant.
    phase_grant: Arc<MergePhaseGrant>,
    /// Optional execution metrics sink.
    metrics: Option<Arc<DistinctExecutionMetrics>>,
    /// Optional test-only merge diagnostics.
    #[cfg(test)]
    diagnostics: Option<Arc<GroupedMergeDiagnostics>>,
}

/// Sizes non-empty typed grouped partitions and packs their admitted work
/// items for descending payload scheduling.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if staging or schedule
/// vector admission fails.
fn build_sized_grouped_partition_work<K: MergeGroupKey>(
    part_riders: Vec<Vec<RiderChunk<K>>>,
    part_distincts: Vec<Vec<Option<DistinctPartitionChunks<K>>>>,
    merge_spec: &GroupedMergeSpec,
    schedule: &mut TrackedReservation,
    staging: &mut TrackedReservation,
) -> DataFusionResult<Vec<SizedPartitionWork<GroupedPartitionWork<K>>>> {
    let mut sized_parts: Vec<SizedPartitionWork<GroupedPartitionWork<K>>> =
        schedule_vec(staging, part_riders.len())?;
    for (rcs, dcs) in part_riders.into_iter().zip(part_distincts) {
        let mut distinct_vec: Vec<(usize, DistinctPartitionChunks<K>)> =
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
        let rows: usize = rcs.iter().map(RiderChunk::len).sum();
        let rider_bytes: usize = rcs.iter().map(RiderChunk::allocated_bytes).sum();
        let admitted_payload_bytes = pair_bytes.saturating_add(rider_bytes);
        let group_bytes = MergeTable::<K>::working_bytes(
            rows.max(pairs).max(1),
            merge_spec.rider_kinds.len(),
            merge_spec.num_distincts,
            merge_spec.mode.is_partial(),
        );
        let pair_region =
            estimate_typed_pair_region_bytes::<K>(layout_sizes, merge_spec.payload.largest);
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

/// Executes one assigned owner's grouped partition merge loop, optionally
/// maintaining a bounded per-owner Top-K heap.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or partition merge
/// failure.
fn run_grouped_merge_owner<K: MergeGroupKey>(
    owner: OwnerAssignment<GroupedPartitionWork<K>>,
    owner_share: OwnerRegionShare,
    heap_capacity: usize,
    cancel_c: CancellationToken,
    shared: &GroupedMergeOwnerShared,
) -> DataFusionResult<GroupedMergeWorkerOut<K>> {
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let ctx = PartitionMergeContext {
        rider_kinds: &shared.rider_kinds,
        num_distincts: shared.num_distincts,
        mode: shared.mode,
        arena: &shared.arena,
        hasher: &hasher,
        memory_pool: &shared.memory_pool,
        ingest_res: Some(&shared.ingest_pool),
        max_dedup_threads: shared.inner_dedup_threads,
        cancel: Some(&cancel_c),
        top_k: shared.effective_top_k,
        partition_plan: shared.partition_plan,
        owner_share,
        phase_grant: Some(&shared.phase_grant),
    };
    let mut topk_res = shared
        .effective_top_k
        .map(|_| TrackedReservation::within_grant(Arc::clone(&shared.phase_grant)));
    let mut topk_heap = shared
        .effective_top_k
        .zip(topk_res.as_mut())
        .map(|(tk, res)| {
            BoundedTopKHeap::try_new(
                tk,
                &shared.arena,
                heap_capacity,
                shared.phase_grant.owner_share().bytes(),
                res,
                0,
            )
        })
        .transpose()?;
    let mut local_groups = Vec::new();
    let mut local_res = GroupReservations::new(&shared.memory_pool);
    let mut local_spine_res =
        TrackedReservation::new("FusedDistinct::worker_groups_spine", &shared.memory_pool);
    let owner_payload = if owner.layout_sizes[3] > 0 {
        shared.largest_payload
    } else {
        0
    };
    let _rescatter_scope = super::global_dict::MergeRescatterScope::enter();
    let mut scratch =
        GroupFoldScratch::with_payload(owner.layout_sizes, owner_share.bytes() / 2, owner_payload);
    for (rc, dc) in owner.partitions {
        if cancel_c.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        #[cfg(test)]
        {
            ORDINARY_FOLDS.set(ORDINARY_FOLDS.get() + 1);
            if let Some(diag) = &shared.diagnostics {
                diag.partitions.fetch_add(1, Ordering::Relaxed);
            }
        }
        #[cfg(test)]
        let before = SCRATCH_BUILDS.get();
        let (p_groups, reservations) = merge_partition(&mut scratch, rc, dc, &ctx)?.into_parts();
        #[cfg(test)]
        if let Some(diag) = &shared.diagnostics {
            diag.scratch_builds
                .fetch_add(SCRATCH_BUILDS.get() - before, Ordering::Relaxed);
        }
        if let (Some(heap), Some(res)) = (&mut topk_heap, &mut topk_res) {
            heap.try_offer_all(p_groups, res, 0, Some(&cancel_c))?;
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
    if let Some(ref m) = shared.metrics {
        scratch.flush_metrics(m);
    }
    drop(scratch);
    if let (Some(heap), Some(mut res)) = (topk_heap, topk_res) {
        let kept = heap.try_into_sorted_groups(&mut res, Some(&cancel_c))?;
        res.transfer_retained_groups(merged_groups_bytes(&kept), &shared.memory_pool)?;
        let retained = GroupReservations::single(&shared.memory_pool, res)?;
        return Ok((kept, retained));
    }
    if local_spine_res.reserved_bytes() > 0 {
        local_res.push(local_spine_res)?;
    }
    Ok((local_groups, local_res))
}

/// Consolidates per-owner grouped merge outputs into one admitted group vector,
/// applying a final bounded Top-K merge when `effective_top_k` is set.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or OOM while admitting combined
/// spine or Top-K heap storage.
fn consolidate_grouped_worker_outputs<K: MergeGroupKey>(
    mut worker_outputs: MergeQueue<GroupedMergeWorkerOut<K>>,
    effective_top_k: Option<DistinctTopKSpec>,
    arena: &Arc<ByteArena>,
    owner_share: OwnerRegionShare,
    memory_pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(Vec<MergedGroup<K>>, GroupReservations)> {
    if let Some(tk) = effective_top_k {
        let mut final_res = TrackedReservation::new("FusedDistinct::final_top_k", memory_pool);
        let expected = worker_outputs
            .items
            .iter()
            .map(|(groups, _)| groups.len())
            .sum();
        let mut final_heap =
            BoundedTopKHeap::try_new(tk, arena, expected, owner_share.bytes(), &mut final_res, 0)?;
        for (lg, lr) in worker_outputs.items.drain(..) {
            final_heap.try_offer_all(lg, &mut final_res, 0, cancel)?;
            drop(lr);
        }
        let winning = final_heap.try_into_final_groups(&mut final_res, cancel)?;
        final_res.sync_exact(merged_groups_bytes(&winning))?;
        return Ok((winning, GroupReservations::single(memory_pool, final_res)?));
    }

    if worker_outputs.items.len() == 1 {
        let Some((lg, lr)) = worker_outputs.items.pop() else {
            return Ok((Vec::new(), GroupReservations::new(memory_pool)));
        };
        return Ok((lg, lr));
    }

    let total_groups: usize = worker_outputs.items.iter().map(|(lg, _)| lg.len()).sum();
    let mut combined_spine_res =
        TrackedReservation::new("FusedDistinct::combined_groups_spine", memory_pool);
    combined_spine_res.try_grow_to(total_groups.saturating_mul(size_of::<MergedGroup<K>>()))?;
    let mut all_groups = Vec::with_capacity(total_groups);
    let slots = worker_outputs
        .items
        .iter()
        .map(|(_, r)| r.len())
        .sum::<usize>()
        + 1;
    let mut group_reservations = GroupReservations::with_capacity(memory_pool, slots)?;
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

impl GroupedMergeOwnerShared {
    /// Builds shared immutable owner state from scheduled merge configuration.
    fn from_scheduled(
        spec: GroupedMergeSpec,
        resources: GroupedMergeResources<'_>,
        phase_grant: Arc<MergePhaseGrant>,
        metrics: Option<&Arc<DistinctExecutionMetrics>>,
    ) -> Self {
        let num_merge_workers = phase_grant.active_owners();
        let inner_dedup_threads = (resources.cpu_budget / num_merge_workers).max(1);
        Self {
            rider_kinds: spec.rider_kinds,
            num_distincts: spec.num_distincts,
            mode: spec.mode,
            effective_top_k: spec.effective_top_k,
            partition_plan: spec.partition_plan,
            largest_payload: spec.payload.largest,
            inner_dedup_threads,
            arena: resources.arena,
            memory_pool: resources.memory_pool,
            ingest_pool: resources.ingest_pool,
            phase_grant,
            metrics: metrics.cloned(),
            #[cfg(test)]
            diagnostics: resources.diagnostics,
        }
    }
}

/// Schedules whole partitions in descending admitted payload order across
/// least-loaded owners, sizing each owner strictly from the active physical
/// layouts and maximum simultaneous requirement of its assigned partitions,
/// and records all owner-phase telemetry into `metrics` when present.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or merge failure.
fn run_grouped_merge_with_metrics<K: MergeGroupKey>(
    part_riders: Vec<Vec<RiderChunk<K>>>,
    part_distincts: Vec<Vec<Option<DistinctPartitionChunks<K>>>>,
    indices: TrackedReservation,
    merge_spec: GroupedMergeSpec,
    merge_resources: GroupedMergeResources<'_>,
    metrics: Option<&Arc<DistinctExecutionMetrics>>,
) -> DataFusionResult<(Vec<MergedGroup<K>>, GroupReservations)> {
    let memory_pool = Arc::clone(&merge_resources.memory_pool);
    let arena = Arc::clone(&merge_resources.arena);
    let cancel = merge_resources.cancel;
    let effective_top_k = merge_spec.effective_top_k;
    let mut schedule = TrackedReservation::new("FusedDistinct::schedule", &memory_pool);
    let mut staging = TrackedReservation::new("FusedDistinct::schedule_staging", &memory_pool);
    let sized_parts = build_sized_grouped_partition_work(
        part_riders,
        part_distincts,
        &merge_spec,
        &mut schedule,
        &mut staging,
    )?;
    drop(indices);

    let owners = assign_partitions_descending(
        sized_parts,
        merge_resources.cpu_budget,
        &mut schedule,
        metrics.map(Arc::as_ref),
    )?;
    drop(staging);
    let ScheduledMergePlan {
        grant: phase_grant,
        owner_shares,
        owner_heap_caps,
    } = acquire_scheduled_merge_plan(
        &memory_pool,
        &owners,
        merge_spec.payload.total,
        effective_top_k.map(|tk| (tk, BoundedTopKHeap::<K>::entry_bytes())),
    )?;
    #[cfg(any(test, feature = "test-support"))]
    if let Some(diag) = &merge_resources.diagnostics {
        diag.owners
            .store(phase_grant.active_owners(), Ordering::Relaxed);
    }

    let owner_share = phase_grant.owner_share();
    let shared =
        GroupedMergeOwnerShared::from_scheduled(merge_spec, merge_resources, phase_grant, metrics);
    let worker_outputs = run_assigned_merge_workers_sync(
        owners,
        owner_shares,
        owner_heap_caps,
        cancel,
        "grouped distinct merge",
        &memory_pool,
        move |owner, share, heap_capacity, cancel_c| {
            run_grouped_merge_owner(owner, share, heap_capacity, cancel_c, &shared)
        },
    )?;
    drop(schedule);

    consolidate_grouped_worker_outputs(
        worker_outputs,
        effective_top_k,
        &arena,
        owner_share,
        &memory_pool,
        cancel,
    )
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
    merge_workers_parallel_with_metrics(
        MergeParallelConfig {
            spec,
            mode,
            memory_pool,
            target_partitions,
            cancel,
            top_k,
            metrics: None,
            #[cfg(any(test, feature = "test-support"))]
            diagnostics: None,
        },
        workers,
    )
    .await
}

/// Configuration bundle for [`merge_workers_parallel_with_metrics`].
pub(crate) struct MergeParallelConfig<'a> {
    /// Immutable distinct + rider aggregate specification.
    pub(crate) spec: FusedDistinctSpec,
    /// Single/Final vs Partial aggregate emission mode.
    pub(crate) mode: AggregateOutputMode,
    /// Query-owned memory pool.
    pub(crate) memory_pool: Arc<dyn MemoryPool>,
    /// Maximum worker concurrency.
    pub(crate) target_partitions: usize,
    /// Optional cooperative cancellation token.
    pub(crate) cancel: Option<&'a CancellationToken>,
    /// Optional Top-K ordering and limit spec.
    pub(crate) top_k: Option<DistinctTopKSpec>,
    /// Optional execution telemetry sink recording all 14 distinct counters.
    pub(crate) metrics: Option<Arc<DistinctExecutionMetrics>>,
    /// Optional test-only merge diagnostics.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) diagnostics: Option<Arc<GroupedMergeDiagnostics>>,
}

#[cfg(test)]
impl MergeParallelConfig<'_> {
    /// Creates a test [`MergeParallelConfig`] with optional cancel, Top-K,
    /// metrics, and diagnostics fields defaulting to `None`.
    #[must_use]
    pub(super) fn for_test(
        spec: FusedDistinctSpec,
        mode: AggregateOutputMode,
        memory_pool: Arc<dyn MemoryPool>,
        target_partitions: usize,
    ) -> Self {
        Self {
            spec,
            mode,
            memory_pool,
            target_partitions,
            cancel: None,
            top_k: None,
            metrics: None,
            diagnostics: None,
        }
    }

    /// Attaches an optional Top-K specification to this config.
    #[must_use]
    pub(super) fn with_top_k(mut self, top_k: Option<DistinctTopKSpec>) -> Self {
        self.top_k = top_k;
        self
    }

    /// Attaches optional grouped merge diagnostics to this config.
    #[must_use]
    pub(super) fn with_diagnostics(
        mut self,
        diagnostics: Option<Arc<GroupedMergeDiagnostics>>,
    ) -> Self {
        self.diagnostics = diagnostics;
        self
    }
}

/// Shared async implementation of [`merge_workers_parallel`] accepting a
/// [`MergeParallelConfig`] with optional [`DistinctExecutionMetrics`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, task join failure, UTF-8
/// validation error, or Arrow batch construction error.
pub(crate) async fn merge_workers_parallel_with_metrics(
    cfg: MergeParallelConfig<'_>,
    workers: Vec<FusedDistinctAggregator>,
) -> DataFusionResult<(RecordBatch, FusedReservation)> {
    let MergeParallelConfig {
        spec,
        mode,
        memory_pool,
        target_partitions,
        cancel,
        top_k,
        metrics,
        #[cfg(any(test, feature = "test-support"))]
        diagnostics,
    } = cfg;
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
            let output = merge_workers_to_retained_with_metrics(
                MergeParallelConfig {
                    spec: spec.clone(),
                    mode,
                    memory_pool: Arc::clone(&memory_pool),
                    target_partitions,
                    cancel: Some(&cancel_for_task),
                    top_k,
                    metrics,
                    #[cfg(any(test, feature = "test-support"))]
                    diagnostics,
                },
                workers,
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
/// multi-worker execution (`merge_workers_parallel`), routed through
/// [`MergeParallelConfig`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or merge failure.
#[cfg(test)]
pub(super) fn merge_workers_to_retained(
    cfg: MergeParallelConfig<'_>,
    workers: Vec<FusedDistinctAggregator>,
) -> DataFusionResult<RetainedMergeOutput> {
    merge_workers_to_retained_with_metrics(cfg, workers)
}

/// Combined worker backing state produced before dispatching into the global
/// or grouped merge engine.
struct PreparedMergeWorkers {
    /// Total input rows consumed across all workers.
    total_consumed_rows: usize,
    /// Minimum common hash-partition plan shared by all workers.
    partition_plan: PartitionPlan,
    /// Whether every worker stayed in zero-copy `GroupedDict` mode.
    all_dict_grouped: bool,
    /// Aggregated variable-width payload statistics for `Partial` mode.
    payload: PayloadStats,
    /// Combined immutable byte arena.
    arena: Arc<ByteArena>,
    /// Combined immutable dictionary registry.
    dicts: Arc<DictRegistry>,
    /// Shared ingest reservation pool owning backing reservations.
    ingest_pool: Arc<IngestReservationPool>,
    /// Combined byte footprint of `arena` and `dicts`.
    retained_backing_bytes: usize,
    /// Extracted per-worker stream sets.
    worker_sets: Vec<DistinctStreamSet>,
    /// Deferred compact dictionary streams awaiting mixed-column attachment.
    compact_runs: Vec<Vec<TypedDictDistinctStream>>,
    /// Reservation covering the outer `compact_runs` directory.
    compact_charge: TrackedReservation,
}

/// Upgrades mixed dictionary workers when needed, releases ingest scratch, and
/// combines per-worker arenas, dictionaries, and ingest reservations.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM or dictionary/arena combination failure.
fn prepare_workers_for_merge(
    mut workers: Vec<FusedDistinctAggregator>,
    mode: AggregateOutputMode,
    cpu_budget: usize,
    memory_pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<PreparedMergeWorkers> {
    let mut total_consumed_rows = 0usize;
    let mut worker_arenas = Vec::with_capacity(workers.len());
    let mut worker_dicts = Vec::with_capacity(workers.len());
    let mut ingest_pool = IngestReservationPool::with_capacity(memory_pool, workers.len())?;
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
    let mut compact_charge = TrackedReservation::new("FusedDistinct::compact runs", memory_pool);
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
    let dicts = match DictRegistry::try_combine(worker_dicts, memory_pool, &ingest_pool) {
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

    Ok(PreparedMergeWorkers {
        total_consumed_rows,
        partition_plan,
        all_dict_grouped,
        payload,
        arena,
        dicts,
        ingest_pool,
        retained_backing_bytes,
        worker_sets,
        compact_runs,
        compact_charge,
    })
}

/// Deduplicates `runs` into `(dst_runs, dst_keys)` while pre-admitting vector
/// and hash-set replacement peaks against `owner_runs_res`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
fn dedup_global_owner_runs(
    runs: Vec<OwnerRunRef>,
    dst_runs: &mut Vec<OwnerRunRef>,
    dst_keys: &mut HashSet<OwnerRunKey>,
    owner_runs_res: &mut TrackedReservation,
    combined_runs_bytes: &mut usize,
) -> DataFusionResult<()> {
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
            owner_runs_res.try_grow_to((*combined_runs_bytes).saturating_add(growth))?;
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
        *combined_runs_bytes = (*combined_runs_bytes)
            .saturating_add(vec_delta)
            .saturating_add(set_delta);
    }
    Ok(())
}

/// Packs populated global `(part_idx, d_idx)` entries into a [`MergeQueue`] of
/// [`GlobalDistinctWorkItem`]s.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if dictionary chunks pair with
/// non-`Bytes` arena chunks, or [`DataFusionError::ResourcesExhausted`] on OOM.
fn enqueue_global_work_items(
    combined_parts: Vec<Vec<Option<DistinctPartitionChunks<()>>>>,
    combined_dict_parts: Vec<Vec<Vec<Vec<GlobalDictEntry>>>>,
    shared_owner_runs: &[Arc<Vec<OwnerRunRef>>],
    partition_plan: PartitionPlan,
    memory_pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<MergeQueue<GlobalDistinctWorkItem>> {
    let mut work_items = MergeQueue::new(memory_pool, 0)?;
    for (part_idx, (arena_row, dict_row)) in combined_parts
        .into_iter()
        .zip(combined_dict_parts)
        .enumerate()
    {
        for (d_idx, (arena_opt, dict_blocks)) in arena_row.into_iter().zip(dict_row).enumerate() {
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
                        "mixed global dict chunks paired with non-Bytes arena chunks".to_owned(),
                    ));
                }
            }
        }
    }
    Ok(work_items)
}

/// Prepared global distinct work queue, merged global riders, and live
/// owner-run handle reservation.
struct GlobalWorkBundle {
    /// Merged ordinary rider accumulators for the single global row.
    global_riders: Vec<RiderState>,
    /// Populated partition work items for parallel global distinct dedup.
    work_items: MergeQueue<GlobalDistinctWorkItem>,
    /// Live reservation covering retained `Arc<Vec<OwnerRunRef>>` handles.
    owner_runs_res: TrackedReservation,
}

/// Drains all workers' `Global` stream sets into `global_riders`,
/// `combined_parts`, `combined_dict_parts`, and deduplicated owner runs.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM or unexpected stream-set variant.
fn drain_global_worker_sets(
    worker_sets: Vec<DistinctStreamSet>,
    num_parts: usize,
    global_riders: &mut [RiderState],
    combined_parts: &mut [Vec<Option<DistinctPartitionChunks<()>>>],
    combined_dict_parts: &mut [Vec<Vec<Vec<GlobalDictEntry>>>],
    owner_runs: (
        &mut [Vec<OwnerRunRef>],
        &mut [HashSet<OwnerRunKey>],
        &mut TrackedReservation,
        &mut usize,
    ),
    (handoff, ingest_pool): (&mut TrackedReservation, &IngestReservationPool),
) -> DataFusionResult<()> {
    let (combined_owner_runs, combined_owner_run_keys, owner_runs_res, combined_runs_bytes) =
        owner_runs;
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
                    Some(existing) => existing.extend_from(chunks, handoff, ingest_pool)?,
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
                    append_blocks(dst, blocks, handoff, ingest_pool)?;
                }
            }
            ingest_pool.release(directories);
            dedup_global_owner_runs(
                runs,
                &mut combined_owner_runs[d_idx],
                &mut combined_owner_run_keys[d_idx],
                owner_runs_res,
                combined_runs_bytes,
            )?;
            if freed_run_tracking > 0 {
                ingest_pool.release(freed_run_tracking);
            }
        }
    }
    Ok(())
}

/// Combines all workers' global stream sets into merged riders and a queued
/// list of [`GlobalDistinctWorkItem`]s while accounting for handoff and
/// owner-run handle memory.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM or unexpected stream-set variant.
fn collect_global_work_items(
    worker_sets: Vec<DistinctStreamSet>,
    rider_kinds: &[RiderKind],
    num_distincts: usize,
    partition_plan: PartitionPlan,
    memory_pool: &Arc<dyn MemoryPool>,
    ingest_pool: &Arc<IngestReservationPool>,
) -> DataFusionResult<GlobalWorkBundle> {
    let num_parts = partition_plan.num_partitions();
    let mut handoff = TrackedReservation::new("FusedDistinct::merge directories", memory_pool);
    let mut global_riders: Vec<RiderState> = rider_kinds.iter().map(RiderState::for_kind).collect();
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
        TrackedReservation::new("FusedDistinct::combined_owner_runs", memory_pool);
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

    drain_global_worker_sets(
        worker_sets,
        num_parts,
        &mut global_riders,
        &mut combined_parts,
        &mut combined_dict_parts,
        (
            &mut combined_owner_runs,
            &mut combined_owner_run_keys,
            &mut owner_runs_res,
            &mut combined_runs_bytes,
        ),
        (&mut handoff, ingest_pool),
    )?;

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

    let work_items = enqueue_global_work_items(
        combined_parts,
        combined_dict_parts,
        &shared_owner_runs,
        partition_plan,
        memory_pool,
    )?;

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

    Ok(GlobalWorkBundle {
        global_riders,
        work_items,
        owner_runs_res,
    })
}

/// Active physical layout sizes and estimated working-set bytes for a global
/// distinct merge phase.
struct GlobalGrantSizing {
    /// Maximum pair counts per typed layout (`I32`, `I64`, `U64`, `Bytes`).
    sizes: [usize; 4],
    /// Maximum entry count for pure dictionary/owner-run partitions.
    dict_size: usize,
    /// Maximum entry count for mixed dictionary+arena partitions.
    mixed_size: usize,
    /// Number of active layouts across all queued items.
    layouts: usize,
    /// Estimated total working-set grant bytes.
    estimated_bytes: usize,
}

/// Computes layout capacities and estimated phase grant bytes across all
/// queued global distinct work items.
fn compute_global_grant_sizing(
    items: &[GlobalDistinctWorkItem],
    partition_plan: PartitionPlan,
    payload: PayloadStats,
    num_merge_workers: usize,
    inner_dedup_threads: usize,
) -> GlobalGrantSizing {
    let mut sizes = [0; 4];
    let mut dict_size = 0;
    let mut mixed_size = 0;
    let mut total_pairs = 0usize;
    for item in items {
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
    let estimated_bytes = total_pairs
        .saturating_mul(64)
        .max(num_merge_workers.saturating_mul(64 * 1024))
        .saturating_add(
            payload.total.max(
                payload
                    .largest
                    .saturating_mul(concurrent)
                    .saturating_mul(layouts),
            ),
        );
    GlobalGrantSizing {
        sizes,
        dict_size,
        mixed_size,
        layouts,
        estimated_bytes,
    }
}

/// Mixed dictionary-entry and arena-string chunk pair processed by a global
/// distinct merge worker.
type MixedBytesChunks = (
    Vec<Vec<GlobalDictEntry>>,
    Vec<Vec<DistinctPair<(), ArenaStr>>>,
);

/// Per-worker reusable scratch and partial-value accumulation state for
/// parallel global distinct merges.
struct GlobalWorkerState {
    /// Single/Final vs Partial aggregate emission mode.
    mode: AggregateOutputMode,
    /// Reusable scratch for typed standard chunks.
    typed_scratch: GroupFoldScratch<()>,
    /// Reusable scratch for pure dictionary/owner-run chunks.
    dict_scratch: PairScratch<GlobalDictDedupScratch>,
    /// Reusable scratch for mixed dictionary+arena chunks.
    mixed_scratch: PairScratch<MixedGlobalDedupScratch>,
    /// Per-distinct-column local unique counts.
    local_counts: Vec<u64>,
    /// Per-distinct-column local emitted scalars (`Partial` mode only).
    local_values: Vec<Vec<DistinctScalar>>,
    /// Live reservation covering `local_values` buffers and payloads.
    local_val_res: TrackedReservation,
    /// Exact tracked byte total for `local_values`.
    local_val_bytes: usize,
}

impl GlobalWorkerState {
    /// Constructs one worker's reusable scratch tables and output accumulators.
    fn new(
        sizing: &GlobalGrantSizing,
        owner_share: OwnerRegionShare,
        largest_payload: usize,
        num_distincts: usize,
        mode: AggregateOutputMode,
        memory_pool: &Arc<dyn MemoryPool>,
    ) -> Self {
        let budget = owner_share.bytes() / sizing.layouts.max(1);
        let typed_budget = budget * sizing.sizes.iter().filter(|&&n| n > 0).count();
        Self {
            mode,
            typed_scratch: GroupFoldScratch::with_payload(
                sizing.sizes,
                typed_budget,
                largest_payload,
            ),
            dict_scratch: PairScratch::new(sizing.dict_size, budget),
            mixed_scratch: PairScratch::new(sizing.mixed_size, budget),
            local_counts: vec![0u64; num_distincts],
            local_values: if mode.is_partial() {
                (0..num_distincts).map(|_| Vec::new()).collect()
            } else {
                Vec::new()
            },
            local_val_res: TrackedReservation::new(
                "FusedDistinct::global_partial_values",
                memory_pool,
            ),
            local_val_bytes: 0,
        }
    }

    /// Processes one dequeued [`GlobalDistinctWorkItem`] into this worker's
    /// local counts and optional partial value buffers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, OOM, or dedup failure.
    fn process_item(
        &mut self,
        item: GlobalDistinctWorkItem,
        dicts: &DictRegistry,
        dedup_ctx: &DedupContext<'_>,
    ) -> DataFusionResult<()> {
        match item {
            GlobalDistinctWorkItem::Standard(d_idx, chunks) => {
                self.process_standard(d_idx, chunks, dedup_ctx)
            }
            GlobalDistinctWorkItem::OwnerRuns {
                d_idx,
                part_idx,
                runs,
                dict_blocks,
            } => self.process_owner_runs(d_idx, part_idx, &runs, dict_blocks, dicts, dedup_ctx),
            GlobalDistinctWorkItem::MixedBytes {
                d_idx,
                part_idx,
                runs,
                dict_blocks,
                arena_blocks,
            } => self.process_mixed_bytes(
                d_idx,
                part_idx,
                &runs,
                (dict_blocks, arena_blocks),
                dicts,
                dedup_ctx,
            ),
        }
    }

    /// Deduplicates one standard typed global distinct work item.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, OOM, or dedup failure.
    fn process_standard(
        &mut self,
        d_idx: usize,
        chunks: DistinctPartitionChunks<()>,
        dedup_ctx: &DedupContext<'_>,
    ) -> DataFusionResult<()> {
        #[cfg(test)]
        ORDINARY_FOLDS.set(ORDINARY_FOLDS.get() + 1);
        if self.mode.is_partial() {
            chunks.dedup_values_with_scratch(&mut self.typed_scratch, dedup_ctx, |(), scalar| {
                let extra = scalar.extra_heap_bytes();
                push_admitted_vec_with(
                    &mut self.local_values[d_idx],
                    extra,
                    &mut self.local_val_bytes,
                    0,
                    &mut self.local_val_res,
                    || scalar,
                )?;
                self.local_counts[d_idx] = self.local_counts[d_idx].saturating_add(1);
                Ok(())
            })
        } else {
            chunks.dedup_counts_with_scratch(&mut self.typed_scratch, dedup_ctx, |(), delta| {
                self.local_counts[d_idx] = self.local_counts[d_idx].saturating_add(delta);
                Ok(())
            })
        }
    }

    /// Deduplicates one pure dictionary/owner-run global distinct work item.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, OOM, or dedup failure.
    fn process_owner_runs(
        &mut self,
        d_idx: usize,
        part_idx: usize,
        runs: &[(u32, Arc<DictOwnerRuns>)],
        dict_blocks: Vec<Vec<GlobalDictEntry>>,
        dicts: &DictRegistry,
        dedup_ctx: &DedupContext<'_>,
    ) -> DataFusionResult<()> {
        #[cfg(test)]
        ORDINARY_FOLDS.set(ORDINARY_FOLDS.get() + 1);
        if self.mode.is_partial() {
            let mut cb = |bytes: &[u8]| -> DataFusionResult<()> {
                let extra = bytes.len();
                push_admitted_vec_with(
                    &mut self.local_values[d_idx],
                    extra,
                    &mut self.local_val_bytes,
                    0,
                    &mut self.local_val_res,
                    || DistinctScalar::Bytes(bytes.to_vec()),
                )?;
                self.local_counts[d_idx] = self.local_counts[d_idx].saturating_add(1);
                Ok(())
            };
            let _ = dedup_global_dict_with_owner_runs(
                part_idx,
                runs,
                dict_blocks,
                dicts,
                dedup_ctx,
                &mut self.dict_scratch,
                Some(&mut cb),
            )?;
        } else {
            let delta = dedup_global_dict_with_owner_runs(
                part_idx,
                runs,
                dict_blocks,
                dicts,
                dedup_ctx,
                &mut self.dict_scratch,
                None,
            )?;
            self.local_counts[d_idx] = self.local_counts[d_idx].saturating_add(delta);
        }
        Ok(())
    }

    /// Deduplicates one mixed dictionary + arena global byte work item.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, OOM, or dedup failure.
    fn process_mixed_bytes(
        &mut self,
        d_idx: usize,
        part_idx: usize,
        runs: &[(u32, Arc<DictOwnerRuns>)],
        chunks: MixedBytesChunks,
        dicts: &DictRegistry,
        dedup_ctx: &DedupContext<'_>,
    ) -> DataFusionResult<()> {
        let delta = if self.mode.is_partial() {
            dedup_global_mixed_bytes(
                part_idx,
                runs,
                chunks,
                dicts,
                dedup_ctx,
                &mut self.mixed_scratch,
                |bytes| {
                    let extra = bytes.len();
                    push_admitted_vec_with(
                        &mut self.local_values[d_idx],
                        extra,
                        &mut self.local_val_bytes,
                        0,
                        &mut self.local_val_res,
                        || DistinctScalar::Bytes(bytes.to_vec()),
                    )
                },
            )?
        } else {
            dedup_global_mixed_bytes(
                part_idx,
                runs,
                chunks,
                dicts,
                dedup_ctx,
                &mut self.mixed_scratch,
                |_| Ok(()),
            )?
        };
        self.local_counts[d_idx] = self.local_counts[d_idx].saturating_add(delta);
        Ok(())
    }

    /// Finalizes the local reservation to exact retained bytes and returns the
    /// worker's global merge output.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reservation sync fails.
    fn finish(mut self) -> DataFusionResult<GlobalMergeWorkerOut> {
        self.local_val_res.sync_exact(self.local_val_bytes)?;
        Ok((self.local_counts, self.local_values, self.local_val_res))
    }
}

/// Consolidates parallel global merge worker outputs and `global_riders` into
/// one admitted [`MergedGroup`] and its live [`GroupReservations`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
fn consolidate_global_outputs(
    mut worker_outputs: MergeQueue<GlobalMergeWorkerOut>,
    global_riders: Vec<RiderState>,
    num_distincts: usize,
    mode: AggregateOutputMode,
    memory_pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<(Vec<MergedGroup<FusedGroupKey>>, GroupReservations)> {
    let mut global_counts = vec![0u64; num_distincts];
    let mut global_res = TrackedReservation::new("FusedDistinct::global_group", memory_pool);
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
        GroupReservations::with_capacity(memory_pool, worker_outputs.items.len() + 1)?;
    for (lc, lv, mut w_res) in worker_outputs.items.drain(..) {
        for (d_idx, cnt) in lc.into_iter().enumerate() {
            global_counts[d_idx] = global_counts[d_idx].saturating_add(cnt);
        }
        if mode.is_partial() {
            let mut dropped_outer_bytes = 0usize;
            for (d_idx, vals) in lv.into_iter().enumerate() {
                dropped_outer_bytes = dropped_outer_bytes
                    .saturating_add(vals.capacity().saturating_mul(size_of::<DistinctScalar>()));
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
    Ok((groups, global_val_reservations))
}

/// Shared immutable configuration captured by parallel global distinct
/// merge workers.
struct GlobalMergeWorkerShared {
    /// Active layout sizing and grant budget.
    sizing: GlobalGrantSizing,
    /// Per-owner working-set share.
    owner_share: OwnerRegionShare,
    /// Largest single variable-width payload observed during ingest.
    largest_payload: usize,
    /// Number of distinct aggregate columns.
    num_distincts: usize,
    /// Single/Final vs Partial aggregate mode.
    mode: AggregateOutputMode,
    /// Shared hash-partitioning plan.
    partition_plan: PartitionPlan,
    /// Inner owner-region dedup threads permitted per worker.
    inner_dedup_threads: usize,
    /// Shared immutable byte arena.
    arena: Arc<ByteArena>,
    /// Shared immutable dictionary registry.
    dicts: Arc<DictRegistry>,
    /// Query memory pool.
    memory_pool: Arc<dyn MemoryPool>,
    /// Shared ingest reservation pool.
    ingest_pool: Arc<IngestReservationPool>,
    /// Live phase-owned merge grant.
    phase_grant: Arc<MergePhaseGrant>,
}

/// Runs one parallel global distinct merge worker loop until `queue` drains
/// or `cancel_c` fires.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, lock poisoning, OOM, or dedup
/// failure.
fn run_global_distinct_worker_loop(
    queue: &Mutex<std::vec::IntoIter<GlobalDistinctWorkItem>>,
    cancel_c: CancellationToken,
    shared: &GlobalMergeWorkerShared,
) -> DataFusionResult<GlobalMergeWorkerOut> {
    let _rescatter_scope = super::global_dict::MergeRescatterScope::enter();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut state = GlobalWorkerState::new(
        &shared.sizing,
        shared.owner_share,
        shared.largest_payload,
        shared.num_distincts,
        shared.mode,
        &shared.memory_pool,
    );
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
        let dedup_ctx = DedupContext {
            arena: &shared.arena,
            hasher: &hasher,
            memory_pool: &shared.memory_pool,
            ingest_res: Some(&shared.ingest_pool),
            max_dedup_threads: shared.inner_dedup_threads,
            cancel: Some(&cancel_c),
            partition_plan: shared.partition_plan,
            owner_share: shared.owner_share,
            phase_grant: Some(&shared.phase_grant),
            #[cfg(test)]
            workers_probe: None,
        };
        state.process_item(item, &shared.dicts, &dedup_ctx)?;
    }
    state.finish()
}

/// Executes the global (ungrouped) distinct merge path end-to-end.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or merge failure.
fn merge_global_distinct(
    prepared: PreparedMergeWorkers,
    rider_kinds: &[RiderKind],
    num_distincts: usize,
    mode: AggregateOutputMode,
    effective_top_k: Option<DistinctTopKSpec>,
    (memory_pool, cpu_budget, cancel): (&Arc<dyn MemoryPool>, usize, Option<&CancellationToken>),
) -> DataFusionResult<RetainedMergeOutput> {
    let PreparedMergeWorkers {
        partition_plan,
        payload,
        arena,
        dicts,
        ingest_pool,
        retained_backing_bytes,
        worker_sets,
        compact_runs,
        ..
    } = prepared;
    if effective_top_k.is_some_and(|tk| tk.offset >= 1) {
        drop(worker_sets);
        drop(compact_runs);
        ingest_pool.shrink_to(retained_backing_bytes);
        return Ok(RetainedMergeOutput {
            arena,
            dicts,
            groups: RetainedMergeGroups::Standard(Vec::new()),
            _arena_reservation: ingest_pool,
            _group_reservations: GroupReservations::new(memory_pool),
        });
    }

    let GlobalWorkBundle {
        global_riders,
        work_items,
        owner_runs_res,
    } = collect_global_work_items(
        worker_sets,
        rider_kinds,
        num_distincts,
        partition_plan,
        memory_pool,
        &ingest_pool,
    )?;

    // Enforce one query-wide CPU worker budget:
    // num_merge_workers * inner_dedup_threads <= cpu_budget.
    let num_merge_workers = cpu_budget.min(work_items.items.len().max(1));
    let inner_dedup_threads = (cpu_budget / num_merge_workers).max(1);
    let sizing = compute_global_grant_sizing(
        &work_items.items,
        partition_plan,
        payload,
        num_merge_workers,
        inner_dedup_threads,
    );
    let phase_grant = Arc::new(acquire_distinct_merge_grant(
        memory_pool,
        "FusedDistinct::global_merge_grant",
        num_merge_workers,
        Some(sizing.estimated_bytes),
    )?);
    let shared = GlobalMergeWorkerShared {
        sizing,
        owner_share: phase_grant.owner_share(),
        largest_payload: payload.largest,
        num_distincts,
        mode,
        partition_plan,
        inner_dedup_threads,
        arena: Arc::clone(&arena),
        dicts: Arc::clone(&dicts),
        memory_pool: Arc::clone(memory_pool),
        ingest_pool: Arc::clone(&ingest_pool),
        phase_grant,
    };
    let worker_outputs = run_bounded_merge_workers_sync(
        work_items,
        num_merge_workers,
        cancel,
        "global distinct merge",
        move |queue, cancel_c| run_global_distinct_worker_loop(queue, cancel_c, &shared),
    )?;

    drop(owner_runs_res);
    ingest_pool.shrink_to(retained_backing_bytes);
    let (groups, group_reservations) = consolidate_global_outputs(
        worker_outputs,
        global_riders,
        num_distincts,
        mode,
        memory_pool,
    )?;
    Ok(RetainedMergeOutput {
        arena,
        dicts,
        groups: RetainedMergeGroups::Standard(groups),
        _arena_reservation: ingest_pool,
        _group_reservations: group_reservations,
    })
}

/// Collects `GroupedDict` worker stream sets and runs the dictionary-grouped
/// merge engine.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, unexpected stream-set
/// variant, or merge failure.
fn merge_dict_grouped_distinct(
    worker_sets: Vec<DistinctStreamSet>,
    merge_spec: GroupedMergeSpec,
    merge_resources: GroupedMergeResources<'_>,
    dicts: Arc<DictRegistry>,
    metrics: Option<&Arc<DistinctExecutionMetrics>>,
) -> DataFusionResult<(Vec<super::DictMergedGroup>, GroupReservations)> {
    let partition_plan = merge_spec.partition_plan;
    let num_parts = partition_plan.num_partitions();
    let num_distincts = merge_spec.num_distincts;
    let memory_pool = Arc::clone(&merge_resources.memory_pool);
    let ingest_pool = Arc::clone(&merge_resources.ingest_pool);
    let mut handoff = TrackedReservation::new("FusedDistinct::merge directories", &memory_pool);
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
                "expected GroupedDict stream set in dictionary-grouped distinct merge".to_owned(),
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
                    Some(existing) => existing.extend_from(chunks, &mut handoff, &ingest_pool)?,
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
    run_dict_grouped_merge_with_metrics(
        part_riders,
        part_distincts,
        indices,
        merge_spec,
        merge_resources,
        dicts,
        metrics,
    )
}

/// Collects typed integer worker stream sets (`GroupedInt32` or
/// `GroupedInt64`), merges them using their physical key width `K`, and
/// converts surviving winners into `FusedGroupKey` groups.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, unexpected stream-set
/// variant, or merge failure.
fn merge_typed_int_grouped_distinct<K: MergeGroupKey + Into<FusedGroupKey>>(
    worker_sets: Vec<DistinctStreamSet>,
    extract: impl Fn(
        DistinctStreamSet,
    ) -> DataFusionResult<(
        super::WorkerGroupTable<K>,
        Vec<super::TypedDistinctStream<K>>,
    )>,
    merge_spec: GroupedMergeSpec,
    merge_resources: GroupedMergeResources<'_>,
    metrics: Option<&Arc<DistinctExecutionMetrics>>,
) -> DataFusionResult<(Vec<MergedGroup<FusedGroupKey>>, GroupReservations)> {
    let partition_plan = merge_spec.partition_plan;
    let num_parts = partition_plan.num_partitions();
    let num_distincts = merge_spec.num_distincts;
    let memory_pool = Arc::clone(&merge_resources.memory_pool);
    let ingest_pool = Arc::clone(&merge_resources.ingest_pool);
    let mut handoff = TrackedReservation::new("FusedDistinct::merge directories", &memory_pool);
    let mut part_riders: Vec<Vec<RiderChunk<K>>> =
        merge_directory(num_parts, 0, &mut handoff, Vec::new)?;
    let mut part_distincts: Vec<Vec<Option<DistinctPartitionChunks<K>>>> =
        merge_directory(num_parts, num_distincts, &mut handoff, || {
            (0..num_distincts).map(|_| None).collect()
        })?;

    let indices = handoff.split(handoff.reserved());
    for set in worker_sets {
        let (groups, streams) = extract(set)?;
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
        ingest_pool.release(num_parts * size_of::<RiderChunk<K>>());
        for (d_idx, stream) in streams.into_iter().enumerate() {
            let n = stream.visit_parts(|p, chunks| {
                if chunks.total_pairs() == 0 {
                    return Ok(());
                }
                match &mut part_distincts[p % num_parts][d_idx] {
                    Some(existing) => existing.extend_from(chunks, &mut handoff, &ingest_pool)?,
                    slot @ None => *slot = Some(chunks),
                }
                Ok(())
            })?;
            ingest_pool.release(IngestBudget::directory_bytes::<Vec<()>>(n));
        }
    }

    ingest_pool.push_reservation(handoff)?;
    let (int_groups, reservations) = run_grouped_merge_with_metrics(
        part_riders,
        part_distincts,
        indices,
        merge_spec,
        merge_resources,
        metrics,
    )?;
    super::convert_int_merged_groups_admitted(int_groups, reservations, &memory_pool)
}

/// Attaches deferred compact dictionary distinct streams onto `part_distincts`
/// as [`MixedColumn`] descriptors without widening or copying pair buffers.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
fn attach_compact_runs(
    compact_runs: Vec<Vec<TypedDictDistinctStream>>,
    part_distincts: &mut [Vec<Option<DistinctPartitionChunks<FusedGroupKey>>>],
    num_parts: usize,
    handoff: &mut TrackedReservation,
    ingest_pool: &IngestReservationPool,
) -> DataFusionResult<()> {
    for streams in compact_runs {
        let stream_bytes = streams.capacity() * size_of::<TypedDictDistinctStream>();
        for (d_idx, stream) in streams.into_iter().enumerate() {
            let n = stream.visit_parts(|p, compact| {
                if compact.total_pairs() == 0 {
                    return Ok(());
                }
                let slot = &mut part_distincts[p % num_parts][d_idx];
                if let Some(DistinctPartitionChunks::Mixed(m)) = slot {
                    m.compact.extend_from(compact, handoff, ingest_pool)?;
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
    Ok(())
}

/// Collects generic arena-keyed `Grouped` worker stream sets plus any deferred
/// compact dictionary runs and executes the grouped merge engine.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, unexpected stream-set
/// variant, or merge failure.
fn merge_arena_grouped_distinct(
    worker_sets: Vec<DistinctStreamSet>,
    compact_runs: Vec<Vec<TypedDictDistinctStream>>,
    compact_charge: TrackedReservation,
    merge_spec: GroupedMergeSpec,
    merge_resources: GroupedMergeResources<'_>,
    metrics: Option<&Arc<DistinctExecutionMetrics>>,
) -> DataFusionResult<(Vec<MergedGroup<FusedGroupKey>>, GroupReservations)> {
    let partition_plan = merge_spec.partition_plan;
    let num_parts = partition_plan.num_partitions();
    let num_distincts = merge_spec.num_distincts;
    let memory_pool = Arc::clone(&merge_resources.memory_pool);
    let ingest_pool = Arc::clone(&merge_resources.ingest_pool);
    let mut handoff = TrackedReservation::new("FusedDistinct::merge directories", &memory_pool);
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
                    Some(existing) => existing.extend_from(chunks, &mut handoff, &ingest_pool)?,
                    slot @ None => *slot = Some(chunks),
                }
                Ok(())
            })?;
            ingest_pool.release(IngestBudget::directory_bytes::<Vec<()>>(n));
        }
    }

    attach_compact_runs(
        compact_runs,
        &mut part_distincts,
        num_parts,
        &mut handoff,
        &ingest_pool,
    )?;
    drop(compact_charge);

    ingest_pool.push_reservation(handoff)?;
    run_grouped_merge_with_metrics(
        part_riders,
        part_distincts,
        indices,
        merge_spec,
        merge_resources,
        metrics,
    )
}

/// Dispatches a prepared grouped merge across dictionary, specialized `i64`,
/// or generic arena key layouts while retaining backing reservations through
/// batch emission.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or merge failure.
fn merge_grouped_distinct(
    prepared: PreparedMergeWorkers,
    layout: DistinctLayout,
    rider_kinds: Arc<Vec<RiderKind>>,
    num_distincts: usize,
    cfg: &MergeParallelConfig<'_>,
) -> DataFusionResult<RetainedMergeOutput> {
    let PreparedMergeWorkers {
        partition_plan,
        all_dict_grouped,
        payload,
        arena,
        dicts,
        ingest_pool,
        retained_backing_bytes,
        worker_sets,
        compact_runs,
        compact_charge,
        ..
    } = prepared;
    let effective_top_k = if cfg.mode.is_partial() {
        None
    } else {
        cfg.top_k
    };
    let merge_spec = GroupedMergeSpec {
        rider_kinds,
        num_distincts,
        mode: cfg.mode,
        effective_top_k,
        partition_plan,
        payload,
    };
    let merge_resources = GroupedMergeResources {
        arena: Arc::clone(&arena),
        memory_pool: Arc::clone(&cfg.memory_pool),
        ingest_pool: Arc::clone(&ingest_pool),
        cpu_budget: cfg.target_partitions.max(1),
        cancel: cfg.cancel,
        #[cfg(any(test, feature = "test-support"))]
        diagnostics: cfg.diagnostics.clone(),
    };
    let metrics = cfg.metrics.as_ref();

    if all_dict_grouped {
        let (all_groups, group_reservations) = merge_dict_grouped_distinct(
            worker_sets,
            merge_spec,
            merge_resources,
            Arc::clone(&dicts),
            metrics,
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

    let (all_groups, group_reservations) = match layout {
        DistinctLayout::Integer32 => merge_typed_int_grouped_distinct::<super::Int32GroupKey>(
            worker_sets,
            |set| match set {
                DistinctStreamSet::GroupedInt32 { groups, streams } => Ok((groups, streams)),
                _ => Err(DataFusionError::Internal(
                    "expected GroupedInt32 stream set in specialized int32 distinct merge"
                        .to_owned(),
                )),
            },
            merge_spec,
            merge_resources,
            metrics,
        )?,
        DistinctLayout::Integer => merge_typed_int_grouped_distinct::<Int64GroupKey>(
            worker_sets,
            |set| match set {
                DistinctStreamSet::GroupedInt64 { groups, streams } => Ok((groups, streams)),
                _ => Err(DataFusionError::Internal(
                    "expected GroupedInt64 stream set in specialized int64 distinct merge"
                        .to_owned(),
                )),
            },
            merge_spec,
            merge_resources,
            metrics,
        )?,
        _ => merge_arena_grouped_distinct(
            worker_sets,
            compact_runs,
            compact_charge,
            merge_spec,
            merge_resources,
            metrics,
        )?,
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

/// Canonical merge implementation accepting a [`MergeParallelConfig`] with
/// optional [`DistinctExecutionMetrics`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, OOM, or merge failure.
fn merge_workers_to_retained_with_metrics(
    cfg: MergeParallelConfig<'_>,
    workers: Vec<FusedDistinctAggregator>,
) -> DataFusionResult<RetainedMergeOutput> {
    if cfg.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let num_distincts = cfg.spec.distincts.len();
    let effective_top_k = if cfg.mode.is_partial() {
        None
    } else {
        cfg.top_k
    };
    let rider_kinds: Arc<Vec<RiderKind>> =
        Arc::new(cfg.spec.riders.iter().map(|r| r.kind.clone()).collect());
    let cpu_budget = cfg.target_partitions.max(1);
    let prepared = prepare_workers_for_merge(workers, cfg.mode, cpu_budget, &cfg.memory_pool)?;

    if prepared.total_consumed_rows == 0 || effective_top_k.is_some_and(|tk| tk.limit == 0) {
        drop(prepared.worker_sets);
        drop(prepared.compact_runs);
        prepared
            .ingest_pool
            .shrink_to(prepared.retained_backing_bytes);
        return Ok(RetainedMergeOutput {
            arena: prepared.arena,
            dicts: prepared.dicts,
            groups: RetainedMergeGroups::Standard(Vec::new()),
            _arena_reservation: prepared.ingest_pool,
            _group_reservations: GroupReservations::new(&cfg.memory_pool),
        });
    }

    if cfg.spec.is_global() {
        return merge_global_distinct(
            prepared,
            &rider_kinds,
            num_distincts,
            cfg.mode,
            effective_top_k,
            (&cfg.memory_pool, cpu_budget, cfg.cancel),
        );
    }

    merge_grouped_distinct(
        prepared,
        cfg.spec.layout(),
        rider_kinds,
        num_distincts,
        &cfg,
    )
}
