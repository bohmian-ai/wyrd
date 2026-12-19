/// Builds the six key columns (`k_i32_*`, `k_i64_*`, `k_str*`) for [`build_test_batch`].
///
/// # Panics
///
/// Panics if integer conversions fail.
fn build_test_batch_key_cols(n: i32) -> Vec<ArrayRef> {
    let k_i32_nn: Vec<i32> = (0..n).map(|i| i % 7).collect();
    let k_i32_null: Vec<Option<i32>> = (0..n)
        .map(|i| if i % 9 == 0 { None } else { Some(i % 5) })
        .collect();
    let k_i64_nn: Vec<i64> = (0..n).map(|i| i64::from(i % 11) * 1000).collect();
    let k_i64_null: Vec<Option<i64>> = (0..n)
        .map(|i| {
            if i % 8 == 0 {
                None
            } else {
                Some(i64::from(i % 6) * 10_000_000_000)
            }
        })
        .collect();
    let k_str: Vec<Option<String>> = (0..n)
        .map(|i| match i % 6 {
            0 => None,
            1 => Some(String::new()),
            2 => Some("short".to_owned()),
            3 => Some("exactly12chr".to_owned()),
            4 => Some("a_much_longer_string_exceeding_12_bytes_alpha".to_owned()),
            _ => Some("a_much_longer_string_exceeding_12_bytes_beta!".to_owned()),
        })
        .collect();
    let k_str2: Vec<Option<String>> = (0..n)
        .map(|i| match i % 4 {
            0 => None,
            1 => Some(String::new()),
            2 => Some("tag_a".to_owned()),
            _ => Some("longer_second_string_key_value".to_owned()),
        })
        .collect();
    vec![
        Arc::new(Int32Array::from(k_i32_nn)) as ArrayRef,
        Arc::new(Int32Array::from(k_i32_null)),
        Arc::new(Int64Array::from(k_i64_nn)),
        Arc::new(Int64Array::from(k_i64_null)),
        Arc::new(StringArray::from(k_str)),
        Arc::new(StringArray::from(k_str2)),
    ]
}

/// Builds the four numeric aggregate columns (`v_i16`, `v_i32`, `v_i64`, `v_f64`)
/// for [`build_test_batch`].
fn build_test_batch_value_cols(n: i32) -> Vec<ArrayRef> {
    let v_i16: Vec<Option<i16>> = (0..n)
        .map(|i| {
            if i % 13 == 0 {
                None
            } else {
                Some((i % 50) as i16)
            }
        })
        .collect();
    let v_i32: Vec<Option<i32>> = (0..n)
        .map(|i| if i % 10 == 0 { None } else { Some(i * 3) })
        .collect();
    let v_i64: Vec<Option<i64>> = (0..n)
        .map(|i| {
            if i % 12 == 0 {
                None
            } else {
                Some(i64::from(i) * 17)
            }
        })
        .collect();
    let v_f64: Vec<Option<f64>> = (0..n)
        .map(|i| {
            if i % 15 == 0 {
                None
            } else {
                Some(f64::from(i) * 0.5)
            }
        })
        .collect();
    vec![
        Arc::new(Int16Array::from(v_i16)) as ArrayRef,
        Arc::new(Int32Array::from(v_i32)),
        Arc::new(Int64Array::from(v_i64)),
        Arc::new(Float64Array::from(v_f64)),
    ]
}

