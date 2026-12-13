use std::collections::HashMap;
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
use datafusion::datasource::{TableProvider, TableType};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::physical_plan::metrics::MetricValue;
use datafusion::physical_plan::{ExecutionPlan, collect, displayable};
use datafusion::prelude::{Expr, SessionConfig, SessionContext};
use object_store::ObjectStoreExt as _;
use object_store::path::Path as ObjectPath;
use tokio::sync::{Barrier, Notify};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::QueryClass;

use super::*;
use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::oracle::bindings::{OracleExecutionGrant, bind_test_session};
use crate::oracle::exec::{HotFileSource, HotObjects, hot_file_scan};
use crate::oracle::fused::fuse_vortex_plans;
use crate::oracle::fused::test_support::ControlledObjectStore;
use crate::oracle::vortex_engine::planner::fuse_vortex_plans as fuse_vortex_engine_plans;
use crate::oracle::vortex_scan::{bind_plan_attempt_context, vortex_source_with_options};
use crate::resources::{OracleResources, OracleSessionShape};
use crate::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};
use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

struct ParityFixture {
    _dir: tempfile::TempDir,
    warehouse: Arc<BifrostIcebergStorage>,
}

impl ParityFixture {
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
}

#[derive(Debug)]
struct MultiFileTable {
    schema: SchemaRef,
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    files: Vec<(String, usize)>,
    max_partitions: Option<usize>,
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
    writer.write(&batch).expect("write");
    let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish");
    let bytes = Bytes::from(raw_bytes);
    let size = bytes.len();
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel_path), bytes.into())
        .await
        .expect("put");
    (rel_path.to_owned(), size)
}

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

