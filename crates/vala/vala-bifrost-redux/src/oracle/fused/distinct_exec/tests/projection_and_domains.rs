/// Writes 2 Vortex files covering 60 groups with varying distinct counts for
/// SQL Top-K pushdown and output-reservation tests.
async fn write_sql_topk_fixture(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    schema: &arrow::datatypes::SchemaRef,
) {
    use arrow::array::Int32Array;

    for file_idx in 0..2usize {
        let mut grps = Vec::new();
        let mut uids = Vec::new();
        let mut vals = Vec::new();
        for g in (file_idx * 30)..((file_idx + 1) * 30) {
            let uniq = (g % 19) + 1;
            for u in 0..uniq {
                grps.push(i32::try_from(g).expect("fits"));
                uids.push(i64::try_from(u).expect("fits"));
                vals.push(i64::try_from((g % 7) + 1).expect("fits"));
            }
        }
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(Int32Array::from(grps)) as ArrayRef,
                Arc::new(Int64Array::from(uids)) as ArrayRef,
                Arc::new(Int64Array::from(vals)) as ArrayRef,
            ],
        )
        .expect("batch");
        write_vortex_batch_to_store(
            store,
            session,
            &format!("sql_topk/part-{file_idx}.vortex"),
            &batch,
        )
        .await;
    }
}

/// Asserts that one SQL Top-K query pushes `expected_pushed_limit` onto
/// [`FusedDistinctRidersExec`], matches unfused DataFusion output, and settles
/// `pool.reserved() == 0`.
async fn assert_sql_topk_case(
    ctx: &datafusion::prelude::SessionContext,
    pool: &Arc<dyn MemoryPool>,
    sql: &str,
    expected_pushed_limit: usize,
    expected_out_rows: usize,
) {
    use datafusion::physical_plan::collect;

    use crate::oracle::fused::merge::DistinctTopKOrderBy;
    use crate::oracle::fused::planner::fuse_vortex_plans;

    let base_plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("base plan");
    let fused_plan = fuse_vortex_plans(Arc::clone(&base_plan));
    let exec = find_fused_distinct(&fused_plan).expect("expected FusedDistinctRidersExec");
    let tk = exec
        .top_k()
        .expect("expected try_push_distinct_top_k to populate top_k");
    assert_eq!(tk.limit, expected_pushed_limit);
    assert_eq!(tk.order_by, DistinctTopKOrderBy::DistinctCount(0));
    assert!(tk.descending);

    let expected = collect(base_plan, ctx.task_ctx())
        .await
        .expect("collect unfused");
    let actual = collect(fused_plan, ctx.task_ctx())
        .await
        .expect("collect fused");
    assert_eq!(
        actual.iter().map(RecordBatch::num_rows).sum::<usize>(),
        expected_out_rows
    );
    let exp_fmt = arrow::util::pretty::pretty_format_batches(&expected)
        .expect("format expected")
        .to_string();
    let act_fmt = arrow::util::pretty::pretty_format_batches(&actual)
        .expect("format actual")
        .to_string();
    assert_eq!(act_fmt, exp_fmt, "exact ordered output mismatch for: {sql}");
    assert_eq!(pool.reserved(), 0);
}

/// Proves end-to-end SQL planning activates `try_push_distinct_top_k` for
/// `ORDER BY u DESC LIMIT 10`, `ORDER BY u DESC, grp ASC LIMIT 10 OFFSET 2`,
/// and a reordering/literal `ProjectionExec` between `AggregateExec` and
/// `SortExec`, matches unfused DataFusion identically, AND retains the
/// emitted output batch's [`FusedReservation`] in the stream state until
/// drained or dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sql_planned_distinct_top_k_projection_and_stream_output_reservation() {
    use datafusion::physical_plan::ExecutionPlan;
    use futures_util::StreamExt as _;
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

    use crate::oracle::fused::planner::fuse_vortex_plans;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int32, false),
        Field::new("uid", DataType::Int64, false),
        Field::new("val", DataType::Int64, false),
    ]));
    write_sql_topk_fixture(&store, &session, &schema).await;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let ctx = make_vortex_listing_ctx(
        store,
        &session,
        schema,
        "memory://sql-topk/",
        "memory://sql-topk/sql_topk/",
        2,
        Arc::clone(&pool),
    );

    let cases: [(&str, usize, usize); 3] = [
        (
            "SELECT grp, COUNT(DISTINCT uid) AS u FROM t GROUP BY grp ORDER BY u DESC, grp ASC LIMIT 10",
            10,
            10,
        ),
        (
            "SELECT grp, COUNT(DISTINCT uid) AS u FROM t GROUP BY grp ORDER BY u DESC, grp ASC LIMIT 10 OFFSET 2",
            12,
            10,
        ),
        (
            "SELECT COUNT(DISTINCT uid) AS u, grp, 'tag' AS label FROM t GROUP BY grp ORDER BY u DESC, grp ASC LIMIT 10 OFFSET 2",
            12,
            10,
        ),
    ];
    for (sql, expected_pushed_limit, expected_out_rows) in cases {
        assert_sql_topk_case(&ctx, &pool, sql, expected_pushed_limit, expected_out_rows).await;
    }

    let plan = ctx
        .sql("SELECT grp, COUNT(DISTINCT uid) AS u FROM t GROUP BY grp ORDER BY u DESC, grp ASC LIMIT 10")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    let exec = find_fused_distinct(&fused).expect("FusedDistinctRidersExec");
    let mut stream = exec
        .execute(0, ctx.task_ctx())
        .expect("execute fused distinct stream");
    let batch = stream
        .next()
        .await
        .expect("stream yields one batch")
        .expect("batch ok");
    assert_eq!(batch.num_rows(), 10);
    assert!(batch.get_array_memory_size() > 0);
    assert!(pool.reserved() >= batch.get_array_memory_size());
    assert!(stream.next().await.is_none());
    drop(stream);
    assert_eq!(pool.reserved(), 0);
}

