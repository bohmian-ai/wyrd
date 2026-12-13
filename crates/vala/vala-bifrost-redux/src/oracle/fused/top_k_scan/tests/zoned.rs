/// Proves that `VortexTopKScanExec` reads exact per-granule `Zoned` bounds
/// directly from Vortex files WITHOUT `PartSortEvidence`, orders granules
/// by `min` (ASC) / `max` (DESC), prunes strictly worse granules beyond
/// the K-th winning bound, and preserves exact results across ties and
/// `NULLS FIRST` / `NULLS LAST`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_k_scan_zoned_bounds_order_prune_ties_and_nulls_exact() {
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::collect;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStore;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex_datafusion::VortexFormat;

    // 5 columns so `raw_out_indices.len() > sort_col_count + 1` (wide Q23 shape)
    // admits VortexTopKScanExec without requiring `PartSortEvidence`.
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, true),
        Field::new("tie_key", DataType::Utf8, false),
        Field::new("p1", DataType::Utf8, false),
        Field::new("p2", DataType::Utf8, false),
        Field::new("p3", DataType::Int64, false),
    ]));

    // 4 files with intentionally out-of-order ranges + a tie across files 1 & 2
    // (event_time = 20 with tie_key = "z_high" in file 1 and "a_low" in file 2)
    // plus NULLs in file 3 so NULLS FIRST / NULLS LAST are both exercised.
    let part_rows: Vec<(Vec<Option<i64>>, Vec<&str>)> = vec![
        (vec![Some(100), Some(110), Some(120)], vec!["d", "e", "f"]),
        (vec![Some(10), Some(20), Some(25)], vec!["m", "z_high", "n"]),
        (vec![Some(20), Some(30), Some(40)], vec!["a_low", "p", "q"]),
        (vec![None, Some(200), Some(210)], vec!["null_row", "x", "y"]),
    ];

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    for (idx, (times, ties)) in part_rows.into_iter().enumerate() {
        let n = times.len();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(times)),
                Arc::new(StringArray::from(ties)),
                Arc::new(StringArray::from(vec![format!("p1-{idx}"); n])),
                Arc::new(StringArray::from(vec![format!("p2-{idx}"); n])),
                Arc::new(Int64Array::from(vec![i64::try_from(idx).expect("idx"); n])),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("zoned_topk/part-{idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown writer");
    }

    let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
    runtime.register_object_store(
        &Url::parse("memory://topk-zoned/").expect("url"),
        Arc::clone(&store),
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), runtime);
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = ListingTableUrl::parse("memory://topk-zoned/zoned_topk/").expect("table url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;

    for (label, sql) in [
        (
            "asc_nulls_last_tie_at_k",
            "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time ASC NULLS LAST, tie_key ASC LIMIT 2",
        ),
        (
            "asc_nulls_first",
            "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time ASC NULLS FIRST, tie_key ASC LIMIT 2",
        ),
        (
            "desc_nulls_last",
            "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time DESC NULLS LAST, tie_key ASC LIMIT 2",
        ),
        (
            "desc_nulls_first",
            "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time DESC NULLS FIRST, tie_key ASC LIMIT 2",
        ),
    ] {
        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let plan_for_fuse = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
        let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");

        let out_schema = fused.schema();
        let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
        let fused_batches = collect(Arc::clone(&fused), ctx.task_ctx())
            .await
            .expect("fused");
        let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
        let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
        assert_eq!(fused_cat, base_cat, "{label}: exact Top-K parity mismatch");

        let pruned = topk_exec
            .metrics()
            .and_then(|m| m.sum_by_name(TOPK_GRANULES_PRUNED_METRIC))
            .map_or(0, |v| v.as_usize());
        assert!(
            pruned > 0,
            "{label}: expected Zoned granule bound ordering + early stop to prune strictly worse granules, got pruned={pruned}"
        );
    }
}

/// Proves that direct-emit `Q26`-shaped queries (`SELECT search_phrase ...
/// ORDER BY event_time, search_phrase LIMIT K`) skip `row_index()` projection
/// and extraction in Phase 1 while returning exact Top-K results.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_k_scan_direct_emit_q26_skips_row_index_projection_and_extraction() {
    use datafusion::common::ScalarValue;
    use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};
    use datafusion::common::tree_node::{Transformed, TreeNode};
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::datasource::memory::DataSourceExec;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::collect;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStore;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex_datafusion::VortexFormat;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    let batch0 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![30, 10, 20])),
            Arc::new(StringArray::from(vec!["beta", "", "zeta"])),
        ],
    )
    .expect("batch0");
    let batch1 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![20, 5, 40])),
            Arc::new(StringArray::from(vec!["alpha", "", "gamma"])),
        ],
    )
    .expect("batch1");

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    for (idx, batch) in [&batch0, &batch1].into_iter().enumerate() {
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("direct_emit_q26/part-{idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown writer");
    }

    let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
    runtime.register_object_store(
        &Url::parse("memory://topk-direct-q26/").expect("url"),
        Arc::clone(&store),
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), runtime);
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url =
        ListingTableUrl::parse("memory://topk-direct-q26/direct_emit_q26/").expect("table url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");

    let sql = "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time ASC, search_phrase ASC LIMIT 2";
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let bounds = [(10_i64, 30_i64), (5_i64, 40_i64)];
    let bounded_plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan")
        .transform_up(|node| {
            let Some(dse) = node.downcast_ref::<DataSourceExec>() else {
                return Ok(Transformed::no(node));
            };
            let Some(fsc) = dse.data_source().downcast_ref::<FileScanConfig>() else {
                return Ok(Transformed::no(node));
            };
            let mut next_cfg = fsc.clone();
            let mut i = 0_usize;
            next_cfg.file_groups = next_cfg
                .file_groups
                .into_iter()
                .map(|group| {
                    let files = group
                        .into_inner()
                        .into_iter()
                        .map(|mut file| {
                            let (lo, hi) = bounds[i % bounds.len()];
                            i += 1;
                            file.statistics = Some(Arc::new(Statistics {
                                num_rows: Precision::Exact(3),
                                total_byte_size: Precision::Absent,
                                column_statistics: vec![
                                    ColumnStatistics {
                                        null_count: Precision::Exact(0),
                                        min_value: Precision::Exact(ScalarValue::Int64(Some(lo))),
                                        max_value: Precision::Exact(ScalarValue::Int64(Some(hi))),
                                        ..ColumnStatistics::new_unknown()
                                    },
                                    ColumnStatistics::new_unknown(),
                                ],
                            }));
                            file
                        })
                        .collect();
                    datafusion::datasource::physical_plan::FileGroup::new(files)
                })
                .collect();
            Ok(Transformed::yes(Arc::new(DataSourceExec::new(Arc::new(
                next_cfg,
            )))))
        })
        .expect("transform")
        .data;

    let fused = super::super::planner::fuse_vortex_plans(bounded_plan);
    let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
    assert!(
        topk_exec.skips_phase2(),
        "Q26 output is covered by sort keys and must direct-emit (skip Phase 2)"
    );

    // Verify Phase 1 physical projection omits `ROW_INDEX_COL_NAME`.
    let first_file = topk_exec.spec.file_scan_config.file_groups[0].files()[0].clone();
    let mut p1_stream = topk_exec
        .spec
        .phase1_source
        .open_scan_batches(
            Arc::clone(&store),
            &topk_exec.spec.phase1_config,
            0,
            first_file,
        )
        .expect("open phase1")
        .await
        .expect("phase1 stream");
    let first_batch = p1_stream
        .next()
        .await
        .expect("phase1 batch")
        .expect("phase1 batch ok");
    let phase1_fields: Vec<String> = match first_batch {
        vortex_datafusion::VortexScanBatch::Vortex(arr) => arr
            .dtype()
            .as_struct_fields_opt()
            .expect("struct dtype")
            .names()
            .iter()
            .map(std::string::ToString::to_string)
            .collect(),
        vortex_datafusion::VortexScanBatch::Arrow(rb) => rb
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect(),
    };
    assert_eq!(
        phase1_fields,
        vec!["event_time".to_owned(), "search_phrase".to_owned()],
        "direct-emit Q26 Phase 1 projection must NOT include row_index()"
    );

    let out_schema = fused.schema();
    let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
    let fused_batches = collect(fused, ctx.task_ctx()).await.expect("fused");
    let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
    let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
    assert_eq!(fused_cat, base_cat, "Q26 direct-emit exact Top-K mismatch");
}

