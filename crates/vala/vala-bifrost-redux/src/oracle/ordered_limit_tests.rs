//! Real-file seam and work-diagnostic tests for Journey 3.6 (ordered row Top-K
//! via Option-A per-part/per-granule ZoneWalk with late payload gather, and
//! unordered grouped LIMIT completion).
//!
//! These tests exercise the real production Vortex writer
//! (`BifrostVortexWriter`), `ImmutableFileCache` + `vortex_source_with_options`,
//! `fuse_vortex_plans`, and `QueryProfile` metric folding.

use std::sync::Arc;

use arrow::array::{
    Array, BooleanArray, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray,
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
use vortex::buffer::ByteBuffer;
use vortex::error::VortexResult;
use vortex::file::OpenOptionsSessionExt as _;
use vortex::layout::LayoutRef;
use vortex::layout::layouts::zoned::Zoned;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::QueryClass;

use super::bindings::{OracleExecutionGrant, bind_test_session};
use super::exec::{HotFileSource, HotObjects, hot_file_scan};
use super::profile::QueryProfile;
use super::vortex_engine::fuse_vortex_plans;
use super::vortex_scan::{
    bind_plan_attempt_context, oracle_vortex_session, vortex_source_with_options,
};
use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::resources::{OracleResources, OracleSessionShape};
use crate::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};
use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

/// Pinned REQ-011 work-diagnostic counter name for payload rows gathered after
/// ordered Top-K locator admission (including any locators needed for OFFSET).
pub(crate) const TOPK_PAYLOAD_ROWS_GATHERED_METRIC: &str = "topk_payload_rows_gathered";

/// Pinned REQ-011 work-diagnostic counter name for candidate groups locked and
/// completed across all contributing spans/files under unordered grouped LIMIT.
pub(crate) const UNORDERED_LIMIT_LOCKED_GROUPS_METRIC: &str = "unordered_limit_locked_groups";

/// Local warehouse fixture pairing an `OracleResources` governor, a local
/// `BifrostStorage` with `ImmutableFileCache`, and a `BifrostIcebergStorage`.
struct RealFileFixture {
    /// Temp directory backing the local object store.
    _dir: tempfile::TempDir,
    /// Shared Oracle memory governor.
    _oracle: OracleResources,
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
        let dir = tempfile::tempdir().expect("tempdir for ordered-limit fixture");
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
            _oracle: oracle,
            warehouse,
        }
    }
}

/// Thin `TableProvider` serving one or more real persisted Vortex files through
/// the production `vortex_source_with_options` + `hot_file_scan` seam.
#[derive(Debug)]
struct RealHotVortexTable {
    /// Table Arrow schema.
    schema: SchemaRef,
    /// Production warehouse owning the object store and `ImmutableFileCache`.
    warehouse: Arc<BifrostIcebergStorage>,
    /// Owning tenant identity for cache keying and seal validation.
    tenant: DataTenantId,
    /// Persisted `(object_path, size_bytes)` parts backing this table.
    files: Vec<(String, usize)>,
}

#[async_trait::async_trait]
impl TableProvider for RealHotVortexTable {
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

/// Finds the first `Zoned` layout node inside a column layout tree and returns
/// `(zone_len, zone_count)`.
///
/// # Errors
///
/// Returns a `VortexError` when layout traversal fails.
fn find_zoned_layout_geometry(layout: &LayoutRef) -> VortexResult<Option<(usize, usize)>> {
    if layout.is::<Zoned>() {
        let zoned = layout.as_::<Zoned>();
        let zone_len = zoned.zone_len();
        let zone_count = usize::try_from(
            zoned
                .row_count()
                .div_ceil(u64::try_from(zone_len).unwrap_or(1).max(1)),
        )
        .unwrap_or(usize::MAX);
        return Ok(Some((zone_len, zone_count)));
    }
    for child in layout.children()? {
        if let Some(geometry) = find_zoned_layout_geometry(&child)? {
            return Ok(Some(geometry));
        }
    }
    Ok(None)
}

/// Returns the Arrow schema used by the ordered Top-K and grouped LIMIT
/// real-file fixtures: `(wyrd_ingested_at, key, secondary, id, keep)`.
fn ordered_limit_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("key", DataType::Utf8, true),
        Field::new("secondary", DataType::Int64, true),
        Field::new("id", DataType::Int64, false),
        Field::new("keep", DataType::Boolean, false),
    ]))
}

