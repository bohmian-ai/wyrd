//! End-to-end SQL edge/Q03/Q06, planner rejection matrix, and compressed
//! FastLanes scalar aggregate tests.
use super::*;

/// Returns `true` when `plan` or any descendant is a `FusedScalarAggregateExec`.
fn plan_contains_fused_scalar(plan: &Arc<dyn ExecutionPlan>) -> bool {
    if plan.name() == "FusedScalarAggregateExec" {
        return true;
    }
    plan.children()
        .iter()
        .any(|c| plan_contains_fused_scalar(c))
}

/// Fuses only the child subtree beneath DataFusion's `AggregateExec(Final)` so
/// the resulting plan executes `FusedScalarAggregateExec(Partial)` feeding
/// DataFusion's `AggregateExec(Final)`.
fn fuse_partial_under_final(plan: Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan> {
    use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
    use datafusion::physical_plan::execution_plan::{
        ChildrenPropertiesMode, ReplaceChildrenOptions,
    };

    if let Some(agg) = plan.downcast_ref::<AggregateExec>()
        && matches!(
            agg.mode(),
            AggregateMode::Final | AggregateMode::FinalPartitioned
        )
    {
        let fused_children: Vec<Arc<dyn ExecutionPlan>> = plan
            .children()
            .into_iter()
            .map(|child| fuse_vortex_plans(Arc::clone(child)))
            .collect();
        return plan
            .replace_children(
                fused_children,
                ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
            )
            .expect("rebuild Final over FusedScalar(Partial)");
    }
    let children = plan.children();
    if children.is_empty() {
        return plan;
    }
    let rewritten: Vec<Arc<dyn ExecutionPlan>> = children
        .into_iter()
        .map(|c| fuse_partial_under_final(Arc::clone(c)))
        .collect();
    plan.replace_children(
        rewritten,
        ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
    )
    .expect("rebuild outer wrapper over Final->Partial")
}

/// Asserts SQL-level edge scalar aggregation output (1 row, exact Arrow types,
/// `COUNT(*) == expected_count_star`, `COUNT(v) == 0`, and `NULL` for
/// `SUM`/`AVG`/`MIN`/`MAX`).
///
/// # Panics
///
/// Panics if batch count, row count, column types, counts, or nulls disagree.
fn assert_edge_scalar_result(tag: &str, batches: &[RecordBatch], expected_count_star: i64) {
    let expected_types = [
        DataType::Int64,
        DataType::Int64,
        DataType::Int64,
        DataType::Float64,
        DataType::Int64,
        DataType::Int64,
    ];
    assert_eq!(batches.len(), 1, "{tag}: 1 batch");
    let b = &batches[0];
    assert_eq!(b.num_rows(), 1, "{tag}: 1 row");
    for (col_idx, exp_dt) in expected_types.iter().enumerate() {
        assert_eq!(
            b.schema().field(col_idx).data_type(),
            exp_dt,
            "{tag} col {col_idx} DataType mismatch"
        );
    }
    assert_eq!(
        b.column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count_star")
            .value(0),
        expected_count_star,
        "{tag}: COUNT(*)"
    );
    assert_eq!(
        b.column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count_v")
            .value(0),
        0,
        "{tag}: COUNT(v) must be 0"
    );
    for col_idx in 2..6 {
        assert!(
            b.column(col_idx).is_null(0),
            "{tag}: col {col_idx} (SUM/AVG/MIN/MAX) must be NULL"
        );
    }
}

/// Executes an edge scalar query in single-stage `mode=Single` fused mode and
/// asserts plan admission, output semantics, and 0-byte pool settlement.
///
/// # Panics
///
/// Panics if `FusedScalarAggregateExec: mode=Single` is absent, output differs,
/// or reserved bytes remain after completion.
async fn run_edge_scalar_single_mode(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
    sql: &str,
    label: &str,
    expected_count_star: i64,
) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(1));
    let table = Arc::new(HotVortexFilesTable::new(schema, warehouse, tenant, files));
    ctx.register_table("t", table).expect("register table");
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(baseline);
    let plan_text = format!(
        "{}",
        datafusion::physical_plan::displayable(fused.as_ref()).indent(true)
    );
    assert!(
        plan_text.contains("FusedScalarAggregateExec: mode=Single"),
        "{label} (Single): expected FusedScalarAggregateExec: mode=Single in plan:\n{plan_text}"
    );
    let grant = ExecutionAttempt::new(tokio_util::sync::CancellationToken::new());
    bind_plan_attempt_context(
        fused.as_ref(),
        Some(grant.cancellation().clone()),
        Some(Arc::clone(&pool)),
    );
    let task_ctx = bind_test_attempt(
        SessionConfig::new().with_target_partitions(1),
        Arc::clone(&pool),
        grant,
    );
    let batches = collect(Arc::clone(&fused), task_ctx)
        .await
        .unwrap_or_else(|e| panic!("{label} (Single) failed: {e}"));
    assert_edge_scalar_result(&format!("{label} (Single)"), &batches, expected_count_star);
    assert_eq!(pool.reserved(), 0);
}

/// Executes an edge scalar query in two-stage `Partial -> Final` mode and
/// asserts plan admission, output semantics, and 0-byte pool settlement.
///
/// # Panics
///
/// Panics if `Final` over `FusedScalarAggregateExec(Partial)` is absent, output
/// differs, or reserved bytes remain after completion.
async fn run_edge_scalar_partial_final_mode(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
    sql: &str,
    label: &str,
    expected_count_star: i64,
) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
    let table = Arc::new(HotVortexFilesTable::new(schema, warehouse, tenant, files));
    ctx.register_table("t", table).expect("register table");
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let partial_to_final = fuse_partial_under_final(baseline);
    let plan_text = format!(
        "{}",
        datafusion::physical_plan::displayable(partial_to_final.as_ref()).indent(true)
    );
    assert!(
        plan_text.contains("AggregateExec: mode=Final")
            && plan_text.contains("FusedScalarAggregateExec: mode=Partial"),
        "{label} (Partial->Final): expected Final over FusedScalarAggregateExec(Partial):\n{plan_text}"
    );
    let grant = ExecutionAttempt::new(tokio_util::sync::CancellationToken::new());
    bind_plan_attempt_context(
        partial_to_final.as_ref(),
        Some(grant.cancellation().clone()),
        Some(Arc::clone(&pool)),
    );
    let task_ctx = bind_test_attempt(
        SessionConfig::new().with_target_partitions(4),
        Arc::clone(&pool),
        grant,
    );
    let batches = collect(Arc::clone(&partial_to_final), task_ctx)
        .await
        .unwrap_or_else(|e| panic!("{label} (Partial->Final) failed: {e}"));
    assert_edge_scalar_result(
        &format!("{label} (Partial->Final)"),
        &batches,
        expected_count_star,
    );
    assert_eq!(pool.reserved(), 0);
}

