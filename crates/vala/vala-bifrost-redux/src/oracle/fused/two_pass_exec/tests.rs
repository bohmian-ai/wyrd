use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::Duration;

use arrow::array::{
    Date32Array, Int16Array, Int64Array, RecordBatch, StringArray, StringViewArray,
    TimestampMicrosecondArray,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use bytes::Bytes;
use datafusion::catalog::Session;
use datafusion::datasource::listing::{FileRange, PartitionedFile};
use datafusion::datasource::memory::DataSourceExec;
use datafusion::datasource::object_store::ObjectStoreUrl;
use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
use datafusion::datasource::{TableProvider, TableType};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::physical_plan::metrics::MetricValue;
use datafusion::physical_plan::{ExecutionPlan, collect, displayable};
use datafusion::prelude::{Expr, SessionConfig, SessionContext};
use futures_util::StreamExt as _;
use object_store::ObjectStoreExt as _;
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use tokio::sync::{Barrier, Notify};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::QueryClass;

use super::*;
use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::oracle::bindings::{OracleExecutionGrant, bind_test_session};
use crate::oracle::exec::{HotFileSource, HotObjects, hot_file_scan};
use crate::oracle::fused::admission::{
    DomainCoverage, ExpressionFallibility, HavingClause, PrimaryOrderKind, ScalarKeyMembership,
    TwoPassEligibilityInput,
};
use crate::oracle::fused::fuse_vortex_plans;
use crate::oracle::fused::spec::AggregateOutputMode;
use crate::oracle::fused::test_support::ControlledObjectStore;
use crate::oracle::vortex_engine::planner::fuse_vortex_plans as fuse_vortex_engine_plans;
use crate::oracle::vortex_scan::{
    bind_plan_attempt_context, oracle_vortex_session, vortex_source_with_options,
};
use crate::resources::{OracleResources, OracleSessionShape};
use crate::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};
use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

/// Temporary local warehouse fixture backing two-pass Vortex parity tests.
struct ParityFixture {
    _dir: tempfile::TempDir,
    warehouse: Arc<BifrostIcebergStorage>,
}

impl ParityFixture {
    /// Creates an isolated local `BifrostIcebergStorage` rooted in a temp directory.
    ///
    /// # Panics
    ///
    /// Panics if temporary directory creation or local storage initialization fails.
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let oracle = OracleResources::for_test();
        let managed_bytes = oracle
            .snapshot()
            .expect("snapshot")
            .plan
            .managed_memory_bytes as u64;
        let policy =
            BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), managed_bytes, true)
                .expect("policy");
        let storage = BifrostStorage::new(
            &wyrd_storage::BackendConfig::Local {
                root: dir.path().to_path_buf(),
            },
            policy,
        )
        .expect("storage")
        .with_oracle_caches(&oracle.metadata())
        .expect("caches");
        let warehouse = Arc::new(BifrostIcebergStorage::new(
            Arc::new(storage),
            &format!("file://{}", dir.path().display()),
        ));
        Self {
            _dir: dir,
            warehouse,
        }
    }

    /// Writes `batch` as a Vortex file at `rel_path` in the fixture warehouse.
    ///
    /// # Panics
    ///
    /// Panics if Vortex serialization or object-store write fails.
    async fn write_vortex_batch(
        &self,
        tenant: DataTenantId,
        rel_path: &str,
        batch: &RecordBatch,
    ) -> (String, usize) {
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            batch.schema_ref(),
            rel_path,
            VortexWriterOptions {
                time_column: Some("ts"),
                two_layer_compact: false,
                ..VortexWriterOptions::default()
            },
        )
        .expect("writer");
        writer.write(batch).expect("write");
        let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish");
        let bytes = Bytes::from(raw_bytes);
        let size = bytes.len();
        self.warehouse
            .storage()
            .objects()
            .put(&ObjectPath::from(rel_path), bytes.into())
            .await
            .expect("put");
        (rel_path.to_owned(), size)
    }
}

/// Multi-file Vortex [`TableProvider`] backed by a test [`BifrostIcebergStorage`].
#[derive(Debug)]
struct MultiFileTable {
    schema: SchemaRef,
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    files: Vec<(String, usize)>,
    max_partitions: Option<usize>,
}

impl MultiFileTable {
    /// Registers this table under `name` on `ctx`.
    ///
    /// # Panics
    ///
    /// Panics if DataFusion table registration fails.
    fn register(self, ctx: &SessionContext, name: &str) {
        ctx.register_table(name, Arc::new(self)).expect("register");
    }
}

#[async_trait::async_trait]
impl TableProvider for MultiFileTable {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    async fn scan(
        &self,
        _state: &dyn Session,
        projection: Option<&[usize]>,
        _filters: &[Expr],
        _limit: Option<usize>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
            self.tenant,
            &self.schema,
            true,
            None,
        );
        let hot_files = self
            .files
            .iter()
            .map(|(location, size_bytes)| HotFileSource {
                location: location.clone(),
                size_bytes: *size_bytes,
                row_count: None,
                event_time: EventTimeStatistics::Unusable(EventTimeBoundsDefect::Missing),
            })
            .collect();
        let plan = hot_file_scan(
            source,
            hot_files,
            &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
            &self.schema,
            Some("ts"),
            &Arc::new(OracleSessionShape::for_test().config_options()),
            self.max_partitions,
        )?;
        if let Some(indices) = projection {
            let exprs: Vec<(Arc<dyn datafusion::physical_expr::PhysicalExpr>, String)> = indices
                .iter()
                .map(|&idx| {
                    let field = self.schema.field(idx);
                    (
                        Arc::new(Column::new(field.name(), idx))
                            as Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                        field.name().clone(),
                    )
                })
                .collect();
            return Ok(Arc::new(
                datafusion::physical_plan::projection::ProjectionExec::try_new(exprs, plan)?,
            ));
        }
        Ok(plan)
    }
}

/// Returns the shared 8-column schema used across two-pass parity fixtures.
fn parity_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("engine_id", DataType::Int16, false),
        Field::new("width", DataType::Int16, false),
        Field::new("height", DataType::Int16, false),
        Field::new("event_date", DataType::Date32, false),
        Field::new("user_id", DataType::Int64, true),
        Field::new("url", DataType::Utf8, false),
        Field::new("phrase", DataType::Utf8, false),
    ]))
}

/// Writes one parity Vortex file populated with `(user_id, url, phrase)` rows.
///
/// # Panics
///
/// Panics if batch construction or Vortex file writing fails.
async fn write_parity_file(
    fixture: &ParityFixture,
    tenant: DataTenantId,
    rel_path: &str,
    base_ts: i64,
    rows: &[(Option<i64>, &str, &str)],
) -> (String, usize) {
    let schema = parity_schema();
    let n = rows.len();
    let ts: Vec<i64> = (0..n)
        .map(|i| base_ts + i64::try_from(i).expect("row index fits i64"))
        .collect();
    let engine_id: Vec<i16> = (0..n)
        .map(|i| i16::try_from(i % 4).expect("mod 4 fits i16"))
        .collect();
    let width: Vec<i16> = vec![1920; n];
    let height: Vec<i16> = vec![1080; n];
    let event_date: Vec<i32> = vec![16_000; n];
    let user_id: Vec<Option<i64>> = rows.iter().map(|(u, _, _)| *u).collect();
    let url: Vec<&str> = rows.iter().map(|(_, u, _)| *u).collect();
    let phrase: Vec<&str> = rows.iter().map(|(_, _, p)| *p).collect();

    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(Int16Array::from(engine_id)),
            Arc::new(Int16Array::from(width)),
            Arc::new(Int16Array::from(height)),
            Arc::new(Date32Array::from(event_date)),
            Arc::new(Int64Array::from(user_id)),
            Arc::new(StringArray::from(url)),
            Arc::new(StringArray::from(phrase)),
        ],
    )
    .expect("build batch");

    fixture.write_vortex_batch(tenant, rel_path, &batch).await
}