/// Builds a sliced chunked `Dict(Shared(OnPair))` struct array spanning a chunk boundary.
///
/// # Panics
///
/// Panics if Vortex compression or array construction fails.
fn build_chunked_sliced_shared_dict_onpair(
    ctx: &mut vortex::array::ExecutionCtx,
) -> vortex::array::ArrayRef {
    let dict_vals: Vec<Option<&str>> = vec![
        Some("https://example.com/long/path/segment/alpha/001"),
        Some("https://example.com/long/path/segment/beta/002"),
        Some(""),
        Some("short"),
        None,
    ];
    let vbv = VarBinViewArray::from_iter_nullable_str(dict_vals);
    let onpair =
        vortex_onpair::onpair_compress(&vbv.into_array(), vortex_onpair::Config::default(), ctx)
            .expect("onpair compress");
    let shared_vals = Shared::new(onpair.into_array()).into_array();

    let codes1 = PrimitiveArray::from_iter([0u16, 1, 2, 3, 4, 0, 1]).into_array();
    let codes2 = PrimitiveArray::from_iter([1u16, 0, 2, 4, 3, 1]).into_array();
    let dict1 = DictArray::try_new(codes1, shared_vals.clone())
        .expect("dict1")
        .into_array();
    let dict2 = DictArray::try_new(codes2, shared_vals)
        .expect("dict2")
        .into_array();
    let chunked_str =
        ChunkedArray::try_new(vec![dict1.clone(), dict2.clone()], dict1.dtype().clone())
            .expect("chunked")
            .into_array();
    let sliced_str = SliceArray::new(chunked_str, 1..12).into_array();

    StructArray::try_new(
        FieldNames::from(["url"]),
        vec![sliced_str],
        11,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array()
}

/// Ingests peeled `url` segments into a `GermanStr` `CountStar` worker and returns
/// the populated [`StrArena`].
///
/// # Panics
///
/// Panics if segment ingestion or pending dictionary flush fails.
fn ingest_segments_into_german_str_worker(
    segs: &[super::vector::DecodedSegment],
    shared_dicts: &SharedBorrowedDictRegistry,
    ctx: &mut vortex::array::ExecutionCtx,
) -> StrArena {
    let layout = KeyLayout::choose(&[(0, Arc::new(Field::new("url", DataType::Utf8View, true)))]);
    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let mut state = WorkerState::new(&layout, &aggs, &scatter_spec, None);
    let mut dict_cache = DictValuesCache::default();
    let mut arena = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    let mut local_dicts = shared_dicts.snapshot();
    let mut bufs = SegmentScratchBufs::default();
    let mut scratch = WorkerScratch {
        dict_cache: &mut dict_cache,
        shared_dicts,
        shared_eval: None,
        local_dicts: &mut local_dicts,
        arena: &mut arena,
        hasher: &hasher,
        ctx,
    };
    for seg in segs {
        state
            .ingest_segment(seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
            .expect("ingest");
    }
    state
        .flush_pending_dict_pre_agg(&aggs, &mut scratch)
        .expect("flush pending dict");
    arena
}

/// Plans `sql` for both baseline DataFusion and `fuse_vortex_plans`, executes both,
/// and returns `(fused_explain, baseline_sorted_lines, fused_sorted_lines)`.
///
/// # Panics
///
/// Panics if SQL parsing, physical planning, or plan execution fails.
async fn plan_and_collect_sql_parity(
    ctx: &SessionContext,
    sql: &str,
) -> (String, Vec<String>, Vec<String>) {
    let baseline = ctx
        .sql(sql)
        .await
        .expect("parse sql")
        .create_physical_plan()
        .await
        .expect("create baseline plan");
    let fused = fuse_vortex_plans(
        ctx.sql(sql)
            .await
            .expect("parse sql")
            .create_physical_plan()
            .await
            .expect("create fused plan"),
    );
    let explain = displayable(fused.as_ref()).indent(true).to_string();
    let base_lines = batches_to_sorted_lines(&collect(baseline, ctx.task_ctx()).await.unwrap());
    let fused_lines = batches_to_sorted_lines(&collect(fused, ctx.task_ctx()).await.unwrap());
    (explain, base_lines, fused_lines)
}

/// Verifies pushable `HAVING` + `TopK` fusion and ensures unpushable `HAVING`
/// prevents `TopK` pushdown while maintaining exact SQL parity.
///
/// # Panics
///
/// Panics if plan shapes or query outputs diverge from baseline DataFusion.
async fn assert_having_and_unpushable_having_topk_parity(ctx: &SessionContext) {
    let having_sql = "SELECT k_i32_nn, COUNT(*) AS c FROM t GROUP BY k_i32_nn HAVING COUNT(*) > 50 ORDER BY c DESC, k_i32_nn ASC LIMIT 2";
    let (explain, base_having, fused_having) = plan_and_collect_sql_parity(ctx, having_sql).await;
    assert!(
        explain.contains("having=1") && explain.contains("top_k=2"),
        "Pushable HAVING + SortExec(fetch=2) should push both having=1 and top_k=2:\n{explain}"
    );
    assert_eq!(base_having, fused_having, "HAVING explain:\n{explain}");

    let unpushable_having_sql = "SELECT k_i32_nn, COUNT(*) AS c FROM t GROUP BY k_i32_nn HAVING COUNT(*) + 1 > 50 ORDER BY c DESC, k_i32_nn ASC LIMIT 2";
    let (explain_u, base_u, fused_u) =
        plan_and_collect_sql_parity(ctx, unpushable_having_sql).await;
    assert!(
        !explain_u.contains("top_k="),
        "TopK MUST NOT cross an unpushable FilterExec/HAVING:\n{explain_u}"
    );
    assert_eq!(base_u, fused_u);
}

/// Verifies unordered `LIMIT` semi-join exactness (`K <= distinct keys`) and
/// fallback completeness (`K > distinct keys`).
///
/// # Panics
///
/// Panics if the plan fails to fuse or returned aggregate rows are inexact.
async fn assert_unordered_limit_and_fallback_parity(ctx: &SessionContext) {
    let lim_sql = "SELECT k_i32_nn, COUNT(*), SUM(v_i32) FROM t GROUP BY k_i32_nn LIMIT 3";
    let df = ctx.sql(lim_sql).await.expect("lim sql");
    let fused_plan = fuse_vortex_plans(df.create_physical_plan().await.unwrap());
    let explain = displayable(fused_plan.as_ref()).indent(true).to_string();
    assert!(
        explain.contains("FusedUnorderedLimitExec: limit=3")
            || (explain.contains("fetch=3") && explain.contains("VortexAggregateExec")),
        "expected FusedUnorderedLimitExec(limit=3) or fetch=3 over VortexAggregateExec:\n{explain}"
    );
    let lim_batches = collect(fused_plan, ctx.task_ctx()).await.unwrap();
    let lim_rows: usize = lim_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(lim_rows, 3);

    let full_df = ctx
        .sql("SELECT k_i32_nn, COUNT(*), SUM(v_i32) FROM t GROUP BY k_i32_nn")
        .await
        .unwrap();
    let full_lines = batches_to_sorted_lines(&full_df.collect().await.unwrap());
    for line in batches_to_sorted_lines(&lim_batches) {
        assert!(
            full_lines.contains(&line),
            "unordered_limit returned inexact aggregate row: {line}"
        );
    }

    let fb_sql = "SELECT k_i32_nn, COUNT(*) FROM t GROUP BY k_i32_nn LIMIT 50";
    let df = ctx.sql(fb_sql).await.expect("fb sql");
    let fused_plan = fuse_vortex_plans(df.create_physical_plan().await.unwrap());
    let fb_batches = collect(fused_plan, ctx.task_ctx()).await.unwrap();
    let fb_rows: usize = fb_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(fb_rows, 7);
}

/// Verifies a 64-byte [`GreedyMemoryPool`] fails cleanly with `ResourcesExhausted`
/// and returns `pool.reserved()` to `0`.
///
/// # Panics
///
/// Panics if execution unexpectedly succeeds, returns a non-OOM error, or leaks memory.
async fn assert_tiny_pool_oom_releases_memory(batch: RecordBatch) {
    let oom_ctx = setup_vortex_table(&[batch], 2, Some(64)).await;
    let df = oom_ctx
        .sql("SELECT k_str, COUNT(*), SUM(v_i32) FROM t GROUP BY k_str")
        .await
        .unwrap();
    let fused_plan = fuse_vortex_plans(df.create_physical_plan().await.unwrap());
    let task_ctx: Arc<TaskContext> = oom_ctx.task_ctx();
    let err = collect(fused_plan, Arc::clone(&task_ctx))
        .await
        .expect_err("expected ResourcesExhausted OOM");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got: {err:?}"
    );
    assert_eq!(
        task_ctx.memory_pool().reserved(),
        0,
        "memory pool must be 0 after OOM drop"
    );
}

/// Formats [`RecordBatch`] rows in their exact emitted order as pipe-delimited strings.
fn format_ordered_batch_rows(batches: &[RecordBatch]) -> Vec<String> {
    let mut out = Vec::new();
    for b in batches {
        for r in 0..b.num_rows() {
            let row: Vec<String> = b
                .columns()
                .iter()
                .map(|c| {
                    arrow::util::display::array_value_to_string(c.as_ref(), r)
                        .unwrap_or_else(|_| "<err>".to_owned())
                })
                .collect();
            out.push(row.join("|"));
        }
    }
    out
}

/// Verifies Q34-style `SELECT 1, k_str, COUNT(*)` pushes `top_k_limit=3` through
/// `ProjectionExec` into `FusedDictGroupExec` and preserves exact output ordering.
///
/// # Panics
///
/// Panics if fusion fails or ordered output diverges from baseline DataFusion.
async fn assert_q34_projection_topk_order_parity(ctx: &SessionContext) {
    let q34_sql = "SELECT 1, k_str, COUNT(*) AS c FROM t GROUP BY 1, k_str ORDER BY c DESC, k_str ASC LIMIT 3";
    let q34_base_plan = ctx
        .sql(q34_sql)
        .await
        .expect("parse Q34 SQL")
        .create_physical_plan()
        .await
        .expect("plan Q34 baseline");
    let q34_fused_plan = fuse_vortex_plans(
        ctx.sql(q34_sql)
            .await
            .expect("parse Q34 SQL for fusion")
            .create_physical_plan()
            .await
            .expect("plan Q34 for fusion"),
    );
    let q34_explain = displayable(q34_fused_plan.as_ref())
        .indent(true)
        .to_string();
    assert!(
        q34_explain.contains("FusedDictGroupExec") && q34_explain.contains("top_k_limit=3"),
        "Q34-style query must push top_k_limit=3 into FusedDictGroupExec through ProjectionExec:\n{q34_explain}"
    );
    let q34_base_batches = collect(q34_base_plan, ctx.task_ctx())
        .await
        .expect("collect Q34 baseline");
    let q34_fused_batches = collect(q34_fused_plan, ctx.task_ctx())
        .await
        .expect("collect Q34 fused");
    let q34_base_ordered = format_ordered_batch_rows(&q34_base_batches);
    let q34_fused_ordered = format_ordered_batch_rows(&q34_fused_batches);
    assert_eq!(q34_fused_ordered.len(), 3);
    assert_eq!(
        q34_fused_ordered, q34_base_ordered,
        "Q34 fused output must match baseline in exact ORDER BY order"
    );
}

/// Verifies Q17-style nullable `Int64 + Utf8` unordered `LIMIT 3` fuses into
/// `FusedUnorderedLimitExec` and returns exact aggregate counts for each group.
///
/// # Panics
///
/// Panics if fusion fails or any returned row is absent from full aggregation.
async fn assert_q17_unordered_limit_fixed_plus_str_parity(ctx: &SessionContext) {
    let q17_sql = "SELECT k_i64_null, k_str, COUNT(*) FROM t GROUP BY k_i64_null, k_str LIMIT 3";
    let fused = fuse_vortex_plans(
        ctx.sql(q17_sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap(),
    );
    let explain = displayable(fused.as_ref()).indent(true).to_string();
    assert!(
        explain.contains("FusedUnorderedLimitExec: limit=3"),
        "Q17-style nullable Int64 + Str query must fuse into FusedUnorderedLimitExec(limit=3):\n{explain}"
    );
    let lim_batches = collect(fused, ctx.task_ctx()).await.unwrap();
    let lim_rows: usize = lim_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(lim_rows, 3);
    let full_lines = batches_to_sorted_lines(
        &ctx.sql("SELECT k_i64_null, k_str, COUNT(*) FROM t GROUP BY k_i64_null, k_str")
            .await
            .unwrap()
            .collect()
            .await
            .unwrap(),
    );
    for line in batches_to_sorted_lines(&lim_batches) {
        assert!(
            full_lines.contains(&line),
            "Q17 unordered_limit returned inexact row: {line}"
        );
    }
}

/// Builds the 6-column test batch used by [`dict_lifted_expressions_and_having_guard_parity`].
///
/// # Panics
///
/// Panics if [`RecordBatch::try_new`] fails.
fn build_dict_lifted_expr_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, true),
        Field::new("counter_id", DataType::Int32, false),
        Field::new("event_time", DataType::Int32, false),
        Field::new("referer", DataType::Utf8, true),
        Field::new("url", DataType::Utf8, true),
        Field::new("phrase", DataType::Utf8, true),
    ]));
    let n = 400i32;
    let user_id: Vec<Option<i64>> = (0..n)
        .map(|i| (i % 19 != 0).then(|| i64::from(i % 11) * 1_000_000))
        .collect();
    let counter_id: Vec<i32> = (0..n).map(|i| i % 9).collect();
    let event_time: Vec<i32> = (0..n).map(|i| 1_373_846_400 + (i % 7) * 60).collect();
    let referer: Vec<Option<String>> = (0..n)
        .map(|i| match i % 6 {
            0 => None,
            1 => Some(String::new()),
            2 => Some("https://www.example.com/path/alpha/123".to_owned()),
            3 => Some("http://news.example.org/story/456".to_owned()),
            4 => Some("https://www.example.com/other/page/789".to_owned()),
            _ => Some("https://docs.wyrd.dev/reference/vortex".to_owned()),
        })
        .collect();
    let url: Vec<Option<String>> = (0..n)
        .map(|i| match i % 4 {
            0 => None,
            1 => Some(String::new()),
            2 => Some("https://example.com/short".to_owned()),
            _ => Some("https://example.com/a/much/longer/url/with/utf8/🚀".to_owned()),
        })
        .collect();
    let phrase: Vec<Option<String>> = (0..n)
        .map(|i| match i % 3 {
            0 => Some(String::new()),
            1 => Some("vortex olap".to_owned()),
            _ => None,
        })
        .collect();
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(user_id)) as ArrayRef,
            Arc::new(Int32Array::from(counter_id)),
            Arc::new(Int32Array::from(event_time)),
            Arc::new(StringArray::from(referer)),
            Arc::new(StringArray::from(url)),
            Arc::new(StringArray::from(phrase)),
        ],
    )
    .expect("dict-lifted expr batch")
}