/// Proves multi-chunk `Chunked(Zoned, Zoned)` layouts traverse ALL chunks
/// with cumulative row offsets and chunk-local row clamping (never dropping
/// later chunks or extending a short chunk-final granule across chunk
/// boundaries).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_k_scan_multi_chunk_zoned_covers_all_chunks_with_chunk_local_clamping() {
    use std::num::NonZeroUsize;

    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::collect;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use object_store::{ObjectStore, ObjectStoreExt as _};
    use url::Url;
    use vortex::array::stream::ArrayStreamAdapter;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex::layout::LayoutStrategy;
    use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
    use vortex::layout::layouts::struct_::writer::StructStrategy;
    use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};
    use vortex_datafusion::VortexFormat;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("p1", DataType::Utf8, false),
        Field::new("p2", DataType::Utf8, false),
        Field::new("p3", DataType::Int64, false),
    ]));

    // Chunk 0 (5 rows, zone_len=4 -> zones [0..4), [4..5) short final granule).
    let chunk0 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![100, 110, 120, 130, 140])),
            Arc::new(StringArray::from(vec![
                "c0-0", "c0-1", "c0-2", "c0-3", "c0-4",
            ])),
            Arc::new(StringArray::from(vec!["a", "b", "c", "d", "e"])),
            Arc::new(Int64Array::from(vec![0, 1, 2, 3, 4])),
        ],
    )
    .expect("chunk0");
    // Chunk 1 (5 rows, zone_len=4 -> zones [5..9), [9..10); winning rows 1 & 2 live here!).
    let chunk1 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![50, 1, 60, 2, 200])),
            Arc::new(StringArray::from(vec![
                "c1-0", "win1", "c1-2", "win2", "c1-4",
            ])),
            Arc::new(StringArray::from(vec!["f", "g", "h", "i", "j"])),
            Arc::new(Int64Array::from(vec![5, 6, 7, 8, 9])),
        ],
    )
    .expect("chunk1");

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let v_chunk0 = session
        .arrow()
        .from_arrow_record_batch(chunk0.clone(), &chunk0.schema())
        .expect("chunk0 to vortex");
    let v_chunk1 = session
        .arrow()
        .from_arrow_record_batch(chunk1.clone(), &chunk1.schema())
        .expect("chunk1 to vortex");
    let dtype = v_chunk0.dtype().clone();

    // Build explicit `Struct(Chunked(Repartition(Zoned(block_size=4))))`
    // strategy so each streamed chunk becomes its own `Zoned` child inside
    // a `Chunked` parent with a short final granule `(4, 5)` in chunk 0.
    let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
    let chunked_flat: Arc<dyn LayoutStrategy> =
        Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
    let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
        chunked_flat,
        Arc::clone(&flat),
        ZonedLayoutOptions {
            block_size: NonZeroUsize::new(4).expect("nonzero"),
            ..ZonedLayoutOptions::default()
        },
    ));
    let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
        zoned,
        RepartitionWriterOptions {
            block_size_minimum: 0,
            block_len_multiple: 4,
            block_size_target: None,
            canonicalize: false,
        },
    ));
    let chunked_zoned: Arc<dyn LayoutStrategy> = Arc::new(ChunkedLayoutStrategy::new(repartition));
    let root_strategy: Arc<dyn LayoutStrategy> =
        Arc::new(StructStrategy::new(Arc::clone(&flat), chunked_zoned));

    let stream = ArrayStreamAdapter::new(
        dtype,
        futures_util::stream::iter([Ok(v_chunk0), Ok(v_chunk1)]),
    );
    let path = ObjPath::from("multi_chunk_zoned/part-0.vortex");
    let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
        .await
        .expect("open writer");
    session
        .write_options()
        .with_strategy(root_strategy)
        .write(&mut writer, stream)
        .await
        .expect("write vortex");
    vortex::io::VortexWrite::shutdown(&mut writer)
        .await
        .expect("shutdown writer");

    let meta = store.head(&path).await.expect("head");
    let pf = PartitionedFile::from(meta);
    let cancel = CancellationToken::new();
    let plan = open_primary_col_zoned_plan(&session, &store, &pf, "event_time", &cancel)
        .await
        .expect("open plan")
        .expect("multi-chunk zoned plan must be discovered");
    assert_eq!(
        plan.spans.len(),
        2,
        "expected both Chunked(Zoned) spans to be discovered"
    );
    let granules = read_zoned_plan_granules(&session, &plan, &cancel)
        .await
        .expect("read granules")
        .expect("granules must decode contiguously");
    let ranges: Vec<(u64, u64)> = granules.iter().map(|g| g.row_range).collect();
    assert_eq!(
        ranges,
        vec![(0, 4), (4, 5), (5, 9), (9, 10)],
        "chunk-final granule (4, 5) must clamp to chunk 0 and chunk 1 must start at offset 5"
    );

    let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
    runtime.register_object_store(
        &Url::parse("memory://topk-multichunk/").expect("url"),
        Arc::clone(&store),
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), runtime);
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url =
        ListingTableUrl::parse("memory://topk-multichunk/multi_chunk_zoned/").expect("table url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let sql = "SELECT event_time, p1, p2, p3 FROM t ORDER BY event_time ASC LIMIT 2";
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let plan_for_fuse = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
    let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");

    let out_schema = fused.schema();
    let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
    let fused_batches = collect(Arc::clone(&fused), ctx.task_ctx())
        .await
        .expect("fused");
    let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
    let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
    assert_eq!(
        fused_cat, base_cat,
        "multi-chunk Zoned Top-K must include winning rows from chunk 1"
    );
    let pruned = topk_exec
        .metrics()
        .and_then(|m| m.sum_by_name(TOPK_GRANULES_PRUNED_METRIC))
        .map_or(0, |v| v.as_usize());
    assert!(
        pruned > 0,
        "multi-chunk Zoned Top-K must prune strictly worse granules from chunk 0 / chunk 1 tail, got pruned={pruned}"
    );
}