/// Non-vacuity self-test proving [`TileColsScratch::with_lanes`] executes
/// both lane setup and lane recycling inside
/// [`crate::oracle::fused::test_support::WorkerAllocScope`] (while keeping
/// legitimate aggregator state growth inside the closure outside the scope)
/// so any heap allocation injected into lane setup or recycling is caught.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tile_cols_scratch_worker_alloc_scope_catches_setup_and_recycle_allocations() {
    use crate::oracle::fused::test_support::WorkerAllocScope;

    // 1. Pre-sized scratch performs 0 allocations in setup & recycle, records
    //    separate setup spans without counting as kernel activation, and never
    //    consumes armed kernel-only allocation injections.
    let mut sized = TileColsScratch::with_capacity(4);
    let scope = WorkerAllocScope::enter().await;
    scope.arm_injected_worker_allocations(1);
    sized.with_lanes(4, |lanes| {
        let _agg_growth = std::hint::black_box(Vec::<u8>::with_capacity(256));
        lanes[0] = None;
    });
    assert_eq!(
        scope.observed_setup_spans(),
        2,
        "setup + recycle spans must run"
    );
    assert_eq!(
        scope.observed_spans(),
        0,
        "lane setup/recycle must not count as kernel activation"
    );
    assert_eq!(
        scope.observed_kernel_injections(),
        0,
        "lane setup/recycle must never consume kernel-only allocation injection"
    );
    assert_eq!(
        scope.observed_allocs(),
        0,
        "pre-sized lane setup/recycle must perform 0 heap allocations"
    );
    drop(scope);

    // 2. Undersized scratch forces a heap allocation in lane setup
    //    (`resize_with`), which WorkerAllocScope MUST catch.
    let mut undersized = TileColsScratch::with_capacity(0);
    let scope = WorkerAllocScope::enter().await;
    undersized.with_lanes(4, |_lanes| {});
    assert!(
        scope.observed_allocs() > 0,
        "WorkerAllocScope must catch heap allocation inside TileColsScratch lane setup"
    );
    drop(scope);

    // 3. Fault-injected allocation inside lane recycling MUST be caught by
    //    WorkerAllocScope.
    let mut recycle_alloc = TileColsScratch::with_capacity(4).with_recycle_alloc_injection();
    let scope = WorkerAllocScope::enter().await;
    recycle_alloc.with_lanes(4, |_lanes| {});
    assert!(
        scope.observed_allocs() > 0,
        "WorkerAllocScope must catch heap allocation inside TileColsScratch lane recycling"
    );
    drop(scope);
}

/// Consumes `struct_arr` into a fresh aggregator under `pool_limit` and returns
/// `Ok((reserved_after, execute_arrow_entries, output_rows))` or the scan error,
/// asserting `pool.reserved() == 0` on both paths.
fn run_arrow_fallback_once(
    struct_arr: vortex::array::ArrayRef,
    raw_schema: &arrow::datatypes::SchemaRef,
    spec: FusedDistinctSpec,
    needed_cols: &[usize],
    initial_scratch: usize,
    pool_limit: usize,
    ctx: &mut vortex::array::ExecutionCtx,
) -> datafusion::error::Result<(usize, usize, usize)> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_limit));
    let mut scratch_res = FusedReservation::new("test_fallback", &pool);
    scratch_res
        .sync_exact(initial_scratch)
        .expect("initial scratch fits");
    let mut col_scratches: Vec<ColTileScratch> = needed_cols
        .iter()
        .map(|_| ColTileScratch::default())
        .collect();
    let mut tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
    let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);

    super::reset_execute_arrow_entries();
    let res = {
        let mut driver = DistinctBatchDriver {
            col_scratches: &mut col_scratches,
            tile_cols: &mut tile_cols,
            scratch_res: &mut scratch_res,
            aggregator: &mut agg,
            ctx,
            cancel: None,
        };
        consume_distinct_scan_batch(
            &mut driver,
            VortexScanBatch::Vortex(struct_arr),
            raw_schema,
            needed_cols,
        )
    };
    let reserved_after = scratch_res.reserved();
    let entries = super::execute_arrow_entries();
    drop((tile_cols, col_scratches, scratch_res));
    match res {
        Ok(()) => {
            let out = agg.finish_final().expect("finish");
            assert_eq!(pool.reserved(), 0);
            Ok((reserved_after, entries, out.num_rows()))
        }
        Err(err) => {
            drop(agg);
            assert_eq!(pool.reserved(), 0);
            Err(err)
        }
    }
}