/// Builds a `RecordBatch` for [`ordered_limit_schema`] from typed row tuples
/// `(key, secondary, id, keep)`.
///
/// # Panics
///
/// Panics if Arrow batch construction fails.
fn build_ordered_batch(rows: &[(Option<&str>, Option<i64>, i64, bool)]) -> RecordBatch {
    let schema = ordered_limit_schema();
    let ts: Vec<i64> = (0..rows.len())
        .map(|i| 1_700_000_000_000_000 + i64::try_from(i).expect("row index fits i64"))
        .collect();
    let keys: Vec<Option<&str>> = rows.iter().map(|r| r.0).collect();
    let secondaries: Vec<Option<i64>> = rows.iter().map(|r| r.1).collect();
    let ids: Vec<i64> = rows.iter().map(|r| r.2).collect();
    let keeps: Vec<bool> = rows.iter().map(|r| r.3).collect();
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(StringArray::from(keys)),
            Arc::new(Int64Array::from(secondaries)),
            Arc::new(Int64Array::from(ids)),
            Arc::new(BooleanArray::from(keeps)),
        ],
    )
    .expect("build ordered-limit RecordBatch")
}

/// Writes `batch` to a real `WYRD_2026_12_0` two-layer compacted Vortex file
/// sorted on `sort_keys` and stores it at `rel_path` inside `fixture.warehouse`.
///
/// # Panics
///
/// Panics if writing or persisting the Vortex object fails.
async fn write_and_store_vortex_part(
    fixture: &RealFileFixture,
    tenant: DataTenantId,
    rel_path: &str,
    batch: &RecordBatch,
    sort_keys: &[String],
) -> Bytes {
    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        batch.schema_ref(),
        rel_path,
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            sort_keys,
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open two-layer BifrostVortexWriter");
    writer.write(batch).expect("write batch to Vortex");
    let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish Vortex file");
    let file_bytes = Bytes::from(raw_bytes);
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel_path), file_bytes.clone().into())
        .await
        .expect("put Vortex object");
    file_bytes
}

