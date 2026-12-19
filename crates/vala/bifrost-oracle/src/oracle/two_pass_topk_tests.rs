//! Real-file seam and work-diagnostic tests for Journey 3.5 (exact grouped
//! Top-K through restricted two-pass admission and REQ-011 work-count
//! instrumentation).
//!
//! These tests exercise the real production Vortex writer
//! (`BifrostVortexWriter`), the multi-file `hot_file_scan` +
//! `vortex_source_with_options` reader path, and `fuse_vortex_plans` under a
//! single complete-domain admission owner.

use std::sync::Arc;

use arrow::array::{
    Array, Int64Array, RecordBatch, StringArray, StringViewArray, TimestampMicrosecondArray,
};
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
use super::vortex_scan::{bind_plan_attempt_context, vortex_source_with_options};
use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::oracle::fused::fuse_vortex_plans;
use crate::resources::{OracleResources, OracleSessionShape};
use crate::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};
use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

/// Pinned REQ-011 work-diagnostic counter name for scalar keys admitted by
/// restricted two-pass grouped Top-K pass 1.
pub(crate) const TWO_PASS_ADMITTED_KEYS_METRIC: &str = "two_pass_admitted_keys";

/// Pinned REQ-011 work-diagnostic counter name for selected rows eliminated by
/// restricted two-pass grouped Top-K before pass-2 composite aggregation.
pub(crate) const TWO_PASS_ELIMINATED_ROWS_METRIC: &str = "two_pass_eliminated_rows";

/// Pinned REQ-011 work-diagnostic counter name for queries where restricted
/// two-pass grouped Top-K declined elimination and executed ordinary
/// aggregation instead.
pub(crate) const TWO_PASS_DECLINED_METRIC: &str = "two_pass_declined";

/// Local warehouse fixture pairing an `OracleResources` governor, a local
/// `BifrostStorage` with `ImmutableFileCache`, and a `BifrostIcebergStorage`.
struct TwoPassFixture {
    /// Temp directory backing the local object store.
    _dir: tempfile::TempDir,
    /// Production warehouse wrapper owning `ImmutableFileCache`.
    warehouse: Arc<BifrostIcebergStorage>,
}

impl TwoPassFixture {
    /// Creates a fresh local warehouse fixture wired to
    /// `OracleResources::for_test()`.
    ///
    /// # Panics
    ///
    /// Panics if the temp directory, storage policy, or local storage fails to
    /// initialize.
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir for two-pass top-k fixture");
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
}

/// Persisted Vortex file handle registered with [`RealMultiFileVortexTable`].
#[derive(Debug, Clone)]
struct PersistedVortexFile {
    /// Object path inside the warehouse store.
    location: String,
    /// Persisted object size in bytes.
    size_bytes: usize,
}

/// Thin `TableProvider` serving an ordered list of real persisted Vortex files
/// through the production `vortex_source_with_options` + `hot_file_scan` seam.
#[derive(Debug)]
struct RealMultiFileVortexTable {
    /// Table Arrow schema.
    schema: SchemaRef,
    /// Production warehouse owning the object store and `ImmutableFileCache`.
    warehouse: Arc<BifrostIcebergStorage>,
    /// Owning tenant identity for cache keying and seal validation.
    tenant: DataTenantId,
    /// Ordered persisted Vortex files belonging to this table.
    files: Vec<PersistedVortexFile>,
    /// Optional partition cap; `Some(1)` forces sequential visitation in the
    /// exact order of [`Self::files`].
    max_partitions: Option<usize>,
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
        let hot_files = self
            .files
            .iter()
            .map(|file| HotFileSource {
                location: file.location.clone(),
                size_bytes: file.size_bytes,
                row_count: None,
                event_time: EventTimeStatistics::Unusable(EventTimeBoundsDefect::Missing),
            })
            .collect();
        let plan = hot_file_scan(
            source,
            hot_files,
            &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
            &self.schema,
            Some("wyrd_ingested_at"),
            &Arc::new(OracleSessionShape::for_test().config_options()),
            self.max_partitions,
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

/// Returns the Arrow schema `(wyrd_ingested_at, scalar, composite)` used by
/// two-pass grouped Top-K fixtures.
fn two_pass_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("scalar", DataType::Utf8, true),
        Field::new("composite", DataType::Utf8, false),
    ]))
}

