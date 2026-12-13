/// Proves end-to-end SQL planning activates `try_push_distinct_top_k` for
/// `ORDER BY u DESC LIMIT 10`, `ORDER BY u DESC, grp ASC LIMIT 10 OFFSET 2`,
/// and a reordering/literal `ProjectionExec` between `AggregateExec` and
/// `SortExec`, matches unfused DataFusion identically, AND retains the
/// emitted output batch's [`FusedReservation`] in the stream state until
/// drained or dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sql_planned_distinct_top_k_projection_and_stream_output_reservation() {
    use arrow::array::Int32Array;
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::{ExecutionPlan, collect};
    use datafusion::prelude::{SessionConfig, SessionContext};
    use futures_util::StreamExt as _;
    use object_store::ObjectStore;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex_datafusion::VortexFormat;

    use crate::oracle::fused::merge::DistinctTopKOrderBy;
    use crate::oracle::fused::planner::fuse_vortex_plans;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int32, false),
        Field::new("uid", DataType::Int64, false),
        Field::new("val", DataType::Int64, false),
    ]));

    // Write 2 Vortex files covering 60 groups with varying distinct counts.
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
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(grps)) as ArrayRef,
                Arc::new(Int64Array::from(uids)) as ArrayRef,
                Arc::new(Int64Array::from(vals)) as ArrayRef,
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("sql_topk/part-{file_idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");
    }

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let rt = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("rt");
    rt.register_object_store(
        &Url::parse("memory://sql-topk/").expect("url"),
        Arc::clone(&store),
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), rt);
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(
                ListingTableUrl::parse("memory://sql-topk/sql_topk/").expect("url"),
            )
            .with_listing_options(
                ListingOptions::new(Arc::new(VortexFormat::new(session)))
                    .with_file_extension(".vortex"),
            )
            .with_schema(schema),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");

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
        let base_plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("base plan");
        let fused_plan = fuse_vortex_plans(Arc::clone(&base_plan));
        let exec = find_fused_distinct(&fused_plan).unwrap_or_else(|| {
            panic!(
                "expected FusedDistinctRidersExec for SQL: {sql}\nplan:\n{}",
                datafusion::physical_plan::displayable(fused_plan.as_ref()).indent(true)
            )
        });
        let tk = exec.top_k().unwrap_or_else(|| {
            panic!(
                "expected try_push_distinct_top_k to populate top_k for SQL: {sql}\nplan:\n{}",
                datafusion::physical_plan::displayable(fused_plan.as_ref()).indent(true)
            )
        });
        assert_eq!(
            tk.limit, expected_pushed_limit,
            "unexpected pushed top_k limit for SQL: {sql}"
        );
        assert_eq!(tk.order_by, DistinctTopKOrderBy::DistinctCount(0));
        assert!(tk.descending);

        let expected = collect(base_plan, ctx.task_ctx())
            .await
            .expect("collect unfused");
        let actual = collect(fused_plan, ctx.task_ctx())
            .await
            .expect("collect fused");
        let actual_rows: usize = actual.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(actual_rows, expected_out_rows);
        let exp_fmt = arrow::util::pretty::pretty_format_batches(&expected)
            .expect("format expected")
            .to_string();
        let act_fmt = arrow::util::pretty::pretty_format_batches(&actual)
            .expect("format actual")
            .to_string();
        assert_eq!(act_fmt, exp_fmt, "exact ordered output mismatch for: {sql}");
        assert_eq!(pool.reserved(), 0);
    }

    // Verify FusedDistinctRidersExec::execute retains its emitted output
    // batch FusedReservation in the stream state until the stream is
    // drained/dropped.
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
    assert!(
        batch.get_array_memory_size() > 0,
        "emitted batch must have non-zero Arrow memory size"
    );
    assert!(
        pool.reserved() >= batch.get_array_memory_size(),
        "stream state must retain emitted output batch FusedReservation until drained/dropped (reserved={}, batch={})",
        pool.reserved(),
        batch.get_array_memory_size()
    );
    assert!(stream.next().await.is_none());
    drop(stream);
    assert_eq!(
        pool.reserved(),
        0,
        "dropping/draining stream must settle output FusedReservation to 0"
    );
}

/// Non-vacuity self-test proving [`TileColsScratch::with_lanes`] executes
/// both lane setup and lane recycling inside
/// [`crate::oracle::fused::test_support::WorkerAllocScope`] (while keeping
/// legitimate aggregator state growth inside the closure outside the scope)
/// so any heap allocation injected into lane setup or recycling is caught.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tile_cols_scratch_worker_alloc_scope_catches_setup_and_recycle_allocations() {
    use crate::oracle::fused::test_support::WorkerAllocScope;

    // 1. Pre-sized scratch performs 0 allocations in setup & recycle, while
    //    aggregator growth inside the closure remains outside the scope.
    let mut sized = TileColsScratch::with_capacity(4);
    let scope = WorkerAllocScope::enter().await;
    sized.with_lanes(4, |lanes| {
        let _agg_growth = std::hint::black_box(Vec::<u8>::with_capacity(256));
        lanes[0] = None;
    });
    assert_eq!(scope.observed_spans(), 2, "setup + recycle spans must run");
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

