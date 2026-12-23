/// Builds a `Struct(Repartition(Zoned(block_size)))` Vortex layout strategy,
/// optionally wrapped in an outer `Chunked` layer when streaming multiple
/// chunks into one file.
///
/// # Panics
///
/// Panics if `block_size == 0`.
fn build_zoned_repartition_strategy(
    block_size: usize,
    wrap_chunked: bool,
) -> Arc<dyn vortex::layout::LayoutStrategy> {
    use std::num::NonZeroUsize;

    use vortex::layout::LayoutStrategy;
    use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
    use vortex::layout::layouts::struct_::writer::StructStrategy;
    use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};

    let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
    let chunked_flat: Arc<dyn LayoutStrategy> =
        Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
    let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
        chunked_flat,
        Arc::clone(&flat),
        ZonedLayoutOptions {
            block_size: NonZeroUsize::new(block_size).expect("nonzero"),
            ..ZonedLayoutOptions::default()
        },
    ));
    let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
        zoned,
        RepartitionWriterOptions {
            block_size_minimum: 0,
            block_len_multiple: block_size,
            block_size_target: None,
            canonicalize: false,
        },
    ));
    let child: Arc<dyn LayoutStrategy> = if wrap_chunked {
        Arc::new(ChunkedLayoutStrategy::new(repartition))
    } else {
        repartition
    };
    Arc::new(StructStrategy::new(Arc::clone(&flat), child))
}

/// Writes one Arrow [`RecordBatch`] as a Vortex file at `path` in `store`,
/// applying `strategy` when provided.
///
/// # Panics
///
/// Panics if Arrow conversion, object-store writing, or writer shutdown fails.
async fn write_zoned_vortex_batch(
    session: &vortex::session::VortexSession,
    store: &Arc<dyn object_store::ObjectStore>,
    path: &str,
    batch: &RecordBatch,
    strategy: Option<Arc<dyn vortex::layout::LayoutStrategy>>,
) {
    use object_store::path::Path as ObjPath;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;

    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let obj_path = ObjPath::from(path);
    let mut writer = ObjectStoreWrite::new(Arc::clone(store), &obj_path)
        .await
        .expect("open writer");
    let opts = match strategy {
        Some(s) => session.write_options().with_strategy(s),
        None => session.write_options(),
    };
    opts.write(&mut writer, arr.to_array_stream())
        .await
        .expect("write vortex");
    vortex::io::VortexWrite::shutdown(&mut writer)
        .await
        .expect("shutdown writer");
}

/// Registers an in-memory Vortex [`ListingTable`] named `"t"` over `table_url`
/// with `target_partitions = 2` and an optional [`MemoryPool`].
///
/// # Panics
///
/// Panics if URL parsing, runtime construction, or table registration fails.
fn register_zoned_vortex_table_ctx(
    session: vortex::session::VortexSession,
    store: Arc<dyn object_store::ObjectStore>,
    schema: SchemaRef,
    store_url: &str,
    table_url: &str,
    pool: Option<Arc<dyn MemoryPool>>,
) -> datafusion::prelude::SessionContext {
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use url::Url;
    use vortex_datafusion::VortexFormat;

    let mut builder = RuntimeEnvBuilder::new();
    if let Some(p) = pool {
        builder = builder.with_memory_pool(p);
    }
    let runtime = builder.build_arc().expect("runtime");
    runtime.register_object_store(&Url::parse(store_url).expect("url"), store);
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), runtime);
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let parsed_table_url = ListingTableUrl::parse(table_url).expect("table url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(parsed_table_url)
                .with_listing_options(opts)
                .with_schema(schema),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");
    ctx
}

/// Plans and executes `sql` both unfused (baseline) and fused via
/// `fuse_vortex_plans`, returning `(baseline_batch, fused_batch, fused_plan)`.
///
/// # Panics
///
/// Panics if SQL planning, execution, or batch concatenation fails.
async fn collect_zoned_baseline_and_fused_topk(
    ctx: &datafusion::prelude::SessionContext,
    sql: &str,
) -> (RecordBatch, RecordBatch, Arc<dyn ExecutionPlan>) {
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
    let out_schema = fused.schema();
    let base_batches = collect(baseline, ctx.task_ctx()).await.expect("baseline");
    let fused_batches = collect(Arc::clone(&fused), ctx.task_ctx())
        .await
        .expect("fused");
    let base_cat = concat_batches(&out_schema, &base_batches).expect("base concat");
    let fused_cat = concat_batches(&out_schema, &fused_batches).expect("fused concat");
    (base_cat, fused_cat, fused)
}

/// Proves that `VortexTopKScanExec` reads exact per-granule `Zoned` bounds
/// directly from Vortex files WITHOUT `PartSortEvidence`, orders granules
/// by `min` (ASC) / `max` (DESC), prunes strictly worse granules beyond
/// the K-th winning bound, and preserves exact results across ties and
/// `NULLS FIRST` / `NULLS LAST`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_k_scan_zoned_bounds_order_prune_ties_and_nulls_exact() {
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, true),
        Field::new("tie_key", DataType::Utf8, false),
        Field::new("p1", DataType::Utf8, false),
        Field::new("p2", DataType::Utf8, false),
        Field::new("p3", DataType::Int64, false),
    ]));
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
        let path = format!("zoned_topk/part-{idx}.vortex");
        write_zoned_vortex_batch(&session, &store, &path, &batch, None).await;
    }

    let ctx = register_zoned_vortex_table_ctx(
        session,
        store,
        schema,
        "memory://topk-zoned/",
        "memory://topk-zoned/zoned_topk/",
        None,
    );
    let _diag_guard = crate::diagnostics::enable_work_diagnostics_for_test().await;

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
        let (base_cat, fused_cat, fused) = collect_zoned_baseline_and_fused_topk(&ctx, sql).await;
        let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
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