/// Verifies SQL-level empty relation, all-filtered relation, and all-null
/// column scalar aggregation across both `Single` and `Partial -> Final`
/// execution modes: exactly 1 output row, `COUNT = 0`, nullable
/// `SUM`/`AVG`/`MIN`/`MAX`, and exact Arrow output types matching DataFusion.
///
/// # Panics
///
/// Panics if `FusedScalarAggregateExec` is not admitted or if any output row
/// count, nullability, value, or Arrow type diverges from SQL semantics.
pub(super) async fn run_sql_empty_all_filtered_and_all_null_scalar_single_and_partial_final() {
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("v", DataType::Int64, true),
    ]));

    let write_file = |rel: &str, vals: Vec<Option<i64>>| {
        let ts: Vec<i64> = (0..vals.len())
            .map(|i| 1_700_000_000_000_000 + i64::try_from(i).expect("index fits i64"))
            .collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
                Arc::new(Int64Array::from(vals)),
            ],
        )
        .expect("build batch");
        write_vortex_batch(&batch, tenant, rel, true)
    };

    let rel_vals = "tenant/scalar_edge_vals.vortex";
    let raw_vals = write_file(rel_vals, vec![Some(10), Some(20), Some(30)]);
    let rel_nulls = "tenant/scalar_edge_nulls.vortex";
    let raw_nulls = write_file(rel_nulls, vec![None, None, None, None]);
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel_vals), raw_vals.clone().into())
        .await
        .expect("put vals");
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel_nulls), raw_nulls.clone().into())
        .await
        .expect("put nulls");

    let cases = [
        (
            "empty_relation",
            vec![],
            "SELECT COUNT(*), COUNT(v), SUM(v), AVG(v), MIN(v), MAX(v) FROM t",
            0,
        ),
        (
            "all_filtered",
            vec![(rel_vals.to_owned(), raw_vals.len())],
            "SELECT COUNT(*), COUNT(v), SUM(v), AVG(v), MIN(v), MAX(v) FROM t WHERE v > 1000",
            0,
        ),
        (
            "all_null_column",
            vec![(rel_nulls.to_owned(), raw_nulls.len())],
            "SELECT COUNT(*), COUNT(v), SUM(v), AVG(v), MIN(v), MAX(v) FROM t",
            4,
        ),
    ];

    for (label, files, sql, expected_count_star) in cases {
        run_edge_scalar_single_mode(
            Arc::clone(&fixture.warehouse),
            tenant,
            Arc::clone(&schema),
            files.clone(),
            sql,
            label,
            expected_count_star,
        )
        .await;
        run_edge_scalar_partial_final_mode(
            Arc::clone(&fixture.warehouse),
            tenant,
            Arc::clone(&schema),
            files,
            sql,
            label,
            expected_count_star,
        )
        .await;
    }
}

/// Writes the real two-layer Vortex file carrying `UInt64` values above
/// `i64::MAX` and `Date32` values for Q03/Q06 scalar verification, returning
/// `(schema, files, user_ids)`.
///
/// # Panics
///
/// Panics if batch construction, writing, or upload fails.
async fn prepare_q03_q06_scalar_file(
    fixture: &RealFileFixture,
    tenant: DataTenantId,
) -> (SchemaRef, Vec<(String, usize)>, Vec<u64>) {
    use arrow::array::{Date32Array, UInt64Array};

    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("user_id", DataType::UInt64, false),
        Field::new("event_date", DataType::Date32, false),
    ]));

    let base_u64 = (i64::MAX as u64) + 1_000_000;
    let user_ids = vec![base_u64, base_u64 + 100, base_u64 + 200, base_u64 + 300];
    let dates = vec![15_900_i32, 15_887, 15_917, 15_895];
    let ts: Vec<i64> = (0..user_ids.len())
        .map(|i| 1_700_000_000_000_000 + i64::try_from(i).expect("index fits i64"))
        .collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(UInt64Array::from(user_ids.clone())),
            Arc::new(Date32Array::from(dates)),
        ],
    )
    .expect("build q03/q06 batch");

    let bytes = write_vortex_batch(&batch, tenant, "q03-q06-scalar", true);
    let rel = "tenant/q03_q06_scalar.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel), bytes.clone().into())
        .await
        .expect("put file");
    (schema, vec![(rel.to_owned(), bytes.len())], user_ids)
}

/// Verifies Q03-shaped global `AVG(user_id)` over `UInt64` values strictly
/// above `i64::MAX` through `FusedScalarAggregateExec`.
///
/// # Panics
///
/// Panics if scalar fusion is skipped, unsigned precision fails, or pool leaks.
async fn assert_q03_uint64_avg(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
    user_ids: &[u64],
) {
    let pool_q03: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let (fused_q03, q03_batches) = execute_fused_scalar_with_pool(
        warehouse,
        tenant,
        schema,
        files,
        "SELECT AVG(user_id) FROM t",
        Arc::clone(&pool_q03),
        2,
    )
    .await
    .expect("q03 avg");
    assert!(
        plan_contains_fused_scalar(&fused_q03),
        "Q03 UInt64 AVG must fuse into FusedScalarAggregateExec"
    );
    let expected_avg = user_ids.iter().map(|&v| v as f64).sum::<f64>() / (user_ids.len() as f64);
    let actual_avg = q03_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("avg float64")
        .value(0);
    assert!(
        actual_avg > i64::MAX as f64,
        "UInt64 AVG must stay unsigned above i64::MAX, got {actual_avg}"
    );
    assert!(
        (actual_avg - expected_avg).abs() <= 1.0,
        "expected {expected_avg}, got {actual_avg}"
    );
    assert_eq!(pool_q03.reserved(), 0);
}

/// Verifies Q06-shaped scalar `MIN(event_date), MAX(event_date)` over `Date32`
/// through `FusedScalarAggregateExec`.
///
/// # Panics
///
fn find_fused_scalar_node(plan: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
    if (plan.as_ref() as &dyn std::any::Any).is::<crate::fused::FusedScalarAggregateExec>() {
        return Some(Arc::clone(plan));
    }
    plan.children().into_iter().find_map(find_fused_scalar_node)
}