/// Executes `sql` against `files` through `fuse_vortex_plans` (when `fuse` is
/// `true`) or un-fused DataFusion (when `fuse` is `false`).
///
/// # Panics
///
/// Panics if SQL planning or execution fails.
async fn execute_sql(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
    sql: &str,
    fuse: bool,
) -> (Arc<dyn ExecutionPlan>, Vec<RecordBatch>) {
    let ctx = SessionContext::new();
    let table = Arc::new(RealHotVortexTable {
        schema,
        warehouse,
        tenant,
        files,
    });
    ctx.register_table("t", table).expect("register real table");
    let df = ctx.sql(sql).await.expect("parse SQL");
    let baseline_plan = df.create_physical_plan().await.expect("plan SQL");
    let plan = if fuse {
        fuse_vortex_plans(baseline_plan)
    } else {
        baseline_plan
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
        .expect("execute physical plan");
    (plan, batches)
}

/// Collects all `Int64` values from column 0 across `batches`.
///
/// # Panics
///
/// Panics if column 0 is not `Int64`.
fn collect_i64_column(batches: &[RecordBatch]) -> Vec<i64> {
    let mut out = Vec::new();
    for batch in batches {
        let col = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("column 0 is Int64");
        for row in 0..batch.num_rows() {
            out.push(col.value(row));
        }
    }
    out
}

/// Collects `(String, i64)` group-count pairs from `batches`.
///
/// # Panics
///
/// Panics if column 0 is not `Utf8` or column 1 is not `Int64`.
fn collect_group_counts(batches: &[RecordBatch]) -> Vec<(String, i64)> {
    let mut out = Vec::new();
    for batch in batches {
        let keys = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("group key column is Utf8");
        let counts = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("group count column is Int64");
        for row in 0..batch.num_rows() {
            out.push((keys.value(row).to_owned(), counts.value(row)));
        }
    }
    out
}

/// Real-file seam proof for Acceptance 3.6 and REQ-011 (ordered row Top-K with
/// late payload gather across multiple 8,192-row spans):
///
/// 1. Writes one real `WYRD_2026_12_0` persisted Vortex file sorted on leading
///    `key` ASC alone across 2 real 8,192-row granules:
///    - Earlier span (granule 0): `(a, 0, 99, false)`, `(a, 4, 40, true)`,
///      `(a, 3, 30, true)`, plus `8,189` filtered-out `"a"` filler rows.
///    - Last span (granule 1): `(a, 1, 11, true)`, `(a, 2, 20, true)`,
///      `(b, 1, 10, true)`, plus `2,200` surviving `"b"`/`"c"` payload rows.
/// 2. Asserts the actual persisted `Zoned` span layout (`zone_len == 8_192`,
///    `zone_count >= 2`) and repeated leading `"a"` occurrences across spans.
/// 3. Executes `SELECT id FROM t WHERE keep = true ORDER BY key ASC, secondary ASC LIMIT 2 OFFSET 1`.
/// 4. Asserts exact ordered payload IDs `[20, 30]`.
/// 5. Asserts `topk_payload_rows_gathered > 0 && topk_payload_rows_gathered <= 3`
///    (only admitted Top-K + OFFSET locators gathered; decoding all payloads
///    fails) and verifies `QueryProfile::fold_root` folds the counter faithfully.
///
/// # Panics
///
/// Panics if span layout, ordered IDs, or REQ-011 late payload gather bounds
/// fail.
#[tokio::test]
async fn ordered_topk_real_file_late_payload_gather_across_spans() {
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();

    // Build rows sorted on leading `key` ASC alone (secondary is unsorted):
    // - Span 0 (rows 0..8_192): filtered-out (a, 0, 99), surviving (a, 4, 40)
    //   and (a, 3, 30), plus 8,189 filtered-out "a" filler rows so span 0 is a
    //   complete 8,192-row granule.
    // - Span 1 (rows 8_192..10_395, last span): surviving (a, 1, 11),
    //   (a, 2, 20), (b, 1, 10), plus 1,100 surviving "b" and 1,100 surviving "c"
    //   payload rows so decoding all surviving payloads is > 2,200 rows.
    let mut rows: Vec<(Option<&str>, Option<i64>, i64, bool)> = Vec::with_capacity(10_395);
    rows.push((Some("a"), Some(0), 99, false));
    rows.push((Some("a"), Some(4), 40, true));
    rows.push((Some("a"), Some(3), 30, true));
    for i in 0..8_189_i64 {
        rows.push((Some("a"), Some(100 + i), 10_000 + i, false));
    }
    assert_eq!(
        rows.len(),
        8_192,
        "span 0 must fill one full 8,192-row granule"
    );
    rows.push((Some("a"), Some(1), 11, true));
    rows.push((Some("a"), Some(2), 20, true));
    rows.push((Some("b"), Some(1), 10, true));
    for i in 0..1_100_i64 {
        rows.push((Some("b"), Some(2 + i), 20_000 + i, true));
    }
    for i in 0..1_100_i64 {
        rows.push((Some("c"), Some(1 + i), 30_000 + i, true));
    }

    // Verify input fixture is sorted on leading `key` ASC alone and repeats "a"
    // across both span 0 and span 1.
    assert!(
        rows.windows(2).all(|w| w[0].0 <= w[1].0),
        "fixture rows must be sorted on leading key ASC"
    );
    assert_eq!(rows[0].0, Some("a"));
    assert_eq!(rows[8_191].0, Some("a"));
    assert_eq!(rows[8_192].0, Some("a"));
    assert_eq!(rows[8_193].0, Some("a"));

    let batch = build_ordered_batch(&rows);
    let rel_path = "tenant/ordered_topk_multi_span.vortex";
    let sort_keys = vec!["key".to_owned()];
    let file_bytes =
        write_and_store_vortex_part(&fixture, tenant, rel_path, &batch, &sort_keys).await;

    // Assert actual persisted Vortex Zoned span layout on the `key` column.
    let opened = oracle_vortex_session()
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(file_bytes.to_vec()))
        .expect("open written Vortex file");
    let root_children = opened
        .footer()
        .layout()
        .children()
        .expect("root layout children");
    let (zone_len, zone_count) = find_zoned_layout_geometry(&root_children[1])
        .expect("inspect key zoned layout")
        .expect("persisted key column must carry a Zoned layout");
    assert_eq!(
        zone_len, 8_192,
        "two-layer compacted file must use 8,192-row granules"
    );
    assert!(
        zone_count >= 2,
        "ordered Top-K fixture must span at least 2 persisted granules, got {zone_count}"
    );

    let sql = "SELECT id FROM t WHERE keep = true ORDER BY key ASC, secondary ASC LIMIT 2 OFFSET 1";
    let (fused, batches) = execute_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        batch.schema(),
        vec![(rel_path.to_owned(), file_bytes.len())],
        sql,
        true,
    )
    .await;

    let ids = collect_i64_column(&batches);
    assert_eq!(
        ids,
        vec![20, 30],
        "ORDER BY key ASC, secondary ASC LIMIT 2 OFFSET 1 must return exact payload IDs [20, 30]"
    );

    let gathered = sum_plan_count_metric(fused.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC);
    assert!(
        gathered > 0 && gathered <= 3,
        "late payload gather must report 0 < {TOPK_PAYLOAD_ROWS_GATHERED_METRIC} <= 3 (admitted Top-K + OFFSET locators only), got {gathered}"
    );

    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        let profile = QueryProfile::new();
        profile.fold_root(fused.as_ref());
        drop(profile);
    });
    let counters = recorder.snapshot().counters;
    assert_eq!(
        sum_recorder_profile_metric(&counters, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
        gathered,
        "QueryProfile must fold {TOPK_PAYLOAD_ROWS_GATHERED_METRIC} faithfully: {counters:?}"
    );
}

