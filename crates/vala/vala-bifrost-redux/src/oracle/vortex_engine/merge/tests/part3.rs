/// Builds a `PartitionInput<u64>` combining a 256-key flushed part and two
/// RLE-encoded scattered chunks, along with exact expected counts per key.
fn build_source_fold_input(
    scatter_spec: &ScatterSpec,
) -> (PartitionInput<u64>, std::collections::HashMap<u64, i64>) {
    let mut expected: std::collections::HashMap<u64, i64> = std::collections::HashMap::new();
    let mut fl_keys = Vec::with_capacity(256);
    let mut fl_accs = Vec::with_capacity(256);
    for k in 0..256u64 {
        let c = (k % 7) + 1;
        fl_keys.push(k);
        fl_accs.push(AccSlot { lo: c, hi: 0 });
        *expected.entry(k).or_default() += i64::try_from(c).expect("fits");
    }
    let mut scattered = Vec::new();
    for chunk_idx in 0..2u64 {
        let mut sp = PartitionScatter::<u64>::new(scatter_spec);
        for i in 0..1_200u64 {
            let k = (chunk_idx * 900 + i) % 2_000;
            let rl = u16::try_from((i % 11) + 1).expect("fits in u16");
            sp.keys.push(k);
            sp.run_lens.push(rl);
            *expected.entry(k).or_default() += i64::from(rl);
        }
        scattered.push(sp);
    }
    (
        PartitionInput {
            flushed: vec![FlushedPart {
                keys: fl_keys,
                accs: fl_accs,
                depot: None,
            }],
            scattered,
            spills: Vec::new(),
            null_acc: None,
        },
        expected,
    )
}

/// Collects `(Int64 key, Int64 value)` rows from `batches`, panicking on duplicates.
///
/// # Panics
///
/// Panics if a batch lacks `Int64Array` columns or contains duplicate keys.
fn collect_u64_i64_map(batches: &[RecordBatch]) -> std::collections::HashMap<u64, i64> {
    let mut map = std::collections::HashMap::new();
    for b in batches {
        let ks = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("k col");
        let cs = b
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt col");
        for r in 0..b.num_rows() {
            let key = u64::try_from(ks.value(r)).expect("non-negative");
            let prev = map.insert(key, cs.value(r));
            assert!(prev.is_none(), "duplicate output key {key} in merge");
        }
    }
    map
}

/// Verifies non-zero-column `SUM(Int64)` direct source-run fold under forced subdivision.
///
/// # Panics
///
/// Panics if the folded sums differ from truth or reservations leak.
fn assert_source_fold_sum_subdivision(
    store: &StrStore<'_>,
    hasher: &LocalByteHasher,
    pool: &Arc<dyn MemoryPool>,
    ingest_res: &IngestReservationPool,
) {
    use super::super::agg_state::TypedScatterCol;
    use super::super::top_k::BorrowedSortVal;

    let sum_aggs = vec![AggKind::Sum {
        proj_col: 1,
        input_type: DataType::Int64,
        output_type: DataType::Int64,
        input_nullable: false,
    }];
    let sum_spec = ScatterSpec::build(&sum_aggs);
    assert!(!sum_spec.cols.is_empty());
    let sum_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("s", DataType::Int64, true),
    ]));
    let mut expected_sum: std::collections::HashMap<u64, i64> = std::collections::HashMap::new();
    let mut sum_sp = PartitionScatter::<u64>::new(&sum_spec);
    for i in 0..400u64 {
        let k = i % 200;
        let v = i64::try_from((i % 13) + 1).expect("fits");
        sum_sp.keys.push(k);
        if let TypedScatterCol::I64(vals) = &mut sum_sp.cols[0] {
            vals.push_opt(Some(v));
        }
        *expected_sum.entry(k).or_default() += v;
    }
    let sum_ctx = MergeContext {
        aggs: &sum_aggs,
        scatter_spec: &sum_spec,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 1,
        arrow_rows: false,
        store,
        hasher,
        output_schema: &sum_schema,
        ingest_res,
    };
    let key_sort = |k_opt: Option<u64>, _ci: usize| {
        BorrowedSortVal::I64(k_opt.map(|k| i64::try_from(k).expect("fits")))
    };
    let decode_keys = |ks: &[Option<u64>]| -> DataFusionResult<Vec<ArrayRef>> {
        let arr = Int64Array::from_iter_values(
            ks.iter()
                .map(|k| i64::try_from(k.expect("non-null")).expect("fits")),
        );
        Ok(vec![Arc::new(arr) as ArrayRef])
    };
    let mut sum_tracked = TrackedReservation::new("direct_source_fold::sum", pool);
    let sum_batches = execute_merge_partition_with_max_groups(
        PartitionInput {
            flushed: Vec::new(),
            scattered: vec![sum_sp],
            spills: Vec::new(),
            null_acc: None,
        },
        &sum_ctx,
        &mut sum_tracked,
        64,
        &key_sort,
        &decode_keys,
    )
    .expect("non-zero-column direct source-run fold succeeds");
    assert_eq!(collect_u64_i64_map(&sum_batches), expected_sum);
    drop(sum_tracked);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies pre-cancelled production `aggregate_output_partition_with_cancel` aborts cleanly.
