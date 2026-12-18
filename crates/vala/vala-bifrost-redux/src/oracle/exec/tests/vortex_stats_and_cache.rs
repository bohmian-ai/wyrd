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
    Arc<super::super::vortex_scan::tests::ReadLog>,
    Arc<crate::catalog::CachedPinnedSnapshot>,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root_url = format!("file://{}", dir.path().display());
    let log = Arc::new(super::super::vortex_scan::tests::ReadLog::default());
    let log_for_store = Arc::clone(&log);
    let storage = crate::storage::BifrostStorage::for_test(dir.path(), with_metadata_cache);
    let storage = Arc::into_inner(storage)
        .expect("unique test storage")
        .with_objects_for_test(|inner| {
            Arc::new(super::super::vortex_scan::tests::LoggedStore {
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

/// Builds a projection-fixture `RecordBatch` with explicit `duration_ms`
/// (nullable) and `event_time` values.
///
/// # Panics
///
/// Panics if `durations` and `times` have different lengths or fail Arrow
/// `RecordBatch` validation against `schema`.
fn exact_stats_batch(schema: &SchemaRef, durations: &[Option<i64>], times: &[i64]) -> RecordBatch {
    let n = durations.len();
    let payloads: Vec<&str> = (0..n).map(|_| "payload").collect();
    let statuses: Vec<&str> = (0..n).map(|_| "STATUS_CODE_OK").collect();
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(StringArray::from(payloads)) as ArrayRef,
            Arc::new(Int64Array::from(durations.to_vec())) as ArrayRef,
            Arc::new(StringArray::from(statuses)) as ArrayRef,
            Arc::new(TimestampMicrosecondArray::from(times.to_vec()).with_timezone("+00:00"))
                as ArrayRef,
        ],
    )
    .expect("fixture batch")
}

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
    let Some(proved) = super::hot_files::with_zero_null_proofs(Some(base), &schema, footer) else {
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
    let Some(proved) = super::hot_files::with_zero_null_proofs(None, &schema, footer) else {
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
    footers: &[Option<Arc<super::super::vortex_scan::CachedOpenedVortexFile>>],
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

/// Extracts the single [`crate::oracle::fused::top_k_scan::PartSortEvidence`]
/// attached to the first `PartitionedFile` inside a `DataSourceExec`.
///
/// # Panics
///
/// Panics if `plan` is not a `DataSourceExec` backed by a `FileScanConfig`
/// carrying a `PartitionedFile` with `PartSortEvidence`.
fn extract_single_sort_evidence(
    plan: &Arc<dyn ExecutionPlan>,
) -> crate::oracle::fused::top_k_scan::PartSortEvidence {
    let exec = (plan.as_ref() as &dyn std::any::Any)
        .downcast_ref::<DataSourceExec>()
        .expect("plan must be DataSourceExec");
    let cfg = (exec.data_source().as_ref() as &dyn std::any::Any)
        .downcast_ref::<FileScanConfig>()
        .expect("data source must be FileScanConfig");
    let file = cfg
        .file_groups
        .iter()
        .flat_map(FileGroup::iter)
        .next()
        .expect("plan must contain one PartitionedFile");
    file.extensions
        .get::<crate::oracle::fused::top_k_scan::PartSortEvidence>()
        .expect("PartitionedFile must carry PartSortEvidence")
        .clone()
}

/// Builds a wide multi-granule [`PreparedFileIndex`] fixture (`> 1 MiB`) for
/// pointer-sharing and budget tests.
///
/// # Panics
///
/// Panics if integer range conversions overflow.
fn build_wide_prepared_index(num_columns: u32, granules_per_col: usize) -> PreparedFileIndex {
    let wide_columns: Vec<PreparedColumnStats> = (1..=num_columns)
        .map(|col_id| {
            let granules: Vec<GranuleStats> = (0..granules_per_col)
                .map(|g| {
                    let start = u64::try_from(g * 8_192).expect("start fits u64");
                    let end = start + 8_192;
                    let lo = i64::try_from(g * 100).expect("lo fits i64");
                    let hi = lo + 99;
                    GranuleStats {
                        row_range: (start, end),
                        min: Some(StatScalar::I64(lo)),
                        max: Some(StatScalar::I64(hi)),
                        non_null: Some(8_192),
                        null_count: Some(0),
                        nan_count: None,
                        sum_i128: Some(i128::from(lo) * 8_192),
                        sum_overflow: false,
                        dict_code_range: None,
                        exact: true,
                    }
                })
                .collect();
            PreparedColumnStats {
                col_id,
                file_stats: GranuleStats {
                    row_range: (0, u64::try_from(granules_per_col * 8_192).expect("rows")),
                    min: Some(StatScalar::I64(0)),
                    max: Some(StatScalar::I64(
                        i64::try_from(granules_per_col * 100).expect("hi"),
                    )),
                    non_null: Some(u32::try_from(granules_per_col * 8_192).expect("nn")),
                    null_count: Some(0),
                    nan_count: None,
                    sum_i128: None,
                    sum_overflow: false,
                    dict_code_range: None,
                    exact: true,
                },
                granules,
            }
        })
        .collect();
    PreparedFileIndex {
        row_count: u64::try_from(granules_per_col * 8_192).expect("row_count"),
        granule_rows: 8_192,
        columns: wide_columns,
    }
}

/// Attaches a single ascending `SortOrder` (id 1) to `base_snapshot` for
/// `location`.
///
/// # Panics
///
/// Panics if `base_snapshot` is not uniquely owned or the sort order fails
/// validation.
fn attach_fixture_sort_order(
    base_snapshot: Arc<crate::catalog::CachedPinnedSnapshot>,
    location: &str,
) -> Arc<crate::catalog::CachedPinnedSnapshot> {
    let sort_order = iceberg::spec::SortOrder::builder()
        .with_order_id(1)
        .with_sort_field(
            iceberg::spec::SortField::builder()
                .source_id(1)
                .transform(iceberg::spec::Transform::Identity)
                .direction(iceberg::spec::SortDirection::Ascending)
                .null_order(iceberg::spec::NullOrder::Last)
                .build(),
        )
        .build_unbound()
        .expect("valid sort order");
    let mut snapshot = Arc::into_inner(base_snapshot).expect("unique test snapshot");
    snapshot.sort_orders.insert(1, sort_order);
    snapshot.file_sort_order_ids.insert(location.to_owned(), 1);
    Arc::new(snapshot)
}

/// Verifies every plan in `plans` shares pointer-identical `PreparedFileIndex`,
/// `columns`, and `granules` backing with `expected`.
///
/// # Panics
///
/// Panics if any plan lacks `PreparedFileIndex` or copied any backing vector.
fn assert_shared_prepared_index_plans(
    plans: &[Arc<dyn ExecutionPlan>],
    expected: &PreparedFileIndex,
    branch: &str,
) {
    for plan in plans {
        let evidence = extract_single_sort_evidence(plan);
        let idx = evidence
            .prepared_index
            .as_ref()
            .unwrap_or_else(|| panic!("{branch} must attach PreparedFileIndex"));
        assert!(
            std::ptr::eq(idx.as_index(), expected),
            "{branch} must share pointer-identical PreparedFileIndex"
        );
        assert!(
            std::ptr::eq(idx.columns.as_ptr(), expected.columns.as_ptr()),
            "{branch} must not copy PreparedColumnStats vec"
        );
        assert!(
            std::ptr::eq(
                idx.columns[0].granules.as_ptr(),
                expected.columns[0].granules.as_ptr(),
            ),
            "{branch} must not copy GranuleStats vec"
        );
    }
}

/// Fixture owning the storage, caches, snapshot, and tenant identities for
/// [`prepared_index_shared_owner_budget`].
struct PreparedIndexBudgetHarness {
    /// Temporary warehouse directory kept alive for `objects`.
    _dir: tempfile::TempDir,
    /// Projection fixture Iceberg table.
    table: iceberg::table::Table,
    /// Arrow write schema for `table`.
    schema: SchemaRef,
    /// Warehouse Iceberg storage with metadata and immutable file caches.
    objects: Arc<BifrostIcebergStorage>,
    /// Snapshot carrying sort order metadata for `hot_file`.
    snapshot: Arc<crate::catalog::CachedPinnedSnapshot>,
    /// Single sealed file under test.
    hot_file: HotFileSource,
    /// Warehouse-relative path for `hot_file`.
    rel_path: String,
    /// Owner tenant for the admitted index.
    tenant_a: DataTenantId,
    /// Foreign tenant verifying strict tenant isolation.
    tenant_b: DataTenantId,
    /// Cache key for `tenant_a`'s prepared index.
    key_a: PreparedIndexKey,
    /// Retained byte size of the wide prepared index fixture.
    index_retained_bytes: usize,
}

impl PreparedIndexBudgetHarness {
    /// Column count for the realistic-scale wide index fixture.
    const NUM_COLUMNS: u32 = 64;
    /// Granule count per column for the wide index fixture.
    const GRANULES_PER_COL: usize = 256;
    /// Number of repeated scans measured per lookup branch.
    const REPEATED_SCANS: usize = 8;

    /// Constructs the shared prepared-index budget fixture.
    ///
    /// # Panics
    ///
    /// Panics if fixture construction fails or the wide index is `<= 1 MiB`.
    async fn new() -> Self {
        let tenant_a = DataTenantId::new_v7();
        let tenant_b = DataTenantId::new_v7();
        let (table, schema) = projection_table_and_schema().await;
        let batch = exact_stats_batch(&schema, &[Some(10), Some(20)], &[1_000, 2_000]);
        let (dir, objects, _, base_snapshot) = exact_stats_fixture(true, &[(tenant_a, batch)]);
        let data_file = &base_snapshot.data_files[0];
        let location = data_file.data_file_path.clone();
        let size_bytes = usize::try_from(data_file.file_size_in_bytes).expect("size fits usize");
        let record_count = data_file.record_count;
        let rel_path = objects.relativize(&location).expect("relativize location");
        let snapshot = attach_fixture_sort_order(base_snapshot, &location);
        let hot_file = HotFileSource {
            location,
            size_bytes,
            row_count: Some(record_count),
            event_time: unusable_event_time(),
        };
        let index_retained_bytes =
            build_wide_prepared_index(Self::NUM_COLUMNS, Self::GRANULES_PER_COL).retained_bytes();
        assert!(
            index_retained_bytes > 1024 * 1024,
            "fixture PreparedFileIndex must be realistic multi-granule scale (>1 MiB), got {index_retained_bytes}"
        );
        let key_a = PreparedIndexKey {
            tenant_id: tenant_a,
            object: ObjectIdentity::from_path(&rel_path, None),
        };
        Self {
            _dir: dir,
            table,
            schema,
            objects,
            snapshot,
            hot_file,
            rel_path,
            tenant_a,
            tenant_b,
            key_a,
            index_retained_bytes,
        }
    }

    /// Builds a single scan plan bound to `tenant` over `self.hot_file`.
    ///
    /// # Panics
    ///
    /// Panics if `hot_file_scan_with_statistics` fails.
    fn build_scan(&self, tenant: DataTenantId) -> Arc<dyn ExecutionPlan> {
        let hot_objects = HotObjects::Warehouse(Arc::clone(&self.objects));
        let options = Arc::new(ConfigOptions::default());
        let source: Arc<dyn FileSource> = Arc::new(ParquetSource::new(Arc::clone(&self.schema)));
        hot_file_scan_with_statistics(
            source,
            vec![self.hot_file.clone()],
            &hot_objects,
            &self.schema,
            None,
            &options,
            (Some(1), None, Some(self.snapshot.as_ref()), Some(tenant), &[]),
        )
        .expect("hot_file_scan_with_statistics")
    }

    /// Admits a fresh wide `PreparedFileIndex` for `tenant_a` into
    /// `immutable_file_cache` and returns its charged entry.
    ///
    /// # Panics
    ///
    /// Panics if the index is not admitted as `CacheOutcome::Cached`.
    fn admit_wide_index(&self) -> Arc<crate::storage::file_cache::ChargedEntry<PreparedFileIndex>> {
        let file_cache = self
            .objects
            .storage()
            .immutable_file_cache()
            .expect("test storage must enable immutable_file_cache");
        let outcome = file_cache
            .get_or_insert_prepared_index::<std::convert::Infallible>(
                self.key_a,
                self.index_retained_bytes,
                || {
                    Ok(build_wide_prepared_index(
                        Self::NUM_COLUMNS,
                        Self::GRANULES_PER_COL,
                    ))
                },
            )
            .expect("admit wide PreparedFileIndex");
        match outcome {
            crate::storage::file_cache::CacheOutcome::Cached(entry) => entry,
            crate::storage::file_cache::CacheOutcome::Uncached(_) => {
                panic!("wide PreparedFileIndex must be admitted into ImmutableFileCache");
            }
        }
    }

    /// Verifies Branch 2 (`immutable_file_cache` fallback): pointer-identical
    /// sharing, zero deep copies, tenant isolation, and metadata-resource
    /// charge retention across eviction until the final borrower drops.
    ///
    /// # Panics
    ///
    /// Panics if any sharing, allocation, tenant-isolation, or memory-charge
    /// invariant fails.
    fn assert_file_cache_branch_and_eviction(&self) {
        let storage = self.objects.storage();
        let metadata_cache = storage.metadata_cache().expect("metadata_cache");
        let file_cache = storage
            .immutable_file_cache()
            .expect("immutable_file_cache");
        let metadata_resources = storage.metadata_resources().expect("metadata_resources");

        let charged_entry = self.admit_wide_index();
        let expected_index_charge =
            u64::try_from(charged_entry.retained_bytes()).expect("charge fits u64");
        assert!(
            charged_entry.is_reserved(),
            "admitted PreparedFileIndex must hold an active OracleMetadataResources reservation"
        );
        assert_eq!(
            metadata_resources.process_memory_used_bytes(),
            expected_index_charge,
            "OracleMetadataResources must reflect the admitted PreparedFileIndex charge"
        );
        assert!(
            super::super::vortex_scan::try_get_cached_vortex_file(
                metadata_cache,
                &self.rel_path,
                self.tenant_a,
                u64::try_from(self.hot_file.size_bytes).expect("size u64"),
            )
            .is_none(),
            "metadata_cache must be empty before testing immutable_file_cache branch"
        );

        let (mut branch2_plans, branch2_allocs) =
            super::super::fused::test_support::count_thread_allocation_stats(|| {
                (0..Self::REPEATED_SCANS)
                    .map(|_| self.build_scan(self.tenant_a))
                    .collect::<Vec<_>>()
            });
        assert_shared_prepared_index_plans(
            &branch2_plans,
            charged_entry.value(),
            "immutable_file_cache branch",
        );
        assert!(
            branch2_allocs.allocated_bytes < self.index_retained_bytes / 4,
            "immutable_file_cache branch must perform 0 PreparedFileIndex deep copies across {} scans: allocated={} vs single_index={}",
            Self::REPEATED_SCANS,
            branch2_allocs.allocated_bytes,
            self.index_retained_bytes
        );

        let tenant_b_plan = self.build_scan(self.tenant_b);
        assert!(
            extract_single_sort_evidence(&tenant_b_plan)
                .prepared_index
                .is_none(),
            "tenant_b must not resolve tenant_a's PreparedFileIndex via immutable_file_cache"
        );
        drop(tenant_b_plan);

        let final_borrower = branch2_plans.pop().expect("at least one plan");
        drop(branch2_plans);
        drop(charged_entry);
        file_cache.clear();
        assert!(
            file_cache.get_prepared_index(&self.key_a).is_none(),
            "PreparedFileIndex must be evicted from ImmutableFileCache"
        );
        assert_eq!(
            metadata_resources.process_memory_used_bytes(),
            expected_index_charge,
            "OracleMetadataResources charge must survive cache eviction while a scan plan retains PartSortEvidence"
        );
        drop(final_borrower);
        assert_eq!(
            metadata_resources.process_memory_used_bytes(),
            0,
            "OracleMetadataResources charge must return to 0 once the final scan borrower drops"
        );
    }

    /// Verifies Branch 1 (`metadata_cache` hit) in isolation after clearing
    /// `immutable_file_cache`: pointer-identical sharing, zero deep copies,
    /// and strict tenant isolation.
    ///
    /// # Panics
    ///
    /// Panics if warming `metadata_cache`, pointer sharing, allocation bounds,
    /// or tenant isolation fails.
    async fn assert_metadata_cache_branch(&self) {
        let storage = self.objects.storage();
        let metadata_cache = storage.metadata_cache().expect("metadata_cache");
        let file_cache = storage
            .immutable_file_cache()
            .expect("immutable_file_cache");

        let charged_entry_b1 = self.admit_wide_index();
        let ctx = fixture_session();
        let provider = spans_provider(
            self.table.clone(),
            Arc::clone(&self.snapshot),
            Arc::clone(&self.objects),
            self.tenant_a,
        )
        .await;
        let planned = provider
            .planned_files(&ctx.state(), &[])
            .await
            .expect("planned_files");
        assert_eq!(planned.kept.len(), 1);
        drop(planned);

        let cached_opened = super::super::vortex_scan::try_get_cached_vortex_file(
            metadata_cache,
            &self.rel_path,
            self.tenant_a,
            u64::try_from(self.hot_file.size_bytes).expect("size u64"),
        )
        .expect("metadata_cache must hold opened Vortex file for tenant_a");
        cached_opened.attach_prepared_index(Arc::clone(&charged_entry_b1));
        assert!(
            std::ptr::eq(
                cached_opened
                    .prepared_index()
                    .expect("attached prepared index")
                    .value(),
                charged_entry_b1.value(),
            ),
            "metadata_cache entry must point to the exact charged PreparedFileIndex"
        );
        drop(cached_opened);

        file_cache.clear();
        assert!(
            file_cache.get_prepared_index(&self.key_a).is_none(),
            "immutable_file_cache must be empty before testing metadata_cache branch"
        );
        let (branch1_plans, branch1_allocs) =
            super::super::fused::test_support::count_thread_allocation_stats(|| {
                (0..Self::REPEATED_SCANS)
                    .map(|_| self.build_scan(self.tenant_a))
                    .collect::<Vec<_>>()
            });
        assert_shared_prepared_index_plans(
            &branch1_plans,
            charged_entry_b1.value(),
            "metadata_cache branch",
        );
        assert!(
            branch1_allocs.allocated_bytes < self.index_retained_bytes / 4,
            "metadata_cache branch must perform 0 PreparedFileIndex deep copies across {} scans: allocated={} vs single_index={}",
            Self::REPEATED_SCANS,
            branch1_allocs.allocated_bytes,
            self.index_retained_bytes
        );

        let tenant_b_plan = self.build_scan(self.tenant_b);
        assert!(
            extract_single_sort_evidence(&tenant_b_plan)
                .prepared_index
                .is_none(),
            "tenant_b must not resolve tenant_a's PreparedFileIndex via metadata_cache"
        );
    }
}

/// Repeated scan plan construction across BOTH `metadata_cache` and
/// `immutable_file_cache` lookup branches shares the exact pool-charged
/// [`crate::storage::file_cache::PreparedFileIndex`] backing with zero
/// granule-vector copies, preserves its `OracleMetadataResources` charge
/// across cache eviction until the final scan borrower drops, and isolates
/// prepared indexes strictly by tenant.
///
/// # Panics
///
/// Panics if fixture setup fails or any pointer-identity, allocation,
/// memory-charge, or tenant-isolation invariant is violated.
#[tokio::test]
async fn prepared_index_shared_owner_budget() {
    let harness = PreparedIndexBudgetHarness::new().await;
    harness.assert_file_cache_branch_and_eviction();
    harness.assert_metadata_cache_branch().await;
}