/// Attaches exact per-file Int64 min/max statistics (`bounds`) onto every
/// [`FileScanConfig`] leaf in `plan` for direct-emit Top-K admission testing.
///
/// # Panics
///
/// Panics if the tree-node rewrite fails.
fn attach_exact_i64_file_bounds(
    plan: Arc<dyn ExecutionPlan>,
    bounds: &[(i64, i64)],
) -> Arc<dyn ExecutionPlan> {
    use datafusion::common::ScalarValue;
    use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};
    use datafusion::common::tree_node::{Transformed, TreeNode};

    plan.transform_up(|node| {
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
    .data
}

/// Opens the first Phase-1 scan batch of `topk_exec` and returns its physical
/// projected column names.
///
/// # Panics
///
/// Panics if opening or reading the first Phase-1 batch fails.
async fn read_phase1_projected_field_names(
    topk_exec: &VortexTopKScanExec,
    store: Arc<dyn object_store::ObjectStore>,
) -> Vec<String> {
    let first_file = topk_exec.spec.file_scan_config.file_groups[0].files()[0].clone();
    let mut p1_stream = topk_exec
        .spec
        .phase1_source
        .open_scan_batches(store, &topk_exec.spec.phase1_config, 0, first_file)
        .expect("open phase1")
        .await
        .expect("phase1 stream");
    let first_batch = p1_stream
        .next()
        .await
        .expect("phase1 batch")
        .expect("phase1 batch ok");
    match first_batch {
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
    }
}

/// Proves that direct-emit `Q26`-shaped queries (`SELECT search_phrase ...
/// ORDER BY event_time, search_phrase LIMIT K`) skip `row_index()` projection
/// and extraction in Phase 1 while returning exact Top-K results.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_k_scan_direct_emit_q26_skips_row_index_projection_and_extraction() {
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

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
        let path = format!("direct_emit_q26/part-{idx}.vortex");
        write_zoned_vortex_batch(&session, &store, &path, batch, None).await;
    }

    let ctx = register_zoned_vortex_table_ctx(
        session,
        Arc::clone(&store),
        schema,
        "memory://topk-direct-q26/",
        "memory://topk-direct-q26/direct_emit_q26/",
        None,
    );
    let sql = "SELECT search_phrase FROM t WHERE search_phrase <> '' ORDER BY event_time ASC, search_phrase ASC LIMIT 2";
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let raw_plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let bounded_plan = attach_exact_i64_file_bounds(raw_plan, &[(10_i64, 30_i64), (5_i64, 40_i64)]);
    let fused = super::super::planner::fuse_vortex_plans(bounded_plan);
    let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
    assert!(
        topk_exec.skips_phase2(),
        "Q26 output is covered by sort keys and must direct-emit (skip Phase 2)"
    );

    let phase1_fields = read_phase1_projected_field_names(topk_exec, store).await;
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

/// Writes one two-chunk `Struct(Chunked(Repartition(Zoned(block_size=4))))`
/// Vortex file (`multi_chunk_zoned/part-0.vortex`) where chunk 0 has a short
/// final granule `(4, 5)` and chunk 1 holds the winning rows `1` and `2`.
///
/// # Panics
///
/// Panics if batch construction, Vortex encoding, or writing fails.
async fn write_multi_chunk_zoned_fixture(
    session: &vortex::session::VortexSession,
    store: &Arc<dyn object_store::ObjectStore>,
    schema: &SchemaRef,
) -> object_store::path::Path {
    use object_store::path::Path as ObjPath;
    use vortex::array::stream::ArrayStreamAdapter;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;

    let chunk0 = RecordBatch::try_new(
        Arc::clone(schema),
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
    let chunk1 = RecordBatch::try_new(
        Arc::clone(schema),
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
    let v_chunk0 = session
        .arrow()
        .from_arrow_record_batch(chunk0.clone(), &chunk0.schema())
        .expect("chunk0 to vortex");
    let v_chunk1 = session
        .arrow()
        .from_arrow_record_batch(chunk1.clone(), &chunk1.schema())
        .expect("chunk1 to vortex");
    let dtype = v_chunk0.dtype().clone();
    let root_strategy = build_zoned_repartition_strategy(4, true);
    let stream = ArrayStreamAdapter::new(
        dtype,
        futures_util::stream::iter([Ok(v_chunk0), Ok(v_chunk1)]),
    );
    let path = ObjPath::from("multi_chunk_zoned/part-0.vortex");
    let mut writer = ObjectStoreWrite::new(Arc::clone(store), &path)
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
    path
}

/// Proves multi-chunk `Chunked(Zoned, Zoned)` layouts traverse ALL chunks
/// with cumulative row offsets and chunk-local row clamping (never dropping
/// later chunks or extending a short chunk-final granule across chunk
/// boundaries).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_k_scan_multi_chunk_zoned_covers_all_chunks_with_chunk_local_clamping() {
    use object_store::memory::InMemory;
    use object_store::{ObjectStore, ObjectStoreExt as _};

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("p1", DataType::Utf8, false),
        Field::new("p2", DataType::Utf8, false),
        Field::new("p3", DataType::Int64, false),
    ]));
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let path = write_multi_chunk_zoned_fixture(&session, &store, &schema).await;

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

    let ctx = register_zoned_vortex_table_ctx(
        session,
        store,
        schema,
        "memory://topk-multichunk/",
        "memory://topk-multichunk/multi_chunk_zoned/",
        None,
    );
    let _diag_guard = crate::diagnostics::enable_work_diagnostics_for_test().await;
    let sql = "SELECT event_time, p1, p2, p3 FROM t ORDER BY event_time ASC LIMIT 2";
    let (base_cat, fused_cat, fused) = collect_zoned_baseline_and_fused_topk(&ctx, sql).await;
    let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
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

/// Verifies unit-level `can_prune_granule` refuses float `ASC` pruning whenever
/// `nan_count` is positive or unknown (`None`).
///
/// # Panics
///
/// Panics if `can_prune_granule` erroneously returns `true`.
fn assert_float_asc_nan_granule_never_prunes() {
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
}

/// Proves that float `ASC` Top-K declines pruning for any granule with
/// `nan_count != Some(0)` so negative `NaN` (`-NaN < -inf` under
/// `total_cmp`) is NEVER skipped when `Zoned` min statistics omit NaNs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_k_scan_float_asc_never_prunes_negative_nan_granule() {
    use arrow::array::Float64Array;
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

    assert_float_asc_nan_granule_never_prunes();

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
        let path = format!("neg_nan_asc/part-{idx}.vortex");
        write_zoned_vortex_batch(&session, &store, &path, &batch, None).await;
    }

    let ctx = register_zoned_vortex_table_ctx(
        session,
        store,
        schema,
        "memory://topk-neg-nan/",
        "memory://topk-neg-nan/neg_nan_asc/",
        None,
    );
    let sql = "SELECT score, p1, p2, p3 FROM t ORDER BY score ASC LIMIT 2";
    let (base_cat, fused_cat, fused) = collect_zoned_baseline_and_fused_topk(&ctx, sql).await;
    assert!(
        find_top_k_exec(&fused).is_some(),
        "expected VortexTopKScanExec for wide Float64 Top-K"
    );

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

/// Encodes an 8-zone x 512-row ascending `(ts, payload)` Vortex buffer using
/// `Struct(Repartition(Zoned(block_size=512)))`.
///
/// # Panics
///
/// Panics if struct construction or Vortex serialization fails.
async fn write_repartitioned_zoned_vortex_bytes(
    session: &vortex::session::VortexSession,
) -> Vec<u8> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, StructArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;
    use vortex::file::WriteOptionsSessionExt as _;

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
    let root_strategy = build_zoned_repartition_strategy(512, false);
    let mut raw = Vec::new();
    session
        .write_options()
        .with_strategy(root_strategy)
        .write(&mut raw, struct_arr.into_array().to_array_stream())
        .await
        .expect("write zoned vortex");
    raw
}