///
/// # Panics
///
/// Panics if the cancelled merge succeeds or returns a non-cancellation error.
fn assert_source_fold_pre_cancelled(
    aggs: &[AggKind],
    scatter_spec: &ScatterSpec,
    output_schema: &Arc<Schema>,
    pool: &Arc<dyn MemoryPool>,
) {
    let cancel_token = CancellationToken::new();
    cancel_token.cancel();
    let (inp_cancel, _) = build_source_fold_input(scatter_spec);
    let mut opt_cancel = Some(inp_cancel);
    let cancel_plan = PartitionPlan::default_plan();
    let cancel_parts: Box<[PartitionSlot<u64>]> = (0..cancel_plan.num_partitions())
        .map(|p| Mutex::new(if p == 0 { opt_cancel.take() } else { None }))
        .collect::<Vec<_>>()
        .into_boxed_slice();
    let dict_reg = super::super::german_str::SharedBorrowedDictRegistry::new(pool, false);
    let frozen_dicts = dict_reg.freeze().expect("freeze empty dicts");
    let fixed_schema = super::super::key_layout::FixedKeySchema::try_new(
        &[(0, DataType::Int64, false)],
        64,
        false,
    )
    .expect("FixedU64 schema");
    let mut data = super::super::partitions::IngestPartitions::FixedU64 {
        schema: fixed_schema,
        parts: cancel_parts,
    };
    let cancel_ingest = super::super::partitions::IngestOutput {
        borrowed_dicts: frozen_dicts,
        worker_arenas: Vec::new(),
        partition_plan: cancel_plan,
        merge_grant: super::MergeAdmission::acquire(&mut data, aggs, None, pool, 1)
            .expect("admission"),
        data,
        total_rows: 1,
        ingest_reservations: IngestReservationPool::default(),
    };
    let cancel_err = super::aggregate_output_partition_with_cancel(
        super::MergeRunRequest {
            out_part: 0,
            num_out_parts: 1,
            ingest: &cancel_ingest,
            aggs,
            scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            output_schema,
            memory_pool: pool,
        },
        Some(&cancel_token),
    )
    .expect_err("cancelled token must abort production aggregate_output_partition_with_cancel");
    assert!(cancel_err.to_string().contains("cancelled"));
    drop(cancel_ingest);
}

/// Verifies mid-execution cancellation triggered during leaf emission aborts
/// remaining `SubSplitFilter` children and drains pool reservations.
///
/// # Panics
///
/// Panics if the cancelled merge succeeds or leaks pool reservations.
fn assert_source_fold_mid_cancelled(ctx: &MergeContext<'_>, pool: &Arc<dyn MemoryPool>) {
    use super::super::top_k::BorrowedSortVal;

    let key_sort = |k_opt: Option<u64>, _ci: usize| {
        BorrowedSortVal::I64(k_opt.map(|k| i64::try_from(k).expect("fits")))
    };
    let mid_cancel = CancellationToken::new();
    let mid_cancel_clone = mid_cancel.clone();
    let decode_keys_mid_cancel = move |ks: &[Option<u64>]| -> DataFusionResult<Vec<ArrayRef>> {
        mid_cancel_clone.cancel();
        let vals: Vec<Option<i64>> = ks
            .iter()
            .map(|opt| opt.map(|k| i64::try_from(k).expect("fits i64")))
            .collect();
        Ok(vec![Arc::new(Int64Array::from(vals)) as ArrayRef])
    };
    let (inp_mid, _) = build_source_fold_input(ctx.scatter_spec);
    let mut mid_scratch = MergeScratch::new(ctx.aggs.len());
    let mut mid_table = MergeTable::<u64>::new(ctx.aggs);
    let mut mid_tracked = TrackedReservation::new("direct_source_fold::mid_cancel", pool);
    mid_tracked
        .sync_exact(mid_scratch.allocated_bytes())
        .expect("sync initial");
    let mid_err = execute_merge_partition_inner(
        inp_mid,
        ctx,
        &mut mid_tracked,
        MergeWorkerState {
            output: None,
            scratch: &mut mid_scratch,
            reusable_table: &mut mid_table,
            max_groups: 128,
            radix_shift: PartitionPlan::default_plan().radix_shift(),
            cancel: Some(&mid_cancel),
        },
        (&key_sort, &decode_keys_mid_cancel),
    )
    .expect_err("mid-execution cancellation must abort remaining SubSplitFilter leaves");
    assert!(mid_err.to_string().contains("cancelled"));
    drop(mid_table);
    drop(mid_scratch);
    drop(mid_tracked);
    assert_eq!(pool.reserved(), 0);
}

