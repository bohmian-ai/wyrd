//! Real-file seam and work-diagnostic tests for Journey 3.4 (exact
//! `COUNT(DISTINCT)` combined with ordinary aggregate riders `SUM`/`COUNT`/`AVG`
//! and REQ-011 work-count instrumentation).
//!
//! These tests exercise the real production Vortex writer
//! (`BifrostVortexWriter`), the unified `ImmutableFileCache` reader path
//! (`vortex_source_with_options` + `hot_file_scan`), `fuse_vortex_plans`, and
//! `QueryProfile` metric folding over two real persisted Vortex files.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{Float64Array, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use bytes::Bytes;
use datafusion::catalog::Session;
use datafusion::datasource::{TableProvider, TableType};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::physical_plan::metrics::MetricValue;
use datafusion::physical_plan::{ExecutionPlan, collect};
use datafusion::prelude::{Expr, SessionConfig, SessionContext};
use object_store::ObjectStoreExt as _;
use object_store::path::Path as ObjectPath;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::QueryClass;

use super::bindings::{OracleExecutionGrant, bind_test_session};
use super::exec::{HotFileSource, HotObjects, hot_file_scan};
use super::profile::QueryProfile;
use super::vortex_scan::{bind_plan_attempt_context, vortex_source_with_options};
use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::resources::{OracleResources, OracleSessionShape};
use crate::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};
use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};
use bifrost_execution::fused::fuse_vortex_plans;

/// Pinned REQ-011 work-diagnostic counter name for selected rows consumed by
/// fused `COUNT(DISTINCT)` + ordinary aggregate rider execution.
pub(crate) const FUSED_DISTINCT_RIDER_ROWS_METRIC: &str = "fused_distinct_rider_rows";

/// Local warehouse fixture pairing an `OracleResources` governor, a local
/// `BifrostStorage` with `ImmutableFileCache`, and a `BifrostIcebergStorage`.
struct RealFileFixture {
    /// Temp directory backing the local object store.
    _dir: tempfile::TempDir,
    /// Production warehouse wrapper owning `ImmutableFileCache`.
    warehouse: Arc<BifrostIcebergStorage>,
}

impl RealFileFixture {
    /// Creates a fresh local warehouse fixture with `ImmutableFileCache` wired
    /// to `OracleResources::for_test()`.
    ///
    /// # Panics
    ///
    /// Panics if the temp directory, storage policy, or local storage fails to
    /// initialize.
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir for real-file fixture");
        let oracle = OracleResources::for_test();
        let managed_bytes = oracle
            .snapshot()
            .expect("oracle resource snapshot")
            .plan
            .managed_memory_bytes as u64;
        let policy =
            BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), managed_bytes, true)
                .expect("resolve storage policy");
        let storage = BifrostStorage::new(
            &wyrd_storage::BackendConfig::Local {
                root: dir.path().to_path_buf(),
            },
            policy,
        )
        .expect("create local BifrostStorage")
        .with_oracle_caches(&oracle.metadata())
        .expect("wire oracle caches");
        let warehouse = Arc::new(BifrostIcebergStorage::new(
            Arc::new(storage),
            &format!("file://{}", dir.path().display()),
        ));
        Self {
            _dir: dir,
            warehouse,
        }
    }

    /// Writes `batch` as a real persisted Vortex object at `rel_path` via
    /// `BifrostVortexWriter` and returns its persisted byte length.
    ///
    /// # Panics
    ///
    /// Panics if Vortex encoding or object-store upload fails.
    async fn write_vortex_object(
        &self,
        tenant: DataTenantId,
        rel_path: &str,
        label: &str,
        batch: &RecordBatch,
    ) -> usize {
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            batch.schema_ref(),
            label,
            VortexWriterOptions {
                time_column: Some("wyrd_ingested_at"),
                two_layer_compact: true,
                ..VortexWriterOptions::default()
            },
        )
        .expect("open BifrostVortexWriter");
        writer.write(batch).expect("write batch to Vortex");
        let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish Vortex file");
        let file_bytes = Bytes::from(raw_bytes);
        let len = file_bytes.len();
        self.warehouse
            .storage()
            .objects()
            .put(&ObjectPath::from(rel_path), file_bytes.into())
            .await
            .expect("put persisted Vortex object");
        len
    }
}

/// Thin `TableProvider` serving multiple real persisted Vortex files through
/// the production `vortex_source_with_options` + `hot_file_scan` seam.
#[derive(Debug)]
struct RealMultiFileVortexTable {
    /// Table Arrow schema.
    schema: SchemaRef,
    /// Production warehouse owning the object store and `ImmutableFileCache`.
    warehouse: Arc<BifrostIcebergStorage>,
    /// Owning tenant identity for cache keying and seal validation.
    tenant: DataTenantId,
    /// Persisted `(location, size_bytes)` pairs backing this table.
    files: Vec<(String, usize)>,
}