fn extract_str(arr: &dyn Array, row: usize) -> String {
    if let Some(a) = arr.as_any().downcast_ref::<StringArray>() {
        return a.value(row).to_owned();
    }
    if let Some(a) = arr.as_any().downcast_ref::<StringViewArray>() {
        return a.value(row).to_owned();
    }
    panic!("expected Utf8/Utf8View, got {:?}", arr.data_type());
}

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
    ctx.register_table(
        "t",
        Arc::new(MultiFileTable {
            schema: parity_schema(),
            warehouse: Arc::clone(&fixture.warehouse),
            tenant,
            files: vec![file],
            max_partitions: None,
        }),
    )
    .expect("register");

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
        let plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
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

    // Profitable multi-varlen shape MUST plan through `FusedTwoPassTopKExec`.
    let profitable_sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
                          FROM t \
                          GROUP BY user_id, url, phrase \
                          ORDER BY c DESC, user_id ASC \
                          LIMIT 2";
    let plan = ctx
        .sql(profitable_sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    let display = format!("{}", displayable(fused.as_ref()).indent(true));
    assert!(
        display.contains("FusedTwoPassTopKExec"),
        "profitable (Int64, Utf8, Utf8) shape must admit FusedTwoPassTopKExec, got:\n{display}"
    );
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
            &fixture,
            tenant,
            &format!("tenant/class_bc_{f_idx}.vortex"),
            1_700_000_000_000_000 + f_idx * 1_000_000,
            &borrowed,
        )
        .await;
        files.push(file);
    }

    let sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
               FROM t \
               GROUP BY user_id, url, phrase \
               ORDER BY c DESC, user_id ASC \
               LIMIT 3";

    let mut baseline_rows = None;
    for width in [1_usize, 2, 4] {
        let ctx = SessionContext::new();
        ctx.register_table(
            "t",
            Arc::new(MultiFileTable {
                schema: parity_schema(),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files: files.clone(),
                max_partitions: Some(width),
            }),
        )
        .expect("register");
        let plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(plan);

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
        bind_plan_attempt_context(
            fused.as_ref(),
            Some(grant.cancellation.clone()),
            Some(Arc::clone(&pool)),
        );
        let task_ctx = bind_test_session(
            SessionConfig::new().with_target_partitions(width),
            Arc::clone(&pool),
            grant,
        );
        let batches = collect(Arc::clone(&fused), task_ctx)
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
        if let Some(ref prev) = baseline_rows {
            assert_eq!(&rows, prev, "output must be width-invariant at W={width}");
        } else {
            baseline_rows = Some(rows);
        }

        // Class C hot-path work-counter proofs.
        assert_eq!(
            plan_metric_sum(fused.as_ref(), TWO_PASS_PASS1_PROJECTED_COLS_METRIC),
            1,
            "Pass 1 must project ONLY the single scalar column"
        );
        assert!(
            plan_metric_sum(fused.as_ref(), TWO_PASS_PASS1_PREPARED_TILES_METRIC) > 0,
            "Pass 1 must consume PreparedPrimitive tiles on Int64 scalar key"
        );
        assert_eq!(
            plan_metric_sum(fused.as_ref(), TWO_PASS_PASS1_ARROW_FALLBACKS_METRIC),
            0,
            "Pass 1 must have zero Arrow fallbacks on prepared Int64 column"
        );
        let rejected_before_decode =
            plan_metric_sum(fused.as_ref(), TWO_PASS_PASS2_REJECTED_BEFORE_DECODE_METRIC);
        let decoded_composite =
            plan_metric_sum(fused.as_ref(), TWO_PASS_PASS2_DECODED_COMPOSITE_ROWS_METRIC);
        assert!(
            rejected_before_decode > 8_000,
            "Pass 2 must reject >8000 singleton rows before string decode, got {rejected_before_decode}"
        );
        assert!(
            decoded_composite < 64 && decoded_composite + rejected_before_decode == total_rows,
            "Pass 2 must decode ONLY surviving composite rows via Vortex take (decoded={decoded_composite}, rejected={rejected_before_decode}, total={total_rows})"
        );
        assert!(plan_metric_sum(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC) > 0);
        assert!(plan_metric_sum(fused.as_ref(), TWO_PASS_ELIMINATED_ROWS_METRIC) > 0);

        if width == 4 {
            let peak_overlap =
                plan_metric_sum(fused.as_ref(), TWO_PASS_PEAK_CONCURRENT_WORKERS_METRIC);
            assert!(
                peak_overlap >= 2,
                "W=4 on multi_thread runtime across 4 files must overlap >= 2 concurrent workers, got {peak_overlap}"
            );
        }
        assert_eq!(pool.reserved(), 0, "pool must settle to 0 after completion");
    }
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
    let mut files = Vec::new();
    for f_idx in 0..2_i64 {
        let file = write_parity_file(
            &fixture,
            tenant,
            &format!("tenant/class_d_abort_{f_idx}.vortex"),
            1_700_000_000_000_000 + f_idx * 1_000,
            &[(Some(f_idx), "u", "p")],
        )
        .await;
        files.push(file);
    }

    let ctx = SessionContext::new();
    ctx.register_table(
        "t",
        Arc::new(MultiFileTable {
            schema: parity_schema(),
            warehouse: Arc::clone(&fixture.warehouse),
            tenant,
            files,
            max_partitions: Some(2),
        }),
    )
    .expect("register");
    let plan = ctx
        .sql("SELECT user_id, url, phrase, COUNT(*) AS c FROM t GROUP BY user_id, url, phrase ORDER BY c DESC, user_id ASC LIMIT 1")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    let two_pass = fused
        .downcast_ref::<FusedTwoPassTopKExec>()
        .expect("FusedTwoPassTopKExec");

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

    // Second sub-test: in-flight `CancellationToken` cancellation while BOTH
    // workers hold live 4 KiB reservations behind a synchronized barrier.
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