/// Plans `sql` into a physical [`ExecutionPlan`] on `ctx`.
///
/// # Panics
///
/// Panics if SQL planning or physical plan creation fails.
async fn plan_sql(ctx: &SessionContext, sql: &str) -> Arc<dyn ExecutionPlan> {
    ctx.sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan")
}

/// Builds a [`TaskContext`] backed by `pool` and copying `ctx`'s session config.
///
/// # Panics
///
/// Panics if building the DataFusion runtime environment fails.
fn make_pool_task_ctx(
    ctx: &SessionContext,
    task_id: &str,
    pool: &Arc<dyn MemoryPool>,
) -> Arc<TaskContext> {
    let runtime = Arc::new(
        datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(pool))
            .build()
            .expect("runtime"),
    );
    Arc::new(TaskContext::new(
        None,
        task_id.to_owned(),
        ctx.copied_config(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        runtime,
    ))
}

/// Binds an analytical test grant and `pool` onto `plan` and collects its output.
///
/// # Errors
///
/// Returns any execution or memory-pool error produced while collecting `plan`.
async fn collect_fused_with_pool(
    plan: Arc<dyn ExecutionPlan>,
    target_partitions: usize,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
    bind_plan_attempt_context(
        plan.as_ref(),
        Some(grant.cancellation.clone()),
        Some(Arc::clone(pool)),
    );
    let task_ctx = bind_test_session(
        SessionConfig::new().with_target_partitions(target_partitions),
        Arc::clone(pool),
        grant,
    );
    collect(plan, task_ctx).await
}

/// Asserts that `actual` and `expected` format identically as pretty Arrow tables.
///
/// # Panics
///
/// Panics if formatting fails or the rendered tables differ.
fn assert_batches_pretty_eq(actual: &[RecordBatch], expected: &[RecordBatch], context: &str) {
    let expected_str = format!(
        "{}",
        arrow::util::pretty::pretty_format_batches(expected).expect("fmt expected")
    );
    let actual_str = format!(
        "{}",
        arrow::util::pretty::pretty_format_batches(actual).expect("fmt actual")
    );
    assert_eq!(actual_str, expected_str, "{context}");
}

/// Builds a standard complete-domain [`TwoPassAdmissionSpec`] for unit tests.
///
/// # Panics
///
/// Panics if the admission specification inputs fail validation.
fn default_two_pass_admission_spec(
    files: usize,
    limit: usize,
    offset: usize,
    secondary: SecondaryScalarOrder,
) -> TwoPassAdmissionSpec {
    TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
        output_mode: AggregateOutputMode::Single,
        domain_coverage: DomainCoverage::Complete,
        total_selected_files: files,
        total_selected_partitions: files,
        scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
        primary_order: PrimaryOrderKind::CountStarDesc,
        secondary_scalar_order: Some(secondary),
        having_clause: HavingClause::Absent,
        expression_fallibility: ExpressionFallibility::Infallible,
        limit,
        offset,
    })
    .expect("admission spec")
}

/// Sums all count metrics matching `metric_name` recursively across `plan`.
fn plan_metric_sum(plan: &dyn ExecutionPlan, metric_name: &str) -> u64 {
    let mut total = 0_u64;
    if let Some(metrics) = plan.metrics() {
        for m in metrics.iter() {
            if let MetricValue::Count { name, count } = m.value()
                && name.as_ref() == metric_name
            {
                total = total.saturating_add(count.value() as u64);
            }
        }
    }
    for child in plan.children() {
        total = total.saturating_add(plan_metric_sum(child.as_ref(), metric_name));
    }
    total
}

/// Extracts row `row` from a `Utf8` or `Utf8View` Arrow array as a `String`.
///
/// # Panics
///
/// Panics if `arr` is neither `StringArray` nor `StringViewArray`.
fn extract_str(arr: &dyn Array, row: usize) -> String {
    if let Some(a) = arr.as_any().downcast_ref::<StringArray>() {
        return a.value(row).to_owned();
    }
    if let Some(a) = arr.as_any().downcast_ref::<StringViewArray>() {
        return a.value(row).to_owned();
    }
    panic!("expected Utf8/Utf8View, got {:?}", arr.data_type());
}

/// Collects `(user_id, url, phrase, count)` tuples from result batches.
///
/// # Panics
///
/// Panics if column types do not match `(Int64, Utf8/Utf8View, Utf8/Utf8View, Int64)`.
fn collect_user_url_phrase_counts(
    batches: &[RecordBatch],
) -> Vec<(Option<i64>, String, String, i64)> {
    let mut out = Vec::new();
    for batch in batches {
        let users = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("Int64 user_id");
        let counts = batch
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("Int64 count");
        for row in 0..batch.num_rows() {
            let u = (!users.is_null(row)).then(|| users.value(row));
            out.push((
                u,
                extract_str(batch.column(1).as_ref(), row),
                extract_str(batch.column(2).as_ref(), row),
                counts.value(row),
            ));
        }
    }
    out
}

/// Asserts that `sql` declines `FusedTwoPassTopKExec` and falls back to `VortexAggregateExec`.
///
/// # Panics
///
/// Panics if `FusedTwoPassTopKExec` appears or `VortexAggregateExec` is absent.
async fn assert_declined_to_vortex_agg(ctx: &SessionContext, label: &str, sql: &str) {
    let plan = plan_sql(ctx, sql).await;
    let fused = fuse_vortex_engine_plans(fuse_vortex_plans(plan));
    let display = format!("{}", displayable(fused.as_ref()).indent(true));
    assert!(
        !display.contains("FusedTwoPassTopKExec"),
        "{label} must decline FusedTwoPassTopKExec, got:\n{display}"
    );
    assert!(
        display.contains("VortexAggregateExec"),
        "{label} must fall back to parallel VortexAggregateExec, got:\n{display}"
    );
}

/// Class A (Plan Admission + Rejection): proves real Vortex SQL plans
/// decline Q14/Q16/Q40/Q41 shapes back to parallel `VortexAggregateExec`,
/// while admitting genuinely profitable multi-varlen `(Int64, Utf8, Utf8)`.
#[tokio::test]
async fn class_a_plan_admission_declines_q14_q16_q40_q41_to_vortex_agg_and_admits_composite() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let file = write_parity_file(
        &fixture,
        tenant,
        "tenant/class_a.vortex",
        1_700_000_000_000_000,
        &[
            (Some(1), "u1", "p1"),
            (Some(1), "u1", "p1"),
            (Some(2), "u2", "p2"),
        ],
    )
    .await;

    let ctx = SessionContext::new();
    MultiFileTable {
        schema: parity_schema(),
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files: vec![file],
        max_partitions: None,
    }
    .register(&ctx, "t");

    // Unprofitable shapes MUST decline `FusedTwoPassTopKExec` and fall back
    // to `VortexAggregateExec`.
    for (label, sql) in [
        (
            "Q14",
            "SELECT engine_id, phrase, COUNT(*) AS c FROM t GROUP BY engine_id, phrase ORDER BY c DESC LIMIT 10",
        ),
        (
            "Q16",
            "SELECT user_id, phrase, COUNT(*) AS c FROM t GROUP BY user_id, phrase ORDER BY c DESC LIMIT 10",
        ),
        (
            "Q40",
            "SELECT user_id, event_date, COUNT(*) AS c FROM t GROUP BY user_id, event_date ORDER BY c DESC LIMIT 10 OFFSET 100",
        ),
        (
            "Q41",
            "SELECT width, height, COUNT(*) AS c FROM t GROUP BY width, height ORDER BY c DESC LIMIT 10 OFFSET 10000",
        ),
    ] {
        assert_declined_to_vortex_agg(&ctx, label, sql).await;
    }

    // Profitable multi-varlen shape MUST plan through `FusedTwoPassTopKExec`.
    let profitable_sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
                          FROM t \
                          GROUP BY user_id, url, phrase \
                          ORDER BY c DESC, user_id ASC \
                          LIMIT 2";
    let fused = fuse_vortex_plans(plan_sql(&ctx, profitable_sql).await);
    let display = format!("{}", displayable(fused.as_ref()).indent(true));
    assert!(
        display.contains("FusedTwoPassTopKExec"),
        "profitable (Int64, Utf8, Utf8) shape must admit FusedTwoPassTopKExec, got:\n{display}"
    );
}