#[async_trait::async_trait]
impl TableProvider for RealMultiFileVortexTable {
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
    ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
        let source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
            self.tenant,
            &self.schema,
            true,
            None,
        );
        let sources = self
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
            sources,
            &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
            &self.schema,
            Some("wyrd_ingested_at"),
            &Arc::new(OracleSessionShape::for_test().config_options()),
            None,
        )?;
        if let Some(indices) = projection {
            let exprs: Vec<(Arc<dyn datafusion::physical_expr::PhysicalExpr>, String)> = indices
                .iter()
                .map(|&idx| {
                    let field = self.schema.field(idx);
                    (
                        Arc::new(datafusion::physical_expr::expressions::Column::new(
                            field.name(),
                            idx,
                        ))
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

/// Builds the Acceptance 3.4 two-file fixture schema and batches:
/// - Input 1: `(g="a", k="x", v=10), (g="a", k="x", v=20)`
/// - Input 2: `(g="a", k="y", v=30), (g="a", k=NULL, v=40), (g="b", k=NULL, v=5)`
///
/// # Panics
///
/// Panics if Arrow batch construction fails.
fn build_acceptance_3_4_inputs() -> (SchemaRef, RecordBatch, RecordBatch) {
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("g", DataType::Utf8, false),
        Field::new("k", DataType::Utf8, true),
        Field::new("v", DataType::Int64, false),
    ]));

    let input_1 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(
                TimestampMicrosecondArray::from(vec![1_700_000_000_000_001, 1_700_000_000_000_002])
                    .with_timezone("UTC"),
            ),
            Arc::new(StringArray::from(vec!["a", "a"])),
            Arc::new(StringArray::from(vec![Some("x"), Some("x")])),
            Arc::new(Int64Array::from(vec![10, 20])),
        ],
    )
    .expect("build Acceptance 3.4 input 1");

    let input_2 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(
                TimestampMicrosecondArray::from(vec![
                    1_700_000_000_000_003,
                    1_700_000_000_000_004,
                    1_700_000_000_000_005,
                ])
                .with_timezone("UTC"),
            ),
            Arc::new(StringArray::from(vec!["a", "a", "b"])),
            Arc::new(StringArray::from(vec![Some("y"), None, None])),
            Arc::new(Int64Array::from(vec![30, 40, 5])),
        ],
    )
    .expect("build Acceptance 3.4 input 2");

    (schema, input_1, input_2)
}

/// Sums every `MetricValue::Count` matching `metric_name` across an executed
/// physical plan tree.
fn sum_plan_count_metric(plan: &dyn ExecutionPlan, metric_name: &str) -> u64 {
    let mut total = 0_u64;
    if let Some(metrics) = plan.metrics() {
        for metric in metrics.iter() {
            if let MetricValue::Count { name, count } = metric.value()
                && name.as_ref() == metric_name
            {
                total = total.saturating_add(count.value() as u64);
            }
        }
    }
    for child in plan.children() {
        total = total.saturating_add(sum_plan_count_metric(child.as_ref(), metric_name));
    }
    total
}

/// Sums every recorded `oracle_query_profile_count_total` counter whose `event`
/// label ends with `.<metric_name>`.
fn sum_recorder_profile_metric(
    counters: &std::collections::HashMap<String, u64>,
    metric_name: &str,
) -> u64 {
    let suffix = format!(".{metric_name}\"}}");
    counters
        .iter()
        .filter(|(key, _)| {
            key.starts_with("oracle_query_profile_count_total{") && key.ends_with(&suffix)
        })
        .map(|(_, value)| *value)
        .sum()
}

/// Plans and executes `sql` over `files`, applying `fuse_vortex_plans` when
/// `fuse` is `true`, and returns `(executed_plan, batches)`.
///
/// # Panics
///
/// Panics if table registration, SQL planning, or execution fails.
async fn execute_multi_file_sql(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
    sql: &str,
    fuse: bool,
) -> (Arc<dyn ExecutionPlan>, Vec<RecordBatch>) {
    let ctx = SessionContext::new();
    let table = Arc::new(RealMultiFileVortexTable {
        schema,
        warehouse,
        tenant,
        files,
    });
    ctx.register_table("t", table).expect("register real table");
    let baseline = ctx
        .sql(sql)
        .await
        .expect("parse SQL")
        .create_physical_plan()
        .await
        .expect("plan SQL");
    let plan = if fuse {
        fuse_vortex_plans(baseline)
    } else {
        baseline
    };

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
    bind_plan_attempt_context(
        plan.as_ref(),
        Some(grant.cancellation.clone()),
        Some(Arc::clone(&pool)),
    );
    let task_ctx = bind_test_session(SessionConfig::new(), pool, grant);
    let batches = collect(Arc::clone(&plan), task_ctx)
        .await
        .expect("execute plan");
    (plan, batches)
}