/// Panics if scalar fusion is skipped, types/values diverge, or pool leaks.
async fn assert_q06_date32_minmax(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
) {
    use arrow::array::Date32Array;

    let pool_q06: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let (fused_q06, q06_batches) = execute_fused_scalar_with_pool(
        Arc::clone(&warehouse),
        tenant,
        Arc::clone(&schema),
        files.clone(),
        "SELECT MIN(event_date), MAX(event_date) FROM t",
        Arc::clone(&pool_q06),
        2,
    )
    .await
    .expect("q06 date32 minmax");

    let fused_node = find_fused_scalar_node(&fused_q06)
        .expect("Q06 Date32 MIN/MAX must fuse into FusedScalarAggregateExec");
    let metrics = fused_node
        .metrics()
        .expect("FusedScalarAggregateExec must publish metrics");
    let segs = metrics
        .sum_by_name("segments_scanned")
        .expect("segments_scanned metric must be present")
        .as_usize();
    let rows = metrics
        .sum_by_name("input_rows")
        .expect("input_rows metric must be present")
        .as_usize();
    assert_eq!(
        (segs, rows),
        (0, 0),
        "Q06 Date32 MIN/MAX must answer from metadata with 0 scanned segments and 0 decoded rows; plan:\n{}\nmetrics: {metrics:?}",
        datafusion::physical_plan::displayable(fused_q06.as_ref()).indent(true)
    );
    assert_eq!(
        q06_batches[0].schema().field(0).data_type(),
        &DataType::Date32
    );
    assert_eq!(
        q06_batches[0].schema().field(1).data_type(),
        &DataType::Date32
    );
    assert_eq!(
        q06_batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Date32Array>()
            .expect("min date32")
            .value(0),
        15_887
    );
    assert_eq!(
        q06_batches[0]
            .column(1)
            .as_any()
            .downcast_ref::<Date32Array>()
            .expect("max date32")
            .value(0),
        15_917
    );
    assert_eq!(pool_q06.reserved(), 0);

    // Filtered MIN/MAX with a real WHERE predicate must NOT strip the predicate
    // and must return exact filtered extrema (`>= 2013-07-10` => 15_900..=15_917).
    let pool_filtered: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let (fused_filtered, filtered_batches) = execute_fused_scalar_with_pool(
        warehouse,
        tenant,
        Arc::clone(&schema),
        files,
        "SELECT MIN(event_date), MAX(event_date) FROM t WHERE event_date >= DATE '2013-07-10'",
        Arc::clone(&pool_filtered),
        2,
    )
    .await
    .expect("filtered q06 date32 minmax");
    assert!(
        find_fused_scalar_node(&fused_filtered).is_some(),
        "filtered Date32 MIN/MAX stays fused"
    );
    assert_eq!(
        filtered_batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Date32Array>()
            .expect("filtered min date32")
            .value(0),
        15_900
    );
    assert_eq!(
        filtered_batches[0]
            .column(1)
            .as_any()
            .downcast_ref::<Date32Array>()
            .expect("filtered max date32")
            .value(0),
        15_917
    );
    assert_eq!(pool_filtered.reserved(), 0);
    assert_dynamic_filter_producer_ownership(&schema);
}

/// Builds a partial `MIN(event_date)` aggregate over `VortexSource` with
/// optional initial predicate `pred`, optionally runs DataFusion's real
/// `FilterPushdown::new_post_optimization`, fuses via `fuse_vortex_plans`, and
/// returns the surviving predicate on `FusedScalarAggregateExec`.
fn fuse_scalar_min_with_pushdown(
    schema: &SchemaRef,
    col_date: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    pred: Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    run_pushdown: bool,
) -> Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>> {
    use datafusion::config::ConfigOptions;
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder, FileSource};
    use datafusion::datasource::source::DataSourceExec;
    use datafusion::physical_expr::aggregate::AggregateExprBuilder;
    use datafusion::physical_optimizer::PhysicalOptimizerRule;
    use datafusion::physical_optimizer::filter_pushdown::FilterPushdown;
    use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode, PhysicalGroupBy};
    use vortex_datafusion::{VortexSource, VortexTableOptions};

    let mut table_opts = VortexTableOptions::default();
    table_opts.scan_v2 = true;
    let base_vs = VortexSource::new(Arc::clone(schema).into(), oracle_vortex_session())
        .with_options(table_opts);
    let vs: Arc<dyn FileSource> = if let Some(p) = pred {
        let updated =
            FileSource::try_pushdown_filters(&base_vs, vec![p], &ConfigOptions::default())
                .expect("pushdown")
                .updated_node
                .expect("updated source");
        assert!(
            updated
                .downcast_ref::<VortexSource>()
                .expect("VortexSource")
                .predicate()
                .is_some(),
            "test predicate must be pushed into scan_v2 VortexSource before fusion"
        );
        updated
    } else {
        Arc::new(base_vs)
    };
    let scan = DataSourceExec::from_data_source(
        FileScanConfigBuilder::new(ObjectStoreUrl::parse("memory://df-own").expect("url"), vs)
            .with_file_groups(vec![FileGroup::new(vec![PartitionedFile::new(
                "f.vortex", 4096,
            )])])
            .build(),
    );
    let min_expr = Arc::new(
        AggregateExprBuilder::new(
            datafusion::functions_aggregate::min_max::min_udaf(),
            vec![Arc::clone(col_date)],
        )
        .schema(Arc::clone(schema))
        .alias("min_d")
        .build()
        .expect("min expr"),
    );
    let agg: Arc<dyn ExecutionPlan> = Arc::new(
        AggregateExec::try_new(
            AggregateMode::Partial,
            PhysicalGroupBy::new_single(vec![]),
            vec![min_expr],
            vec![None],
            scan,
            Arc::clone(schema),
        )
        .expect("agg"),
    );
    let plan = if run_pushdown {
        let mut opts = ConfigOptions::default();
        opts.optimizer.enable_aggregate_dynamic_filter_pushdown = true;
        let pushed = FilterPushdown::new_post_optimization()
            .optimize(agg, &opts)
            .expect("filter pushdown");
        assert!(
            !pushed.dynamic_expressions_produced().is_empty(),
            "DataFusion post-optimization FilterPushdown must attach an owned AggregateExec dynamic filter"
        );
        let child_fsc = pushed.children()[0]
            .downcast_ref::<DataSourceExec>()
            .expect("DataSourceExec child")
            .data_source()
            .downcast_ref::<datafusion::datasource::physical_plan::FileScanConfig>()
            .expect("FileScanConfig");
        assert!(
            child_fsc
                .file_source()
                .downcast_ref::<VortexSource>()
                .expect("VortexSource")
                .predicate()
                .is_some(),
            "DataFusion FilterPushdown must push owned AggregateExec dynamic filter into VortexSource"
        );
        pushed
    } else {
        agg
    };
    let fused = fuse_vortex_plans(plan);
    let fused_node = find_fused_scalar_node(&fused).expect("fused scalar");
    let exec = fused_node
        .downcast_ref::<super::super::aggregate_exec::FusedScalarAggregateExec>()
        .expect("FusedScalarAggregateExec");
    exec.vortex_source_predicate().cloned()
}