/// Builds a two-`FileGroup` repartitioned [`VortexTopKScanExec`] splitting
/// `path` (`0..mid`, `mid..file_size`) across two contiguous `FileRange` slices.
///
/// # Panics
///
/// Panics if URL parsing or [`VortexTopKScanExec::try_new`] fails.
fn build_repartitioned_two_slice_exec(
    session: vortex::session::VortexSession,
    schema: &SchemaRef,
    path: &str,
    file_size: u64,
) -> Arc<VortexTopKScanExec> {
    use datafusion::datasource::listing::FileRange;
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};

    let mid = i64::try_from(file_size / 2).expect("mid");
    let end = i64::try_from(file_size).expect("end");
    let vortex_source = VortexSource::new(Arc::clone(schema).into(), session);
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
    Arc::new(
        VortexTopKScanExec::try_new(ordering, 0, 5, fsc, vortex_source, Arc::clone(schema), None)
            .expect("try_new"),
    )
}

/// Verifies that a repartitioned `VortexTopKScanExec` whose `FileScanConfig`
/// has contiguous `0..size` `FileRange` slices unlocks `Zoned` granule
/// pruning (`topk_granules_pruned > 0`) and returns exact Top-K results.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repartitioned_vortex_top_k_scan_unlocks_zoned_granule_pruning() {
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::prelude::SessionConfig;
    use object_store::ObjectStoreExt as _;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;

    let session = crate::vortex_scan::oracle_vortex_session();
    let raw = write_repartitioned_zoned_vortex_bytes(&session).await;
    let file_size = raw.len() as u64;
    let store = Arc::new(InMemory::new());
    let path = "repart_topk/part-0.vortex";
    store
        .put(&ObjectPath::from(path), raw.into())
        .await
        .expect("put");

    let schema = Arc::new(Schema::new(vec![
        Field::new("ts", DataType::Int64, false),
        Field::new("payload", DataType::Int64, false),
    ]));
    let exec = build_repartitioned_two_slice_exec(session, &schema, path, file_size);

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
    let _diag_guard = crate::diagnostics::enable_work_diagnostics_for_test().await;
    let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, task_ctx)
        .await
        .expect("collect");
    let cat = concat_batches(&schema, &batches).expect("concat");
    let ts_col = cat
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("ts");
    assert_eq!(ts_col.values().as_ref(), &[0, 1, 2, 3, 4]);

    let pruned = exec
        .metrics()
        .expect("metrics")
        .sum_by_name(TOPK_GRANULES_PRUNED_METRIC)
        .map_or(0, |v| v.as_usize());
    assert!(
        pruned > 0,
        "repartitioned 0..size VortexTopKScanExec must unlock Zoned granule pruning, got pruned={pruned}"
    );
}

/// Builds file 0's `(event_time, tie_key)` columns (8 granules x 64 rows) with
/// non-adjacent surviving ASC granules (`g1`, `g3`) and ties at `20`.
fn build_prescan_file0_columns() -> (Vec<Option<i64>>, Vec<String>) {
    let mut times = Vec::with_capacity(512);
    let mut ties = Vec::with_capacity(512);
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
            times.push(Some(val));
            ties.push(tie);
        }
    }
    (times, ties)
}

/// Builds file 1's `(event_time, tie_key)` columns (8 granules x 64 rows) with
/// two `NULL`s in `g1` and high `DESC` values in `g7`.
fn build_prescan_file1_columns() -> (Vec<Option<i64>>, Vec<String>) {
    let mut times = Vec::with_capacity(512);
    let mut ties = Vec::with_capacity(512);
    for g in 0..8_i64 {
        for r in 0..64_i64 {
            let val = match g {
                0 => Some(300 + r),
                1 if r < 2 => None,
                1 => Some(15 + (r - 2)),
                7 => Some(600 + r),
                _ => Some(400 + (g - 2) * 20 + r / 4),
            };
            times.push(val);
            ties.push(format!("f1-g{g}-r{r:02}"));
        }
    }
    (times, ties)
}

/// Builds the two 512-row batches (8 granules x 64 rows each) with non-adjacent
/// surviving ASC granules, ties at `event_time = 20`, `NULL`s in file 1 granule
/// 1, and high DESC values in file 1 granule 7.
///
/// # Panics
///
/// Panics if batch construction fails.
fn build_prescan_cutoff_batches(schema: &SchemaRef) -> Vec<RecordBatch> {
    [build_prescan_file0_columns(), build_prescan_file1_columns()]
        .into_iter()
        .enumerate()
        .map(|(idx, (times, ties))| {
            let n = times.len();
            RecordBatch::try_new(
                Arc::clone(schema),
                vec![
                    Arc::new(Int64Array::from(times)),
                    Arc::new(StringArray::from(ties)),
                    Arc::new(StringArray::from(vec![format!("p1-{idx}"); n])),
                    Arc::new(StringArray::from(vec![format!("p2-{idx}"); n])),
                    Arc::new(Int64Array::from(vec![i64::try_from(idx).expect("idx"); n])),
                ],
            )
            .expect("batch")
        })
        .collect()
}

/// Runs one unfiltered [`ZonedMorselExpander::expand`] call on `"event_time"`
/// and returns `(surviving_morsels, pre_pruned_granules)`.
///
/// # Panics
///
/// Panics if expansion fails or returns `None`.
async fn expand_unfiltered_prescan_morsels(
    session: &vortex::session::VortexSession,
    store: &Arc<dyn object_store::ObjectStore>,
    raw_morsels: &[TopKMorsel],
    primary_opts: SortOptions,
    heap_limit: usize,
    label: &str,
) -> (Vec<TopKMorsel>, usize) {
    use datafusion::execution::memory_pool::UnboundedMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
    let cancel = CancellationToken::new();
    let mut sched_res = FusedReservation::new(label, &pool);
    let (morsels, _owned, pre_pruned) = ZonedMorselExpander {
        session,
        object_store: store,
        leading_field_id: None,
        leading_col_name: "event_time",
        primary_dt: &DataType::Int64,
        primary_opts,
        heap_limit,
        has_predicate: false,
        caller_live_bytes: 0,
        sched_res: &mut sched_res,
        opened_files: None,
        cancel: &cancel,
        granule_morsels: false,
    }
    .expand(raw_morsels)
    .await
    .expect("expand prescan")
    .expect("zoned prescan morsels");
    (morsels, pre_pruned)
}