/// Writes 4 Vortex files with shared winners and 2,048 losing singletons per file.
///
/// # Panics
///
/// Panics if writing any parity file fails.
async fn write_class_bc_files(
    fixture: &ParityFixture,
    tenant: DataTenantId,
) -> (Vec<(String, usize)>, u64) {
    let mut files = Vec::new();
    let mut total_rows = 0_u64;
    for f_idx in 0..4_i64 {
        // Shared winners across files: user 42 (count 8), user 7 (count 4), NULL (count 4).
        let mut rows: Vec<(Option<i64>, String, String)> = vec![
            (
                Some(42),
                "https://hot.example/a".to_owned(),
                "hot_phrase".to_owned(),
            ),
            (
                Some(42),
                "https://hot.example/a".to_owned(),
                "hot_phrase".to_owned(),
            ),
            (
                Some(7),
                "https://mid.example/b".to_owned(),
                "mid_phrase".to_owned(),
            ),
            (
                None,
                "https://null.example/n".to_owned(),
                "null_phrase".to_owned(),
            ),
        ];
        // 2048 unique non-linear losing singleton users per file so Vortex
        // encodes `user_id` with FastLanes BitPacked/FoR (`PreparedPrimitive`).
        for s in 0..2048_i64 {
            let uid = 10_000 + f_idx * 100_000 + ((s * 7919) % 50_003);
            rows.push((
                Some(uid),
                format!("https://loser.example/{uid}"),
                format!("loser_phrase_{uid}"),
            ));
        }
        total_rows += rows.len() as u64;
        let borrowed: Vec<(Option<i64>, &str, &str)> = rows
            .iter()
            .map(|(u, url, p)| (*u, url.as_str(), p.as_str()))
            .collect();
        let file = write_parity_file(
            fixture,
            tenant,
            &format!("tenant/class_bc_{f_idx}.vortex"),
            1_700_000_000_000_000 + f_idx * 1_000_000,
            &borrowed,
        )
        .await;
        files.push(file);
    }
    (files, total_rows)
}

/// Asserts Class C work-counter and Class B concurrency-overlap metrics for `fused`.
///
/// # Panics
///
/// Panics if any Pass-1 projection/prepared-tile, Pass-2 survivor-decode, or
/// worker-overlap counter violates expectations.
fn assert_class_bc_work_metrics(fused: &dyn ExecutionPlan, width: usize, total_rows: u64) {
    assert_eq!(
        plan_metric_sum(fused, TWO_PASS_PASS1_PROJECTED_COLS_METRIC),
        1,
        "Pass 1 must project ONLY the single scalar column"
    );
    assert!(
        plan_metric_sum(fused, TWO_PASS_PASS1_PREPARED_TILES_METRIC) > 0,
        "Pass 1 must consume PreparedPrimitive tiles on Int64 scalar key"
    );
    assert_eq!(
        plan_metric_sum(fused, TWO_PASS_PASS1_ARROW_FALLBACKS_METRIC),
        0,
        "Pass 1 must have zero Arrow fallbacks on prepared Int64 column"
    );
    let rejected_before_decode =
        plan_metric_sum(fused, TWO_PASS_PASS2_REJECTED_BEFORE_DECODE_METRIC);
    let decoded_composite = plan_metric_sum(fused, TWO_PASS_PASS2_DECODED_COMPOSITE_ROWS_METRIC);
    assert!(
        rejected_before_decode > 8_000,
        "Pass 2 must reject >8000 singleton rows before string decode, got {rejected_before_decode}"
    );
    assert!(
        decoded_composite < 64 && decoded_composite + rejected_before_decode == total_rows,
        "Pass 2 must decode ONLY surviving composite rows via Vortex take (decoded={decoded_composite}, rejected={rejected_before_decode}, total={total_rows})"
    );
    assert!(plan_metric_sum(fused, TWO_PASS_ADMITTED_KEYS_METRIC) > 0);
    assert!(plan_metric_sum(fused, TWO_PASS_ELIMINATED_ROWS_METRIC) > 0);
    if width == 4 {
        let peak_overlap = plan_metric_sum(fused, TWO_PASS_PEAK_CONCURRENT_WORKERS_METRIC);
        assert!(
            peak_overlap >= 2,
            "W=4 on multi_thread runtime across 4 files must overlap >= 2 concurrent workers, got {peak_overlap}"
        );
    }
}

/// Runs the Class B/C Top-K query at parallelism `width`, checking output and metrics.
///
/// # Panics
///
/// Panics if execution, output values, work counters, or memory settlement fail.
async fn run_class_bc_at_width(
    fixture: &ParityFixture,
    tenant: DataTenantId,
    files: &[(String, usize)],
    width: usize,
    total_rows: u64,
) -> Vec<(Option<i64>, String, String, i64)> {
    let sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
               FROM t \
               GROUP BY user_id, url, phrase \
               ORDER BY c DESC, user_id ASC \
               LIMIT 3";
    let ctx = SessionContext::new();
    MultiFileTable {
        schema: parity_schema(),
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files: files.to_vec(),
        max_partitions: Some(width),
    }
    .register(&ctx, "t");
    let fused = fuse_vortex_plans(plan_sql(&ctx, sql).await);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let batches = collect_fused_with_pool(Arc::clone(&fused), width, &pool)
        .await
        .expect("execute");
    let rows = collect_user_url_phrase_counts(&batches);
    assert_eq!(
        rows,
        vec![
            (
                Some(42),
                "https://hot.example/a".to_owned(),
                "hot_phrase".to_owned(),
                8
            ),
            (
                Some(7),
                "https://mid.example/b".to_owned(),
                "mid_phrase".to_owned(),
                4
            ),
            (
                None,
                "https://null.example/n".to_owned(),
                "null_phrase".to_owned(),
                4
            ),
        ],
        "width W={width} must produce exact Top-K output"
    );
    assert_class_bc_work_metrics(fused.as_ref(), width, total_rows);
    assert_eq!(pool.reserved(), 0, "pool must settle to 0 after completion");
    rows
}