/// Proves that float `ASC` Top-K declines pruning for any granule with
/// `nan_count != Some(0)` so negative `NaN` (`-NaN < -inf` under
/// `total_cmp`) is NEVER skipped when `Zoned` min statistics omit NaNs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_k_scan_float_asc_never_prunes_negative_nan_granule() {
    use arrow::array::Float64Array;
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::collect;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStore;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex_datafusion::VortexFormat;

    // Unit-level bound check: ASC must also refuse pruning when `nan_count != Some(0)`.
    let mut g_nan = make_granule(
        (0, 3),
        Some(StatScalar::F64(100.0)),
        Some(StatScalar::F64(200.0)),
        Some(3),
        Some(0),
        true,
    );
    g_nan.nan_count = Some(1);
    let asc_nulls_last = SortOptions {
        descending: false,
        nulls_first: false,
    };
    assert!(
        !can_prune_granule(
            &g_nan,
            &DataType::Float64,
            &SortVal::F64(1.0),
            asc_nulls_last
        ),
        "float ASC granule with nan_count > 0 must NEVER be pruned (may hold -NaN)"
    );
    g_nan.nan_count = None;
    assert!(
        !can_prune_granule(
            &g_nan,
            &DataType::Float64,
            &SortVal::F64(1.0),
            asc_nulls_last
        ),
        "float ASC granule with unknown nan_count must NEVER be pruned"
    );

    // End-to-end check with negative NaN alongside large finite values in part-2.
    let neg_nan = f64::from_bits(0xFFF8_0000_0000_0000);
    assert!(neg_nan.is_nan() && neg_nan.is_sign_negative());
    let schema = Arc::new(Schema::new(vec![
        Field::new("score", DataType::Float64, false),
        Field::new("p1", DataType::Utf8, false),
        Field::new("p2", DataType::Utf8, false),
        Field::new("p3", DataType::Int64, false),
    ]));
    let parts = [
        vec![1.0_f64, 2.0, 3.0],
        vec![10.0_f64, 20.0, 30.0],
        vec![neg_nan, 100.0, 200.0],
    ];
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    for (idx, vals) in parts.into_iter().enumerate() {
        let n = vals.len();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Float64Array::from(vals)),
                Arc::new(StringArray::from(vec![format!("p1-{idx}"); n])),
                Arc::new(StringArray::from(vec![format!("p2-{idx}"); n])),
                Arc::new(Int64Array::from(vec![i64::try_from(idx).expect("idx"); n])),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("neg_nan_asc/part-{idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown writer");
    }

    let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
    runtime.register_object_store(
        &Url::parse("memory://topk-neg-nan/").expect("url"),
        Arc::clone(&store),
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), runtime);
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url =
        ListingTableUrl::parse("memory://topk-neg-nan/neg_nan_asc/").expect("table url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");

    let sql = "SELECT score, p1, p2, p3 FROM t ORDER BY score ASC LIMIT 2";
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let plan_for_fuse = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
    assert!(
        find_top_k_exec(&fused).is_some(),
        "expected VortexTopKScanExec for wide Float64 Top-K"
    );

    let out_schema = fused.schema();
    let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
    let fused_batches = collect(fused, ctx.task_ctx()).await.expect("fused");
    let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
    let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");

    let base_scores = base_cat
        .column(0)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("base f64");
    let fused_scores = fused_cat
        .column(0)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("fused f64");
    assert_eq!(fused_scores.len(), 2);
    assert!(
        fused_scores.value(0).is_nan() && fused_scores.value(0).is_sign_negative(),
        "negative NaN must win ASC Top-K, got {:?}",
        fused_scores.value(0)
    );
    assert_eq!(
        fused_scores.value(0).to_bits(),
        base_scores.value(0).to_bits(),
        "row 0 bit-level parity with baseline"
    );
    assert_eq!(
        fused_scores.value(1).to_bits(),
        base_scores.value(1).to_bits(),
        "row 1 bit-level parity with baseline"
    );
}

/// Verifies `coalesce_full_file_ranges` collapses contiguous `0..size`
/// byte-range slices into ONE unsliced `PartitionedFile` (`range: None`)
/// while preserving partial subsets, gapped ranges, overlapping ranges,
/// files with `VortexAccessPlan`, and already-unsliced files untouched.
#[test]
fn coalesce_full_file_ranges_collapses_contiguous_and_preserves_partial_subsets() {
    use datafusion::datasource::listing::FileRange;
    use datafusion::datasource::physical_plan::FileGroup;

    let make_ranged = |path: &str, size: u64, start: i64, end: i64| {
        let mut pf = PartitionedFile::new(path, size);
        pf.range = Some(FileRange { start, end });
        pf
    };

    // 1. Contiguous 3-way split across multiple FileGroups -> collapses to 1 unsliced file.
    let full_a = make_ranged("full_a.vortex", 900, 0, 300);
    let full_b = make_ranged("full_a.vortex", 900, 300, 600);
    let full_c = make_ranged("full_a.vortex", 900, 600, 900);

    // 2. Partial genuine subset (`0..500` of `1000`) -> must NOT coalesce.
    let partial = make_ranged("partial.vortex", 1000, 0, 500);

    // 3. Gapped slices (`0..400` and `500..1000`) -> must NOT coalesce.
    let gap1 = make_ranged("gapped.vortex", 1000, 0, 400);
    let gap2 = make_ranged("gapped.vortex", 1000, 500, 1000);

    // 4. Overlapping slices (`0..600` and `400..1000`) -> must NOT coalesce.
    let ov1 = make_ranged("overlap.vortex", 1000, 0, 600);
    let ov2 = make_ranged("overlap.vortex", 1000, 400, 1000);

    // 5. Full range WITH a custom `VortexAccessPlan` -> must NOT coalesce.
    let mut with_plan = make_ranged("planned.vortex", 500, 0, 500);
    with_plan
        .extensions
        .insert(VortexAccessPlan::default().with_row_range(0..10));

    // 6. Already unsliced -> preserved untouched.
    let unsliced = PartitionedFile::new("already_unsliced.vortex", 700);

    let groups = vec![
        FileGroup::new(vec![full_a, partial, gap1, ov1]),
        FileGroup::new(vec![full_b, gap2, ov2, with_plan]),
        FileGroup::new(vec![full_c, unsliced]),
    ];

    let out = coalesce_full_file_ranges(&groups);
    let find_all = |name: &str| -> Vec<&PartitionedFile> {
        out.iter()
            .filter(|(_, f)| f.object_meta.location.as_ref() == name)
            .map(|(_, f)| f)
            .collect()
    };

    let full_out = find_all("full_a.vortex");
    assert_eq!(full_out.len(), 1, "contiguous 0..size must collapse to 1");
    assert!(
        full_out[0].range.is_none(),
        "collapsed file must have range: None"
    );

    let partial_out = find_all("partial.vortex");
    assert_eq!(partial_out.len(), 1);
    assert_eq!(partial_out[0].range, Some(FileRange { start: 0, end: 500 }));

    let gap_out = find_all("gapped.vortex");
    assert_eq!(gap_out.len(), 2, "gapped slices must remain separate");
    assert!(gap_out.iter().all(|f| f.range.is_some()));

    let ov_out = find_all("overlap.vortex");
    assert_eq!(ov_out.len(), 2, "overlapping slices must remain separate");
    assert!(ov_out.iter().all(|f| f.range.is_some()));

    let plan_out = find_all("planned.vortex");
    assert_eq!(plan_out.len(), 1);
    assert_eq!(plan_out[0].range, Some(FileRange { start: 0, end: 500 }));
    assert!(plan_out[0].extensions.get::<VortexAccessPlan>().is_some());

    let unsliced_out = find_all("already_unsliced.vortex");
    assert_eq!(unsliced_out.len(), 1);
    assert!(unsliced_out[0].range.is_none());
}

