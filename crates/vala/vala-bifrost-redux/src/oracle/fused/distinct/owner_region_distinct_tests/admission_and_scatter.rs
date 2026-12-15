//! Admission, rollover, merge-queue, and scatter-slab tests for owner-region
//! distinct execution.
use super::*;

/// Verifies the single Partial output group contains all four expected byte
/// payloads in the layout matching `dictionary`.
///
/// # Panics
///
/// Panics if the retained output layout or group count disagrees with
/// `dictionary`, or if any expected payload is missing.
fn assert_partial_group_strings_present(
    out: &RetainedMergeOutput,
    dictionary: bool,
    texts: &[String; 4],
) {
    let actual = match &out.groups {
        RetainedMergeGroups::Standard(groups) if !dictionary && groups.len() == 1 => {
            &groups[0].distinct_values[0]
        }
        RetainedMergeGroups::Dict(groups) if dictionary && groups.len() == 1 => {
            &groups[0].distinct_values[0]
        }
        _ => panic!("expected one group in the original layout"),
    };
    assert_eq!(actual.len(), 4);
    for text in texts {
        assert!(
            actual
                .iter()
                .any(|v| matches!(v, DistinctScalar::Bytes(b) if b == text.as_bytes()))
        );
    }
}

/// Runs one Partial cumulative-string retention case for either dictionary or
/// integer grouping under the given merge memory pool limit `bytes`.
///
/// # Panics
///
/// Panics if ingestion fails, an underfunded pool does not return
/// `ResourcesExhausted`, a funded pool drops any expected string, or either
/// memory pool retains bytes after cleanup.
fn assert_grouped_partial_cumulative_strings_case(
    texts: &[String; 4],
    values: &StringArray,
    dict: &RetainedFlatDict,
    dictionary: bool,
    bytes: usize,
) {
    let ingest: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(bytes));
    let spec = FusedDistinctSpec {
        group_cols: vec![(
            0,
            if dictionary {
                DataType::Utf8
            } else {
                DataType::Int64
            },
        )],
        distincts: vec![DistinctColSpec {
            col_idx: 1,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: vec![],
        output_mode: AggregateOutputMode::Partial,
    };
    let mut worker = FusedDistinctAggregator::new_for_worker_with_plan(
        spec.clone(),
        Arc::clone(&ingest),
        None,
        0,
        PartitionPlan::with_bits(3),
    );
    let group = if dictionary {
        TileColumn::DictFlatU32 {
            dict,
            codes: PrimitiveTile {
                values: &[0; 4],
                validity: TileValidity::AllValid,
            },
        }
    } else {
        TileColumn::I64(PrimitiveTile {
            values: &[1; 4],
            validity: TileValidity::AllValid,
        })
    };
    worker
        .ingest_tile(
            4,
            &[
                Some(group),
                Some(TileColumn::Arrow {
                    array: values,
                    offset: 0,
                    mask_offset: 0,
                    ancestor_mask: None,
                }),
            ],
        )
        .expect("ingest");
    let result = merge_workers_to_retained(
        super::super::MergeParallelConfig::for_test(
            spec,
            AggregateOutputMode::Partial,
            Arc::clone(&pool),
            1,
        ),
        vec![worker],
    );
    if bytes < 4 * 102_400 {
        assert!(matches!(
            result,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
    } else {
        let out = result.expect("four retained strings fit");
        assert_partial_group_strings_present(&out, dictionary, texts);
    }
    assert_eq!(pool.reserved(), 0);
    assert_eq!(ingest.reserved(), 0);
}

/// A single Partial group retains all four strings across leaf boundaries.
pub(super) fn run_grouped_partial_retains_cumulative_strings() {
    let texts = ["a", "b", "c", "d"].map(|v| v.repeat(102_400));
    let values = StringArray::from_iter_values(&texts);
    let dict = tests::make_test_flat_dict(&["one"]);
    for dictionary in [false, true] {
        for bytes in [64 << 20, 384 << 10] {
            assert_grouped_partial_cumulative_strings_case(
                &texts, &values, &dict, dictionary, bytes,
            );
        }
    }
}

/// The fifth block needs a larger list while the first four remain live.
pub(super) fn run_rollover_admits_descriptor_overlap_and_final_tail() {
    let peak = 5 * size_of::<u64>() + 12 * size_of::<Vec<u64>>();
    for limit in [peak - 1, peak] {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        {
            let mut charge = TrackedReservation::new("rollover", &pool);
            let mut budget = IngestBudget::new(&mut charge, 0);
            let mut active = Vec::new();
            let mut blocks = Vec::new();
            for n in 0..4u64 {
                append_scatter_burst(&mut active, &mut blocks, 1, &[n], Some(&mut budget))
                    .expect("initial list");
            }
            let result = append_scatter_burst(&mut active, &mut blocks, 1, &[4], Some(&mut budget));
            if limit < peak {
                assert!(matches!(
                    result,
                    Err(DataFusionError::ResourcesExhausted(_))
                ));
                assert_eq!(active, [3]);
                assert_eq!(blocks.len(), 3);
            } else {
                result.expect("replacement fits");
                let capacity = blocks.capacity();
                blocks.push(active);
                assert_eq!(blocks.capacity(), capacity);
                assert_eq!(
                    blocks.into_iter().flatten().collect::<Vec<_>>(),
                    [0, 1, 2, 3, 4]
                );
            }
        }
        assert_eq!(pool.reserved(), 0);
    }
}

/// Simultaneously live work, output and scoped join directories.
fn worker_schedule_bytes(width: usize) -> usize {
    let handles = if width > 1 {
        size_of::<std::thread::ScopedJoinHandle<'_, DataFusionResult<usize>>>()
    } else {
        0
    };
    width * (size_of::<u8>() + size_of::<usize>() + handles)
}

/// Output slots must fit alongside the queue before any worker starts.
pub(super) fn run_merge_worker_output_admission() {
    for width in [1, 2] {
        let bytes = worker_schedule_bytes(width);
        for limit in [bytes - 1, bytes] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
            let mut queue = MergeQueue::new(&pool, width).expect("queue");
            queue.items.resize(width, 0_u8);
            let result = run_bounded_merge_workers_sync(queue, width, None, "output", |_, _| {
                assert_eq!(pool.reserved(), bytes);
                Ok(1_usize)
            });
            if limit == bytes {
                let outputs = result.expect("exact fit");
                assert_eq!(pool.reserved(), width * size_of::<usize>());
                assert_eq!(outputs.items.len(), width);
            } else {
                assert!(matches!(
                    result,
                    Err(DataFusionError::ResourcesExhausted(_))
                ));
            }
            assert_eq!(pool.reserved(), 0);
        }
    }
}

/// A sibling cancellation cannot hide the worker failure during join.
pub(super) fn run_merge_worker_abort_settles_directory() {
    for width in [1, 2] {
        for failure in [false, true] {
            let pool: Arc<dyn MemoryPool> =
                Arc::new(GreedyMemoryPool::new(worker_schedule_bytes(width)));
            let mut queue = MergeQueue::new(&pool, width).expect("queue");
            queue.items.resize(width, 0_u8);
            let parent = CancellationToken::new();
            let result = run_bounded_merge_workers_sync(
                queue,
                width,
                Some(&parent),
                "abort",
                |items, _| -> DataFusionResult<usize> {
                    let mut work = items.lock().expect("queue");
                    work.next();
                    parent.cancel();
                    if failure && work.len() == 0 {
                        Err(DataFusionError::ResourcesExhausted("worker".into()))
                    } else {
                        Err(DataFusionError::Execution("query cancelled".into()))
                    }
                },
            );
            if failure {
                assert!(matches!(
                    result,
                    Err(DataFusionError::ResourcesExhausted(_))
                ));
            } else {
                assert!(matches!(result, Err(ref err) if is_internal_cancel_error(err)));
            }
            assert_eq!(pool.reserved(), 0);
        }
    }
}

/// Verifies a tight memory pool refuses both upfront 2,048-slot allocation and
/// doubling past 1,024 pushed items while keeping prior state and accounting
/// intact.
///
/// # Panics
///
/// Panics if tight admission succeeds, partial growth fails, reservation bytes
/// mismatch, or the pool retains bytes on drop.
fn assert_merge_queue_tight_growth_bounds<T: Send>(make: &impl Fn(i64) -> T) {
    let bytes = 2048 * size_of::<T>();
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(bytes - 1));
    assert!(matches!(
        MergeQueue::<T>::new(&tight, 2048),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(tight.reserved(), 0);
    let mut growing = MergeQueue::new(&tight, 0).expect("empty queue");
    for p in 0..1024 {
        growing.push(make(p)).expect("first half fits");
    }
    assert!(matches!(
        growing.push(make(1024)),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(growing.items.len(), 1024);
    assert_eq!(tight.reserved(), bytes / 2);
    drop(growing);
    assert_eq!(tight.reserved(), 0);
}

/// Verifies a full 2,048-route [`MergeQueue`] remains charged while workers
/// pull and settles to zero reserved bytes on both normal drain and
/// cancellation.
///
/// # Panics
///
/// Panics if exact-fit construction or push fails, reservation accounting
/// disagrees during dispatch, drain/cancel outcomes mismatch, or the pool
/// retains bytes after exit.
fn assert_merge_queue_full_drain_and_cancel<T: Send>(make: &impl Fn(i64) -> T) {
    let base_bytes = 2048 * size_of::<T>();
    for cancel in [false, true] {
        let bytes = base_bytes + size_of::<usize>();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(bytes));
        let mut queue = MergeQueue::new(&pool, 2048).expect("exact fit");
        for p in 0..2048 {
            queue.push(make(p)).expect("populated route");
        }
        let parent = CancellationToken::new();
        let result = run_bounded_merge_workers_sync(
            queue,
            1,
            Some(&parent),
            "full queue",
            |items, token| {
                assert_eq!(pool.reserved(), bytes);
                let mut items = items.lock().expect("queue");
                assert_eq!(items.len(), 2048);
                if cancel {
                    parent.cancel();
                    assert!(token.is_cancelled());
                    return Err(DataFusionError::Execution("query cancelled".into()));
                }
                Ok(items.by_ref().count())
            },
        );
        if cancel {
            assert!(matches!(result, Err(DataFusionError::Execution(_))));
        } else {
            assert_eq!(result.expect("drained").items, [2048]);
        }
        assert_eq!(pool.reserved(), 0);
    }
}

/// A full queue must fit before dispatch and remain charged while workers pull.
pub(super) fn run_maximum_fanout_merge_queues() {
    let make_global = |val| {
        GlobalDistinctWorkItem::Standard(
            0,
            DistinctPartitionChunks::I64(vec![vec![DistinctPair {
                key: (),
                val,
                pair_hash: val.cast_unsigned(),
            }]]),
        )
    };
    let make_grouped = |val| {
        (
            Vec::<RiderChunk<Int64GroupKey>>::new(),
            vec![(
                0,
                DistinctPartitionChunks::I64(vec![vec![DistinctPair {
                    key: Int64GroupKey(Some(val)),
                    val,
                    pair_hash: val.cast_unsigned(),
                }]]),
            )],
        )
    };
    assert_merge_queue_tight_growth_bounds(&make_global);
    assert_merge_queue_full_drain_and_cancel(&make_global);
    assert_merge_queue_tight_growth_bounds(&make_grouped);
    assert_merge_queue_full_drain_and_cancel(&make_grouped);
}

/// Populated worker directories coexist with both global merge indexes.
pub(super) fn run_maximum_fanout_distinct_handoff() {
    let n = 2048;
    let directories = n
        * (2 * size_of::<Vec<()>>()
            + size_of::<Option<DistinctPartitionChunks<()>>>()
            + size_of::<Vec<Vec<GlobalDictEntry>>>());
    for limit in [directories - 1, 16 << 20] {
        let ingest: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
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
        let mut worker = FusedDistinctAggregator::new_for_worker_with_plan(
            spec.clone(),
            Arc::clone(&ingest),
            None,
            0,
            PartitionPlan::with_bits(11),
        );
        worker
            .ingest_tile(
                3,
                &[Some(TileColumn::I64(PrimitiveTile {
                    values: &[1, 2, 1],
                    validity: TileValidity::AllValid,
                }))],
            )
            .expect("populate");
        let result = merge_workers_to_retained(
            super::super::MergeParallelConfig::for_test(
                spec,
                AggregateOutputMode::Single,
                Arc::clone(&pool),
                1,
            ),
            vec![worker],
        );
        if limit < directories {
            assert!(matches!(
                result,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
        } else {
            let output = result.expect("handoff");
            let RetainedMergeGroups::Standard(groups) = &output.groups else {
                panic!("global group")
            };
            assert_eq!(groups[0].distinct_counts, [2]);
        }
        assert_eq!(pool.reserved(), 0);
        assert_eq!(ingest.reserved(), 0);
    }
}

/// Builds a skewed global or single-group large UTF-8 batch for testing
/// independent ingest and merge admission.
///
/// # Panics
///
/// Panics if constructing the Arrow [`RecordBatch`] fails.
fn build_partial_large_string_batch(
    plan: PartitionPlan,
    hasher: &LocalByteHasher,
    grouped: bool,
) -> (String, usize, RecordBatch) {
    let text = "x".repeat(if grouped { 100 << 10 } else { 1 << 20 });
    let mut values = vec![text.clone()];
    if !grouped {
        let singleton = plan.partition_for_hash(hasher.hash_bytes(text.as_bytes()));
        let mut remaining = [1usize; 8];
        remaining[singleton] = 0;
        remaining[(singleton + 1) % 8] = 2048;
        for n in 0.. {
            let short = n.to_string();
            let route = plan.partition_for_hash(hasher.hash_bytes(short.as_bytes()));
            if remaining[route] > 0 {
                values.push(short);
                remaining[route] -= 1;
                if remaining == [0; 8] {
                    break;
                }
            }
        }
    }
    let count = values.len();
    let mut cols = vec![(
        "v",
        Arc::new(StringArray::from_iter_values(&values)) as ArrayRef,
    )];
    if grouped {
        cols.push(("g", Arc::new(Int64Array::from(vec![143]))));
    }
    let batch = RecordBatch::try_from_iter(cols).expect("plain UTF-8");
    (text, count, batch)
}

/// Runs one large-string Partial admission case with separate ingest and merge
/// pools, verifying either `ResourcesExhausted` refusal or intact value
/// retention and zero leaked reservations.
///
/// # Panics
///
/// Panics if ingest fails, underfunded merge does not return
/// `ResourcesExhausted`, funded merge drops the large string or mismatches
/// `expected_count`, or either memory pool retains bytes.
fn assert_partial_large_string_case(
    plan: PartitionPlan,
    batch: &RecordBatch,
    text: &str,
    expected_count: usize,
    grouped: bool,
    bytes: usize,
) {
    let ingest: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(bytes));
    let spec = FusedDistinctSpec {
        group_cols: grouped
            .then_some((1, DataType::Int64))
            .into_iter()
            .collect(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: vec![],
        output_mode: AggregateOutputMode::Partial,
    };
    let mut worker = FusedDistinctAggregator::new_for_worker_with_plan(
        spec.clone(),
        Arc::clone(&ingest),
        None,
        0,
        plan,
    );
    worker
        .ingest_batch(batch)
        .expect("ingestion must succeed independently");
    let result = merge_workers_to_retained(
        super::super::MergeParallelConfig::for_test(
            spec,
            AggregateOutputMode::Partial,
            Arc::clone(&pool),
            8,
        ),
        vec![worker],
    );
    if bytes < text.len() {
        assert!(matches!(
            result,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
    } else {
        let out = result.expect("large value fits");
        let RetainedMergeGroups::Standard(groups) = &out.groups else {
            panic!("ordinary groups")
        };
        assert_eq!(groups.len(), 1);
        let actual = &groups[0].distinct_values[0];
        assert_eq!(actual.len(), expected_count);
        assert!(
            actual
                .iter()
                .any(|v| matches!(v, DistinctScalar::Bytes(b) if b == text.as_bytes()))
        );
    }
    assert_eq!(pool.reserved(), 0);
    assert_eq!(ingest.reserved(), 0);
}

/// Separate ingestion from merge admission for skewed and grouped byte streams.
pub(super) fn run_partial_global_large_string_admission() {
    let plan = PartitionPlan::with_bits(3);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    for grouped in [false, true] {
        let (text, expected_count, batch) =
            build_partial_large_string_batch(plan, &hasher, grouped);
        for bytes in [64 << 20, 64 << 10] {
            assert_partial_large_string_case(plan, &batch, &text, expected_count, grouped, bytes);
        }
    }
}

/// Asserts that 65 blocks of `Rec` scattered into partition 0 produced 9 slabs
/// with 9 allocations, zero reallocations, exact payload bytes, and tracked
/// pre-finish capacity.
///
/// # Panics
///
/// Panics if scattered record counts, slab count, allocation/reallocation
/// counts, allocated bytes, or tracked stream capacity disagree.
fn assert_scatter_slab_metrics<Rec>(
    p0: &[Vec<Rec>],
    p0_cap: usize,
    n: usize,
    physical_writes: usize,
    alloc_stats: crate::oracle::fused::test_support::AllocStats,
    stream_alloc_before_finish: usize,
) {
    let payload_slabs = p0.len();
    let scattered: usize = p0.iter().map(Vec::len).sum();
    assert_eq!(scattered, n);
    assert_eq!(physical_writes, n);
    assert_eq!(payload_slabs, 9);
    assert_eq!(alloc_stats.total_calls(), 9);
    assert_eq!(alloc_stats.realloc_calls, 0);
    assert_eq!(
        alloc_stats.allocated_bytes + alloc_stats.reallocated_bytes,
        n * size_of::<Rec>()
    );
    let expected_cap_bytes: usize = p0
        .iter()
        .map(|v| v.capacity() * size_of::<Rec>())
        .sum::<usize>()
        + p0_cap * size_of::<Vec<Rec>>();
    assert!(stream_alloc_before_finish >= expected_cap_bytes);
}

/// Verifies `DistinctWorkerStream<Int64GroupKey, i64>` amortizes continuing
/// slabs through `DistinctSwwcStage::try_push` with zero allocations on finish.
///
/// # Panics
///
/// Panics if staging/push/flush fails, slab allocation metrics disagree,
/// scattered values are out of order, or the pool retains bytes.
fn assert_typed_distinct_scatter_amortizes_slabs(plan: PartitionPlan) {
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    type Rec = DistinctPair<Int64GroupKey, i64>;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let b = plan.block_records(size_of::<Rec>());
    let n = 65 * b;
    let block_bytes = b * size_of::<Rec>();
    let mut res = TrackedReservation::new("scatter_typed", &pool);
    let mut stream = DistinctWorkerStream::<Int64GroupKey, i64>::new(plan, false);
    let arena = ByteArena::for_worker(0);
    let accounted = stream.allocated_bytes();
    let mut budget = IngestBudget::new(&mut res, accounted);
    let mut stage =
        DistinctSwwcStage::from_stream(stream.prepare_stage(&mut budget).expect("stage"));
    // Reusable 8-block headroom plus dedup front and descriptor room.
    budget
        .reservation
        .try_grow_to(budget.accounted + (n + 16 * b) * size_of::<Rec>() + (8 << 20))
        .expect("headroom");

    reset_thread_scatter_metrics();
    for i in 0..n {
        let v = i64::try_from(i).expect("i64");
        stage
            .try_push(
                (Int64GroupKey(Some(0)), 0),
                (v, mix_u64(v.cast_unsigned())),
                &arena,
                &mut stream,
                &mut budget,
            )
            .expect("push typed");
    }
    stage
        .try_flush(&mut stream, &mut budget)
        .expect("flush typed");
    stream
        .drain_dedup_front(&arena, &mut budget)
        .expect("drain typed dedup front");
    let (physical_writes, alloc_stats) = snapshot_thread_scatter_metrics();
    let stream_alloc_before_finish = stream.allocated_bytes();
    let (parts, finish_stats) = count_thread_allocation_stats(|| stream.finish());
    assert_eq!(finish_stats.total_calls(), 0);

    let p0 = &parts[0];
    assert_scatter_slab_metrics(
        p0,
        p0.capacity(),
        n,
        physical_writes,
        alloc_stats,
        stream_alloc_before_finish,
    );
    let mut flat: Vec<i64> = p0
        .iter()
        .flat_map(|blk| blk.iter().map(|r| r.val))
        .collect();
    flat.sort_unstable();
    assert_eq!(flat.len(), n);
    for (idx, &v) in flat.iter().enumerate() {
        assert_eq!(v, i64::try_from(idx).expect("i64"));
    }
    drop(parts);
    drop(res);
    assert_eq!(pool.reserved(), 0);
    assert_eq!(block_bytes, b * size_of::<Rec>());
}

/// Verifies `DictDistinctWorkerStream<i64>` amortizes continuing slabs through
/// `DictDistinctSwwcStage::try_push` with zero allocations on finish.
///
/// # Panics
///
/// Panics if dictionary registration or scatter fails, slab allocation metrics
/// disagree, scattered values are out of order, or the pool retains bytes.
fn assert_dict_distinct_scatter_amortizes_slabs(plan: PartitionPlan) {
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    type Rec = DictDistinctPair<i64>;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let b = plan.block_records(size_of::<Rec>());
    let n = 65 * b;
    let mut res = TrackedReservation::new("scatter_dict", &pool);
    let mut stream = DictDistinctWorkerStream::<i64>::new(plan);
    let arena = ByteArena::for_worker(0);
    let mut dicts = DictRegistry::for_worker(0);
    let accounted = stream.allocated_bytes();
    let mut budget = IngestBudget::new(&mut res, accounted);
    let owned_id = dicts.register_owned_bytes_dict(&mut budget).expect("dict");
    let gk = dicts
        .try_register_owned_bytes(owned_id, b"group-0", &mut budget)
        .expect("key");
    let mut stage =
        DictDistinctSwwcStage::from_stream(stream.prepare_stage(&mut budget).expect("stage"));
    budget
        .reservation
        .try_grow_to(budget.accounted + (n + 16 * b) * size_of::<Rec>() + (8 << 20))
        .expect("headroom");

    reset_thread_scatter_metrics();
    for i in 0..n {
        let v = i64::try_from(i).expect("i64");
        stage
            .try_push(
                (gk, 0),
                (v, mix_u64(v.cast_unsigned())),
                &arena,
                &dicts,
                &mut stream,
                &mut budget,
            )
            .expect("push dict");
    }
    stage
        .try_flush(&mut stream, &mut budget)
        .expect("flush dict");
    stream
        .drain_dedup_front(&arena, &mut budget)
        .expect("drain dict dedup front");
    let (physical_writes, alloc_stats) = snapshot_thread_scatter_metrics();
    let stream_alloc_before_finish = stream.allocated_bytes();
    let (parts, finish_stats) = count_thread_allocation_stats(|| stream.finish());
    assert_eq!(finish_stats.total_calls(), 0);

    let p0 = &parts[0];
    assert_scatter_slab_metrics(
        p0,
        p0.capacity(),
        n,
        physical_writes,
        alloc_stats,
        stream_alloc_before_finish,
    );
    let mut flat: Vec<i64> = p0
        .iter()
        .flat_map(|blk| blk.iter().map(|r| r.val))
        .collect();
    flat.sort_unstable();
    assert_eq!(flat.len(), n);
    for (idx, &v) in flat.iter().enumerate() {
        assert_eq!(v, i64::try_from(idx).expect("i64"));
    }
    drop(parts);
    drop(dicts);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies `GlobalDictStream` amortizes continuing slabs through
/// `GlobalDictSwwcStage::try_push` with zero allocations on finish.
///
/// # Panics
///
/// Panics if dictionary registration or scatter fails, slab allocation metrics
/// disagree, scattered dictionary codes are out of order, or the pool retains
/// bytes.
fn assert_global_dict_scatter_amortizes_slabs(plan: PartitionPlan) {
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    type Rec = GlobalDictEntry;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let b = plan.block_records(size_of::<Rec>());
    let n = 65 * b;
    let mut res = TrackedReservation::new("scatter_global_dict", &pool);
    let mut stream = GlobalDictStream::new(plan);
    let mut dicts = DictRegistry::for_worker(0);
    let accounted = stream.allocated_bytes();
    let mut budget = IngestBudget::new(&mut res, accounted);
    let owned_id = dicts.register_owned_bytes_dict(&mut budget).expect("dict");
    let mut stage =
        GlobalDictSwwcStage::from_stream(stream.prepare_stage(&mut budget).expect("stage"));
    budget
        .reservation
        .try_grow_to(budget.accounted + (n + 16 * b) * size_of::<Rec>() + (16 << 20))
        .expect("headroom");
    let mut code_refs = Vec::with_capacity(n);
    for i in 0..n {
        let bytes = (i as u64).to_le_bytes();
        let cr = dicts
            .try_register_owned_bytes(owned_id, &bytes, &mut budget)
            .expect("owned dict entry");
        code_refs.push(cr);
    }

    reset_thread_scatter_metrics();
    for (i, &code_ref) in code_refs.iter().enumerate() {
        let entry = GlobalDictEntry {
            val_hash: ((i as u64) + 1) << 3,
            code_ref,
        };
        stage
            .try_push(entry, &dicts, &mut stream, &mut budget)
            .expect("push global dict");
    }
    stage
        .try_flush(&mut stream, &mut budget)
        .expect("flush global dict");
    let (physical_writes, alloc_stats) = snapshot_thread_scatter_metrics();
    let stream_alloc_before_finish = stream.allocated_bytes();
    let ((parts, _owner_runs), finish_stats) = count_thread_allocation_stats(|| stream.finish());
    assert_eq!(finish_stats.total_calls(), 0);

    let p0 = &parts[0];
    assert_scatter_slab_metrics(
        p0,
        p0.capacity(),
        n,
        physical_writes,
        alloc_stats,
        stream_alloc_before_finish,
    );
    let flat: Vec<u32> = p0
        .iter()
        .flat_map(|blk| blk.iter().map(|r| r.code_ref.code))
        .collect();
    assert_eq!(flat.len(), n);
    for (idx, &code) in flat.iter().enumerate() {
        assert_eq!(code, u32::try_from(idx).expect("u32"));
    }
    drop(parts);
    drop(dicts);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies an oversized burst of `17 * B` records splits into `[B, 8*B, 8*B]`
/// with no wasted archived capacity.
///
/// # Panics
///
/// Panics if the burst append fails, block lengths/capacities disagree, or the
/// pool retains bytes.
fn assert_oversized_scatter_append_slab_layout(plan: PartitionPlan) {
    type Rec = u64;
    let b = plan.block_records(size_of::<Rec>());
    let burst: Vec<Rec> = (0..(17 * b) as u64).collect();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut res = TrackedReservation::new("oversized", &pool);
    let accounted = 0usize;
    let mut budget = IngestBudget::new(&mut res, accounted);
    let mut active: Vec<Rec> = Vec::new();
    let mut completed: Vec<Vec<Rec>> = Vec::new();
    append_scatter_burst(&mut active, &mut completed, b, &burst, Some(&mut budget))
        .expect("oversized append");
    assert_eq!(completed.len(), 2);
    assert_eq!(completed[0].capacity(), b);
    assert_eq!(completed[0].len(), b);
    assert_eq!(completed[1].capacity(), 8 * b);
    assert_eq!(completed[1].len(), 8 * b);
    assert_eq!(active.capacity(), 8 * b);
    assert_eq!(active.len(), 8 * b);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies an exact one-block pool admits a single-record append without
/// speculatively allocating extra blocks.
///
/// # Panics
///
/// Panics if the exact-fit append fails, allocated capacity exceeds `b`, or the
/// pool retains bytes.
fn assert_exact_one_block_scatter_pool(plan: PartitionPlan) {
    type Rec = u64;
    let b = plan.block_records(size_of::<Rec>());
    let block_bytes = b * size_of::<Rec>();
    let mut active: Vec<Rec> = Vec::new();
    let mut completed: Vec<Vec<Rec>> = Vec::new();
    let desc_peak = vec_realloc_peak_bytes_for(&completed, 1);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(block_bytes + desc_peak));
    let mut res = TrackedReservation::new("exact_one_block", &pool);
    let accounted = 0usize;
    let mut budget = IngestBudget::new(&mut res, accounted);
    append_scatter_burst(&mut active, &mut completed, b, &[42], Some(&mut budget))
        .expect("exact 1 block fits");
    assert_eq!(active.capacity(), b);
    assert_eq!(active.len(), 1);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies a one-byte-short replacement peak returns `ResourcesExhausted`
/// without mutating `active` or `completed` or leaking reservations.
///
/// # Panics
///
/// Panics if the underfunded append succeeds, returns an error other than
/// `ResourcesExhausted`, mutates `active`/`completed`, or retains bytes.
fn assert_short_peak_scatter_refusal_is_atomic(plan: PartitionPlan) {
    type Rec = u64;
    let b = plan.block_records(size_of::<Rec>());
    let block_bytes = b * size_of::<Rec>();
    let mut active: Vec<Rec> = Vec::with_capacity(b);
    active.extend(0..(b as u64 - 2));
    let mut completed: Vec<Vec<Rec>> = Vec::new();
    let desc_peak = vec_realloc_peak_bytes_for(&completed, 2);
    let needed_peak = block_bytes + desc_peak;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(needed_peak - 1));
    let mut res = TrackedReservation::new("short_peak", &pool);
    let accounted = 0usize;
    let mut budget = IngestBudget::new(&mut res, accounted);
    let before_active = active.clone();
    let err = append_scatter_burst(
        &mut active,
        &mut completed,
        b,
        &[999, 1000, 1001, 1002],
        Some(&mut budget),
    )
    .expect_err("1-byte-short peak must refuse");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(active, before_active);
    assert!(completed.is_empty());
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies typed compact owner-fold scratch capacity estimates match actual
/// initialized bytes, perform zero growth on bounded inserts, and reject the
/// `(n + 1)`-th entry atomically with `BoundedPairInsert::Overflow`.
///
/// # Panics
///
/// Panics if capacity estimates disagree, bounded inserts grow or fail, the
/// overflow entry mutates state, or the pool retains bytes.
fn assert_typed_owner_dedup_scratch_bounds() {
    let arena = ByteArena::for_worker(0);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    for n in [1_usize, 14, 15, 28, 29, 56, 57, 112, 113] {
        let est = DistinctDedupScratch::<Int64GroupKey, i64>::estimate_capacity_bytes(n);
        let mut scratch = DistinctDedupScratch::<Int64GroupKey, i64>::with_capacity(n);
        assert_eq!(
            scratch.allocated_bytes(),
            est,
            "estimate must equal actual initialized bytes for n={n}"
        );
        let mut tracked = TrackedReservation::new("typed_owner_cap", &pool);
        tracked.sync_exact(est).expect("sync");
        for i in 0..n {
            let v = i64::try_from(i).expect("i64");
            let pair = DistinctPair::new(Int64GroupKey(Some(v)), v, mix_u64(v.cast_unsigned()));
            let res = scratch
                .try_insert_pair_bounded(pair, n, &arena, &mut tracked, 0)
                .expect("bounded insert");
            assert!(matches!(res, BoundedPairInsert::Inserted));
        }
        assert_eq!(
            scratch.allocated_bytes(),
            est,
            "bounded insert of n={n} pairs must perform zero growth"
        );
        assert_eq!(scratch.seen.len(), n);
        let overflow_pair =
            DistinctPair::new(Int64GroupKey(Some(i64::MAX)), i64::MAX, mix_u64(u64::MAX));
        let ov = scratch
            .try_insert_pair_bounded(overflow_pair, n, &arena, &mut tracked, 0)
            .expect("overflow check");
        assert!(matches!(ov, BoundedPairInsert::Overflow));
        assert_eq!(scratch.seen.len(), n);
        assert_eq!(scratch.allocated_bytes(), est);
        drop(tracked);
        assert_eq!(pool.reserved(), 0);
    }
}

/// Proves all three DISTINCT scatter streams amortize continuing backing
/// allocations into 8-block slabs through the single shared `append_scatter_burst`
/// owner, handles oversized bursts without wasting archived slabs, preserves
/// refusal atomicity, and matches typed compact owner-fold capacity bounds.
pub(super) fn run_distinct_scatter_amortizes_backing_across_streams() {
    use crate::oracle::fused::test_support::count_thread_allocation_stats;

    let (_, control) = count_thread_allocation_stats(|| std::hint::black_box(vec![0_u8; 4096]));
    assert!(control.total_calls() >= 1);
    assert!(control.allocated_bytes >= 4096);

    let plan = PartitionPlan::with_bits(3);
    assert_typed_distinct_scatter_amortizes_slabs(plan);
    assert_dict_distinct_scatter_amortizes_slabs(plan);
    assert_global_dict_scatter_amortizes_slabs(plan);
    assert_oversized_scatter_append_slab_layout(plan);
    assert_exact_one_block_scatter_pool(plan);
    assert_short_peak_scatter_refusal_is_atomic(plan);
    assert_typed_owner_dedup_scratch_bounds();
}

/// Verifies wide-fanout progressive scatter slabs start compact (`4 KiB` for
/// 24-byte pairs), ramp geometrically (`4 -> 8 -> 16 -> 32 -> 64 -> 128 ->
/// 256 KiB`) without jumping straight from 32 KiB to 256 KiB, preserve exact
/// values with zero `finish()` allocations, and settle pool reservations to
/// zero on drop and OOM.
///
/// # Panics
///
/// Panics if progressive opening capacities, geometric ramp progression, value
/// preservation, or pool settlement invariants are violated.
pub(super) fn run_progressive_scatter_ramps_geometrically() {
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    type Rec = DistinctPair<Int32GroupKey, i64>;
    let plan = PartitionPlan::with_bits(7); // 128 > 64 partitions -> progressive ramp
    let full = plan.block_records(size_of::<Rec>()); // 1,365 (32 KiB)
    let init = (4 << 10) / size_of::<Rec>(); // 170 (4 KiB)
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let arena = ByteArena::for_worker(0);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let gk = Int32GroupKey(Some(42));
    let gh = gk.hash_key(&arena, &hasher);
    let target_part = plan.partition_for_hash(gh);

    let run_once = |n: usize| -> Vec<Vec<Rec>> {
        let mut res = TrackedReservation::new("prog_scatter", &pool);
        let mut stream = DistinctWorkerStream::<Int32GroupKey, i64>::new(plan, false);
        let accounted = stream.allocated_bytes();
        let mut budget = IngestBudget::new(&mut res, accounted);
        let mut stage =
            DistinctSwwcStage::from_stream(stream.prepare_stage(&mut budget).expect("stage"));
        budget
            .reservation
            .try_grow_to(budget.accounted + (8 << 20))
            .expect("headroom");
        for i in 0..n {
            let v = i64::try_from(i).expect("i64");
            stage
                .try_push(
                    (gk, gh),
                    (v, mix_u64(v.cast_unsigned())),
                    &arena,
                    &mut stream,
                    &mut budget,
                )
                .expect("push");
        }
        stage.try_flush(&mut stream, &mut budget).expect("flush");
        stream
            .drain_dedup_front(&arena, &mut budget)
            .expect("drain prog dedup front");
        let (mut parts, finish_stats) = count_thread_allocation_stats(|| stream.finish());
        assert_eq!(finish_stats.total_calls(), 0);
        let blocks = std::mem::take(&mut parts[target_part]);
        drop(parts);
        drop(res);
        assert_eq!(pool.reserved(), 0);
        blocks
    };

    // 1. Sparse partition (100 pairs): stays at one 4 KiB block (not 32 KiB).
    let sparse = run_once(100);
    assert_eq!(sparse.len(), 1);
    assert_eq!(sparse[0].capacity(), init);
    assert_eq!(sparse[0].len(), 100);

    // 2. Medium partition (2,600 pairs): ramps 170 -> 340 -> 680 -> 1360 -> 1365
    //    without jumping to an 8-block (256 KiB) slab.
    let medium = run_once(2_600);
    let caps: Vec<usize> = medium.iter().map(Vec::capacity).collect();
    assert_eq!(caps, vec![init, init * 2, init * 4, init * 8, full]);
    let mut flat: Vec<i64> = medium
        .iter()
        .flat_map(|b| b.iter().map(|r| r.val))
        .collect();
    flat.sort_unstable();
    assert_eq!(flat.len(), 2_600);
    for (idx, &v) in flat.iter().enumerate() {
        assert_eq!(v, i64::try_from(idx).expect("i64"));
    }

    // 3. Hot skewed partition: ramps past full into 2*full -> 4*full -> 8*full.
    let hot = run_once(init * 15 + full * 16);
    assert!(
        hot.iter().any(|b| b.capacity() == full * 2)
            && hot.iter().any(|b| b.capacity() == full * 4)
            && hot.iter().any(|b| b.capacity() == full * 8),
        "hot partition must ramp through 2x, 4x, and 8x slabs; got {:?}",
        hot.iter().map(Vec::capacity).collect::<Vec<_>>()
    );

    // 4. Tight OOM refusal must settle pool to 0.
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4_096));
    let mut res = TrackedReservation::new("tiny_prog", &tiny_pool);
    let mut stream = DistinctWorkerStream::<Int32GroupKey, i64>::new(plan, false);
    let accounted = stream.allocated_bytes();
    let mut budget = IngestBudget::new(&mut res, accounted);
    let err = stream.prepare_stage(&mut budget);
    assert!(matches!(err, Err(DataFusionError::ResourcesExhausted(_))));
    drop(res);
    assert_eq!(tiny_pool.reserved(), 0);
}

/// Verifies one admitted [`DictMergeTable`] and reusable
/// [`DictLocalGroupCounts`] / [`DictLocalGroupValues`] span multiple
/// dictionary partitions with exact results and zero leaked grant/pool bytes.
///
/// # Panics
///
/// Panics if merged counts/values disagree, cached scratch tables are not
/// retained across partitions, or reservations leak on drop.
pub(super) fn run_reusable_dict_owner_table_and_local_counts() {
    let arena = ByteArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let plan = PartitionPlan::with_bits(4);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let mut dicts = DictRegistry::for_worker(0);
    let mut setup_res = TrackedReservation::new("dict_setup", &pool);
    let mut setup_budget = IngestBudget::new(&mut setup_res, 0);
    let dict_id = dicts
        .register_owned_bytes_dict(&mut setup_budget)
        .expect("dict");
    let mut keys = Vec::new();
    for g in 0..8 {
        let k = dicts
            .try_register_owned_bytes(dict_id, format!("group-{g}").as_bytes(), &mut setup_budget)
            .expect("key");
        keys.push(k);
    }
    drop(setup_res);

    for mode in [AggregateOutputMode::Single, AggregateOutputMode::Partial] {
        let grant = Arc::new(
            MergePhaseGrant::acquire(&pool, "dict_reuse", 1, 0, Some(8 << 20)).expect("grant"),
        );
        let ctx = DictMergeContext {
            rider_kinds: &[],
            num_distincts: 1,
            mode,
            arena: &arena,
            dicts: &dicts,
            hasher: &hasher,
            memory_pool: &pool,
            ingest_res: None,
            cancel: None,
            owner_share: grant.owner_share(),
            phase_grant: Some(&grant),
            diagnostics: None,
        };
        let mut scratch =
            DictFoldScratch::from_sizes([0, 2_000, 0, 0], ctx.owner_share.bytes() / 2);
        for p in 0..3 {
            let mut pairs = Vec::with_capacity(1_000);
            for (gi, &gk) in keys.iter().enumerate() {
                let gh = dicts
                    .try_hash_ref(gk, &hasher, &mut DictComparisonScratch::default())
                    .expect("hash");
                for v in 0_i64..125 {
                    let val = i64::from(p * 1_000) + v + i64::try_from(gi).expect("i64");
                    let ph = combine_pair_hash(gh, mix_u64(val.cast_unsigned()));
                    pairs.push(DictDistinctPair::new(gk, val, ph));
                }
            }
            let mut emitted = Vec::new();
            merge_dict_partition(
                Vec::new(),
                vec![(0, DictDistinctPartitionChunks::I64(vec![pairs]))],
                &ctx,
                plan,
                &mut scratch,
                |groups| {
                    emitted.extend(groups);
                    Ok(())
                },
            )
            .expect("merge dict partition");
            assert_eq!(emitted.len(), keys.len());
            for g in &emitted {
                if mode.is_partial() {
                    assert_eq!(g.distinct_values[0].len(), 125);
                } else {
                    assert_eq!(g.distinct_counts, [125]);
                }
            }
            assert!(scratch.owner_table.is_some());
            if mode.is_partial() {
                assert!(scratch.local_values.is_some());
            } else {
                assert!(scratch.local_counts.is_some());
            }
        }
        assert_eq!(
            scratch.owner_table_control_clears(),
            Some(3),
            "reusable dict table must clear retained control storage once per partition"
        );
        drop(scratch);
        assert_eq!(grant.charged_bytes(), 0);
        drop(grant);
        assert_eq!(pool.reserved(), 0);
    }
}

/// Seeds a single-distinct [`super::DictMergeTable`] at full initial capacity
/// against `pool`.
fn seed_full_lazy_dict_merge_table(
    init_cap: usize,
    vbv: &Arc<crate::storage::CachedDecodedVarBinView>,
    hashes: &[u64],
    pool: &Arc<dyn MemoryPool>,
) -> (
    super::DictRegistry,
    TrackedReservation,
    u32,
    super::DictMergeTable,
    TrackedReservation,
) {
    use super::{DictCodeRef, DictMergeTable, DictRegistry, IngestBudget};

    let mut reg_res = TrackedReservation::new("dict_peak_reg", pool);
    let mut dicts = DictRegistry::for_worker(0);
    let dict_id = {
        let mut budget = IngestBudget::new(&mut reg_res, 0);
        dicts
            .register_cached_vbv(vbv, &mut budget)
            .expect("register dict")
    };
    let mut table = DictMergeTable::with_capacity(init_cap, 0, 1, false);
    let mut tracked = TrackedReservation::new("dict_peak_table", pool);
    tracked
        .sync_exact(table.allocated_bytes())
        .expect("initial table reserve");
    for (i, &h) in hashes.iter().enumerate().take(init_cap) {
        let code = u32::try_from(i).expect("u32");
        let _ = table
            .try_probe_or_insert(
                DictCodeRef::new(dict_id, code),
                h,
                &[],
                &dicts,
                &mut tracked,
                0,
            )
            .expect("seed group fits initial capacity");
    }
    (dicts, reg_res, dict_id, table, tracked)
}

/// Verifies [`super::DictMergeTable::try_probe_or_insert`] pre-admits the full
/// replacement overlap peak (`old + next` buffer bytes) when growing past the
/// 4,096-group lazy floor, refusing immediately below the required peak with
/// zero leak or state mutation, and succeeding at the exact peak before
/// settling back to retained capacity.
///
/// # Panics
///
/// Panics if admission peak, OOM refusal, post-growth settlement, or zero-leak
/// cleanup disagrees with the replacement-peak contract.
pub(super) fn run_dict_merge_table_growth_enforces_replacement_peak_and_settles() {
    use super::DictCodeRef;
    use crate::storage::CachedDecodedVarBinView;
    use vortex::array::arrays::VarBinViewArray;

    const INIT_CAP: usize = 4_096;
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let labels: Vec<String> = (0..=INIT_CAP).map(|i| format!("grp_{i:05}")).collect();
    let hashes: Vec<u64> = labels
        .iter()
        .map(|s| hasher.hash_bytes(s.as_bytes()))
        .collect();
    let vbv = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(labels),
    ));

    let probe_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let (probe_dicts, probe_reg_res, _id, probe_table, probe_tracked) =
        seed_full_lazy_dict_merge_table(INIT_CAP, &vbv, &hashes, &probe_pool);
    let reg_bytes = probe_reg_res.reserved_bytes();
    let alloc_before = probe_table.allocated_bytes();
    let peak_delta = probe_table.next_insert_peak_growth_bytes();
    let net_vec_growth =
        INIT_CAP * (size_of::<DictCodeRef>() + size_of::<u64>() + size_of::<u64>());
    let count_overlap = INIT_CAP * size_of::<u64>();
    assert_eq!(
        peak_delta,
        net_vec_growth + count_overlap,
        "group 4097 peak must include the 32 KiB live count-vector overlap"
    );
    let required_total = reg_bytes + alloc_before + peak_delta;
    drop((probe_table, probe_tracked, probe_dicts, probe_reg_res));
    assert_eq!(probe_pool.reserved(), 0);

    let overflow_code = u32::try_from(INIT_CAP).expect("u32");
    let overflow_hash = hashes[INIT_CAP];

    let short_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(required_total - 1));
    let (short_dicts, short_reg_res, short_dict_id, mut short_table, mut short_tracked) =
        seed_full_lazy_dict_merge_table(INIT_CAP, &vbv, &hashes, &short_pool);
    let err = short_table
        .try_probe_or_insert(
            DictCodeRef::new(short_dict_id, overflow_code),
            overflow_hash,
            &[],
            &short_dicts,
            &mut short_tracked,
            0,
        )
        .expect_err("pool 1 byte below replacement peak must refuse");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(short_table.len(), INIT_CAP);
    assert_eq!(short_table.allocated_bytes(), alloc_before);
    assert_eq!(short_tracked.reserved_bytes(), alloc_before);
    drop((short_table, short_tracked, short_dicts, short_reg_res));
    assert_eq!(short_pool.reserved(), 0);

    let exact_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(required_total));
    let (exact_dicts, exact_reg_res, exact_dict_id, mut exact_table, mut exact_tracked) =
        seed_full_lazy_dict_merge_table(INIT_CAP, &vbv, &hashes, &exact_pool);
    let slot = exact_table
        .try_probe_or_insert(
            DictCodeRef::new(exact_dict_id, overflow_code),
            overflow_hash,
            &[],
            &exact_dicts,
            &mut exact_tracked,
            0,
        )
        .expect("pool at exact replacement peak must succeed");
    assert_eq!(slot, INIT_CAP);
    assert_eq!(exact_table.len(), INIT_CAP + 1);
    assert_eq!(
        exact_tracked.reserved_bytes(),
        exact_table.allocated_bytes()
    );
    assert_eq!(
        exact_tracked.reserved_bytes(),
        alloc_before + net_vec_growth,
        "post-growth reservation must settle back by the freed 32 KiB overlap"
    );
    drop((exact_table, exact_tracked, exact_dicts, exact_reg_res));
    assert_eq!(exact_pool.reserved(), 0);
}

/// Outputs returned by [`run_partial_dict_payload_fold_once`].
type PartialDictFoldOutcome = (
    super::DictMergeTable,
    TrackedReservation,
    super::PairScratch<super::DictDedupScratch<super::ArenaStr>>,
    super::DictRegistry,
    TrackedReservation,
);

/// Runs one `Partial` dictionary byte-payload fold into a fresh
/// [`super::DictMergeTable`] against `pool`.
fn run_partial_dict_payload_fold_once(
    arena: &ByteArena,
    arena_val: super::ArenaStr,
    vbv: &Arc<crate::storage::CachedDecodedVarBinView>,
    hasher: &LocalByteHasher,
    plan: PartitionPlan,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<PartialDictFoldOutcome> {
    use super::{
        ArenaStr, DedupContext, DictCodeRef, DictComparisonScratch, DictDistinctPair,
        DictMergeContext, DictMergeTable, DictRegistry, IngestBudget, PairScratch,
        combine_pair_hash, fold_dict_partition_into_table,
    };

    let mut reg_res = TrackedReservation::new("partial_xfer_reg", pool);
    let mut dicts = DictRegistry::for_worker(0);
    let dict_id = {
        let mut budget = IngestBudget::new(&mut reg_res, 0);
        dicts
            .register_cached_vbv(vbv, &mut budget)
            .expect("register dict")
    };
    let gk = DictCodeRef::new(dict_id, 0);
    let gh = dicts
        .try_hash_ref(gk, hasher, &mut DictComparisonScratch::default())
        .expect("hash group");
    let ph = combine_pair_hash(gh, arena_val.hash_val(arena, hasher));
    let chunks = vec![vec![DictDistinctPair::<ArenaStr>::new(gk, arena_val, ph)]];

    let mut table = DictMergeTable::with_capacity(4, 0, 1, true);
    let mut table_tracked = TrackedReservation::new("partial_xfer_table", pool);
    table_tracked.sync_exact(table.allocated_bytes())?;

    let merge_ctx = DictMergeContext {
        rider_kinds: &[],
        num_distincts: 1,
        mode: AggregateOutputMode::Partial,
        arena,
        dicts: &dicts,
        hasher,
        memory_pool: pool,
        ingest_res: None,
        cancel: None,
        owner_share: OwnerRegionShare::with_budget(4 << 20, 1),
        phase_grant: None,
        diagnostics: None,
    };
    let dedup_ctx = DedupContext {
        arena,
        hasher,
        memory_pool: pool,
        ingest_res: None,
        max_dedup_threads: 1,
        cancel: None,
        partition_plan: plan,
        owner_share: OwnerRegionShare::with_budget(2 << 20, 1),
        phase_grant: None,
        workers_probe: None,
    };
    let mut pair_scratch = PairScratch::new(1, 2 << 20);
    fold_dict_partition_into_table(
        &chunks,
        &mut pair_scratch,
        0,
        &mut table,
        &merge_ctx,
        &dedup_ctx,
        &mut table_tracked,
    )?;
    Ok((table, table_tracked, pair_scratch, dicts, reg_res))
}

/// Verifies `Partial` dictionary distinct folding transfers large byte-payload
/// ownership from [`super::DictLocalGroupValues`] into [`super::DictMergeTable`]
/// without transient double-charging, succeeding under a tight pool strictly
/// below `2 * payload_bytes` and refusing cleanly 1 byte below peak with 0 leak.
///
/// # Panics
///
/// Panics if peak reservation exhibits double-charging, tight-budget transfer
/// fails, drained scalar payload disagrees, or reservations leak on drop.
pub(super) fn run_partial_dict_payload_transfer_avoids_transient_double_charge() {
    use crate::oracle::prepared_scalar_tests::PeakTrackingMemoryPool;
    use crate::storage::CachedDecodedVarBinView;
    use vortex::array::arrays::VarBinViewArray;

    const PAYLOAD_BYTES: usize = 512 * 1024;
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let plan = PartitionPlan::with_bits(4);
    let mut arena = ByteArena::new();
    let payload_str = "x".repeat(PAYLOAD_BYTES);
    let arena_val = arena
        .push_bytes(payload_str.as_bytes(), &hasher)
        .expect("intern 512 KiB payload");
    let vbv = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(["grp_0"]),
    ));

    let tracker = Arc::new(PeakTrackingMemoryPool::new(8 << 20));
    let track_pool: Arc<dyn MemoryPool> = Arc::clone(&tracker) as Arc<dyn MemoryPool>;
    let (mut table, mut table_tracked, pair_scratch, dicts, reg_res) =
        run_partial_dict_payload_fold_once(&arena, arena_val, &vbv, &hasher, plan, &track_pool)
            .expect("generous fold succeeds");
    let peak = tracker.peak_reserved();
    assert!(
        peak < PAYLOAD_BYTES * 2,
        "peak reservation ({peak}) must be strictly below 2x payload ({}) — no transient double-charge",
        PAYLOAD_BYTES * 2
    );
    let drained = table
        .try_drain_groups(&mut table_tracked, None)
        .expect("drain group");
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].distinct_values[0].len(), 1);
    assert_eq!(
        drained[0].distinct_values[0][0].extra_heap_bytes(),
        PAYLOAD_BYTES
    );
    drop((drained, table, table_tracked, pair_scratch, dicts, reg_res));
    assert_eq!(track_pool.reserved(), 0);

    let tight_ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(peak));
    let (mut ok_table, mut ok_tracked, ok_scratch, ok_dicts, ok_reg) =
        run_partial_dict_payload_fold_once(&arena, arena_val, &vbv, &hasher, plan, &tight_ok_pool)
            .expect("tight pool at exact 1x-payload peak must succeed");
    assert_eq!(ok_tracked.reserved_bytes(), ok_table.allocated_bytes());
    let ok_groups = ok_table
        .try_drain_groups(&mut ok_tracked, None)
        .expect("drain ok group");
    assert_eq!(ok_groups[0].distinct_values[0].len(), 1);
    drop((
        ok_groups, ok_table, ok_tracked, ok_scratch, ok_dicts, ok_reg,
    ));
    assert_eq!(tight_ok_pool.reserved(), 0);

    let tight_oom_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(peak - 1));
    let err =
        run_partial_dict_payload_fold_once(&arena, arena_val, &vbv, &hasher, plan, &tight_oom_pool)
            .err()
            .expect("pool 1 byte below exact peak must refuse");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(tight_oom_pool.reserved(), 0);
}