/// Verifies producer-identity dynamic filter stripping in scalar aggregate
/// fusion through DataFusion's real `FilterPushdown::new_post_optimization`:
/// owned dynamic filters are stripped, while unrelated same-column, empty-children,
/// and `WHERE` conjuncts survive both alone and in mixed conjunctions.
fn assert_dynamic_filter_producer_ownership(schema: &SchemaRef) {
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::PhysicalExpr;
    use datafusion::physical_expr::expressions::{
        BinaryExpr, Column, DynamicFilterPhysicalExpr, Literal, lit,
    };
    use datafusion::scalar::ScalarValue;

    let date_idx = schema.index_of("event_date").expect("event_date index");
    let col_date: Arc<dyn PhysicalExpr> = Arc::new(Column::new("event_date", date_idx));

    // 1. Owned AggregateExec dynamic filter alone -> stripped completely.
    assert!(
        fuse_scalar_min_with_pushdown(schema, &col_date, None, true).is_none(),
        "AggregateExec-owned DynamicFilterPhysicalExpr must be stripped"
    );

    // 2. Unrelated same-column DynamicFilterPhysicalExpr alone -> preserved.
    let unrelated_same_col = Arc::new(DynamicFilterPhysicalExpr::new(
        vec![Arc::clone(&col_date)],
        lit(true),
    ));
    let kept_alone = fuse_scalar_min_with_pushdown(
        schema,
        &col_date,
        Some(Arc::clone(&unrelated_same_col) as Arc<dyn PhysicalExpr>),
        false,
    )
    .expect("unrelated same-column DynamicFilterPhysicalExpr must NOT be stripped");
    assert_eq!(
        kept_alone.expression_id(),
        unrelated_same_col.expression_id()
    );

    // 3. Unrelated empty-children DynamicFilterPhysicalExpr alone -> preserved.
    let unrelated_empty = Arc::new(DynamicFilterPhysicalExpr::new(vec![], lit(true)));
    let kept_empty = fuse_scalar_min_with_pushdown(
        schema,
        &col_date,
        Some(Arc::clone(&unrelated_empty) as Arc<dyn PhysicalExpr>),
        false,
    )
    .expect("unrelated empty-children DynamicFilterPhysicalExpr must NOT be stripped");
    assert_eq!(kept_empty.expression_id(), unrelated_empty.expression_id());

    // 4. Mixed conjunction (`unrelated_same_col AND owned_df`) -> strips ONLY owned_df.
    let kept_mixed_dyn = fuse_scalar_min_with_pushdown(
        schema,
        &col_date,
        Some(Arc::clone(&unrelated_same_col) as Arc<dyn PhysicalExpr>),
        true,
    )
    .expect("unrelated conjunct in mixed dynamic conjunction must survive");
    assert_eq!(
        kept_mixed_dyn.expression_id(),
        unrelated_same_col.expression_id()
    );

    // 5. Mixed conjunction (`real_where AND owned_df`) -> strips ONLY owned_df.
    let real_where: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::clone(&col_date),
        Operator::GtEq,
        Arc::new(Literal::new(ScalarValue::Date32(Some(15_900)))),
    ));
    let kept_where =
        fuse_scalar_min_with_pushdown(schema, &col_date, Some(Arc::clone(&real_where)), true)
            .expect("real WHERE conjunct in mixed conjunction must survive");
    assert_eq!(format!("{kept_where}"), format!("{real_where}"));
}

/// Verifies Q03-shaped global `UInt64` `AVG` with values strictly above
/// `i64::MAX` and Q06-shaped scalar `Date32` `MIN`/`MAX` through real Vortex
/// files and `FusedScalarAggregateExec`.
///
/// # Panics
///
/// Panics if `FusedScalarAggregateExec` is not admitted or if `UInt64` `AVG`
/// or `Date32` `MIN`/`MAX` values/types diverge from exact expected answers.
pub(super) async fn run_sql_q03_uint64_avg_above_i64_max_and_q06_date32_minmax() {
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let (schema, files, user_ids) = prepare_q03_q06_scalar_file(&fixture, tenant).await;

    assert_q03_uint64_avg(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&schema),
        files.clone(),
        &user_ids,
    )
    .await;
    assert_q06_date32_minmax(Arc::clone(&fixture.warehouse), tenant, schema, files).await;
}

/// Custom UDAF named `"sum"` used to verify that scalar fusion rejects
/// same-name custom aggregates instead of matching by string name.
#[derive(Debug, PartialEq, Eq, Hash)]
struct FakeSumUdaf {
    /// Function signature accepting a single `Int64`.
    sig: datafusion::logical_expr::Signature,
}

/// Dummy accumulator paired with [`FakeSumUdaf`].
#[derive(Debug)]
struct FakeSumAcc;

impl datafusion::logical_expr::Accumulator for FakeSumAcc {
    /// No-op batch update for the dummy custom UDAF.
    ///
    /// # Errors
    ///
    /// Never returns an error.
    fn update_batch(&mut self, _values: &[arrow::array::ArrayRef]) -> DataFusionResult<()> {
        Ok(())
    }

    /// Returns a constant sentinel `999` distinct from built-in `SUM`.
    ///
    /// # Errors
    ///
    /// Never returns an error.
    fn evaluate(&mut self) -> DataFusionResult<datafusion::scalar::ScalarValue> {
        Ok(datafusion::scalar::ScalarValue::Int64(Some(999)))
    }

    /// Returns the in-memory size of this dummy accumulator.
    fn size(&self) -> usize {
        size_of::<Self>()
    }

    /// Returns the single-column sentinel state vector.
    ///
    /// # Errors
    ///
    /// Never returns an error.
    fn state(&mut self) -> DataFusionResult<Vec<datafusion::scalar::ScalarValue>> {
        Ok(vec![datafusion::scalar::ScalarValue::Int64(Some(999))])
    }

    /// No-op state merge for the dummy custom UDAF.
    ///
    /// # Errors
    ///
    /// Never returns an error.
    fn merge_batch(&mut self, _states: &[arrow::array::ArrayRef]) -> DataFusionResult<()> {
        Ok(())
    }
}

impl datafusion::logical_expr::AggregateUDFImpl for FakeSumUdaf {
    /// Returns `"sum"` to collide with the built-in `SUM` function name.
    fn name(&self) -> &'static str {
        "sum"
    }

    /// Returns the single-`Int64` signature.
    fn signature(&self) -> &datafusion::logical_expr::Signature {
        &self.sig
    }

    /// Returns `DataType::Int64` matching built-in `SUM(Int64)`.
    ///
    /// # Errors
    ///
    /// Never returns an error.
    fn return_type(&self, _arg_types: &[DataType]) -> DataFusionResult<DataType> {
        Ok(DataType::Int64)
    }

    /// Constructs a boxed [`FakeSumAcc`] instance.
    ///
    /// # Errors
    ///
    /// Never returns an error.
    fn accumulator(
        &self,
        _acc_args: datafusion::logical_expr::function::AccumulatorArgs<'_>,
    ) -> DataFusionResult<Box<dyn datafusion::logical_expr::Accumulator>> {
        Ok(Box::new(FakeSumAcc))
    }
}