/// Class B (Live Multi-Worker Concurrency & Width-Invariance) + Class C
/// (Zero-Fallback / Survivor-Only Decode Work-Counter Proofs): runs on a
/// `multi_thread` Tokio runtime across `W = 1, 2, 4` on 4 real persisted
/// Vortex files, asserting:
/// - Identical Top-K output across `W = 1, 2, 4`.
/// - Peak concurrent in-flight worker overlap `>= 2` at `W = 4`.
/// - `pass1_projected_columns == 1`, `pass1_prepared_tiles > 0`,
///   `pass1_arrow_fallbacks == 0`.
/// - `pass2_rows_rejected_before_string_decode > 0` AND
///   `pass2_decoded_composite_rows < total_rows` (proving survivor-only
///   Vortex `take` decoding on mixed spans!).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn class_b_and_c_parallel_widths_prepared_pass1_and_survivor_only_pass2() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let (files, total_rows) = write_class_bc_files(&fixture, tenant).await;

    let mut baseline_rows = None;
    for width in [1_usize, 2, 4] {
        let rows = run_class_bc_at_width(&fixture, tenant, &files, width, total_rows).await;
        if let Some(ref prev) = baseline_rows {
            assert_eq!(&rows, prev, "output must be width-invariant at W={width}");
        } else {
            baseline_rows = Some(rows);
        }
    }
}

/// Builds a 2-file `FusedTwoPassTopKExec` plan for coordinator lifecycle tests.
///
/// # Panics
///
/// Panics if file writes, SQL planning, or fusion fails.
async fn build_two_file_two_pass_exec(
    fixture: &ParityFixture,
    tenant: DataTenantId,
    prefix: &str,
) -> Arc<dyn ExecutionPlan> {
    let mut files = Vec::new();
    for f_idx in 0..2_i64 {
        let file = write_parity_file(
            fixture,
            tenant,
            &format!("tenant/{prefix}_{f_idx}.vortex"),
            1_700_000_000_000_000 + f_idx * 1_000,
            &[(Some(f_idx), "u", "p")],
        )
        .await;
        files.push(file);
    }

    let ctx = SessionContext::new();
    MultiFileTable {
        schema: parity_schema(),
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files,
        max_partitions: Some(2),
    }
    .register(&ctx, "t");
    let sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
               FROM t GROUP BY user_id, url, phrase \
               ORDER BY c DESC, user_id ASC LIMIT 1";
    fuse_vortex_plans(plan_sql(&ctx, sql).await)
}

/// Verifies an in-flight worker OOM aborts and drains sibling reservations before return.
///
/// # Panics
///
/// Panics if the injected OOM does not fail, siblings do not overlap, or memory leaks.
async fn assert_in_flight_oom_drains_siblings(two_pass: &FusedTwoPassTopKExec) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
    let barrier = Arc::new(Barrier::new(2));
    let live_workers = Arc::new(AtomicUsize::new(0));

    let err = collect_parallel_morsel_workers::<(), _, _, _>(
        two_pass.file_scan_config(),
        2,
        &pool,
        None,
        owner_partition_count,
        |worker_idx, _num_parts, _seed, _sched, _child_cancel| {
            let pool = Arc::clone(&pool);
            let barrier = Arc::clone(&barrier);
            let live_workers = Arc::clone(&live_workers);
            async move {
                let mut res = FusedReservation::new(format!("sibling_{worker_idx}"), &pool);
                res.sync_exact(4096)?;
                live_workers.fetch_add(1, AtomicOrdering::AcqRel);
                // Synchronize both workers so BOTH hold live 4 KiB reservations
                // concurrently before worker 0 fails.
                barrier.wait().await;
                if worker_idx == 0 {
                    return Err(DataFusionError::ResourcesExhausted(
                        "injected in-flight OOM".to_owned(),
                    ));
                }
                // Sibling stays parked holding its live reservation until aborted.
                std::future::pending::<()>().await;
                drop(res);
                Ok(())
            }
        },
    )
    .await
    .expect_err("injected OOM must fail coordinator");

    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(live_workers.load(AtomicOrdering::Acquire), 2);
    // Immediate check right after return (no sleep!): abort+drain must have
    // dropped the sibling's 4 KiB reservation before returning.
    assert_eq!(
        pool.reserved(),
        0,
        "abort+drain must release all sibling reservations before returning"
    );
}

/// Verifies in-flight `CancellationToken` cancellation drains sibling reservations before return.
///
/// # Panics
///
/// Panics if cancellation does not propagate or if any reservation leaks.
async fn assert_in_flight_cancel_drains_siblings(two_pass: &FusedTwoPassTopKExec) {
    let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
    let cancel_barrier = Arc::new(Barrier::new(2));
    let cancel_token = CancellationToken::new();
    let cancel_err = collect_parallel_morsel_workers::<(), _, _, _>(
        two_pass.file_scan_config(),
        2,
        &cancel_pool,
        Some(&cancel_token),
        owner_partition_count,
        |worker_idx, _num_parts, _seed, _sched, child_token| {
            let pool = Arc::clone(&cancel_pool);
            let barrier = Arc::clone(&cancel_barrier);
            let parent_token = cancel_token.clone();
            async move {
                let mut res = FusedReservation::new(format!("cancel_sibling_{worker_idx}"), &pool);
                res.sync_exact(4096)?;
                barrier.wait().await;
                if worker_idx == 0 {
                    parent_token.cancel();
                }
                child_token.cancelled().await;
                drop(res);
                Err(DataFusionError::Execution("query cancelled".to_owned()))
            }
        },
    )
    .await
    .expect_err("in-flight cancellation must return Err");
    assert!(
        cancel_err.to_string().contains("cancelled"),
        "expected cancellation error, got {cancel_err}"
    );
    assert_eq!(
        cancel_pool.reserved(),
        0,
        "in-flight cancellation must release all sibling reservations before returning"
    );
}

/// Class B/D coordinator lifecycle proof: verifies `run_parallel_morsel_workers`
/// runs workers concurrently with synchronized barrier overlap AND on
/// in-flight worker error/OOM aborts AND drains every sibling holding a live
/// [`FusedReservation`] BEFORE returning so `pool.reserved() == 0`
/// immediately on return.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn class_d_in_flight_sibling_abort_drains_live_reservations_before_return() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let fused = build_two_file_two_pass_exec(&fixture, tenant, "class_d_abort").await;
    let two_pass = fused
        .downcast_ref::<FusedTwoPassTopKExec>()
        .expect("FusedTwoPassTopKExec");

    assert_in_flight_oom_drains_siblings(two_pass).await;
    assert_in_flight_cancel_drains_siblings(two_pass).await;
}

/// Writes 200 rows sharing `user_id = 1` across distinct URL/phrase pairs so
/// Pass 1 is tiny (1 key) while Pass 2 exceeds a tight pool.
///
/// # Panics
///
/// Panics if writing the Vortex file fails.
async fn write_pass2_oom_file(fixture: &ParityFixture, tenant: DataTenantId) -> (String, usize) {
    let rows: Vec<(Option<i64>, String, String)> = (0..200_i64)
        .map(|i| {
            (
                Some(1),
                format!("https://pass2-oom.example/url_{i:04}"),
                format!("pass2_oom_phrase_{i:04}"),
            )
        })
        .collect();
    let borrowed: Vec<(Option<i64>, &str, &str)> = rows
        .iter()
        .map(|(u, url, p)| (*u, url.as_str(), p.as_str()))
        .collect();
    write_parity_file(
        fixture,
        tenant,
        "tenant/class_d_p2.vortex",
        1_700_000_000_000_000,
        &borrowed,
    )
    .await
}