/// Exercises tight-pool refusal strictly before `execute_arrow` (`entries == 0`)
/// and a generous-pool control run on `struct_arr`, returning `(reserved_after,
/// execute_arrow_entries, output_rows)` from the control run.
fn assert_arrow_fallback_tight_refusal_and_control(
    struct_arr: vortex::array::ArrayRef,
    tight_extra_bytes: usize,
    generous_limit: usize,
    ctx: &mut vortex::array::ExecutionCtx,
) -> (usize, usize, usize) {
    use datafusion::error::DataFusionError;

    let raw_schema = Arc::new(Schema::new(vec![
        Field::new("s", DataType::Utf8, false),
        Field::new("v", DataType::Int64, false),
    ]));
    let spec = FusedDistinctSpec {
        group_cols: vec![(0, DataType::Utf8)],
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
    let needed_cols = collect_needed_columns(&spec);
    let initial_scratch = estimate_tile_scratch_bytes(&needed_cols, &raw_schema);

    let err = run_arrow_fallback_once(
        struct_arr.clone(),
        &raw_schema,
        spec.clone(),
        &needed_cols,
        initial_scratch,
        initial_scratch + tight_extra_bytes,
        ctx,
    )
    .expect_err("expanded fallback chunk exceeding tight pool must return ResourcesExhausted");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(super::execute_arrow_entries(), 0);

    run_arrow_fallback_once(
        struct_arr,
        &raw_schema,
        spec,
        &needed_cols,
        initial_scratch,
        generous_limit,
        ctx,
    )
    .expect("generous pool fallback consume succeeds")
}

/// Expansion-sensitive refusal test proving [`consume_distinct_scan_batch`]
/// pre-admits a decoded-size bound against [`FusedReservation`] BEFORE
/// invoking Vortex `execute_arrow` on compressed fallback input (tiny
/// encoded `nbytes()`, huge decoded Arrow size), refuses with
/// `ResourcesExhausted` at `execute_arrow_entries == 0`, and retains the
/// reconciled decoded charge while the fallback chunk lives on a generous
/// pool.
#[test]
fn arrow_fallback_refuses_compressed_expansion_before_execute_arrow() {
    use vortex::array::arrays::ConstantArray;
    use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;
    use vortex::scalar::Scalar;

    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let n = 65_536usize;
    let payload_str = "A".repeat(256);
    let str_const = ConstantArray::new(Scalar::from(payload_str.as_str()), n).into_array();
    let num_prim = PrimitiveArray::new(
        Buffer::from_iter((0..n).map(|i| i64::try_from(i % 16).expect("fits"))),
        Validity::NonNullable,
    );
    let num_bp = bitpack_encode(&num_prim, 4, None, &mut ctx)
        .expect("bitpack")
        .into_array();
    let struct_arr = VortexStructArray::try_new(
        FieldNames::from(["s", "v"]),
        vec![str_const, num_bp],
        n,
        Validity::NonNullable,
    )
    .expect("vortex struct")
    .into_array();
    let encoded_bytes = usize::try_from(struct_arr.nbytes()).expect("fits");
    assert!(encoded_bytes < 64 * 1024);

    let (reserved_after, entries, out_rows) = assert_arrow_fallback_tight_refusal_and_control(
        struct_arr,
        encoded_bytes * 4,
        128 * 1024 * 1024,
        &mut ctx,
    );
    assert_eq!(entries, 1);
    assert!(reserved_after >= n * 256);
    assert_eq!(out_rows, 1);
}

/// Skewed-dictionary refusal test proving [`estimate_vortex_decoded_array_bytes`]
/// bounds `DictArray` expansion by `max_value_bytes * num_rows` rather than
/// average dictionary width: 16,384 rows selecting mostly one 4 KiB entry
/// among 256 dictionary values (255 x 1-byte entries + 1 x 4 KiB entry)
/// must refuse with `ResourcesExhausted` at `execute_arrow_entries() == 0`
/// under a pool larger than the average-width estimate, and succeed with
/// `execute_arrow_entries() > 0` on a generous pool.
#[test]
fn arrow_fallback_refuses_skewed_dictionary_expansion_before_execute_arrow() {
    use vortex::array::arrays::VarBinViewArray;

    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();
    let n = 16_384usize;
    let mut dict_entries: Vec<String> = Vec::with_capacity(256);
    dict_entries.push("X".repeat(4_096));
    for i in 1..256usize {
        dict_entries.push(format!("{i:02x}"));
    }
    let dict_values =
        VarBinViewArray::from_iter_str(dict_entries.iter().map(String::as_str)).into_array();
    let codes: Vec<u64> = (0..n)
        .map(|i| {
            if i < 255 {
                u64::try_from(i + 1).expect("fits")
            } else {
                0
            }
        })
        .collect();
    let codes_arr = PrimitiveArray::new(Buffer::from_iter(codes), Validity::NonNullable);
    let skewed_dict = DictArray::try_new(codes_arr.into_array(), dict_values)
        .expect("skewed dict")
        .into_array();
    let num_col = PrimitiveArray::new(
        Buffer::from_iter((0..n).map(|i| i64::try_from(i % 8).expect("fits"))),
        Validity::NonNullable,
    )
    .into_array();
    let struct_arr = VortexStructArray::try_new(
        FieldNames::from(["s", "v"]),
        vec![skewed_dict, num_col],
        n,
        Validity::NonNullable,
    )
    .expect("vortex struct")
    .into_array();

    let (_reserved_after, entries, out_rows) = assert_arrow_fallback_tight_refusal_and_control(
        struct_arr,
        4 * 1024 * 1024,
        256 * 1024 * 1024,
        &mut ctx,
    );
    assert!(entries > 0);
    assert_eq!(out_rows, 256);
}

/// Builds the 300-row unreferenced-phantom + NULL dictionary slice for Q05 testing.
fn build_q05_unreferenced_slice() -> vortex::array::ArrayRef {
    let dict2 = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: FlatDict {
            offsets: Buffer::from_iter([0u32, 5, 25, 30, 30]),
            bytes: b"gammaphantom_unreferenceddelta".to_vec(),
            is_binary: false,
            is_sorted: false,
            empty_code: Some(3),
        },
        reservation: None,
    }));
    let vals2 = varbin_array_from_retained_flat_dict(dict2, DType::Utf8(Nullability::NonNullable));
    let raw_codes2: Vec<u32> = (0..300)
        .map(|i| match i % 3 {
            0 => 0,
            1 => 2,
            _ => 3,
        })
        .collect();
    let validity2 = Validity::from_iter((0..300).map(|i| i % 5 != 0));
    let codes2 = PrimitiveArray::new(Buffer::from_iter(raw_codes2), validity2).into_array();
    let dict_arr2 = DictArray::try_new(codes2, vals2)
        .expect("dict2")
        .into_array();
    VortexStructArray::try_new(
        FieldNames::from(["phrase"]),
        vec![dict_arr2],
        300,
        Validity::NonNullable,
    )
    .expect("struct2")
    .into_array()
}

/// Proves `Q05` global `COUNT(DISTINCT str)` across multiple Vortex
/// dictionary slices with overlapping strings, empty strings, nulls, and
/// unreferenced phantom dictionary entries produces exact results on both
/// the full-dictionary fast path and the `u64` bitmap fallback path.
#[test]
fn q05_global_dict_distinct_exact_across_full_and_unreferenced_slices_with_nulls_and_empty() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let raw_schema = Arc::new(Schema::new(vec![Field::new(
        "phrase",
        DataType::Utf8,
        true,
    )]));
    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let needed_cols = collect_needed_columns(&spec);
    let mut scratch_res = FusedReservation::new("test_q05_dict", &pool);
    scratch_res
        .sync_exact(estimate_tile_scratch_bytes(&needed_cols, &raw_schema))
        .expect("scratch reserve");
    let mut col_scratches: Vec<ColTileScratch> = needed_cols
        .iter()
        .map(|_| ColTileScratch::default())
        .collect();
    let mut tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
    let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
    let vx_session = VortexSession::empty();
    let mut ctx = vx_session.create_execution_ctx();

    let dict1 = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
        flat: FlatDict {
            offsets: Buffer::from_iter([0u32, 0, 5, 9, 14]),
            bytes: b"alphabetagamma".to_vec(),
            is_binary: false,
            is_sorted: true,
            empty_code: Some(0),
        },
        reservation: None,
    }));
    agg.ingest_global_full_dict(0, &dict1, 400)
        .expect("ingest slice1 full dict");

    let struct2 = build_q05_unreferenced_slice();
    {
        let mut driver = DistinctBatchDriver {
            col_scratches: &mut col_scratches,
            tile_cols: &mut tile_cols,
            scratch_res: &mut scratch_res,
            aggregator: &mut agg,
            ctx: &mut ctx,
            cancel: None,
        };
        consume_distinct_scan_batch(
            &mut driver,
            VortexScanBatch::Vortex(struct2),
            &raw_schema,
            &needed_cols,
        )
        .expect("consume slice2");
    }
    agg.ingest_global_full_dict(0, &dict1, 400)
        .expect("ingest slice1 repeat");

    drop((tile_cols, col_scratches, scratch_res));
    let out = agg.finish_final().expect("finish q05");
    let cnt = out
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("cnt")
        .value(0);
    assert_eq!(cnt, 5);
    assert_eq!(pool.reserved(), 0);
}

/// Writes 1 flat-encoded (non-dict) Vortex file under `sec_b_flat/part-0.vortex`
/// to verify conservative fallback on non-dictionary layouts.
async fn write_section_b_flat_fixture(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    schema: &arrow::datatypes::SchemaRef,
) {
    use object_store::path::Path as ObjPath;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

    let flat_strategy = vortex::file::WriteStrategyBuilder::from_session(session)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default()))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: 0,
                max_len: 0,
            },
            probe_len: 0,
            strings_only: true,
            max_ndv_ratio: Some(0.0),
            max_rows: Some(0),
            sort_values: false,
        })
        .build();
    let flat_vals: Vec<Option<String>> = (0..128)
        .map(|i| (i % 7 != 0).then(|| format!("flat_u_{}", i % 19)))
        .collect();
    let flat_batch = RecordBatch::try_new(
        Arc::clone(schema),
        vec![Arc::new(StringArray::from(flat_vals)) as ArrayRef],
    )
    .expect("flat batch");
    let flat_arr = session
        .arrow()
        .from_arrow_record_batch(flat_batch.clone(), &flat_batch.schema())
        .expect("arrow to vortex");
    let flat_path = ObjPath::from("sec_b_flat/part-0.vortex");
    let mut flat_writer = ObjectStoreWrite::new(Arc::clone(store), &flat_path)
        .await
        .expect("open flat writer");
    session
        .write_options()
        .with_strategy(flat_strategy)
        .write(&mut flat_writer, flat_arr.to_array_stream())
        .await
        .expect("write flat vortex");
    vortex::io::VortexWrite::shutdown(&mut flat_writer)
        .await
        .expect("shutdown flat");
}