/// Expansion-sensitive refusal test proving [`consume_distinct_scan_batch`]
/// pre-admits a decoded-size bound against [`FusedReservation`] BEFORE
/// invoking Vortex `execute_arrow` on compressed fallback input (tiny
/// encoded `nbytes()`, huge decoded Arrow size), refuses with
/// `ResourcesExhausted` at `execute_arrow_entries == 0`, and retains the
/// reconciled decoded charge while the fallback chunk lives on a generous
/// pool.
#[test]
fn arrow_fallback_refuses_compressed_expansion_before_execute_arrow() {
    use datafusion::error::DataFusionError;
    use vortex::array::arrays::ConstantArray;
    use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;
    use vortex::scalar::Scalar;

    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();

    // 65,536 rows: Constant 256-byte string (~256 B encoded -> >= 16 MiB
    // decoded via ArrowFallback) + 4-bit BitPacked i64 (~32 KiB encoded).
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
    assert!(
        encoded_bytes < 64 * 1024,
        "compressed Vortex struct must be tiny (< 64 KiB), got {encoded_bytes} B"
    );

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

    // 1. Tight pool: 4x larger than compressed `nbytes()` + initial scratch,
    //    but far below the >= 16 MiB decoded Arrow string buffer -> MUST
    //    fail with ResourcesExhausted strictly BEFORE `execute_arrow`.
    let tight_limit = initial_scratch + encoded_bytes * 4;
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
    let mut tight_scratch_res = FusedReservation::new("test_tight_fallback", &tight_pool);
    tight_scratch_res
        .sync_exact(initial_scratch)
        .expect("initial scratch fits");
    let mut tight_col_scratches: Vec<ColTileScratch> = needed_cols
        .iter()
        .map(|_| ColTileScratch::default())
        .collect();
    let mut tight_tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
    let mut tight_agg = FusedDistinctAggregator::new(spec.clone(), Arc::clone(&tight_pool), None);

    super::reset_execute_arrow_entries();
    let err = consume_distinct_scan_batch(
        VortexScanBatch::Vortex(struct_arr.clone()),
        &raw_schema,
        &needed_cols,
        &mut tight_col_scratches,
        &mut tight_tile_cols,
        &mut tight_scratch_res,
        &mut tight_agg,
        &mut ctx,
        None,
    )
    .expect_err("expanded fallback chunk exceeding tight pool must return ResourcesExhausted");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    assert_eq!(
        super::execute_arrow_entries(),
        0,
        "ResourcesExhausted must fire strictly BEFORE execute_arrow allocates"
    );
    drop((
        tight_agg,
        tight_tile_cols,
        tight_col_scratches,
        tight_scratch_res,
    ));
    assert_eq!(tight_pool.reserved(), 0);

    // 2. Generous pool: succeeds, enters `execute_arrow` once for the
    //    fallback chunk, retains the decoded reservation, and settles to 0.
    let generous_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let mut gen_scratch_res = FusedReservation::new("test_gen_fallback", &generous_pool);
    gen_scratch_res
        .sync_exact(initial_scratch)
        .expect("initial scratch fits");
    let mut gen_col_scratches: Vec<ColTileScratch> = needed_cols
        .iter()
        .map(|_| ColTileScratch::default())
        .collect();
    let mut gen_tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
    let mut gen_agg = FusedDistinctAggregator::new(spec, Arc::clone(&generous_pool), None);

    super::reset_execute_arrow_entries();
    consume_distinct_scan_batch(
        VortexScanBatch::Vortex(struct_arr),
        &raw_schema,
        &needed_cols,
        &mut gen_col_scratches,
        &mut gen_tile_cols,
        &mut gen_scratch_res,
        &mut gen_agg,
        &mut ctx,
        None,
    )
    .expect("generous pool fallback consume succeeds");
    assert_eq!(
        super::execute_arrow_entries(),
        1,
        "fallback chunk must enter execute_arrow once on generous pool"
    );
    assert!(
        gen_scratch_res.reserved() >= n * 256,
        "scratch reservation must retain decoded Arrow string payload ({} < {})",
        gen_scratch_res.reserved(),
        n * 256
    );
    drop((gen_tile_cols, gen_col_scratches, gen_scratch_res));
    let out = gen_agg.finish_final().expect("finish");
    assert_eq!(out.num_rows(), 1);
    assert_eq!(generous_pool.reserved(), 0);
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
    use datafusion::error::DataFusionError;
    use vortex::array::arrays::VarBinViewArray;

    let session = VortexSession::empty();
    let mut ctx = session.create_execution_ctx();

    // 256 dictionary entries: entry 0 is 4,096 bytes, entries 1..256 are
    // distinct 2-byte hex strings. 16,384 rows: first 255 rows reference
    // entries 1..=255, remaining 16,129 rows reference entry 0 (~63 MiB
    // decoded Arrow string payload vs ~20 KiB encoded Vortex DictArray and
    // ~800 KiB naive average-width estimate).
    let n = 16_384usize;
    let big_val = "X".repeat(4_096);
    let mut dict_entries: Vec<String> = Vec::with_capacity(256);
    dict_entries.push(big_val);
    for i in 1..256usize {
        dict_entries.push(format!("{i:02x}"));
    }
    let dict_values =
        VarBinViewArray::from_iter_str(dict_entries.iter().map(String::as_str)).into_array();
    // Use `u64` codes so this test exercises the `ArrowFallback` skewed-dict
    // pre-admission guard (`u8`/`u16`/`u32` string dicts stay on the native
    // zero-copy `DictVarBinView*` path without calling `execute_arrow`).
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

    // 1. Tight pool: 4 MiB above initial scratch — far larger than the
    //    average-width estimate (~800 KiB), but strictly below the
    //    ~64 MiB max_value_bytes * n upper bound -> MUST refuse with
    //    ResourcesExhausted strictly BEFORE execute_arrow.
    let tight_limit = initial_scratch + 4 * 1024 * 1024;
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
    let mut tight_scratch_res = FusedReservation::new("test_tight_skewed_dict", &tight_pool);
    tight_scratch_res
        .sync_exact(initial_scratch)
        .expect("initial scratch fits");
    let mut tight_col_scratches: Vec<ColTileScratch> = needed_cols
        .iter()
        .map(|_| ColTileScratch::default())
        .collect();
    let mut tight_tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
    let mut tight_agg = FusedDistinctAggregator::new(spec.clone(), Arc::clone(&tight_pool), None);

    super::reset_execute_arrow_entries();
    let err = consume_distinct_scan_batch(
        VortexScanBatch::Vortex(struct_arr.clone()),
        &raw_schema,
        &needed_cols,
        &mut tight_col_scratches,
        &mut tight_tile_cols,
        &mut tight_scratch_res,
        &mut tight_agg,
        &mut ctx,
        None,
    )
    .expect_err("skewed dictionary exceeding tight pool must return ResourcesExhausted");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    assert_eq!(
        super::execute_arrow_entries(),
        0,
        "ResourcesExhausted must fire strictly BEFORE execute_arrow allocates"
    );
    drop((
        tight_agg,
        tight_tile_cols,
        tight_col_scratches,
        tight_scratch_res,
    ));
    assert_eq!(tight_pool.reserved(), 0);

    // 2. Generous pool control: succeeds, invokes execute_arrow (> 0),
    //    produces exact group count (256), and settles to 0.
    let generous_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
    let mut gen_scratch_res = FusedReservation::new("test_gen_skewed_dict", &generous_pool);
    gen_scratch_res
        .sync_exact(initial_scratch)
        .expect("initial scratch fits");
    let mut gen_col_scratches: Vec<ColTileScratch> = needed_cols
        .iter()
        .map(|_| ColTileScratch::default())
        .collect();
    let mut gen_tile_cols = TileColsScratch::with_capacity(raw_schema.fields().len());
    let mut gen_agg = FusedDistinctAggregator::new(spec, Arc::clone(&generous_pool), None);

    super::reset_execute_arrow_entries();
    consume_distinct_scan_batch(
        VortexScanBatch::Vortex(struct_arr),
        &raw_schema,
        &needed_cols,
        &mut gen_col_scratches,
        &mut gen_tile_cols,
        &mut gen_scratch_res,
        &mut gen_agg,
        &mut ctx,
        None,
    )
    .expect("generous pool skewed-dict consume succeeds");
    assert!(
        super::execute_arrow_entries() > 0,
        "skewed dictionary fallback must enter execute_arrow on generous pool"
    );
    drop((gen_tile_cols, gen_col_scratches, gen_scratch_res));
    let out = gen_agg.finish_final().expect("finish");
    assert_eq!(out.num_rows(), 256);
    assert_eq!(generous_pool.reserved(), 0);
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

    // Slice 1: ["", "alpha", "beta", "gamma"] with all entries referenced ->
    // exercises unfiltered full-dictionary fast path directly AND pointer-skip.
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

    // Slice 2: ["gamma", "phantom_unreferenced", "delta", ""] with
    // all_values_referenced=false, code 1 NEVER referenced, and NULL rows ->
    // exercises u64 bitmap path and proves phantom entries and NULLs are excluded.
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
            0 => 0, // "gamma" (overlap)
            1 => 2, // "delta" (new)
            _ => 3, // "" (overlap)
        })
        .collect();
    let validity2 = Validity::from_iter((0..300).map(|i| i % 5 != 0));
    let codes2 = PrimitiveArray::new(Buffer::from_iter(raw_codes2), validity2).into_array();
    let dict_arr2 = DictArray::try_new(codes2, vals2)
        .expect("dict2")
        .into_array();
    let struct2 = VortexStructArray::try_new(
        FieldNames::from(["phrase"]),
        vec![dict_arr2],
        300,
        Validity::NonNullable,
    )
    .expect("struct2")
    .into_array();

    consume_distinct_scan_batch(
        VortexScanBatch::Vortex(struct2),
        &raw_schema,
        &needed_cols,
        &mut col_scratches,
        &mut tile_cols,
        &mut scratch_res,
        &mut agg,
        &mut ctx,
        None,
    )
    .expect("consume slice2");
    // Re-ingest slice1 sharing the exact same RetainedFlatDict identity (pointer-skip).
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
    // Exact distinct set: {"", "alpha", "beta", "gamma", "delta"} = 5.
    assert_eq!(cnt, 5);
    assert_eq!(pool.reserved(), 0);
}

