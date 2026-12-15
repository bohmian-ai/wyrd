const TEST_TIGHT_OWNER_REGION_BYTES: usize = 2 * 1024 * 1024;
use super::*;

use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryReservation};

/// Observes the query at grant acquisition and limits the inner directory
/// independently of concurrent worker scratch.
#[derive(Debug)]
struct GlobalPool {
    /// Live charges when Partial consolidation begins.
    at_output: AtomicUsize,
    /// Finite phases reserve their whole grant up front.
    finite: bool,
    /// Shared by every ingest and merge worker.
    pool: GreedyMemoryPool,
    /// Live bytes immediately before the working grant.
    at_grant: AtomicUsize,
    /// Exact budget available to the inner scheduler.
    handles_limit: usize,
    /// Highest simultaneous charge against the working grant.
    peak: AtomicUsize,
    /// The unsplit table precedes the inner scheduler on demand.
    root_bytes: AtomicUsize,
    /// Scheduler handles on demand or the entire finite phase.
    handles: AtomicUsize,
}

impl GlobalPool {
    /// Records phase boundaries under a real finite query budget.
    fn finite(limit: usize) -> Self {
        Self {
            pool: GreedyMemoryPool::new(limit),
            at_grant: AtomicUsize::new(0),
            at_output: AtomicUsize::new(0),
            handles_limit: usize::MAX,
            peak: AtomicUsize::new(0),
            root_bytes: AtomicUsize::new(0),
            handles: AtomicUsize::new(0),
            finite: true,
        }
    }
}

impl std::fmt::Display for GlobalPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl MemoryPool for GlobalPool {
    fn name(&self) -> &'static str {
        "GlobalPool"
    }
    fn grow(&self, res: &MemoryReservation, bytes: usize) {
        self.pool.grow(res, bytes);
    }
    fn shrink(&self, res: &MemoryReservation, bytes: usize) {
        self.pool.shrink(res, bytes);
    }
    fn reserved(&self) -> usize {
        self.pool.reserved()
    }
    fn memory_limit(&self) -> datafusion::execution::memory_pool::MemoryLimit {
        if self.finite {
            return self.pool.memory_limit();
        }
        // Demand charging exposes root storage and subsequent scheduler admission.
        datafusion::execution::memory_pool::MemoryLimit::Infinite
    }
    fn register(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
        if matches!(
            consumer.name(),
            "FusedDistinct::global_group"
                | "FusedDistinct::int64_to_fused_groups"
                | "FusedDistinct::dict_combined_spine"
        ) {
            self.at_output.store(self.reserved(), Ordering::SeqCst);
        }
        if matches!(
            consumer.name(),
            "FusedDistinct::global_merge_grant" | "FusedDistinct::grouped_merge_grant"
        ) {
            self.at_grant.store(self.reserved(), Ordering::SeqCst);
        }
    }
    fn try_grow(&self, res: &MemoryReservation, bytes: usize) -> DataFusionResult<()> {
        if res.consumer().name() == "FusedDistinct::global_merge_grant"
            && (self.finite
                || self
                    .root_bytes
                    .compare_exchange(0, bytes, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err())
            && self
                .handles
                .compare_exchange(0, bytes, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            if self.handles_limit != usize::MAX {
                assert_eq!(res.size(), 0, "root table must retire before refinement");
            }
            if bytes > self.handles_limit {
                return Err(DataFusionError::ResourcesExhausted("owner handles".into()));
            }
        }
        if res.consumer().name() == "FusedDistinct::global_merge_grant" {
            self.peak.fetch_max(res.size() + bytes, Ordering::SeqCst);
        }
        self.pool.try_grow(res, bytes)
    }
}

/// Verifies the grouped merge grant sees only the populated column entry,
/// scheduler staging, and reservation directory after settling ingest scratch.
///
/// # Panics
///
/// Panics if ingest, scratch settlement, or merge fails, if the live byte
/// charge at grant acquisition disagrees, or if the pool retains bytes.
fn assert_grouped_grant_keeps_only_populated_columns(
    plan: PartitionPlan,
    ty: DataType,
    group: TileColumn<'_>,
) {
    let observed = Arc::new(GlobalPool::finite(32 << 20));
    let pool: Arc<dyn MemoryPool> = observed.clone();
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, ty)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![],
        output_mode: AggregateOutputMode::Single,
    };
    let mut worker = FusedDistinctAggregator::new_for_worker_with_plan(
        spec.clone(),
        pool.clone(),
        None,
        0,
        plan,
    );
    worker
        .ingest_tile(
            1,
            &[
                Some(group),
                Some(TileColumn::I64(PrimitiveTile {
                    values: &[7],
                    validity: TileValidity::AllValid,
                })),
            ],
        )
        .expect("one pair");
    worker.release_ingest_scratch().expect("settle ingest");
    let n = plan.num_partitions();
    let ordinary = IngestBudget::directory_bytes::<Vec<()>>(n);
    let (removed, column, owner_schedule) = match &worker.stream_set {
        DistinctStreamSet::GroupedInt32 { groups, .. } => (
            ordinary + groups.allocated_bytes(),
            size_of::<(usize, DistinctPartitionChunks<Int32GroupKey>)>(),
            size_of::<OwnerAssignment<GroupedPartitionWork<Int32GroupKey>>>()
                + 4 * size_of::<GroupedPartitionWork<Int32GroupKey>>(),
        ),
        DistinctStreamSet::GroupedInt64 { groups, .. } => (
            ordinary + groups.allocated_bytes(),
            size_of::<(usize, DistinctPartitionChunks<Int64GroupKey>)>(),
            size_of::<OwnerAssignment<GroupedPartitionWork<Int64GroupKey>>>()
                + 4 * size_of::<GroupedPartitionWork<Int64GroupKey>>(),
        ),
        DistinctStreamSet::Grouped { groups, .. } => (
            ordinary + groups.allocated_bytes(),
            size_of::<(usize, DistinctPartitionChunks<FusedGroupKey>)>(),
            size_of::<OwnerAssignment<GroupedPartitionWork<FusedGroupKey>>>()
                + 4 * size_of::<GroupedPartitionWork<FusedGroupKey>>(),
        ),
        DistinctStreamSet::GroupedDict { groups, .. } => (
            IngestBudget::directory_bytes::<Vec<DictDistinctPair<i64>>>(n)
                + groups.allocated_bytes(),
            size_of::<(usize, DictDistinctPartitionChunks)>(),
            size_of::<
                OwnerAssignment<(
                    Vec<DictRiderChunk>,
                    Vec<(usize, DictDistinctPartitionChunks)>,
                )>,
            >() + 4 * size_of::<(
                Vec<DictRiderChunk>,
                Vec<(usize, DictDistinctPartitionChunks)>,
            )>(),
        ),
        DistinctStreamSet::Global { .. } => unreachable!(),
    };
    let live = worker.allocated_bytes() - removed
        + owner_schedule
        + column
        + 4 * size_of::<TrackedReservation>();
    let out = merge_workers_to_retained(
        super::MergeParallelConfig::for_test(spec, AggregateOutputMode::Single, pool.clone(), 1),
        vec![worker],
    )
    .expect("merge");
    assert_eq!(observed.at_grant.load(Ordering::SeqCst), live);
    drop(out);
    assert_eq!(pool.reserved(), 0);
}