/// Verifies direct pre-scan cutoff pruning and per-file `VortexAccessPlan`
/// coalescing across `ASC NULLS LAST`, `DESC NULLS LAST`, and `ASC NULLS FIRST`.
///
/// # Panics
///
/// Panics if pruned counts, surviving file counts, or coalesced row ranges fail.
async fn assert_prescan_direct_expander_cutoffs(
    session: &vortex::session::VortexSession,
    store: &Arc<dyn object_store::ObjectStore>,
    raw_morsels: &[TopKMorsel],
) {
    let (asc_morsels, asc_pre_pruned) = expand_unfiltered_prescan_morsels(
        session,
        store,
        raw_morsels,
        SortOptions {
            descending: false,
            nulls_first: false,
        },
        5,
        "test_prescan_asc",
    )
    .await;
    assert_eq!(asc_pre_pruned, 13);
    assert_eq!(asc_morsels.len(), 2);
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
    assert_eq!(f0_ranges, &[64..128, 192..256]);

    let (desc_morsels, desc_pre_pruned) = expand_unfiltered_prescan_morsels(
        session,
        store,
        raw_morsels,
        SortOptions {
            descending: true,
            nulls_first: false,
        },
        5,
        "test_prescan_desc",
    )
    .await;
    assert_eq!(desc_pre_pruned, 15);
    assert_eq!(desc_morsels.len(), 1);
    assert_eq!(desc_morsels[0].file_idx, 1);
    assert_eq!(
        desc_morsels[0]
            .file
            .extensions
            .get::<VortexAccessPlan>()
            .and_then(VortexAccessPlan::row_ranges),
        Some(std::slice::from_ref(&(448..512)))
    );

    let (nf_morsels, nf_pre_pruned) = expand_unfiltered_prescan_morsels(
        session,
        store,
        raw_morsels,
        SortOptions {
            descending: false,
            nulls_first: true,
        },
        2,
        "test_prescan_nf",
    )
    .await;
    assert_eq!(nf_pre_pruned, 15);
    assert_eq!(nf_morsels.len(), 1);
    assert_eq!(nf_morsels[0].file_idx, 1);
}

/// Proves that unfiltered `ORDER BY col ASC/DESC LIMIT K` computes the exact
/// pre-scan `max_bound` / `min_bound` cutoff, immediately drops all provably
/// prunable granules before scheduling, coalesces surviving granules into
/// ONE `VortexAccessPlan` per surviving file, and preserves exact ties and
/// `NULLS FIRST` / `NULLS LAST` semantics.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zoned_unfiltered_prescan_cutoff_prunes_and_coalesces_per_file() {
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use object_store::{ObjectStore, ObjectStoreExt as _};

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, true),
        Field::new("tie_key", DataType::Utf8, false),
        Field::new("p1", DataType::Utf8, false),
        Field::new("p2", DataType::Utf8, false),
        Field::new("p3", DataType::Int64, false),
    ]));
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut raw_morsels = Vec::new();
    for (idx, batch) in build_prescan_cutoff_batches(&schema)
        .into_iter()
        .enumerate()
    {
        let path = format!("prescan_topk/part-{idx}.vortex");
        let strategy = build_zoned_repartition_strategy(64, false);
        write_zoned_vortex_batch(&session, &store, &path, &batch, Some(strategy)).await;
        let meta = store.head(&ObjPath::from(path)).await.expect("head");
        raw_morsels.push(TopKMorsel {
            group_idx: 0,
            file: PartitionedFile::from(meta),
            file_idx: u32::try_from(idx).expect("file_idx"),
            granule_stats: None,
            ordered_prunable: false,
            granule_count: 1,
        });
    }

    assert_prescan_direct_expander_cutoffs(&session, &store, &raw_morsels).await;

    let ctx = register_zoned_vortex_table_ctx(
        session,
        store,
        schema,
        "memory://topk-prescan/",
        "memory://topk-prescan/prescan_topk/",
        None,
    );
    let _diag_guard = crate::diagnostics::enable_work_diagnostics_for_test().await;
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
        let (base_cat, fused_cat, fused) = collect_zoned_baseline_and_fused_topk(&ctx, sql).await;
        let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
        assert_eq!(fused_cat, base_cat, "{label}: exact Top-K parity mismatch");
        let metrics = topk_exec.metrics().expect("metrics");
        let pruned = metrics
            .sum_by_name(TOPK_GRANULES_PRUNED_METRIC)
            .map_or(0, |v| v.as_usize());
        let claimed = metrics
            .sum_by_name(TOPK_GRANULES_CLAIMED_METRIC)
            .map_or(0, |v| v.as_usize());
        assert!(pruned >= 13, "{label}: pruned={pruned}");
        assert!(claimed <= 2, "{label}: claimed={claimed}");
    }
}

/// Writes 2 Vortex files x 40 granules x 16 rows where only granule 39
/// (highest `event_time`) matches `tag = 'hit'`, returning the raw file morsels.
///
/// # Panics
///
/// Panics if batch construction, writing, or object-store `head` fails.
async fn write_filtered_wave_fixture(
    session: &vortex::session::VortexSession,
    store: &Arc<dyn object_store::ObjectStore>,
    schema: &SchemaRef,
) -> Vec<TopKMorsel> {
    use object_store::ObjectStoreExt as _;
    use object_store::path::Path as ObjPath;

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
            Arc::clone(schema),
            vec![
                Arc::new(Int64Array::from(times)),
                Arc::new(StringArray::from(tags)),
                Arc::new(StringArray::from(p1s)),
                Arc::new(StringArray::from(p2s)),
            ],
        )
        .expect("batch");
        let path = format!("filtered_waves/part-{file_idx}.vortex");
        let strategy = build_zoned_repartition_strategy(16, false);
        write_zoned_vortex_batch(session, store, &path, &batch, Some(strategy)).await;
        let meta = store.head(&ObjPath::from(path)).await.expect("head");
        raw_morsels.push(TopKMorsel {
            group_idx: 0,
            file: PartitionedFile::from(meta),
            file_idx: u32::try_from(file_idx).expect("file_idx"),
            granule_stats: None,
            ordered_prunable: false,
            granule_count: 1,
        });
    }
    raw_morsels
}

/// Verifies that `has_predicate = true` skips unfiltered cutoff (`pre_pruned == 0`),
/// preserves all 80 granules, and batches them into <= 6 per-file wave morsels
/// with monotonically non-decreasing `best_possible` bounds.
///
/// # Panics
///
/// Panics if expansion, granule counts, wave bounds, or monotonicity checks fail.
async fn assert_filtered_waves_direct_expansion(
    session: &vortex::session::VortexSession,
    store: &Arc<dyn object_store::ObjectStore>,
    raw_morsels: &[TopKMorsel],
) {
    use datafusion::execution::memory_pool::UnboundedMemoryPool;

    let pool: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
    let cancel = CancellationToken::new();
    let asc_opts = SortOptions {
        descending: false,
        nulls_first: false,
    };
    let mut sched_res = FusedReservation::new("test_filtered_waves", &pool);
    let (batch_morsels, _owned, pre_pruned) = ZonedMorselExpander {
        session,
        object_store: store,
        leading_field_id: None,
        leading_col_name: "event_time",
        primary_dt: &DataType::Int64,
        primary_opts: asc_opts,
        heap_limit: 5,
        has_predicate: true,
        caller_live_bytes: 0,
        sched_res: &mut sched_res,
        opened_files: None,
        cancel: &cancel,
        granule_morsels: false,
    }
    .expand(raw_morsels)
    .await
    .expect("expand filtered")
    .expect("filtered wave morsels");

    assert_eq!(pre_pruned, 0);
    let total_covered_granules: usize = batch_morsels.iter().map(|m| m.granule_count).sum();
    assert_eq!(total_covered_granules, 80);
    assert!(
        batch_morsels.len() <= 6,
        "80 granules across 2 files must batch into <= 6 per-file wave morsels, got {}",
        batch_morsels.len()
    );
    let mut prev_best: Option<SortVal> = None;
    for m in &batch_morsels {
        assert!(m.ordered_prunable);
        let best = granule_best_possible_value(
            m.granule_stats.as_ref().expect("wave granule_stats"),
            &DataType::Int64,
            asc_opts,
        )
        .expect("wave best_possible");
        if let Some(ref pb) = prev_best {
            assert_ne!(best.cmp_with(pb, asc_opts), Ordering::Less);
        }
        prev_best = Some(best);
    }
}

