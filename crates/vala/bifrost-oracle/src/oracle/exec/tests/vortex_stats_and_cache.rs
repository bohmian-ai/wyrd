/// Computes aggregate plan statistics using `StatisticsContext::compute`.
///
/// # Panics
///
/// Panics if `StatisticsContext::compute` returns an error for `plan`.
fn plan_stats(plan: &Arc<dyn ExecutionPlan>) -> Arc<Statistics> {
    datafusion::physical_plan::StatisticsContext::default()
        .compute(
            plan.as_ref(),
            &datafusion::physical_plan::StatisticsArgs::default(),
        )
        .expect("plan statistics")
}

/// Builds a `LoggedStore`-backed `BifrostIcebergStorage` with optional
/// metadata cache and writes `batches` as sealed immutable Vortex objects
/// for `file_tenants`, returning `(tempdir, storage, read_log, cached_snapshot)`.
///
/// # Panics
///
/// Panics if the temporary directory cannot be created, `BifrostStorage`
/// is not uniquely owned, any sealed Vortex object cannot be written, or
/// batch sizes overflow `u64`.
fn exact_stats_fixture(
    with_metadata_cache: bool,
    batches: &[(DataTenantId, RecordBatch)],
) -> (
    tempfile::TempDir,
    Arc<BifrostIcebergStorage>,
    Arc<crate::vortex::tests::ReadLog>,
    Arc<crate::catalog::CachedPinnedSnapshot>,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root_url = format!("file://{}", dir.path().display());
    let log = Arc::new(crate::vortex::tests::ReadLog::default());
    let log_for_store = Arc::clone(&log);
    let storage = crate::storage::BifrostStorage::for_test(dir.path(), with_metadata_cache);
    let storage = Arc::into_inner(storage)
        .expect("unique test storage")
        .with_objects_for_test(|inner| {
            Arc::new(crate::vortex::tests::LoggedStore {
                inner,
                log: log_for_store,
            })
        });
    let objects = Arc::new(BifrostIcebergStorage::new(Arc::new(storage), &root_url));

    let mut data_files = Vec::with_capacity(batches.len());
    let rel_dir = dir.path().join("tenant/spans");
    std::fs::create_dir_all(&rel_dir).expect("create tenant dir");
    for (idx, (file_tenant, batch)) in batches.iter().enumerate() {
        let bytes = crate::vortex::tests::write_sealed(batch, &[], *file_tenant);
        let rel = format!("tenant/spans/part-{idx}.vortex");
        let location = format!("{root_url}/{rel}");
        let len = bytes.len();
        std::fs::write(dir.path().join(&rel), &bytes).expect("write sealed vortex object");
        data_files.push(crate::catalog::CachedSnapshotDataFile {
            data_file_path: location,
            file_size_in_bytes: u64::try_from(len).expect("size fits u64"),
            record_count: u64::try_from(batch.num_rows()).expect("rows fit u64"),
            lower_bounds: HashMap::new(),
            upper_bounds: HashMap::new(),
            null_value_counts: HashMap::new(),
            nan_value_counts: HashMap::new(),
        });
    }
    let mut snapshot = crate::catalog::CachedPinnedSnapshot::empty_for_test();
    snapshot.data_files = data_files;
    (dir, objects, log, Arc::new(snapshot))
}

/// Builds an [`AuthorizedQueryContext`] for `tenant`.
///
/// # Panics
///
/// Panics if constructing the internal test [`AuthorizedQueryContext`]
/// fails.
fn exact_stats_context(tenant: DataTenantId) -> AuthorizedQueryContext {
    let principal = Principal::new(
        PrincipalId::new(uuid::Uuid::now_v7()),
        wyrd_runtime::PrincipalKind::User,
        tenant,
        PermissionSet::default(),
    );
    AuthorizedQueryContext::try_new(
        principal,
        tenant,
        RequestId::now_v7(),
        None,
        AuthMethod::Internal,
        wyrd_runtime::Permission::bifrost_query_read(),
    )
    .expect("query context")
}

use bifrost_execution::test_fixtures::exact_stats_batch;

/// Builds the shared projection-fixture Iceberg table and its Arrow write schema.
///
/// # Panics
///
/// Panics if constructing the static Iceberg table provider fails.
async fn projection_table_and_schema() -> (iceberg::table::Table, SchemaRef) {
    let table = projection_fixture_table();
    let iceberg_provider = IcebergStaticTableProvider::try_new_from_table(table.clone())
        .await
        .expect("iceberg provider");
    let write_schema = iceberg_provider.schema();
    (table, write_schema)
}

/// Builds a `DataFusion` test session configured with the Oracle test session
/// shape.
fn fixture_session() -> datafusion::prelude::SessionContext {
    datafusion::prelude::SessionContext::new_with_config(
        crate::resources::OracleSessionShape::for_test().session_config(),
    )
}

/// Builds an [`OracleTableProvider`] for `bifrost.traces.spans` over a cached
/// snapshot with optional `hot_files` and `live` routes.
///
/// # Panics
///
/// Panics if constructing the [`OracleTableProvider`] fails.
async fn spans_provider_with(
    table: iceberg::table::Table,
    snapshot: Arc<crate::catalog::CachedPinnedSnapshot>,
    objects: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    hot_files: Vec<HotFileSource>,
    live: Option<LiveTableRoutes>,
) -> OracleTableProvider {
    OracleTableProvider::try_new(OracleTableInputs {
        table,
        cached_snapshot: Some(snapshot),
        objects,
        hot_files,
        context: exact_stats_context(tenant),
        table_name: "bifrost.traces.spans".to_owned(),
        live,
    })
    .await
    .expect("oracle provider")
}

/// Builds an [`OracleTableProvider`] for `bifrost.traces.spans` with no hot
/// files and no live routes.
///
/// # Panics
///
/// Panics if constructing the [`OracleTableProvider`] fails.
async fn spans_provider(
    table: iceberg::table::Table,
    snapshot: Arc<crate::catalog::CachedPinnedSnapshot>,
    objects: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
) -> OracleTableProvider {
    spans_provider_with(table, snapshot, objects, tenant, Vec::new(), None).await
}

/// Builds a 512-row `RecordBatch` with deterministic high-entropy 256-byte
/// `unused_payload` strings and constant `duration_ms = duration`.
///
/// # Panics
///
/// Panics if `RecordBatch` validation against `write_schema` fails.
fn high_entropy_spans_batch(write_schema: &SchemaRef, seed: u64, duration: i64) -> RecordBatch {
    let mut state: u64 = seed;
    let mut next_ascii = || -> char {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let idx = u8::try_from((state >> 56) % 26).expect("mod 26");
        (b'a' + idx) as char
    };
    let n = 512_usize;
    let payloads: Vec<String> = (0..n)
        .map(|_| (0..256).map(|_| next_ascii()).collect())
        .collect();
    let statuses: Vec<&str> = (0..n).map(|_| "STATUS_CODE_OK").collect();
    let durations: Vec<Option<i64>> = (0..n).map(|_| Some(duration)).collect();
    let times: Vec<i64> = (0..n)
        .map(|i| 1_700_000_010_000_000 + i64::try_from(i).expect("i"))
        .collect();
    RecordBatch::try_new(
        Arc::clone(write_schema),
        vec![
            Arc::new(StringArray::from(payloads)) as ArrayRef,
            Arc::new(Int64Array::from(durations)) as ArrayRef,
            Arc::new(StringArray::from(statuses)) as ArrayRef,
            Arc::new(TimestampMicrosecondArray::from(times).with_timezone("+00:00")) as ArrayRef,
        ],
    )
    .expect("large batch")
}

/// Asserts that `plan`'s row-count statistics are never `Precision::Exact`.
///
/// # Panics
///
/// Panics if `plan_stats(plan).num_rows` is `Precision::Exact`.
fn assert_num_rows_not_exact(plan: &Arc<dyn ExecutionPlan>, label: &str) {
    assert!(
        matches!(
            plan_stats(plan).num_rows,
            Precision::Inexact(_) | Precision::Absent
        ),
        "{label} must never expose Precision::Exact"
    );
}

/// Extracts and sorts all `Int64` values from column 0 across `batches`.
///
/// # Panics
///
/// Panics if column 0 is not an [`Int64Array`].
fn collect_sorted_i64_column(batches: &[RecordBatch]) -> Vec<i64> {
    let mut vals: Vec<i64> = batches
        .iter()
        .flat_map(|b| {
            let arr = b
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("int64 column");
            (0..arr.len()).map(|i| arr.value(i)).collect::<Vec<_>>()
        })
        .collect();
    vals.sort_unstable();
    vals
}

/// Asserts the exact `num_rows`, null counts, and min/max statistics produced
/// for the three-file exact-statistics fixture.
///
/// # Panics
///
/// Panics if any statistic is not `Precision::Exact` or differs from expected.
fn assert_exact_footer_stats(stats: &Statistics) {
    use datafusion::scalar::ScalarValue;

    assert_eq!(stats.num_rows, Precision::Exact(7));
    assert_eq!(stats.column_statistics[0].null_count, Precision::Exact(4));
    assert_eq!(
        stats.column_statistics[0].min_value,
        Precision::Exact(ScalarValue::Int64(Some(10)))
    );
    assert_eq!(
        stats.column_statistics[0].max_value,
        Precision::Exact(ScalarValue::Int64(Some(90)))
    );
    assert_eq!(stats.column_statistics[1].null_count, Precision::Exact(0));
    assert_eq!(
        stats.column_statistics[1].min_value,
        Precision::Exact(ScalarValue::TimestampMicrosecond(
            Some(1_700_000_000_000_000),
            Some("+00:00".into()),
        ))
    );
    assert_eq!(
        stats.column_statistics[1].max_value,
        Precision::Exact(ScalarValue::TimestampMicrosecond(
            Some(1_700_000_006_000_000),
            Some("+00:00".into()),
        ))
    );
}