/// Executes direct source-run fold under tight `max_groups = 128`, asserts
/// subdivision/pass/capacity bounds, and checks parity against unsplit fold.
///
/// # Panics
///
/// Panics if bounds, parity, or zero-settlement invariants fail.
fn assert_source_fold_subdivision_and_baseline(ctx: &MergeContext<'_>, pool: &Arc<dyn MemoryPool>) {
    use super::super::partitions::merge_scatter_metrics_snapshot;
    use super::super::top_k::BorrowedSortVal;

    let key_sort = |k_opt: Option<u64>, _ci: usize| {
        BorrowedSortVal::I64(k_opt.map(|k| i64::try_from(k).expect("fits")))
    };
    let decode_keys = |ks: &[Option<u64>]| -> DataFusionResult<Vec<ArrayRef>> {
        let arr = Int64Array::from_iter_values(
            ks.iter()
                .map(|k| i64::try_from(k.expect("non-null")).expect("fits")),
        );
        Ok(vec![Arc::new(arr) as ArrayRef])
    };
    let (inp, expected) = build_source_fold_input(ctx.scatter_spec);
    let mut scratch = MergeScratch::new(ctx.aggs.len());
    let mut reusable_table = MergeTable::<u64>::new(ctx.aggs);
    let mut tracked = TrackedReservation::new("direct_source_fold::test", pool);
    tracked
        .sync_exact(scratch.allocated_bytes())
        .expect("sync initial");
    let batches = execute_merge_partition_inner(
        inp,
        ctx,
        &mut tracked,
        MergeWorkerState {
            output: None,
            scratch: &mut scratch,
            reusable_table: &mut reusable_table,
            max_groups: 128,
            radix_shift: PartitionPlan::default_plan().radix_shift(),
            cancel: None,
        },
        (&key_sort, &decode_keys),
    )
    .expect("direct source-run fold succeeds");

    let snap = merge_scatter_metrics_snapshot();
    assert!(
        snap.direct_source_fold_subdivisions > 0 && snap.direct_source_fold_subdivisions <= 9,
        "tight group cap must force bounded 2-level 8-way SubSplitFilter subdivision (got {})",
        snap.direct_source_fold_subdivisions
    );
    assert!(
        snap.direct_source_fold_passes >= 8 && snap.direct_source_fold_passes <= 73,
        "subdivided merge must stay within upper 2-level source-run pass budget (got {})",
        snap.direct_source_fold_passes
    );
    assert!(
        reusable_table.keys.capacity() <= 512,
        "bounded owner table capacity must stay bounded across subdivisions (got {})",
        reusable_table.keys.capacity()
    );
    let got = collect_u64_i64_map(&batches);
    assert_eq!(got, expected);

    let (inp_unsplit, _) = build_source_fold_input(ctx.scatter_spec);
    let mut unsplit_tracked = TrackedReservation::new("direct_source_fold::baseline", pool);
    let baseline_batches = execute_merge_partition_with_max_groups(
        inp_unsplit,
        ctx,
        &mut unsplit_tracked,
        usize::MAX,
        &key_sort,
        &decode_keys,
    )
    .expect("unsplit baseline succeeds");
    assert_eq!(got, collect_u64_i64_map(&baseline_batches));

    drop(reusable_table);
    drop(scratch);
    tracked.sync_exact(0).expect("release reservation");
    drop(unsplit_tracked);
    assert_eq!(pool.reserved(), 0, "pool must drain to 0");
}

/// Verifies that direct source-run partition merge folds `FlushedPart` and
/// RLE-encoded `PartitionScatter` runs directly through [`SubSplitFilter`]
/// into bounded owner storage, refining 8-way on overflow without
/// allocating or scattering destination key slabs, while preserving exact
/// counts, RLE multiplicities, non-zero-column `SUM`, cancellation polling,
/// and zero residual memory reservations.
///
/// # Panics
///
/// Panics if setup fails or the result or memory contract is violated.
#[test]
fn partition_merge_folds_source_runs_without_destination_slabs() {
    use super::super::partitions::reset_merge_scatter_metrics;

    reset_merge_scatter_metrics();

    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    assert!(scatter_spec.cols.is_empty());
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("cnt", DataType::Int64, false),
    ]));
    let store = StrStore::new(&[], &[]);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let ingest_res = IngestReservationPool::default();
    let ctx = MergeContext {
        aggs: &aggs,
        scatter_spec: &scatter_spec,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 1,
        arrow_rows: false,
        store: &store,
        hasher: &hasher,
        output_schema: &output_schema,
        ingest_res: &ingest_res,
    };

    assert_source_fold_subdivision_and_baseline(&ctx, &pool);
    assert_source_fold_sum_subdivision(&store, &hasher, &pool, &ingest_res);
    assert_source_fold_pre_cancelled(&aggs, &scatter_spec, &output_schema, &pool);
    assert_source_fold_mid_cancelled(&ctx, &pool);
}

/// Runs one pool variant of the long-string Top-K admission test.
///
/// # Panics
///
/// Panics if Top-K admission/execution fails, returns != 4 rows, or leaks memory.
fn assert_long_string_topk_for_pool(
    label: &str,
    pool: &Arc<dyn MemoryPool>,
    top_k: &TopKSpec,
    output_schema: &Arc<Schema>,
) {
    use super::super::german_str::{GermanStr, HashedGermanStr, StrArena};
    use super::super::key_layout::StrKeySchema;

    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let plan = PartitionPlan::default_plan();
    let mut arena = StrArena::new();
    let mut keys = Vec::new();
    let mut accs = Vec::new();
    // 8 distinct 64 KiB string keys (512 KiB total owned payload).
    for i in 0..8usize {
        let payload = format!("k{i:02}_{}", "x".repeat(64 * 1024));
        let gs = GermanStr::from_bytes_in_arena(payload.as_bytes(), &mut arena);
        let h = hasher.hash_bytes(payload.as_bytes());
        keys.push(HashedGermanStr { str: gs, hash: h });
        let mut slot = AccSlot::init(&AggKind::CountStar);
        slot.add_count(1);
        accs.push(slot);
    }
    let arena_vec = arena.into_vec();
    let mut parts_vec: Vec<Option<PartitionInput<HashedGermanStr>>> =
        (0..plan.num_partitions()).map(|_| None).collect();
    parts_vec[0] = Some(PartitionInput {
        flushed: vec![FlushedPart {
            keys,
            accs,
            depot: None,
        }],
        scattered: Vec::new(),
        spills: Vec::new(),
        null_acc: None,
    });
    let parts: Box<[PartitionSlot<HashedGermanStr>]> =
        parts_vec.into_iter().map(Mutex::new).collect();
    let dict_reg = super::super::german_str::SharedBorrowedDictRegistry::new(pool, false);
    let frozen_dicts = dict_reg.freeze().expect("freeze");
    let mut data = super::super::partitions::IngestPartitions::GermanStr {
        schema: StrKeySchema {
            proj_col: 0,
            data_type: DataType::Utf8,
            nullable: false,
        },
        parts,
    };
    let merge_grant = super::MergeAdmission::acquire(&mut data, &aggs, Some(top_k), pool, 1)
        .expect("long-string top-k admission must succeed");
    let ingest = super::super::partitions::IngestOutput {
        borrowed_dicts: frozen_dicts,
        worker_arenas: vec![arena_vec],
        partition_plan: plan,
        data,
        total_rows: 8,
        ingest_reservations: IngestReservationPool::default(),
        merge_grant,
    };
    let retained = super::aggregate_output_partition_with_cancel(
        super::MergeRunRequest {
            out_part: 0,
            num_out_parts: 1,
            ingest: &ingest,
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: Some(top_k),
            output_schema,
            memory_pool: pool,
        },
        None,
    )
    .unwrap_or_else(|e| panic!("{label} long-string top-k must succeed: {e}"));
    assert_eq!(retained.total_rows(), 4, "{label}: top-4 rows");
    drop(retained);
    drop(ingest);
    assert_eq!(
        pool.reserved(),
        0,
        "{label}: all reservations must settle to 0"
    );
}