/// Scheduler staging replaces both dense indices, including empty routes.
#[test]
fn grouped_grant_keeps_only_populated_columns_and_staging() {
    let plan = PartitionPlan::with_bits(11);
    let dict = tests::make_test_flat_dict(&["one"]);
    let plain = StringArray::from(vec!["one"]);

    for (ty, group) in [
        (
            DataType::Int64,
            TileColumn::I64(PrimitiveTile {
                values: &[1],
                validity: TileValidity::AllValid,
            }),
        ),
        (
            DataType::Utf8,
            TileColumn::Arrow {
                array: &plain,
                offset: 0,
                mask_offset: 0,
                ancestor_mask: None,
            },
        ),
        (
            DataType::Utf8,
            TileColumn::DictFlatU32 {
                dict: &dict,
                codes: PrimitiveTile {
                    values: &[0],
                    validity: TileValidity::AllValid,
                },
            },
        ),
    ] {
        assert_grouped_grant_keeps_only_populated_columns(plan, ty, group);
    }
}

/// Generates one `i64` key and one UTF-8 key per route in `plan`.
fn build_maximum_fanout_route_inputs(plan: PartitionPlan) -> (Vec<i64>, Vec<String>) {
    let n = plan.num_partitions();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut integers = vec![None; n];
    let mut strings = vec![None; n];
    let mut remaining = 2 * n;
    for value in 0i64.. {
        let text = value.to_string();
        let int_route = plan.partition_for_hash(mix_u64(value.cast_unsigned()));
        let dict_route = plan.partition_for_hash(hasher.hash_bytes(text.as_bytes()));
        if integers[int_route].is_none() {
            integers[int_route] = Some(value);
            remaining -= 1;
        }
        if strings[dict_route].is_none() {
            strings[dict_route] = Some(text);
            remaining -= 1;
        }
        if remaining == 0 {
            break;
        }
    }
    (
        integers.into_iter().flatten().collect(),
        strings.into_iter().flatten().collect(),
    )
}

/// Verifies every route produced one rider count and 16 distinct values total,
/// returning the expected result-side live bytes at destination spine handover.
///
/// # Panics
///
/// Panics if the merged group count, rider states, or distinct-count sum
/// disagree with the expected maximum-fanout fixture.
fn verify_maximum_fanout_rider_groups(out: &RetainedMergeOutput, n: usize) -> usize {
    let RetainedMergeOutput {
        _group_reservations: credits,
        ..
    } = out;
    match &out.groups {
        RetainedMergeGroups::Standard(groups) => {
            assert_eq!(groups.len(), n);
            assert!(
                groups
                    .iter()
                    .all(|g| matches!(g.riders.as_slice(), [RiderState::Count(1)]))
            );
            assert_eq!(groups.iter().map(|g| g.distinct_counts[0]).sum::<u64>(), 16);
            // The single worker moves its result directory into conversion.
            n * size_of::<MergedGroup<Int64GroupKey>>() + merged_groups_bytes(groups)
                - n * size_of::<MergedGroup<FusedGroupKey>>()
                + credits.capacity() * size_of::<TrackedReservation>()
        }
        RetainedMergeGroups::Dict(groups) => {
            assert_eq!(groups.len(), n);
            assert!(
                groups
                    .iter()
                    .all(|g| matches!(g.riders.as_slice(), [RiderState::Count(1)]))
            );
            assert_eq!(groups.iter().map(|g| g.distinct_counts[0]).sum::<u64>(), 16);
            // One joined result slot and one worker output credit.
            dict_merged_groups_bytes(groups)
                + size_of::<(Vec<DictMergedGroup>, GroupReservations)>()
                + size_of::<TrackedReservation>()
        }
    }
}

/// Runs one maximum-fanout rider handoff case and asserts only retained
/// backing and worker results remain charged at destination spine allocation.
///
/// # Panics
///
/// Panics if ingest or merge fails, merged group invariants fail, observed
/// output bytes disagree, or the pool retains bytes on drop.
fn assert_maximum_fanout_rider_handoff_case(
    plan: PartitionPlan,
    ty: DataType,
    group: TileColumn<'_>,
    values: &[i64],
    valid: &[bool],
) {
    let n = plan.num_partitions();
    let observed = Arc::new(GlobalPool::finite(8 << 20));
    let pool: Arc<dyn MemoryPool> = observed.clone();
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, ty)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![RiderColSpec {
            col_idx: None,
            kind: RiderKind::CountStar,
        }],
        output_mode: AggregateOutputMode::Single,
    };
    let mut worker = FusedDistinctAggregator::new_for_worker_with_plan(
        spec.clone(),
        pool.clone(),
        None,
        0,
        plan,
    );
    worker
        .ingest_tile(
            n,
            &[
                Some(group),
                Some(TileColumn::I64(PrimitiveTile {
                    values,
                    validity: TileValidity::Mask(valid),
                })),
            ],
        )
        .expect("populate all routes");
    let out = merge_workers_to_retained(
        super::MergeParallelConfig::for_test(spec, AggregateOutputMode::Single, pool.clone(), 1),
        vec![worker],
    )
    .expect("bounded grouped merge");
    let RetainedMergeOutput {
        _arena_reservation: ingest,
        ..
    } = &out;
    let backing = out.arena.allocated_bytes()
        + out.dicts.allocated_bytes()
        + ingest.capacity() * size_of::<TrackedReservation>();
    let results = verify_maximum_fanout_rider_groups(&out, n);
    assert_eq!(observed.at_output.load(Ordering::SeqCst), backing + results);
    drop(out);
    assert_eq!(pool.reserved(), 0);
}

/// Every route carries a rider. Only retained backing and worker
/// results may survive when the destination spine requests its first byte.
#[test]
fn maximum_fanout_grouped_rider_handoff() {
    let plan = PartitionPlan::with_bits(11);
    let n = plan.num_partitions();
    let (values, strings) = build_maximum_fanout_route_inputs(plan);
    let entries: Vec<_> = strings.iter().map(String::as_str).collect();
    let dict = tests::make_test_flat_dict(&entries);
    let codes: Vec<_> = (0..u32::try_from(n).expect("fanout")).collect();
    // Exercise scheduling without allocating a full pair block per rider.
    let mut valid = vec![false; n];
    valid[..16].fill(true);
    for (ty, group) in [
        (
            DataType::Int64,
            TileColumn::I64(PrimitiveTile {
                values: &values,
                validity: TileValidity::AllValid,
            }),
        ),
        (
            DataType::Utf8,
            TileColumn::DictFlatU32 {
                dict: &dict,
                codes: PrimitiveTile {
                    values: &codes,
                    validity: TileValidity::AllValid,
                },
            },
        ),
    ] {
        assert_maximum_fanout_rider_handoff_case(plan, ty, group, &values, &valid);
    }
}