/// Proves that filtered `ORDER BY col LIMIT K` (`predicate.is_some()`) does
/// NOT apply the unfiltered `max_bound` pre-scan cutoff (preserving winning
/// rows in late high-key granules) and batches granules into multi-granule
/// per-file waves instead of emitting one `open_scan_batches` per granule.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zoned_filtered_top_k_skips_unfiltered_cutoff_and_batches_into_waves() {
    use object_store::ObjectStore;
    use object_store::memory::InMemory;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("tag", DataType::Utf8, false),
        Field::new("p1", DataType::Utf8, false),
        Field::new("p2", DataType::Utf8, false),
    ]));
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let raw_morsels = write_filtered_wave_fixture(&session, &store, &schema).await;

    assert_filtered_waves_direct_expansion(&session, &store, &raw_morsels).await;

    let ctx = register_zoned_vortex_table_ctx(
        session,
        store,
        schema,
        "memory://topk-filtered-waves/",
        "memory://topk-filtered-waves/filtered_waves/",
        None,
    );
    let _diag_guard = crate::diagnostics::enable_work_diagnostics_for_test().await;
    let sql =
        "SELECT event_time, tag, p1, p2 FROM t WHERE tag = 'hit' ORDER BY event_time ASC LIMIT 5";
    let (base_cat, fused_cat, fused) = collect_zoned_baseline_and_fused_topk(&ctx, sql).await;
    let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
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

/// Verifies `build_dynamic_bound_expr` across inclusive tie comparisons,
/// `NULLS FIRST` / `NULLS LAST` nullable columns, and `Float64` NaN skipping.
///
/// # Panics
///
/// Panics if any dynamic bound expression shape or `None` expectation fails.
fn assert_dynamic_bound_expr_cases() {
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
}

/// Verifies memory-governed cross-worker partial arming on [`SharedTopKBound`]
/// arms immediately upon reaching `heap_limit` combined matches and releases
/// its partial-tracking reservation back to `0`.
///
/// # Panics
///
/// Panics if arming threshold or pool settlement assertions fail.
fn assert_shared_topk_bound_partial_arming() {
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
    assert!(shared.current_worst().is_none());
    h1.push(make_entry(200, 3));
    h1.push(make_entry(400, 4));
    shared.report_worker_partial(1, &h1);
    assert_eq!(shared.current_worst(), Some(SortVal::I64(400)));
    assert_eq!(
        partials_pool.reserved(),
        0,
        "partial-tracking reservation must be released immediately after arming"
    );
}

/// Computes `(event_time, search_phrase)` for one row in the filtered Top-K
/// closure fixture across early non-matching waves, equal boundary ties at
/// `event_time = 200`, `NULL`s, and better late-file winners.
fn filtered_closure_row_values(file_idx: usize, gid: i64, rid: i64) -> (Option<i64>, String) {
    if file_idx == 0 {
        if gid < 4 {
            (Some(10 + gid * 5 + (rid % 3)), String::new())
        } else if gid == 4 && rid < 2 {
            (None, format!("null_f0_{rid}"))
        } else if gid == 6 && rid < 4 {
            (Some(200), format!("z_tie_{rid}"))
        } else {
            (Some(500 + gid * 100 + rid), format!("late_f0_{gid}_{rid}"))
        }
    } else if gid == 0 && rid < 3 {
        (Some(50 + rid * 10), format!("early_f1_{rid}"))
    } else if gid == 5 && rid < 4 {
        (Some(200), format!("a_tie_{rid}"))
    } else if gid == 7 && rid == 0 {
        (None, "null_f1_0".to_owned())
    } else {
        (Some(600 + gid * 100 + rid), String::new())
    }
}

/// Writes the two 12-granule x 64-row Zoned Vortex files used for filtered
/// Top-K dynamic-bound closure testing.
///
/// # Panics
///
/// Panics if batch construction or Vortex writing fails.
async fn write_filtered_closure_fixture(
    session: &vortex::session::VortexSession,
    store: &Arc<dyn object_store::ObjectStore>,
    schema: &SchemaRef,
) {
    use arrow::array::StringViewArray;

    let num_granules = 12_usize;
    let granule_rows = 64_usize;
    let total_rows = num_granules * granule_rows;
    for file_idx in 0_usize..2 {
        let mut event_times: Vec<Option<i64>> = Vec::with_capacity(total_rows);
        let mut phrases: Vec<String> = Vec::with_capacity(total_rows);
        let mut p1s: Vec<i64> = Vec::with_capacity(total_rows);
        let mut p2s: Vec<i64> = Vec::with_capacity(total_rows);
        for g in 0..num_granules {
            let gid = i64::try_from(g).expect("g");
            for r in 0..granule_rows {
                let rid = i64::try_from(r).expect("r");
                let (et, phrase) = filtered_closure_row_values(file_idx, gid, rid);
                event_times.push(et);
                phrases.push(phrase);
                p1s.push(gid * 1000 + rid);
                p2s.push(i64::try_from(file_idx).expect("f") * 10_000 + rid);
            }
        }
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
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
        let path = format!("e2_closure/part-{file_idx}.vortex");
        let strategy = build_zoned_repartition_strategy(granule_rows, false);
        write_zoned_vortex_batch(session, store, &path, &batch, Some(strategy)).await;
    }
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
    use object_store::memory::InMemory;

    assert_dynamic_bound_expr_cases();
    assert_shared_topk_bound_partial_arming();

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, true),
        Field::new("search_phrase", DataType::Utf8View, false),
        Field::new("p1", DataType::Int64, false),
        Field::new("p2", DataType::Int64, false),
    ]));
    write_filtered_closure_fixture(&session, &store, &schema).await;

    let ctx = register_zoned_vortex_table_ctx(
        session,
        store,
        schema,
        "memory://topk-e2-closure/",
        "memory://topk-e2-closure/e2_closure/",
        None,
    );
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
        let (base_cat, fused_cat, fused) = collect_zoned_baseline_and_fused_topk(&ctx, sql).await;
        assert!(
            find_top_k_exec(&fused).is_some(),
            "{label}: expected VortexTopKScanExec"
        );
        assert_eq!(
            fused_cat, base_cat,
            "{label}: filtered Top-K parity mismatch"
        );
    }
}