/// Regression for variable-width Top-K borrowed string admission on
/// both `Infinite` (`UnboundedMemoryPool`) and `Finite` (`GreedyMemoryPool`)
/// pools: long string sort keys must never exhaust an undersized phase grant
/// and must settle to 0 on completion.
///
/// # Panics
///
/// Panics if either pool fails to return four groups or retains a charge.
#[test]
fn vortex_topk_long_string_payloads_admitted_on_infinite_and_finite_pools() {
    let pools: Vec<(&str, Arc<dyn MemoryPool>)> = vec![
        ("infinite", Arc::new(UnboundedMemoryPool::default())),
        ("finite", Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024))),
    ];
    let top_k = TopKSpec {
        limit: 4,
        sort_cols: Arc::from([TopKSortCol {
            output_col: 0,
            descending: true,
            nulls_first: false,
        }]),
    };
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("s", DataType::Utf8, false),
        Field::new("c", DataType::Int64, false),
    ]));
    for (label, pool) in pools {
        assert_long_string_topk_for_pool(label, &pool, &top_k, &output_schema);
    }
}

/// Refusal must precede the decoder even when many keys borrow one payload.
#[test]
fn variable_width_output_refuses_before_decode() {
    use super::super::german_str::{HashedGermanStr, StrArena};
    for (dt, len, rows, limit) in [
        (DataType::Utf8, 16 * 1024, 16, 256 * 1024 - 1),
        (DataType::Utf8View, 13, 1, 1024),
        (DataType::BinaryView, 13, 1, 1024),
        (DataType::Utf8View, 9000, 2, 32 * 1024),
    ] {
        let mut arena = StrArena::new();
        let string = GermanStr::from_bytes_in_arena(&vec![b'x'; len], &mut arena);
        let arenas = [arena.into_vec()];
        let keys = [Some(HashedGermanStr {
            str: string,
            hash: 1,
        }); 16];
        let aggs = [AggKind::CountStar];
        let schema = Arc::new(Schema::new(vec![
            Field::new("s", dt, false),
            Field::new("n", DataType::Int64, false),
        ]));
        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &ScatterSpec::build(&aggs),
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 1,
            arrow_rows: false,
            store: &StrStore::new(&[], &arenas),
            hasher: &LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            output_schema: &schema,
            ingest_res: &IngestReservationPool::default(),
        };
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let mut output = MemoryConsumer::new("output").register(&pool);
        let mut executor = LeafBucketExecutor {
            table: &mut MergeTable::new(&aggs),
            topk_heap: None,
            out_batches: Vec::new(),
            output: Some(&mut output),
        };
        let result = executor.emit(
            &ctx,
            &keys[..rows],
            &[AccSlot::init(&aggs[0]); 16][..rows],
            &|_| panic!("decoder ran before admission"),
        );
        assert!(matches!(
            result,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert!(executor.out_batches.is_empty());
        assert_eq!(pool.reserved(), 0);
    }
}

/// The compact main selector must never inherit the empty-string lane's limit.
#[test]
fn composite_top_k_dominant_empty_lane() {
    for rows in [0, 2] {
        for pool in [
            Arc::new(GreedyMemoryPool::new(2 << 20)) as Arc<dyn MemoryPool>,
            Arc::new(UnboundedMemoryPool::default()),
        ] {
            assert_composite_top_k(1, rows, 128, pool);
        }
    }
}

/// Reuses one frozen dictionary entry across 128 distinct composite groups.
/// The selected strings alone exceed the entire merge grant if copied.
///
/// # Panics
///
/// Panics on admission failure, incorrect tie ordering or leaked reservations.
#[test]
fn vortex_topk_shared_dictionary_composite_groups_borrow_one_string() {
    assert_composite_top_k(1, 128, 0, Arc::new(GreedyMemoryPool::new(2 << 20)));
}

/// Numeric ordering must leave the owner share available to the merge table
/// even when unrelated dictionary storage exceeds the remaining grant.
///
/// # Panics
///
/// Panics on admission failure, incorrect counts or leaked reservations.
#[test]
fn vortex_topk_numeric_sort_with_large_string_storage_on_finite_pool() {
    assert_composite_top_k(2, 128, 0, Arc::new(GreedyMemoryPool::new(2 << 20)));
}

/// Builds the admitted `IngestOutput` fixture for [`assert_composite_top_k`].
///
/// # Panics
///
/// Panics if dictionary registration, layout selection, or merge admission fails.
fn build_composite_top_k_ingest(
    primary: usize,
    main_rows: u64,
    empty_rows: u64,
    pool: &Arc<dyn MemoryPool>,
    output_schema: &Arc<Schema>,
    top: &TopKSpec,
) -> (IngestOutput, usize) {
    use super::super::german_str::SharedBorrowedDictRegistry;
    use super::super::key_layout::CompactFixed64StrKey;

    let registry = SharedBorrowedDictRegistry::new(pool, false);
    let bytes = vec![b'x'; 16 * 1024];
    let (handle, hash) = registry
        .register_constant(&bytes)
        .expect("shared dictionary");
    let string = GermanStr::from_dict_entry(&bytes, handle.slot(), handle.code());
    if primary == 2 {
        registry
            .register_constant(&vec![b'y'; 512 * 1024])
            .expect("large dictionary");
    }
    let borrowed_dicts = registry.freeze().expect("freeze");
    let fields = output_schema.fields();
    let KeyLayout::FixedPlusStr(schema) =
        KeyLayout::choose(&[(0, Arc::clone(&fields[0])), (1, Arc::clone(&fields[1]))])
    else {
        panic!("expected composite layout");
    };
    let plan = PartitionPlan::with_bits(4);
    let main: Box<[_]> = (0..plan.num_partitions())
        .map(|_| Mutex::new(None))
        .collect();
    *main[0].lock().expect("partition") = Some(PartitionInput {
        flushed: vec![FlushedPart {
            keys: (0..main_rows)
                .map(|id| CompactFixed64StrKey::new(id, string, hash))
                .collect(),
            accs: (1..=main_rows).map(|lo| AccSlot { lo, hi: 0 }).collect(),
            depot: None,
        }],
        scattered: Vec::new(),
        spills: Vec::new(),
        null_acc: None,
    });
    let empty_str: Box<[_]> = (0..plan.num_partitions())
        .map(|_| Mutex::new(None))
        .collect();
    if empty_rows > 0 {
        *empty_str[0].lock().expect("empty-string partition") = Some(PartitionInput {
            flushed: vec![FlushedPart {
                keys: (0..empty_rows).collect(),
                accs: (1..=empty_rows).map(|lo| AccSlot { lo, hi: 0 }).collect(),
                depot: None,
            }],
            scattered: Vec::new(),
            spills: Vec::new(),
            null_acc: None,
        });
    }
    let mut data = IngestPartitions::FixedPlusStr {
        schema,
        lanes: FixedPlusStrPartitions::U64 { main, empty_str },
    };
    let aggs = [AggKind::CountStar];
    let before = pool.reserved();
    let merge_grant =
        MergeAdmission::acquire(&mut data, &aggs, Some(top), pool, 1).expect("bounded grant");
    assert!(pool.reserved() - before < top.limit * bytes.len());
    (
        IngestOutput {
            borrowed_dicts,
            worker_arenas: Vec::new(),
            partition_plan: plan,
            data,
            total_rows: main_rows + empty_rows,
            ingest_reservations: IngestReservationPool::default(),
            merge_grant,
        },
        bytes.len(),
    )
}

/// Runs the same composite groups ordered by string or count, then by id.
///
/// # Panics
///
/// Panics if the fixture cannot be built or the bounded merge returns
/// anything other than the sixteen largest ids in descending order.
fn assert_composite_top_k(
    primary: usize,
    main_rows: u64,
    empty_rows: u64,
    pool: Arc<dyn MemoryPool>,
) {
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("s", DataType::Utf8, false),
        Field::new("c", DataType::Int64, false),
    ]));
    let aggs = [AggKind::CountStar];
    let top = TopKSpec {
        limit: if empty_rows == 0 { 16 } else { 128 },
        sort_cols: [primary, 0]
            .into_iter()
            .map(|output_col| TopKSortCol {
                output_col,
                descending: true,
                nulls_first: false,
            })
            .collect(),
    };
    let (ingest, _) =
        build_composite_top_k_ingest(primary, main_rows, empty_rows, &pool, &output_schema, &top);
    let batches = aggregate_output_partition_with_cancel(
        MergeRunRequest {
            out_part: 0,
            num_out_parts: 1,
            ingest: &ingest,
            aggs: &aggs,
            scatter_spec: &ScatterSpec::build(&aggs),
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: Some(&top),
            output_schema: &output_schema,
            memory_pool: &pool,
        },
        None,
    )
    .expect("bounded composite Top-K")
    .into_batches();
    let expected: Vec<_> = [main_rows, empty_rows]
        .into_iter()
        .filter(|&n| n > 0)
        .collect();
    assert_eq!(batches.len(), expected.len());
    for (batch, rows) in batches.iter().zip(expected) {
        let rows = rows.cast_signed();
        let start = (rows - i64::try_from(top.limit).expect("small limit")).max(0);
        let ids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("ids");
        let counts = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("counts");
        assert_eq!(
            ids.values().as_ref(),
            (start..rows).rev().collect::<Vec<i64>>()
        );
        assert_eq!(
            counts.values().as_ref(),
            (start + 1..=rows).rev().collect::<Vec<i64>>()
        );
    }
    drop(ingest);
    assert_eq!(
        pool.reserved(),
        batches
            .iter()
            .map(RecordBatch::get_array_memory_size)
            .sum::<usize>()
    );
    drop(batches);
    assert_eq!(pool.reserved(), 0);
}