/// Runs `fused` under a `pool_bytes` pool and asserts OOM in Pass 1 or Pass 2 with 0 settlement.
///
/// # Panics
///
/// Panics if execution does not return `ResourcesExhausted`, hits the wrong pass, or leaks memory.
async fn assert_tight_pool_oom_phase(
    fused: Arc<dyn ExecutionPlan>,
    pool_bytes: usize,
    expect_pass1_completed: bool,
) {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_bytes));
    let res = collect_fused_with_pool(Arc::clone(&fused), 1, &pool).await;
    assert!(matches!(res, Err(DataFusionError::ResourcesExhausted(_))));
    let admitted = plan_metric_sum(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC);
    if expect_pass1_completed {
        assert!(
            admitted > 0,
            "{pool_bytes} B pool must complete Pass 1 (`admitted_keys > 0`) and fail inside Pass 2"
        );
    } else {
        assert_eq!(
            admitted, 0,
            "{pool_bytes} B pool must fail inside Pass 1 before recording admitted keys"
        );
    }
    assert_eq!(pool.reserved(), 0);
}

/// Class D (Phase-specific Pass-1 and Pass-2 tight-pool OOM):
/// proves that a 64 B pool fails specifically in Pass 1 (`admitted_keys == 0`)
/// while a 60 KiB pool completes Pass 1 (`admitted_keys > 0`) and fails
/// specifically in Pass 2 after live allocations occur, settling
/// `pool.reserved() == 0` in both cases.
#[tokio::test]
async fn class_d_pass1_and_pass2_oom_and_cancellation_release_all_bytes() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let file = write_pass2_oom_file(&fixture, tenant).await;

    let ctx = SessionContext::new();
    MultiFileTable {
        schema: parity_schema(),
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files: vec![file],
        max_partitions: Some(1),
    }
    .register(&ctx, "t");
    let sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
               FROM t \
               GROUP BY user_id, url, phrase \
               ORDER BY c DESC, user_id ASC \
               LIMIT 5";
    let plan = plan_sql(&ctx, sql).await;
    let fused_p1 = fuse_vortex_plans(Arc::clone(&plan));
    let fused_p2 = fuse_vortex_plans(plan);

    // 1. Tight Pass-1 pool (64 B): fails in Pass 1 BEFORE admission completes.
    assert_tight_pool_oom_phase(fused_p1, 64, false).await;
    // 2. Tight Pass-2 pool (60 KiB): Pass 1 (19,456 B `PrimitiveTileScratch<i64>`
    //    + 32 KiB adaptive scatter block + 1-key table, then scratch drops before
    //    Pass 2) completes (`admitted_keys > 0`), Pass 2 OOMs after live
    //    allocations and settles to 0.
    assert_tight_pool_oom_phase(fused_p2, 60 * 1024, true).await;
}

/// Constructs a fresh [`TwoPassDiagCounters`] bound to `metrics` for direct-batch tests.
fn make_two_pass_diag_counters(metrics: &ExecutionPlanMetricsSet) -> TwoPassDiagCounters {
    TwoPassDiagCounters {
        admitted_keys: MetricBuilder::new(metrics).counter(TWO_PASS_ADMITTED_KEYS_METRIC, 0),
        eliminated_rows: MetricBuilder::new(metrics).counter(TWO_PASS_ELIMINATED_ROWS_METRIC, 0),
        pass1_projected_columns: MetricBuilder::new(metrics)
            .counter(TWO_PASS_PASS1_PROJECTED_COLS_METRIC, 0),
        pass1_prepared_tiles: MetricBuilder::new(metrics)
            .counter(TWO_PASS_PASS1_PREPARED_TILES_METRIC, 0),
        pass1_arrow_fallbacks: MetricBuilder::new(metrics)
            .counter(TWO_PASS_PASS1_ARROW_FALLBACKS_METRIC, 0),
        pass2_rejected_before_decode: MetricBuilder::new(metrics)
            .counter(TWO_PASS_PASS2_REJECTED_BEFORE_DECODE_METRIC, 0),
        pass2_decoded_composite_rows: MetricBuilder::new(metrics)
            .counter(TWO_PASS_PASS2_DECODED_COMPOSITE_ROWS_METRIC, 0),
        generic_decode_spans: MetricBuilder::new(metrics).counter(GENERIC_DECODE_SPANS_METRIC, 0),
        full_string_fallback_rows: MetricBuilder::new(metrics)
            .counter(FULL_STRING_FALLBACK_ROWS_METRIC, 0),
        peak_concurrent_workers_metric: MetricBuilder::new(metrics)
            .counter(TWO_PASS_PEAK_CONCURRENT_WORKERS_METRIC, 0),
        in_flight_workers: Arc::new(AtomicUsize::new(0)),
        peak_concurrent_workers: Arc::new(AtomicUsize::new(0)),
    }
}

/// Builds a 5-row Arrow batch matching `raw_schema` with 2 admitted rows (`uid = 42`)
/// and 3 rejected rows (`uid = 1, 2, 3`).
///
/// # Panics
///
/// Panics if `raw_schema` contains an unexpected column or batch construction fails.
fn build_direct_arrow_pass2_batch(raw_schema: &SchemaRef) -> RecordBatch {
    let raw_cols: Vec<ArrayRef> = raw_schema
        .fields()
        .iter()
        .map(|f| -> ArrayRef {
            match f.name().as_str() {
                "user_id" => Arc::new(Int64Array::from(vec![42, 1, 42, 2, 3])),
                "url" => Arc::new(StringArray::from(vec!["u", "x", "u", "y", "z"])),
                "phrase" => Arc::new(StringArray::from(vec!["p", "a", "p", "b", "c"])),
                "ts" => Arc::new(
                    TimestampMicrosecondArray::from(vec![1, 2, 3, 4, 5]).with_timezone("UTC"),
                ),
                "engine_id" | "width" | "height" => Arc::new(Int16Array::from(vec![1, 1, 1, 1, 1])),
                "event_date" => Arc::new(Date32Array::from(vec![1, 1, 1, 1, 1])),
                other => panic!("unexpected field {other}"),
            }
        })
        .collect();
    RecordBatch::try_new(Arc::clone(raw_schema), raw_cols).expect("build arrow batch")
}

/// Consumes a direct Arrow batch in Pass 2 and asserts exact diagnostic counters.
///
/// # Panics
///
/// Panics if batch consumption fails or any Pass-2 counter or shard count mismatches.
fn assert_direct_arrow_pass2_counters(
    two_pass: &FusedTwoPassTopKExec,
    diag: &TwoPassDiagCounters,
    pool: &Arc<dyn MemoryPool>,
    exec_ctx: &mut ExecutionCtx,
) {
    let admission = CompactAdmitSet::I64(
        FlatU64AdmitSet::try_from_keys(
            vec![42_i64.cast_unsigned()],
            false,
            3,
            FusedReservation::new("arrow_test_admit", pool),
            None,
        )
        .expect("admit"),
    );
    let rb = build_direct_arrow_pass2_batch(&two_pass.spec.raw_schema);
    let mut shards =
        Pass2WorkerShards::try_new(&two_pass.spec.group_scan_cols, 1, pool).expect("shards");
    let mut aux_reservation = FusedReservation::new("arrow_test_aux", pool);
    let mut scratch = ScalarTileScratch::default();
    let mut admitted_rows = Vec::new();
    let mut bctx = Pass2BatchCtx {
        spec: &two_pass.spec,
        admission: &admission,
        shards: &mut shards,
        aux_reservation: &mut aux_reservation,
        scratch: &mut scratch,
        admitted_rows: &mut admitted_rows,
        ctx: exec_ctx,
        cancel: None,
        diag: Some(diag),
    };
    consume_pass2_scan_batch(VortexScanBatch::Arrow(rb), &mut bctx).expect("consume arrow");

    assert_eq!(diag.pass2_decoded_composite_rows.value(), 5);
    assert_eq!(diag.pass2_rejected_before_decode.value(), 0);
    assert_eq!(diag.generic_decode_spans.value(), 1);
    assert_eq!(diag.full_string_fallback_rows.value(), 2);
    assert_eq!(shards.shards[0].len(), 1);
    assert_eq!(shards.shards[0].counts[0], 2);
}