/// Writes 4 multi-granule Vortex files (256 rows each) with deterministic ties,
/// `NULL`s, single-file identity-order winners, high `DESC` winners, and wide
/// payload strings for Phase-2 coalesced gather and open-file reuse tests.
///
/// # Panics
///
/// Panics if batch construction or Vortex writing fails.
async fn write_phase2_coalesce_fixture(
    session: &vortex::session::VortexSession,
    store: &Arc<dyn object_store::ObjectStore>,
    schema: &SchemaRef,
) {
    for file_idx in 0..4_i64 {
        let mut event_times: Vec<Option<i64>> = Vec::with_capacity(256);
        let mut tie_keys: Vec<Option<i64>> = Vec::with_capacity(256);
        let mut payloads: Vec<String> = Vec::with_capacity(256);
        let mut ids: Vec<i64> = Vec::with_capacity(256);

        for row in 0..256_i64 {
            let global_id = file_idx * 1000 + row;
            let (et, tk) = match (file_idx, row) {
                (0, 0..=3) => (Some(row * 10), Some(row)),
                (0, 10..=15) => (Some(100), Some(row * 2)),
                (1, 10..=15) => (Some(100), Some(row * 2 + 1)),
                (0 | 2, 20..=21) => (None, Some(global_id)),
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
            Arc::clone(schema),
            vec![
                Arc::new(Int64Array::from(event_times)),
                Arc::new(Int64Array::from(tie_keys)),
                Arc::new(StringArray::from(payloads)),
                Arc::new(Int64Array::from(ids)),
            ],
        )
        .expect("batch");
        let path = format!("topk_j4/part-{file_idx}.vortex");
        write_zoned_vortex_batch(session, store, &path, &batch, None).await;
    }
}

/// Verifies one Phase-2 coalescing SQL case: zero Phase-1 payload columns,
/// exact SQL parity vs DataFusion, bounded Phase-2 gather and selection counts,
/// zero redundant `files_opened`, minimal `scans_built`, and `pool.reserved() == 0`.
///
/// # Panics
///
/// Panics if parity, projection, metric bounds, or pool settlement fail.
async fn assert_phase2_coalesce_sql_case(
    session: &vortex::session::VortexSession,
    store: &Arc<dyn object_store::ObjectStore>,
    schema: &SchemaRef,
    label: &str,
    sql: &str,
    expected_limit: usize,
) {
    let num_files = 4_usize;
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
    );
    let ctx = register_zoned_vortex_table_ctx(
        session.clone(),
        Arc::clone(store),
        Arc::clone(schema),
        "memory://topk-j4/",
        "memory://topk-j4/topk_j4/",
        Some(Arc::clone(&pool)),
    );
    let (base_cat, fused_cat, fused) = collect_zoned_baseline_and_fused_topk(&ctx, sql).await;
    let topk = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");

    assert_eq!(
        topk.spec.narrow_types.len(),
        2,
        "{label}: Phase 1 must project zero payload columns"
    );
    assert!(
        !topk.skips_phase2(),
        "{label}: wide payload query must use Phase 2 late gather"
    );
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
        "{label}: scans_built ({scans_built}) must be minimal"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "{label}: MemoryPool must settle to 0 after execution"
    );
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
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, true),
        Field::new("tie_key", DataType::Int64, true),
        Field::new("payload_text", DataType::Utf8, false),
        Field::new("payload_id", DataType::Int64, false),
    ]));
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    write_phase2_coalesce_fixture(&session, &store, &schema).await;

    let _diag_guard = crate::diagnostics::enable_work_diagnostics_for_test().await;
    for (label, sql, expected_limit) in [
        (
            "multi_file_ties_and_offset",
            "SELECT event_time, tie_key, payload_text, payload_id FROM t ORDER BY event_time ASC NULLS LAST, tie_key ASC LIMIT 8 OFFSET 3",
            8_usize,
        ),
        (
            "single_file_identity_fast_path",
            "SELECT event_time, tie_key, payload_text, payload_id FROM t ORDER BY event_time ASC NULLS LAST, tie_key ASC LIMIT 4",
            4_usize,
        ),
        (
            "nulls_first_ties",
            "SELECT event_time, tie_key, payload_text, payload_id FROM t ORDER BY event_time ASC NULLS FIRST, tie_key ASC LIMIT 6",
            6_usize,
        ),
        (
            "desc_nulls_last_offset",
            "SELECT event_time, tie_key, payload_text, payload_id FROM t ORDER BY event_time DESC NULLS LAST, tie_key DESC LIMIT 5 OFFSET 2",
            5_usize,
        ),
    ] {
        assert_phase2_coalesce_sql_case(&session, &store, &schema, label, sql, expected_limit)
            .await;
    }

    let tight_pool = Arc::new(crate::fused::test_support::PeakTrackingPool::new(Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024),
    )));
    let tight_ctx = register_zoned_vortex_table_ctx(
        session,
        store,
        schema,
        "memory://topk-j4/",
        "memory://topk-j4/topk_j4/",
        Some(Arc::clone(&tight_pool) as Arc<dyn MemoryPool>),
    );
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

/// Builds a front-coded sorted `DictLayout` write strategy suitable for Q25 tests.
fn q25_dict_write_strategy(
    session: &vortex::session::VortexSession,
    sort_values: bool,
) -> Arc<dyn vortex::layout::LayoutStrategy> {
    use vortex::compressor::BtrBlocksCompressorBuilder;
    use vortex::file::WriteStrategyBuilder;
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    WriteStrategyBuilder::from_session(session)
        .with_row_block_size(32_768)
        .with_data_block_target_bytes(None)
        .with_segment_row_multiple(32_768)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default()))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: 64 << 20,
                max_len: 32_768,
            },
            probe_len: 32_768,
            strings_only: true,
            max_ndv_ratio: Some(0.95),
            max_rows: Some(32_768),
            sort_values,
            ..Default::default()
        })
        .with_btrblocks_builder(
            BtrBlocksCompressorBuilder::from_session(session)
                .with_compact()
                .exclude_zstd(),
        )
        .build()
}

/// Stateful fixture handle for Q25 whole-dictionary Vortex tests.
struct Q25Fix {
    s: vortex::session::VortexSession,
    schema: SchemaRef,
    pool: Arc<dyn MemoryPool>,
    store: Arc<dyn object_store::ObjectStore>,
}

impl Q25Fix {
    /// Creates a fresh in-memory store sharing `s`, `schema`, and `pool`.
    fn new(
        s: &vortex::session::VortexSession,
        schema: &SchemaRef,
        pool: &Arc<dyn MemoryPool>,
    ) -> Self {
        Self {
            s: s.clone(),
            schema: Arc::clone(schema),
            pool: Arc::clone(pool),
            store: Arc::new(object_store::memory::InMemory::new()),
        }
    }