/// Assembles the maximum-fanout `FixedU64` [`IngestOutput`] and verifies
/// assembly pressure rejection before returning the admitted ingest payload.
///
/// # Panics
///
/// Panics if pressure rejection, worker assembly, or merge admission fails.
fn build_multi_partition_ingest(
    pool: &Arc<dyn MemoryPool>,
    fixed_schema: &super::super::key_layout::FixedKeySchema,
    aggs: &[AggKind],
    scatter_spec: &ScatterSpec,
    top_k: &TopKSpec,
    num_out: usize,
) -> Arc<IngestOutput> {
    let plan = PartitionPlan::with_bits(11);
    let dict_reg = super::super::german_str::SharedBorrowedDictRegistry::new(pool, false);
    let frozen_dicts = dict_reg.freeze().expect("freeze");
    let layout = KeyLayout::FixedU64(fixed_schema.clone());
    let store = super::super::german_str::StrStore::new(frozen_dicts.as_slice(), &[]);
    let ingest_reservations = IngestReservationPool::default();
    let lane_bytes = plan.num_partitions() * size_of::<PartitionSlot<u64>>();
    let pressure = super::MemoryConsumer::new("assembly pressure").register(pool);
    pressure
        .try_grow((8 << 20) - pool.reserved() - lane_bytes + 1)
        .expect("pressure");
    assert!(matches!(
        super::super::assemble_ingest_partitions(
            Vec::new(),
            &layout,
            aggs,
            &store,
            plan.num_partitions(),
            pool,
            &ingest_reservations
        ),
        Err(datafusion::error::DataFusionError::ResourcesExhausted(_))
    ));
    drop(pressure);
    assert_eq!(pool.reserved(), 0);
    let mut state =
        super::super::ingest::WorkerKeyState::new_with_plan(aggs, scatter_spec, Some(pool), plan)
            .expect("worker");
    let mut slot = AccSlot::init(&AggKind::CountStar);
    slot.add_count(5);
    state.push_flushed_parts(vec![
        FlushedPart {
            keys: vec![42],
            accs: vec![slot],
            depot: None,
        },
        FlushedPart {
            keys: vec![43],
            accs: vec![slot],
            depot: None,
        },
    ]);
    let mut charge = TrackedReservation::new("worker payload", pool);
    charge
        .sync_exact(state.allocated_bytes() - state.scatter_preadmit_bytes())
        .expect("payload");
    ingest_reservations
        .push_reservation(charge)
        .expect("worker slot");
    let worker = super::super::ingest::WorkerState::FixedU64 {
        schema: fixed_schema.clone(),
        state,
    };
    let mut data = super::super::assemble_ingest_partitions(
        vec![worker],
        &layout,
        aggs,
        &store,
        plan.num_partitions(),
        pool,
        &ingest_reservations,
    )
    .expect("assemble maximum fanout");
    assert!(pool.reserved() >= lane_bytes);
    let merge_grant = super::MergeAdmission::acquire(&mut data, aggs, Some(top_k), pool, num_out)
        .expect("admit 4 owners");
    assert!(pool.reserved() > 0, "phase grant must be live");
    Arc::new(IngestOutput {
        borrowed_dicts: frozen_dicts,
        worker_arenas: Vec::new(),
        partition_plan: plan,
        data,
        total_rows: 2,
        ingest_reservations,
        merge_grant,
    })
}