/// Verifies that a repartitioned `VortexTopKScanExec` whose `FileScanConfig`
/// has contiguous `0..size` `FileRange` slices unlocks `Zoned` granule
/// pruning (`topk_granules_pruned > 0`) and returns exact Top-K results.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repartitioned_vortex_top_k_scan_unlocks_zoned_granule_pruning() {
    use std::num::NonZeroUsize;

    use datafusion::datasource::listing::FileRange;
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};
    use datafusion::physical_plan::collect;
    use datafusion::prelude::SessionConfig;
    use object_store::ObjectStoreExt as _;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, StructArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::LayoutStrategy;
    use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
    use vortex::layout::layouts::struct_::writer::StructStrategy;
    use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};

    let session = crate::oracle::vortex_scan::oracle_vortex_session();
    // 8 zones x 512 rows = 4096 rows, ascending `ts` per zone.
    let mut ts_vals = Vec::with_capacity(4096);
    let mut payload_vals = Vec::with_capacity(4096);
    for zone in 0..8_i64 {
        for r in 0..512_i64 {
            ts_vals.push(zone * 10_000 + r);
            payload_vals.push(zone * 1_000 + r);
        }
    }
    let struct_arr = StructArray::try_new(
        FieldNames::from(["ts", "payload"]),
        vec![
            PrimitiveArray::from_iter(ts_vals).into_array(),
            PrimitiveArray::from_iter(payload_vals).into_array(),
        ],
        4096,
        Validity::NonNullable,
    )
    .expect("struct");

    let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
    let chunked_flat: Arc<dyn LayoutStrategy> =
        Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
    let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
        chunked_flat,
        Arc::clone(&flat),
        ZonedLayoutOptions {
            block_size: NonZeroUsize::new(512).expect("non-zero"),
            ..ZonedLayoutOptions::default()
        },
    ));
    let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
        zoned,
        RepartitionWriterOptions {
            block_size_minimum: 0,
            block_len_multiple: 512,
            block_size_target: None,
            canonicalize: false,
        },
    ));
    let root_strategy: Arc<dyn LayoutStrategy> =
        Arc::new(StructStrategy::new(Arc::clone(&flat), repartition));
    let mut raw = Vec::new();
    session
        .write_options()
        .with_strategy(root_strategy)
        .write(&mut raw, struct_arr.into_array().to_array_stream())
        .await
        .expect("write zoned vortex");

    let file_size = raw.len() as u64;
    let mid = i64::try_from(file_size / 2).expect("mid");
    let end = i64::try_from(file_size).expect("end");

    let store = Arc::new(InMemory::new());
    let path = "repart_topk/part-0.vortex";
    store
        .put(&ObjectPath::from(path), raw.into())
        .await
        .expect("put");

    let schema = Arc::new(arrow::datatypes::Schema::new(vec![
        arrow::datatypes::Field::new("ts", DataType::Int64, false),
        arrow::datatypes::Field::new("payload", DataType::Int64, false),
    ]));
    let vortex_source = VortexSource::new(Arc::clone(&schema).into(), session);

    // Simulate DataFusion `repartitioned(...)`: split 0..size across 2 FileGroups.
    let mut slice0 = PartitionedFile::new(path, file_size);
    slice0.range = Some(FileRange { start: 0, end: mid });
    let mut slice1 = PartitionedFile::new(path, file_size);
    slice1.range = Some(FileRange { start: mid, end });

    let fsc = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://repart-topk").expect("url"),
        Arc::new(vortex_source.clone()) as Arc<dyn FileSource>,
    )
    .with_file_groups(vec![
        FileGroup::new(vec![slice0]),
        FileGroup::new(vec![slice1]),
    ])
    .build();

    let ordering = LexOrdering::new(vec![PhysicalSortExpr {
        expr: Arc::new(Column::new("ts", 0)),
        options: SortOptions {
            descending: false,
            nulls_first: false,
        },
    }])
    .expect("ordering");

    let exec = Arc::new(
        VortexTopKScanExec::try_new(
            ordering,
            0,
            5,
            fsc,
            vortex_source,
            Arc::clone(&schema),
            None,
        )
        .expect("try_new"),
    );

    let runtime_env = Arc::new(RuntimeEnvBuilder::new().build().expect("runtime"));
    runtime_env.register_object_store(
        ObjectStoreUrl::parse("memory://repart-topk")
            .expect("url")
            .as_ref(),
        store,
    );
    let task_ctx = Arc::new(
        TaskContext::default()
            .with_session_config(SessionConfig::new().with_target_partitions(2))
            .with_runtime(runtime_env),
    );

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, task_ctx)
        .await
        .expect("collect");
    let cat = concat_batches(&schema, &batches).expect("concat");
    let ts_col = cat
        .column(0)
        .as_any()
        .downcast_ref::<arrow::array::Int64Array>()
        .expect("ts");
    assert_eq!(ts_col.values().as_ref(), &[0, 1, 2, 3, 4]);

    let metrics = exec.metrics().expect("metrics");
    let pruned = metrics
        .sum_by_name(TOPK_GRANULES_PRUNED_METRIC)
        .map_or(0, |v| v.as_usize());
    assert!(
        pruned > 0,
        "repartitioned 0..size VortexTopKScanExec must unlock Zoned granule pruning, got pruned={pruned}"
    );
}