/// Real-file seam proof for Acceptance 3.6 Option-A overlapping independently
/// sorted parts:
///
/// Writes two separate `WYRD_2026_12_0` Vortex files, each independently sorted
/// on leading `key` ASC alone, whose leading-key ranges overlap (`["a", "d"]`
/// and `["a", "e"]`). Proves cross-part ZoneWalk uses per-part/per-granule
/// bounds without assuming disjoint parts, returns exact `[20, 30]`, and bounds
/// `topk_payload_rows_gathered` to `<= 3`.
///
/// # Panics
///
/// Panics if ordered IDs or late payload gather bounds fail across overlapping
/// sorted parts.
#[tokio::test]
async fn ordered_topk_overlapping_sorted_parts_option_a() {
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let sort_keys = vec!["key".to_owned()];

    // Part 1: leading-key range ["a", "d"].
    let mut part1_rows: Vec<(Option<&str>, Option<i64>, i64, bool)> = Vec::new();
    part1_rows.push((Some("a"), Some(0), 99, false));
    part1_rows.push((Some("a"), Some(4), 40, true));
    part1_rows.push((Some("a"), Some(3), 30, true));
    for i in 0..250_i64 {
        part1_rows.push((Some("c"), Some(1 + i), 10_000 + i, true));
    }
    for i in 0..250_i64 {
        part1_rows.push((Some("d"), Some(1 + i), 20_000 + i, true));
    }
    let part1_batch = build_ordered_batch(&part1_rows);
    let part1_path = "tenant/ordered_topk_overlap_part1.vortex";
    let part1_bytes =
        write_and_store_vortex_part(&fixture, tenant, part1_path, &part1_batch, &sort_keys).await;

    // Part 2: leading-key range ["a", "e"] (overlaps Part 1 on ["a", "d"]).
    let mut part2_rows: Vec<(Option<&str>, Option<i64>, i64, bool)> = Vec::new();
    part2_rows.push((Some("a"), Some(1), 11, true));
    part2_rows.push((Some("a"), Some(2), 20, true));
    part2_rows.push((Some("b"), Some(1), 10, true));
    for i in 0..250_i64 {
        part2_rows.push((Some("b"), Some(2 + i), 30_000 + i, true));
    }
    for i in 0..250_i64 {
        part2_rows.push((Some("e"), Some(1 + i), 40_000 + i, true));
    }
    let part2_batch = build_ordered_batch(&part2_rows);
    let part2_path = "tenant/ordered_topk_overlap_part2.vortex";
    let part2_bytes =
        write_and_store_vortex_part(&fixture, tenant, part2_path, &part2_batch, &sort_keys).await;

    let sql = "SELECT id FROM t WHERE keep = true ORDER BY key ASC, secondary ASC LIMIT 2 OFFSET 1";
    let (fused, batches) = execute_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        part1_batch.schema(),
        vec![
            (part1_path.to_owned(), part1_bytes.len()),
            (part2_path.to_owned(), part2_bytes.len()),
        ],
        sql,
        true,
    )
    .await;

    let ids = collect_i64_column(&batches);
    assert_eq!(
        ids,
        vec![20, 30],
        "overlapping Option-A sorted parts must yield exact ordered payload IDs [20, 30]"
    );

    let gathered = sum_plan_count_metric(fused.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC);
    assert!(
        gathered > 0 && gathered <= 3,
        "overlapping Option-A late gather must report 0 < {TOPK_PAYLOAD_ROWS_GATHERED_METRIC} <= 3, got {gathered}"
    );
}