/// Asserts the single-row metadata-only aggregate output for the three-file
/// exact-statistics fixture.
///
/// # Panics
///
/// Panics if batch shape or any `COUNT`/`MIN`/`MAX` aggregate value differs.
fn assert_metadata_only_aggregate_batch(batches: &[RecordBatch]) {
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].num_rows(), 1);
    let i64_val = |col_idx: usize, label: &str| {
        batches[0]
            .column(col_idx)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect(label)
            .value(0)
    };
    let ts_val = |col_idx: usize, label: &str| {
        batches[0]
            .column(col_idx)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .expect(label)
            .value(0)
    };
    assert_eq!(i64_val(0, "c_all"), 7);
    assert_eq!(i64_val(1, "c_dur"), 3);
    assert_eq!(i64_val(2, "min_dur"), 10);
    assert_eq!(i64_val(3, "max_dur"), 90);
    assert_eq!(ts_val(4, "min_t"), 1_700_000_000_000_000);
    assert_eq!(ts_val(5, "max_t"), 1_700_000_006_000_000);
}

/// Unfiltered published-only Vortex scans with validated cached footers
/// expose `Precision::Exact` `num_rows`, `null_count`, `min_value`, and
/// `max_value`, allowing DataFusion's `AggregateStatistics` optimizer to
/// answer `COUNT(*)`, `COUNT(col)`, `MIN(col)`, and `MAX(col)` directly
/// from cached footers with zero data-segment reads.
///
/// # Panics
///
/// Panics if statistics are not exact, the optimized physical plan still
/// contains a `DataSourceExec`, any store read occurs after footer
/// warming, or any aggregate result is wrong.
#[tokio::test]
async fn exact_vortex_statistics_answers_count_min_max_from_cached_footers_with_zero_data_reads() {
    use datafusion::physical_plan::collect;

    let tenant = DataTenantId::new_v7();
    let (table, write_schema) = projection_table_and_schema().await;
    let batch1 = exact_stats_batch(
        &write_schema,
        &[Some(10), None, Some(50)],
        &[
            1_700_000_000_000_000,
            1_700_000_001_000_000,
            1_700_000_002_000_000,
        ],
    );
    let batch2 = exact_stats_batch(
        &write_schema,
        &[None, Some(90)],
        &[1_700_000_003_000_000, 1_700_000_004_000_000],
    );
    let batch3 = exact_stats_batch(
        &write_schema,
        &[None, None],
        &[1_700_000_005_000_000, 1_700_000_006_000_000],
    );

    let (_dir, objects, log, snapshot) = exact_stats_fixture(
        true,
        &[(tenant, batch1), (tenant, batch2), (tenant, batch3)],
    );
    let provider = Arc::new(spans_provider(table, snapshot, objects, tenant).await);
    let ctx = fixture_session();
    ctx.register_table("spans", Arc::clone(&provider) as Arc<dyn TableProvider>)
        .expect("register spans");

    // Warm footers once via scan_size, then verify exact statistics directly.
    let _ = provider
        .scan_size(&ctx.state(), &[], &crate::scan_sizing::ScanScope::default())
        .await
        .expect("warm footers");
    let direct_scan = provider
        .scan(&ctx.state(), Some(&[1, 3]), &[], None)
        .await
        .expect("direct unfiltered scan");
    assert_exact_footer_stats(&plan_stats(&direct_scan));

    // Record store reads after footer warming; metadata-only aggregates must
    // issue ZERO store reads and optimize away DataSourceExec completely.
    let reads_before = log.ranges(u64::MAX).len();
    let df = ctx
        .sql(
            "SELECT count(*) AS c_all, count(duration_ms) AS c_dur, \
             min(duration_ms) AS min_dur, max(duration_ms) AS max_dur, \
             min(event_time) AS min_t, max(event_time) AS max_t \
             FROM spans",
        )
        .await
        .expect("plan aggregates");
    let physical = df.create_physical_plan().await.expect("physical plan");
    let mut has_data_source = false;
    let _ = physical.apply(|node| {
        if node.downcast_ref::<DataSourceExec>().is_some() {
            has_data_source = true;
        }
        Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
    });
    assert!(
        !has_data_source,
        "AggregateStatistics must eliminate DataSourceExec for exact cached Vortex footers; plan:\n{}",
        datafusion::physical_plan::displayable(physical.as_ref()).indent(true)
    );
    let batches = collect(physical, ctx.task_ctx())
        .await
        .expect("execute metadata-only aggregate");
    assert_eq!(
        log.ranges(u64::MAX).len(),
        reads_before,
        "metadata-only COUNT/MIN/MAX must perform zero object-store reads"
    );
    assert_metadata_only_aggregate_batch(&batches);
}

/// Verifies that pushed filters and live routes keep scan row-count statistics
/// `Inexact` or `Absent`.
///
/// # Panics
///
/// Panics if either scan exposes `Precision::Exact` or returns wrong filtered
/// results.
async fn assert_filtered_and_live_inexact(
    ctx: &datafusion::prelude::SessionContext,
    table: &iceberg::table::Table,
    snapshot: &Arc<crate::catalog::CachedPinnedSnapshot>,
    objects: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
) {
    // 1. Pushed filter present -> must stay Inexact and return filtered count.
    let filtered_provider = Arc::new(
        spans_provider(
            table.clone(),
            Arc::clone(snapshot),
            Arc::clone(objects),
            tenant,
        )
        .await,
    );
    let filter_expr = col("duration_ms").gt(lit(15_i64));
    let filtered_scan = filtered_provider
        .scan(
            &ctx.state(),
            Some(&[1]),
            std::slice::from_ref(&filter_expr),
            None,
        )
        .await
        .expect("filtered scan");
    assert_num_rows_not_exact(&filtered_scan, "filtered scan");
    ctx.register_table(
        "spans_filtered",
        filtered_provider as Arc<dyn TableProvider>,
    )
    .expect("register");
    let filtered_batches = ctx
        .sql("SELECT count(*) FROM spans_filtered WHERE duration_ms > 15")
        .await
        .expect("sql")
        .collect()
        .await
        .expect("collect");
    assert_eq!(
        filtered_batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count")
            .value(0),
        2
    );

    // 2. Live/memtable routes present -> must stay Inexact.
    let live_provider = spans_provider_with(
        table.clone(),
        Arc::clone(snapshot),
        Arc::clone(objects),
        tenant,
        Vec::new(),
        Some(one_live_route(tenant)),
    )
    .await;
    let live_scan = live_provider
        .scan(&ctx.state(), Some(&[1]), &[], None)
        .await
        .expect("live scan");
    assert_num_rows_not_exact(&live_scan, "live-route scan");
}

/// Verifies that hot files and staged runs keep scan row-count statistics
/// `Inexact` or `Absent`.
///
/// # Panics
///
/// Panics if either scan exposes `Precision::Exact`.
async fn assert_hot_and_staged_inexact(
    ctx: &datafusion::prelude::SessionContext,
    table: &iceberg::table::Table,
    write_schema: &SchemaRef,
    snapshot: &Arc<crate::catalog::CachedPinnedSnapshot>,
    objects: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
) {
    // 3. Hot files present -> must stay Inexact.
    let hot_provider = spans_provider_with(
        table.clone(),
        Arc::clone(snapshot),
        Arc::clone(objects),
        tenant,
        vec![HotFileSource {
            location: snapshot.data_files[0].data_file_path.clone(),
            size_bytes: usize::try_from(snapshot.data_files[0].file_size_in_bytes).expect("size"),
            row_count: Some(3),
            event_time: unusable_event_time(),
        }],
        None,
    )
    .await;
    let hot_scan = hot_provider
        .scan(&ctx.state(), Some(&[1]), &[], None)
        .await
        .expect("hot scan");
    assert_num_rows_not_exact(&hot_scan, "scan with hot_files");

    // 4. Staged run (HotObjects::Staged) -> hot_file_scan stays Inexact.
    let staged_objects = HotObjects::Staged {
        lease: None,
        decode_depot: None,
    };
    let staged_source =
        super::super::vortex_scan::vortex_source(&staged_objects, tenant, write_schema);
    let staged_scan = hot_file_scan(
        staged_source,
        vec![HotFileSource {
            location: "/tmp/staged-run.vortex".to_owned(),
            size_bytes: 1024,
            row_count: Some(3),
            event_time: unusable_event_time(),
        }],
        &staged_objects,
        write_schema,
        Some(FIXTURE_TIME_COLUMN),
        ctx.state().config().options(),
        None,
    )
    .expect("staged scan");
    assert_num_rows_not_exact(&staged_scan, "staged scan");
}