/// Proves that unfiltered `ORDER BY col ASC/DESC LIMIT K` computes the exact
/// pre-scan `max_bound` / `min_bound` cutoff, immediately drops all provably
/// prunable granules before scheduling, coalesces surviving granules into
/// ONE `VortexAccessPlan` per surviving file, and preserves exact ties and
/// `NULLS FIRST` / `NULLS LAST` semantics.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zoned_unfiltered_prescan_cutoff_prunes_and_coalesces_per_file() {
    use std::num::NonZeroUsize;

    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::memory_pool::UnboundedMemoryPool;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::collect;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use object_store::{ObjectStore, ObjectStoreExt as _};
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex::layout::LayoutStrategy;
    use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
    use vortex::layout::layouts::struct_::writer::StructStrategy;
    use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};
    use vortex_datafusion::VortexFormat;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, true),
        Field::new("tie_key", DataType::Utf8, false),
        Field::new("p1", DataType::Utf8, false),
        Field::new("p2", DataType::Utf8, false),
        Field::new("p3", DataType::Int64, false),
    ]));

    // Build 2 files x 8 granules x 64 rows = 1,024 rows (16 granules total).
    // File 0:
    //   g0 [0..64):    [100..163]           (pruned ASC & DESC)
    //   g1 [64..128):  [10..73]             (survives ASC; has tie at 20 -> "z_tie")
    //   g2 [128..192): [500..563]           (pruned ASC)
    //   g3 [192..256): [20..83]             (survives ASC, non-adjacent to g1; has tie at 20 -> "a_tie")
    //   g4..g8:        [200..455]           (pruned ASC & DESC)
    // File 1:
    //   g0 [0..64):    [300..363]           (pruned ASC & DESC)
    //   g1 [64..128):  2 NULLs + [15..76]   (survives ASC + NULLS FIRST)
    //   g2..g7:        [400..499]           (pruned ASC & DESC)
    //   g7 [448..512): [600..663]           (survives DESC!)
    let mut f0_times: Vec<Option<i64>> = Vec::with_capacity(512);
    let mut f0_ties: Vec<String> = Vec::with_capacity(512);
    for g in 0..8_i64 {
        for r in 0..64_i64 {
            let val = match g {
                0 => 100 + r,
                1 => 10 + r,
                2 => 500 + r,
                3 => 20 + r,
                _ => 200 + (g - 4) * 64 + r,
            };
            let tie = if g == 1 && val == 20 {
                "z_tie".to_owned()
            } else if g == 3 && val == 20 {
                "a_tie".to_owned()
            } else {
                format!("f0-g{g}-r{r:02}")
            };
            f0_times.push(Some(val));
            f0_ties.push(tie);
        }
    }

    let mut f1_times: Vec<Option<i64>> = Vec::with_capacity(512);
    let mut f1_ties: Vec<String> = Vec::with_capacity(512);
    for g in 0..8_i64 {
        for r in 0..64_i64 {
            let val = match g {
                0 => Some(300 + r),
                1 if r < 2 => None,
                1 => Some(15 + (r - 2)),
                7 => Some(600 + r),
                _ => Some(400 + (g - 2) * 20 + r / 4),
            };
            f1_times.push(val);
            f1_ties.push(format!("f1-g{g}-r{r:02}"));
        }
    }

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut raw_morsels = Vec::new();
    for (idx, (times, ties)) in [(f0_times, f0_ties), (f1_times, f1_ties)]
        .into_iter()
        .enumerate()
    {
        let n = times.len();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(times)),
                Arc::new(StringArray::from(ties)),
                Arc::new(StringArray::from(vec![format!("p1-{idx}"); n])),
                Arc::new(StringArray::from(vec![format!("p2-{idx}"); n])),
                Arc::new(Int64Array::from(vec![i64::try_from(idx).expect("idx"); n])),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");

        let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
        let chunked_flat: Arc<dyn LayoutStrategy> =
            Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
        let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
            chunked_flat,
            Arc::clone(&flat),
            ZonedLayoutOptions {
                block_size: NonZeroUsize::new(64).expect("nonzero"),
                ..ZonedLayoutOptions::default()
            },
        ));
        let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
            zoned,
            RepartitionWriterOptions {
                block_size_minimum: 0,
                block_len_multiple: 64,
                block_size_target: None,
                canonicalize: false,
            },
        ));
        let root_strategy: Arc<dyn LayoutStrategy> =
            Arc::new(StructStrategy::new(Arc::clone(&flat), repartition));

        let path = ObjPath::from(format!("prescan_topk/part-{idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .with_strategy(root_strategy)
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown writer");

        let meta = store.head(&path).await.expect("head");
        raw_morsels.push(TopKMorsel {
            group_idx: 0,
            file: PartitionedFile::from(meta),
            file_idx: u32::try_from(idx).expect("file_idx"),
            granule_stats: None,
            ordered_prunable: false,
            granule_count: 1,
        });
    }

    let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
    let cancel = CancellationToken::new();

    // 1. Direct verification of ASC NULLS LAST pre-scan cutoff + per-file coalescing.
    let mut sched_res = FusedReservation::new("test_prescan_asc", &pool);
    let (asc_morsels, _owned, asc_pre_pruned) = try_expand_zoned_granule_morsels(
        &raw_morsels,
        &session,
        &store,
        "event_time",
        &DataType::Int64,
        SortOptions {
            descending: false,
            nulls_first: false,
        },
        5,
        false,
        0,
        &mut sched_res,
        None,
        &cancel,
    )
    .await
    .expect("expand asc")
    .expect("zoned asc morsels");
    // Only f0 g1 [64..128), f0 g3 [192..256), and f1 g1 [64..128) survive -> 13 pruned!
    assert_eq!(
        asc_pre_pruned, 13,
        "expected 13 of 16 granules pre-pruned by ASC max_bound cutoff"
    );
    // Surviving granules coalesce into ONE `VortexAccessPlan` per surviving file (2 total).
    assert_eq!(
        asc_morsels.len(),
        2,
        "expected surviving granules coalesced into 1 morsel per surviving file"
    );
    let f0_morsel = asc_morsels
        .iter()
        .find(|m| m.file_idx == 0)
        .expect("file 0 morsel");
    let f0_ranges = f0_morsel
        .file
        .extensions
        .get::<VortexAccessPlan>()
        .and_then(VortexAccessPlan::row_ranges)
        .expect("file 0 row ranges");
    assert_eq!(
        f0_ranges,
        &[64..128, 192..256],
        "file 0 single VortexAccessPlan must contain only surviving granules"
    );

    // 2. Direct verification of DESC NULLS LAST: only f1 g7 [448..512) survives!
    let mut sched_res_desc = FusedReservation::new("test_prescan_desc", &pool);
    let (desc_morsels, _owned, desc_pre_pruned) = try_expand_zoned_granule_morsels(
        &raw_morsels,
        &session,
        &store,
        "event_time",
        &DataType::Int64,
        SortOptions {
            descending: true,
            nulls_first: false,
        },
        5,
        false,
        0,
        &mut sched_res_desc,
        None,
        &cancel,
    )
    .await
    .expect("expand desc")
    .expect("zoned desc morsels");
    assert_eq!(desc_pre_pruned, 15, "only f1 g7 survives DESC cutoff=600");
    assert_eq!(desc_morsels.len(), 1, "only 1 file survives DESC");
    assert_eq!(desc_morsels[0].file_idx, 1);
    assert_eq!(
        desc_morsels[0]
            .file
            .extensions
            .get::<VortexAccessPlan>()
            .and_then(VortexAccessPlan::row_ranges),
        Some(std::slice::from_ref(&(448..512)))
    );

    // 3. Direct verification of ASC NULLS FIRST LIMIT 2: f1 g1 has 2 NULLs -> cutoff = Null!
    let mut sched_res_nf = FusedReservation::new("test_prescan_nf", &pool);
    let (nf_morsels, _owned, nf_pre_pruned) = try_expand_zoned_granule_morsels(
        &raw_morsels,
        &session,
        &store,
        "event_time",
        &DataType::Int64,
        SortOptions {
            descending: false,
            nulls_first: true,
        },
        2,
        false,
        0,
        &mut sched_res_nf,
        None,
        &cancel,
    )
    .await
    .expect("expand nf")
    .expect("zoned nf morsels");
    assert_eq!(
        nf_pre_pruned, 15,
        "all 15 non-null granules must be pre-pruned when 2 NULLs satisfy NULLS FIRST LIMIT 2"
    );
    assert_eq!(nf_morsels.len(), 1);
    assert_eq!(nf_morsels[0].file_idx, 1);

    // 4. End-to-end SQL parity across ASC/DESC and NULLS FIRST/LAST (including ties).
    let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
    runtime.register_object_store(
        &Url::parse("memory://topk-prescan/").expect("url"),
        Arc::clone(&store),
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), runtime);
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url =
        ListingTableUrl::parse("memory://topk-prescan/prescan_topk/").expect("table url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    for (label, sql) in [
        (
            "asc_nulls_last_tie",
            "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time ASC NULLS LAST, tie_key ASC LIMIT 18",
        ),
        (
            "asc_nulls_first",
            "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time ASC NULLS FIRST, tie_key ASC LIMIT 5",
        ),
        (
            "desc_nulls_last",
            "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time DESC NULLS LAST, tie_key ASC LIMIT 5",
        ),
        (
            "desc_nulls_first",
            "SELECT event_time, tie_key, p1, p2, p3 FROM t ORDER BY event_time DESC NULLS FIRST, tie_key ASC LIMIT 5",
        ),
    ] {
        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let plan_for_fuse = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
        let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");

        let out_schema = fused.schema();
        let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
        let fused_batches = collect(Arc::clone(&fused), ctx.task_ctx())
            .await
            .expect("fused");
        let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
        let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
        assert_eq!(fused_cat, base_cat, "{label}: exact Top-K parity mismatch");

        let metrics = topk_exec.metrics().expect("metrics");
        let pruned = metrics
            .sum_by_name(TOPK_GRANULES_PRUNED_METRIC)
            .map_or(0, |v| v.as_usize());
        let claimed = metrics
            .sum_by_name(TOPK_GRANULES_CLAIMED_METRIC)
            .map_or(0, |v| v.as_usize());
        assert!(
            pruned >= 13,
            "{label}: expected >= 13 pruned granules, got {pruned}"
        );
        assert!(
            claimed <= 2,
            "{label}: expected at most 1 scan open per surviving file (<= 2), got claimed={claimed}"
        );
    }
}