/// Builds a four-partition [`VortexAggregateExec`] with a pre-published
/// maximum-fanout [`IngestOutput`] and returns it with a pooled `TaskContext`.
///
/// # Panics
///
/// Panics if setup or ingest publication fails.
fn build_multi_partition_exec_and_context(
    pool: &Arc<dyn MemoryPool>,
) -> (
    Arc<super::super::VortexAggregateExec>,
    Arc<datafusion::execution::TaskContext>,
) {
    use super::super::{VortexAggregateExec, VortexAggregateSpec};
    use datafusion::datasource::physical_plan::FileScanConfigBuilder;
    use datafusion::execution::object_store::ObjectStoreUrl;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use vortex_datafusion::VortexSource;

    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("c", DataType::Int64, false),
    ]));
    let fixed_schema = super::super::key_layout::FixedKeySchema::try_new(
        &[(0, DataType::Int64, false)],
        64,
        false,
    )
    .expect("schema");
    let num_out = 4usize;
    let top_k = TopKSpec {
        limit: 1_000_000,
        sort_cols: Arc::from([TopKSortCol {
            output_col: 1,
            descending: true,
            nulls_first: false,
        }]),
    };
    let retained_ingest =
        build_multi_partition_ingest(pool, &fixed_schema, &aggs, &scatter_spec, &top_k, num_out);
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(pool))
        .build_arc()
        .expect("runtime");
    let context = SessionContext::new_with_config_rt(SessionConfig::new(), runtime).task_ctx();
    let source = Arc::new(VortexSource::new(
        datafusion_datasource::TableSchema::from(Arc::new(Schema::new(vec![Field::new(
            "k",
            DataType::Int64,
            false,
        )]))),
        vortex::session::VortexSession::empty(),
    ));
    let exec = Arc::new(VortexAggregateExec::from_spec(VortexAggregateSpec {
        file_scan_config: FileScanConfigBuilder::new(
            ObjectStoreUrl::local_filesystem(),
            source.clone(),
        )
        .build(),
        vortex_source: source,
        needed_scan_cols: vec![0],
        computed_cols: Vec::new(),
        layout: KeyLayout::FixedU64(fixed_schema),
        aggs,
        scatter_spec,
        output_mode: AggregateOutputMode::Final,
        having: Vec::new(),
        top_k: Some(top_k),
        unordered_limit: None,
        output_partitions: num_out,
        output_schema,
    }));
    assert!(exec.ingest.set(Mutex::new(Ok(retained_ingest))).is_ok());
    (exec, context)
}