/// Builds a synthetic single-file `DataSourceExec` over `VortexSource` with an
/// optional scan `limit` for planner-rejection unit tests.
///
/// # Panics
///
/// Panics if `url` is not a valid object-store URL.
fn build_dummy_vortex_scan(
    schema: &SchemaRef,
    url: &str,
    limit: Option<usize>,
) -> Arc<dyn ExecutionPlan> {
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::datasource::source::DataSourceExec;
    use vortex_datafusion::VortexSource;

    let vs = Arc::new(VortexSource::new(
        Arc::clone(schema).into(),
        oracle_vortex_session(),
    ));
    let mut builder = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse(url).expect("url"),
        vs as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![PartitionedFile::new(
        "f.vortex", 4096,
    )])]);
    if let Some(lim) = limit {
        builder = builder.with_limit(Some(lim));
    }
    DataSourceExec::from_data_source(builder.build())
}

/// Asserts that a limited `FileScanConfig` and a custom UDAF sharing the name
/// `"sum"` are both declined by `fuse_vortex_plans`.
///
/// # Panics
///
/// Panics if either physical plan fuses into `FusedScalarAggregateExec`.
fn assert_limited_and_fake_sum_rejected(schema: &SchemaRef) {
    use datafusion::logical_expr::{AggregateUDF, Signature, Volatility};
    use datafusion::physical_expr::aggregate::AggregateExprBuilder;
    use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode, PhysicalGroupBy};
    use datafusion::scalar::ScalarValue;

    let limited_scan = build_dummy_vortex_scan(schema, "memory://limit-reject", Some(10));
    let count_expr = Arc::new(
        AggregateExprBuilder::new(
            datafusion::functions_aggregate::count::count_udaf(),
            vec![Arc::new(
                datafusion::physical_expr::expressions::Literal::new(ScalarValue::Int64(Some(1))),
            )],
        )
        .schema(Arc::clone(schema))
        .alias("cnt")
        .build()
        .expect("count expr"),
    );
    let limited_agg: Arc<dyn ExecutionPlan> = Arc::new(
        AggregateExec::try_new(
            AggregateMode::Single,
            PhysicalGroupBy::new_single(vec![]),
            vec![count_expr],
            vec![None],
            limited_scan,
            Arc::clone(schema),
        )
        .expect("limited agg"),
    );
    assert!(
        !plan_contains_fused_scalar(&fuse_vortex_plans(limited_agg)),
        "FileScanConfig.limit.is_some() must NOT fuse into FusedScalarAggregateExec"
    );

    let unlimited_scan = build_dummy_vortex_scan(schema, "memory://udaf-reject", None);
    let fake_sum_udf = Arc::new(AggregateUDF::new_from_impl(FakeSumUdaf {
        sig: Signature::exact(vec![DataType::Int64], Volatility::Immutable),
    }));
    let fake_sum_expr = Arc::new(
        AggregateExprBuilder::new(
            fake_sum_udf,
            vec![Arc::new(
                datafusion::physical_expr::expressions::Column::new("v", 1),
            )],
        )
        .schema(Arc::clone(schema))
        .alias("fake_sum")
        .build()
        .expect("fake sum expr"),
    );
    let fake_sum_agg: Arc<dyn ExecutionPlan> = Arc::new(
        AggregateExec::try_new(
            AggregateMode::Single,
            PhysicalGroupBy::new_single(vec![]),
            vec![fake_sum_expr],
            vec![None],
            unlimited_scan,
            Arc::clone(schema),
        )
        .expect("fake sum agg"),
    );
    assert!(
        !plan_contains_fused_scalar(&fuse_vortex_plans(fake_sum_agg)),
        "custom UDAF named 'sum' must NOT fuse into FusedScalarAggregateExec"
    );
}

/// Asserts that an ordered aggregate (`FIRST_VALUE(v ORDER BY v)`) preserves
/// non-empty `order_bys` and is declined by `fuse_vortex_plans`.
///
/// # Panics
///
/// Panics if `order_bys` is stripped or the plan fuses into `FusedScalarAggregateExec`.
fn assert_ordered_first_value_rejected(schema: &SchemaRef) {
    use datafusion::physical_expr::aggregate::AggregateExprBuilder;
    use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode, PhysicalGroupBy};

    let ordered_scan = build_dummy_vortex_scan(schema, "memory://ordered-reject", None);
    let col_v: Arc<dyn datafusion::physical_expr::PhysicalExpr> =
        Arc::new(datafusion::physical_expr::expressions::Column::new("v", 1));
    let ordered_expr = Arc::new(
        AggregateExprBuilder::new(
            datafusion::functions_aggregate::first_last::first_value_udaf(),
            vec![Arc::clone(&col_v)],
        )
        .schema(Arc::clone(schema))
        .alias("ordered_first")
        .order_by(vec![datafusion::physical_expr::PhysicalSortExpr {
            expr: col_v,
            options: arrow::compute::SortOptions::default(),
        }])
        .build()
        .expect("ordered first_value expr"),
    );
    assert!(
        !ordered_expr.order_bys().is_empty(),
        "FIRST_VALUE(v ORDER BY v) must preserve non-empty order_bys to exercise the planner guard"
    );
    let ordered_agg: Arc<dyn ExecutionPlan> = Arc::new(
        AggregateExec::try_new(
            AggregateMode::Single,
            PhysicalGroupBy::new_single(vec![]),
            vec![ordered_expr],
            vec![None],
            ordered_scan,
            Arc::clone(schema),
        )
        .expect("ordered agg"),
    );
    assert!(
        !plan_contains_fused_scalar(&fuse_vortex_plans(ordered_agg)),
        "ordered aggregate FIRST_VALUE(v ORDER BY v) must NOT fuse into FusedScalarAggregateExec"
    );
}