/// Verifies that delete-file snapshots are refused, uncached footers stay
/// inexact, and foreign-tenant sealed files fail tenant proof instead of
/// exposing exact statistics.
///
/// # Panics
///
/// Panics if delete files are accepted, uncached/foreign footers expose
/// `Precision::Exact`, or foreign `COUNT(*)` bypasses tenant proof.
async fn assert_delete_uncached_and_foreign_inexact(
    ctx: &datafusion::prelude::SessionContext,
    table: &iceberg::table::Table,
    batch: &RecordBatch,
    snapshot: &Arc<crate::catalog::CachedPinnedSnapshot>,
    objects: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
) {
    use datafusion::physical_plan::collect;

    // 5. Delete files present -> refused (never exact).
    let mut delete_snapshot = crate::catalog::CachedPinnedSnapshot::empty_for_test();
    delete_snapshot.data_files = snapshot.data_files.clone();
    delete_snapshot.has_deletes = true;
    let delete_provider = spans_provider(
        table.clone(),
        Arc::new(delete_snapshot),
        Arc::clone(objects),
        tenant,
    )
    .await;
    assert!(
        delete_provider
            .scan(&ctx.state(), Some(&[1]), &[], None)
            .await
            .is_err(),
        "snapshot with delete files must be refused"
    );

    // 6. No metadata cache -> footers not cached/validated -> stays Inexact.
    let (_uncached_dir, uncached_objects, _, uncached_snapshot) =
        exact_stats_fixture(false, &[(tenant, batch.clone())]);
    let uncached_provider =
        spans_provider(table.clone(), uncached_snapshot, uncached_objects, tenant).await;
    let uncached_scan = uncached_provider
        .scan(&ctx.state(), Some(&[1]), &[], None)
        .await
        .expect("uncached scan");
    assert_num_rows_not_exact(&uncached_scan, "uncached-footer scan");

    // 7. Foreign-tenant sealed file -> stats stay Inexact AND COUNT(*) fails tenant proof.
    let foreign_tenant = DataTenantId::new_v7();
    let (_foreign_dir, foreign_objects, _, foreign_snapshot) =
        exact_stats_fixture(true, &[(foreign_tenant, batch.clone())]);
    let foreign_provider =
        Arc::new(spans_provider(table.clone(), foreign_snapshot, foreign_objects, tenant).await);
    let foreign_scan = foreign_provider
        .scan(&ctx.state(), Some(&[1]), &[], None)
        .await
        .expect("foreign scan builds");
    assert_num_rows_not_exact(&foreign_scan, "foreign-tenant file");
    ctx.register_table("spans_foreign", foreign_provider as Arc<dyn TableProvider>)
        .expect("register foreign");
    let foreign_plan = ctx
        .sql("SELECT count(*) FROM spans_foreign")
        .await
        .expect("plan foreign")
        .create_physical_plan()
        .await
        .expect("physical foreign");
    let err = collect(foreign_plan, ctx.task_ctx())
        .await
        .expect_err("foreign-tenant COUNT(*) must fail tenant proof");
    assert!(
        is_tenant_invariant_error(&err),
        "expected QueryTenantInvariant, got: {err}"
    );
}

/// Verifies that float columns containing `NaN` and missing projected columns
/// report `Precision::Absent` min/max while preserving exact `num_rows`.
///
/// # Panics
///
/// Panics if `NaN` or missing column statistics are not `Precision::Absent`.
fn assert_nan_and_missing_column_stats_absent(tenant: DataTenantId) {
    let float_schema = Arc::new(Schema::new(vec![
        Field::new("f", DataType::Float64, true),
        Field::new("only_in_query", DataType::Int64, true),
    ]));
    let float_storage_schema =
        Arc::new(Schema::new(vec![Field::new("f", DataType::Float64, true)]));
    let nan_batch = RecordBatch::try_new(
        Arc::clone(&float_storage_schema),
        vec![Arc::new(arrow::array::Float64Array::from(vec![
            Some(1.0),
            Some(f64::NAN),
            Some(5.0),
        ])) as ArrayRef],
    )
    .expect("nan batch");
    let nan_file =
        crate::vortex::tests::open(crate::vortex::tests::write_sealed(&nan_batch, &[], tenant));
    let nan_stats = crate::vortex::evidence::exact_vortex_statistics(
        &float_schema,
        &[(nan_file.footer(), float_storage_schema.as_ref())],
    )
    .expect("exact_vortex_statistics");
    assert_eq!(nan_stats.num_rows, Precision::Exact(3));
    assert_eq!(nan_stats.column_statistics[0].min_value, Precision::Absent);
    assert_eq!(nan_stats.column_statistics[0].max_value, Precision::Absent);
    assert_eq!(nan_stats.column_statistics[1].null_count, Precision::Absent);
    assert_eq!(nan_stats.column_statistics[1].min_value, Precision::Absent);
    assert_eq!(nan_stats.column_statistics[1].max_value, Precision::Absent);
}

/// Per-file zero-null proofs mark only the nullable columns a sealed footer
/// exactly proves NULL-free (`clean`), never one holding NULLs (`mixed`) or
/// absent from storage (`missing`), keep the supplied row count, expose no
/// bounds, and convert no footer min/max bound; an empty file proves every
/// column.
///
/// # Panics
///
/// Panics if a fixture cannot be written or a proof, the retained base, or
/// the conversion count differs.
#[test]
fn zero_null_proofs_read_only_null_counts() {
    use std::sync::atomic::Ordering;

    use crate::vortex::tests::BOUND_CONVERSIONS;

    let tenant = DataTenantId::new_v7();
    let storage = Arc::new(Schema::new(vec![
        Field::new("clean", DataType::Int64, true),
        Field::new("mixed", DataType::Int64, true),
    ]));
    let schema = Schema::new(vec![
        Field::new("clean", DataType::Int64, true),
        Field::new("mixed", DataType::Int64, true),
        Field::new("missing", DataType::Int64, true),
    ]);
    let batch = |clean: Vec<Option<i64>>, mixed: Vec<Option<i64>>| {
        RecordBatch::try_new(
            Arc::clone(&storage),
            vec![
                Arc::new(arrow::array::Int64Array::from(clean)) as ArrayRef,
                Arc::new(arrow::array::Int64Array::from(mixed)) as ArrayRef,
            ],
        )
        .unwrap_or_else(|e| panic!("zero-null batch: {e}"))
    };
    let sealed = |batch| {
        crate::vortex::tests::open(crate::vortex::tests::write_sealed(&batch, &[], tenant))
    };
    let file = sealed(batch(vec![Some(1), Some(9)], vec![Some(2), None]));
    let base = Statistics::new_unknown(&schema).with_num_rows(Precision::Inexact(2));

    let before = BOUND_CONVERSIONS.load(Ordering::Relaxed);
    let footer = Some((file.footer(), storage.as_ref()));
    let Some(proved) = bifrost_execution::hot_files::with_zero_null_proofs(Some(base), &schema, footer) else {
        panic!("a proved column keeps statistics");
    };
    assert_eq!(BOUND_CONVERSIONS.load(Ordering::Relaxed), before);
    assert_eq!(proved.num_rows, Precision::Inexact(2));
    let nulls: Vec<_> = proved.column_statistics.iter().map(|c| c.null_count).collect();
    assert_eq!(nulls, [Precision::Exact(0), Precision::Absent, Precision::Absent]);
    assert_eq!(proved.column_statistics[0].min_value, Precision::Absent);
    assert_eq!(proved.column_statistics[0].max_value, Precision::Absent);

    let empty = sealed(batch(Vec::new(), Vec::new()));
    let footer = Some((empty.footer(), storage.as_ref()));
    let Some(proved) = bifrost_execution::hot_files::with_zero_null_proofs(None, &schema, footer) else {
        panic!("an empty file proves every column");
    };
    assert!(proved.column_statistics.iter().all(|c| c.null_count == Precision::Exact(0)));
}

/// Strict safety invariant: any filter, live/memtable route, hot file,
/// staged run, delete file, uncached/foreign-tenant footer, or missing/NaN
/// column stat MUST keep statistics `Precision::Inexact` (or `Absent`),
/// never exposing false exactness.
///
/// # Panics
///
/// Panics if any fallback condition exposes `Precision::Exact` or bypasses
/// tenant seal validation.
#[tokio::test]
async fn exact_vortex_statistics_falls_back_to_inexact_on_every_unsafe_condition() {
    let tenant = DataTenantId::new_v7();
    let (table, write_schema) = projection_table_and_schema().await;
    let batch = exact_stats_batch(
        &write_schema,
        &[Some(10), Some(20), Some(30)],
        &[
            1_700_000_000_000_000,
            1_700_000_001_000_000,
            1_700_000_002_000_000,
        ],
    );
    let (_dir, objects, _, snapshot) = exact_stats_fixture(true, &[(tenant, batch.clone())]);
    let ctx = fixture_session();

    assert_filtered_and_live_inexact(&ctx, &table, &snapshot, &objects, tenant).await;
    assert_hot_and_staged_inexact(&ctx, &table, &write_schema, &snapshot, &objects, tenant).await;
    assert_delete_uncached_and_foreign_inexact(&ctx, &table, &batch, &snapshot, &objects, tenant)
        .await;
    assert_nan_and_missing_column_stats_absent(tenant);
}

/// Precomputed `VortexFileSizingSummary` matches footer-walk byte sizes
/// identically, skips `LayoutReader` split pruning on single-zone
/// non-Bloom columns while keeping it on Bloom columns, and
/// `OracleTableProvider` retains multiple filter-set memos without
/// thrashing on multi-scan queries.
///
/// # Panics
///
/// Panics if summary byte counts diverge from footer walks, pruning
/// classification is wrong, or multi-scan memos overwrite each other.
#[tokio::test]
async fn vortex_sizing_summary_and_multi_scan_memo_preserve_exact_sizing() {
    let tenant = DataTenantId::new_v7();
    let (table, write_schema) = projection_table_and_schema().await;
    let batch = exact_stats_batch(
        &write_schema,
        &[Some(10), Some(20), Some(30)],
        &[
            1_700_000_000_000_000,
            1_700_000_001_000_000,
            1_700_000_002_000_000,
        ],
    );
    let bytes_with_bloom = crate::vortex::tests::write_sealed(&batch, &["status_code"], tenant);
    let on_disk = u64::try_from(bytes_with_bloom.len()).expect("len");
    let file = crate::vortex::tests::open(bytes_with_bloom);
    let summary = crate::vortex::evidence::VortexFileSizingSummary::from_footer(file.footer());

    assert_eq!(
        summary.uncompressed_bytes(true, |_| true),
        crate::vortex::evidence::column_bytes(file.footer(), |_| true)
    );
    assert_eq!(
        summary.uncompressed_bytes(false, |c| c == "duration_ms" || c == FIXTURE_TIME_COLUMN),
        crate::vortex::evidence::column_bytes(file.footer(), |c| {
            c == "duration_ms" || c == FIXTURE_TIME_COLUMN
        })
    );
    assert_eq!(
        summary.compressed_bytes(false, on_disk, |c| c == "duration_ms"),
        crate::vortex::evidence::compressed_column_bytes(file.footer(), |c| { c == "duration_ms" })
    );
    assert!(
        !summary.needs_split_pruning(&["duration_ms".to_owned()]),
        "single-zone non-Bloom column must use synchronous file.can_prune"
    );
    assert!(
        summary.needs_split_pruning(&["status_code".to_owned()]),
        "Bloom column must still run split_pruning_evaluation"
    );

    // Multi-scan memo: two distinct filter sets stay memoized concurrently.
    let (_dir, objects, _, snapshot) = exact_stats_fixture(true, &[(tenant, batch)]);
    let provider = spans_provider(table, snapshot, objects, tenant).await;
    let ctx = fixture_session();
    let filter_a = vec![col("duration_ms").eq(lit(10_i64))];
    let filter_b = vec![col("duration_ms").eq(lit(20_i64))];
    for filter in [&filter_a, &filter_b] {
        let scope = crate::scan_sizing::ScanScope {
            columns: vec!["duration_ms".to_owned()],
            filters: filter.clone(),
        };
        let _ = provider
            .scan_size(&ctx.state(), filter, &scope)
            .await
            .expect("scan_size");
    }
    assert_eq!(
        provider.planned.lock().expect("planned").len(),
        2,
        "both filter sets must remain in planned memo"
    );
    assert_eq!(
        provider.pruned.lock().expect("pruned").len(),
        2,
        "both filter sets must remain in pruned memo"
    );
}