/// Verifies Q28-style `REGEXP_REPLACE` + `AVG(octet_length)` + `MIN` + `HAVING`
/// fuses with both `having=1` and `top_k=25` and matches baseline DataFusion.
///
/// # Panics
///
/// Panics if plan fusion or output parity assertions fail.
async fn assert_q28_dict_lifted_having_topk_parity(ctx: &SessionContext) {
    let q28_sql = "SELECT REGEXP_REPLACE(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, \
                   AVG(octet_length(referer)) AS l, COUNT(*) AS c, MIN(referer) \
                   FROM t WHERE referer <> '' \
                   GROUP BY k HAVING COUNT(*) > 50 \
                   ORDER BY l DESC, k ASC LIMIT 25";
    let baseline = ctx
        .sql(q28_sql)
        .await
        .unwrap()
        .create_physical_plan()
        .await
        .unwrap();
    assert_sql_parity(ctx, q28_sql, "layout=GermanStr").await;
    let fused = super::planner::fuse_vortex_plans(
        ctx.sql(q28_sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap(),
    );
    let explain = displayable(fused.as_ref()).indent(true).to_string();
    assert!(
        explain.contains("VortexAggregateExec")
            && explain.contains("having=1")
            && explain.contains("top_k=25"),
        "Q28 must fuse with pushed-down having=1 and top_k=25:\n{explain}"
    );
    assert_eq!(
        batches_to_sorted_lines(&collect(baseline, ctx.task_ctx()).await.unwrap()),
        batches_to_sorted_lines(&collect(fused, ctx.task_ctx()).await.unwrap()),
        "Q28 SQL parity mismatch"
    );
}

/// Verifies `NativeKernel::ByteLength` over `Dict(Shared(OnPair))` never triggers
/// `Shared` decompression.
///
/// # Panics
///
/// Panics if native kernel detection, materialization, or zero-decompression fails.
fn verify_native_byte_length_no_onpair_decompress(
    session: &vortex::session::VortexSession,
    vx_ctx: &mut vortex::array::ExecutionCtx,
    pool: &Arc<dyn MemoryPool>,
) {
    use datafusion::physical_expr::expressions::Column;
    use vortex::layout::arrays::shared::SharedArrayExt as _;

    let raw_vals: Vec<Option<&str>> = vec![
        Some("https://example.com/alpha/001"),
        Some("🚀🎉_utf8_bytes"),
        Some(""),
        None,
    ];
    let vbv = VarBinViewArray::from_iter_nullable_str(raw_vals).into_array();
    let onpair = vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), vx_ctx)
        .expect("onpair");
    let shared = Shared::new(onpair.into_array());
    let codes = PrimitiveArray::from_iter([0u16, 1, 2, 3, 0, 1, 2, 0]).into_array();
    let dict_arr = DictArray::try_new(codes, shared.clone().into_array())
        .expect("dict")
        .into_array();
    let struct_arr = StructArray::try_new(
        FieldNames::from(["url"]),
        vec![dict_arr],
        8,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    let mut segs =
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], vx_ctx).expect("peel");

    let in_schema = super::dict_eval::single_col_schema(&Field::new("url", DataType::Utf8, true));
    let df_ctx = SessionContext::new();
    let octet_fn = df_ctx.state().scalar_functions()["octet_length"].clone();
    let octet_expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> =
        Arc::new(datafusion::physical_expr::ScalarFunctionExpr::new(
            "octet_length",
            octet_fn,
            vec![Arc::new(Column::new("url", 0))],
            Arc::new(Field::new("len", DataType::Int32, true)),
            datafusion::config::ConfigOptions::default().into(),
        ));
    let spec = super::dict_eval::ComputedColSpec::new(
        octet_expr,
        vec![0],
        Arc::clone(&in_schema),
        Arc::new(Field::new("len", DataType::Int32, true)),
    );
    assert_eq!(
        spec.native_kernel,
        Some(super::dict_eval::NativeKernel::ByteLength)
    );
    let shared_eval = super::dict_eval::SharedDictEvalRegistry::new(pool);
    let mut eval_cache = super::dict_eval::DictEvalCache::default();
    let mut eval_ctx = super::dict_eval::DictEvalCtx {
        cache: &mut eval_cache,
        shared_eval: &shared_eval,
        shared_dicts: None,
        session,
        ctx: vx_ctx,
    };
    super::dict_eval::materialize_computed_cols(&mut segs[0], &[spec], &mut eval_ctx)
        .expect("materialize byte_length");
    assert!(
        !shared.is_cached(),
        "Native ByteLength over Dict(Shared(OnPair)) MUST NOT decompress OnPair!"
    );
}