/// Consumes a direct Arrow batch in Pass 1 and asserts fallback counters increment.
///
/// # Panics
///
/// Panics if Pass-1 consumption fails or fallback counters mismatch.
fn assert_direct_arrow_pass1_fallback(
    diag: &TwoPassDiagCounters,
    pool: &Arc<dyn MemoryPool>,
    exec_ctx: &mut ExecutionCtx,
) {
    let p1_schema = Arc::new(Schema::new(vec![Field::new(
        "user_id",
        DataType::Int64,
        false,
    )]));
    let p1_rb = RecordBatch::try_new(
        p1_schema,
        vec![Arc::new(Int64Array::from(vec![42, 1, 42])) as ArrayRef],
    )
    .expect("build pass1 arrow batch");
    let mut p1_state = Pass1WorkerState::try_new(
        ScalarKeyFamily::I64,
        1,
        10,
        SecondaryScalarOrder::Asc { nulls_first: false },
        pool,
    )
    .expect("init pass1");
    let mut p1_scratch = ScalarTileScratch::default();
    let mut p1_scratch_res = FusedReservation::new("p1_arrow_fallback_test", pool);
    let mut p1_span_ctx = Pass1SpanCtx {
        state: &mut p1_state,
        scratch: &mut p1_scratch,
        scratch_res: &mut p1_scratch_res,
        ctx: exec_ctx,
        cancel: None,
        diag: Some(diag),
    };
    consume_pass1_scan_batch(VortexScanBatch::Arrow(p1_rb), &mut p1_span_ctx)
        .expect("consume pass1 arrow");
    assert_eq!(diag.pass1_arrow_fallbacks.value(), 1);
    assert_eq!(diag.generic_decode_spans.value(), 2);
}

/// Class C direct-Arrow counter proof: verifies that already-decoded
/// `VortexScanBatch::Arrow` batches with mixed admitted/rejected rows record
/// `pass2_decoded_composite_rows == rb.num_rows()` and
/// `pass2_rejected_before_decode == 0` while aggregating only admitted rows.
#[tokio::test]
async fn class_c_direct_arrow_pass2_records_decoded_without_rejected_before_decode() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let file = write_parity_file(
        &fixture,
        tenant,
        "tenant/class_c_arrow.vortex",
        1_700_000_000_000_000,
        &[(Some(1), "u1", "p1")],
    )
    .await;
    let ctx = SessionContext::new();
    MultiFileTable {
        schema: parity_schema(),
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files: vec![file],
        max_partitions: Some(1),
    }
    .register(&ctx, "t");
    let sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
               FROM t GROUP BY user_id, url, phrase \
               ORDER BY c DESC, user_id ASC LIMIT 1";
    let fused = fuse_vortex_plans(plan_sql(&ctx, sql).await);
    let two_pass = fused
        .downcast_ref::<FusedTwoPassTopKExec>()
        .expect("FusedTwoPassTopKExec");

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
    let metrics = ExecutionPlanMetricsSet::new();
    let diag = make_two_pass_diag_counters(&metrics);
    let mut exec_ctx = two_pass
        .spec
        .vortex_source
        .vortex_session()
        .create_execution_ctx();

    assert_direct_arrow_pass2_counters(two_pass, &diag, &pool, &mut exec_ctx);
    assert_direct_arrow_pass1_fallback(&diag, &pool, &mut exec_ctx);
    assert_eq!(pool.reserved(), 0);
}

/// Independent oracle maps and persisted file descriptor for Q14/Q16/Q40/Q41 fallback parity.
struct FallbackParityFixture {
    file: (String, usize),
    q14: HashMap<(i16, String), i64>,
    q16: HashMap<(i64, String), i64>,
    q40: HashMap<(i64, i32), i64>,
    q41: HashMap<(i16, i16), i64>,
}

/// Builds 10,030 distinct `(width, height)` groups (so `LIMIT 10 OFFSET 10000`
/// returns 10 real rows) and persists them to a single Vortex file alongside
/// exact oracle counts for Q14, Q16, Q40, and Q41.
///
/// # Panics
///
/// Panics if batch construction or Vortex file writing fails.
async fn build_fallback_parity_fixture(
    fixture: &ParityFixture,
    tenant: DataTenantId,
    schema: &SchemaRef,
) -> FallbackParityFixture {
    let mut ts = Vec::new();
    let mut engine_ids = Vec::new();
    let mut widths = Vec::new();
    let mut heights = Vec::new();
    let mut event_dates = Vec::new();
    let mut user_ids = Vec::new();
    let mut urls = Vec::new();
    let mut phrases = Vec::new();

    let mut q14: HashMap<(i16, String), i64> = HashMap::new();
    let mut q16: HashMap<(i64, String), i64> = HashMap::new();
    let mut q40: HashMap<(i64, i32), i64> = HashMap::new();
    let mut q41: HashMap<(i16, i16), i64> = HashMap::new();

    let mut row_ts = 1_700_000_000_000_000_i64;
    for g in 0..10_030_usize {
        let w = i16::try_from(g / 100).expect("width fits i16");
        let h = i16::try_from(g % 100).expect("height fits i16");
        let copies = match g {
            0..20 => 4,
            20..60 => 3,
            60..200 => 2,
            _ => 1,
        };
        let eng = i16::try_from(g % 8).expect("eng fits i16");
        let uid = i64::try_from(g % 150).expect("uid fits i64");
        let edate = 16_000_i32 + i32::try_from(g % 7).expect("day fits i32");
        let phrase = format!("p_{:03}", g % 40);
        for _ in 0..copies {
            ts.push(row_ts);
            row_ts += 1;
            engine_ids.push(eng);
            widths.push(w);
            heights.push(h);
            event_dates.push(edate);
            user_ids.push(Some(uid));
            urls.push("https://fallback.example/x".to_owned());
            phrases.push(phrase.clone());

            *q14.entry((eng, phrase.clone())).or_default() += 1;
            *q16.entry((uid, phrase.clone())).or_default() += 1;
            *q40.entry((uid, edate)).or_default() += 1;
            *q41.entry((w, h)).or_default() += 1;
        }
    }

    let batch = RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(Int16Array::from(engine_ids)),
            Arc::new(Int16Array::from(widths)),
            Arc::new(Int16Array::from(heights)),
            Arc::new(Date32Array::from(event_dates)),
            Arc::new(Int64Array::from(user_ids)),
            Arc::new(StringArray::from(urls)),
            Arc::new(StringArray::from(phrases)),
        ],
    )
    .expect("build fallback batch");

    let file = fixture
        .write_vortex_batch(tenant, "tenant/q14_q16_q40_q41_fallback.vortex", &batch)
        .await;
    FallbackParityFixture {
        file,
        q14,
        q16,
        q40,
        q41,
    }
}