/// Two scans sharing one [`OracleTableProvider`] with identical `pushed`
/// filters (`[]`) and different above-scan `scope.filters` must never
/// pollute `self.pruned` or silently drop rows from either scan in either
/// visitation order.
///
/// # Panics
///
/// Panics if sizing or physical execution fails, or if any row is lost in
/// either visitation order.
#[tokio::test]
async fn pruned_memo_does_not_collide_on_above_scan_scope_filters() {
    use datafusion::physical_plan::collect;

    let tenant = DataTenantId::new_v7();
    let (table, write_schema) = projection_table_and_schema().await;
    let batch_low = exact_stats_batch(
        &write_schema,
        &[Some(10), Some(20)],
        &[1_700_000_000_000_000, 1_700_000_001_000_000],
    );
    let batch_high = exact_stats_batch(
        &write_schema,
        &[Some(100), Some(200)],
        &[1_700_000_002_000_000, 1_700_000_003_000_000],
    );
    let (_dir, objects, _, snapshot) =
        exact_stats_fixture(true, &[(tenant, batch_low), (tenant, batch_high)]);
    let ctx = fixture_session();

    let scope_low = crate::scan_sizing::ScanScope {
        columns: vec!["duration_ms".to_owned()],
        filters: vec![col("duration_ms").lt(lit(50_i64))],
    };
    let scope_high = crate::scan_sizing::ScanScope {
        columns: vec!["duration_ms".to_owned()],
        filters: vec![col("duration_ms").gt(lit(50_i64))],
    };
    let scope_all = crate::scan_sizing::ScanScope {
        columns: vec!["duration_ms".to_owned()],
        filters: Vec::new(),
    };

    for scopes in [
        [&scope_low, &scope_high],
        [&scope_high, &scope_low],
        [&scope_all, &scope_high],
        [&scope_high, &scope_all],
    ] {
        let provider = spans_provider(
            table.clone(),
            Arc::clone(&snapshot),
            Arc::clone(&objects),
            tenant,
        )
        .await;
        for scope in scopes {
            let _ = provider
                .scan_size(&ctx.state(), &[], scope)
                .await
                .expect("scan_size");
        }
        let plan = provider
            .scan(&ctx.state(), Some(&[1]), &[], None)
            .await
            .expect("physical scan");
        let batches = collect(plan, ctx.task_ctx()).await.expect("collect");
        assert_eq!(
            collect_sorted_i64_column(&batches),
            vec![10, 20, 100, 200],
            "above-scan scope predicates must never drop rows from another scan sharing pushed=[]"
        );
    }
}

/// Exceeding [`MAX_SCAN_MEMO_ENTRIES`] with distinct pushed filter sets
/// keeps both `planned` and `pruned` memos bounded and recomputes evicted
/// entries cleanly on a miss.
///
/// # Panics
///
/// Panics if either memo exceeds [`MAX_SCAN_MEMO_ENTRIES`] or if scanning
/// an evicted or retained filter returns wrong results.
#[tokio::test]
async fn scan_memos_stay_bounded_and_recompute_cleanly_on_eviction() {
    use datafusion::physical_plan::collect;

    let tenant = DataTenantId::new_v7();
    let (table, write_schema) = projection_table_and_schema().await;
    let durations: Vec<Option<i64>> = (0..16).map(Some).collect();
    let times: Vec<i64> = (0..16).map(|i| 1_700_000_000_000_000 + i).collect();
    let batch = exact_stats_batch(&write_schema, &durations, &times);
    let (_dir, objects, _, snapshot) = exact_stats_fixture(true, &[(tenant, batch)]);

    let provider = spans_provider(table, snapshot, objects, tenant).await;
    let ctx = fixture_session();

    let total_filters = MAX_SCAN_MEMO_ENTRIES + 4;
    for idx in 0..total_filters {
        let filter = vec![col("duration_ms").eq(lit(i64::try_from(idx).expect("idx")))];
        let scope = crate::scan_sizing::ScanScope {
            columns: vec!["duration_ms".to_owned()],
            filters: filter.clone(),
        };
        let _ = provider
            .scan_size(&ctx.state(), &filter, &scope)
            .await
            .expect("scan_size");
        assert!(
            provider.planned.lock().expect("planned").len() <= MAX_SCAN_MEMO_ENTRIES,
            "planned memo must never exceed MAX_SCAN_MEMO_ENTRIES"
        );
        assert!(
            provider.pruned.lock().expect("pruned").len() <= MAX_SCAN_MEMO_ENTRIES,
            "pruned memo must never exceed MAX_SCAN_MEMO_ENTRIES"
        );
    }
    assert_eq!(
        provider.planned.lock().expect("planned").len(),
        MAX_SCAN_MEMO_ENTRIES
    );
    assert_eq!(
        provider.pruned.lock().expect("pruned").len(),
        MAX_SCAN_MEMO_ENTRIES
    );

    // First filter was evicted; most recent filter was retained. Both must scan cleanly.
    for (idx, label) in [(0_usize, "evicted"), (total_filters - 1, "retained")] {
        let filter = vec![col("duration_ms").eq(lit(i64::try_from(idx).expect("idx")))];
        let plan = provider
            .scan(&ctx.state(), Some(&[1]), &filter, None)
            .await
            .expect(label);
        let rows: usize = collect(plan, ctx.task_ctx())
            .await
            .expect(label)
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        assert!(rows >= 1, "{label} scan must read file");
        assert!(
            provider.planned.lock().expect("planned").len() <= MAX_SCAN_MEMO_ENTRIES,
            "recomputation after {label} scan must remain bounded"
        );
    }
}

/// Asserts that `small_filter` admits cache writes, `large_filter` rejects
/// them, and a memo miss conservatively rejects for a single provider after
/// sizing both scans.
///
/// # Panics
///
/// Panics if compressed byte ordering or any cache-write admission check fails.
fn assert_per_scan_admission_for_provider(
    provider: &OracleTableProvider,
    small_filter: &[datafusion::logical_expr::Expr],
    large_filter: &[datafusion::logical_expr::Expr],
) {
    let small_key = normalize_filter_key(small_filter);
    let large_key = normalize_filter_key(large_filter);
    let (small_plan, large_plan) = {
        let guard = provider.pruned.lock().expect("pruned");
        let s = guard
            .iter()
            .find(|(k, _)| *k == small_key)
            .expect("small plan")
            .1
            .clone();
        let l = guard
            .iter()
            .find(|(k, _)| *k == large_key)
            .expect("large plan")
            .1
            .clone();
        (s, l)
    };
    assert!(
        small_plan.compressed_bytes < large_plan.compressed_bytes,
        "small scan ({}) must have fewer compressed bytes than large scan ({})",
        small_plan.compressed_bytes,
        large_plan.compressed_bytes
    );
    let ceiling = u64::midpoint(small_plan.compressed_bytes, large_plan.compressed_bytes);
    assert!(
        should_admit_cache_writes_for_scan(
            &small_plan.surviving_files,
            Some(small_plan.compressed_bytes),
            None,
            ceiling,
        ),
        "small scan below ceiling must admit cache writes regardless of sizing order"
    );
    assert!(
        !should_admit_cache_writes_for_scan(
            &large_plan.surviving_files,
            Some(large_plan.compressed_bytes),
            None,
            ceiling,
        ),
        "large scan above ceiling must reject cache writes regardless of sizing order"
    );
    assert!(
        !should_admit_cache_writes_for_scan(&large_plan.surviving_files, None, None, ceiling),
        "memo miss on large files must conservatively reject cache writes"
    );
}