/// Verifies that scalar fusion rejects:
/// 1. Limited physical scans (`FileScanConfig.limit.is_some()`).
/// 2. Aggregate `FILTER` clauses, ordered aggregates, `DISTINCT`, computed
///    expressions, unsupported result types (`Decimal128`), and custom UDAFs
///    that merely share a built-in name (`sum`).
///
/// # Panics
///
/// Panics if any rejected shape is erroneously fused into
/// `FusedScalarAggregateExec`.
pub(super) async fn run_scalar_planner_rejection_matrix_and_limited_scan_decline() {
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("v", DataType::Int64, true),
        Field::new("dec", DataType::Decimal128(10, 2), true),
    ]));

    assert_limited_and_fake_sum_rejected(&schema);
    assert_ordered_first_value_rejected(&schema);

    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let ctx = SessionContext::new();
    let table = Arc::new(HotVortexFilesTable::new(
        Arc::clone(&schema),
        Arc::clone(&fixture.warehouse),
        tenant,
        vec![],
    ));
    ctx.register_table("t", table).expect("register table");

    let rejected_queries = [
        (
            "aggregate_filter",
            "SELECT COUNT(*) FILTER (WHERE v > 0) FROM t",
        ),
        ("distinct_sum", "SELECT SUM(DISTINCT v) FROM t"),
        ("computed_expression", "SELECT SUM(v * v) FROM t"),
        ("unsupported_decimal_type", "SELECT SUM(dec) FROM t"),
    ];
    for (label, sql) in rejected_queries {
        let df = ctx.sql(sql).await.expect("sql");
        let baseline = df.create_physical_plan().await.expect("physical plan");
        let fused = fuse_vortex_plans(baseline);
        assert!(
            !plan_contains_fused_scalar(&fused),
            "rejected scalar query '{label}' ({sql}) must NOT fuse into FusedScalarAggregateExec"
        );
    }
}

/// Builds genuinely compressed `BitPacked`, `FoR` (over `BitPacked`), and `RLE`
/// Vortex arrays wrapped in a nullable `StructArray` with ancestor validity.
///
/// # Panics
///
/// Panics if compression fails or any array is not genuinely FastLanes-compressed.
fn build_compressed_fastlanes_cases(
    n: usize,
    anc_bools: &[bool],
    ctx: &mut vortex::array::ExecutionCtx,
) -> Vec<(&'static str, VortexArrayRef, Vec<Option<i64>>)> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{BoolArray, PrimitiveArray, StructArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;
    use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;
    use vortex::encodings::fastlanes::{FoR, RLE};
    use vortex::scalar::Scalar;

    let make_struct = |col: VortexArrayRef| -> VortexArrayRef {
        let anc_validity =
            Validity::Array(BoolArray::from_iter(anc_bools.iter().copied()).into_array());
        StructArray::try_new(FieldNames::from(["val"]), vec![col], n, anc_validity)
            .expect("build struct array")
            .into_array()
    };

    let bp_vals: Vec<Option<i64>> = (0..n)
        .map(|i| (!i.is_multiple_of(7)).then_some(i64::try_from((i * 13) % 512).expect("fits")))
        .collect();
    let bp_prim = PrimitiveArray::from_option_iter(bp_vals.iter().copied());
    let bp_arr = bitpack_encode(&bp_prim, 9, None, ctx)
        .expect("bitpack encode")
        .into_array();
    assert!(
        matches!(
            bp_arr.encoding_id().as_ref(),
            "fastlanes.bitpacked" | "fastlanes.bitpacked.v2"
        ),
        "expected compressed fastlanes.bitpacked, got {}",
        bp_arr.encoding_id()
    );

    let for_base = 1_000_000_000_i64;
    let for_offsets: Vec<Option<i64>> = (0..n)
        .map(|i| (!i.is_multiple_of(9)).then_some(i64::try_from((i * 7) % 256).expect("fits")))
        .collect();
    let for_vals: Vec<Option<i64>> = for_offsets
        .iter()
        .map(|opt| opt.map(|d| for_base + d))
        .collect();
    let for_bp_child = bitpack_encode(
        &PrimitiveArray::from_option_iter(for_offsets.iter().copied()),
        8,
        None,
        ctx,
    )
    .expect("bitpack child for FoR")
    .into_array();
    let for_arr = FoR::try_new(for_bp_child, Scalar::from(for_base))
        .expect("build FoR array")
        .into_array();
    assert!(
        matches!(
            for_arr.encoding_id().as_ref(),
            "fastlanes.for" | "fastlanes.for.v2"
        ),
        "expected compressed fastlanes.for, got {}",
        for_arr.encoding_id()
    );

    let rle_vals: Vec<Option<i64>> = (0..n)
        .map(|i| {
            let run = i / 16;
            (!run.is_multiple_of(6))
                .then_some(i64::try_from(run % 37).expect("fits i64") * 10 - 150)
        })
        .collect();
    let rle_prim = PrimitiveArray::from_option_iter(rle_vals.iter().copied());
    let rle_arr = RLE::encode(rle_prim.as_view(), ctx)
        .expect("rle encode")
        .into_array();
    assert!(
        matches!(
            rle_arr.encoding_id().as_ref(),
            "fastlanes.rle" | "fastlanes.rle.v2"
        ),
        "expected compressed fastlanes.rle, got {}",
        rle_arr.encoding_id()
    );

    vec![
        ("fastlanes.bitpacked", make_struct(bp_arr), bp_vals),
        ("fastlanes.for", make_struct(for_arr), for_vals),
        ("fastlanes.rle", make_struct(rle_arr), rle_vals),
    ]
}

/// Builds the full `COUNT(*)/COUNT/SUM/AVG/MIN/MAX` [`super::super::spec::FusedScalarSpec`]
/// used to drive compressed FastLanes batches through `consume_scan_batch`.
///
/// # Panics
///
/// Panics if the synthetic `memory://fastlanes-parity` URL fails to parse.
fn build_fastlanes_scalar_spec() -> (
    Vec<super::super::spec::ScalarAggKind>,
    super::super::spec::FusedScalarSpec,
) {
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::FileScanConfigBuilder;
    use vortex_datafusion::VortexSource;

    use super::super::spec::{AggregateOutputMode, FusedScalarSpec, ScalarAggKind};

    let table_schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Int64, true)]));
    let vortex_source = Arc::new(VortexSource::new(
        Arc::clone(&table_schema).into(),
        oracle_vortex_session(),
    ));
    let file_scan_config = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://fastlanes-parity").expect("url"),
        Arc::clone(&vortex_source) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .build();
    let aggs = vec![
        ScalarAggKind::CountStar,
        ScalarAggKind::Count {
            col_idx: 0,
            input_type: DataType::Int64,
        },
        ScalarAggKind::Sum {
            col_idx: 0,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: true,
        },
        ScalarAggKind::Avg {
            col_idx: 0,
            input_type: DataType::Int64,
            input_nullable: true,
        },
        ScalarAggKind::Min {
            col_idx: 0,
            data_type: DataType::Int64,
            input_nullable: true,
        },
        ScalarAggKind::Max {
            col_idx: 0,
            data_type: DataType::Int64,
            input_nullable: true,
        },
    ];
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("count_star", DataType::Int64, false),
        Field::new("cnt", DataType::Int64, false),
        Field::new("sum_v", DataType::Int64, true),
        Field::new("avg_v", DataType::Float64, true),
        Field::new("min_v", DataType::Int64, true),
        Field::new("max_v", DataType::Int64, true),
    ]));
    let spec = FusedScalarSpec {
        vortex_source,
        file_scan_config,
        needed_scan_cols: vec![0],
        col_to_aggs: vec![vec![1, 2, 3, 4, 5]],
        aggs: aggs.clone(),
        output_schema,
        output_mode: AggregateOutputMode::Single,
        has_filter: false,
    };
    (aggs, spec)
}