/// Writes one real two-layer Vortex file containing `rows` (`(scalar, composite)`)
/// into `fixture.warehouse` at `rel_path` and returns its persisted descriptor.
///
/// # Panics
///
/// Panics if batch construction, Vortex serialization, or object-store write
/// fails.
async fn write_vortex_file(
    fixture: &TwoPassFixture,
    tenant: DataTenantId,
    rel_path: &str,
    base_ts: i64,
    rows: &[(Option<&str>, &str)],
) -> PersistedVortexFile {
    let schema = two_pass_schema();
    let ts: Vec<i64> = (0..rows.len())
        .map(|idx| base_ts + i64::try_from(idx).expect("row index fits i64"))
        .collect();
    let scalars: Vec<Option<&str>> = rows.iter().map(|(scalar, _)| *scalar).collect();
    let composites: Vec<&str> = rows.iter().map(|(_, composite)| *composite).collect();
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(StringArray::from(scalars)),
            Arc::new(StringArray::from(composites)),
        ],
    )
    .expect("build two-pass batch");

    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        batch.schema_ref(),
        rel_path,
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open two-layer BifrostVortexWriter");
    writer.write(&batch).expect("write two-pass batch");
    let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish Vortex file");
    let file_bytes = Bytes::from(raw_bytes);
    let size_bytes = file_bytes.len();
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel_path), file_bytes.into())
        .await
        .expect("put Vortex file");
    PersistedVortexFile {
        location: rel_path.to_owned(),
        size_bytes,
    }
}