/// Verifies fallible `CAST(Utf8 AS Int32)` over a dictionary with an unreferenced
/// non-numeric entry falls back cleanly without failing.
///
/// # Panics
///
/// Panics if materialization fails or resolved integers mismatch.
fn verify_fallible_cast_unreferenced_dict_entry(
    session: &vortex::session::VortexSession,
    vx_ctx: &mut vortex::array::ExecutionCtx,
    pool: &Arc<dyn MemoryPool>,
) {
    use datafusion::physical_expr::expressions::{CastExpr, Column};

    let dict_vals = VarBinViewArray::from_iter_nullable_str(vec![
        Some("42"),
        Some("100"),
        Some("not_an_integer"),
    ])
    .into_array();
    let codes = PrimitiveArray::from_iter([0u16, 1, 0, 1]).into_array();
    let dict_arr = DictArray::try_new(codes, dict_vals)
        .expect("dict")
        .into_array();
    let struct_arr = StructArray::try_new(
        FieldNames::from(["s"]),
        vec![dict_arr],
        4,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    let mut segs =
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], vx_ctx).expect("peel");
    let cast_schema = super::dict_eval::single_col_schema(&Field::new("s", DataType::Utf8, true));
    let cast_expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> = Arc::new(CastExpr::new(
        Arc::new(Column::new("s", 0)),
        DataType::Int32,
        None,
    ));
    let cast_spec = super::dict_eval::ComputedColSpec::new(
        cast_expr,
        vec![0],
        cast_schema,
        Arc::new(Field::new("c", DataType::Int32, true)),
    );
    let shared_eval = super::dict_eval::SharedDictEvalRegistry::new(pool);
    let mut eval_cache = super::dict_eval::DictEvalCache::default();
    let mut eval_ctx = super::dict_eval::DictEvalCtx {
        cache: &mut eval_cache,
        shared_eval: &shared_eval,
        shared_dicts: None,
        session,
        ctx: &mut *vx_ctx,
    };
    super::dict_eval::materialize_computed_cols(&mut segs[0], &[cast_spec], &mut eval_ctx)
        .expect("fallible CAST on unreferenced dict entry must fall back cleanly without failing");
    let mut dict_cache = DictValuesCache::default();
    let mut vals = Vec::new();
    let mut valid = Vec::new();
    let has_nulls = super::vector::resolve_i64_segment(
        &segs[0].columns[1],
        4,
        &mut dict_cache,
        vx_ctx,
        &mut vals,
        &mut valid,
    )
    .expect("resolve cast");
    assert!(!has_nulls);
    assert_eq!(vals, vec![42, 100, 42, 100]);
}