/// `RangeCache` write admission uses each scan's own memoized
/// `compressed_bytes` regardless of sizing/planning order, and falls back
/// conservatively to total on-disk `size_bytes` on a memo miss.
///
/// # Panics
///
/// Panics if fixture construction fails or if either scan's cache-write
/// admission decision depends on the other scan's order.
#[tokio::test]
async fn range_cache_admission_uses_per_scan_compressed_bytes_regardless_of_order() {
    let tenant = DataTenantId::new_v7();
    let (table, write_schema) = projection_table_and_schema().await;
    let small_batch = exact_stats_batch(
        &write_schema,
        &[Some(10), Some(10)],
        &[1_700_000_000_000_000, 1_700_000_001_000_000],
    );
    let large_batch = high_entropy_spans_batch(&write_schema, 0x517c_c1b7_2722_0a95, 200);
    let (_dir, objects, _, snapshot) =
        exact_stats_fixture(true, &[(tenant, small_batch), (tenant, large_batch)]);
    let ctx = fixture_session();

    let small_filter = vec![col("duration_ms").eq(lit(10_i64))];
    let large_filter = vec![col("duration_ms").eq(lit(200_i64))];
    let small_scope = crate::scan_sizing::ScanScope {
        columns: vec!["unused_payload".to_owned(), "duration_ms".to_owned()],
        filters: small_filter.clone(),
    };
    let large_scope = crate::scan_sizing::ScanScope {
        columns: vec!["unused_payload".to_owned(), "duration_ms".to_owned()],
        filters: large_filter.clone(),
    };

    for order in [
        [(&large_filter, &large_scope), (&small_filter, &small_scope)],
        [(&small_filter, &small_scope), (&large_filter, &large_scope)],
    ] {
        let provider = spans_provider(
            table.clone(),
            Arc::clone(&snapshot),
            Arc::clone(&objects),
            tenant,
        )
        .await;
        for (filter, scope) in order {
            let _ = provider
                .scan_size(&ctx.state(), filter, scope)
                .await
                .expect("scan_size");
        }
        assert_per_scan_admission_for_provider(&provider, &small_filter, &large_filter);
    }
}

/// Asserts narrow-projection admission, wide-projection rejection,
/// selective-filter column override, and partial-footer on-disk fallback on a
/// `PrePrunedPlan` memo miss.
///
/// # Panics
///
/// Panics if any projected compressed-byte calculation or cache-write
/// admission decision differs.
fn assert_memo_miss_projected_admission_cases(
    kept: &[HotFileSource],
    footers: &[Option<Arc<crate::storage::dictionary::cache::CachedOpenedVortexFile>>],
    write_schema: &SchemaRef,
) {
    let total_on_disk: u64 = kept
        .iter()
        .map(|f| u64::try_from(f.size_bytes).expect("size"))
        .sum();
    let narrow_schema = Schema::new(vec![
        write_schema
            .field_with_name("duration_ms")
            .expect("field")
            .clone(),
    ]);
    let wide_schema = Schema::new(vec![
        write_schema
            .field_with_name("unused_payload")
            .expect("field")
            .clone(),
    ]);
    let narrow_compressed = projected_compressed_bytes(kept, footers, &narrow_schema);
    let wide_compressed = projected_compressed_bytes(kept, footers, &wide_schema);
    assert!(
        narrow_compressed < wide_compressed && wide_compressed <= total_on_disk,
        "narrow ({narrow_compressed}) must be strictly smaller than wide ({wide_compressed}) <= on-disk ({total_on_disk})"
    );
    let ceiling = u64::midpoint(narrow_compressed, wide_compressed);
    assert!(
        total_on_disk > ceiling,
        "total on-disk bytes ({total_on_disk}) must exceed ceiling ({ceiling})"
    );

    // Case 1 & 2: Narrow projection admits; wide projection rejects.
    assert!(
        should_admit_cache_writes_for_scan(kept, Some(narrow_compressed), None, ceiling),
        "narrow projection on memo miss must admit cache writes"
    );
    assert!(
        !should_admit_cache_writes_for_scan(kept, Some(wide_compressed), None, ceiling),
        "wide projection exceeding ceiling on memo miss must reject cache writes"
    );

    // Case 2b: Wide projection with a selective filter whose filter column fits.
    let filter_bytes = filter_column_compressed_bytes(
        kept,
        kept,
        footers,
        &[col("duration_ms").eq(lit(100_i64))],
        &wide_schema,
        write_schema,
    );
    assert_eq!(filter_bytes, Some(narrow_compressed));
    assert!(
        should_admit_cache_writes_for_scan(kept, Some(wide_compressed), filter_bytes, ceiling),
        "wide projection with selective filter whose filter column fits must admit cache writes"
    );

    // Case 3: Missing footer summary for one file falls back to on-disk size for that file only.
    let partial_footers = vec![footers[0].clone(), None];
    let partial_compressed = projected_compressed_bytes(kept, &partial_footers, &narrow_schema);
    let file0_narrow = projected_compressed_bytes(&kept[..1], &footers[..1], &narrow_schema);
    let file1_on_disk = u64::try_from(kept[1].size_bytes).expect("file1 size");
    assert_eq!(
        partial_compressed,
        file0_narrow.saturating_add(file1_on_disk),
        "missing footer must fall back to on-disk size_bytes for that file only"
    );
    assert!(
        !should_admit_cache_writes_for_scan(
            kept,
            Some(partial_compressed),
            None,
            file1_on_disk.saturating_sub(1),
        ),
        "fallback to on-disk size_bytes must reject when exceeding ceiling"
    );
}

/// On a `PrePrunedPlan` memo miss (for example when an above-scan filter
/// prevents memoizing `PrePrunedPlan`), `projected_compressed_bytes` uses
/// each file's cached `VortexFileSizingSummary` for projected columns and
/// falls back to full on-disk `size_bytes` only for files whose footer
/// summary is unavailable:
/// 1. Projected columns fit under `cache_limit_bytes` even when total
///    `file.size_bytes` exceeds it -> admits cache writes (`true`).
/// 2. Projected columns exceed `cache_limit_bytes` -> rejects (`false`).
/// 3. Missing footer summary -> falls back to `file.size_bytes` for that
///    file while keeping cached summaries for other files.
///
/// # Panics
///
/// Panics if fixture construction or any admission assertion fails.
#[tokio::test]
async fn range_cache_admission_on_memo_miss_uses_projected_footer_summary() {
    let tenant = DataTenantId::new_v7();
    let (table, write_schema) = projection_table_and_schema().await;
    let batch_a = high_entropy_spans_batch(&write_schema, 0x517c_c1b7_2722_0a95, 100);
    let batch_b = high_entropy_spans_batch(&write_schema, 0x9e37_79b9_7f4a_7c15, 200);
    let (_dir, objects, _, snapshot) =
        exact_stats_fixture(true, &[(tenant, batch_a), (tenant, batch_b)]);
    let ctx = fixture_session();
    let provider = spans_provider(table, snapshot, objects, tenant).await;

    // Simulate an above-scan filter (pushed is empty, scope has a filter),
    // which intentionally skips storing `PrePrunedPlan` in `self.pruned`.
    let above_scan_scope = crate::scan_sizing::ScanScope {
        columns: vec!["duration_ms".to_owned()],
        filters: vec![col("duration_ms").gt(lit(50_i64))],
    };
    let _ = provider
        .scan_size(&ctx.state(), &[], &above_scan_scope)
        .await
        .expect("scan_size");
    assert!(
        provider.pruned.lock().expect("pruned").is_empty(),
        "above-scan filter must leave pruned memo empty (memo miss)"
    );

    let planned = provider
        .planned_files(&ctx.state(), &[])
        .await
        .expect("planned_files");
    assert_eq!(planned.kept.len(), 2);
    assert!(
        planned.footers.iter().all(Option::is_some),
        "both files must have cached footer summaries"
    );
    assert_memo_miss_projected_admission_cases(&planned.kept, &planned.footers, &write_schema);
}

/// On a `PrePrunedPlan` memo miss reading a **renamed** column (same
/// Iceberg `PARQUET:field_id`, different Arrow field name),
/// `projected_compressed_bytes` resolves the field ID against each cached
/// file's sealed `storage_schema` to account for the original summary
/// column's compressed bytes:
/// 1. Renamed wide column exceeding `cache_limit_bytes` rejects
///    `RangeCache` writes (`false`) instead of contributing 0 bytes.
/// 2. Renamed wide column fitting under `cache_limit_bytes` admits
///    `RangeCache` writes (`true`).
/// 3. Partial `PARQUET:field_id` metadata conservatively falls back to
///    full on-disk `size_bytes`.
///
/// # Panics
///
/// Panics if fixture construction or any admission assertion fails.
#[tokio::test]
async fn range_cache_admission_on_memo_miss_resolves_renamed_column_by_field_id() {
    let tenant = DataTenantId::new_v7();
    let (table, write_schema) = projection_table_and_schema().await;
    let batch = high_entropy_spans_batch(&write_schema, 0x517c_c1b7_2722_0a95, 100);
    let (_dir, objects, _, snapshot) = exact_stats_fixture(true, &[(tenant, batch)]);
    let ctx = fixture_session();
    let provider = spans_provider(table, snapshot, objects, tenant).await;

    let planned = provider
        .planned_files(&ctx.state(), &[])
        .await
        .expect("planned_files");
    assert_eq!(planned.kept.len(), 1);
    assert!(planned.footers[0].is_some());

    let original_payload = write_schema
        .field_with_name("unused_payload")
        .expect("unused_payload field");
    assert!(
        original_payload
            .metadata()
            .contains_key(crate::tables::fields::PARQUET_FIELD_ID),
        "fixture field must carry PARQUET:field_id"
    );
    let original_schema = Schema::new(vec![original_payload.clone()]);
    let renamed_schema = Schema::new(vec![original_payload.clone().with_name("renamed_payload")]);
    let original_compressed =
        projected_compressed_bytes(&planned.kept, &planned.footers, &original_schema);
    let renamed_compressed =
        projected_compressed_bytes(&planned.kept, &planned.footers, &renamed_schema);
    assert!(
        original_compressed > 0,
        "original payload column must report positive compressed bytes"
    );
    assert_eq!(
        renamed_compressed, original_compressed,
        "renamed column with matching PARQUET:field_id must resolve to original summary column bytes"
    );

    assert!(
        !should_admit_cache_writes_for_scan(
            &planned.kept,
            Some(renamed_compressed),
            None,
            renamed_compressed.saturating_sub(1),
        ),
        "renamed column exceeding cache ceiling must reject RangeCache writes"
    );
    assert!(
        should_admit_cache_writes_for_scan(
            &planned.kept,
            Some(renamed_compressed),
            None,
            renamed_compressed,
        ),
        "renamed column fitting under cache ceiling must admit RangeCache writes"
    );

    let duration_no_id = write_schema
        .field_with_name("duration_ms")
        .expect("duration_ms")
        .clone()
        .with_metadata(std::collections::HashMap::new());
    let partial_id_schema = Schema::new(vec![
        original_payload.clone().with_name("renamed_payload"),
        duration_no_id,
    ]);
    let on_disk = u64::try_from(planned.kept[0].size_bytes).expect("size");
    assert_eq!(
        projected_compressed_bytes(&planned.kept, &planned.footers, &partial_id_schema),
        on_disk,
        "partial PARQUET:field_id metadata must conservatively fall back to file.size_bytes"
    );
}