/// Writes the 2-file `DictLayout` fixture and 1 flat-encoded file used by
/// Section B's admission/denial matrix, returning `(expected_all,
/// expected_non_empty)` distinct counts and the `DictLayout` write strategy.
async fn write_section_b_matrix_fixtures(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    schema: &arrow::datatypes::SchemaRef,
) -> (usize, usize, Arc<dyn vortex::layout::LayoutStrategy>) {
    use std::collections::HashSet;

    use object_store::path::Path as ObjPath;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

    let dict_strategy = vortex::file::WriteStrategyBuilder::from_session(session)
        .with_row_block_size(8_192)
        .with_segment_row_multiple(8_192)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default()))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: 64 << 20,
                max_len: 8_192,
            },
            probe_len: 8_192,
            strings_only: true,
            max_ndv_ratio: Some(0.65),
            max_rows: Some(131_072),
            sort_values: true,
        })
        .build();

    let mut expected_all: HashSet<String> = HashSet::new();
    let mut expected_non_empty: HashSet<String> = HashSet::new();
    let vocab_file0 = ["", "alpha", "beta", "gamma", "shared_x", "shared_y"];
    let vocab_file1 = ["", "shared_x", "shared_y", "delta", "epsilon", "zeta"];
    for (file_idx, vocab) in [&vocab_file0[..], &vocab_file1[..]].into_iter().enumerate() {
        let n = 70_000usize;
        let mut vals: Vec<Option<&str>> = Vec::with_capacity(n);
        for i in 0..n {
            if i % 13 == 0 {
                vals.push(None);
            } else {
                let s = if file_idx == 0 && i < 5 {
                    vocab[1]
                } else {
                    vocab[i % vocab.len()]
                };
                expected_all.insert(s.to_owned());
                if !s.is_empty() {
                    expected_non_empty.insert(s.to_owned());
                }
                vals.push(Some(s));
            }
        }
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![Arc::new(StringArray::from(vals)) as ArrayRef],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("sec_b_dict/part-{file_idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .with_strategy(Arc::clone(&dict_strategy))
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");
    }

    write_section_b_flat_fixture(store, session, schema).await;
    (expected_all.len(), expected_non_empty.len(), dict_strategy)
}