/// Spare and grown descriptors retire with their payload, leaving peers live.
#[test]
fn consumed_block_lists_release_only_their_own_capacity() {
    /// Fold two destinations sharing the same ingest and growth reservations.
    fn exercise<T: Copy>(pair: T, consume: impl Fn(Vec<Vec<T>>, Arc<IngestReservationPool>)) {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
        let mut ingest = IngestReservationPool::with_capacity(&pool, 2).expect("slots");
        let slots = pool.reserved();
        let mut initial = TrackedReservation::new("blocks", &pool);
        let mut growth = TrackedReservation::new("growth", &pool);
        let descriptor = size_of::<Vec<T>>();
        let payload = size_of::<T>();
        initial
            .try_grow_to(10 * descriptor + 7 * payload)
            .expect("two lists and two sources");
        ingest.push_worker(initial);
        let ingest = Arc::new(ingest);
        let mut spare = Vec::with_capacity(4);
        spare.push(vec![pair]);
        let mut grown = vec![vec![pair]; 4];
        for dst in [&mut spare, &mut grown] {
            append_blocks(dst, vec![vec![pair]], &mut growth, &ingest).expect("append");
        }
        let peer = grown.capacity() * descriptor + 5 * payload;
        ingest.push_reservation(growth).expect("transfer");
        assert_eq!(pool.reserved(), slots + peer + 4 * descriptor + 2 * payload);
        consume(spare, ingest.clone());
        assert_eq!(pool.reserved(), slots + peer);
        consume(grown, ingest.clone());
        assert_eq!(pool.reserved(), slots);
        drop(ingest);
        assert_eq!(pool.reserved(), 0);
    }
    exercise(DistinctPair::<(), i64>::ZERO, |blocks, pool| {
        release_blocks(blocks, Some(&pool));
    });
    exercise(GlobalDictEntry::ZERO, |blocks, pool| {
        release_blocks(blocks, Some(&pool));
    });
    exercise(DistinctPair::<Int64GroupKey, i64>::ZERO, |blocks, pool| {
        release_blocks(blocks, Some(&pool));
    });
    exercise(DictDistinctPair::<i64>::ZERO, |blocks, pool| {
        release_blocks(blocks, Some(&pool));
    });
}

/// The finite worker grant cannot coexist with both Partial value vectors.
#[test]
fn global_partial_consolidates_after_worker_grant_retires() {
    let plan = PartitionPlan::with_bits(3);
    let mut remaining = [16_384_usize; 8];
    let mut values = Vec::new();
    for v in 0_i64.. {
        let left = &mut remaining[plan.partition_for_hash(mix_u64(v.cast_unsigned()))];
        if *left > 0 {
            values.push(v);
            *left -= 1;
        }
        if values.len() == 131_072 {
            break;
        }
    }
    let bytes = values.len() * size_of::<DistinctScalar>();
    // The final reallocation overlaps both vectors and five live routes.
    let limit = bytes * 31 / 10;
    let observed = Arc::new(GlobalPool::finite(limit));
    let pool: Arc<dyn MemoryPool> = observed.clone();
    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![],
        output_mode: AggregateOutputMode::Partial,
    };
    let mut worker = FusedDistinctAggregator::new_for_worker_with_plan(
        spec.clone(),
        pool.clone(),
        None,
        0,
        plan,
    );
    worker
        .ingest_tile(
            values.len(),
            &[Some(TileColumn::I64(PrimitiveTile {
                values: &values,
                validity: TileValidity::AllValid,
            }))],
        )
        .expect("populate");
    let result = merge_workers_to_retained(
        super::MergeParallelConfig::for_test(spec, AggregateOutputMode::Partial, pool.clone(), 1),
        vec![worker],
    );
    let output = result.expect("consolidation fits");
    assert!(observed.handles.load(Ordering::SeqCst) + 2 * bytes > limit);
    assert_eq!(
        observed.at_output.load(Ordering::SeqCst),
        bytes + size_of::<GlobalMergeWorkerOut>() + size_of::<TrackedReservation>()
    );
    let RetainedMergeGroups::Standard(groups) = &output.groups else {
        unreachable!()
    };
    assert_eq!(groups[0].distinct_values[0].len(), values.len());
    drop(output);
    assert_eq!(pool.reserved(), 0);
}

/// Returns the byte cost of two scoped join handles used by global owner
/// schedule admission checks.
fn global_owner_pair_handles_bytes() -> usize {
    2 * size_of::<std::thread::ScopedJoinHandle<'_, DataFusionResult<()>>>()
}

/// Populates `workers` global `i64` aggregators with `values` and returns the
/// workers alongside the expected live byte count at merge-grant acquisition.
///
/// # Panics
///
/// Panics if worker index conversion or tile ingestion fails, or if route
/// active/completed capacities violate the fixture invariants.
fn build_global_owner_handoff_workers(
    spec: &FusedDistinctSpec,
    plan: PartitionPlan,
    pool: &Arc<dyn MemoryPool>,
    workers: usize,
    values: &[i64],
) -> (Vec<FusedDistinctAggregator>, usize) {
    let mut inputs = Vec::new();
    let mut live =
        workers * size_of::<TrackedReservation>() + 4 * size_of::<GlobalDistinctWorkItem>();
    for id in 0..workers {
        let mut worker = FusedDistinctAggregator::new_for_worker_with_plan(
            spec.clone(),
            Arc::clone(pool),
            None,
            u32::try_from(id).expect("worker"),
            plan,
        );
        worker
            .ingest_tile(
                values.len(),
                &[Some(TileColumn::I64(PrimitiveTile {
                    values,
                    validity: TileValidity::AllValid,
                }))],
            )
            .expect("populate");
        worker.release_ingest_scratch().expect("settle");
        let DistinctStreamSet::Global { streams, .. } = &worker.stream_set else {
            unreachable!()
        };
        let TypedDistinctStream::I64(stream) = &streams[0] else {
            unreachable!()
        };
        assert_eq!(
            stream.active_parts[0].len(),
            if workers == 1 { values.len() } else { 2 }
        );
        for route in 0..workers {
            assert!(!stream.active_parts[route].is_empty());
            live += stream.active_parts[route].capacity() * size_of::<DistinctPair<(), i64>>();
            if id == 0 {
                assert!(stream.completed_parts[route].capacity() >= workers);
                live += stream.completed_parts[route].capacity()
                    * size_of::<Vec<DistinctPair<(), i64>>>();
            }
        }
        inputs.push(worker);
    }
    (inputs, live)
}

/// Verifies root-table retirement, bounded peak charge, scheduler handle
/// sizing, and split/visit refinement metrics for a single-worker oversized
/// global route.
///
/// # Panics
///
/// Panics if root/peak/handle charges or split/visit counters violate the
/// three-bit refinement invariants for `width`.
fn assert_single_worker_owner_schedule_metrics(
    observed: &GlobalPool,
    width: usize,
    limit: usize,
    oversized_len: usize,
    wide_metrics: &mut Option<(usize, usize)>,
) {
    let handles = global_owner_pair_handles_bytes();
    assert!(observed.root_bytes.load(Ordering::SeqCst) > handles);
    assert!(observed.peak.load(Ordering::SeqCst) <= 64 * oversized_len);
    if width > 1 {
        assert_eq!(
            observed.handles.load(Ordering::SeqCst),
            width.min(8) * handles / 2
        );
    }
    if limit >= handles {
        let (_, splits, visits) = owner_region_distinct_metrics();
        assert!((1..=9).contains(&splits), "width {width}: {splits}");
        assert!(visits <= (1 + 8 * splits) * oversized_len);
        if width <= 4 {
            assert_eq!((splits, visits), (1, 9 * oversized_len));
        } else {
            assert!(visits >= 9 * oversized_len);
            assert_eq!(
                *wide_metrics.get_or_insert((splits, visits)),
                (splits, visits)
            );
        }
    }
}