/// Proves that filtered `ORDER BY col LIMIT K` (`predicate.is_some()`) does
/// NOT apply the unfiltered `max_bound` pre-scan cutoff (preserving winning
/// rows in late high-key granules) and batches granules into multi-granule
/// per-file waves instead of emitting one `open_scan_batches` per granule.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zoned_filtered_top_k_skips_unfiltered_cutoff_and_batches_into_waves() {
    use std::num::NonZeroUsize;

    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::memory_pool::UnboundedMemoryPool;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::collect;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use object_store::{ObjectStore, ObjectStoreExt as _};
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex::layout::LayoutStrategy;
    use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
    use vortex::layout::layouts::struct_::writer::StructStrategy;
    use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};
    use vortex_datafusion::VortexFormat;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("tag", DataType::Utf8, false),
        Field::new("p1", DataType::Utf8, false),
        Field::new("p2", DataType::Utf8, false),
    ]));

    // 2 files x 40 granules x 16 rows = 1,280 rows (80 granules total).
    // Granules 0..39 have low event_time and tag="miss".
    // Only granule 39 (highest event_time!) has tag="hit" — an unfiltered
    // max_bound cutoff would wrongly drop granule 39!
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut raw_morsels = Vec::new();
    for file_idx in 0..2_i64 {
        let mut times = Vec::with_capacity(640);
        let mut tags = Vec::with_capacity(640);
        let mut p1s = Vec::with_capacity(640);
        let mut p2s = Vec::with_capacity(640);
        for g in 0..40_i64 {
            for r in 0..16_i64 {
                if g == 39 {
                    times.push(100_000 + file_idx * 100 + r);
                    tags.push("hit".to_owned());
                } else {
                    times.push(g * 100 + file_idx * 50 + r);
                    tags.push("miss".to_owned());
                }
                p1s.push(format!("p1-{file_idx}-{g}-{r}"));
                p2s.push(format!("p2-{file_idx}-{g}-{r}"));
            }
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(times)),
                Arc::new(StringArray::from(tags)),
                Arc::new(StringArray::from(p1s)),
                Arc::new(StringArray::from(p2s)),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");

        let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
        let chunked_flat: Arc<dyn LayoutStrategy> =
            Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
        let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
            chunked_flat,
            Arc::clone(&flat),
            ZonedLayoutOptions {
                block_size: NonZeroUsize::new(16).expect("nonzero"),
                ..ZonedLayoutOptions::default()
            },
        ));
        let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
            zoned,
            RepartitionWriterOptions {
                block_size_minimum: 0,
                block_len_multiple: 16,
                block_size_target: None,
                canonicalize: false,
            },
        ));
        let root_strategy: Arc<dyn LayoutStrategy> =
            Arc::new(StructStrategy::new(Arc::clone(&flat), repartition));

        let path = ObjPath::from(format!("filtered_waves/part-{file_idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .with_strategy(root_strategy)
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown writer");

        let meta = store.head(&path).await.expect("head");
        raw_morsels.push(TopKMorsel {
            group_idx: 0,
            file: PartitionedFile::from(meta),
            file_idx: u32::try_from(file_idx).expect("file_idx"),
            granule_stats: None,
            ordered_prunable: false,
            granule_count: 1,
        });
    }

    // 1. Direct verification: `has_predicate = true` skips unfiltered cutoff
    //    (`pre_pruned == 0`), preserves all 80 granules, and batches them
    //    into far fewer than 80 per-file wave morsels with monotone bounds.
    let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
    let cancel = CancellationToken::new();
    let asc_opts = SortOptions {
        descending: false,
        nulls_first: false,
    };
    let mut sched_res = FusedReservation::new("test_filtered_waves", &pool);
    let (batch_morsels, _owned, pre_pruned) = try_expand_zoned_granule_morsels(
        &raw_morsels,
        &session,
        &store,
        "event_time",
        &DataType::Int64,
        asc_opts,
        5,
        true,
        0,
        &mut sched_res,
        None,
        &cancel,
    )
    .await
    .expect("expand filtered")
    .expect("filtered wave morsels");

    assert_eq!(
        pre_pruned, 0,
        "filtered query must NOT apply unfiltered max_bound pre-scan cutoff"
    );
    let total_covered_granules: usize = batch_morsels.iter().map(|m| m.granule_count).sum();
    assert_eq!(
        total_covered_granules, 80,
        "all 80 granules must be preserved in filtered waves"
    );
    assert!(
        batch_morsels.len() <= 6,
        "80 granules across 2 files must batch into <= 6 per-file wave morsels, got {}",
        batch_morsels.len()
    );
    // Verify strict monotonicity of wave `best_possible` bounds.
    let mut prev_best: Option<SortVal> = None;
    for m in &batch_morsels {
        assert!(
            m.ordered_prunable,
            "every wave morsel must be ordered_prunable"
        );
        let best = granule_best_possible_value(
            m.granule_stats.as_ref().expect("wave granule_stats"),
            &DataType::Int64,
            asc_opts,
        )
        .expect("wave best_possible");
        if let Some(ref pb) = prev_best {
            assert_ne!(
                best.cmp_with(pb, asc_opts),
                Ordering::Less,
                "wave morsel best_possible must be monotonically non-decreasing"
            );
        }
        prev_best = Some(best);
    }

    // 2. End-to-end SQL execution with pushed filter `WHERE tag = 'hit'`.
    let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
    runtime.register_object_store(
        &Url::parse("memory://topk-filtered-waves/").expect("url"),
        Arc::clone(&store),
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), runtime);
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url =
        ListingTableUrl::parse("memory://topk-filtered-waves/filtered_waves/").expect("table url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let sql =
        "SELECT event_time, tag, p1, p2 FROM t WHERE tag = 'hit' ORDER BY event_time ASC LIMIT 5";
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let plan_for_fuse = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
    let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");

    let out_schema = fused.schema();
    let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
    let fused_batches = collect(Arc::clone(&fused), ctx.task_ctx())
        .await
        .expect("fused");
    let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
    let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
    assert_eq!(
        fused_cat, base_cat,
        "filtered Top-K must return exact rows from late high-key granule 39"
    );
    assert_eq!(fused_cat.num_rows(), 5);

    let claimed = topk_exec
        .metrics()
        .and_then(|m| m.sum_by_name(TOPK_GRANULES_CLAIMED_METRIC))
        .map_or(0, |v| v.as_usize());
    assert!(
        claimed <= 6,
        "filtered 80-granule scan must open <= 6 per-file waves instead of 80 granules, got claimed={claimed}"
    );
}