/// Executes `sql` against a registered [`RealMultiFileVortexTable`] through
/// `fuse_vortex_plans` and returns `(fused_plan, batches)`.
///
/// # Panics
///
/// Panics if SQL planning or physical execution fails.
async fn execute_fused_two_pass_sql(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    files: Vec<PersistedVortexFile>,
    max_partitions: Option<usize>,
    sql: &str,
) -> (Arc<dyn ExecutionPlan>, Vec<RecordBatch>) {
    let ctx = SessionContext::new();
    let table = Arc::new(RealMultiFileVortexTable {
        schema: two_pass_schema(),
        warehouse,
        tenant,
        files,
        max_partitions,
    });
    ctx.register_table("t", table)
        .expect("register multi-file table");
    let df = ctx.sql(sql).await.expect("parse two-pass SQL");
    let baseline_plan = df.create_physical_plan().await.expect("plan two-pass SQL");
    let fused = fuse_vortex_plans(baseline_plan);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
    bind_plan_attempt_context(
        fused.as_ref(),
        Some(grant.cancellation.clone()),
        Some(Arc::clone(&pool)),
    );
    let task_ctx = bind_test_session(SessionConfig::new(), pool, grant);
    let batches = collect(Arc::clone(&fused), task_ctx)
        .await
        .expect("execute fused two-pass plan");
    (fused, batches)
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

/// Extracts an optional UTF-8 string value at `row` from either `StringArray`
/// or `StringViewArray`.
///
/// # Panics
///
/// Panics if `array` is neither `StringArray` nor `StringViewArray`.
fn extract_utf8_opt(array: &dyn Array, row: usize) -> Option<String> {
    if array.is_null(row) {
        return None;
    }
    if let Some(arr) = array.as_any().downcast_ref::<StringArray>() {
        return Some(arr.value(row).to_owned());
    }
    if let Some(arr) = array.as_any().downcast_ref::<StringViewArray>() {
        return Some(arr.value(row).to_owned());
    }
    panic!(
        "expected Utf8 or Utf8View array, got {:?}",
        array.data_type()
    );
}

/// Collects `(scalar, composite, count)` rows from executed `RecordBatch`es.
///
/// # Panics
///
/// Panics if column types do not match `(Utf8?, Utf8, Int64)`.
fn collect_topk_rows(batches: &[RecordBatch]) -> Vec<(Option<String>, String, i64)> {
    let mut rows = Vec::new();
    for batch in batches {
        let counts = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("COUNT(*) column must be Int64");
        for row in 0..batch.num_rows() {
            let scalar = extract_utf8_opt(batch.column(0).as_ref(), row);
            let composite = extract_utf8_opt(batch.column(1).as_ref(), row)
                .expect("composite column is non-null");
            rows.push((scalar, composite, counts.value(row)));
        }
    }
    rows
}

/// Builds deterministic singleton loser labels `"Z001"`..=`"Z200"` for the
/// requested inclusive range `start..=end`.
fn singleton_losers(start: usize, end: usize) -> Vec<String> {
    (start..=end).map(|i| format!("Z{i:03}")).collect()
}

/// Real-file seam proof for Acceptance 3.5 and REQ-011:
///
/// Under one complete-domain admission owner across 2 real persisted Vortex
/// files:
/// - File 1 holds `("X", "p")`, `("A", "p")`, and `("Z001", "p")..("Z100", "p")`.
/// - File 2 holds `("X", "p")`, `("B", "p")`, and `("Z101", "p")..("Z200", "p")`.
///
/// Asserts exact winner `("X", "p", 2)` (proving both `X` contributions entered
/// pass 2), `two_pass_admitted_keys > 0`, `two_pass_eliminated_rows > 0`, and
/// `two_pass_declined == 0`.
///
/// # Panics
///
/// Panics if the global winner is wrong or two-pass admission/elimination
/// diagnostics do not fire.
#[tokio::test]
async fn two_pass_topk_complete_domain_multi_file_admits_winner_and_eliminates_singletons() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = TwoPassFixture::new();
    let tenant = DataTenantId::new_v7();

    let losers_1 = singleton_losers(1, 100);
    let mut rows_1: Vec<(Option<&str>, &str)> = vec![(Some("X"), "p"), (Some("A"), "p")];
    rows_1.extend(losers_1.iter().map(|s| (Some(s.as_str()), "p")));

    let losers_2 = singleton_losers(101, 200);
    let mut rows_2: Vec<(Option<&str>, &str)> = vec![(Some("X"), "p"), (Some("B"), "p")];
    rows_2.extend(losers_2.iter().map(|s| (Some(s.as_str()), "p")));

    let file_1 = write_vortex_file(
        &fixture,
        tenant,
        "tenant/two_pass_complete_1.vortex",
        1_700_000_000_000_000,
        &rows_1,
    )
    .await;
    let file_2 = write_vortex_file(
        &fixture,
        tenant,
        "tenant/two_pass_complete_2.vortex",
        1_700_000_001_000_000,
        &rows_2,
    )
    .await;

    let sql = "SELECT scalar, composite, COUNT(*) AS c \
               FROM t \
               GROUP BY scalar, composite \
               ORDER BY c DESC, scalar ASC \
               LIMIT 1";
    let (fused, batches) = execute_fused_two_pass_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        vec![file_1, file_2],
        None,
        sql,
    )
    .await;

    let rows = collect_topk_rows(&batches);
    assert_eq!(
        rows,
        vec![(Some("X".to_owned()), "p".to_owned(), 2)],
        "complete-domain multi-file two-pass Top-K must aggregate both X contributions into (X, p, 2)"
    );

    let admitted = sum_plan_count_metric(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC);
    let eliminated = sum_plan_count_metric(fused.as_ref(), TWO_PASS_ELIMINATED_ROWS_METRIC);
    let declined = sum_plan_count_metric(fused.as_ref(), TWO_PASS_DECLINED_METRIC);
    assert!(
        admitted > 0,
        "eligible complete-domain two-pass Top-K must report {TWO_PASS_ADMITTED_KEYS_METRIC} > 0, got {admitted}"
    );
    assert!(
        eliminated > 0,
        "eligible complete-domain two-pass Top-K must eliminate losing singleton rows ({TWO_PASS_ELIMINATED_ROWS_METRIC} > 0), got {eliminated}"
    );
    assert_eq!(
        declined, 0,
        "eligible complete-domain two-pass Top-K must not decline ({TWO_PASS_DECLINED_METRIC} == 0), got {declined}"
    );
}