/// Runs one Section B SQL query against `prefix` and returns `(distinct_count,
/// admitted_files, fallback_files, scan_opens)`, asserting pool settlement.
async fn run_section_b_query(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    schema: &arrow::datatypes::SchemaRef,
    prefix: &str,
    sql: &str,
) -> (i64, usize, usize, usize) {
    use std::sync::atomic::Ordering as AtomicOrdering;

    use datafusion::physical_plan::collect;

    use crate::oracle::fused::planner::fuse_vortex_plans;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let ctx = make_vortex_listing_ctx(
        Arc::clone(store),
        session,
        Arc::clone(schema),
        "memory://sec-b/",
        &format!("memory://sec-b/{prefix}/"),
        2,
        Arc::clone(&pool),
    );
    let plan = fuse_vortex_plans(
        ctx.sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    assert!(plan_contains_fused_distinct(&plan));
    let probe = ParallelScanProbe::with_overlap_barrier(1);
    let batches = collect(attach_scan_probe(plan, &probe), ctx.task_ctx())
        .await
        .expect("execute");
    let got = batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    drop(batches);
    assert_eq!(pool.reserved(), 0);
    (
        got,
        probe.full_dict_files_admitted.load(AtomicOrdering::SeqCst),
        probe.fallback_file_count(),
        probe.scan_opens.load(AtomicOrdering::SeqCst),
    )
}

/// Verifies Section B denial cases 3 and 4: partial `VortexAccessPlan` row
/// range and partial byte range (`file.range.is_some()`).
async fn assert_section_b_range_denials(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    schema: &arrow::datatypes::SchemaRef,
) {
    use std::sync::atomic::Ordering as AtomicOrdering;

    use datafusion::datasource::listing::{FileRange, PartitionedFile};
    use datafusion::physical_plan::collect;
    use object_store::ObjectStoreExt as _;
    use object_store::path::Path as ObjPath;
    use vortex_datafusion::VortexAccessPlan;

    use crate::oracle::fused::planner::fuse_vortex_plans;

    let pool_range: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let ctx_range = make_vortex_listing_ctx(
        Arc::clone(store),
        session,
        Arc::clone(schema),
        "memory://sec-b/",
        "memory://sec-b/sec_b_dict/",
        2,
        Arc::clone(&pool_range),
    );
    let raw_plan = fuse_vortex_plans(
        ctx_range
            .sql("SELECT COUNT(DISTINCT phrase) FROM t")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    let orig_exec = find_fused_distinct(&raw_plan).expect("plan contains FusedDistinctRidersExec");
    let mut narrowed_spec = (**orig_exec.spec()).clone();
    let meta0 = store
        .head(&ObjPath::from("sec_b_dict/part-0.vortex"))
        .await
        .expect("head part-0");
    let mut pf_access = PartitionedFile::from(meta0.clone());
    pf_access
        .extensions
        .insert(VortexAccessPlan::default().with_row_ranges(std::iter::once(0..5).collect()));
    narrowed_spec.file_scan_config.file_groups = vec![
        datafusion::datasource::physical_plan::FileGroup::new(vec![pf_access]),
    ];
    let probe_access = ParallelScanProbe::with_overlap_barrier(1);
    let narrowed_exec: Arc<dyn datafusion::physical_plan::ExecutionPlan> =
        FusedDistinctRidersExec::from_spec(narrowed_spec)
            .with_scan_probe(Arc::clone(&probe_access));
    let batches_r = collect(narrowed_exec, ctx_range.task_ctx())
        .await
        .expect("execute narrowed");
    let got_narrow = batches_r[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(got_narrow, 1);
    assert_eq!(
        probe_access
            .full_dict_files_admitted
            .load(AtomicOrdering::SeqCst),
        0
    );
    assert_eq!(probe_access.fallback_file_count(), 1);
    drop(batches_r);
    assert_eq!(pool_range.reserved(), 0);

    let mut pf_byte_range = PartitionedFile::from(meta0);
    pf_byte_range.range = Some(FileRange { start: 0, end: 128 });
    let mut scratch_res = FusedReservation::new("test_byte_range", &pool_range);
    let mut agg_range = FusedDistinctAggregator::new(
        orig_exec.spec().distinct_spec.clone(),
        Arc::clone(&pool_range),
        None,
    );
    let mut exec_ctx = session.create_execution_ctx();
    let admission_byte_range = super::try_ingest_file_full_dict_domain(
        &pf_byte_range,
        schema.field(0),
        store,
        &mut scratch_res,
        &mut agg_range,
        &mut exec_ctx,
        None,
    )
    .await
    .expect("byte range check");
    assert!(!admission_byte_range.is_admitted());
    drop((agg_range, scratch_res));
    assert_eq!(pool_range.reserved(), 0);
}

/// Verifies Section B denial case 6: nullable ancestor `StructLayout` returns
/// `false` from `collect_column_full_dict_slices`.
async fn assert_section_b_nullable_struct_denial(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    dict_strategy: Arc<dyn vortex::layout::LayoutStrategy>,
) {
    use datafusion::datasource::listing::PartitionedFile;
    use object_store::ObjectStoreExt as _;
    use object_store::path::Path as ObjPath;
    use vortex::io::object_store::ObjectStoreWrite;

    let nullable_phrase =
        vortex::array::arrays::VarBinViewArray::from_iter_str(["a", "b", "a", "b"]).into_array();
    let nullable_struct = VortexStructArray::try_new(
        FieldNames::from(["phrase"]),
        vec![nullable_phrase],
        4,
        Validity::from_iter([true, false, true, true]),
    )
    .expect("nullable struct")
    .into_array();
    let nullable_path = ObjPath::from("sec_b_nullable_struct/part-0.vortex");
    let mut null_writer = ObjectStoreWrite::new(Arc::clone(store), &nullable_path)
        .await
        .expect("open nullable struct writer");
    session
        .write_options()
        .with_strategy(dict_strategy)
        .write(&mut null_writer, nullable_struct.to_array_stream())
        .await
        .expect("write nullable struct vortex");
    vortex::io::VortexWrite::shutdown(&mut null_writer)
        .await
        .expect("shutdown nullable struct");
    let nullable_meta = store.head(&nullable_path).await.expect("head nullable");
    let opened_nullable = crate::oracle::vortex_scan::open_session_vortex_file(
        session,
        store,
        &PartitionedFile::from(nullable_meta),
    )
    .await
    .expect("open nullable struct file");
    let mut out_slices = Vec::new();
    assert!(!super::collect_column_full_dict_slices(
        opened_nullable.footer().layout(),
        "phrase",
        &mut out_slices
    ));
    assert!(out_slices.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn section_b_full_dict_domain_admission_and_denial_matrix() {
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![Field::new(
        "phrase",
        DataType::Utf8,
        true,
    )]));
    let (expected_all, expected_non_empty, dict_strategy) =
        write_section_b_matrix_fixtures(&store, &session, &schema).await;

    let (got_all, admitted, fallback, _) = run_section_b_query(
        &store,
        &session,
        &schema,
        "sec_b_dict",
        "SELECT COUNT(DISTINCT phrase) FROM t",
    )
    .await;
    assert_eq!(got_all, i64::try_from(expected_all).expect("fits"));
    assert_eq!(admitted, 2);
    assert_eq!(fallback, 0);

    let (got_non_empty, admitted_f, fallback_f, _) = run_section_b_query(
        &store,
        &session,
        &schema,
        "sec_b_dict",
        "SELECT COUNT(DISTINCT phrase) FROM t WHERE phrase <> ''",
    )
    .await;
    assert_eq!(
        got_non_empty,
        i64::try_from(expected_non_empty).expect("fits")
    );
    assert_eq!(admitted_f, 0);
    assert_eq!(fallback_f, 2);

    assert_section_b_range_denials(&store, &session, &schema).await;
    assert_section_b_nullable_struct_denial(&store, &session, dict_strategy).await;

    let (got_flat, admitted_flat, fallback_flat, opens_flat) = run_section_b_query(
        &store,
        &session,
        &schema,
        "sec_b_flat",
        "SELECT COUNT(DISTINCT phrase) FROM t",
    )
    .await;
    assert_eq!(got_flat, 19);
    assert_eq!(admitted_flat, 0);
    assert_eq!(fallback_flat, 1);
    assert_eq!(opens_flat, 1);
}

/// Writes an unsorted `DictLayout` file (2,000 distinct 64-byte strings across
/// 16,384 rows) and returns its [`PartitionedFile`] handle.
async fn write_section_b_unsorted_dict_file(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    schema: &arrow::datatypes::SchemaRef,
) -> datafusion::datasource::listing::PartitionedFile {
    use datafusion::datasource::listing::PartitionedFile;
    use object_store::ObjectStoreExt as _;
    use object_store::path::Path as ObjPath;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

    let dict_strategy = vortex::file::WriteStrategyBuilder::from_session(session)
        .with_row_block_size(8_192)
        .with_segment_row_multiple(8_192)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default()))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: 64 << 20,
                max_len: 8_192,
            },
            probe_len: 8_192,
            strings_only: true,
            max_ndv_ratio: Some(0.65),
            max_rows: Some(65_536),
            sort_values: false,
        })
        .build();
    let vals: Vec<Option<String>> = (0..16_384usize)
        .map(|i| Some(format!("payload_entry_{:04}_{:0>44}", i % 2_000, i % 2_000)))
        .collect();
    let batch = RecordBatch::try_new(
        Arc::clone(schema),
        vec![Arc::new(StringArray::from(vals)) as ArrayRef],
    )
    .expect("batch");
    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let path = ObjPath::from("sec_b_oom/part-0.vortex");
    let mut writer = ObjectStoreWrite::new(Arc::clone(store), &path)
        .await
        .expect("open writer");
    session
        .write_options()
        .with_strategy(dict_strategy)
        .write(&mut writer, arr.to_array_stream())
        .await
        .expect("write vortex");
    vortex::io::VortexWrite::shutdown(&mut writer)
        .await
        .expect("shutdown");
    PartitionedFile::from(store.head(&path).await.expect("head"))
}