/// Real-file seam proof for Acceptance 3.6 `LIMIT 0` and null-ordering rules:
///
/// Writes a persisted file with nullable `key` and `secondary` (including
/// `NULL` keys and 300+ non-winning payload rows), then verifies `LIMIT 0`,
/// `ASC NULLS FIRST`, `ASC NULLS LAST`, and `DESC NULLS FIRST` against un-fused
/// DataFusion baseline parity and `topk_payload_rows_gathered` bounds.
///
/// # Panics
///
/// Panics if any null-order / `LIMIT 0` query disagrees with DataFusion or
/// violates late payload gather bounds.
#[tokio::test]
async fn ordered_topk_limit_zero_and_null_order() {
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let sort_keys = vec!["key".to_owned()];

    // Stored with non-null keys sorted ascending and NULL keys at the tail.
    let mut rows: Vec<(Option<&str>, Option<i64>, i64, bool)> = Vec::new();
    rows.push((Some("a"), Some(2), 12, true));
    rows.push((Some("a"), Some(1), 11, true));
    rows.push((Some("b"), Some(1), 21, true));
    for i in 0..150_i64 {
        rows.push((Some("c"), Some(1 + i), 10_000 + i, true));
    }
    for i in 0..150_i64 {
        rows.push((Some("d"), Some(1 + i), 20_000 + i, true));
    }
    rows.push((None, Some(2), 2, true));
    rows.push((None, Some(1), 1, true));

    let batch = build_ordered_batch(&rows);
    let rel_path = "tenant/ordered_topk_nulls_and_limit_zero.vortex";
    let file_bytes =
        write_and_store_vortex_part(&fixture, tenant, rel_path, &batch, &sort_keys).await;
    let files = vec![(rel_path.to_owned(), file_bytes.len())];

    // 1. LIMIT 0: zero rows returned and zero payload rows gathered.
    let limit_zero_sql = "SELECT id FROM t ORDER BY key ASC, secondary ASC LIMIT 0";
    let (fused_zero, zero_batches) = execute_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        batch.schema(),
        files.clone(),
        limit_zero_sql,
        true,
    )
    .await;
    assert!(
        collect_i64_column(&zero_batches).is_empty(),
        "LIMIT 0 must return zero rows"
    );
    assert_eq!(
        sum_plan_count_metric(fused_zero.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
        0,
        "LIMIT 0 must gather zero payload rows"
    );

    // 2. Null-ordering permutations compared against un-fused DataFusion.
    for sql in [
        "SELECT id FROM t ORDER BY key ASC NULLS FIRST, secondary ASC LIMIT 3",
        "SELECT id FROM t ORDER BY key ASC NULLS LAST, secondary ASC LIMIT 3",
        "SELECT id FROM t ORDER BY key DESC NULLS FIRST, secondary ASC LIMIT 3",
    ] {
        let (_, baseline_batches) = execute_sql(
            Arc::clone(&fixture.warehouse),
            tenant,
            batch.schema(),
            files.clone(),
            sql,
            false,
        )
        .await;
        let (fused, fused_batches) = execute_sql(
            Arc::clone(&fixture.warehouse),
            tenant,
            batch.schema(),
            files.clone(),
            sql,
            true,
        )
        .await;

        let expected = collect_i64_column(&baseline_batches);
        let got = collect_i64_column(&fused_batches);
        assert_eq!(got, expected, "null-order mismatch for SQL: {sql}");

        let gathered = sum_plan_count_metric(fused.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC);
        assert!(
            gathered > 0 && gathered <= 3,
            "null-order query `{sql}` must report 0 < {TOPK_PAYLOAD_ROWS_GATHERED_METRIC} <= 3, got {gathered}"
        );
    }
}