/// Registers `t` as the production [`OracleTableProvider`]
/// over one sealed, tenant-proved Vortex object per `(nulls, rows)` part of
/// Q11's ClickBench schema (optional `MobilePhone`, `MobilePhoneModel`, and
/// `UserID`, plus the required `EventTime` hour-partition axis the provider
/// needs), listed by a cached Iceberg snapshot whose manifest records no
/// null counts, and read through a footer-caching warehouse.
///
/// Returns the warehouse directory, which must outlive the context.
///
/// # Errors
///
/// Returns an Iceberg, Arrow, IO, or provider construction error.
///
/// # Panics
///
/// Panics if [`crate::vortex::tests::write_sealed`] cannot create the
/// writer for, write, or seal a part.
async fn q11_oracle_table(
    parts: &[(bool, std::ops::Range<i64>)],
) -> DataFusionResult<(tempfile::TempDir, datafusion::prelude::SessionContext)> {
    use std::sync::Arc;

    use iceberg::spec::{NestedField, PrimitiveType, Type, UnboundPartitionSpec};

    let ice = |e: iceberg::Error| DataFusionError::External(Box::new(e));
    let field = |id, name: &str, kind, required| {
        Arc::new(NestedField::new(id, name, Type::Primitive(kind), required))
    };
    let schema = iceberg::spec::Schema::builder()
        .with_fields(vec![
            field(1, "MobilePhone", PrimitiveType::Int, false),
            field(2, "MobilePhoneModel", PrimitiveType::String, false),
            field(3, "UserID", PrimitiveType::Long, false),
            field(4, "EventTime", PrimitiveType::Timestamptz, true),
        ])
        .build()
        .map_err(ice)?;
    let arrow_schema = Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).map_err(ice)?);
    let spec = UnboundPartitionSpec::builder()
        .add_partition_field(4, "EventTime_hour", iceberg::spec::Transform::Hour)
        .map_err(ice)?
        .build();
    let metadata = iceberg::spec::TableMetadataBuilder::new(
        schema,
        spec,
        iceberg::spec::SortOrder::unsorted_order(),
        "memory:///q11".to_owned(),
        iceberg::spec::FormatVersion::V2,
        std::collections::HashMap::new(),
    )
    .map_err(ice)?
    .build()
    .map_err(ice)?
    .metadata;
    let table = iceberg::table::Table::builder()
        .file_io(iceberg::io::FileIO::new_with_memory())
        .metadata(metadata)
        .identifier(iceberg::TableIdent::from_strs(["hits", "hits"]).map_err(ice)?)
        .runtime(iceberg::Runtime::current())
        .build()
        .map_err(ice)?;
    let context = crate::oracle::tests::payload_context(&[]);
    let dir = tempfile::tempdir()?;
    let root = format!("file://{}", dir.path().display());
    std::fs::create_dir_all(dir.path().join("hits"))?;
    let mut snapshot = crate::catalog::CachedPinnedSnapshot::empty_for_test();
    for (idx, (nulls, rows)) in parts.iter().enumerate() {
        let mut columns = bifrost_execution::test_fixtures::q11_columns(*nulls, rows.clone());
        let times = arrow::array::TimestampMicrosecondArray::from(vec![0; columns[0].len()]);
        columns.push(Arc::new(times.with_timezone("+00:00")));
        let batch = arrow::record_batch::RecordBatch::try_new(Arc::clone(&arrow_schema), columns)?;
        let bytes = crate::vortex::tests::write_sealed(&batch, &[], context.data_tenant_id);
        let rel = format!("hits/part-{idx}.vortex");
        std::fs::write(dir.path().join(&rel), &bytes)?;
        snapshot
            .data_files
            .push(crate::catalog::CachedSnapshotDataFile {
                data_file_path: format!("{root}/{rel}"),
                file_size_in_bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                record_count: u64::try_from(batch.num_rows()).unwrap_or(u64::MAX),
                lower_bounds: std::collections::HashMap::new(),
                upper_bounds: std::collections::HashMap::new(),
                null_value_counts: std::collections::HashMap::new(),
                nan_value_counts: std::collections::HashMap::new(),
            });
    }
    let storage = crate::storage::BifrostStorage::for_test(dir.path(), true);
    let provider =
        OracleTableProvider::try_new(OracleTableInputs {
            table,
            cached_snapshot: Some(Arc::new(snapshot)),
            objects: Arc::new(BifrostIcebergStorage::new(storage, &root)),
            hot_files: Vec::new(),
            context,
            table_name: "bifrost.hits.hits".to_owned(),
            live: None,
        })
        .await?;
    let ctx = datafusion::prelude::SessionContext::new_with_config(
        crate::resources::OracleSessionShape::for_test().session_config(),
    );
    ctx.register_table("t", Arc::new(provider))?;
    Ok((dir, ctx))
}

/// ClickBench Q11 through the production Oracle provider, filtered by
/// `MobilePhoneModel <> ''` so no scan-level exact statistics exist, attaches
/// per-file `Exact(0)` null counts for every key column exactly to the files
/// whose tenant-proved footer proves zero NULLs, and never to a file whose
/// footer records NULLs. The fused plan then selects `PairRep` (`4x6`) only
/// when every file's footer proves zero NULLs and `PairRepVal` (`5x8`) when
/// any file, including one of a mixed pair, holds NULLs, and returns
/// DataFusion's rows.
///
/// # Errors
///
/// Returns a fixture, planning, or execution error.
///
/// # Panics
///
/// Panics if a file's null proof disagrees with its footer, rows differ, or
/// the query does not run its exact pair kernel.
#[tokio::test]
async fn q11_oracle_provider_proves_filtered_zero_nulls_from_footers() -> DataFusionResult<()> {
    let sql = Q11_FILTERED_SQL;
    let lines = |batches: &[RecordBatch]| -> DataFusionResult<Vec<String>> {
        let text = arrow::util::pretty::pretty_format_batches(batches)?.to_string();
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        lines.sort();
        Ok(lines)
    };
    for (head_nulls, tail_nulls) in [(false, false), (false, true), (true, true)] {
        let parts = [(head_nulls, 0..9_000), (tail_nulls, 9_000..9_400)];
        let (_dir, ctx) = q11_oracle_table(&parts).await?;
        let plan = ctx.sql(sql).await?.create_physical_plan().await?;
        let mut files = Vec::new();
        plan.apply(|node| {
            use datafusion::datasource::physical_plan::{FileGroup, FileScanConfig};
            if let Some(config) = node
                .downcast_ref::<DataSourceExec>()
                .and_then(|exec| exec.data_source().downcast_ref::<FileScanConfig>())
            {
                files.extend(config.file_groups.iter().flat_map(FileGroup::files).cloned());
            }
            Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
        })?;
        assert_eq!(files.len(), parts.len(), "{parts:?}");
        for file in &files {
            let nulls = if file.path().as_ref().ends_with("part-0.vortex") {
                head_nulls
            } else {
                tail_nulls
            };
            let proven = file.statistics.as_ref().is_some_and(|stats| {
                stats
                    .column_statistics
                    .iter()
                    .take(3)
                    .all(|column| column.null_count == Precision::Exact(0))
            });
            assert_eq!(proven, !nulls, "{parts:?}: {}", file.path());
        }
        let nullable = head_nulls || tail_nulls;
        let before = bifrost_execution::test_fixtures::q11_pair_kernel_blocks(nullable);
        let fused = datafusion::physical_plan::collect(
            bifrost_execution::fused::fuse_vortex_plans(plan),
            ctx.task_ctx(),
        )
        .await?;
        assert!(
            bifrost_execution::test_fixtures::q11_pair_kernel_blocks(nullable) > before,
            "{parts:?}: the {} pair kernel never folded",
            if nullable { "nullable 5x8" } else { "identity 4x6" }
        );
        let reference = datafusion::physical_plan::collect(
            ctx.sql(sql).await?.create_physical_plan().await?,
            ctx.task_ctx(),
        )
        .await?;
        assert_eq!(lines(&fused)?, lines(&reference)?, "{parts:?}");
        assert_eq!(fused.iter().map(RecordBatch::num_rows).sum::<usize>(), 10);
    }
    Ok(())
}

/// Q11's filtered `COUNT(DISTINCT)` pair query over [`q11_oracle_table`].
const Q11_FILTERED_SQL: &str = r#"SELECT "MobilePhone", "MobilePhoneModel", COUNT(DISTINCT "UserID") AS u
    FROM t WHERE "MobilePhoneModel" <> ''
    GROUP BY "MobilePhone", "MobilePhoneModel"
    ORDER BY u DESC, "MobilePhone", "MobilePhoneModel" LIMIT 10"#;