/// Section B end-to-end full-dictionary-domain admission and denial matrix:
///
/// 1. **Admitted (multi-file, >65,536-row dict slices)**: real sorted
///    front-coded `DictLayout` files (`all_values_referenced == true`)
///    spanning 80,000 rows each (exceeding execution-batch boundaries),
///    with overlapping strings across files, empty string `""`, and NULL
///    codes -> proves `full_dict_files_admitted == 2`, `scan_fallback_files == 0`,
///    exact distinct count, and `pool.reserved() == 0`.
/// 2. **Denied (filtered)**: `WHERE phrase <> ''` on the same files ->
///    proves `full_dict_files_admitted == 0`, `scan_fallback_files == 2`,
///    and exact filtered distinct count.
/// 3. **Denied (partial `VortexAccessPlan` row range)**: selecting only
///    rows `0..5` that reference a strict subset of dictionary entries ->
///    proves `full_dict_files_admitted == 0`, `scan_fallback_files == 1`,
///    and unreferenced dictionary entries are NEVER counted.
/// 4. **Denied (`file.range.is_some()` partial byte range)**: proves
///    `try_ingest_file_full_dict_domain` returns `Ok(false)` without
///    mutating aggregator state.
/// 5. **Denied (`all_values_referenced == false` / flat layout / nullable
///    ancestor struct)**: proves conservative fallback on non-dict files
///    and `collect_column_full_dict_slices == false` when ancestor struct
///    nullability or absent `all_values_referenced` prevents proof.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn section_b_full_dict_domain_admission_and_denial_matrix() {
    use std::collections::HashSet;
    use std::sync::atomic::Ordering as AtomicOrdering;

    use datafusion::datasource::listing::{
        FileRange, ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        PartitionedFile,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::collect;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use object_store::{ObjectStore, ObjectStoreExt as _};
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex_datafusion::{VortexAccessPlan, VortexFormat};

    use crate::oracle::fused::planner::fuse_vortex_plans;

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![Field::new(
        "phrase",
        DataType::Utf8,
        true,
    )]));

    let dict_strategy = vortex::file::WriteStrategyBuilder::from_session(&session)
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

    // Write 2 real Vortex files of 70,000 rows each (> 65,536-row execution
    // batch boundary) with overlapping vocabularies, empty string "", and NULLs.
    let vocab_file0 = ["", "alpha", "beta", "gamma", "shared_x", "shared_y"];
    let vocab_file1 = ["", "shared_x", "shared_y", "delta", "epsilon", "zeta"];
    for (file_idx, vocab) in [&vocab_file0[..], &vocab_file1[..]].into_iter().enumerate() {
        let n = 70_000usize;
        let mut vals: Vec<Option<&str>> = Vec::with_capacity(n);
        for i in 0..n {
            if i % 13 == 0 {
                vals.push(None);
            } else {
                // First 5 rows only reference vocab[1] ("alpha") so partial
                // VortexAccessPlan 0..5 omits the remaining 5 dict entries!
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
            Arc::clone(&schema),
            vec![Arc::new(StringArray::from(vals)) as ArrayRef],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("sec_b_dict/part-{file_idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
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

    // Write 1 flat-encoded (non-dict) file to verify conservative fallback.
    {
        let flat_strategy = vortex::file::WriteStrategyBuilder::from_session(&session)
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
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(StringArray::from(flat_vals)) as ArrayRef],
        )
        .expect("flat batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from("sec_b_flat/part-0.vortex");
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("open flat writer");
        session
            .write_options()
            .with_strategy(flat_strategy)
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write flat vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown flat");
    }

    let make_ctx = |prefix: &str| {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let runtime = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://sec-b/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session.clone()));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse(format!("memory://sec-b/{prefix}/")).expect("url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");
        (ctx, pool)
    };

    // 1. Admitted: unfiltered global COUNT(DISTINCT phrase) over 2 DictLayout files.
    let (ctx_unfiltered, pool_unfiltered) = make_ctx("sec_b_dict");
    let plan_unfiltered = fuse_vortex_plans(
        ctx_unfiltered
            .sql("SELECT COUNT(DISTINCT phrase) FROM t")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan"),
    );
    assert!(plan_contains_fused_distinct(&plan_unfiltered));
    let probe_admitted = ParallelScanProbe::with_overlap_barrier(1);
    let plan_unfiltered = attach_scan_probe(plan_unfiltered, &probe_admitted);
    let batches = collect(plan_unfiltered, ctx_unfiltered.task_ctx())
        .await
        .expect("execute unfiltered");
    let got_all = batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(got_all, i64::try_from(expected_all.len()).expect("fits"));
    assert_eq!(
        probe_admitted
            .full_dict_files_admitted
            .load(AtomicOrdering::SeqCst),
        2,
        "both DictLayout files with all_values_referenced=true must use full-dictionary-domain admission"
    );
    assert_eq!(
        probe_admitted.fallback_file_count(),
        0,
        "no file should fall back to code scan when full-dictionary-domain admission succeeds"
    );
    drop(batches);
    assert_eq!(pool_unfiltered.reserved(), 0);

    // 2. Denied: filtered global COUNT(DISTINCT phrase) WHERE phrase <> ''.
    let (ctx_filtered, pool_filtered) = make_ctx("sec_b_dict");
    let plan_filtered = fuse_vortex_plans(
        ctx_filtered
            .sql("SELECT COUNT(DISTINCT phrase) FROM t WHERE phrase <> ''")
            .await
            .expect("sql filtered")
            .create_physical_plan()
            .await
            .expect("plan filtered"),
    );
    assert!(plan_contains_fused_distinct(&plan_filtered));
    let probe_filtered = ParallelScanProbe::with_overlap_barrier(1);
    let plan_filtered = attach_scan_probe(plan_filtered, &probe_filtered);
    let batches_f = collect(plan_filtered, ctx_filtered.task_ctx())
        .await
        .expect("execute filtered");
    let got_non_empty = batches_f[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(
        got_non_empty,
        i64::try_from(expected_non_empty.len()).expect("fits")
    );
    assert_eq!(
        probe_filtered
            .full_dict_files_admitted
            .load(AtomicOrdering::SeqCst),
        0,
        "filtered queries must deny full-dictionary-domain admission"
    );
    assert_eq!(probe_filtered.fallback_file_count(), 2);
    drop(batches_f);
    assert_eq!(pool_filtered.reserved(), 0);

    // 3. Denied: partial VortexAccessPlan row range (rows 0..5 of part-0.vortex,
    //    which only contain NULL at row 0 and "alpha" at rows 1..5 -> exact count = 1,
    //    proving omitted dictionary entries "", "beta", "gamma", "shared_x", "shared_y"
    //    are NEVER counted).
    let (ctx_range, pool_range) = make_ctx("sec_b_dict");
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
        datafusion::datasource::physical_plan::FileGroup::new(vec![pf_access.clone()]),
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
    assert_eq!(
        got_narrow, 1,
        "partial VortexAccessPlan 0..5 must count only \"alpha\" (1), never unreferenced dict entries"
    );
    assert_eq!(
        probe_access
            .full_dict_files_admitted
            .load(AtomicOrdering::SeqCst),
        0
    );
    assert_eq!(probe_access.fallback_file_count(), 1);
    drop(batches_r);
    assert_eq!(pool_range.reserved(), 0);

    // 4. Denied: partial byte range (`file.range.is_some()`).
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
        &session,
        &store,
        &mut scratch_res,
        &mut agg_range,
        &mut exec_ctx,
        None,
    )
    .await
    .expect("byte range check");
    assert!(
        !admission_byte_range.is_admitted(),
        "partial byte range must deny full-dictionary-domain admission"
    );
    drop((agg_range, scratch_res));
    assert_eq!(pool_range.reserved(), 0);

    // 5. Denied: flat-encoded (non-DictLayout) file conservatively falls back.
    let (ctx_flat, pool_flat) = make_ctx("sec_b_flat");
    let plan_flat = fuse_vortex_plans(
        ctx_flat
            .sql("SELECT COUNT(DISTINCT phrase) FROM t")
            .await
            .expect("sql flat")
            .create_physical_plan()
            .await
            .expect("plan flat"),
    );
    let probe_flat = ParallelScanProbe::with_overlap_barrier(1);
    let plan_flat = attach_scan_probe(plan_flat, &probe_flat);
    let batches_flat = collect(plan_flat, ctx_flat.task_ctx())
        .await
        .expect("execute flat");
    let got_flat = batches_flat[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(got_flat, 19);
    assert_eq!(
        probe_flat
            .full_dict_files_admitted
            .load(AtomicOrdering::SeqCst),
        0
    );
    assert_eq!(probe_flat.fallback_file_count(), 1);
    assert_eq!(probe_flat.scan_opens.load(AtomicOrdering::SeqCst), 1);
    drop(batches_flat);
    assert_eq!(pool_flat.reserved(), 0);

    // 6. Denied: nullable ancestor StructLayout in a real Vortex file must
    //    return false from `collect_column_full_dict_slices`.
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
    let mut null_writer = ObjectStoreWrite::new(Arc::clone(&store), &nullable_path)
        .await
        .expect("open nullable struct writer");
    session
        .write_options()
        .with_strategy(Arc::clone(&dict_strategy))
        .write(&mut null_writer, nullable_struct.to_array_stream())
        .await
        .expect("write nullable struct vortex");
    vortex::io::VortexWrite::shutdown(&mut null_writer)
        .await
        .expect("shutdown nullable struct");
    let nullable_meta = store.head(&nullable_path).await.expect("head nullable");
    let nullable_pf = PartitionedFile::from(nullable_meta);
    let opened_nullable =
        crate::oracle::vortex_scan::open_session_vortex_file(&session, &store, &nullable_pf)
            .await
            .expect("open nullable struct file");
    let mut out_slices = Vec::new();
    assert!(
        !super::collect_column_full_dict_slices(
            opened_nullable.footer().layout(),
            "phrase",
            &mut out_slices
        ),
        "nullable ancestor struct must deny full-dictionary-domain admission"
    );
    assert!(out_slices.is_empty());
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
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::error::DataFusionError;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use object_store::{ObjectStore, ObjectStoreExt as _};
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    // Attach a 0-byte DecodedOnPairCache so every decode is refused by the
    // cache and returns an uncached VarBinView payload.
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

    // Unsorted DictLayout (sort_values=false) with 2,000 distinct 64-byte
    // strings (~128 KiB payload) across 16,384 rows -> exercises the
    // `onpair_cache` branch of `try_ingest_file_full_dict_domain`.
    let dict_strategy = vortex::file::WriteStrategyBuilder::from_session(&session)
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

    let n = 16_384usize;
    let vals: Vec<Option<String>> = (0..n)
        .map(|i| Some(format!("payload_entry_{:04}_{:0>44}", i % 2_000, i % 2_000)))
        .collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(StringArray::from(vals)) as ArrayRef],
    )
    .expect("batch");
    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let path = ObjPath::from("sec_b_oom/part-0.vortex");
    let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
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

    let meta = store.head(&path).await.expect("head");
    let pf = PartitionedFile::from(meta);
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

    // Tight pool (4 KiB): strictly below the ~128 KiB uncached decoded
    // dictionary payload -> must refuse with ResourcesExhausted BEFORE
    // entering `DecodedOnPairCache` decode and settle pool.reserved() == 0!
    let stats_before_oom = zero_cache.stats();
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
    let mut tight_scratch = FusedReservation::new("test_sec_b_oom", &tight_pool);
    let mut tight_agg = FusedDistinctAggregator::new(spec.clone(), Arc::clone(&tight_pool), None);
    let mut exec_ctx = session.create_execution_ctx();
    let err = super::try_ingest_file_full_dict_domain(
        &pf,
        schema.field(0),
        &session,
        &store,
        &mut tight_scratch,
        &mut tight_agg,
        &mut exec_ctx,
        None,
    )
    .await
    .expect_err("cache refusal + tight query pool must fail with ResourcesExhausted");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    let stats_after_oom = zero_cache.stats();
    assert_eq!(
        stats_after_oom.decoded_misses, stats_before_oom.decoded_misses,
        "pre-admission failure must refuse BEFORE entering DecodedOnPairCache decode (misses)"
    );
    assert_eq!(
        stats_after_oom.decoded_hits, stats_before_oom.decoded_hits,
        "pre-admission failure must refuse BEFORE entering DecodedOnPairCache decode (hits)"
    );
    drop((tight_agg, tight_scratch));
    assert_eq!(tight_pool.reserved(), 0);

    // Generous pool with the same 0-byte refusal cache: succeeds with exact
    // count = 2,000 and settles pool.reserved() == 0.
    let generous_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let mut gen_scratch = FusedReservation::new("test_sec_b_gen", &generous_pool);
    let mut gen_agg = FusedDistinctAggregator::new(spec, Arc::clone(&generous_pool), None);
    let admission = super::try_ingest_file_full_dict_domain(
        &pf,
        schema.field(0),
        &session,
        &store,
        &mut gen_scratch,
        &mut gen_agg,
        &mut exec_ctx,
        None,
    )
    .await
    .expect("generous pool succeeds even under cache refusal");
    assert!(
        admission.is_admitted(),
        "unsorted DictLayout with all_values_referenced=true must be admitted"
    );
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

    use datafusion::datasource::listing::{FileRange, PartitionedFile};
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder, FileSource};
    use datafusion::execution::SessionStateBuilder;
    use datafusion::execution::object_store::ObjectStoreUrl;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::{ExecutionPlan, collect};
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use object_store::{ObjectStore, ObjectStoreExt as _};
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
    use vortex_datafusion::VortexSource;

    use super::FusedDistinctRidersSpec;
    use crate::oracle::fused::distinct::{DistinctColSpec, DistinctValKind, FusedDistinctSpec};
    use crate::oracle::fused::spec::AggregateOutputMode;
    use crate::oracle::profile::{FILES_OPENED_METRIC, HASHES_COMPUTED_METRIC, SCANS_BUILT_METRIC};
    use crate::oracle::vortex_scan::oracle_vortex_session;

    let session = oracle_vortex_session();
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());

    let dict_len = 64_usize;
    let num_rows = 4_096_usize;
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

    let dict_strategy = vortex::file::WriteStrategyBuilder::from_session(&session)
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
    let file_size_i64 = i64::try_from(file_size).expect("fits i64");
    assert!(file_size_i64 >= 4, "fixture file must be >= 4 bytes");

    let path = "coalesce_q05/part-0.vortex";
    store
        .put(&ObjPath::from(path), bytes.into())
        .await
        .expect("put");

    let a = file_size_i64 / 4;
    let b = file_size_i64 / 2;
    let c = (file_size_i64 * 3) / 4;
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

    let out_schema = Arc::new(Schema::new(vec![Field::new("cnt", DataType::Int64, false)]));
    let distinct_spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            val_kind: DistinctValKind::Bytes,
            data_type: DataType::Utf8,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };
    let probe = ParallelScanProbe::with_overlap_barrier(1);
    let exec = FusedDistinctRidersExec::from_spec(FusedDistinctRidersSpec {
        file_scan_config: fsc,
        vortex_source,
        raw_schema,
        distinct_spec,
        output_col_remap: vec![0],
        rider_empty_is_null: Vec::new(),
        output_schema: out_schema,
        has_filter: false,
    })
    .with_scan_probe(Arc::clone(&probe));

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let runtime = Arc::new(
        RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build()
            .expect("runtime"),
    );
    runtime.register_object_store(
        ObjectStoreUrl::parse("memory://coalesce-q05")
            .expect("url")
            .as_ref(),
        store,
    );
    let state = SessionStateBuilder::new()
        .with_default_features()
        .with_config(SessionConfig::new().with_target_partitions(4))
        .with_runtime_env(runtime)
        .build();
    let ctx = SessionContext::new_with_state(state);

    let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, ctx.task_ctx())
        .await
        .expect("collect");
    assert_eq!(batches.len(), 1);
    let got = batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(
        got,
        i64::try_from(dict_len).expect("fits i64"),
        "exact COUNT(DISTINCT phrase) must equal dict_len"
    );
    assert_eq!(
        probe.full_dict_files_admitted.load(AtomicOrdering::SeqCst),
        1,
        "4 contiguous byte ranges covering 0..size must coalesce and admit full-dict-domain"
    );
    assert_eq!(
        probe.fallback_file_count(),
        0,
        "coalesced DictLayout file must not fall back to full row scan"
    );

    let metrics = exec.metrics().expect("metrics");
    assert_eq!(
        metrics
            .sum_by_name(FILES_OPENED_METRIC)
            .map(|m| m.as_usize()),
        Some(1),
        "coalesced file must be opened exactly once"
    );
    assert_eq!(
        metrics
            .sum_by_name(SCANS_BUILT_METRIC)
            .map(|m| m.as_usize()),
        Some(1),
        "coalesced file must build exactly one scan"
    );
    assert_eq!(
        metrics
            .sum_by_name(HASHES_COMPUTED_METRIC)
            .map(|m| m.as_usize()),
        Some(dict_len),
        "full-dict-domain must hash only dict_len ({dict_len}) entries, not all {num_rows} rows"
    );

    drop(batches);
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
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder, FileSource};
    use datafusion::execution::SessionStateBuilder;
    use datafusion::execution::object_store::ObjectStoreUrl;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::{ExecutionPlan, collect};
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use object_store::{ObjectStore, ObjectStoreExt as _};
    use std::sync::atomic::Ordering as AtomicOrdering;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, StructArray as VxStruct};
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::dtype::FieldNames;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::LayoutStrategy;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::struct_::writer::StructStrategy;
    use vortex_datafusion::{VortexAccessPlan, VortexSource};

    use super::FusedDistinctRidersSpec;
    use crate::oracle::fused::distinct::{DistinctColSpec, DistinctValKind, FusedDistinctSpec};
    use crate::oracle::fused::spec::AggregateOutputMode;
    use crate::oracle::profile::SCANS_BUILT_METRIC;
    use crate::oracle::vortex_scan::oracle_vortex_session;

    let session = oracle_vortex_session();
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());

    // Store 1,050,000 unique i64 values in one uncompressed flat file.
    let num_rows = 1_050_000_usize;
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
    assert!(
        file_size >= 8 * 1024 * 1024,
        "fixture file ({file_size} B) must reach 8 MiB"
    );

    let path = "multi_morsel_single/part-0.vortex";
    store
        .put(&ObjPath::from(path), bytes.into())
        .await
        .expect("put");

    let raw_schema = Arc::new(Schema::new(vec![Field::new(
        "user_id",
        DataType::Int64,
        false,
    )]));
    let vortex_source = Arc::new(VortexSource::new(Arc::clone(&raw_schema).into(), session));
    let out_schema = Arc::new(Schema::new(vec![Field::new("cnt", DataType::Int64, false)]));
    let distinct_spec = FusedDistinctSpec {
        group_cols: Vec::new(),
        distincts: vec![DistinctColSpec {
            col_idx: 0,
            val_kind: DistinctValKind::I64,
            data_type: DataType::Int64,
        }],
        riders: Vec::new(),
        output_mode: AggregateOutputMode::Single,
    };

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
    let runtime = Arc::new(
        RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build()
            .expect("runtime"),
    );
    runtime.register_object_store(
        ObjectStoreUrl::parse("memory://multi-morsel-single")
            .expect("url")
            .as_ref(),
        store,
    );
    let state = SessionStateBuilder::new()
        .with_default_features()
        .with_config(SessionConfig::new().with_target_partitions(4))
        .with_runtime_env(runtime)
        .build();
    let ctx = SessionContext::new_with_state(state);

    let assert_range_opens = |exec: &FusedDistinctRidersExec, probe: &ParallelScanProbe| {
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
    };

    // Case 1: Single unsliced > 8 MiB file -> ByteRange multi-morsel split (>= 2 seeds).
    let fsc_byte = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://multi-morsel-single").expect("url"),
        Arc::clone(&vortex_source) as Arc<dyn FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![PartitionedFile::new(
        path, file_size,
    )])])
    .build();
    let probe_byte = ParallelScanProbe::with_overlap_barrier(1);
    let exec_byte = FusedDistinctRidersExec::from_spec(FusedDistinctRidersSpec {
        file_scan_config: fsc_byte,
        vortex_source: Arc::clone(&vortex_source),
        raw_schema: Arc::clone(&raw_schema),
        distinct_spec: distinct_spec.clone(),
        output_col_remap: vec![0],
        rider_empty_is_null: Vec::new(),
        output_schema: Arc::clone(&out_schema),
        has_filter: false,
    })
    .with_scan_probe(Arc::clone(&probe_byte));

    let batches_byte = collect(exec_byte.clone() as Arc<dyn ExecutionPlan>, ctx.task_ctx())
        .await
        .expect("collect byte-range multi-morsel");
    let got_byte = batches_byte[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(
        got_byte,
        i64::try_from(num_rows).expect("fits i64"),
        "all byte-range seeded morsels must be consumed with zero dropped rows"
    );
    assert!(
        probe_byte.workers_spawned() >= 2,
        "single >8 MiB file must spawn >= 2 workers (got {})",
        probe_byte.workers_spawned()
    );
    assert_range_opens(&exec_byte, &probe_byte);
    drop(exec_byte);
    drop(batches_byte);
    assert_eq!(pool.reserved(), 0);

    // Case 2: Single file with VortexAccessPlan row range -> 4 RowRange seeds.
    let mut pf_row = PartitionedFile::new(path, file_size);
    pf_row.extensions.insert(
        VortexAccessPlan::default().with_row_range(0..u64::try_from(num_rows).expect("u64")),
    );
    let fsc_row = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://multi-morsel-single").expect("url"),
        Arc::clone(&vortex_source) as Arc<dyn FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![pf_row])])
    .build();
    let probe_row = ParallelScanProbe::with_overlap_barrier(1);
    let exec_row = FusedDistinctRidersExec::from_spec(FusedDistinctRidersSpec {
        file_scan_config: fsc_row,
        vortex_source,
        raw_schema,
        distinct_spec,
        output_col_remap: vec![0],
        rider_empty_is_null: Vec::new(),
        output_schema: out_schema,
        has_filter: false,
    })
    .with_scan_probe(Arc::clone(&probe_row));

    let batches_row = collect(exec_row.clone() as Arc<dyn ExecutionPlan>, ctx.task_ctx())
        .await
        .expect("collect row-range multi-morsel");
    let got_row = batches_row[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("i64")
        .value(0);
    assert_eq!(
        got_row,
        i64::try_from(num_rows).expect("fits i64"),
        "all 4 VortexAccessPlan row-range seeds must be consumed with zero dropped rows"
    );
    assert_eq!(
        probe_row.workers_spawned(),
        4,
        "single 4-unit VortexAccessPlan file under target_partitions=4 must spawn 4 workers"
    );
    assert_range_opens(&exec_row, &probe_row);
    drop(exec_row);
    drop(batches_row);
    assert_eq!(pool.reserved(), 0);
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
            panic!("nullable RetainedFlatDict must not select all-valid Flat or FrontCoded backing");
        }
    }
    drop(scratch_res);
    assert_eq!(pool.reserved(), 0);
}