/// Runs one `(refuse_output, drain, early_drop)` case of the multi-partition
/// stream drop contract.
///
/// # Panics
///
/// Panics if partition output, grant retention, or zero-settlement fails.
async fn assert_multi_partition_stream_drop_case(
    refuse_output: bool,
    drain: bool,
    early_drop: bool,
) {
    use datafusion::physical_plan::ExecutionPlan;
    use futures_util::TryStreamExt as _;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024 * 1024));
    let (exec, context) = build_multi_partition_exec_and_context(&pool);
    let mut streams: Vec<_> = (0..4)
        .map(|part| exec.execute(part, Arc::clone(&context)).expect("execute"))
        .collect();
    if refuse_output {
        let pressure = super::MemoryConsumer::new("remaining space").register(&pool);
        pressure
            .try_grow((8 << 20) - pool.reserved())
            .expect("fill after ingest");
        let result = streams.remove(0).try_collect::<Vec<_>>().await;
        assert!(matches!(
            result,
            Err(datafusion::error::DataFusionError::ResourcesExhausted(_))
        ));
        drop(pressure);
        assert_eq!(pool.reserved(), 0);
        assert!(exec.ingest.get().is_some());
        return;
    }
    let row = |batch: &RecordBatch| {
        assert_eq!(batch.num_rows(), 1);
        let value = |idx| {
            batch
                .column(idx)
                .as_any()
                .downcast_ref::<arrow::array::Int64Array>()
                .expect("integer")
                .value(0)
        };
        (value(0), value(1))
    };
    let mut first = streams.remove(0);
    let batch = first
        .try_next()
        .await
        .expect("partition zero")
        .expect("row");
    assert_eq!(row(&batch), (42, 5));
    if !early_drop {
        assert!(first.try_next().await.expect("EOF").is_none());
    }
    drop((batch, first));
    assert!(pool.reserved() > 0, "unstarted owners retain the grant");
    if drain {
        let mut rows = Vec::new();
        for stream in streams {
            let batches = stream.try_collect::<Vec<_>>().await.expect("EOF");
            rows.extend(batches.iter().map(row));
        }
        assert_eq!(rows, [(43, 5)]);
        assert!(!exec.aborted.load(std::sync::atomic::Ordering::Acquire));
    } else {
        drop(streams);
    }
    assert_eq!(pool.reserved(), 0);
    assert!(exec.ingest.get().is_some());
}

/// Exercises real output streams over a published four-owner ingest.
///
/// # Panics
///
/// Panics if partition zero fails, the pending grant disappears early,
/// or unpolled siblings leave a charge on the retained plan.
#[tokio::test]
async fn vortex_multi_partition_drop_unpolled_streams_releases_grant_with_plan_alive() {
    for (refuse_output, drain, early_drop) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, true, true),
    ] {
        assert_multi_partition_stream_drop_case(refuse_output, drain, early_drop).await;
    }
}

/// Builds `num_parts` `FixedU64` partitions each containing `keys_per_part` unique keys.
fn build_fixed_u64_concurrent_partitions(
    num_parts: usize,
    keys_per_part: usize,
) -> IngestPartitions {
    use super::super::key_layout::FixedKeySchema;

    let schema = FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
        .expect("fixed u64 key schema");
    let parts = (0..num_parts)
        .map(|p| {
            let base = (p as u64) * (keys_per_part as u64);
            let keys: Vec<u64> = (0..keys_per_part as u64).map(|i| base + i).collect();
            let accs = vec![AccSlot { lo: 1, hi: 0 }; keys_per_part];
            Mutex::new(Some(PartitionInput {
                flushed: vec![FlushedPart {
                    keys,
                    accs,
                    depot: None,
                }],
                ..Default::default()
            }))
        })
        .collect();
    IngestPartitions::FixedU64 { schema, parts }
}