/// Plans `sql`, asserts fallback to `VortexAggregateExec`, executes it, and verifies zero memory leak.
///
/// # Panics
///
/// Panics if planning, fallback assertion, execution, or pool settlement fails.
async fn run_vortex_agg_fallback_query(
    ctx: &SessionContext,
    sql: &str,
    label: &str,
) -> Vec<RecordBatch> {
    let fused = fuse_vortex_engine_plans(fuse_vortex_plans(plan_sql(ctx, sql).await));
    let display = format!("{}", displayable(fused.as_ref()).indent(true));
    assert!(
        !display.contains("FusedTwoPassTopKExec"),
        "{label} must decline FusedTwoPassTopKExec, got:\n{display}"
    );
    assert!(
        display.contains("VortexAggregateExec"),
        "{label} must fall back to VortexAggregateExec, got:\n{display}"
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let batches = collect_fused_with_pool(fused, 2, &pool)
        .await
        .expect("execute fallback");
    assert_eq!(pool.reserved(), 0, "{label} must settle pool to 0");
    batches
}

/// Verifies Q14 (`(Int16, Utf8) LIMIT 10`) fallback parity against `oracle`.
///
/// # Panics
///
/// Panics if actual output differs from the sorted oracle rows.
async fn assert_q14_fallback_parity(ctx: &SessionContext, oracle: HashMap<(i16, String), i64>) {
    let batches = run_vortex_agg_fallback_query(
        ctx,
        "SELECT engine_id, phrase, COUNT(*) AS c FROM t GROUP BY engine_id, phrase ORDER BY c DESC, engine_id ASC, phrase ASC LIMIT 10",
        "Q14",
    )
    .await;
    let mut expected: Vec<(i16, String, i64)> =
        oracle.into_iter().map(|((e, p), c)| (e, p, c)).collect();
    expected.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
    expected.truncate(10);
    let mut actual = Vec::new();
    for b in &batches {
        let e = b
            .column(0)
            .as_any()
            .downcast_ref::<Int16Array>()
            .expect("i16");
        let c = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        for r in 0..b.num_rows() {
            actual.push((e.value(r), extract_str(b.column(1).as_ref(), r), c.value(r)));
        }
    }
    assert_eq!(actual, expected, "Q14 exact parity");
}

/// Verifies Q16 (`(Int64, Utf8) LIMIT 10`) fallback parity against `oracle`.
///
/// # Panics
///
/// Panics if actual output differs from the sorted oracle rows.
async fn assert_q16_fallback_parity(ctx: &SessionContext, oracle: HashMap<(i64, String), i64>) {
    let batches = run_vortex_agg_fallback_query(
        ctx,
        "SELECT user_id, phrase, COUNT(*) AS c FROM t GROUP BY user_id, phrase ORDER BY c DESC, user_id ASC, phrase ASC LIMIT 10",
        "Q16",
    )
    .await;
    let mut expected: Vec<(i64, String, i64)> =
        oracle.into_iter().map(|((u, p), c)| (u, p, c)).collect();
    expected.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
    expected.truncate(10);
    let mut actual = Vec::new();
    for b in &batches {
        let u = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        let c = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        for r in 0..b.num_rows() {
            actual.push((u.value(r), extract_str(b.column(1).as_ref(), r), c.value(r)));
        }
    }
    assert_eq!(actual, expected, "Q16 exact parity");
}

/// Verifies Q40 (`(Int64, Date32) LIMIT 10 OFFSET 100`) fallback parity against `oracle`.
///
/// # Panics
///
/// Panics if actual output differs from the sorted offset oracle rows.
async fn assert_q40_fallback_parity(ctx: &SessionContext, oracle: HashMap<(i64, i32), i64>) {
    let batches = run_vortex_agg_fallback_query(
        ctx,
        "SELECT user_id, event_date, COUNT(*) AS c FROM t GROUP BY user_id, event_date ORDER BY c DESC, user_id ASC, event_date ASC LIMIT 10 OFFSET 100",
        "Q40",
    )
    .await;
    let mut expected: Vec<(i64, i32, i64)> =
        oracle.into_iter().map(|((u, d), c)| (u, d, c)).collect();
    expected.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
    let expected: Vec<_> = expected.into_iter().skip(100).take(10).collect();
    assert_eq!(expected.len(), 10);
    let mut actual = Vec::new();
    for b in &batches {
        let u = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        let d = b
            .column(1)
            .as_any()
            .downcast_ref::<Date32Array>()
            .expect("date32");
        let c = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        for r in 0..b.num_rows() {
            actual.push((u.value(r), d.value(r), c.value(r)));
        }
    }
    assert_eq!(actual, expected, "Q40 LIMIT 10 OFFSET 100 exact parity");
}

/// Verifies Q41 (`(Int16, Int16) LIMIT 10 OFFSET 10000`) fallback parity against `oracle`.
///
/// # Panics
///
/// Panics if actual output differs from the sorted offset oracle rows.
async fn assert_q41_fallback_parity(ctx: &SessionContext, oracle: HashMap<(i16, i16), i64>) {
    let batches = run_vortex_agg_fallback_query(
        ctx,
        "SELECT width, height, COUNT(*) AS c FROM t GROUP BY width, height ORDER BY c DESC, width ASC, height ASC LIMIT 10 OFFSET 10000",
        "Q41",
    )
    .await;
    let mut expected: Vec<(i16, i16, i64)> =
        oracle.into_iter().map(|((w, h), c)| (w, h, c)).collect();
    expected.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
    let expected: Vec<_> = expected.into_iter().skip(10_000).take(10).collect();
    assert_eq!(expected.len(), 10);
    let mut actual = Vec::new();
    for b in &batches {
        let w = b
            .column(0)
            .as_any()
            .downcast_ref::<Int16Array>()
            .expect("i16");
        let h = b
            .column(1)
            .as_any()
            .downcast_ref::<Int16Array>()
            .expect("i16");
        let c = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        for r in 0..b.num_rows() {
            actual.push((w.value(r), h.value(r), c.value(r)));
        }
    }
    assert_eq!(actual, expected, "Q41 LIMIT 10 OFFSET 10000 exact parity");
}

/// Executes Q14, Q16, Q40 (`LIMIT 10 OFFSET 100`), and Q41 (`LIMIT 10 OFFSET 10000`)
/// fallback plans through `VortexAggregateExec` on real persisted Vortex data
/// and asserts exact rows, counts, and ordering against an independent oracle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q14_q16_q40_q41_fallback_plans_execute_with_exact_oracle_parity_and_real_offsets() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = parity_schema();
    let fallback = build_fallback_parity_fixture(&fixture, tenant, &schema).await;

    let ctx = SessionContext::new();
    MultiFileTable {
        schema,
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files: vec![fallback.file],
        max_partitions: Some(2),
    }
    .register(&ctx, "t");

    assert_q14_fallback_parity(&ctx, fallback.q14).await;
    assert_q16_fallback_parity(&ctx, fallback.q16).await;
    assert_q40_fallback_parity(&ctx, fallback.q40).await;
    assert_q41_fallback_parity(&ctx, fallback.q41).await;
}

/// Builds the rows for one file of the 10/6/6 threshold counterexample.
fn build_threshold_10_6_6_file_rows(
    f_idx: usize,
    a_count: i64,
    bc_count: usize,
    a_id: &mut i64,
) -> Vec<(Option<i64>, String, String)> {
    let mut rows = Vec::new();
    for _ in 0..a_count {
        rows.push((
            Some(100),
            format!("https://split.example/u{}", *a_id),
            format!("split_p{}", *a_id),
        ));
        *a_id += 1;
    }
    for _ in 0..bc_count {
        rows.push((
            Some(200),
            "https://win-b.example/b".to_owned(),
            "win_b".to_owned(),
        ));
        rows.push((
            Some(300),
            "https://win-c.example/c".to_owned(),
            "win_c".to_owned(),
        ));
    }
    let f_i64 = i64::try_from(f_idx).expect("file idx fits i64");
    for s in 0..200_i64 {
        let uid = 10_000 + f_i64 * 10_000 + s;
        rows.push((
            Some(uid),
            format!("https://single.example/{uid}"),
            format!("single_{uid}"),
        ));
    }
    rows
}