/// Section B cache-refusal + tight-budget OOM test: attaches a 0-byte
/// (refusal) [`crate::storage::DecodedOnPairCache`] to the `VortexSession`,
/// runs `try_ingest_file_full_dict_domain` against a real `DictLayout`
/// file (`all_values_referenced == true`, unsorted so `values` goes through
/// the `DecodedOnPairCache` path rather than `FrontCodedDictSession`), and
/// proves that a tight query memory pool refuses with
/// `DataFusionError::ResourcesExhausted` BEFORE/DURING uncached decode and
/// settles `pool.reserved() == 0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn section_b_full_dict_domain_cache_refusal_tight_budget_oom_settles_zero() {
    use datafusion::error::DataFusionError;
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let zero_cache = Arc::new(crate::storage::DecodedOnPairCache::new(0, None));
    let session = crate::oracle::vortex_scan::with_session_decoded_onpair_cache(
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current()),
        Arc::clone(&zero_cache),
    );
    let schema = Arc::new(Schema::new(vec![Field::new(
        "phrase",
        DataType::Utf8,
        true,
    )]));
    let pf = write_section_b_unsorted_dict_file(&store, &session, &schema).await;

    let spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            data_type: DataType::Utf8,
            val_kind: DistinctValKind::Bytes,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };

    let stats_before_oom = zero_cache.stats();
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
    let mut tight_scratch = FusedReservation::new("test_sec_b_oom", &tight_pool);
    let mut tight_agg = FusedDistinctAggregator::new(spec.clone(), Arc::clone(&tight_pool), None);
    let mut exec_ctx = session.create_execution_ctx();
    let err = super::try_ingest_file_full_dict_domain(
        &pf,
        schema.field(0),
        &store,
        &mut tight_scratch,
        &mut tight_agg,
        &mut exec_ctx,
        None,
    )
    .await
    .expect_err("cache refusal + tight query pool must fail with ResourcesExhausted");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    let stats_after_oom = zero_cache.stats();
    assert_eq!(
        stats_after_oom.decoded_misses,
        stats_before_oom.decoded_misses
    );
    assert_eq!(stats_after_oom.decoded_hits, stats_before_oom.decoded_hits);
    drop((tight_agg, tight_scratch));
    assert_eq!(tight_pool.reserved(), 0);

    let generous_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let mut gen_scratch = FusedReservation::new("test_sec_b_gen", &generous_pool);
    let mut gen_agg = FusedDistinctAggregator::new(spec, Arc::clone(&generous_pool), None);
    let admission = super::try_ingest_file_full_dict_domain(
        &pf,
        schema.field(0),
        &store,
        &mut gen_scratch,
        &mut gen_agg,
        &mut exec_ctx,
        None,
    )
    .await
    .expect("generous pool succeeds even under cache refusal");
    assert!(admission.is_admitted());
    drop(gen_scratch);
    let out = gen_agg.finish_final().expect("finish");
    assert_eq!(
        out.column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0),
        2_000
    );
    drop(out);
    assert_eq!(generous_pool.reserved(), 0);
}

/// Writes a sorted `DictLayout` file with `dict_len` unique strings over
/// `num_rows` rows into `store` at `path`, returning its byte size.
async fn write_coalesce_dict_fixture(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    path: &str,
    dict_len: usize,
    num_rows: usize,
) -> u64 {
    use object_store::ObjectStoreExt as _;
    use object_store::path::Path as ObjPath;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{
        DictArray, PrimitiveArray, StructArray as VxStruct, VarBinViewArray,
    };
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::dtype::FieldNames;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

    let unique_vals: Vec<String> = (0..dict_len)
        .map(|i| format!("user_phrase_{i:04}"))
        .collect();
    let vals_arr =
        VarBinViewArray::from_iter_str(unique_vals.iter().map(String::as_str)).into_array();
    let codes: Vec<u32> = (0..num_rows)
        .map(|r| u32::try_from(r % dict_len).expect("fits u32"))
        .collect();
    let codes_arr =
        PrimitiveArray::new(Buffer::from_iter(codes), Validity::NonNullable).into_array();
    let dict_arr = DictArray::try_new(codes_arr, vals_arr)
        .expect("dict")
        .into_array();
    let struct_arr = VxStruct::try_new(
        FieldNames::from(["phrase"]),
        vec![dict_arr],
        num_rows,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();

    let dict_strategy = vortex::file::WriteStrategyBuilder::from_session(session)
        .with_row_block_size(4_096)
        .with_segment_row_multiple(4_096)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default()))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: 64 << 20,
                max_len: 8_192,
            },
            probe_len: 4_096,
            strings_only: true,
            max_ndv_ratio: Some(0.65),
            max_rows: Some(131_072),
            sort_values: true,
        })
        .build();

    let mut bytes = Vec::new();
    session
        .write_options()
        .with_strategy(dict_strategy)
        .write(&mut bytes, struct_arr.to_array_stream())
        .await
        .expect("write dict vortex");
    let file_size = u64::try_from(bytes.len()).expect("fits u64");
    store
        .put(&ObjPath::from(path), bytes.into())
        .await
        .expect("put");
    file_size
}

/// Builds a `SessionContext` bound to `store_url` with `target_partitions` and
/// `pool` (without registering a listing table).
fn make_raw_store_ctx(
    store_url: &str,
    store: Arc<dyn object_store::ObjectStore>,
    pool: Arc<dyn MemoryPool>,
    target_partitions: usize,
) -> datafusion::prelude::SessionContext {
    use datafusion::execution::SessionStateBuilder;
    use datafusion::execution::object_store::ObjectStoreUrl;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::prelude::{SessionConfig, SessionContext};

    let runtime = Arc::new(
        RuntimeEnvBuilder::new()
            .with_memory_pool(pool)
            .build()
            .expect("runtime"),
    );
    runtime.register_object_store(
        ObjectStoreUrl::parse(store_url).expect("url").as_ref(),
        store,
    );
    let state = SessionStateBuilder::new()
        .with_default_features()
        .with_config(SessionConfig::new().with_target_partitions(target_partitions))
        .with_runtime_env(runtime)
        .build();
    SessionContext::new_with_state(state)
}

/// Builds a [`FusedDistinctRidersExec`] whose `FileScanConfig` splits `path`
/// (`0..file_size`) into 4 contiguous byte-range `FileGroup`s.
fn build_coalesced_four_slice_exec(
    session: VortexSession,
    path: &str,
    file_size: u64,
    probe: Arc<ParallelScanProbe>,
) -> Arc<FusedDistinctRidersExec> {
    use datafusion::datasource::listing::{FileRange, PartitionedFile};
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder, FileSource};
    use datafusion::execution::object_store::ObjectStoreUrl;
    use vortex_datafusion::VortexSource;

    use super::FusedDistinctRidersSpec;
    use crate::oracle::fused::distinct::{DistinctColSpec, DistinctValKind, FusedDistinctSpec};
    use crate::oracle::fused::spec::AggregateOutputMode;

    let file_size_i64 = i64::try_from(file_size).expect("fits i64");
    assert!(file_size_i64 >= 4);
    let (a, b, c) = (
        file_size_i64 / 4,
        file_size_i64 / 2,
        (file_size_i64 * 3) / 4,
    );
    let make_slice = |start: i64, end: i64| {
        let mut pf = PartitionedFile::new(path, file_size);
        pf.range = Some(FileRange { start, end });
        pf
    };
    let file_groups = vec![
        FileGroup::new(vec![make_slice(0, a)]),
        FileGroup::new(vec![make_slice(a, b)]),
        FileGroup::new(vec![make_slice(b, c)]),
        FileGroup::new(vec![make_slice(c, file_size_i64)]),
    ];
    let raw_schema = Arc::new(Schema::new(vec![Field::new(
        "phrase",
        DataType::Utf8,
        false,
    )]));
    let vortex_source = Arc::new(VortexSource::new(Arc::clone(&raw_schema).into(), session));
    let fsc = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://coalesce-q05").expect("url"),
        Arc::clone(&vortex_source) as Arc<dyn FileSource>,
    )
    .with_file_groups(file_groups)
    .build();
    FusedDistinctRidersExec::from_spec(FusedDistinctRidersSpec {
        file_scan_config: fsc,
        vortex_source,
        raw_schema,
        distinct_spec: FusedDistinctSpec {
            group_cols: Vec::new(),
            distincts: vec![DistinctColSpec {
                col_idx: 0,
                val_kind: DistinctValKind::Bytes,
                data_type: DataType::Utf8,
            }],
            riders: Vec::new(),
            output_mode: AggregateOutputMode::Single,
        },
        output_col_remap: vec![0],
        rider_empty_is_null: Vec::new(),
        output_schema: Arc::new(Schema::new(vec![Field::new("cnt", DataType::Int64, false)])),
        has_filter: false,
    })
    .with_scan_probe(probe)
}