/// Verifies the small 3-row reverse-order singleton-tie fixture (`C`, `B`, `A`).
///
/// # Panics
///
/// Panics if `LIMIT 1 OFFSET 1` does not return `(B, p, 1)`.
async fn assert_reverse_order_singleton_tie_small(
    fixture: &TwoPassFixture,
    tenant: DataTenantId,
    sql: &str,
) {
    let file_c = write_vortex_file(
        fixture,
        tenant,
        "tenant/two_pass_tie_c.vortex",
        1_700_000_010_000_000,
        &[(Some("C"), "p")],
    )
    .await;
    let file_b = write_vortex_file(
        fixture,
        tenant,
        "tenant/two_pass_tie_b.vortex",
        1_700_000_011_000_000,
        &[(Some("B"), "p")],
    )
    .await;
    let file_a = write_vortex_file(
        fixture,
        tenant,
        "tenant/two_pass_tie_a.vortex",
        1_700_000_012_000_000,
        &[(Some("A"), "p")],
    )
    .await;

    let (_fused_small, batches_small) = execute_fused_two_pass_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        vec![file_c, file_b, file_a],
        Some(1),
        sql,
    )
    .await;
    assert_eq!(
        collect_topk_rows(&batches_small),
        vec![(Some("B".to_owned()), "p".to_owned(), 1)],
        "singleton tie with LIMIT 1 OFFSET 1 must return (B, p, 1) even when files are visited C, B, A"
    );
}

/// Verifies the profitable reverse-order singleton-tie fixture with `Z001..Z200` losers.
///
/// # Panics
///
/// Panics if `LIMIT 1 OFFSET 1` returns the wrong row or two-pass elimination
/// metrics do not show activation and loser elimination.
async fn assert_reverse_order_singleton_tie_profitable(
    fixture: &TwoPassFixture,
    tenant: DataTenantId,
    sql: &str,
) {
    let losers_hi = singleton_losers(101, 200);
    let mut rows_c: Vec<(Option<&str>, &str)> = vec![(Some("C"), "p")];
    rows_c.extend(losers_hi.iter().map(|s| (Some(s.as_str()), "p")));

    let losers_lo = singleton_losers(1, 100);
    let mut rows_b: Vec<(Option<&str>, &str)> = vec![(Some("B"), "p")];
    rows_b.extend(losers_lo.iter().map(|s| (Some(s.as_str()), "p")));

    let file_c_big = write_vortex_file(
        fixture,
        tenant,
        "tenant/two_pass_tie_big_c.vortex",
        1_700_000_020_000_000,
        &rows_c,
    )
    .await;
    let file_b_big = write_vortex_file(
        fixture,
        tenant,
        "tenant/two_pass_tie_big_b.vortex",
        1_700_000_021_000_000,
        &rows_b,
    )
    .await;
    let file_a_big = write_vortex_file(
        fixture,
        tenant,
        "tenant/two_pass_tie_big_a.vortex",
        1_700_000_022_000_000,
        &[(Some("A"), "p")],
    )
    .await;

    let (fused_big, batches_big) = execute_fused_two_pass_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        vec![file_c_big, file_b_big, file_a_big],
        Some(1),
        sql,
    )
    .await;
    assert_eq!(
        collect_topk_rows(&batches_big),
        vec![(Some("B".to_owned()), "p".to_owned(), 1)],
        "profitable singleton tie with LIMIT 1 OFFSET 1 must retain A and B in tie order and return (B, p, 1)"
    );

    let admitted = sum_plan_count_metric(fused_big.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC);
    let eliminated = sum_plan_count_metric(fused_big.as_ref(), TWO_PASS_ELIMINATED_ROWS_METRIC);
    let declined = sum_plan_count_metric(fused_big.as_ref(), TWO_PASS_DECLINED_METRIC);
    assert!(
        admitted > 0,
        "profitable singleton-tie two-pass must report {TWO_PASS_ADMITTED_KEYS_METRIC} > 0, got {admitted}"
    );
    assert!(
        eliminated > 0,
        "profitable singleton-tie two-pass must eliminate losing Z* rows ({TWO_PASS_ELIMINATED_ROWS_METRIC} > 0), got {eliminated}"
    );
    assert_eq!(
        declined, 0,
        "profitable singleton-tie two-pass must not decline ({TWO_PASS_DECLINED_METRIC} == 0), got {declined}"
    );
}