/// Writes 4 separate Vortex files for the 10/6/6 threshold counterexample.
///
/// # Panics
///
/// Panics if writing any parity file fails.
async fn write_threshold_10_6_6_files(
    fixture: &ParityFixture,
    tenant: DataTenantId,
) -> Vec<(String, usize)> {
    let mut files = Vec::new();
    let a_per_file = [3_i64, 3, 2, 2]; // total 10 distinct composite keys for scalar 100
    let bc_per_file = [2_usize, 2, 1, 1]; // total 6 identical composite keys each for 200 & 300
    let mut a_id = 0_i64;
    for f_idx in 0..4_usize {
        let rows = build_threshold_10_6_6_file_rows(
            f_idx,
            a_per_file[f_idx],
            bc_per_file[f_idx],
            &mut a_id,
        );
        let borrowed: Vec<(Option<i64>, &str, &str)> = rows
            .iter()
            .map(|(u, url, p)| (*u, url.as_str(), p.as_str()))
            .collect();
        let f_i64 = i64::try_from(f_idx).expect("file idx fits i64");
        let file = write_parity_file(
            fixture,
            tenant,
            &format!("tenant/thresh_10_6_6_{f_idx}.vortex"),
            1_700_000_000_000_000 + f_i64 * 100_000,
            &borrowed,
        )
        .await;
        files.push(file);
    }
    files
}

/// Executes the 10/6/6 counterexample at parallelism `width` and verifies both count-6 winners.
///
/// # Panics
///
/// Panics if two-pass fusion declines, results differ, or memory leaks.
async fn assert_threshold_10_6_6_at_width(
    fixture: &ParityFixture,
    tenant: DataTenantId,
    files: &[(String, usize)],
    width: usize,
) {
    let sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
               FROM t \
               GROUP BY user_id, url, phrase \
               ORDER BY c DESC, user_id ASC \
               LIMIT 2";
    let ctx = SessionContext::new();
    MultiFileTable {
        schema: parity_schema(),
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files: files.to_vec(),
        max_partitions: Some(width),
    }
    .register(&ctx, "t");
    let fused = fuse_vortex_plans(plan_sql(&ctx, sql).await);
    assert!(
        fused.downcast_ref::<FusedTwoPassTopKExec>().is_some(),
        "must plan through FusedTwoPassTopKExec"
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let batches = collect_fused_with_pool(fused, width, &pool)
        .await
        .expect("execute");
    let rows = collect_user_url_phrase_counts(&batches);
    assert_eq!(
        rows,
        vec![
            (
                Some(200),
                "https://win-b.example/b".to_owned(),
                "win_b".to_owned(),
                6
            ),
            (
                Some(300),
                "https://win-c.example/c".to_owned(),
                "win_c".to_owned(),
                6
            ),
        ],
        "10/6/6 counterexample must return both count-6 winners at W={width}"
    );
    assert_eq!(pool.reserved(), 0);
}

/// 10/6/6 threshold counterexample: scalar key `100` has total Pass-1 count
/// 10 spread across 10 distinct composite groups (each count 1), while
/// scalar keys `200` and `300` each have count 6 concentrated in one
/// composite group. Proves Pass-1 admission retains all repeated keys and
/// never drops a true winner across `W = 1, 2, 4`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn threshold_10_6_6_counterexample_never_drops_valid_winner() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let files = write_threshold_10_6_6_files(&fixture, tenant).await;
    for width in [1_usize, 2, 4] {
        assert_threshold_10_6_6_at_width(&fixture, tenant, &files, width).await;
    }
}

/// ObjectStore wrapper that bypasses `controlled` for the first `skip_reads`
/// read operations (allowing Pass 1 to complete cleanly) and routes all
/// subsequent reads (Pass 2) through `controlled` for live in-flight
/// cancellation and error injection.
struct Pass2GatedStore {
    raw: Arc<dyn ObjectStore>,
    controlled: Arc<ControlledObjectStore>,
    skip_reads: usize,
    seen: AtomicUsize,
}

impl std::fmt::Debug for Pass2GatedStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pass2GatedStore")
            .field("skip_reads", &self.skip_reads)
            .field("seen", &self.seen.load(AtomicOrdering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for Pass2GatedStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pass2GatedStore")
    }
}

#[async_trait::async_trait]
impl ObjectStore for Pass2GatedStore {
    async fn put_opts(
        &self,
        location: &ObjectPath,
        payload: object_store::PutPayload,
        opts: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        self.raw.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &ObjectPath,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.raw.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &ObjectPath,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        let n = self.seen.fetch_add(1, AtomicOrdering::SeqCst);
        if n < self.skip_reads {
            self.raw.get_opts(location, options).await
        } else {
            self.controlled.get_opts(location, options).await
        }
    }

    async fn get_ranges(
        &self,
        location: &ObjectPath,
        ranges: &[std::ops::Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        let n = self.seen.fetch_add(1, AtomicOrdering::SeqCst);
        if n < self.skip_reads {
            self.raw.get_ranges(location, ranges).await
        } else {
            self.controlled.get_ranges(location, ranges).await
        }
    }

    fn delete_stream(
        &self,
        locations: futures_util::stream::BoxStream<'static, object_store::Result<ObjectPath>>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<ObjectPath>> {
        self.raw.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
    {
        self.raw.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&ObjectPath>,
        offset: &ObjectPath,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
    {
        self.raw.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> object_store::Result<object_store::ListResult> {
        self.raw.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &ObjectPath,
        to: &ObjectPath,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.raw.copy_opts(from, to, options).await
    }
}

include!("tests/lifecycle.rs");
include!("tests/admission.rs");
include!("tests/scan.rs");
include!("tests/tail_split.rs");
include!("tests/engine.rs");

/// Writes the 10/6/6 counterexample (cross-file split keys, tied count-6
/// winners, and 200 singleton keys per file), then runs each of `sqls` at
/// `width` unfused and fused. Returns per query whether the fused plan is a
/// [`FusedTwoPassTopKExec`], the fused and unfused output rows (rendered and
/// sorted, so rows tied in the requested order compare as sets), and the
/// bytes the fused pool still holds afterwards.
///
/// # Errors
///
/// Propagates planning, execution, and rendering errors.
pub(crate) async fn two_pass_threshold_parity(
    sqls: &[&str],
    width: usize,
) -> DataFusionResult<Vec<(bool, Vec<String>, Vec<String>, usize)>> {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let files = write_threshold_10_6_6_files(&fixture, tenant).await;
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(width));
    let table = MultiFileTable {
        schema: parity_schema(),
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files,
        max_partitions: Some(width),
    };
    table.register(&ctx, "t");
    let rows = |batches: &[RecordBatch]| -> DataFusionResult<Vec<String>> {
        let text = arrow::util::pretty::pretty_format_batches(batches)?.to_string();
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        lines.sort_unstable();
        Ok(lines)
    };
    let mut out = Vec::with_capacity(sqls.len());
    for sql in sqls {
        let base = plan_sql(&ctx, sql).await;
        let fused = fuse_vortex_plans(Arc::clone(&base));
        let two_pass = fused.downcast_ref::<FusedTwoPassTopKExec>().is_some();
        let base_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let expected = collect(base, make_pool_task_ctx(&ctx, "base", &base_pool)).await?;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
        let actual = collect_fused_with_pool(fused, width, &pool).await?;
        out.push((two_pass, rows(&actual)?, rows(&expected)?, pool.reserved()));
    }
    Ok(out)
}