/// Runs one `(workers, width, limit)` global owner scheduling case and asserts
/// live grant handoff, refinement metrics, distinct count or OOM refusal, and
/// zero retained pool bytes.
///
/// # Panics
///
/// Panics if grant live bytes, refinement metrics, merged distinct count, OOM
/// refusal, or pool release invariants fail.
fn assert_global_owner_schedule_case(
    plan: PartitionPlan,
    workers: usize,
    width: usize,
    limit: usize,
    values: &[i64],
    wide_metrics: &mut Option<(usize, usize)>,
) {
    let handles = global_owner_pair_handles_bytes();
    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![],
        output_mode: AggregateOutputMode::Single,
    };
    let observed = Arc::new(GlobalPool {
        at_output: AtomicUsize::new(0),
        finite: false,
        pool: GreedyMemoryPool::new(16 << 20),
        at_grant: AtomicUsize::new(0),
        handles_limit: limit,
        peak: AtomicUsize::new(0),
        root_bytes: AtomicUsize::new(0),
        handles: AtomicUsize::new(0),
    });
    let pool: Arc<dyn MemoryPool> = observed.clone();
    let (inputs, live) = build_global_owner_handoff_workers(&spec, plan, &pool, workers, values);
    reset_owner_region_distinct_metrics();
    let result = merge_workers_to_retained(
        super::MergeParallelConfig::for_test(
            spec,
            AggregateOutputMode::Single,
            Arc::clone(&pool),
            width,
        ),
        inputs,
    );
    assert_eq!(observed.at_grant.load(Ordering::SeqCst), live);
    if workers == 1 {
        assert_single_worker_owner_schedule_metrics(
            &observed,
            width,
            limit,
            values.len(),
            wide_metrics,
        );
    }
    if limit >= handles {
        let out = result.expect("admitted");
        let RetainedMergeGroups::Standard(groups) = &out.groups else {
            unreachable!()
        };
        assert_eq!(
            groups[0].distinct_counts,
            [u64::try_from(values.len()).expect("count")]
        );
    } else {
        assert!(matches!(
            result,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
    }
    assert_eq!(pool.reserved(), 0);
}

/// An oversized route refines by three bits at every execution width. Two
/// identical workers also exercise transfer into a list with spare slots.
#[test]
fn global_owner_schedule_and_handoff() {
    let handles = global_owner_pair_handles_bytes();
    let plan = PartitionPlan::with_bits(3);
    // Crossing 1024 entries doubles the pair and count vectors beyond
    // the requested 64 bytes per pair while still fitting one source block.
    let oversized: Vec<_> = (0_i64..)
        .filter(|v| plan.partition_for_hash(mix_u64(v.cast_unsigned())) == 0)
        .take(1025)
        .collect();
    let other = (1_i64..=2048)
        .find(|value| plan.partition_for_hash(mix_u64(value.cast_unsigned())) == 1)
        .expect("second route");
    let mut wide_metrics = None;
    for (workers, width, limit) in [
        (1, 2, handles - 1),
        (1, 2, handles),
        (2, 4, usize::MAX),
        (1, 1, usize::MAX),
        (1, 4, usize::MAX),
        (1, 128, usize::MAX),
        (1, 256, usize::MAX),
    ] {
        let values: &[i64] = if workers == 1 {
            &oversized
        } else {
            &[0, 143, other]
        };
        assert_global_owner_schedule_case(plan, workers, width, limit, values, &mut wide_metrics);
    }
}

/// A receiver cancelled while the producer runs cannot hide exhaustion.
#[test]
fn owner_receiver_preserves_producer_exhaustion() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(0));
    let cancel = CancellationToken::new();
    let ready = std::sync::Barrier::new(2);
    let result = std::thread::scope(|scope| {
        let producer = scope.spawn(|| {
            let mut charge = TrackedReservation::new("producer", &pool);
            ready.wait();
            charge.try_grow_to(1)
        });
        cancel.cancel();
        ready.wait();
        let emit_err = cancel
            .is_cancelled()
            .then(|| DataFusionError::Execution("query cancelled".into()));
        join_owner_producer(producer, emit_err)
    });
    assert!(matches!(
        result,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(pool.reserved(), 0);
}

/// Runs one `(workers, width, mode)` skewed global `i64` fold and asserts it
/// folds in a single owner pass without splitting and releases all pool bytes.
///
/// # Panics
///
/// Panics if ingest or merge fails, returned values or counts disagree,
/// owner-region fold metrics indicate splitting, or the pool retains bytes.
fn assert_global_i64_skew_case(
    plan: PartitionPlan,
    batch: &RecordBatch,
    values: &[i64],
    workers: u32,
    width: usize,
    mode: AggregateOutputMode,
) {
    use datafusion::execution::memory_pool::UnboundedMemoryPool;

    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![],
        output_mode: mode,
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
    let inputs = (0..workers)
        .map(|id| {
            let mut worker = FusedDistinctAggregator::new_for_worker_with_plan(
                spec.clone(),
                Arc::clone(&pool),
                None,
                id,
                plan,
            );
            worker.ingest_batch(batch).expect("ingest");
            worker
        })
        .collect();
    reset_owner_region_distinct_metrics();
    let out = merge_workers_to_retained(
        super::MergeParallelConfig::for_test(spec, mode, Arc::clone(&pool), width),
        inputs,
    )
    .expect("skewed count");
    let RetainedMergeGroups::Standard(groups) = &out.groups else {
        panic!("ordinary groups")
    };
    if mode.is_partial() {
        let mut actual: Vec<_> = groups[0].distinct_values[0]
            .iter()
            .map(|v| {
                let DistinctScalar::I64(n) = v else {
                    panic!("integer")
                };
                *n
            })
            .collect();
        actual.sort_unstable();
        assert_eq!(actual, values);
    } else {
        assert_eq!(groups[0].distinct_counts, [256]);
    }
    assert_eq!(
        owner_region_distinct_metrics(),
        (1, 0, 256 * usize::try_from(workers).expect("worker count")),
        "width {width}, workers {workers}"
    );
    drop(out);
    assert_eq!(pool.reserved(), 0);
}

/// A fitting global partition folds once regardless of available width.
#[test]
fn global_i64_skew_uses_small_positive_owner_capacities() {
    let minimum = super::estimate_typed_pair_region_bytes::<()>([0, 1, 0, 0], 0);
    assert_eq!(split_owner_region_pair_cap::<(), i64>(minimum - 1), None);
    assert_eq!(split_owner_region_pair_cap::<(), i64>(minimum), Some(1));
    assert_eq!(split_owner_region_pair_cap::<(), i64>(512), Some(8));
    let plan = PartitionPlan::with_bits(6);
    let values = (0_i64..)
        .filter(|v| plan.partition_for_hash(mix_u64(v.cast_unsigned())) == 0)
        .take(256)
        .collect::<Vec<_>>();
    let batch = RecordBatch::try_from_iter([(
        "v",
        Arc::new(Int64Array::from_iter_values(values.iter().copied())) as ArrayRef,
    )])
    .expect("integers");
    for workers in [1, 4] {
        for width in [1, 4, 128, 256] {
            for mode in [AggregateOutputMode::Single, AggregateOutputMode::Partial] {
                assert_global_i64_skew_case(plan, &batch, &values, workers, width, mode);
            }
        }
    }
}

/// Runs one typed grouped scheduler case with overlapping worker chunks and
/// asserts a single non-splitting pass, single scratch build, exact counts,
/// and zero retained pool bytes.
///
/// # Panics
///
/// Panics if merge fails, scheduler diagnostics or owner metrics disagree, any
/// group count mismatches, or the pool retains bytes after drop.
fn assert_typed_grouped_overlap_fold_once(
    arena: &Arc<ByteArena>,
    plan: PartitionPlan,
    keys: &[Int64GroupKey],
    pairs: &[DistinctPair<Int64GroupKey, i64>],
    width: usize,
    limit: usize,
) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    if limit == 256 << 10 {
        assert!(MergeTable::<Int64GroupKey>::working_bytes(1024, 0, 1, false) > limit / 4);
    }
    let runs = DistinctPartitionChunks::I64(vec![pairs.to_vec(); 4]);
    let mut columns = vec![Some(runs)];
    let mut expected = vec![16];
    let mut visits = 1024;
    if width == 4 && limit == 8 << 20 {
        let second: Vec<_> = pairs.iter().copied().filter(|p| p.val < 7).collect();
        visits += second.len();
        columns.push(Some(DistinctPartitionChunks::I64(vec![second])));
        expected.push(7);
    }
    let diag = Arc::new(GroupedMergeDiagnostics::default());
    reset_owner_region_distinct_metrics();
    let result = run_grouped_merge(
        vec![vec![]],
        vec![columns],
        TrackedReservation::new("indices", &pool),
        GroupedMergeSpec {
            rider_kinds: Arc::new(vec![]),
            num_distincts: expected.len(),
            mode: AggregateOutputMode::Single,
            effective_top_k: None,
            partition_plan: plan,
            payload: PayloadStats::default(),
        },
        GroupedMergeResources {
            arena: arena.clone(),
            memory_pool: pool.clone(),
            ingest_pool: Arc::new(IngestReservationPool::default()),
            cpu_budget: width,
            cancel: None,
            diagnostics: Some(diag.clone()),
        },
    )
    .expect("typed merge");
    assert_eq!(diag.owners.load(Ordering::Relaxed), 1);
    assert_eq!(owner_region_distinct_metrics(), (expected.len(), 0, visits));
    assert_eq!(diag.scratch_builds.load(Ordering::Relaxed), 1);
    assert_eq!(result.0.len(), keys.len());
    for key in keys {
        assert!(
            result
                .0
                .iter()
                .any(|g| g.key.0 == key.0 && g.distinct_counts == expected)
        );
    }
    drop(result);
    assert_eq!(pool.reserved(), 0);
}