/// Real-file seam proof for Acceptance 3.5 singleton tie + `OFFSET` + reverse
/// file visitation order:
///
/// 1. Pure 3-file reverse order `("C", "p")`, `("B", "p")`, `("A", "p")` with
///    `ORDER BY c DESC, scalar ASC LIMIT 1 OFFSET 1` must return `("B", "p", 1)`.
/// 2. Profitable reverse-order singleton tie adding `("Z001", "p")..("Z200", "p")`
///    must return `("B", "p", 1)` while activating two-pass admission and
///    eliminating losing singleton rows (`two_pass_admitted_keys > 0` and
///    `two_pass_eliminated_rows > 0`).
///
/// # Panics
///
/// Panics if reverse-order tie resolution returns the wrong row or two-pass
/// does not activate on the profitable singleton-tie fixture.
#[tokio::test]
async fn two_pass_topk_singleton_tie_offset_reverse_file_order() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = TwoPassFixture::new();
    let tenant = DataTenantId::new_v7();
    let sql = "SELECT scalar, composite, COUNT(*) AS c \
               FROM t \
               GROUP BY scalar, composite \
               ORDER BY c DESC, scalar ASC \
               LIMIT 1 OFFSET 1";

    assert_reverse_order_singleton_tie_small(&fixture, tenant, sql).await;
    assert_reverse_order_singleton_tie_profitable(&fixture, tenant, sql).await;
}

/// Real-file seam proof for conservative `NULL` admission in Journey 3.5:
///
/// Splits `(NULL, "p")` across two files alongside singletons `("A", "p")`,
/// `("B", "p")`, and `("Z001", "p")..("Z200", "p")`. Asserts that `NULL` is
/// conservatively admitted, both `NULL` rows are aggregated into `(NULL, "p", 2)`,
/// and losing singleton rows are eliminated (`two_pass_admitted_keys > 0` and
/// `two_pass_eliminated_rows > 0`).
///
/// # Panics
///
/// Panics if `NULL` is dropped, miscounted, or two-pass fails to activate.
#[tokio::test]
async fn two_pass_topk_null_scalar_is_conservatively_admitted() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = TwoPassFixture::new();
    let tenant = DataTenantId::new_v7();

    let losers_1 = singleton_losers(1, 100);
    let mut rows_1: Vec<(Option<&str>, &str)> = vec![(None, "p"), (Some("A"), "p")];
    rows_1.extend(losers_1.iter().map(|s| (Some(s.as_str()), "p")));

    let losers_2 = singleton_losers(101, 200);
    let mut rows_2: Vec<(Option<&str>, &str)> = vec![(None, "p"), (Some("B"), "p")];
    rows_2.extend(losers_2.iter().map(|s| (Some(s.as_str()), "p")));

    let file_1 = write_vortex_file(
        &fixture,
        tenant,
        "tenant/two_pass_null_1.vortex",
        1_700_000_030_000_000,
        &rows_1,
    )
    .await;
    let file_2 = write_vortex_file(
        &fixture,
        tenant,
        "tenant/two_pass_null_2.vortex",
        1_700_000_031_000_000,
        &rows_2,
    )
    .await;

    let sql = "SELECT scalar, composite, COUNT(*) AS c \
               FROM t \
               GROUP BY scalar, composite \
               ORDER BY c DESC, scalar ASC \
               LIMIT 1";
    let (fused, batches) = execute_fused_two_pass_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        vec![file_1, file_2],
        None,
        sql,
    )
    .await;

    assert_eq!(
        collect_topk_rows(&batches),
        vec![(None, "p".to_owned(), 2)],
        "NULL scalar key must be conservatively admitted and aggregated across both files"
    );

    let admitted = sum_plan_count_metric(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC);
    let eliminated = sum_plan_count_metric(fused.as_ref(), TWO_PASS_ELIMINATED_ROWS_METRIC);
    let declined = sum_plan_count_metric(fused.as_ref(), TWO_PASS_DECLINED_METRIC);
    assert!(
        admitted > 0,
        "NULL-admitting two-pass Top-K must report {TWO_PASS_ADMITTED_KEYS_METRIC} > 0, got {admitted}"
    );
    assert!(
        eliminated > 0,
        "NULL-admitting two-pass Top-K must eliminate losing singleton rows ({TWO_PASS_ELIMINATED_ROWS_METRIC} > 0), got {eliminated}"
    );
    assert_eq!(
        declined, 0,
        "NULL-admitting two-pass Top-K must not decline ({TWO_PASS_DECLINED_METRIC} == 0), got {declined}"
    );
}