    /// Writes `arr` at `path` with optional custom strategy.
    ///
    /// # Panics
    ///
    /// Panics on write or shutdown failure.
    async fn put_arr(
        &self,
        path: &str,
        arr: vortex::array::ArrayRef,
        st: Option<Arc<dyn vortex::layout::LayoutStrategy>>,
    ) {
        use vortex::file::WriteOptionsSessionExt as _;
        let mut w = vortex::io::object_store::ObjectStoreWrite::new(
            Arc::clone(&self.store),
            &object_store::path::Path::from(path),
        )
        .await
        .expect("w");
        let o = st.map_or_else(
            || self.s.write_options(),
            |x| self.s.write_options().with_strategy(x),
        );
        o.write(&mut w, arr.to_array_stream()).await.expect("wr");
        vortex::io::VortexWrite::shutdown(&mut w).await.expect("sh");
    }

    /// Writes a `Zoned`-wrapped explicit `DictLayout`.
    ///
    /// # Panics
    ///
    /// Panics on invalid struct construction or write failure.
    async fn put_dict(
        &self,
        path: &str,
        vals: Vec<&str>,
        codes: Option<Vec<u32>>,
        const_pair: Option<(u32, usize)>,
        ok: bool,
    ) {
        use vortex::array::arrays::{ConstantArray as Ca, StructArray as Sa};
        use vortex::array::{IntoArray as _, validity::Validity::NonNullable as Nn};
        use vortex::layout::layouts::zoned::writer::{
            ZonedLayoutOptions as Zo, ZonedStrategy as Zs,
        };
        use vortex::layout::layouts::{
            flat::writer::FlatLayoutStrategy as Fl, struct_::writer::StructStrategy as Ss,
        };
        let len = codes
            .as_ref()
            .map_or_else(|| const_pair.expect("n").1, Vec::len);
        let arr = Sa::try_new(
            ["SearchPhrase"].into(),
            vec![Ca::new("x", len).into_array()],
            len,
            Nn,
        )
        .expect("s")
        .into_array();
        let ds = whole_dict_heads::ExplicitDictStrategy {
            values: vals.into_iter().map(str::to_owned).collect(),
            codes,
            constant: const_pair,
            all_values_referenced: ok,
        };
        let zoned = Zs::new(
            ds,
            Fl::default(),
            Zo {
                block_size: std::num::NonZeroUsize::new(len.max(1)).expect("nz"),
                ..Default::default()
            },
        );
        self.put_arr(
            path,
            arr,
            Some(Arc::new(Ss::new(Arc::new(Fl::default()), Arc::new(zoned)))),
        )
        .await;
    }

    /// Writes `rows` under `path` using optional `st`.
    async fn put_rows(
        &self,
        path: &str,
        rows: Vec<&str>,
        st: Option<Arc<dyn vortex::layout::LayoutStrategy>>,
    ) {
        let b = RecordBatch::try_new(
            Arc::clone(&self.schema),
            vec![Arc::new(StringArray::from(rows))],
        )
        .expect("b");
        write_zoned_vortex_batch(&self.s, &self.store, path, &b, st).await;
    }

    /// Checks whether `path` proves full-dictionary `all_values_referenced` coverage.
    async fn all_ref(&self, path: &str) -> bool {
        use object_store::ObjectStoreExt as _;
        let Ok(m) = self.store.head(&object_store::path::Path::from(path)).await else {
            return false;
        };
        let pf = datafusion::datasource::listing::PartitionedFile::new(path, m.size);
        let Ok(vxf) = crate::vortex_scan::open_session_vortex_file(&self.s, &self.store, &pf).await
        else {
            return false;
        };
        crate::fused::distinct_exec::collect_column_full_dict_slices(
            vxf.footer().layout(),
            "SearchPhrase",
            &mut Vec::new(),
            None,
        )
        .unwrap_or(false)
    }

    /// Builds a `SessionContext` scanning `dir` under `ns` using `pool`.
    fn ctx(
        &self,
        ns: &str,
        dir: &str,
        pool: Arc<dyn MemoryPool>,
    ) -> datafusion::prelude::SessionContext {
        register_zoned_vortex_table_ctx(
            self.s.clone(),
            Arc::clone(&self.store),
            Arc::clone(&self.schema),
            &format!("memory://{ns}/"),
            &format!("memory://{ns}/{dir}/"),
            Some(pool),
        )
    }

    /// Runs baseline vs fused parity.
    ///
    /// # Panics
    ///
    /// Panics on parity mismatch or missing Top-K exec.
    async fn parity(&self, dir: &str, sql: &str) -> (RecordBatch, WholeDictWorkSnapshot) {
        let (b, f, p) =
            collect_zoned_baseline_and_fused_topk(&self.ctx(dir, dir, Arc::clone(&self.pool)), sql)
                .await;
        assert_eq!(f, b, "{sql}");
        (
            f,
            find_top_k_exec(&p)
                .expect("exec")
                .spec
                .head_work
                .whole_snapshot(),
        )
    }

    /// Plans `sql` via `fuse_vortex_plans`.
    ///
    /// # Panics
    ///
    /// Panics if SQL planning fails.
    async fn fuse(ctx: &datafusion::prelude::SessionContext, sql: &str) -> Arc<dyn ExecutionPlan> {
        super::super::planner::fuse_vortex_plans(
            ctx.sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan"),
        )
    }
}

/// Asserts exact whole-dictionary work-budget counters.
///
/// # Panics
///
/// Panics if admission, visit, claim, or emitted-row counters do not match `want`.
fn assert_q25_work(w: WholeDictWorkSnapshot, want: (usize, usize, usize, usize, usize)) {
    assert!(
        w.admitted
            && w.ranking_code_visits == 0
            && w.unselected_part_visits == 0
            && w.duplicate_part_claims == 0,
        "{w:?}"
    );
    assert_eq!(
        (
            w.slices_total,
            w.selected_parts,
            w.tallied_parts,
            w.tally_code_visits,
            w.emitted_rows
        ),
        want
    );
}

include!("zoned/whole_dict_heads.rs");