/// Runs one dictionary-grouped scheduler case with overlapping worker chunks
/// and asserts a single non-splitting pass, exact NULL-group count, and zero
/// retained pool bytes.
///
/// # Panics
///
/// Panics if dictionary merge fails, diagnostics or owner metrics disagree,
/// the merged group key or count mismatches, or the pool retains bytes.
fn assert_dict_grouped_overlap_fold_once(
    arena: &Arc<ByteArena>,
    dicts: &Arc<DictRegistry>,
    plan: PartitionPlan,
    codes: &[DictDistinctPair<i64>],
    width: usize,
) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let runs = DictDistinctPartitionChunks::I64(vec![codes.to_vec(); 4]);
    let diag = Arc::new(GroupedMergeDiagnostics::default());
    reset_owner_region_distinct_metrics();
    let result = run_dict_grouped_merge(
        vec![vec![]],
        vec![vec![Some(runs)]],
        TrackedReservation::new("indices", &pool),
        GroupedMergeSpec {
            rider_kinds: Arc::new(vec![]),
            num_distincts: 1,
            mode: AggregateOutputMode::Single,
            effective_top_k: None,
            partition_plan: plan,
            payload: PayloadStats::default(),
        },
        GroupedMergeResources {
            arena: arena.clone(),
            memory_pool: pool.clone(),
            ingest_pool: Arc::new(IngestReservationPool::default()),
            cpu_budget: width,
            cancel: None,
            diagnostics: Some(diag.clone()),
        },
        dicts.clone(),
    )
    .expect("dictionary merge");
    assert_eq!(diag.owners.load(Ordering::Relaxed), 1);
    assert_eq!(owner_region_distinct_metrics(), (1, 0, 1024));
    assert_eq!(result.0.len(), 1);
    assert!(result.0[0].key.is_null());
    assert_eq!(result.0[0].distinct_counts, [256]);
    drop(result);
    assert_eq!(pool.reserved(), 0);
}

/// Overlap fits one root even when the retained upper bound exceeds
/// the group table. Both production queues must scan each worker once.
#[test]
fn grouped_schedulers_fold_overlapping_runs_once() {
    let arena = Arc::new(ByteArena::new());
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let plan = PartitionPlan::with_bits(5);
    let keys: Vec<_> = (0_i64..)
        .map(|v| Int64GroupKey(Some(v)))
        .filter(|key| plan.partition_for_hash(key.hash_key(&arena, &hasher)) == 0)
        .take(16)
        .collect();
    let pairs: Vec<_> = keys
        .iter()
        .flat_map(|&key| (0_i64..16).map(move |v| (key, v)))
        .map(|(key, v)| DistinctPair::from_key_val(key, v, &arena, &hasher))
        .collect();
    let dicts = Arc::new(DictRegistry::for_worker(0));
    let mut hash_scratch = DictComparisonScratch::new();
    let hash = dicts
        .try_hash_ref(DictCodeRef::NULL, &hasher, &mut hash_scratch)
        .expect("hash");
    let codes: Vec<_> = (0_i64..256)
        .map(|v| {
            DictDistinctPair::new(
                DictCodeRef::NULL,
                v,
                combine_pair_hash(hash, mix_u64(v.cast_unsigned())),
            )
        })
        .collect();
    for width in [1, 4, 128, 256] {
        for limit in [8 << 20, 256 << 10] {
            assert_typed_grouped_overlap_fold_once(&arena, plan, &keys, &pairs, width, limit);
        }
        assert_dict_grouped_overlap_fold_once(&arena, &dicts, plan, &codes, width);
    }
}

/// The direct grouped path also waits for real exhaustion before
/// distributing prefixes. Both paths deliver each distinct pair once.
#[test]
fn grouped_overlap_refines_only_on_exhaustion() {
    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let plan = PartitionPlan::with_bits(5);
    let pairs: Vec<_> = (0_i64..)
        .map(|v| Int64GroupKey(Some(v)))
        .filter(|key| plan.partition_for_hash(key.hash_key(&arena, &hasher)) == 0)
        .take(16)
        .flat_map(|key| (0_i64..16).map(move |v| (key, v)))
        .map(|(key, v)| DistinctPair::from_key_val(key, v, &arena, &hasher))
        .collect();
    for bytes in [64 << 10, 16 << 10] {
        let ctx = PartitionMergeContext {
            rider_kinds: &[],
            num_distincts: 1,
            mode: AggregateOutputMode::Single,
            arena: &arena,
            hasher: &hasher,
            memory_pool: &pool,
            ingest_res: None,
            max_dedup_threads: 4,
            cancel: None,
            top_k: None,
            partition_plan: plan,
            owner_share: bounded_test_share(&pool, bytes),
            phase_grant: None,
        };
        let mut table = MergeTable::with_capacity(16, &[], 1, false);
        let mut tracked = TrackedReservation::new("grouped overlap", &pool);
        tracked.sync_exact(table.allocated_bytes()).expect("table");
        reset_owner_region_distinct_metrics();
        DistinctPartitionChunks::I64(vec![pairs.clone(); 4])
            .fold_into_merge_table_with_threshold(0, &mut table, &ctx, (&mut tracked, 0), 4, None)
            .expect("grouped count");
        let metrics = owner_region_distinct_metrics();
        if bytes == 64 << 10 {
            assert_eq!(metrics, (1, 0, 1024));
        } else {
            assert!(metrics.1 > 0);
        }
        let groups = table
            .try_drain_groups(&mut tracked, 0, None)
            .expect("groups");
        assert_eq!(groups.len(), 16);
        assert!(groups.iter().all(|group| group.distinct_counts == [16]));
        drop(groups);
        drop(table);
        drop(tracked);
        assert_eq!(pool.reserved(), 0);
    }
}