/// Real-file seam proof for Acceptance 3.6 and REQ-011 (unordered grouped
/// LIMIT completion):
///
/// Gives each of two pilot groups (`"g1"`, `"g2"`) 1 row in an early file/span
/// and 2 rows in a later file/span, executes `SELECT key, COUNT(*) FROM t
/// GROUP BY key LIMIT 1` (multi-file) and `SELECT key, COUNT(*) FROM t WHERE
/// keep = true GROUP BY key LIMIT 1` (single-file multi-span), and requires
/// EITHER `("g1", 3)` OR `("g2", 3)` (never count 1) plus
/// `unordered_limit_locked_groups >= 1` folded into `QueryProfile`.
///
/// # Panics
///
/// Panics if the chosen group count is incomplete (e.g. 1 instead of 3) or if
/// `unordered_limit_locked_groups` is missing or not folded.
#[tokio::test]
async fn unordered_grouped_limit_completes_locked_group_across_spans_and_files() {
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();

    // Case A: Two persisted files, exact unfiltered grouped LIMIT SQL.
    let early_batch = build_ordered_batch(&[
        (Some("g1"), Some(1), 1, true),
        (Some("g2"), Some(1), 2, true),
    ]);
    let late_batch = build_ordered_batch(&[
        (Some("g1"), Some(2), 3, true),
        (Some("g1"), Some(3), 4, true),
        (Some("g2"), Some(2), 5, true),
        (Some("g2"), Some(3), 6, true),
    ]);
    let early_path = "tenant/unordered_limit_early.vortex";
    let late_path = "tenant/unordered_limit_late.vortex";
    let early_bytes =
        write_and_store_vortex_part(&fixture, tenant, early_path, &early_batch, &[]).await;
    let late_bytes =
        write_and_store_vortex_part(&fixture, tenant, late_path, &late_batch, &[]).await;

    let sql_files = "SELECT key, COUNT(*) FROM t GROUP BY key LIMIT 1";
    let (fused_files, file_batches) = execute_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        early_batch.schema(),
        vec![
            (early_path.to_owned(), early_bytes.len()),
            (late_path.to_owned(), late_bytes.len()),
        ],
        sql_files,
        true,
    )
    .await;

    let file_groups = collect_group_counts(&file_batches);
    assert_eq!(
        file_groups.len(),
        1,
        "GROUP BY key LIMIT 1 must return exactly one group, got {file_groups:?}"
    );
    let (ref chosen_key, chosen_count) = file_groups[0];
    assert!(
        (chosen_key == "g1" || chosen_key == "g2") && chosen_count == 3,
        "unordered grouped LIMIT must complete the chosen group across files to (\"g1\", 3) or (\"g2\", 3) — never count 1; got {file_groups:?}"
    );

    let locked_files =
        sum_plan_count_metric(fused_files.as_ref(), UNORDERED_LIMIT_LOCKED_GROUPS_METRIC);
    assert!(
        locked_files >= 1,
        "unordered grouped LIMIT must report {UNORDERED_LIMIT_LOCKED_GROUPS_METRIC} >= 1, got {locked_files}"
    );

    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        let profile = QueryProfile::new();
        profile.fold_root(fused_files.as_ref());
        drop(profile);
    });
    let counters = recorder.snapshot().counters;
    assert_eq!(
        sum_recorder_profile_metric(&counters, UNORDERED_LIMIT_LOCKED_GROUPS_METRIC),
        locked_files,
        "QueryProfile must fold {UNORDERED_LIMIT_LOCKED_GROUPS_METRIC} faithfully: {counters:?}"
    );

    // Case B: Single persisted file spanning two real 8,192-row granules.
    let mut span_rows: Vec<(Option<&str>, Option<i64>, i64, bool)> = Vec::with_capacity(8_196);
    span_rows.push((Some("g1"), Some(1), 1, true));
    span_rows.push((Some("g2"), Some(1), 2, true));
    for i in 0..8_190_i64 {
        span_rows.push((Some("g_skip"), Some(i), 1_000 + i, false));
    }
    assert_eq!(span_rows.len(), 8_192);
    span_rows.push((Some("g1"), Some(2), 3, true));
    span_rows.push((Some("g1"), Some(3), 4, true));
    span_rows.push((Some("g2"), Some(2), 5, true));
    span_rows.push((Some("g2"), Some(3), 6, true));

    let span_batch = build_ordered_batch(&span_rows);
    let span_path = "tenant/unordered_limit_multi_span.vortex";
    let span_bytes =
        write_and_store_vortex_part(&fixture, tenant, span_path, &span_batch, &[]).await;

    let sql_spans = "SELECT key, COUNT(*) FROM t WHERE keep = true GROUP BY key LIMIT 1";
    let (fused_spans, span_batches) = execute_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        span_batch.schema(),
        vec![(span_path.to_owned(), span_bytes.len())],
        sql_spans,
        true,
    )
    .await;

    let span_groups = collect_group_counts(&span_batches);
    assert_eq!(
        span_groups.len(),
        1,
        "multi-span GROUP BY key LIMIT 1 must return exactly one group, got {span_groups:?}"
    );
    let (ref span_key, span_count) = span_groups[0];
    assert!(
        (span_key == "g1" || span_key == "g2") && span_count == 3,
        "multi-span unordered grouped LIMIT must complete chosen group to count 3, got {span_groups:?}"
    );

    let locked_spans =
        sum_plan_count_metric(fused_spans.as_ref(), UNORDERED_LIMIT_LOCKED_GROUPS_METRIC);
    assert!(
        locked_spans >= 1,
        "multi-span unordered grouped LIMIT must report {UNORDERED_LIMIT_LOCKED_GROUPS_METRIC} >= 1, got {locked_spans}"
    );
}