/// Collects `(g -> (count_distinct_k, sum_v, count_star, avg_v))` from grouped
/// distinct+rider result batches, asserting exact Arrow types and unique group
/// keys.
///
/// # Panics
///
/// Panics if column types do not match `(Utf8, Int64, Int64, Int64, Float64)`
/// or a group key appears more than once.
fn collect_distinct_rider_rows(batches: &[RecordBatch]) -> BTreeMap<String, (i64, i64, i64, f64)> {
    let mut rows = BTreeMap::new();
    for batch in batches {
        let g_col = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("g must be Utf8");
        let distinct_k = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("COUNT(DISTINCT k) must be Int64");
        let sum_v = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("SUM(v) must be Int64");
        let count_star = batch
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("COUNT(*) must be Int64");
        let avg_v = batch
            .column(4)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("AVG(v) must be Float64");

        for row in 0..batch.num_rows() {
            let group = g_col.value(row).to_owned();
            let prev = rows.insert(
                group.clone(),
                (
                    distinct_k.value(row),
                    sum_v.value(row),
                    count_star.value(row),
                    avg_v.value(row),
                ),
            );
            assert!(
                prev.is_none(),
                "duplicate output group {group:?} in grouped distinct+rider result"
            );
        }
    }
    rows
}

/// Real-file seam proof for Acceptance 3.4 and REQ-011:
///
/// 1. Persists two real Vortex files via `BifrostVortexWriter`:
///    - Input 1: `(g="a", k="x", v=10), (g="a", k="x", v=20)`
///    - Input 2: `(g="a", k="y", v=30), (g="a", k=NULL, v=40), (g="b", k=NULL, v=5)`
/// 2. Executes `SELECT g, COUNT(DISTINCT k), SUM(v), COUNT(*), AVG(v) FROM t GROUP BY g`
///    through `fuse_vortex_plans`.
/// 3. Asserts exact typed multiset results `("a", 2, 100, 4, 25.0)` and
///    `("b", 0, 5, 1, 5.0)`, proving both inputs contributed, repeated pairs
///    affect distinct once while every selected row (including repeated and
///    NULL-key rows) affects riders, and groups with only NULL distinct keys
///    are preserved.
/// 4. Asserts `fused_distinct_rider_rows == 5` on the executed plan and folded
///    `QueryProfile`.
///
/// # Panics
///
/// Panics if typed results disagree or fused distinct+rider work accounting is
/// missing or inaccurate.
#[tokio::test]
async fn distinct_with_riders_two_real_files_consumes_fused_state() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let (schema, input_1, input_2) = build_acceptance_3_4_inputs();

    let path_1 = "tenant/distinct_riders_input_1.vortex";
    let path_2 = "tenant/distinct_riders_input_2.vortex";
    let size_1 = fixture
        .write_vortex_object(tenant, path_1, "distinct-riders-1", &input_1)
        .await;
    let size_2 = fixture
        .write_vortex_object(tenant, path_2, "distinct-riders-2", &input_2)
        .await;

    let sql = "SELECT g, COUNT(DISTINCT k), SUM(v), COUNT(*), AVG(v) FROM t GROUP BY g";
    let (fused, batches) = execute_multi_file_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        schema,
        vec![(path_1.to_owned(), size_1), (path_2.to_owned(), size_2)],
        sql,
        true,
    )
    .await;

    let rows = collect_distinct_rider_rows(&batches);
    assert_eq!(rows.len(), 2, "expected groups 'a' and 'b', got {rows:?}");

    let (a_distinct, a_sum, a_count, a_avg) = rows["a"];
    assert_eq!(
        (a_distinct, a_sum, a_count),
        (2, 100, 4),
        "group 'a' must count distinct k once (2) while accumulating all 4 rows (including duplicate and NULL-key riders)"
    );
    assert!((a_avg - 25.0).abs() < 1e-9, "group 'a' avg={a_avg}");

    let (b_distinct, b_sum, b_count, b_avg) = rows["b"];
    assert_eq!(
        (b_distinct, b_sum, b_count),
        (0, 5, 1),
        "group 'b' with only NULL distinct key must be preserved with distinct=0 and valid riders"
    );
    assert!((b_avg - 5.0).abs() < 1e-9, "group 'b' avg={b_avg}");

    let fused_rows = sum_plan_count_metric(fused.as_ref(), FUSED_DISTINCT_RIDER_ROWS_METRIC);
    assert_eq!(
        fused_rows, 5,
        "all 5 selected rows across both persisted Vortex inputs must be consumed by fused distinct+rider state ({FUSED_DISTINCT_RIDER_ROWS_METRIC} == 5), got {fused_rows}"
    );

    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        let profile = QueryProfile::new();
        profile.fold_root(fused.as_ref());
        drop(profile);
    });
    let counters = recorder.snapshot().counters;
    assert_eq!(
        sum_recorder_profile_metric(&counters, FUSED_DISTINCT_RIDER_ROWS_METRIC),
        5,
        "QueryProfile must fold {FUSED_DISTINCT_RIDER_ROWS_METRIC} == 5 faithfully: {counters:?}"
    );
}