/// Verifies unref/flat refusal, sparse `> 4,096` spans, deep offset, tight pool, and refusals.
///
/// # Panics
///
/// Panics if any fixture, parity, refusal, budget, or settlement assertion fails.
async fn assert_q25_closure_controls(
    s: &vortex::session::VortexSession,
    schema: &SchemaRef,
    pool: &Arc<dyn MemoryPool>,
) {
    use datafusion::execution::memory_pool::GreedyMemoryPool as Pool;
    let sql_a = r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" ASC LIMIT 5"#;
    let u = Q25Fix::new(s, schema, pool);
    u.put_dict(
        "u/p.vortex",
        vec!["!!!", "bbb", "ccc"],
        Some(vec![1, 1, 2, 2, 2]),
        None,
        false,
    )
    .await;
    assert!(!u.all_ref("u/p.vortex").await && !u.parity("u", sql_a).await.1.admitted);
    let f = Q25Fix::new(s, schema, pool);
    f.put_rows("f/p.vortex", vec!["", "b", "a", "a"], None)
        .await;
    assert!(!f.parity("f", sql_a).await.1.admitted);
    let sp = Q25Fix::new(s, schema, pool);
    let mut vals = vec!["a-0000".to_owned()];
    vals.extend((1..4_109).map(|i| format!("m-{i:04}")));
    vals.push("a-0001".to_owned());
    let mut codes: Vec<u32> = (0..4_110_u32).collect();
    codes.extend([0, 0, 4_109, 4_109, 4_109]);
    sp.put_dict(
        "sp/p.vortex",
        vals.iter().map(String::as_str).collect(),
        Some(codes),
        None,
        true,
    )
    .await;
    assert_q25_work(sp.parity("sp", r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" ASC LIMIT 5 OFFSET 1"#).await.1, (1, 1, 1, 4_115, 5));
    let big = Q25Fix::new(s, schema, pool);
    let key = "k".repeat(65_536);
    big.put_dict(
        "big/p.vortex",
        vec![key.as_str()],
        None,
        Some((0, 10_000)),
        true,
    )
    .await;
    let counted = Arc::new(crate::fused::test_support::PeakTrackingPool::new(Arc::new(
        Pool::new(4 << 20),
    )));
    let bctx = big.ctx("big", "big", Arc::clone(&counted) as _);
    let sql_big = r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" ASC LIMIT 1 OFFSET 9999"#;
    let pbig = Q25Fix::fuse(&bctx, sql_big).await;
    assert_eq!(
        collect(Arc::clone(&pbig), bctx.task_ctx())
            .await
            .expect("ok")
            .iter()
            .map(RecordBatch::num_rows)
            .sum::<usize>(),
        1
    );
    assert_q25_work(
        find_top_k_exec(&pbig)
            .expect("e")
            .spec
            .head_work
            .whole_snapshot(),
        (1, 1, 1, 10_000, 1),
    );
    assert!(counted.peak_reserved() < 4 << 20 && counted.reserved() == 0);
    let tight: Arc<dyn MemoryPool> = Arc::new(Pool::new(32 << 10));
    let tctx = big.ctx("t", "big", Arc::clone(&tight));
    let err = collect(Q25Fix::fuse(&tctx, sql_big).await, tctx.task_ctx())
        .await
        .expect_err("oom");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)) && tight.reserved() == 0,
        "{err:?}"
    );
    assert_q25_refusals(&big, &bctx).await;
}

/// Exercises Q25 whole-dictionary entry ranking and selected-part multiplicity
/// tally through real `VortexTopKScanExec`: ASC/DESC/LIKE/fallback parity,
/// closure controls, and an actual 100,000,000-row execution.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q25_whole_dictionary_heads_selected_parts_100m() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "SearchPhrase",
        DataType::Utf8,
        true,
    )]));
    let s = crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(64 << 20),
    );
    let strat = q25_dict_write_strategy(&s, true);
    let rep = |gs: &[(&'static str, usize)]| {
        gs.iter()
            .flat_map(|&(v, n)| std::iter::repeat_n(v, n))
            .collect::<Vec<_>>()
    };
    let p1 = rep(&[
        ("", 2_000),
        ("alpha-001", 4),
        ("alpha-003", 3),
        ("alpha-005", 2),
        ("alpha-007", 2),
        ("alpha-009", 1_503),
    ]);
    let p2 = rep(&[
        ("", 1_500),
        ("alpha-001", 2),
        ("alpha-002", 5),
        ("alpha-004", 2),
        ("alpha-006", 2),
        ("alpha-008", 1_501),
    ]);
    let fx = Q25Fix::new(&s, &schema, &pool);
    for (p, rows) in [
        (
            "q25/p0.vortex",
            rep(&[("", 18_000), ("z-u-a", 1_000), ("z-u-b", 1_000)]),
        ),
        ("q25/p1.vortex", p1.clone()),
        ("q25/p2.vortex", p2.clone()),
        (
            "q25/p3.vortex",
            rep(&[("", 18_000), ("m-u-a", 1_000), ("m-u-b", 1_000)]),
        ),
    ] {
        fx.put_rows(p, rows, Some(Arc::clone(&strat))).await;
        assert!(fx.all_ref(p).await);
    }
    let sql_asc = r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" ASC LIMIT 7 OFFSET 3"#;
    let (fa, wa) = fx.parity("q25", sql_asc).await;
    assert_q25_work(wa, (4, 2, 2, 6_526, 7));
    assert_q25_single_worker_multipart(&fx, sql_asc).await;
    for (sql, want_rows) in [
        (
            r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" DESC LIMIT 6 OFFSET 2"#,
            6,
        ),
        (
            r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" LIKE '%alpha%' ORDER BY "SearchPhrase" LIMIT 10"#,
            10,
        ),
    ] {
        let (_, w) = fx.parity("q25", sql).await;
        assert!(
            w.admitted
                && w.ranking_code_visits == 0
                && w.tallied_parts == w.selected_parts
                && w.unselected_part_visits + w.duplicate_part_claims == 0
                && w.emitted_rows == want_rows,
            "{sql}"
        );
    }
    assert!(!fx.parity("q25", r#"SELECT "SearchPhrase" FROM t WHERE "SearchPhrase" IS NOT NULL ORDER BY "SearchPhrase" LIMIT 5"#).await.1.admitted);
    let (h, u0) = (Q25Fix::new(&s, &schema, &pool), 49_996_737_usize);
    for (p, v) in [("h/p0.vortex", "z-u"), ("h/p3.vortex", "m-u")] {
        h.put_dict(p, vec![v], None, Some((0, u0)), true).await;
        assert!(h.all_ref(p).await);
    }
    for (p, rows) in [("h/p1.vortex", p1), ("h/p2.vortex", p2)] {
        h.put_rows(p, rows, Some(Arc::clone(&strat))).await;
    }
    assert_eq!(u0 + 3_514 + 3_012 + u0, 100_000_000);
    let hctx = h.ctx("h", "h", Arc::clone(&pool));
    let p100 = Q25Fix::fuse(&hctx, sql_asc).await;
    let b100 = collect(Arc::clone(&p100), hctx.task_ctx())
        .await
        .expect("100m");
    assert_eq!(concat_batches(&schema, &b100).expect("cat"), fa);
    let w100 = find_top_k_exec(&p100)
        .expect("e")
        .spec
        .head_work
        .whole_snapshot();
    assert_q25_work(w100, (4, 2, 2, 6_526, 7));
    assert_eq!(pool.reserved(), 0);
    assert_q25_closure_controls(&s, &schema, &pool).await;
}

include!("zoned/ordered_walk.rs");