/// Executes a non-eligible two-pass query and asserts exact output along with
/// `two_pass_declined > 0` and `two_pass_eliminated_rows == 0`.
///
/// # Panics
///
/// Panics if the returned rows do not match `expected`, if the decline counter
/// is zero, or if any rows were eliminated.
async fn assert_declined_two_pass_query(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    files: Vec<PersistedVortexFile>,
    sql: &str,
    expected: Vec<(Option<String>, String, i64)>,
    label: &str,
) {
    let (fused, batches) = execute_fused_two_pass_sql(warehouse, tenant, files, None, sql).await;
    assert_eq!(
        collect_topk_rows(&batches),
        expected,
        "{label} must still return exact winner {expected:?}"
    );
    let declined = sum_plan_count_metric(fused.as_ref(), TWO_PASS_DECLINED_METRIC);
    let eliminated = sum_plan_count_metric(fused.as_ref(), TWO_PASS_ELIMINATED_ROWS_METRIC);
    assert!(
        declined > 0,
        "{label} must record {TWO_PASS_DECLINED_METRIC} > 0, got {declined}"
    );
    assert_eq!(
        eliminated, 0,
        "{label} must not eliminate rows ({TWO_PASS_ELIMINATED_ROWS_METRIC} == 0), got {eliminated}"
    );
}

/// Real-file seam proof for Journey 3.5 decline conditions (`HAVING` and
/// non-eligible `ORDER BY` shapes):
///
/// 1. A non-eligible `HAVING` predicate (`HAVING MIN(composite) = 'p'`) must
///    decline two-pass elimination (`two_pass_declined > 0`,
///    `two_pass_eliminated_rows == 0`) and produce exact `("X", "p", 2)`.
/// 2. A non-eligible ascending count order (`ORDER BY c ASC, scalar ASC LIMIT 1`)
///    must decline two-pass elimination (`two_pass_declined > 0`,
///    `two_pass_eliminated_rows == 0`) and produce exact `("A", "p", 1)`.
///
/// # Panics
///
/// Panics if either non-eligible shape eliminates rows, omits the decline
/// metric, or returns an incorrect SQL result.
#[tokio::test]
async fn two_pass_topk_declines_non_eligible_having_and_order() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = TwoPassFixture::new();
    let tenant = DataTenantId::new_v7();

    let losers_1 = singleton_losers(1, 100);
    let mut rows_1: Vec<(Option<&str>, &str)> = vec![(Some("X"), "p"), (Some("A"), "p")];
    rows_1.extend(losers_1.iter().map(|s| (Some(s.as_str()), "p")));

    let losers_2 = singleton_losers(101, 200);
    let mut rows_2: Vec<(Option<&str>, &str)> = vec![(Some("X"), "p"), (Some("B"), "p")];
    rows_2.extend(losers_2.iter().map(|s| (Some(s.as_str()), "p")));

    let file_1 = write_vortex_file(
        &fixture,
        tenant,
        "tenant/two_pass_decline_1.vortex",
        1_700_000_040_000_000,
        &rows_1,
    )
    .await;
    let file_2 = write_vortex_file(
        &fixture,
        tenant,
        "tenant/two_pass_decline_2.vortex",
        1_700_000_041_000_000,
        &rows_2,
    )
    .await;

    let having_sql = "SELECT scalar, composite, COUNT(*) AS c \
                      FROM t \
                      GROUP BY scalar, composite \
                      HAVING MIN(composite) = 'p' \
                      ORDER BY c DESC, scalar ASC \
                      LIMIT 1";
    assert_declined_two_pass_query(
        Arc::clone(&fixture.warehouse),
        tenant,
        vec![file_1.clone(), file_2.clone()],
        having_sql,
        vec![(Some("X".to_owned()), "p".to_owned(), 2)],
        "non-eligible HAVING query",
    )
    .await;

    let order_sql = "SELECT scalar, composite, COUNT(*) AS c \
                     FROM t \
                     GROUP BY scalar, composite \
                     ORDER BY c ASC, scalar ASC \
                     LIMIT 1";
    assert_declined_two_pass_query(
        Arc::clone(&fixture.warehouse),
        tenant,
        vec![file_1, file_2],
        order_sql,
        vec![(Some("A".to_owned()), "p".to_owned(), 1)],
        "non-eligible ORDER BY query",
    )
    .await;
}