/// Collects `(g -> (count_distinct_k, sum_distinct_v, sum_v, count_star, avg_v))`
/// from declined distinct+rider result batches, asserting exact Arrow types.
///
/// # Panics
///
/// Panics if column types do not match `(Utf8, Int64, Int64, Int64, Int64, Float64)`.
fn collect_declined_distinct_rows(
    batches: &[RecordBatch],
) -> BTreeMap<String, (i64, i64, i64, i64, f64)> {
    let mut map = BTreeMap::new();
    for batch in batches {
        let g_col = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("g must be Utf8");
        let c_dk = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("COUNT(DISTINCT k) must be Int64");
        let s_dv = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("SUM(DISTINCT v) must be Int64");
        let s_v = batch
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("SUM(v) must be Int64");
        let c_star = batch
            .column(4)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("COUNT(*) must be Int64");
        let avg_v = batch
            .column(5)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("AVG(v) must be Float64");
        for row in 0..batch.num_rows() {
            map.insert(
                g_col.value(row).to_owned(),
                (
                    c_dk.value(row),
                    s_dv.value(row),
                    s_v.value(row),
                    c_star.value(row),
                    avg_v.value(row),
                ),
            );
        }
    }
    map
}

/// Real-file seam proof for Acceptance 3.4 and REQ-011 declined-shape fallback:
///
/// Runs an unsupported distinct shape (`SUM(DISTINCT v)` alongside
/// `COUNT(DISTINCT k)` and ordinary riders) over the same two persisted Vortex
/// inputs, asserting `fused_distinct_rider_rows == 0` while ordinary DataFusion
/// returns the exact SQL result.
///
/// # Panics
///
/// Panics if SQL parity with ordinary DataFusion fails or if fused distinct
/// rider consumption is nonzero on the declined shape.
#[tokio::test]
async fn distinct_with_riders_declined_shape_falls_back_to_ordinary_datafusion() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let (schema, input_1, input_2) = build_acceptance_3_4_inputs();

    let path_1 = "tenant/distinct_riders_declined_1.vortex";
    let path_2 = "tenant/distinct_riders_declined_2.vortex";
    let size_1 = fixture
        .write_vortex_object(tenant, path_1, "distinct-riders-declined-1", &input_1)
        .await;
    let size_2 = fixture
        .write_vortex_object(tenant, path_2, "distinct-riders-declined-2", &input_2)
        .await;
    let files = vec![(path_1.to_owned(), size_1), (path_2.to_owned(), size_2)];

    let sql =
        "SELECT g, COUNT(DISTINCT k), SUM(DISTINCT v), SUM(v), COUNT(*), AVG(v) FROM t GROUP BY g";

    let (_baseline_plan, baseline_batches) = execute_multi_file_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&schema),
        files.clone(),
        sql,
        false,
    )
    .await;

    let (fused_plan, fused_batches) = execute_multi_file_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        schema,
        files,
        sql,
        true,
    )
    .await;

    let got = collect_declined_distinct_rows(&fused_batches);
    let expected = collect_declined_distinct_rows(&baseline_batches);
    assert_eq!(got.len(), 2);
    assert_eq!(expected.len(), 2);
    for key in ["a", "b"] {
        let g = got[key];
        let e = expected[key];
        assert_eq!(
            (g.0, g.1, g.2, g.3),
            (e.0, e.1, e.2, e.3),
            "declined shape must match DataFusion baseline for group {key:?}"
        );
        assert!(
            (g.4 - e.4).abs() < 1e-9,
            "declined shape AVG mismatch for group {key:?}: got={} expected={}",
            g.4,
            e.4
        );
    }
    assert_eq!(got["a"].0, 2);
    assert_eq!(got["a"].1, 100);
    assert_eq!(got["a"].2, 100);
    assert_eq!(got["a"].3, 4);
    assert_eq!(got["b"].0, 0);
    assert_eq!(got["b"].1, 5);
    assert_eq!(got["b"].2, 5);
    assert_eq!(got["b"].3, 1);

    let fused_rows = sum_plan_count_metric(fused_plan.as_ref(), FUSED_DISTINCT_RIDER_ROWS_METRIC);
    assert_eq!(
        fused_rows, 0,
        "declined distinct shape must stay on ordinary DataFusion ({FUSED_DISTINCT_RIDER_ROWS_METRIC} == 0), got {fused_rows}"
    );
}