/// Verifies that when DataFusion's `repartition_file_scans` splits a single
/// `DictLayout` file into 4 contiguous `0..size` byte ranges (`0..a`,
/// `a..b`, `b..c`, `c..size`), `FusedDistinctRidersExec` coalesces them
/// back into one whole file (`range: None`) so Section B's
/// `try_ingest_file_full_dict_domain` fires with `files_opened == 1` and
/// `hashes_computed == dict_len` (not a full row scan).
///
/// # Panics
///
/// Panics if fixture construction, execution, or metric/count assertions fail.
#[tokio::test]
async fn coalesced_contiguous_byte_ranges_admit_full_dict_domain_single_open() {
    use std::sync::atomic::Ordering as AtomicOrdering;

    use datafusion::physical_plan::{ExecutionPlan, collect};
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

    use crate::oracle::profile::{FILES_OPENED_METRIC, HASHES_COMPUTED_METRIC, SCANS_BUILT_METRIC};
    use crate::oracle::vortex_scan::oracle_vortex_session;

    let session = oracle_vortex_session();
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let dict_len = 64_usize;
    let path = "coalesce_q05/part-0.vortex";
    let file_size = write_coalesce_dict_fixture(&store, &session, path, dict_len, 4_096).await;

    let probe = ParallelScanProbe::with_overlap_barrier(1);
    let exec = build_coalesced_four_slice_exec(session, path, file_size, Arc::clone(&probe));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let ctx = make_raw_store_ctx("memory://coalesce-q05", store, Arc::clone(&pool), 4);
    let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, ctx.task_ctx())
        .await
        .expect("collect");
    assert_eq!(batches.len(), 1);
    assert_eq!(
        batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64")
            .value(0),
        i64::try_from(dict_len).expect("fits i64")
    );
    assert_eq!(
        probe.full_dict_files_admitted.load(AtomicOrdering::SeqCst),
        1
    );
    assert_eq!(probe.fallback_file_count(), 0);
    let metrics = exec.metrics().expect("metrics");
    assert_eq!(
        metrics
            .sum_by_name(FILES_OPENED_METRIC)
            .map(|m| m.as_usize()),
        Some(1)
    );
    assert_eq!(
        metrics
            .sum_by_name(SCANS_BUILT_METRIC)
            .map(|m| m.as_usize()),
        Some(1)
    );
    assert_eq!(
        metrics
            .sum_by_name(HASHES_COMPUTED_METRIC)
            .map(|m| m.as_usize()),
        Some(dict_len)
    );
    drop(batches);
    assert_eq!(pool.reserved(), 0);
}

/// Writes an uncompressed `> 8 MiB` flat `i64` Vortex file with `num_rows`
/// unique IDs into `store` at `path`, returning its byte size.
async fn write_flat_multi_morsel_i64_file(
    store: &Arc<dyn object_store::ObjectStore>,
    session: &VortexSession,
    path: &str,
    num_rows: usize,
) -> u64 {
    use object_store::ObjectStoreExt as _;
    use object_store::path::Path as ObjPath;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, StructArray as VxStruct};
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::dtype::FieldNames;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::LayoutStrategy;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::struct_::writer::StructStrategy;

    let ids: Vec<i64> = (0..i64::try_from(num_rows).expect("fits i64")).collect();
    let col_arr = PrimitiveArray::new(Buffer::from_iter(ids), Validity::NonNullable).into_array();
    let struct_arr = VxStruct::try_new(
        FieldNames::from(["user_id"]),
        vec![col_arr],
        num_rows,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
    let root_strat: Arc<dyn LayoutStrategy> =
        Arc::new(StructStrategy::new(Arc::clone(&flat), Arc::clone(&flat)));
    let mut bytes = Vec::new();
    session
        .write_options()
        .with_strategy(root_strat)
        .write(&mut bytes, struct_arr.to_array_stream())
        .await
        .expect("write flat vortex");
    let file_size = u64::try_from(bytes.len()).expect("fits u64");
    assert!(file_size >= 8 * 1024 * 1024);
    store
        .put(&ObjPath::from(path), bytes.into())
        .await
        .expect("put");
    file_size
}

/// Executes one single-file multi-morsel `FusedDistinctRidersExec` case and
/// asserts exact row count, spawned worker lower bound, scan-open parity, and
/// zero memory-pool settlement.
async fn assert_single_file_multi_morsel_case(
    pf: datafusion::datasource::listing::PartitionedFile,
    vortex_source: &Arc<vortex_datafusion::VortexSource>,
    raw_schema: &arrow::datatypes::SchemaRef,
    ctx: &datafusion::prelude::SessionContext,
    pool: &Arc<dyn MemoryPool>,
    num_rows: usize,
    min_workers: usize,
) {
    use std::sync::atomic::Ordering as AtomicOrdering;

    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder, FileSource};
    use datafusion::execution::object_store::ObjectStoreUrl;
    use datafusion::physical_plan::{ExecutionPlan, collect};

    use super::FusedDistinctRidersSpec;
    use crate::oracle::fused::distinct::{DistinctColSpec, DistinctValKind, FusedDistinctSpec};
    use crate::oracle::fused::spec::AggregateOutputMode;
    use crate::oracle::profile::SCANS_BUILT_METRIC;

    let fsc = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://multi-morsel-single").expect("url"),
        Arc::clone(vortex_source) as Arc<dyn FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![pf])])
    .build();
    let probe = ParallelScanProbe::with_overlap_barrier(1);
    let exec = FusedDistinctRidersExec::from_spec(FusedDistinctRidersSpec {
        file_scan_config: fsc,
        vortex_source: Arc::clone(vortex_source),
        raw_schema: Arc::clone(raw_schema),
        distinct_spec: FusedDistinctSpec {
            group_cols: Vec::new(),
            distincts: vec![DistinctColSpec {
                col_idx: 0,
                val_kind: DistinctValKind::I64,
                data_type: DataType::Int64,
            }],
            riders: Vec::new(),
            output_mode: AggregateOutputMode::Single,
        },
        output_col_remap: vec![0],
        rider_empty_is_null: Vec::new(),
        output_schema: Arc::new(Schema::new(vec![Field::new("cnt", DataType::Int64, false)])),
        has_filter: false,
    })
    .with_scan_probe(Arc::clone(&probe));

    let batches = collect(exec.clone() as Arc<dyn ExecutionPlan>, ctx.task_ctx())
        .await
        .expect("collect multi-morsel");
    let got = batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(got, i64::try_from(num_rows).expect("fits i64"));
    assert!(probe.workers_spawned() >= min_workers);
    let opens = probe.scan_opens.load(AtomicOrdering::SeqCst);
    assert_eq!(probe.fallback_file_count(), 1);
    assert!(opens >= probe.workers_spawned());
    assert_eq!(
        exec.metrics()
            .expect("metrics")
            .sum_by_name(SCANS_BUILT_METRIC)
            .expect("scans")
            .as_usize(),
        opens
    );
    drop((exec, batches));
    assert_eq!(pool.reserved(), 0);
}