/// The eleven opt-in work-diagnostic counter names execution publishes.
const WORK_DIAGNOSTIC_METRICS: [&str; 11] = [
    bifrost_execution::diagnostics::PREPARED_TILES_CONSUMED_METRIC,
    bifrost_execution::diagnostics::GENERIC_DECODE_SPANS_METRIC,
    bifrost_execution::diagnostics::CODE_DOMAIN_ROWS_METRIC,
    bifrost_execution::diagnostics::DEFERRED_MATERIALIZATIONS_METRIC,
    bifrost_execution::diagnostics::FULL_STRING_FALLBACK_ROWS_METRIC,
    bifrost_execution::diagnostics::FUSED_DISTINCT_RIDER_ROWS_METRIC,
    bifrost_execution::diagnostics::TWO_PASS_ADMITTED_KEYS_METRIC,
    bifrost_execution::diagnostics::TWO_PASS_ELIMINATED_ROWS_METRIC,
    bifrost_execution::diagnostics::TWO_PASS_DECLINED_METRIC,
    bifrost_execution::diagnostics::TOPK_PAYLOAD_ROWS_GATHERED_METRIC,
    bifrost_execution::diagnostics::UNORDERED_LIMIT_LOCKED_GROUPS_METRIC,
];

/// Plans Q11 through the production provider over one proven and one
/// NULL-holding file, fuses it, and executes it to completion, returning the
/// executed fused root whose metrics a query profile folds.
///
/// # Errors
///
/// Returns a fixture, planning, or execution error.
async fn executed_q11_fused_root() -> DataFusionResult<Arc<dyn ExecutionPlan>> {
    let (_dir, ctx) = q11_oracle_table(&[(false, 0..9_000), (true, 9_000..9_400)]).await?;
    let plan = ctx.sql(Q11_FILTERED_SQL).await?.create_physical_plan().await?;
    let fused = bifrost_execution::fused::fuse_vortex_plans(plan);
    let rows: usize = datafusion::physical_plan::collect(Arc::clone(&fused), ctx.task_ctx())
        .await?
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    assert_eq!(rows, 10);
    Ok(fused)
}

/// Sums every `Count` metric named `name` across `plan`'s tree: the
/// published counters execution's work budgets are stated against.
fn published_count(plan: &dyn ExecutionPlan, name: &str) -> u64 {
    let own: u64 = plan.metrics().map_or(0, |metrics| {
        metrics
            .iter()
            .filter_map(|metric| match metric.value() {
                datafusion::physical_plan::metrics::MetricValue::Count { name: n, count }
                    if n.as_ref() == name =>
                {
                    Some(u64::try_from(count.value()).unwrap_or(u64::MAX))
                }
                _ => None,
            })
            .sum()
    });
    plan.children()
        .iter()
        .fold(own, |total, child| total + published_count(child.as_ref(), name))
}

/// With work diagnostics opted in, the production `QueryProfile::fold_root`
/// settles exactly the substrate and work-diagnostic counters a real fused
/// query published, so execution's work budgets, stated on those published
/// counters, are the budgets Oracle's profile reports.
///
/// # Errors
///
/// Returns a fixture, planning, or execution error.
///
/// # Panics
///
/// Panics if any folded counter differs from the published one, or the query
/// opened no file.
#[tokio::test]
async fn query_profile_folds_a_real_fused_query_exactly() -> DataFusionResult<()> {
    use bifrost_execution::diagnostics as d;

    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fused = executed_q11_fused_root().await?;
    let profile = crate::oracle::profile::QueryProfile::with_options(true, true);
    profile.fold_root(fused.as_ref());
    let snap = profile.substrate_snapshot();
    let published = |name| published_count(fused.as_ref(), name);
    assert!(snap.files_opened > 0, "the fused query opened its files");
    assert_eq!(snap.scans_built, published(d::SCANS_BUILT_METRIC));
    assert_eq!(snap.files_opened, published(d::FILES_OPENED_METRIC));
    assert_eq!(snap.segments_scanned, published(d::SEGMENTS_SCANNED_METRIC));
    assert_eq!(snap.bytes_read, published(d::BYTES_READ_METRIC));
    assert_eq!(snap.hashes_computed, published(d::HASHES_COMPUTED_METRIC));
    assert_eq!(
        snap.dict_slices_materialized,
        published(d::DICT_SLICES_MATERIALIZED_METRIC)
    );
    assert_eq!(
        profile.work_diagnostic_counts(),
        (
            published(d::GENERIC_DECODE_SPANS_METRIC),
            published(d::FULL_STRING_FALLBACK_ROWS_METRIC),
            published(d::TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
            published(d::CODE_DOMAIN_ROWS_METRIC),
        )
    );
    Ok(())
}

/// An ordinary `metrics` recorder alone enables and emits the query profile
/// for a real fused query, but neither the executed plan nor the emitted
/// profile carries a work-diagnostic counter without explicit opt-in.
///
/// # Panics
///
/// Panics if the query fails, the profile is not emitted exactly once, or
/// any work-diagnostic counter is published or emitted.
#[test]
fn ordinary_metrics_recorder_emits_no_work_diagnostics_for_a_real_query() {
    let _off_guard = crate::oracle::profile::lock_work_diagnostics_off_for_test();
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current-thread test runtime");
    let fused = metrics::with_local_recorder(&recorder, || {
        rt.block_on(async {
            let fused = executed_q11_fused_root().await.expect("Q11 executes");
            let profile = crate::oracle::profile::QueryProfile::new_if_enabled()
                .expect("an ordinary metrics recorder enables the query profile");
            profile.fold_root(fused.as_ref());
            drop(profile);
            fused
        })
    });
    let counters = recorder.snapshot().counters;
    assert_eq!(
        counters.get("oracle_query_profiles_total").copied(),
        Some(1),
        "the ordinary recorder still receives one profile: {counters:?}"
    );
    for name in WORK_DIAGNOSTIC_METRICS {
        assert_eq!(
            published_count(fused.as_ref(), name),
            0,
            "{name} published without opt-in"
        );
        assert!(
            !counters.keys().any(|key| key.contains(name)),
            "{name} emitted without opt-in: {counters:?}"
        );
    }
}

/// Exercises the real `OracleTableProvider::set_hll_demand` ->
/// `OracleTableProvider::resolve_exact_persisted_statistics` binding path over
/// files whose registers cannot be read from the provider's store.
///
/// A provider that asks for registers keeps its footer statistics and marks
/// its sizing cold; one that asks for none stays warm. Removing
/// `provider.set_hll_demand(...)` makes the extrema provider default to
/// `AllProjected`, ask for registers, and fail the test.
///
/// # Panics
///
/// Panics if extrema demand asks for registers, or a demand that could not be
/// met is reported as complete.
#[tokio::test]
async fn provider_bound_hll_demand_skips_hll_for_extrema_and_reports_unread_registers() {
    let tenant = DataTenantId::new_v7();
    let (table, write_schema) = projection_table_and_schema().await;
    let batch = exact_stats_batch(&write_schema, &[Some(10)], &[1_700_000_000_000_000]);
    let (_dir, objects, _log, snapshot) = exact_stats_fixture(true, &[(tenant, batch)]);

    let k_schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)]));
    let (files, planned) =
        crate::oracle::exec::provider::p0_stats_propagation_tests::build_two_file_hll_fixture(
            &k_schema,
        );

    let ctx = datafusion::prelude::SessionContext::new();
    let mem = datafusion::datasource::MemTable::try_new(
        Arc::clone(&k_schema),
        vec![vec![RecordBatch::new_empty(Arc::clone(&k_schema))]],
    )
    .expect("mem table");
    ctx.register_table("t", Arc::new(mem)).expect("register");
    let extrema_lp = ctx
        .state()
        .create_logical_plan("SELECT MIN(k), MAX(k) FROM t")
        .await
        .expect("extrema lp");
    let grouped_lp = ctx
        .state()
        .create_logical_plan("SELECT k, COUNT(*) FROM t GROUP BY k")
        .await
        .expect("grouped lp");

    // 1. Provider bound with extrema-only logical plan issues ZERO HLL reads.
    let provider_extrema =
        spans_provider(table.clone(), Arc::clone(&snapshot), Arc::clone(&objects), tenant).await;
    provider_extrema.set_hll_demand(
        crate::oracle::exec::OwnedHllUnionDemand::from_logical_plan(&extrema_lp, |_| true),
    );
    let (stats_opt, _) = provider_extrema
        .resolve_exact_persisted_statistics(&files, &planned, &k_schema)
        .await
        .expect("extrema-bound provider must not touch HLL segments");
    let stats = stats_opt.expect("exact footer stats");
    assert_eq!(stats.num_rows, datafusion::common::stats::Precision::Exact(8_192));
    assert_eq!(
        stats.column_statistics[0].min_value,
        datafusion::common::stats::Precision::Exact(datafusion::scalar::ScalarValue::Int64(Some(0)))
    );
    assert_eq!(
        stats.column_statistics[0].max_value,
        datafusion::common::stats::Precision::Exact(datafusion::scalar::ScalarValue::Int64(Some(
            8_191
        )))
    );
    assert!(!provider_extrema.had_cold_sizing(), "extrema ask for no registers");

    // 2. Provider bound with grouped logical plan demands HLL for `k`.
    let provider_grouped =
        spans_provider(table.clone(), Arc::clone(&snapshot), Arc::clone(&objects), tenant).await;
    provider_grouped.set_hll_demand(
        crate::oracle::exec::OwnedHllUnionDemand::from_logical_plan(&grouped_lp, |_| true),
    );
    let (grouped_stats, _) = provider_grouped
        .resolve_exact_persisted_statistics(&files, &planned, &k_schema)
        .await
        .expect("unread registers leave footer statistics usable");
    assert_eq!(
        grouped_stats.expect("footer stats").num_rows,
        datafusion::common::stats::Precision::Exact(8_192)
    );
    assert!(provider_grouped.had_cold_sizing(), "grouping asks for `k`'s registers");

    // 3. Unbound provider defaults to AllProjected -> proves set_hll_demand is load-bearing.
    let provider_unbound = spans_provider(table, snapshot, objects, tenant).await;
    provider_unbound
        .resolve_exact_persisted_statistics(&files, &planned, &k_schema)
        .await
        .expect("unread registers leave footer statistics usable");
    assert!(provider_unbound.had_cold_sizing(), "an unbound provider asks for every register");
}