/// A wide fold hands off a single skewed leaf without a width-sized queue.
#[test]
fn wide_skewed_rendezvous_settles_on_delivery_and_cancellation() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let pair = DistinctPair::from_key_val((), 42_i64, &arena, &hasher);
    for partial in [false, true] {
        for cancel in [false, true] {
            let limit = 64 << 10;
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
            let grant = Arc::new(
                MergePhaseGrant::acquire(&pool, "wide fold", 1, 0, Some(limit)).expect("grant"),
            );
            let token = CancellationToken::new();
            let ctx = DedupContext {
                arena: &arena,
                hasher: &hasher,
                memory_pool: &pool,
                ingest_res: None,
                max_dedup_threads: 128,
                cancel: Some(&token),
                partition_plan: PartitionPlan::with_bits(3),
                owner_share: grant.owner_share(),
                phase_grant: Some(&grant),
                workers_probe: None,
            };
            // Repeated pairs fit one reusable table even at high execution width.
            let mut scratch = PairScratch::new(4096, limit);
            let chunks = vec![vec![pair; 4096]];
            let mut delivered = 0;
            let mut receive = || {
                delivered += 1;
                if cancel {
                    token.cancel();
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                Ok(())
            };
            let result = if partial {
                dedup_partition_values(chunks, &ctx, &mut scratch, |(), value| {
                    assert!(matches!(value, DistinctScalar::I64(42)));
                    receive()
                })
            } else {
                dedup_partition_counts(chunks, &ctx, &mut scratch, |(), count| {
                    assert_eq!(count, 1);
                    receive()
                })
            };
            assert_eq!(delivered, 1);
            if cancel {
                assert!(matches!(result, Err(DataFusionError::Execution(_))));
            } else {
                result.expect("single leaf");
            }
            drop(scratch);
            assert_eq!(grant.charged_bytes(), 0);
            drop(grant);
            assert_eq!(pool.reserved(), 0);
        }
    }
}

/// A partial string keeps both reservation slots live while emission competes for space.
#[test]
fn global_partial_string_retains_reservation_directory() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let mode = AggregateOutputMode::Partial;
    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: vec![],
        output_mode: mode,
    };
    let text = "x".repeat(4096);
    let batch = RecordBatch::try_from_iter([(
        "v",
        Arc::new(StringArray::from_iter_values([&text])) as ArrayRef,
    )])
    .expect("string");
    let limit = 8 << 20;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let ingest: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let mut worker = FusedDistinctAggregator::new_for_worker_with_plan(
        spec.clone(),
        Arc::clone(&ingest),
        None,
        0,
        PartitionPlan::with_bits(3),
    );
    worker.ingest_batch(&batch).expect("ingest");
    let out = merge_workers_to_retained(
        super::MergeParallelConfig::for_test(spec.clone(), mode, Arc::clone(&pool), 1),
        vec![worker],
    )
    .expect("partial merge");
    let RetainedMergeGroups::Standard(groups) = &out.groups else {
        panic!("ordinary groups")
    };
    assert!(matches!(
        groups[0].distinct_values[0].as_slice(),
        [DistinctScalar::Bytes(bytes)] if bytes == text.as_bytes()
    ));
    let RetainedMergeOutput {
        _arena_reservation: ingest_slots,
        ..
    } = &out;
    let live = merged_groups_bytes(groups)
        + (2 + ingest_slots.capacity()) * size_of::<TrackedReservation>();
    assert_eq!(pool.reserved(), live);
    let output =
        estimate_merged_batch_bytes(&spec, mode, &out.arena, groups, None).expect("estimate");
    let mut sibling = TrackedReservation::new("sibling", &pool);
    sibling
        .sync_exact(limit - live - output + 1)
        .expect("constrain emission");
    assert!(matches!(
        emit_merged_batch(&spec, mode, &out.arena, groups, &pool, None),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    drop(sibling);
    assert_eq!(pool.reserved(), live);
    let emitted = emit_merged_batch(&spec, mode, &out.arena, groups, &pool, None).expect("emit");
    assert_eq!(emitted.0.num_rows(), 1);
    drop(emitted);
    assert_eq!(pool.reserved(), live);
    drop(out);
    assert_eq!(pool.reserved(), 0);
    assert_eq!(ingest.reserved(), 0);
}

/// Asserts a sibling thread cannot claim bytes overlapping `live` leaf credit
/// inside `grant` while the destination is deciding.
///
/// # Panics
///
/// Panics if the sibling thread's oversized reservation does not return
/// `DataFusionError::ResourcesExhausted`.
fn assert_sibling_cannot_claim_leaf_credit(grant: &Arc<MergePhaseGrant>, live: usize) {
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut sibling = TrackedReservation::within_grant(Arc::clone(grant));
            assert!(matches!(
                sibling.sync_exact(grant.admitted_bytes() - live + 1),
                Err(DataFusionError::ResourcesExhausted(_))
            ));
        });
    });
}