/// Regression test verifying that a single multi-morsel file
/// (`total_files == 1`) with `target_partitions = 4` spawns a worker for
/// every seeded morsel (both byte-range morsels on an `> 8 MiB` file and
/// `VortexAccessPlan` row-range morsels) and never drops rows from
/// unconsumed seeds.
///
/// # Panics
///
/// Panics if fixture construction, execution, or exact distinct-count
/// assertions fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_multi_morsel_file_consumes_all_seeded_morsels_without_dropping_rows() {
    use datafusion::datasource::listing::PartitionedFile;
    use object_store::ObjectStore;
    use object_store::memory::InMemory;
    use vortex_datafusion::{VortexAccessPlan, VortexSource};

    use crate::oracle::vortex_scan::oracle_vortex_session;

    let session = oracle_vortex_session();
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let num_rows = 1_050_000_usize;
    let path = "multi_morsel_single/part-0.vortex";
    let file_size = write_flat_multi_morsel_i64_file(&store, &session, path, num_rows).await;

    let raw_schema = Arc::new(Schema::new(vec![Field::new(
        "user_id",
        DataType::Int64,
        false,
    )]));
    let vortex_source = Arc::new(VortexSource::new(Arc::clone(&raw_schema).into(), session));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
    let ctx = make_raw_store_ctx("memory://multi-morsel-single", store, Arc::clone(&pool), 4);

    assert_single_file_multi_morsel_case(
        PartitionedFile::new(path, file_size),
        &vortex_source,
        &raw_schema,
        &ctx,
        &pool,
        num_rows,
        2,
    )
    .await;

    let mut pf_row = PartitionedFile::new(path, file_size);
    pf_row.extensions.insert(
        VortexAccessPlan::default().with_row_range(0..u64::try_from(num_rows).expect("u64")),
    );
    assert_single_file_multi_morsel_case(
        pf_row,
        &vortex_source,
        &raw_schema,
        &ctx,
        &pool,
        num_rows,
        4,
    )
    .await;
}

/// Regression test proving [`resolve_dict_values_backing`] preserves SQL
/// `NULL` dictionary entries when a cached or uncached [`RetainedFlatDict`]
/// carries nulls (`has_nulls() == true`) by routing to
/// [`ResolvedDictBacking::VarBinView`] instead of all-valid `Flat`.
///
/// # Panics
///
/// Panics if fixture construction, backing resolution, nullability checks,
/// or memory pool settlement assertions fail.
#[test]
fn resolve_dict_values_backing_preserves_nulls_for_nullable_flat_dict() {
    use vortex::array::arrays::VarBin;
    use vortex::buffer::{BitBuffer, Buffer};
    use vortex::dtype::Nullability;

    use super::{ResolvedDictBacking, resolve_dict_values_backing};
    use crate::oracle::vortex_scan::{oracle_vortex_session, with_session_decoded_onpair_cache};
    use crate::storage::DecodedOnPairCache;
    use crate::storage::file_cache::{
        FlatDict, NullableFlatDict, RetainedFlatDict, UncachedNullableFlatDictReservation,
        varbin_array_from_retained_flat_dict,
    };

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024 * 1024));
    let onpair_cache = Arc::new(DecodedOnPairCache::new(4 * 1024 * 1024, None));
    let session = with_session_decoded_onpair_cache(oracle_vortex_session(), onpair_cache);
    let mut ctx = session.create_execution_ctx();

    // Build a nullable RetainedFlatDict where entry 0 is NULL and entries
    // 1..3 are "alpha", "beta".
    let flat = FlatDict {
        offsets: Buffer::from_iter([0u32, 0, 5, 9]),
        bytes: b"alphabeta".to_vec(),
        is_sorted: false,
        empty_code: None,
        is_binary: false,
    };
    let validity = BitBuffer::from_iter([false, true, true]);
    let nullable_retained =
        RetainedFlatDict::UncachedNullable(Arc::new(UncachedNullableFlatDictReservation {
            dict: NullableFlatDict {
                flat,
                validity: Some(validity),
            },
            reservation: None,
        }));
    assert!(nullable_retained.has_nulls());

    let values_arr =
        varbin_array_from_retained_flat_dict(nullable_retained, DType::Utf8(Nullability::Nullable));
    assert!(values_arr.as_opt::<VarBin>().is_some());
    let target_field = Field::new("phrase", DataType::Utf8, true);

    let mut scratch_res = FusedReservation::new("test_nullable_flat_dict_resolver", &pool);
    let mut prepared_aux = 0usize;
    let backing = resolve_dict_values_backing(
        &values_arr,
        &target_field,
        &mut super::DictBackingBudget {
            live_base_bytes: 0,
            prepared_aux_total: &mut prepared_aux,
            scratch_res: &mut scratch_res,
        },
        &mut ctx,
        None,
        false,
    )
    .expect("resolve nullable dict backing")
    .expect("utf8 dict values must resolve");

    match backing {
        ResolvedDictBacking::VarBinView { dict, validity } => {
            assert_eq!(dict.len(), 3);
            assert!(!validity.value(0), "entry 0 must remain NULL");
            assert!(validity.value(1), "entry 1 must remain valid");
            assert!(validity.value(2), "entry 2 must remain valid");
            assert_eq!(dict.bytes_at(1), b"alpha");
            assert_eq!(dict.bytes_at(2), b"beta");
        }
        ResolvedDictBacking::Flat(_) | ResolvedDictBacking::FrontCoded(_) => {
            panic!(
                "nullable RetainedFlatDict must not select all-valid Flat or FrontCoded backing"
            );
        }
    }
    drop(scratch_res);
    assert_eq!(pool.reserved(), 0);
}