/// Executes `sql` against `files` through `fuse_vortex_plans` with an explicit
/// `pool` and returns `(fused_plan, collect_result)`.
async fn try_execute_fused_two_pass_sql_with_pool(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    files: Vec<PersistedVortexFile>,
    max_partitions: Option<usize>,
    sql: &str,
    pool: Arc<dyn MemoryPool>,
) -> (
    Arc<dyn ExecutionPlan>,
    datafusion::error::Result<Vec<RecordBatch>>,
) {
    let ctx = SessionContext::new();
    let table = Arc::new(RealMultiFileVortexTable {
        schema: two_pass_schema(),
        warehouse,
        tenant,
        files,
        max_partitions,
    });
    ctx.register_table("t", table)
        .expect("register multi-file table");
    let df = ctx.sql(sql).await.expect("parse two-pass SQL");
    let baseline_plan = df.create_physical_plan().await.expect("plan two-pass SQL");
    let fused = fuse_vortex_plans(baseline_plan);

    let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
    bind_plan_attempt_context(
        fused.as_ref(),
        Some(grant.cancellation.clone()),
        Some(Arc::clone(&pool)),
    );
    let task_ctx = bind_test_session(SessionConfig::new(), pool, grant);
    let result = collect(Arc::clone(&fused), task_ctx).await;
    (fused, result)
}

/// Verifies Pass-1 tight-pool refusal (256 B) on 200 distinct scalar keys and
/// zero byte settlement after stream drop.
///
/// # Panics
///
/// Panics if the plan is not `FusedTwoPassTopKExec`, if Pass-1 does not fail
/// with `ResourcesExhausted`, or if any bytes remain reserved after drop.
async fn assert_tight_pass1_pool_refusal(fixture: &TwoPassFixture, tenant: DataTenantId) {
    let singletons: Vec<String> = (0..200_usize).map(|i| format!("S{i:04}")).collect();
    let rows_pass1: Vec<(Option<&str>, &str)> =
        singletons.iter().map(|s| (Some(s.as_str()), "p")).collect();
    let file_pass1 = write_vortex_file(
        fixture,
        tenant,
        "tenant/two_pass_oom_pass1.vortex",
        1_700_000_050_000_000,
        &rows_pass1,
    )
    .await;

    let sql_large_limit = "SELECT scalar, composite, COUNT(*) AS c \
                           FROM t \
                           GROUP BY scalar, composite \
                           ORDER BY c DESC, scalar ASC \
                           LIMIT 100 OFFSET 100";
    let tight_pass1_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256));
    let (plan_p1, res_p1) = try_execute_fused_two_pass_sql_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        vec![file_pass1],
        Some(1),
        sql_large_limit,
        Arc::clone(&tight_pass1_pool),
    )
    .await;
    assert!(
        plan_p1.name() == "FusedTwoPassTopKExec"
            || format!(
                "{}",
                datafusion::physical_plan::displayable(plan_p1.as_ref()).indent(true)
            )
            .contains("FusedTwoPassTopKExec"),
        "query must plan through FusedTwoPassTopKExec"
    );
    assert!(
        matches!(
            res_p1,
            Err(datafusion::error::DataFusionError::ResourcesExhausted(_))
        ),
        "tight Pass-1 pool must return ResourcesExhausted, got {res_p1:?}"
    );
    assert_eq!(
        tight_pass1_pool.reserved(),
        0,
        "tight Pass-1 pool must retain zero bytes after error/drop"
    );
}