/// Runs `num_stripes` concurrent output workers across `data` synchronized at a barrier.
///
/// # Panics
///
/// Panics if admission, worker execution, row conservation, or zero-settlement fails.
fn assert_concurrent_stripe_merge_execution(
    plan: PartitionPlan,
    num_parts: usize,
    num_stripes: usize,
    keys_per_part: usize,
    output_schema: &Arc<Schema>,
) {
    use std::sync::Barrier;

    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut data = build_fixed_u64_concurrent_partitions(num_parts, keys_per_part);
    let merge_grant = super::MergeAdmission::acquire(&mut data, &aggs, None, &pool, num_stripes)
        .expect("admit 8 concurrent stripes");
    assert_eq!(merge_grant.batches.len(), 1);
    let frozen_dicts = super::super::german_str::SharedBorrowedDictRegistry::new(&pool, false)
        .freeze()
        .expect("freeze empty dicts");
    let ingest = IngestOutput {
        borrowed_dicts: frozen_dicts,
        worker_arenas: Vec::new(),
        partition_plan: plan,
        data,
        total_rows: (num_parts * keys_per_part) as u64,
        ingest_reservations: IngestReservationPool::default(),
        merge_grant,
    };

    let barrier = Barrier::new(num_stripes);
    let total_rows: usize = std::thread::scope(|s| {
        let handles: Vec<_> = (0..num_stripes)
            .map(|out_part| {
                let ingest = &ingest;
                let aggs = &aggs;
                let scatter_spec = &scatter_spec;
                let pool = &pool;
                let barrier = &barrier;
                s.spawn(move || {
                    barrier.wait();
                    super::aggregate_output_partition_with_cancel(
                        super::MergeRunRequest {
                            out_part,
                            num_out_parts: num_stripes,
                            ingest,
                            aggs,
                            scatter_spec,
                            mode: AggregateOutputMode::Final,
                            having: &[],
                            top_k: None,
                            output_schema,
                            memory_pool: pool,
                        },
                        None,
                    )
                    .expect("concurrent stripe merge must succeed")
                    .total_rows()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("worker thread"))
            .sum()
    });
    assert_eq!(total_rows, num_parts * keys_per_part);
    drop(ingest);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn merge_admission_funds_all_populated_concurrent_stripes_in_single_batch() {
    const NUM_PARTS: usize = 16;
    const NUM_STRIPES: usize = 8;
    const KEYS_PER_PART: usize = 512;

    let aggs = [AggKind::CountStar];
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("n", DataType::Int64, false),
    ]));
    let plan = PartitionPlan::with_bits(4);
    assert_eq!(plan.num_partitions(), NUM_PARTS);

    // Phase A: verify 8 populated stripes packed into 1 batch can all charge
    // their full per-owner share simultaneously without grant exhaustion.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut data = build_fixed_u64_concurrent_partitions(NUM_PARTS, KEYS_PER_PART);
    let admission = super::MergeAdmission::acquire(&mut data, &aggs, None, &pool, NUM_STRIPES)
        .expect("admit 8 concurrent stripes");
    assert_eq!(
        admission.batches.len(),
        1,
        "all 16 partitions should pack into one batch on a 64 MiB pool"
    );
    let grants: Vec<_> = (0..NUM_STRIPES)
        .map(|_| admission.worker().expect("claim stripe grant"))
        .collect();
    assert_eq!(grants[0].active_owners(), NUM_STRIPES);
    let owner_bytes = grants[0].owner_share().bytes();
    assert!(owner_bytes > 0);
    assert_eq!(grants[0].admitted_bytes(), owner_bytes * NUM_STRIPES);

    let mut reservations: Vec<TrackedReservation> = grants
        .iter()
        .map(|grant| TrackedReservation::within_grant(Arc::clone(grant)))
        .collect();
    for res in &mut reservations {
        res.sync_exact(owner_bytes)
            .expect("all 8 concurrent stripes must fit inside the admitted grant");
    }
    assert_eq!(grants[0].charged_bytes(), owner_bytes * NUM_STRIPES);
    drop(reservations);
    drop(grants);
    drop(admission);
    assert_eq!(pool.reserved(), 0);

    // Phase B: run all 8 output workers concurrently synchronized at a barrier.
    assert_concurrent_stripe_merge_execution(
        plan,
        NUM_PARTS,
        NUM_STRIPES,
        KEYS_PER_PART,
        &output_schema,
    );
}

/// Builds a `num_stripes`-partition [`IngestOutput`] for testing sibling error propagation.
///
/// # Panics
///
/// Panics if schema construction or merge admission fails.
fn build_sibling_error_ingest(
    num_stripes: usize,
    aggs: &[AggKind],
    pool: &Arc<dyn MemoryPool>,
) -> IngestOutput {
    use super::super::key_layout::FixedKeySchema;

    let plan = PartitionPlan::with_bits(2);
    let schema = FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
        .expect("fixed u64 key schema");
    let parts = (0..num_stripes)
        .map(|p| {
            Mutex::new(Some(PartitionInput {
                flushed: vec![FlushedPart {
                    keys: vec![p as u64 + 1],
                    accs: vec![AccSlot { lo: 1, hi: 0 }],
                    depot: None,
                }],
                ..Default::default()
            }))
        })
        .collect();
    let mut data = IngestPartitions::FixedU64 { schema, parts };
    let merge_grant = super::MergeAdmission::acquire(&mut data, aggs, None, pool, num_stripes)
        .expect("admit 4 stripes");
    let frozen_dicts = super::super::german_str::SharedBorrowedDictRegistry::new(pool, false)
        .freeze()
        .expect("freeze empty dicts");
    IngestOutput {
        borrowed_dicts: frozen_dicts,
        worker_arenas: Vec::new(),
        partition_plan: plan,
        data,
        total_rows: num_stripes as u64,
        ingest_reservations: IngestReservationPool::default(),
        merge_grant,
    }
}

#[test]
fn merge_admission_preserves_originating_error_for_unstarted_siblings() {
    const NUM_STRIPES: usize = 4;
    const POOL_LIMIT: usize = 8 << 20;

    let aggs = [AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("n", DataType::Int64, false),
    ]));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(POOL_LIMIT));
    let ingest = build_sibling_error_ingest(NUM_STRIPES, &aggs, &pool);

    // Exhaust all remaining pool headroom so worker 0 fails during output
    // emission with ResourcesExhausted before any sibling starts.
    let pressure = super::MemoryConsumer::new("exhaust remaining pool").register(&pool);
    pressure
        .try_grow(POOL_LIMIT - pool.reserved())
        .expect("fill remaining headroom");

    let err0 = super::aggregate_output_partition_with_cancel(
        super::MergeRunRequest {
            out_part: 0,
            num_out_parts: NUM_STRIPES,
            ingest: &ingest,
            aggs: &aggs,
            scatter_spec: &scatter_spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            output_schema: &output_schema,
            memory_pool: &pool,
        },
        None,
    )
    .expect_err("worker 0 must fail when output memory is exhausted");
    let msg0 = match err0 {
        datafusion::error::DataFusionError::ResourcesExhausted(msg) => msg,
        other => panic!("expected ResourcesExhausted from worker 0, got {other:?}"),
    };

    drop(pressure);
    assert_eq!(pool.reserved(), 0);

    for sibling in 1..NUM_STRIPES {
        let err = super::aggregate_output_partition_with_cancel(
            super::MergeRunRequest {
                out_part: sibling,
                num_out_parts: NUM_STRIPES,
                ingest: &ingest,
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                output_schema: &output_schema,
                memory_pool: &pool,
            },
            None,
        )
        .expect_err("unstarted sibling must observe originating failure");
        match err {
            datafusion::error::DataFusionError::ResourcesExhausted(msg) => {
                assert_eq!(msg, msg0);
            }
            other => panic!(
                "sibling {sibling} should preserve originating ResourcesExhausted error, got {other:?}"
            ),
        }
        assert_eq!(pool.reserved(), 0);
    }

    drop(ingest);
    assert_eq!(pool.reserved(), 0);
}