/// Aggregates `(Option<String>, i64)` group counts from `Utf8View`/`Int64` output batches.
///
/// # Panics
///
/// Panics if column types do not match `(StringViewArray, Int64Array)`.
fn collect_url_counts_from_batches(
    batches: &[RecordBatch],
) -> std::collections::BTreeMap<Option<String>, i64> {
    use arrow::array::Array as _;

    let mut counts = std::collections::BTreeMap::new();
    for rb in batches {
        let urls = rb
            .column(0)
            .as_any()
            .downcast_ref::<StringViewArray>()
            .expect("Utf8View");
        let cnts = rb
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("Int64");
        for r in 0..rb.num_rows() {
            let k = if urls.is_null(r) {
                None
            } else {
                Some(urls.value(r).to_owned())
            };
            *counts.entry(k).or_insert(0) += cnts.value(r);
        }
    }
    counts
}

/// Computes expected frequency counts over an iterator of optional URL strings.
fn expected_url_counts<'a>(
    urls: impl Iterator<Item = &'a Option<String>>,
) -> std::collections::BTreeMap<Option<String>, i64> {
    let mut expected = std::collections::BTreeMap::new();
    for u in urls {
        *expected.entry(u.clone()).or_insert(0) += 1;
    }
    expected
}

/// Ingests two slices of `url` segments into a `GermanStr` `CountStar` worker and
/// returns `(state, arena, saw_compressed)` after flushing pending dictionary pre-agg.
///
/// # Panics
///
/// Panics if segment ingestion or pending dictionary flush fails.
fn ingest_onpair_segments_german_str(
    segs_a: &[super::vector::DecodedSegment],
    segs_b: &[super::vector::DecodedSegment],
    shared_dicts: &SharedBorrowedDictRegistry,
    aggs: &[AggKind],
    scatter_spec: &ScatterSpec,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) -> (WorkerState, StrArena, bool) {
    let layout = KeyLayout::GermanStr(super::key_layout::StrKeySchema {
        proj_col: 0,
        data_type: DataType::Utf8View,
        nullable: true,
    });
    let mut state = WorkerState::new(&layout, aggs, scatter_spec, None);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = shared_dicts.snapshot();
    let mut arena = StrArena::new();
    let mut bufs = SegmentScratchBufs::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    for seg in segs_a.iter().chain(segs_b.iter()) {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut *vx_ctx,
        };
        state
            .ingest_segment(seg, aggs, scatter_spec, &mut scratch, &mut bufs)
            .expect("ingest onpair");
    }
    let mut scratch = WorkerScratch {
        dict_cache: &mut dict_cache,
        shared_dicts,
        shared_eval: None,
        local_dicts: &mut local_dicts,
        arena: &mut arena,
        hasher: &hasher,
        ctx: &mut *vx_ctx,
    };
    state
        .flush_pending_dict_pre_agg(aggs, &mut scratch)
        .expect("flush pending dict");
    let saw_compressed = dict_cache.saw_compressed();
    dict_cache.clear();
    (state, arena, saw_compressed)
}

/// Assembles `GermanStr` `CountStar` ingest partitions, runs single-partition Final
/// merge, and returns the decoded URL frequency map.
///
/// # Panics
///
/// Panics if partition assembly, merge admission, or output aggregation fails.
fn merge_single_partition_url_counts(
    worker_states: Vec<WorkerState>,
    frozen_dicts: Arc<super::german_str::SharedBorrowedDicts>,
    arenas: Vec<Vec<u8>>,
    total_rows: u64,
    pool: &Arc<dyn MemoryPool>,
) -> std::collections::BTreeMap<Option<String>, i64> {
    let layout = KeyLayout::GermanStr(super::key_layout::StrKeySchema {
        proj_col: 0,
        data_type: DataType::Utf8View,
        nullable: true,
    });
    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let p1_res = super::memory::IngestReservationPool::default();
    let plan = crate::oracle::hash_partition::PartitionPlan::default_plan();
    let mut data = {
        let store = StrStore::new(frozen_dicts.as_slice(), &arenas);
        super::assemble_ingest_partitions(
            worker_states,
            &layout,
            &aggs,
            &store,
            plan.num_partitions(),
            pool,
            &p1_res,
        )
        .expect("assemble")
    };
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8View, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let ingest = Arc::new(super::partitions::IngestOutput {
        merge_grant: super::merge::MergeAdmission::acquire(&mut data, &aggs, None, pool, 1)
            .expect("admit merge"),
        borrowed_dicts: frozen_dicts,
        worker_arenas: arenas,
        partition_plan: plan,
        data,
        total_rows,
        ingest_reservations: p1_res,
    });
    let batches = super::merge::aggregate_output_partition(super::merge::MergeRunRequest {
        out_part: 0,
        num_out_parts: 1,
        ingest: &ingest,
        aggs: &aggs,
        scatter_spec: &scatter_spec,
        mode: super::agg_state::AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        output_schema: &out_schema,
        memory_pool: pool,
    })
    .expect("merge");
    collect_url_counts_from_batches(&batches)
}