/// Runs one leaf-credit survival case under the given `partial`, `threads`,
/// and `cancelled` combination, verifying refusal/cancellation error
/// propagation and zero leaked grant or pool bytes.
///
/// # Panics
///
/// Panics if the leaf is not delivered, sibling credit checks fail, the
/// refusal/cancellation error kind disagrees, or grant/pool bytes leak.
fn assert_global_leaf_credits_case(
    arena: &ByteArena,
    hasher: &LocalByteHasher,
    pair: DistinctPair<Int64GroupKey, ArenaStr>,
    bytes: usize,
    partial: bool,
    threads: usize,
    cancelled: bool,
) {
    let limit = 4 << 20;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    let grant =
        Arc::new(MergePhaseGrant::acquire(&pool, "leaves", 1, 0, Some(limit)).expect("grant"));
    let token = CancellationToken::new();
    let ctx = DedupContext {
        arena,
        hasher,
        memory_pool: &pool,
        ingest_res: None,
        max_dedup_threads: threads,
        cancel: Some(&token),
        partition_plan: PartitionPlan::with_bits(3),
        owner_share: grant.owner_share(),
        phase_grant: Some(&grant),
        workers_probe: None,
    };
    // Exercise overlapping input well beyond the fitted table capacity.
    let pairs = if threads > 1 { 128 * 1024 } else { 2 };
    let mut scratch = PairScratch::new(pairs, limit);
    let mut delivered = false;
    let mut receive = || {
        delivered = true;
        let live = if partial {
            bytes
        } else {
            size_of::<Int64GroupKey>() + size_of::<u64>()
        };
        assert_sibling_cannot_claim_leaf_credit(&grant, live);
        if cancelled {
            token.cancel();
            Err(DataFusionError::Execution("query cancelled".to_owned()))
        } else {
            TrackedReservation::within_grant(Arc::clone(&grant)).sync_exact(limit)
        }
    };
    let chunks = vec![vec![pair; pairs]];
    let result = if partial {
        dedup_partition_values(chunks, &ctx, &mut scratch, |_, v| {
            assert_eq!(v.extra_heap_bytes(), bytes);
            receive()
        })
    } else {
        dedup_partition_counts(chunks, &ctx, &mut scratch, |_, count| {
            assert_eq!(count, 1);
            receive()
        })
    };
    assert!(delivered);
    if cancelled {
        assert!(matches!(result, Err(DataFusionError::Execution(_))));
    } else {
        assert!(matches!(
            result,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
    }
    drop(scratch);
    assert_eq!(grant.charged_bytes(), 0);
    drop(grant);
    assert_eq!(pool.reserved(), 0);
}

/// Siblings cannot spend leaf backing while the destination is deciding.
#[test]
fn global_leaf_credits_survive_refusal_and_cancellation() {
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut arena = ByteArena::new();
    let bytes = 64 * 1024;
    let value = arena.push_bytes(&vec![7; bytes], &hasher).expect("payload");
    let key = Int64GroupKey(None);
    let pair = DistinctPair::new(key, value, pair_hash(key, value, &arena, &hasher));
    for (partial, threads) in [(false, 2), (true, 2), (true, 1)] {
        for cancelled in [false, true] {
            assert_global_leaf_credits_case(
                &arena, &hasher, pair, bytes, partial, threads, cancelled,
            );
        }
    }
}

/// An owner sized for eight winners receives a ninth from an uneven partition.
#[test]
fn uneven_top_k_requires_both_heaps() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let dicts = DictRegistry::for_worker(0);
    let spec = DistinctTopKSpec {
        limit: 16,
        offset: 0,
        order_by: DistinctTopKOrderBy::DistinctCount(0),
        descending: true,
        nulls_first: false,
        key_tie_break: None,
    };
    let limit = 16 * DictBoundedTopKHeap::entry_bytes() + 9 * size_of::<u64>();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
    {
        let mut res = TrackedReservation::new("winners", &pool);
        let mut heap =
            DictBoundedTopKHeap::try_new(spec, &dicts, 8, limit, &mut res, 0).expect("eight slots");
        for n in 0..9 {
            let result = heap.try_offer_all(
                vec![DictMergedGroup {
                    key: DictCodeRef::NULL,
                    distinct_counts: vec![n],
                    distinct_values: vec![],
                    riders: vec![],
                }],
                &mut res,
                0,
                None,
            );
            if n == 8 {
                assert!(matches!(
                    result,
                    Err(DataFusionError::ResourcesExhausted(_))
                ));
            } else {
                result.expect("initial slot");
            }
            assert_eq!(res.reserved(), heap.allocated_bytes());
        }
        assert_eq!((heap.heap.len(), heap.heap.capacity()), (8, 8));
    }
    assert_eq!(pool.reserved(), 0);
}

/// Verifies dictionary grouped leaf growth requires overlap capacity for the
/// existing four-slot vector and its replacement, refusing atomically on OOM.
///
/// # Panics
///
/// Panics if the first leaf fails, the fifth group succeeds or reallocates,
/// prior counts change, or reserved bytes do not settle to zero.
fn assert_dict_grouped_leaf_growth_requires_overlap() {
    let dict_group = |n| DictMergedGroup {
        key: DictCodeRef::NULL,
        distinct_counts: vec![n],
        distinct_values: vec![],
        riders: vec![],
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
        8 * size_of::<DictMergedGroup>() + 5 * size_of::<u64>(),
    ));
    {
        let mut res = TrackedReservation::new("dictionary output", &pool);
        let mut groups = Vec::new();
        extend_dict_groups(&mut groups, (0..4).map(dict_group).collect(), &mut res)
            .expect("first leaf");
        let before = groups.as_ptr();
        assert!(matches!(
            extend_dict_groups(&mut groups, vec![dict_group(4)], &mut res),
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(groups.as_ptr(), before);
        assert_eq!(groups.capacity(), 4);
        assert_eq!(
            groups
                .iter()
                .map(|g| g.distinct_counts[0])
                .collect::<Vec<_>>(),
            [0, 1, 2, 3]
        );
        assert_eq!(pool.reserved(), dict_merged_groups_bytes(&groups));
    }
    assert_eq!(pool.reserved(), 0);
}

/// Verifies standard grouped leaf growth requires overlap capacity for the
/// existing four-slot vector and its replacement, refusing atomically on OOM.
///
/// # Panics
///
/// Panics if the first leaf fails, the fifth group succeeds or grows capacity,
/// prior keys change, or reserved bytes do not settle to zero.
fn assert_standard_grouped_leaf_growth_requires_overlap() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
        9 * size_of::<MergedGroup<Int64GroupKey>>() + 2 * size_of::<TrackedReservation>(),
    ));
    {
        let mut spine = TrackedReservation::new("output growth", &pool);
        let mut retained = GroupReservations::new(&pool);
        let mut groups = Vec::new();
        for range in [0..4, 4..5] {
            let src: Vec<_> = range
                .map(|n| MergedGroup {
                    key: Int64GroupKey(Some(n)),
                    distinct_counts: vec![],
                    distinct_values: vec![],
                    riders: vec![],
                })
                .collect();
            let mut charge = TrackedReservation::new("source", &pool);
            charge
                .sync_exact(merged_groups_bytes(&src))
                .expect("source");
            let first = groups.is_empty();
            let result = extend_admitted_merged_groups(
                &mut groups,
                &mut retained,
                &mut spine,
                src,
                GroupReservations::single(&pool, charge).expect("source directory"),
            );
            if first {
                result.expect("first leaf");
            } else {
                assert!(matches!(
                    result,
                    Err(DataFusionError::ResourcesExhausted(_))
                ));
            }
            assert_eq!(groups.capacity(), 4);
            assert_eq!(
                groups.iter().map(|g| g.key.0).collect::<Vec<_>>(),
                [Some(0), Some(1), Some(2), Some(3)]
            );
        }
    }
    assert_eq!(pool.reserved(), 0);
}

/// A fifth group requires both the four-slot list and its replacement.
#[test]
fn grouped_leaf_growth_requires_overlap() {
    assert_dict_grouped_leaf_growth_requires_overlap();
    assert_standard_grouped_leaf_growth_requires_overlap();
}

/// Exercises ordinary width-one workers with enough keys to populate all eight routes.
#[test]
fn ordinary_partitions_reuse_worker_scratch() {
    use arrow::array::DictionaryArray;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let ids: ArrayRef = Arc::new(Int64Array::from_iter_values(0..2048));
    let strings = StringArray::from_iter_values((0..2048).map(|i| i.to_string()));
    let dictionary: ArrayRef = Arc::new(
        DictionaryArray::<Int32Type>::try_new(
            Int32Array::from_iter_values(0..2048),
            Arc::new(strings),
        )
        .expect("valid codes"),
    );
    for (group, values, full_dict) in [
        (None, Arc::clone(&ids), false),
        (None, Arc::clone(&dictionary), true),
        (Some(Arc::clone(&ids)), Arc::clone(&ids), false),
        (Some(dictionary), ids, false),
    ] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let spec = FusedDistinctSpec {
            group_cols: group
                .as_ref()
                .map(|col| (1, col.data_type().clone()))
                .into_iter()
                .collect(),
            distincts: vec![DistinctColSpec {
                col_idx: 0,
                data_type: values.data_type().clone(),
                val_kind: DistinctValKind::from_data_type(values.data_type()).expect("supported"),
            }],
            riders: vec![],
            output_mode: AggregateOutputMode::Single,
        };
        let grouped = group.is_some();
        let batch = RecordBatch::try_from_iter(
            std::iter::once(("v", values)).chain(group.map(|col| ("g", col))),
        )
        .expect("valid input");
        let mut worker = FusedDistinctAggregator::new_for_worker_with_plan(
            spec.clone(),
            Arc::clone(&pool),
            None,
            0,
            PartitionPlan::with_bits(3),
        );
        if full_dict {
            let labels: Vec<_> = (0..2048).map(|n| n.to_string()).collect();
            let flat =
                tests::make_test_flat_dict(&labels.iter().map(String::as_str).collect::<Vec<_>>());
            worker
                .ingest_global_full_dict(0, &flat, 2048)
                .expect("dictionary ingest");
        } else {
            worker.ingest_batch(&batch).expect("ingest");
        }
        ORDINARY_FOLDS.set(0);
        SCRATCH_BUILDS.set(0);
        let result = merge_workers_to_retained(
            super::MergeParallelConfig::for_test(
                spec.clone(),
                spec.output_mode,
                Arc::clone(&pool),
                1,
            ),
            vec![worker],
        )
        .expect("ordinary fold");
        let counts: Vec<_> = match &result.groups {
            RetainedMergeGroups::Standard(groups) => {
                groups.iter().map(|g| g.distinct_counts[0]).collect()
            }
            RetainedMergeGroups::Dict(groups) => {
                groups.iter().map(|g| g.distinct_counts[0]).collect()
            }
        };
        assert_eq!(counts, if grouped { vec![1; 2048] } else { vec![2048] });
        assert_eq!(ORDINARY_FOLDS.get(), 8, "{spec:?}");
        assert_eq!(SCRATCH_BUILDS.get(), 1, "{spec:?}");
        drop(result);
        assert_eq!(pool.reserved(), 0);
    }
}