/// Verifies filtered Top-K closure (`Q23`–`Q26` contract) across:
/// - early waves with zero predicate matches followed by better winners in later files,
/// - equal boundary leading keys (`Ordering::Equal` ties NEVER pruned),
/// - `NULL` leading keys under both `NULLS FIRST` and `NULLS LAST`,
/// - `OFFSET` + `LIMIT`,
/// - multi-column `Q26`-shaped ordering (`ORDER BY event_time, search_phrase`),
/// - and monotonic dynamic bound expression construction + cross-worker partial arming.
#[tokio::test]
async fn filtered_top_k_dynamic_bound_closure_waves_ties_nulls_and_multi_col() {
    use std::num::NonZeroUsize;

    use arrow::array::{Int64Array, StringViewArray};
    use arrow::datatypes::{Field, Schema};
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::collect;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex::layout::LayoutStrategy;
    use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
    use vortex::layout::layouts::struct_::writer::StructStrategy;
    use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};
    use vortex_datafusion::VortexFormat;

    // 1. Direct verification of `build_dynamic_bound_expr`: ties (<=/>=),
    //    NULLS FIRST (OR IS NULL / IS NULL), NULLS LAST, and Float NaN skip.
    let col_expr: Arc<dyn PhysicalExpr> = Arc::new(Column::new("event_time", 0));
    let asc_nl = build_dynamic_bound_expr(
        &col_expr,
        &SortVal::I64(42),
        &DataType::Int64,
        SortOptions {
            descending: false,
            nulls_first: false,
        },
        true,
    )
    .expect("ASC NULLS LAST bound");
    assert!(format!("{asc_nl}").contains("<="), "got {asc_nl}");
    assert!(!format!("{asc_nl}").contains("IS NULL"), "got {asc_nl}");

    let asc_nf = build_dynamic_bound_expr(
        &col_expr,
        &SortVal::I64(42),
        &DataType::Int64,
        SortOptions {
            descending: false,
            nulls_first: true,
        },
        true,
    )
    .expect("ASC NULLS FIRST nullable bound");
    assert!(format!("{asc_nf}").contains("<="), "got {asc_nf}");
    assert!(format!("{asc_nf}").contains("IS NULL"), "got {asc_nf}");

    let null_nf = build_dynamic_bound_expr(
        &col_expr,
        &SortVal::Null,
        &DataType::Int64,
        SortOptions {
            descending: false,
            nulls_first: true,
        },
        true,
    )
    .expect("NULLS FIRST with Null bound must yield IS NULL");
    assert!(format!("{null_nf}").contains("IS NULL"), "got {null_nf}");

    assert!(
        build_dynamic_bound_expr(
            &col_expr,
            &SortVal::Null,
            &DataType::Int64,
            SortOptions {
                descending: false,
                nulls_first: false,
            },
            true,
        )
        .is_none(),
        "NULLS LAST with Null worst cannot prune"
    );
    assert!(
        build_dynamic_bound_expr(
            &col_expr,
            &SortVal::F64(1.0),
            &DataType::Float64,
            SortOptions {
                descending: false,
                nulls_first: false,
            },
            true,
        )
        .is_none(),
        "Float64 skips dynamic SQL bound to preserve total_cmp NaN semantics"
    );

    // 2. Direct verification of memory-governed cross-worker partial arming
    //    on `SharedTopKBound` (verifying both arming and pool release).
    let partials_pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
    let mut partials_res = FusedReservation::new("test_shared_bound_partials", &partials_pool);
    partials_res
        .sync_exact(16 * size_of::<SortVal>())
        .expect("reserve partials");
    let shared = SharedTopKBound {
        primary_opts: SortOptions {
            descending: false,
            nulls_first: false,
        },
        primary_dt: DataType::Int64,
        primary_nullable: true,
        heap_limit: 4,
        track_cross_worker: true,
        armed: AtomicBool::new(false),
        dynamic_filter: None,
        worst_primary: Mutex::new(None),
        worker_partials: Mutex::new(Some(CrossWorkerPartials {
            slots: vec![Vec::with_capacity(4), Vec::with_capacity(4)],
            combined: Vec::with_capacity(8),
            _reservation: partials_res,
        })),
    };
    let mut h0 = BinaryHeap::new();
    let mut h1 = BinaryHeap::new();
    let make_entry = |v: i64, r: u64| HeapEntry {
        keys: vec![SortVal::I64(v)],
        options: Arc::from([SortOptions {
            descending: false,
            nulls_first: false,
        }]),
        file_idx: 0,
        row_idx: r,
    };
    h0.push(make_entry(100, 1));
    h0.push(make_entry(300, 2));
    shared.report_worker_partial(0, &h0);
    assert!(
        shared.current_worst().is_none(),
        "2 < 4 matches must not arm bound yet"
    );
    h1.push(make_entry(200, 3));
    h1.push(make_entry(400, 4));
    shared.report_worker_partial(1, &h1);
    assert_eq!(
        shared.current_worst(),
        Some(SortVal::I64(400)),
        "combined 4 matches across 2 workers must immediately arm 4th bound"
    );
    assert_eq!(
        partials_pool.reserved(),
        0,
        "partial-tracking reservation must be released immediately after arming"
    );

    // 3. End-to-end multi-file Zoned Vortex test:
    //    - File 0: early granules have NO matches (`search_phrase = ""`), late
    //      granules have matches with ties at `event_time = 200` and NULLs.
    //    - File 1: overlaps File 0 and holds BETTER winners (`event_time = 50`,
    //      ties at `event_time = 200` with lexicographically smaller `search_phrase`).
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, true),
        Field::new("search_phrase", DataType::Utf8View, false),
        Field::new("p1", DataType::Int64, false),
        Field::new("p2", DataType::Int64, false),
    ]));

    let num_granules = 12usize;
    let granule_rows = 64usize;
    let total_rows = num_granules * granule_rows;
    for file_idx in 0usize..2 {
        let mut event_times: Vec<Option<i64>> = Vec::with_capacity(total_rows);
        let mut phrases: Vec<String> = Vec::with_capacity(total_rows);
        let mut p1s: Vec<i64> = Vec::with_capacity(total_rows);
        let mut p2s: Vec<i64> = Vec::with_capacity(total_rows);
        for g in 0..num_granules {
            for r in 0..granule_rows {
                let gid = i64::try_from(g).expect("g");
                let rid = i64::try_from(r).expect("r");
                let (et, phrase) = if file_idx == 0 {
                    if g < 4 {
                        // Early wave: very small event_time, but predicate misses!
                        (Some(10 + gid * 5 + (rid % 3)), String::new())
                    } else if g == 4 && r < 2 {
                        (None, format!("null_f0_{r}"))
                    } else if g == 6 && r < 4 {
                        // Equal boundary ties at event_time = 200 with larger search_phrase.
                        (Some(200), format!("z_tie_{r}"))
                    } else {
                        (Some(500 + gid * 100 + rid), format!("late_f0_{g}_{r}"))
                    }
                } else if g == 0 && r < 3 {
                    // Better winners in file 1!
                    (Some(50 + rid * 10), format!("early_f1_{r}"))
                } else if g == 5 && r < 4 {
                    // Equal boundary ties at event_time = 200 with smaller search_phrase.
                    (Some(200), format!("a_tie_{r}"))
                } else if g == 7 && r == 0 {
                    (None, "null_f1_0".to_owned())
                } else {
                    (Some(600 + gid * 100 + rid), String::new())
                };
                event_times.push(et);
                phrases.push(phrase);
                p1s.push(gid * 1000 + rid);
                p2s.push(i64::try_from(file_idx).expect("f") * 10_000 + rid);
            }
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(event_times)),
                Arc::new(StringViewArray::from(
                    phrases.iter().map(String::as_str).collect::<Vec<_>>(),
                )),
                Arc::new(Int64Array::from(p1s)),
                Arc::new(Int64Array::from(p2s)),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
        let chunked_flat: Arc<dyn LayoutStrategy> =
            Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
        let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
            chunked_flat,
            Arc::clone(&flat),
            ZonedLayoutOptions {
                block_size: NonZeroUsize::new(granule_rows).expect("nonzero"),
                ..ZonedLayoutOptions::default()
            },
        ));
        let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
            zoned,
            RepartitionWriterOptions {
                block_size_minimum: 0,
                block_len_multiple: granule_rows,
                block_size_target: None,
                canonicalize: false,
            },
        ));
        let root_strategy: Arc<dyn LayoutStrategy> =
            Arc::new(StructStrategy::new(Arc::clone(&flat), repartition));
        let path = ObjPath::from(format!("e2_closure/part-{file_idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .with_strategy(root_strategy)
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown writer");
    }

    let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
    runtime.register_object_store(
        &Url::parse("memory://topk-e2-closure/").expect("url"),
        Arc::clone(&store),
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), runtime);
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url =
        ListingTableUrl::parse("memory://topk-e2-closure/e2_closure/").expect("table url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");

    for (label, sql) in [
        (
            "q26_multi_col_ties_and_late_winners",
            "SELECT event_time, search_phrase, p1, p2 FROM t WHERE search_phrase <> '' ORDER BY event_time ASC NULLS LAST, search_phrase ASC LIMIT 6",
        ),
        (
            "q26_offset_across_tie_boundary",
            "SELECT event_time, search_phrase, p1, p2 FROM t WHERE search_phrase <> '' ORDER BY event_time ASC NULLS LAST, search_phrase ASC LIMIT 4 OFFSET 3",
        ),
        (
            "filtered_nulls_first",
            "SELECT event_time, search_phrase, p1, p2 FROM t WHERE search_phrase <> '' ORDER BY event_time ASC NULLS FIRST, search_phrase ASC LIMIT 5",
        ),
        (
            "filtered_desc_nulls_last",
            "SELECT event_time, search_phrase, p1, p2 FROM t WHERE search_phrase <> '' ORDER BY event_time DESC NULLS LAST, search_phrase DESC LIMIT 5",
        ),
    ] {
        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let plan_for_fuse = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
        assert!(
            find_top_k_exec(&fused).is_some(),
            "{label}: expected VortexTopKScanExec"
        );
        let out_schema = fused.schema();
        let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
        let fused_batches = collect(fused, ctx.task_ctx()).await.expect("fused");
        let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
        let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
        assert_eq!(
            fused_cat, base_cat,
            "{label}: filtered Top-K parity mismatch"
        );
    }
}