/// Asserts exact `COUNT(*)/COUNT/SUM/AVG/MIN/MAX` state parity on `acc`
/// against conjoined `anc_bools` and per-row `vals`.
///
/// # Panics
///
/// Panics if any accumulator state disagrees with the reference calculation.
fn assert_fastlanes_acc_parity(
    acc: &super::super::aggregate::ScalarAggAccumulator,
    anc_bools: &[bool],
    vals: &[Option<i64>],
) {
    use super::super::aggregate::ScalarAggState;

    let n = anc_bools.len();
    let mut exp_cnt = 0_i64;
    let mut exp_sum = 0_i64;
    let mut exp_min = i64::MAX;
    let mut exp_max = i64::MIN;
    for (i, &anc_ok) in anc_bools.iter().enumerate() {
        if anc_ok && let Some(v) = vals[i] {
            exp_cnt += 1;
            exp_sum += v;
            exp_min = exp_min.min(v);
            exp_max = exp_max.max(v);
        }
    }
    assert!(
        matches!(acc.states()[0], ScalarAggState::Count(c) if c == i64::try_from(n).expect("fits i64"))
    );
    assert!(matches!(acc.states()[1], ScalarAggState::Count(c) if c == exp_cnt));
    assert!(matches!(
        acc.states()[2],
        ScalarAggState::SumI64 { sum, has_value: true } if sum == exp_sum
    ));
    assert!(matches!(
        acc.states()[3],
        ScalarAggState::Avg { sum, count }
            if count == u64::try_from(exp_cnt).expect("non-neg")
                && (sum - (exp_sum as f64)).abs() <= 1e-6 * (exp_sum as f64).abs().max(1.0)
    ));
    assert!(matches!(
        acc.states()[4],
        ScalarAggState::MinI64 { value, has_value: true } if value == exp_min
    ));
    assert!(matches!(
        acc.states()[5],
        ScalarAggState::MaxI64 { value, has_value: true } if value == exp_max
    ));
}