/// One presence-only row and a distinct pair can represent disjoint groups.
#[test]
fn direct_presence_and_pair_share_route_zero() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Int64)],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Int64,
            val_kind: DistinctValKind::I64,
        }],
        riders: vec![],
        output_mode: AggregateOutputMode::Single,
    };
    let batch = RecordBatch::try_from_iter([
        ("g", Arc::new(Int64Array::from(vec![0, 143])) as ArrayRef),
        (
            "v",
            Arc::new(Int64Array::from(vec![None, Some(7)])) as ArrayRef,
        ),
    ])
    .expect("input");
    let mut worker = FusedDistinctAggregator::new(spec.clone(), Arc::clone(&pool), None);
    worker.ingest_batch(&batch).expect("presence and pair");
    let out = merge_workers_to_retained(
        super::MergeParallelConfig::for_test(
            spec,
            AggregateOutputMode::Single,
            Arc::clone(&pool),
            1,
        ),
        vec![worker],
    )
    .expect("two groups fit");
    let RetainedMergeGroups::Standard(groups) = &out.groups else {
        panic!("integer groups")
    };
    let mut counts = groups
        .iter()
        .map(|g| {
            let FusedGroupKey::Int64(Some(k)) = g.key else {
                panic!("integer")
            };
            (k, g.distinct_counts[0])
        })
        .collect::<Vec<_>>();
    counts.sort_unstable();
    assert_eq!(counts, [(0, 0), (143, 1)]);
    drop(out);
    assert_eq!(pool.reserved(), 0);
}

/// Neither dictionary representation may allocate its index on a refused tile.
#[test]
fn maximum_dictionary_directories_require_admission() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let plan = PartitionPlan::with_bits(11);
    let pool: Arc<dyn MemoryPool> =
        Arc::new(GreedyMemoryPool::new(2048 * 2 * size_of::<Vec<()>>() - 1));
    let mut res = TrackedReservation::new("directories", &pool);
    let mut budget = IngestBudget::new(&mut res, 0);
    let mut global = GlobalDictStream::new(plan);
    let mut grouped = DictDistinctWorkerStream::<i64>::new(plan);
    assert!(matches!(
        global.prepare_stage(&mut budget),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert!(matches!(
        grouped.prepare_stage(&mut budget),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(global.allocated_bytes(), 0);
    assert_eq!(grouped.allocated_bytes(), 0);
    assert_eq!(pool.reserved(), 0);
}

/// Wide staging refuses before allocation and reuses both buffers across tiles.
#[test]
fn wide_staging_is_admitted_and_reused() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let plan = PartitionPlan::with_bits(11);
    let directories = 2048 * 2 * size_of::<Vec<DistinctPair<(), i64>>>();
    let bytes =
        directories + 2048 * (size_of::<[DistinctPair<(), i64>; DISTINCT_SWWC_BURST]>() + 1);
    for limit in [directories - 1, bytes - 1, bytes] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        {
            let mut res = TrackedReservation::new("stage", &pool);
            let mut budget = IngestBudget::new(&mut res, 0);
            let mut stream = DistinctWorkerStream::<(), i64>::new(plan, true);
            if limit < bytes {
                assert!(matches!(
                    stream.prepare_stage(&mut budget),
                    Err(DataFusionError::ResourcesExhausted(_))
                ));
                assert_eq!(stream.active_parts.capacity(), 0);
                assert_eq!(stream.completed_parts.capacity(), 0);
                assert_eq!(stream.allocated_bytes(), 0);
                assert_eq!(pool.reserved(), 0);
            } else {
                for _ in 0..2 {
                    let stage = DistinctSwwcStage::from_stream(
                        stream.prepare_stage(&mut budget).expect("fits"),
                    );
                    stage.try_flush(&mut stream, &mut budget).expect("flush");
                    assert_eq!(stream.allocated_bytes(), bytes);
                    assert_eq!(pool.reserved(), bytes);
                }
            }
        }
        assert_eq!(pool.reserved(), 0);
    }
}

mod admission_and_scatter;

/// Verifies grouped partial merges retain cumulative string payloads.
#[test]
fn grouped_partial_retains_cumulative_strings() {
    admission_and_scatter::run_grouped_partial_retains_cumulative_strings();
}

/// Verifies scatter rollover admits descriptor overlap and final tail.
#[test]
fn rollover_admits_descriptor_overlap_and_final_tail() {
    admission_and_scatter::run_rollover_admits_descriptor_overlap_and_final_tail();
}

/// Verifies merge worker output admission accounting.
#[test]
fn merge_worker_output_admission() {
    admission_and_scatter::run_merge_worker_output_admission();
}

/// Verifies merge worker abort settles its directory reservation.
#[test]
fn merge_worker_abort_settles_directory() {
    admission_and_scatter::run_merge_worker_abort_settles_directory();
}

/// Verifies maximum-fanout merge queue admission and drain bounds.
#[test]
fn maximum_fanout_merge_queues() {
    admission_and_scatter::run_maximum_fanout_merge_queues();
}

/// Verifies maximum-fanout distinct handoff directory admission.
#[test]
fn maximum_fanout_distinct_handoff() {
    admission_and_scatter::run_maximum_fanout_distinct_handoff();
}

/// Verifies partial global large-string payload admission.
#[test]
fn partial_global_large_string_admission() {
    admission_and_scatter::run_partial_global_large_string_admission();
}

/// Verifies distinct scatter amortizes backing allocations across streams.
#[test]
fn distinct_scatter_amortizes_backing_across_streams() {
    admission_and_scatter::run_distinct_scatter_amortizes_backing_across_streams();
}

/// Verifies wide-fanout progressive scatter slabs ramp geometrically and settle
/// cleanly on drop and OOM.
#[test]
fn progressive_scatter_ramps_geometrically() {
    admission_and_scatter::run_progressive_scatter_ramps_geometrically();
}

/// Verifies reusable dictionary owner merge tables and local batchers span
/// partitions cleanly with exact outputs and zero leaked reservations.
#[test]
fn reusable_dict_owner_table_and_local_counts() {
    admission_and_scatter::run_reusable_dict_owner_table_and_local_counts();
}

/// Verifies `DictMergeTable` replacement-peak admission immediately below and
/// at the group-4,097 reallocation peak with post-growth settlement.
#[test]
fn dict_merge_table_growth_enforces_replacement_peak_and_settles() {
    admission_and_scatter::run_dict_merge_table_growth_enforces_replacement_peak_and_settles();
}

/// Verifies `Partial` dictionary byte-payload transfer avoids transient
/// double-charging under a tight pool strictly below `2 * payload_bytes`.
#[test]
fn partial_dict_payload_transfer_avoids_transient_double_charge() {
    admission_and_scatter::run_partial_dict_payload_transfer_avoids_transient_double_charge();
}

include!("grouped_integer_tests.rs");