/// Overwrites the on-disk `wyrd.ndv.v1` (`WHL2`) segment bytes for `column` in
/// `path` with `0xFF`, returning the segment's `zstd_uncompressed_len`.
fn corrupt_column_ndv_segment_on_disk(path: &std::path::Path, column: &str) -> u32 {
    use bifrost_storage::vortex::ndv::{WyrdNdvLayoutState, try_find_column_ndv_data};
    use vortex::file::OpenOptionsSessionExt as _;
    use vortex::io::runtime::BlockingRuntime as _;

    let session_vx = bifrost_storage::vortex::bifrost_session(
        vortex::io::runtime::current::CurrentThreadRuntime::new().handle(),
    );
    let mut raw = std::fs::read(path).expect("read sealed vortex file");
    let opened = session_vx
        .open_options()
        .open_buffer(vortex::buffer::ByteBuffer::from(raw.clone()))
        .expect("open sealed vortex file");
    let ndv = try_find_column_ndv_data(opened.footer(), column)
        .expect("inspect ndv layout")
        .expect("column must carry wyrd.ndv.v1");
    let WyrdNdvLayoutState::Valid(data) = ndv else {
        panic!("expected valid wyrd.ndv.v1 layout");
    };
    let seg_idx = usize::try_from(*data.segment()).expect("segment index");
    let spec = opened.footer().segment_map()[seg_idx];
    let start = usize::try_from(spec.offset).expect("offset");
    let end = start + usize::try_from(spec.length).expect("length");
    raw[start..end].fill(0xFF);
    std::fs::write(path, &raw).expect("write corrupted HLL bytes");
    data.zstd_uncompressed_len()
}

/// P0.1 end-to-end production-wiring witness: runs real `Oracle::plan_logical`
/// -> `Oracle::plan_physical` (ZERO manual `set_hll_demand` calls) against two
/// sealed Vortex files whose on-disk `wyrd.ndv.v1` (`WHL2`) segment bytes for
/// `duration_ms` have been corrupted.
///
/// - `SELECT MIN(duration_ms), MAX(duration_ms)` succeeds with zero HLL reads
///   because `Oracle::plan_logical_cached` binds `OwnedHllUnionDemand` onto
///   every plan provider; reverting `bind_hll_demand_to_plan_providers` causes
///   this query to read the corrupted HLL segment and FAIL.
/// - `SELECT duration_ms, COUNT(*) ... GROUP BY duration_ms` demands HLL union
///   on `duration_ms`, reads the corrupted `WHL2` bytes, and propagates the
///   exact `WHL2` corruption error.
#[tokio::test]
async fn oracle_logical_to_physical_plan_skips_hll_for_extrema_and_reads_for_group_by() {
    use datafusion::sql::parser::DFParser;

    let tenant = DataTenantId::new_v7();
    let (table, write_schema) = projection_table_and_schema().await;
    let batch_a = exact_stats_batch(
        &write_schema,
        &[Some(10), Some(20), Some(30)],
        &[
            1_700_000_000_000_000,
            1_700_000_000_001_000,
            1_700_000_000_002_000,
        ],
    );
    let batch_b = exact_stats_batch(
        &write_schema,
        &[Some(40), Some(50), Some(60)],
        &[
            1_700_000_000_003_000,
            1_700_000_000_004_000,
            1_700_000_000_005_000,
        ],
    );
    let (dir, objects, _log, snapshot) =
        exact_stats_fixture(true, &[(tenant, batch_a), (tenant, batch_b)]);

    let mut corrupted_zstd_len = 0_u32;
    for idx in 0..2 {
        let path = dir.path().join(format!("tenant/spans/part-{idx}.vortex"));
        corrupted_zstd_len = corrupt_column_ndv_segment_on_disk(&path, "duration_ms");
    }

    let parse_stmt = |sql: &str| {
        DFParser::parse_sql(sql)
            .expect("parse sql")
            .pop_front()
            .expect("statement")
    };
    let context = exact_stats_context(tenant);

    // 1. Extrema query through real Oracle::plan_logical -> Oracle::plan_physical
    //    must bind empty HLL demand automatically and succeed without touching HLL.
    let session_extrema = fixture_session();
    let provider_extrema =
        spans_provider(table.clone(), Arc::clone(&snapshot), Arc::clone(&objects), tenant).await;
    session_extrema
        .register_table("spans", Arc::new(provider_extrema))
        .expect("register spans");
    let logical_extrema = crate::oracle::Oracle::plan_logical(
        &session_extrema,
        &context,
        &parse_stmt("SELECT MIN(duration_ms), MAX(duration_ms) FROM spans"),
        &[],
        None,
    )
    .await
    .expect("plan logical extrema");
    let physical_extrema = crate::oracle::Oracle::plan_physical(&session_extrema, &logical_extrema)
        .await
        .expect("extrema physical planning must skip corrupted HLL segment");
    let extrema_str = datafusion::physical_plan::displayable(physical_extrema.as_ref())
        .indent(false)
        .to_string();
    assert!(
        extrema_str.contains("DataSourceExec") || extrema_str.contains("PlaceholderRowExec"),
        "unexpected extrema plan: {extrema_str}"
    );

    // 2. Grouped query through real Oracle::plan_logical -> Oracle::plan_physical
    //    demands HLL union for `duration_ms` and propagates the exact WHL2 error.
    let session_grouped = fixture_session();
    let provider_grouped = spans_provider(table, snapshot, objects, tenant).await;
    session_grouped
        .register_table("spans", Arc::new(provider_grouped))
        .expect("register spans");
    let logical_grouped = crate::oracle::Oracle::plan_logical(
        &session_grouped,
        &context,
        &parse_stmt("SELECT duration_ms, COUNT(*) FROM spans GROUP BY duration_ms"),
        &[],
        None,
    )
    .await
    .expect("plan logical grouped");
    let grouped_err = crate::oracle::Oracle::plan_physical(&session_grouped, &logical_grouped)
        .await
        .expect_err("grouped physical planning must read HLL segment and propagate corruption");
    let mut err_chain = grouped_err.to_string();
    let mut source = std::error::Error::source(&grouped_err);
    while let Some(s) = source {
        err_chain.push_str(" | ");
        err_chain.push_str(&s.to_string());
        source = s.source();
    }
    let expected_msg = if corrupted_zstd_len > 0 {
        "corrupt Zstd-wrapped WHL2 HLL segment"
    } else {
        "invalid WHL2 HLL magic"
    };
    assert!(
        err_chain.contains(expected_msg),
        "expected WHL2 corruption error ({expected_msg:?}) in error chain: {err_chain}"
    );
}

/// Proves that a specialized Q23 late-materialization [`VortexTopKScanExec`]
/// over an Oracle provider's predicated [`VortexSource`], registered with
/// [`OracleQueryScanStats::from_plan`], reports exact local
/// `physical_rows_scanned` after [`OracleQueryScanStats::finalize`] matching
/// independently collected output rows, both with a nonzero `OFFSET` and on a
/// zero-result control.
///
/// # Errors
///
/// Returns a fixture, planning, or execution error.
///
/// # Panics
///
/// Panics if the operator does not select the specialized Q23 branch or if
/// `OracleQueryScanStats::physical_rows_scanned` disagrees with collected rows.
#[tokio::test]
async fn q23_late_mat_populates_oracle_scan_stats_physical_rows_scanned() -> DataFusionResult<()> {
    use arrow::compute::SortOptions;
    use bifrost_execution::fused::VortexTopKScanExec;
    use datafusion::physical_expr::expressions::Column;
    use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};

    let (_dir, ctx) = q11_oracle_table(&[(false, 0..256), (false, 256..512)]).await?;

    for (sql, expected_rows) in [
        (
            r#"SELECT "UserID", "MobilePhoneModel" FROM t WHERE "UserID" > 10"#,
            2_usize,
        ),
        (
            r#"SELECT "UserID", "MobilePhoneModel" FROM t WHERE "UserID" = 9223372036854775807"#,
            0_usize,
        ),
    ] {
        let scan_plan = ctx.sql(sql).await?.create_physical_plan().await?;
        let mut found = None;
        scan_plan.apply(|node| {
            if found.is_none()
                && let Some(dse) = node.downcast_ref::<DataSourceExec>()
                && let Some(fsc) = dse.data_source().downcast_ref::<FileScanConfig>()
                && let Some(vs) = fsc.file_source().downcast_ref::<VortexSource>()
            {
                found = Some((fsc.clone(), vs.clone()));
            }
            Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
        })?;
        let (fsc, vs) = found.expect("predicated Oracle scan must contain VortexSource");
        let scan_schema = fsc.projected_schema()?;
        let user_id_idx = scan_schema.index_of("UserID")?;
        let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("UserID", user_id_idx)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        )])
        .expect("sort ordering");
        let topk = Arc::new(
            VortexTopKScanExec::try_new_for_test(sort_exprs, 1, 2, fsc, vs, scan_schema, None)
                .expect("specialized Q23 VortexTopKScanExec must construct"),
        );
        assert!(
            topk.uses_q23_late_mat(),
            "operator must execute specialized Q23 late-materialization branch: {sql}"
        );

        let plan: Arc<dyn ExecutionPlan> = topk;
        let mut stats = OracleQueryScanStats::from_plan(plan.as_ref());
        let batches = datafusion::physical_plan::collect(Arc::clone(&plan), ctx.task_ctx()).await?;
        let actual_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
        stats.finalize();

        assert_eq!(actual_rows, expected_rows, "collected rows mismatch: {sql}");
        assert_eq!(
            stats.physical_rows_scanned,
            Some(u64::try_from(actual_rows).expect("rows fit u64")),
            "OracleQueryScanStats::physical_rows_scanned must match collected rows: {sql}"
        );
    }
    Ok(())
}