/// Runs Pass 1 over all compressed FastLanes encodings to warm scratch and
/// verify exact tile counts, zero generic fallbacks, identical scratch pointer
/// reuse, and exact aggregate parity.
///
/// # Panics
///
/// Panics if consumption fails, tiles/fallbacks disagree, scratch reallocates,
/// or aggregate parity fails.
fn run_fastlanes_warmup_pass(
    cases: &[(&'static str, VortexArrayRef, Vec<Option<i64>>)],
    anc_bools: &[bool],
    spec: &super::super::spec::FusedScalarSpec,
    aggs: &[super::super::spec::ScalarAggKind],
    scratch: &mut super::super::scan::TypedTileScratch,
    reservation: &mut super::super::memory::FusedReservation,
    ctx: &mut vortex::array::ExecutionCtx,
) -> Option<usize> {
    use datafusion::physical_plan::metrics::Count;
    use vortex::encodings::fastlanes::FL_CHUNK_SIZE;
    use vortex_datafusion::VortexScanBatch;

    use super::super::aggregate::ScalarAggAccumulator;
    use super::super::scan::{ScalarScanBatchCtx, WorkDiagnosticCounts, consume_scan_batch};

    let expected_tiles = anc_bools.len().div_ceil(FL_CHUNK_SIZE);
    let mut scratch_ptr: Option<usize> = None;
    for (label, batch_arr, vals) in cases {
        let mut acc = ScalarAggAccumulator::new(aggs);
        let diag = WorkDiagnosticCounts {
            prepared_tiles_consumed: Count::new(),
            generic_decode_spans: Count::new(),
        };
        let mut scan_ctx = ScalarScanBatchCtx {
            acc: &mut acc,
            scratch,
            reservation,
            ctx,
            cancel: None,
            work_diag: Some(&diag),
        };
        consume_scan_batch(
            VortexScanBatch::Vortex(batch_arr.clone()),
            spec,
            &mut scan_ctx,
        )
        .unwrap_or_else(|e| panic!("{label}: consume_scan_batch failed: {e}"));

        assert_eq!(
            diag.prepared_tiles_consumed.value(),
            expected_tiles,
            "{label}: expected {expected_tiles} prepared tiles"
        );
        assert_eq!(
            diag.generic_decode_spans.value(),
            0,
            "{label}: compressed fastlanes encoding must NOT fall back to generic Arrow decode"
        );

        let cur_ptr = scratch
            .i64_scratch_ptr()
            .expect("compressed i64 span must materialize i64 scratch once");
        if let Some(prev) = scratch_ptr {
            assert_eq!(
                cur_ptr, prev,
                "{label}: PrimitiveTileScratch<i64> must be reused without reallocation"
            );
        } else {
            scratch_ptr = Some(cur_ptr);
        }
        assert_fastlanes_acc_parity(&acc, anc_bools, vals);
    }
    scratch_ptr
}

/// Runs Pass 2 over all compressed FastLanes encodings and asserts zero
/// steady-state tile-loop heap allocations, zero generic fallbacks, and
/// identical `PrimitiveTileScratch<i64>` pointer reuse.
///
/// # Panics
///
/// Panics if any steady-state heap allocation occurs or scratch reallocates.
fn assert_fastlanes_zero_alloc_pass(
    cases: &[(&'static str, VortexArrayRef, Vec<Option<i64>>)],
    spec: &super::super::spec::FusedScalarSpec,
    aggs: &[super::super::spec::ScalarAggKind],
    scratch: &mut super::super::scan::TypedTileScratch,
    reservation: &mut super::super::memory::FusedReservation,
    ctx: &mut vortex::array::ExecutionCtx,
    scratch_ptr: Option<usize>,
) {
    use datafusion::physical_plan::metrics::Count;
    use vortex::encodings::fastlanes::FL_CHUNK_SIZE;
    use vortex_datafusion::VortexScanBatch;

    use super::super::aggregate::ScalarAggAccumulator;
    use super::super::scan::{ScalarScanBatchCtx, WorkDiagnosticCounts, consume_scan_batch};

    let expected_tiles = cases[0].2.len().div_ceil(FL_CHUNK_SIZE);
    for (label, batch_arr, _) in cases {
        let mut acc = ScalarAggAccumulator::new(aggs);
        let diag = WorkDiagnosticCounts {
            prepared_tiles_consumed: Count::new(),
            generic_decode_spans: Count::new(),
        };
        let mut scan_ctx = ScalarScanBatchCtx {
            acc: &mut acc,
            scratch,
            reservation,
            ctx,
            cancel: None,
            work_diag: Some(&diag),
        };
        let (res, observed_spans, tile_allocs) =
            super::super::scan::observe_tile_loop_allocations(|| {
                consume_scan_batch(
                    VortexScanBatch::Vortex(batch_arr.clone()),
                    spec,
                    &mut scan_ctx,
                )
            });
        res.unwrap_or_else(|e| panic!("{label} pass 2 failed: {e}"));
        assert_eq!(
            observed_spans, 1,
            "{label}: expected prepared tile-loop allocator observer to fire for the compressed span"
        );
        assert_eq!(
            tile_allocs, 0,
            "{label}: steady-state prepared tile consumption loop must perform zero heap allocations"
        );
        assert_eq!(diag.prepared_tiles_consumed.value(), expected_tiles);
        assert_eq!(diag.generic_decode_spans.value(), 0);
        assert_eq!(scratch.i64_scratch_ptr(), scratch_ptr);
    }
}

/// Verifies tight 4 KiB pool OOM pre-admission on compressed `BitPacked` input
/// refuses before allocating `PrimitiveTileScratch<i64>` and settles to `0`.
///
/// # Panics
///
/// Panics if pre-admission succeeds, allocates scratch, or retains bytes.
fn assert_fastlanes_tight_pool_oom(
    batch_arr: &VortexArrayRef,
    spec: &super::super::spec::FusedScalarSpec,
    aggs: &[super::super::spec::ScalarAggKind],
    ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex_datafusion::VortexScanBatch;

    use super::super::aggregate::ScalarAggAccumulator;
    use super::super::memory::FusedReservation;
    use super::super::scan::{ScalarScanBatchCtx, TypedTileScratch, consume_scan_batch};

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
    let mut tight_res = FusedReservation::new("compressed-fastlanes-oom", &tight_pool);
    let mut tight_acc = ScalarAggAccumulator::new(aggs);
    let mut tight_scratch = TypedTileScratch::default();
    let mut tight_ctx = ScalarScanBatchCtx {
        acc: &mut tight_acc,
        scratch: &mut tight_scratch,
        reservation: &mut tight_res,
        ctx,
        cancel: None,
        work_diag: None,
    };
    let err = consume_scan_batch(
        VortexScanBatch::Vortex(batch_arr.clone()),
        spec,
        &mut tight_ctx,
    )
    .expect_err("tight 4 KiB pool must refuse compressed i64 PrimitiveTileScratch pre-admission");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    assert!(
        tight_scratch.i64_scratch_ptr().is_none(),
        "tight pool refusal must happen BEFORE allocating PrimitiveTileScratch<i64>"
    );
    drop(tight_res);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Non-cheatable compressed FastLanes test driving real `BitPacked`, `FoR`
/// (over `BitPacked`), and `RLE` Vortex encodings directly through
/// [`super::super::scan::consume_scan_batch`].
///
/// Verifies for every encoding:
/// 1. The column array is genuinely compressed (`fastlanes.bitpacked*`,
///    `fastlanes.for`, `fastlanes.rle` — never uncompressed `vortex.primitive`).
/// 2. Exact scalar aggregate parity (`COUNT(*)`, `COUNT(val)`, `SUM(val)`,
///    `AVG(val)`, `MIN(val)`, `MAX(val)`) under conjoined array nulls and
///    ancestor `StructArray` nulls.
/// 3. Exact prepared tile count (`ceil(rows / 1024)`) with
///    `generic_decode_spans == 0` (zero generic Arrow fallbacks).
/// 4. Zero per-tile heap reallocations: [`super::super::scan::TypedTileScratch`]
///    allocates its `PrimitiveTileScratch<i64>` once and reuses the identical
///    heap buffer across all tiles and encodings, with zero additional
///    [`PeakTrackingPool`] growth or shrink calls on repeated multi-tile passes.
/// 5. Tight-pool OOM pre-admission rejects compressed preparation cleanly with
///    [`DataFusionError::ResourcesExhausted`] and settles to `0`.
///
/// # Panics
///
/// Panics if any encoding is not compressed, any aggregate disagrees with the
/// reference calculation, generic fallback fires, scratch reallocates, or pool
/// accounting violates invariants.
pub(super) fn run_consume_scan_batch_compressed_fastlanes_parity_and_zero_per_tile_allocs() {
    use vortex::array::VortexSessionExecute as _;
    use vortex::encodings::fastlanes::FL_CHUNK_SIZE;

    use super::super::memory::FusedReservation;
    use super::super::scan::TypedTileScratch;
    use super::super::test_support::PeakTrackingPool;

    let vx_session = oracle_vortex_session();
    let mut ctx = vx_session.create_execution_ctx();

    let n = 4_500_usize;
    assert_eq!(n.div_ceil(FL_CHUNK_SIZE), 5);
    let anc_bools: Vec<bool> = (0..n).map(|i| !i.is_multiple_of(11)).collect();
    let cases = build_compressed_fastlanes_cases(n, &anc_bools, &mut ctx);
    let (aggs, spec) = build_fastlanes_scalar_spec();

    let inner_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let pool = Arc::new(PeakTrackingPool::new(inner_pool));
    let pool_dyn: Arc<dyn MemoryPool> = pool.clone();
    let mut reservation = FusedReservation::new("compressed-fastlanes-test", &pool_dyn);
    let mut scratch = TypedTileScratch::default();
    assert!(
        scratch.i64_scratch_ptr().is_none(),
        "tile scratch must start unallocated"
    );

    let scratch_ptr = run_fastlanes_warmup_pass(
        &cases,
        &anc_bools,
        &spec,
        &aggs,
        &mut scratch,
        &mut reservation,
        &mut ctx,
    );

    let grows_after_warmup = pool.grow_calls();
    assert_eq!(pool.shrink_calls(), 0);
    assert_fastlanes_zero_alloc_pass(
        &cases,
        &spec,
        &aggs,
        &mut scratch,
        &mut reservation,
        &mut ctx,
        scratch_ptr,
    );
    assert_eq!(
        pool.grow_calls(),
        grows_after_warmup,
        "steady-state multi-tile compressed scans must trigger zero extra MemoryPool growth"
    );
    assert_eq!(
        pool.shrink_calls(),
        0,
        "steady-state multi-tile compressed scans must trigger zero intermediate shrinks"
    );
    drop(scratch);
    drop(reservation);
    assert_eq!(pool.reserved(), 0);

    assert_fastlanes_tight_pool_oom(&cases[0].1, &spec, &aggs, &mut ctx);
}