/// Wraps a single `url` column array in a `StructArray` and peels it into segments.
///
/// # Panics
///
/// Panics if struct construction or peeling fails.
fn wrap_url_struct_and_peel(
    col: vortex::array::ArrayRef,
    len: usize,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) -> Vec<super::vector::DecodedSegment> {
    let struct_arr = StructArray::try_new(
        FieldNames::from(["url"]),
        vec![col],
        len,
        Validity::NonNullable,
    )
    .expect("url struct")
    .into_array();
    peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], vx_ctx).expect("peel url struct")
}

/// Builds the 200-row mixed URL corpus used by [`verify_shared_onpair_zero_decompression`].
fn build_shared_onpair_test_urls() -> Vec<Option<String>> {
    (0..200)
        .map(|i| match i % 5 {
            0 => Some(format!(
                "https://news.ycombinator.com/item?id={}",
                1000 + (i % 7)
            )),
            1 => Some(format!(
                "https://docs.vortex.dev/encodings/onpair/section/{}",
                i % 3
            )),
            2 => Some("short".to_owned()),
            3 => Some(String::new()),
            _ => None,
        })
        .collect()
}

/// Verifies two `Shared(OnPair)` chunks sharing the same dictionary stay compressed
/// through Phase 1 and Phase 2 with zero bulk decompression and exact counts.
///
/// # Panics
///
/// Panics if OnPair decompression occurs or group counts mismatch.
fn verify_shared_onpair_zero_decompression(
    pool: &Arc<dyn MemoryPool>,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex::layout::arrays::shared::SharedArrayExt as _;

    let all_urls = build_shared_onpair_test_urls();
    let full_vbv =
        VarBinViewArray::from_iter_nullable_str(all_urls.iter().map(Option::as_deref)).into_array();
    let full_onpair =
        vortex_onpair::onpair_compress(&full_vbv, vortex_onpair::Config::default(), vx_ctx)
            .expect("onpair compress")
            .into_array();
    let shared1 = Shared::new(full_onpair.slice(0..100).expect("slice 0..100"));
    let shared2 = Shared::new(full_onpair.slice(100..200).expect("slice 100..200"));
    let segs1 = wrap_url_struct_and_peel(shared1.clone().into_array(), 100, vx_ctx);
    let segs2 = wrap_url_struct_and_peel(shared2.clone().into_array(), 100, vx_ctx);

    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let shared_dicts = SharedBorrowedDictRegistry::new(pool, true);
    let (state, arena, _) = ingest_onpair_segments_german_str(
        &segs1,
        &segs2,
        &shared_dicts,
        &aggs,
        &scatter_spec,
        vx_ctx,
    );
    let frozen_dicts = shared_dicts.freeze().expect("freeze");
    assert!(
        frozen_dicts.has_any_compressed(),
        "shared OnPair chunks must register as compressed"
    );
    assert!(
        !frozen_dicts.has_mixed_compressed(),
        "shared OnPair chunks with identical dictionary must NOT trigger mixed fallback"
    );
    assert!(
        !shared1.is_cached() && !shared2.is_cached(),
        "Phase 1 over shared OnPair chunks MUST NOT decompress OnPair!"
    );

    let actual_counts = merge_single_partition_url_counts(
        vec![state],
        frozen_dicts,
        vec![arena.into_vec()],
        200,
        pool,
    );
    assert!(
        !shared1.is_cached() && !shared2.is_cached(),
        "Phase 2 + output decoding over shared OnPair chunks MUST NOT bulk-decompress Shared(OnPair)!"
    );
    assert_eq!(
        actual_counts,
        expected_url_counts(all_urls.iter()),
        "shared-dict compressed OnPair group counts mismatch"
    );
}

/// Expected strings and peeled segments for two distinct-dictionary `OnPair`
/// chunks.
type MixedOnPairSegments = (
    Vec<Option<String>>,
    Vec<Option<String>>,
    Vec<super::vector::DecodedSegment>,
    Vec<super::vector::DecodedSegment>,
);

/// Builds two `OnPair`-compressed segments trained on distinct dictionaries that
/// share overlapping long, short, empty, and `NULL` values.
///
/// # Panics
///
/// Panics if OnPair compression or peeling fails.
fn build_mixed_onpair_segments(vx_ctx: &mut vortex::array::ExecutionCtx) -> MixedOnPairSegments {
    let mut chunk_a_strs = Vec::new();
    let mut chunk_b_strs = Vec::new();
    for i in 0..80 {
        chunk_a_strs.push(Some(format!(
            "https://alpha-only-corpus-aaaa.example.com/path/{}",
            i % 4
        )));
        chunk_b_strs.push(Some(format!(
            "https://zzzz-beta-corpus-9999.example.org/item/{}",
            i % 4
        )));
    }
    for _ in 0..20 {
        chunk_a_strs.push(Some(
            "https://shared-overlap.example.net/very/long/url/that/exceeds/twelve/bytes".to_owned(),
        ));
        chunk_b_strs.push(Some(
            "https://shared-overlap.example.net/very/long/url/that/exceeds/twelve/bytes".to_owned(),
        ));
        chunk_a_strs.push(Some("tiny".to_owned()));
        chunk_b_strs.push(Some("tiny".to_owned()));
        chunk_a_strs.push(Some(String::new()));
        chunk_b_strs.push(Some(String::new()));
        chunk_a_strs.push(None);
        chunk_b_strs.push(None);
    }

    let onpair_a = vortex_onpair::onpair_compress(
        &VarBinViewArray::from_iter_nullable_str(chunk_a_strs.iter().map(Option::as_deref))
            .into_array(),
        vortex_onpair::Config::default(),
        vx_ctx,
    )
    .expect("onpair_a")
    .into_array();
    let onpair_b = vortex_onpair::onpair_compress(
        &VarBinViewArray::from_iter_nullable_str(chunk_b_strs.iter().map(Option::as_deref))
            .into_array(),
        vortex_onpair::Config::default(),
        vx_ctx,
    )
    .expect("onpair_b")
    .into_array();
    let s_a = StructArray::try_new(
        FieldNames::from(["url"]),
        vec![onpair_a],
        chunk_a_strs.len(),
        Validity::NonNullable,
    )
    .expect("s_a")
    .into_array();
    let s_b = StructArray::try_new(
        FieldNames::from(["url"]),
        vec![onpair_b],
        chunk_b_strs.len(),
        Validity::NonNullable,
    )
    .expect("s_b")
    .into_array();
    let segs_a = peel_scan_batch(VortexScanBatch::Vortex(s_a), &[0], vx_ctx).expect("sa");
    let segs_b = peel_scan_batch(VortexScanBatch::Vortex(s_b), &[0], vx_ctx).expect("sb");
    (chunk_a_strs, chunk_b_strs, segs_a, segs_b)
}