/// Verifies Pass-2 tight-pool refusal (2 KiB) and generous-pool completion
/// (64 MiB) on a 1-to-200 scalar-to-composite fan-out fixture.
///
/// # Panics
///
/// Panics if the tight pool fails to refuse, if the generous pool returns
/// incorrect Top-K rows, or if either pool retains bytes after drop.
async fn assert_tight_and_generous_pass2_pool(fixture: &TwoPassFixture, tenant: DataTenantId) {
    let composites: Vec<String> = (0..200_usize)
        .map(|i| format!("composite_group_payload_{i:04}"))
        .collect();
    let mut rows_pass2: Vec<(Option<&str>, &str)> = Vec::with_capacity(201);
    rows_pass2.push((Some("HOT"), composites[0].as_str()));
    for c in &composites {
        rows_pass2.push((Some("HOT"), c.as_str()));
    }
    let file_pass2 = write_vortex_file(
        fixture,
        tenant,
        "tenant/two_pass_oom_pass2.vortex",
        1_700_000_051_000_000,
        &rows_pass2,
    )
    .await;

    let sql_pass2 = "SELECT scalar, composite, COUNT(*) AS c \
                     FROM t \
                     GROUP BY scalar, composite \
                     ORDER BY c DESC, scalar ASC \
                     LIMIT 1";
    let tight_pass2_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2048));
    let (_plan_p2, res_p2) = try_execute_fused_two_pass_sql_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        vec![file_pass2.clone()],
        Some(1),
        sql_pass2,
        Arc::clone(&tight_pass2_pool),
    )
    .await;
    assert!(
        matches!(
            res_p2,
            Err(datafusion::error::DataFusionError::ResourcesExhausted(_))
        ),
        "tight Pass-2 pool must return ResourcesExhausted, got {res_p2:?}"
    );
    assert_eq!(
        tight_pass2_pool.reserved(),
        0,
        "tight Pass-2 pool must retain zero bytes after error/drop"
    );

    let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let (_plan_ok, res_ok) = try_execute_fused_two_pass_sql_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        vec![file_pass2],
        Some(1),
        sql_pass2,
        Arc::clone(&ok_pool),
    )
    .await;
    let batches = res_ok.expect("generous pool must execute two-pass Top-K");
    assert_eq!(
        collect_topk_rows(&batches),
        vec![(Some("HOT".to_owned()), composites[0].clone(), 2)]
    );
    assert_eq!(
        ok_pool.reserved(),
        0,
        "completed two-pass Top-K stream must release all reserved bytes on drop"
    );
}

/// Real-file bounded `GreedyMemoryPool` proof for Journey 3.5 memory governance:
///
/// 1. Pass-1 tight pool (256 B) on 200 distinct scalar keys refuses with
///    `ResourcesExhausted` and settles `pool.reserved() == 0`.
/// 2. Pass-2 tight pool (2 KiB) on 1 repeated scalar key (`"HOT"`) fanning out
///    into 200 distinct composite groups refuses with `ResourcesExhausted` and
///    settles `pool.reserved() == 0`.
/// 3. Generous pool (64 MiB) completes with exact Top-K output and settles
///    `pool.reserved() == 0` once the stream finishes and drops.
///
/// # Panics
///
/// Panics if a tight pool fails to return `ResourcesExhausted`, retains bytes
/// after drop, or the generous-pool run returns incorrect results.
#[tokio::test]
async fn two_pass_topk_tight_memory_pool_refuses_and_releases_all_bytes_on_drop() {
    let fixture = TwoPassFixture::new();
    let tenant = DataTenantId::new_v7();

    assert_tight_pass1_pool_refusal(&fixture, tenant).await;
    assert_tight_and_generous_pass2_pool(&fixture, tenant).await;
}