/// Class D (Phase-specific Pass-1 and Pass-2 tight-pool OOM):
/// proves that a 64 B pool fails specifically in Pass 1 (`admitted_keys == 0`)
/// while a 4 KiB pool completes Pass 1 (`admitted_keys > 0`) and fails
/// specifically in Pass 2 after live allocations occur, settling
/// `pool.reserved() == 0` in both cases.
#[tokio::test]
async fn class_d_pass1_and_pass2_oom_and_cancellation_release_all_bytes() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    // 1 repeated user (uid=1) fanning out into 200 distinct composite strings
    // so Pass 1 is tiny (1 key) while Pass 2 exceeds a 4 KiB pool.
    let mut rows: Vec<(Option<i64>, String, String)> = Vec::with_capacity(201);
    for i in 0..200_i64 {
        rows.push((
            Some(1),
            format!("https://pass2-oom.example/url_{i:04}"),
            format!("pass2_oom_phrase_{i:04}"),
        ));
    }
    let borrowed: Vec<(Option<i64>, &str, &str)> = rows
        .iter()
        .map(|(u, url, p)| (*u, url.as_str(), p.as_str()))
        .collect();
    let file = write_parity_file(
        &fixture,
        tenant,
        "tenant/class_d_p2.vortex",
        1_700_000_000_000_000,
        &borrowed,
    )
    .await;

    let ctx = SessionContext::new();
    ctx.register_table(
        "t",
        Arc::new(MultiFileTable {
            schema: parity_schema(),
            warehouse: Arc::clone(&fixture.warehouse),
            tenant,
            files: vec![file],
            max_partitions: Some(1),
        }),
    )
    .expect("register");
    let sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
               FROM t \
               GROUP BY user_id, url, phrase \
               ORDER BY c DESC, user_id ASC \
               LIMIT 5";
    let plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused_p1 = fuse_vortex_plans(Arc::clone(&plan));
    let fused_p2 = fuse_vortex_plans(plan);

    // 1. Tight Pass-1 pool (64 B): fails in Pass 1 BEFORE admission completes.
    let p1_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
    let p1_grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
    bind_plan_attempt_context(
        fused_p1.as_ref(),
        Some(p1_grant.cancellation.clone()),
        Some(Arc::clone(&p1_pool)),
    );
    let p1_ctx = bind_test_session(
        SessionConfig::new().with_target_partitions(1),
        Arc::clone(&p1_pool),
        p1_grant,
    );
    let p1_res = collect(Arc::clone(&fused_p1), p1_ctx).await;
    assert!(matches!(
        p1_res,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(
        plan_metric_sum(fused_p1.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC),
        0,
        "64 B pool must fail inside Pass 1 before recording admitted keys"
    );
    assert_eq!(p1_pool.reserved(), 0);

    // 2. Tight Pass-2 pool (60 KiB): Pass 1 (19,456 B `PrimitiveTileScratch<i64>`
    //    + 32 KiB adaptive scatter block + 1-key table, then scratch drops before
    //    Pass 2) completes (`admitted_keys > 0`), Pass 2 OOMs after live
    //    allocations and settles to 0.
    let p2_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(60 * 1024));
    let p2_grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
    bind_plan_attempt_context(
        fused_p2.as_ref(),
        Some(p2_grant.cancellation.clone()),
        Some(Arc::clone(&p2_pool)),
    );
    let p2_ctx = bind_test_session(
        SessionConfig::new().with_target_partitions(1),
        Arc::clone(&p2_pool),
        p2_grant,
    );
    let p2_res = collect(Arc::clone(&fused_p2), p2_ctx).await;
    assert!(matches!(
        p2_res,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert!(
        plan_metric_sum(fused_p2.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC) > 0,
        "60 KiB pool must complete Pass 1 (`admitted_keys > 0`) and fail inside Pass 2"
    );
    assert_eq!(p2_pool.reserved(), 0);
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
    ctx.register_table(
        "t",
        Arc::new(MultiFileTable {
            schema: parity_schema(),
            warehouse: Arc::clone(&fixture.warehouse),
            tenant,
            files: vec![file],
            max_partitions: Some(1),
        }),
    )
    .expect("register");
    let plan = ctx
        .sql("SELECT user_id, url, phrase, COUNT(*) AS c FROM t GROUP BY user_id, url, phrase ORDER BY c DESC, user_id ASC LIMIT 1")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    let two_pass = fused
        .downcast_ref::<FusedTwoPassTopKExec>()
        .expect("FusedTwoPassTopKExec");

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
    let admission = CompactAdmitSet::I64(
        FlatU64AdmitSet::try_from_keys(
            vec![42_i64.cast_unsigned()],
            false,
            3,
            FusedReservation::new("arrow_test_admit", &pool),
            None,
        )
        .expect("admit"),
    );

    let metrics = ExecutionPlanMetricsSet::new();
    let diag = TwoPassDiagCounters {
        admitted_keys: MetricBuilder::new(&metrics).counter(TWO_PASS_ADMITTED_KEYS_METRIC, 0),
        eliminated_rows: MetricBuilder::new(&metrics).counter(TWO_PASS_ELIMINATED_ROWS_METRIC, 0),
        pass1_projected_columns: MetricBuilder::new(&metrics)
            .counter(TWO_PASS_PASS1_PROJECTED_COLS_METRIC, 0),
        pass1_prepared_tiles: MetricBuilder::new(&metrics)
            .counter(TWO_PASS_PASS1_PREPARED_TILES_METRIC, 0),
        pass1_arrow_fallbacks: MetricBuilder::new(&metrics)
            .counter(TWO_PASS_PASS1_ARROW_FALLBACKS_METRIC, 0),
        pass2_rejected_before_decode: MetricBuilder::new(&metrics)
            .counter(TWO_PASS_PASS2_REJECTED_BEFORE_DECODE_METRIC, 0),
        pass2_decoded_composite_rows: MetricBuilder::new(&metrics)
            .counter(TWO_PASS_PASS2_DECODED_COMPOSITE_ROWS_METRIC, 0),
        generic_decode_spans: MetricBuilder::new(&metrics).counter(GENERIC_DECODE_SPANS_METRIC, 0),
        full_string_fallback_rows: MetricBuilder::new(&metrics)
            .counter(FULL_STRING_FALLBACK_ROWS_METRIC, 0),
        peak_concurrent_workers_metric: MetricBuilder::new(&metrics)
            .counter(TWO_PASS_PEAK_CONCURRENT_WORKERS_METRIC, 0),
        in_flight_workers: Arc::new(AtomicUsize::new(0)),
        peak_concurrent_workers: Arc::new(AtomicUsize::new(0)),
    };

    // Build a 5-row Arrow batch matching `two_pass.spec.raw_schema` with 2
    // admitted rows (uid=42) and 3 rejected rows (uid=1,2,3).
    let raw_cols: Vec<ArrayRef> = two_pass
        .spec
        .raw_schema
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
    let rb = RecordBatch::try_new(Arc::clone(&two_pass.spec.raw_schema), raw_cols)
        .expect("build arrow batch");

    let mut shards =
        Pass2WorkerShards::try_new(&two_pass.spec.group_scan_cols, 1, &pool).expect("shards");
    let mut aux_reservation = FusedReservation::new("arrow_test_aux", &pool);
    let mut scratch = ScalarTileScratch::default();
    let mut admitted_rows = Vec::new();
    let mut exec_ctx = two_pass
        .spec
        .vortex_source
        .vortex_session()
        .create_execution_ctx();
    let mut bctx = Pass2BatchCtx {
        spec: &two_pass.spec,
        admission: &admission,
        shards: &mut shards,
        aux_reservation: &mut aux_reservation,
        scratch: &mut scratch,
        admitted_rows: &mut admitted_rows,
        ctx: &mut exec_ctx,
        cancel: None,
        diag: Some(&diag),
    };
    consume_pass2_scan_batch(VortexScanBatch::Arrow(rb), &mut bctx).expect("consume arrow");

    assert_eq!(diag.pass2_decoded_composite_rows.value(), 5);
    assert_eq!(diag.pass2_rejected_before_decode.value(), 0);
    assert_eq!(diag.generic_decode_spans.value(), 1);
    assert_eq!(diag.full_string_fallback_rows.value(), 2);
    assert_eq!(shards.shards[0].len(), 1);
    assert_eq!(shards.shards[0].counts[0], 2);

    // Also verify Pass-1 Arrow fallback increments `generic_decode_spans`.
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
        &pool,
    )
    .expect("init pass1");
    let mut p1_scratch = ScalarTileScratch::default();
    let mut p1_scratch_res = FusedReservation::new("p1_arrow_fallback_test", &pool);
    let mut p1_span_ctx = Pass1SpanCtx {
        state: &mut p1_state,
        scratch: &mut p1_scratch,
        scratch_res: &mut p1_scratch_res,
        ctx: &mut exec_ctx,
        cancel: None,
        diag: Some(&diag),
    };
    consume_pass1_scan_batch(VortexScanBatch::Arrow(p1_rb), &mut p1_span_ctx)
        .expect("consume pass1 arrow");
    assert_eq!(diag.pass1_arrow_fallbacks.value(), 1);
    assert_eq!(diag.generic_decode_spans.value(), 2);
    drop(p1_scratch);
    drop(p1_scratch_res);
    drop(p1_state);
    drop(admitted_rows);
    drop(scratch);
    drop(aux_reservation);
    drop(shards);
    drop(admission);
    assert_eq!(pool.reserved(), 0);
}

/// Executes Q14, Q16, Q40 (`LIMIT 10 OFFSET 100`), and Q41 (`LIMIT 10 OFFSET 10000`)
/// fallback plans through `VortexAggregateExec` on real persisted Vortex data
/// and asserts exact rows, counts, and ordering against an independent oracle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q14_q16_q40_q41_fallback_plans_execute_with_exact_oracle_parity_and_real_offsets() {
    let fixture = ParityFixture::new();
    let tenant = DataTenantId::new_v7();
    let schema = parity_schema();

    // Build 10,030 distinct (width, height) pairs (so LIMIT 10 OFFSET 10000
    // returns 10 real rows!), with varied counts so ordering is exercised.
    let mut ts = Vec::new();
    let mut engine_ids = Vec::new();
    let mut widths = Vec::new();
    let mut heights = Vec::new();
    let mut event_dates = Vec::new();
    let mut user_ids = Vec::new();
    let mut urls = Vec::new();
    let mut phrases = Vec::new();

    let mut q14_oracle: HashMap<(i16, String), i64> = HashMap::new();
    let mut q16_oracle: HashMap<(i64, String), i64> = HashMap::new();
    let mut q40_oracle: HashMap<(i64, i32), i64> = HashMap::new();
    let mut q41_oracle: HashMap<(i16, i16), i64> = HashMap::new();

    let mut row_ts = 1_700_000_000_000_000_i64;
    for g in 0..10_030_usize {
        let w = i16::try_from(g / 100).expect("width fits i16");
        let h = i16::try_from(g % 100).expect("height fits i16");
        // Top 50 groups get higher counts; rest get 1 or 2 for varied tie ranks.
        let copies = if g < 20 {
            4
        } else if g < 60 {
            3
        } else if g < 200 {
            2
        } else {
            1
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

            *q14_oracle.entry((eng, phrase.clone())).or_default() += 1;
            *q16_oracle.entry((uid, phrase.clone())).or_default() += 1;
            *q40_oracle.entry((uid, edate)).or_default() += 1;
            *q41_oracle.entry((w, h)).or_default() += 1;
        }
    }

    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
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

    let rel_path = "tenant/q14_q16_q40_q41_fallback.vortex";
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
    writer.write(&batch).expect("write");
    let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish");
    let bytes = Bytes::from(raw_bytes);
    let size = bytes.len();
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel_path), bytes.into())
        .await
        .expect("put");

    let ctx = SessionContext::new();
    ctx.register_table(
        "t",
        Arc::new(MultiFileTable {
            schema,
            warehouse: Arc::clone(&fixture.warehouse),
            tenant,
            files: vec![(rel_path.to_owned(), size)],
            max_partitions: Some(2),
        }),
    )
    .expect("register");

    let run_fallback = |sql: &'static str, label: &'static str| {
        let ctx = ctx.clone();
        async move {
            let plan = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = fuse_vortex_engine_plans(fuse_vortex_plans(plan));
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
            let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
            bind_plan_attempt_context(
                fused.as_ref(),
                Some(grant.cancellation.clone()),
                Some(Arc::clone(&pool)),
            );
            let task_ctx = bind_test_session(
                SessionConfig::new().with_target_partitions(2),
                Arc::clone(&pool),
                grant,
            );
            let batches = collect(fused, task_ctx).await.expect("execute fallback");
            assert_eq!(pool.reserved(), 0, "{label} must settle pool to 0");
            batches
        }
    };

    // Q14: (Int16, Utf8) LIMIT 10
    let q14_batches = run_fallback(
        "SELECT engine_id, phrase, COUNT(*) AS c FROM t GROUP BY engine_id, phrase ORDER BY c DESC, engine_id ASC, phrase ASC LIMIT 10",
        "Q14",
    )
    .await;
    let mut q14_expected: Vec<(i16, String, i64)> = q14_oracle
        .into_iter()
        .map(|((e, p), c)| (e, p, c))
        .collect();
    q14_expected.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
    q14_expected.truncate(10);
    let mut q14_actual = Vec::new();
    for b in &q14_batches {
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
            q14_actual.push((e.value(r), extract_str(b.column(1).as_ref(), r), c.value(r)));
        }
    }
    assert_eq!(q14_actual, q14_expected, "Q14 exact parity");

    // Q16: (Int64, Utf8) LIMIT 10
    let q16_batches = run_fallback(
        "SELECT user_id, phrase, COUNT(*) AS c FROM t GROUP BY user_id, phrase ORDER BY c DESC, user_id ASC, phrase ASC LIMIT 10",
        "Q16",
    )
    .await;
    let mut q16_expected: Vec<(i64, String, i64)> = q16_oracle
        .into_iter()
        .map(|((u, p), c)| (u, p, c))
        .collect();
    q16_expected.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
    q16_expected.truncate(10);
    let mut q16_actual = Vec::new();
    for b in &q16_batches {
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
            q16_actual.push((u.value(r), extract_str(b.column(1).as_ref(), r), c.value(r)));
        }
    }
    assert_eq!(q16_actual, q16_expected, "Q16 exact parity");

    // Q40: (Int64, Date32) LIMIT 10 OFFSET 100
    let q40_batches = run_fallback(
        "SELECT user_id, event_date, COUNT(*) AS c FROM t GROUP BY user_id, event_date ORDER BY c DESC, user_id ASC, event_date ASC LIMIT 10 OFFSET 100",
        "Q40",
    )
    .await;
    let mut q40_expected: Vec<(i64, i32, i64)> = q40_oracle
        .into_iter()
        .map(|((u, d), c)| (u, d, c))
        .collect();
    q40_expected.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
    let q40_expected: Vec<_> = q40_expected.into_iter().skip(100).take(10).collect();
    assert_eq!(q40_expected.len(), 10);
    let mut q40_actual = Vec::new();
    for b in &q40_batches {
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
            q40_actual.push((u.value(r), d.value(r), c.value(r)));
        }
    }
    assert_eq!(
        q40_actual, q40_expected,
        "Q40 LIMIT 10 OFFSET 100 exact parity"
    );

    // Q41: (Int16, Int16) LIMIT 10 OFFSET 10000
    let q41_batches = run_fallback(
        "SELECT width, height, COUNT(*) AS c FROM t GROUP BY width, height ORDER BY c DESC, width ASC, height ASC LIMIT 10 OFFSET 10000",
        "Q41",
    )
    .await;
    let mut q41_expected: Vec<(i16, i16, i64)> = q41_oracle
        .into_iter()
        .map(|((w, h), c)| (w, h, c))
        .collect();
    q41_expected.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
    let q41_expected: Vec<_> = q41_expected.into_iter().skip(10_000).take(10).collect();
    assert_eq!(q41_expected.len(), 10);
    let mut q41_actual = Vec::new();
    for b in &q41_batches {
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
            q41_actual.push((w.value(r), h.value(r), c.value(r)));
        }
    }
    assert_eq!(
        q41_actual, q41_expected,
        "Q41 LIMIT 10 OFFSET 10000 exact parity"
    );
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

    // Write 4 separate persisted Vortex files so `W = 4` genuinely spawns
    // 4 concurrent scan workers across 4 seed morsels.
    let mut files = Vec::new();
    let a_per_file = [3_i64, 3, 2, 2]; // total 10 distinct composite keys for scalar 100
    let bc_per_file = [2_usize, 2, 1, 1]; // total 6 identical composite keys each for 200 & 300
    let mut a_id = 0_i64;
    for f_idx in 0..4_usize {
        let mut rows: Vec<(Option<i64>, String, String)> = Vec::new();
        for _ in 0..a_per_file[f_idx] {
            rows.push((
                Some(100),
                format!("https://split.example/u{a_id}"),
                format!("split_p{a_id}"),
            ));
            a_id += 1;
        }
        for _ in 0..bc_per_file[f_idx] {
            rows.push((
                Some(200),
                "https://win-b.example/b".to_owned(),
                "win_b".to_owned(),
            ));
        }
        for _ in 0..bc_per_file[f_idx] {
            rows.push((
                Some(300),
                "https://win-c.example/c".to_owned(),
                "win_c".to_owned(),
            ));
        }
        // 200 losing singleton scalar keys per file.
        let f_i64 = i64::try_from(f_idx).expect("file idx fits i64");
        for s in 0..200_i64 {
            let uid = 10_000 + f_i64 * 10_000 + s;
            rows.push((
                Some(uid),
                format!("https://single.example/{uid}"),
                format!("single_{uid}"),
            ));
        }
        let borrowed: Vec<(Option<i64>, &str, &str)> = rows
            .iter()
            .map(|(u, url, p)| (*u, url.as_str(), p.as_str()))
            .collect();
        let file = write_parity_file(
            &fixture,
            tenant,
            &format!("tenant/thresh_10_6_6_{f_idx}.vortex"),
            1_700_000_000_000_000 + f_i64 * 100_000,
            &borrowed,
        )
        .await;
        files.push(file);
    }

    let sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
               FROM t \
               GROUP BY user_id, url, phrase \
               ORDER BY c DESC, user_id ASC \
               LIMIT 2";
    for width in [1_usize, 2, 4] {
        let ctx = SessionContext::new();
        ctx.register_table(
            "t",
            Arc::new(MultiFileTable {
                schema: parity_schema(),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files: files.clone(),
                max_partitions: Some(width),
            }),
        )
        .expect("register");
        let plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(plan);
        assert!(
            fused.downcast_ref::<FusedTwoPassTopKExec>().is_some(),
            "must plan through FusedTwoPassTopKExec"
        );
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
        bind_plan_attempt_context(
            fused.as_ref(),
            Some(grant.cancellation.clone()),
            Some(Arc::clone(&pool)),
        );
        let task_ctx = bind_test_session(
            SessionConfig::new().with_target_partitions(width),
            Arc::clone(&pool),
            grant,
        );
        let batches = collect(fused, task_ctx).await.expect("execute");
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