/// Verifies two incompatible `OnPair` dictionaries trigger mixed mode, reconcile
/// via `redecode_dirty_workers`, and produce exact group counts.
///
/// # Panics
///
/// Panics if mixed detection, redecode, or group counts fail.
fn verify_mixed_onpair_redecode_parity(
    chunk_a_strs: &[Option<String>],
    chunk_b_strs: &[Option<String>],
    segs_a: &[super::vector::DecodedSegment],
    segs_b: &[super::vector::DecodedSegment],
    pool: &Arc<dyn MemoryPool>,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) {
    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let shared_dicts = SharedBorrowedDictRegistry::new(pool, true);
    let (mut state, arena, saw_compressed) = ingest_onpair_segments_german_str(
        segs_a,
        segs_b,
        &shared_dicts,
        &aggs,
        &scatter_spec,
        vx_ctx,
    );
    assert!(
        saw_compressed,
        "worker observing compressed OnPair dict must set saw_compressed"
    );
    state.flush_l2();
    let frozen = shared_dicts.freeze().expect("freeze mixed");
    assert!(
        frozen.has_mixed_compressed(),
        "two different OnPair dictionaries must be detected as mixed"
    );

    let mut worker_states = vec![state];
    let mut worker_arenas = vec![arena];
    let mut worker_res = vec![super::memory::TrackedReservation::new(
        "test[redecode]".to_owned(),
        pool,
    )];
    super::redecode_dirty_workers(
        &mut worker_states,
        &mut worker_arenas,
        &mut worker_res,
        &[saw_compressed],
        &frozen,
    )
    .expect("redecode mixed");
    let arenas: Vec<Vec<u8>> = worker_arenas.into_iter().map(StrArena::into_vec).collect();
    let total_rows = (chunk_a_strs.len() + chunk_b_strs.len()) as u64;
    let actual_mixed =
        merge_single_partition_url_counts(worker_states, frozen, arenas, total_rows, pool);
    let expected_mixed = expected_url_counts(chunk_a_strs.iter().chain(chunk_b_strs.iter()));
    assert_eq!(
        actual_mixed, expected_mixed,
        "mixed-dict OnPair reconciliation group counts mismatch"
    );
}

/// Verifies revisiting an evicted compressed `OnPair` dictionary after mixed mode
/// disables compression allocates a distinct decoded slot without aliasing.
///
/// # Panics
///
/// Panics if slot aliasing occurs or decoded bytes mismatch `first_expected`.
fn verify_evicted_compressed_dict_revisit(
    segs_a: &[super::vector::DecodedSegment],
    segs_b: &[super::vector::DecodedSegment],
    first_expected: Option<&str>,
    pool: &Arc<dyn MemoryPool>,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) {
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let shared_dicts = SharedBorrowedDictRegistry::new(pool, true);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = shared_dicts.snapshot();
    let mut arena = StrArena::new();
    let (slot_a_comp, slot_a_dec, gstr_dec) = {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: vx_ctx,
        };
        let a_ref = match &segs_a[0].columns[0] {
            super::vector::VortexColumn::OnPair { array, .. } => array.clone(),
            _ => panic!("expected OnPair column"),
        };
        let b_ref = match &segs_b[0].columns[0] {
            super::vector::VortexColumn::OnPair { array, .. } => array.clone(),
            _ => panic!("expected OnPair column"),
        };
        let slot_a_comp = scratch.get_or_decode_str(&a_ref).expect("a comp").dict_slot;
        let _slot_b = scratch.get_or_decode_str(&b_ref).expect("b dec").dict_slot;
        assert!(
            !shared_dicts.allow_compressed(),
            "mixed dict must disable compressed mode"
        );
        scratch.dict_cache.clear();
        let cached_a_dec = scratch.get_or_decode_str(&a_ref).expect("a dec revisit");
        let slot_a_dec = cached_a_dec.dict_slot;
        let (gs, _) = cached_a_dec.resolve(0, &hasher);
        (slot_a_comp, slot_a_dec, gs)
    };
    assert_ne!(
        slot_a_comp, slot_a_dec,
        "decoded revisit of evicted compressed dict must allocate a separate slot"
    );
    assert!(
        !gstr_dec.is_compressed_ref(),
        "decoded revisit must produce a non-compressed GermanStr"
    );
    let frozen = shared_dicts.freeze().expect("freeze evict");
    let store = StrStore::new(frozen.as_slice(), &[]);
    store.resolve_resident_bytes(gstr_dec, |opt| {
        assert_eq!(
            opt.map(|b| std::str::from_utf8(b).expect("valid utf8")),
            first_expected,
            "decoded revisit GermanStr must resolve to exact UTF-8 bytes"
        );
    });
}