/// Verifies that Phase 2 coalesces winner reads per winning file, reuses
/// Phase-1 opened `VortexFile` handles and `ScanCache` with zero redundant
/// file opens (`files_opened` never double-opens winning files and
/// `scans_built` is minimal), projects zero payload columns in Phase 1,
/// preserves exact tie/NULL/OFFSET SQL parity vs DataFusion (including the
/// single-batch identity-order fast path), refuses tight-pool OOM cleanly,
/// and settles `pool.reserved() == 0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topk_phase2_coalesces_winner_reads_and_reuses_open_files() {
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, true),
        Field::new("tie_key", DataType::Int64, true),
        Field::new("payload_text", DataType::Utf8, false),
        Field::new("payload_id", DataType::Int64, false),
    ]));
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

    // Write 4 multi-granule Vortex files (256 rows each = 1024 rows total)
    // with deterministic ties, NULLs, and wide non-sort payload strings:
    // - file 0 has the earliest 4 distinct rows (0..4) in ascending row order
    //   plus ties at event_time=100 and NULLs.
    // - file 1 has ties at event_time=100 (interleaving with file 0) and mid keys.
    // - files 2 & 3 have higher keys plus NULLs and highest DESC keys.
    let num_files = 4usize;
    for file_idx in 0..4_i64 {
        let mut event_times: Vec<Option<i64>> = Vec::with_capacity(256);
        let mut tie_keys: Vec<Option<i64>> = Vec::with_capacity(256);
        let mut payloads: Vec<String> = Vec::with_capacity(256);
        let mut ids: Vec<i64> = Vec::with_capacity(256);

        for row in 0..256_i64 {
            let global_id = file_idx * 1000 + row;
            let (et, tk) = match (file_idx, row) {
                // File 0 rows 0..4: strict ascending unique winners for single-batch identity path.
                (0, 0..=3) => (Some(row * 10), Some(row)),
                // Ties across file 0 and file 1 at event_time = 100.
                (0, 10..=15) => (Some(100), Some(row * 2)),
                (1, 10..=15) => (Some(100), Some(row * 2 + 1)),
                // NULL event_time rows across files 0 and 2.
                (0 | 2, 20..=21) => (None, Some(global_id)),
                // High DESC winners across files 2 and 3.
                (2, 240..=244) => (Some(900_000 + row * 2), Some(global_id)),
                (3, 240..=244) => (Some(900_000 + row * 2 + 1), Some(global_id)),
                _ => (Some(10_000 + file_idx * 1000 + row), Some(row % 17)),
            };
            event_times.push(et);
            tie_keys.push(tk);
            payloads.push(format!(
                "wide-payload-f{file_idx}-r{row:03}-{}",
                "x".repeat(128)
            ));
            ids.push(global_id);
        }

        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(event_times)),
                Arc::new(Int64Array::from(tie_keys)),
                Arc::new(StringArray::from(payloads)),
                Arc::new(Int64Array::from(ids)),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = object_store::path::Path::from(format!("topk_j4/part-{file_idx}.vortex"));
        let mut writer = vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");
    }

    let make_ctx = |pool: Arc<dyn MemoryPool>, target_partitions: usize| {
        let runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(pool)
            .build_arc()
            .expect("runtime");
        runtime.register_object_store(
            &url::Url::parse("memory://topk-j4/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(target_partitions),
            runtime,
        );
        let format = Arc::new(vortex_datafusion::VortexFormat::new(session.clone()));
        let opts = datafusion::datasource::listing::ListingOptions::new(format)
            .with_file_extension(".vortex");
        let table_url =
            datafusion::datasource::listing::ListingTableUrl::parse("memory://topk-j4/topk_j4/")
                .expect("url");
        let table = Arc::new(
            datafusion::datasource::listing::ListingTable::try_new(
                datafusion::datasource::listing::ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");
        ctx
    };

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;

    // 1. SQL parity across multi-file ties, NULLS FIRST/LAST, OFFSET, and
    //    single-file identity-order winners + metric assertions.
    for (label, sql, expected_limit, expected_sort_cols) in [
        (
            "multi_file_ties_and_offset",
            "SELECT event_time, tie_key, payload_text, payload_id FROM t ORDER BY event_time ASC NULLS LAST, tie_key ASC LIMIT 8 OFFSET 3",
            8_usize,
            2_usize,
        ),
        (
            "single_file_identity_fast_path",
            "SELECT event_time, tie_key, payload_text, payload_id FROM t ORDER BY event_time ASC NULLS LAST, tie_key ASC LIMIT 4",
            4_usize,
            2_usize,
        ),
        (
            "nulls_first_ties",
            "SELECT event_time, tie_key, payload_text, payload_id FROM t ORDER BY event_time ASC NULLS FIRST, tie_key ASC LIMIT 6",
            6_usize,
            2_usize,
        ),
        (
            "desc_nulls_last_offset",
            "SELECT event_time, tie_key, payload_text, payload_id FROM t ORDER BY event_time DESC NULLS LAST, tie_key DESC LIMIT 5 OFFSET 2",
            5_usize,
            2_usize,
        ),
    ] {
        let pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
        );
        let ctx = make_ctx(Arc::clone(&pool), 2);
        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let plan_for_fuse = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan_for_fuse);
        let topk = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");

        // Phase 1 must project ONLY sort columns (zero payload columns).
        assert_eq!(
            topk.spec.narrow_types.len(),
            expected_sort_cols,
            "{label}: Phase 1 must project zero payload columns"
        );
        assert!(
            !topk.skips_phase2(),
            "{label}: wide payload query must use Phase 2 late gather"
        );

        let out_schema = fused.schema();
        let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
        let fused_batches = collect(Arc::clone(&fused), ctx.task_ctx())
            .await
            .expect("fused");
        let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
        let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
        assert_eq!(fused_cat, base_cat, "{label}: Top-K SQL parity mismatch");

        let gathered = metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC)
            .expect("payload rows gathered metric");
        assert!(
            gathered > 0 && gathered <= expected_limit,
            "{label}: Phase 2 must gather <= limit ({expected_limit}) rows, got {gathered}"
        );
        assert_eq!(
            metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
            Some(gathered),
            "{label}: Phase 2 selection count must match gathered rows"
        );

        let files_opened = metric_count(topk, FILES_OPENED_METRIC).expect("files_opened");
        assert!(
            files_opened > 0 && files_opened <= num_files,
            "{label}: files_opened ({files_opened}) must not double-open winning files (num_files={num_files})"
        );
        let scans_built = metric_count(topk, SCANS_BUILT_METRIC).expect("scans_built");
        assert!(
            scans_built <= num_files * 2,
            "{label}: scans_built ({scans_built}) must be minimal (<= 1 Phase-1 scan + 1 coalesced Phase-2 gather per file)"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "{label}: MemoryPool must settle to 0 after execution"
        );
    }

    // 2. Tight-pool OOM refusal in Phase 2 settles cleanly to 0 with zero
    //    materialized payload rows.
    let tight_pool = Arc::new(crate::oracle::fused::test_support::PeakTrackingPool::new(
        Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
            16 * 1024,
        )),
    ));
    let tight_ctx = make_ctx(Arc::clone(&tight_pool) as Arc<dyn MemoryPool>, 2);
    let tight_plan = tight_ctx
        .sql("SELECT event_time, tie_key, payload_text, payload_id FROM t ORDER BY event_time ASC NULLS LAST, tie_key ASC LIMIT 8 OFFSET 3")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let tight_fused = super::super::planner::fuse_vortex_plans(tight_plan);
    let tight_res = collect(Arc::clone(&tight_fused), tight_ctx.task_ctx()).await;
    assert!(
        matches!(
            tight_res,
            Err(DataFusionError::ResourcesExhausted(ref msg))
                if msg.contains("VortexTopKScanExec")
        ),
        "tight-pool query must refuse with ResourcesExhausted, got {tight_res:?}"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "MemoryPool must settle to 0 after tight-pool OOM refusal"
    );
}