/// Verifies `Shared(Slice(non-OnPair VarBinView))` preserves the exact slice window
/// without double-adding `slice_range.start`.
///
/// # Panics
///
/// Panics if peeling, resolving, or slice bounds assertions fail.
fn verify_shared_sliced_non_onpair_vbv(
    pool: &Arc<dyn MemoryPool>,
    vx_ctx: &mut vortex::array::ExecutionCtx,
) {
    let raw_non_onpair = VarBinViewArray::from_iter_str([
        "row_00_long_string",
        "row_01_long_string",
        "row_02_long_string",
        "row_03_long_string",
        "row_04_long_string",
        "row_05_long_string",
        "row_06_long_string",
    ])
    .into_array();
    let sliced_vbv = raw_non_onpair.slice(3..7).expect("slice 3..7");
    let shared_sliced_vbv = Shared::new(sliced_vbv);
    let s_vbv = StructArray::try_new(
        FieldNames::from(["s"]),
        vec![shared_sliced_vbv.into_array()],
        4,
        Validity::NonNullable,
    )
    .expect("struct shared slice vbv")
    .into_array();
    let segs_vbv = peel_scan_batch(VortexScanBatch::Vortex(s_vbv), &[0], vx_ctx)
        .expect("peel shared slice vbv");
    let shared_dicts = SharedBorrowedDictRegistry::new(pool, true);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = shared_dicts.snapshot();
    let mut arena = StrArena::new();
    let mut resolved = Vec::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: vx_ctx,
        };
        super::vector::resolve_str_segment(&segs_vbv[0].columns[0], 4, &mut scratch, &mut resolved)
            .expect("resolve shared slice vbv");
    }
    let store = StrStore::single(&local_dicts, arena.as_slice());
    let actual: Vec<String> = resolved
        .iter()
        .map(|&(gs, _)| {
            store.resolve_resident_bytes(gs, |opt| {
                std::str::from_utf8(opt.expect("non-null"))
                    .expect("utf8")
                    .to_owned()
            })
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            "row_03_long_string",
            "row_04_long_string",
            "row_05_long_string",
            "row_06_long_string",
        ],
        "Shared(Slice(non-OnPair)) must preserve exact slice window without double-offsetting"
    );
}

/// Builds a `FixedU64` `CountStar` [`VortexAggregateExec`] configured for abort-propagation tests.
///
/// # Panics
///
/// Panics if key schema construction fails.
fn build_abort_test_exec(
    source: Arc<VortexSource>,
    top_k: Option<super::top_k::TopKSpec>,
    output_partitions: usize,
) -> Arc<VortexAggregateExec> {
    use super::VortexAggregateSpec;
    use super::agg_state::AggregateOutputMode;
    use super::key_layout::FixedKeySchema;

    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let fixed_schema = FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
        .expect("fixed u64 key schema");
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("n", DataType::Int64, false),
    ]));
    Arc::new(VortexAggregateExec::from_spec(VortexAggregateSpec {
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
        top_k,
        unordered_limit: None,
        output_partitions,
        output_schema,
    }))
}

/// Builds a pre-assembled [`super::partitions::IngestOutput`] with live ingest and
/// merge reservations for abort-propagation testing.
///
/// # Panics
///
/// Panics if worker setup, partition assembly, or merge admission fails.
fn build_abort_test_ingest_output(
    pool: &Arc<dyn MemoryPool>,
    top_k: &super::top_k::TopKSpec,
    num_out: usize,
) -> Arc<super::partitions::IngestOutput> {
    use super::key_layout::FixedKeySchema;
    use super::merge::MergeAdmission;
    use super::partitions::{FlushedPart, IngestOutput};
    use crate::oracle::hash_partition::PartitionPlan;
    use crate::resources::memory::{IngestReservationPool, TrackedReservation};

    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let fixed_schema = FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
        .expect("fixed u64 key schema");
    let layout = KeyLayout::FixedU64(fixed_schema.clone());
    let plan = PartitionPlan::with_bits(2);
    let ingest_reservations = IngestReservationPool::with_capacity(pool, 4).expect("pool");
    let frozen_dicts = SharedBorrowedDictRegistry::new(pool, false)
        .freeze()
        .expect("freeze dicts");
    let empty_arena = StrArena::new();
    let store = StrStore::single(&[], empty_arena.as_slice());

    let mut state =
        super::ingest::WorkerKeyState::new_with_plan(&aggs, &scatter_spec, Some(pool), plan)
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
    let worker = WorkerState::FixedU64 {
        schema: fixed_schema,
        state,
    };
    let mut data = super::assemble_ingest_partitions(
        vec![worker],
        &layout,
        &aggs,
        &store,
        plan.num_partitions(),
        pool,
        &ingest_reservations,
    )
    .expect("assemble ingest partitions");
    let merge_grant =
        MergeAdmission::acquire(&mut data, &aggs, Some(top_k), pool, num_out).expect("grant");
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

/// Drains each stream and asserts it fails with `ResourcesExhausted(expected_msg)`.
///
/// # Panics
///
/// Panics if any stream succeeds or returns a different error variant or message.
async fn assert_streams_preserve_oom_msg(
    streams: Vec<datafusion::physical_plan::SendableRecordBatchStream>,
    expected_msg: &str,
    label: &str,
) {
    use futures_util::TryStreamExt as _;

    for (idx, stream) in streams.into_iter().enumerate() {
        let err = stream
            .try_collect::<Vec<_>>()
            .await
            .expect_err("stream must fail with originating error");
        match err {
            DataFusionError::ResourcesExhausted(msg) => {
                assert_eq!(
                    msg, expected_msg,
                    "{label} {idx} must preserve originating message"
                );
            }
            other => panic!("{label} {idx} expected ResourcesExhausted, got: {other:?}"),
        }
    }
}

/// Verifies ingest-phase `ResourcesExhausted` is preserved across all unstarted sibling
/// partitions and leaves the memory pool at zero reserved bytes.
///
/// # Panics
///
/// Panics if ingest error propagation or pool cleanup fails.
async fn verify_ingest_failure_preserves_error_for_siblings(
    source: Arc<VortexSource>,
    context: &Arc<TaskContext>,
    pool: &Arc<dyn MemoryPool>,
) {
    use std::sync::Mutex;

    use super::IngestError;

    let ingest_fail_exec = build_abort_test_exec(source, None, 2);
    assert!(
        ingest_fail_exec
            .ingest
            .set(Mutex::new(Err(IngestError::ResourcesExhausted(
                "ingest budget exhausted".to_owned(),
            ))))
            .is_ok()
    );
    let ingest_streams: Vec<_> = (0..2)
        .map(|part| {
            ingest_fail_exec
                .execute(part, Arc::clone(context))
                .expect("execute")
        })
        .collect();
    assert_streams_preserve_oom_msg(ingest_streams, "ingest budget exhausted", "partition").await;
    assert_eq!(pool.reserved(), 0);
}
