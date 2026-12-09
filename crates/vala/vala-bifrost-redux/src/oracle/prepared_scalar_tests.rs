//! Real-file seam and work-diagnostic tests for Journey 3.2 (prepared scalar
//! SQL execution and REQ-011 work-count instrumentation).
//!
//! These tests exercise the real production Vortex writer
//! (`BifrostVortexWriter`), the unified `ImmutableFileCache` +
//! `pin_charged_unwrapped_segment` reader path (`vortex_source_with_options`),
//! `fuse_vortex_plans`, and `QueryProfile` metric folding.

use std::sync::Arc;

use arrow::array::{
    Array, Float64Array, Int8Array, Int64Array, RecordBatch, TimestampMicrosecondArray,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use bytes::Bytes;
use datafusion::catalog::Session;
use datafusion::datasource::TableProvider;
use datafusion::datasource::TableType;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::physical_plan::metrics::MetricValue;
use datafusion::physical_plan::{ExecutionPlan, collect};
use datafusion::prelude::{Expr, SessionConfig, SessionContext};
use object_store::ObjectStoreExt as _;
use object_store::path::Path as ObjectPath;
use vortex::array::ArrayRef as VortexArrayRef;
use vortex::array::serde::SerializedArray;
use vortex::buffer::ByteBuffer;
use vortex::error::VortexResult;
use vortex::file::OpenOptionsSessionExt as _;
use vortex::layout::LayoutRef;
use vortex::layout::layouts::flat::{Flat, unwrap_flat_segment};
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
use crate::storage::file_cache::{ObjectIdentity, UnwrappedSegmentKey};
use crate::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};
use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

/// Pinned work-diagnostic counter name for `<=1,024`-value prepared tiles
/// consumed by `oracle/fused/` scalar execution.
pub(crate) const PREPARED_TILES_CONSUMED_METRIC: &str = "prepared_tiles_consumed";

/// Pinned work-diagnostic counter name for fallback/generic decoded spans on
/// unsupported encodings or old editions.
pub(crate) const GENERIC_DECODE_SPANS_METRIC: &str = "generic_decode_spans";

/// Process-launch environment variable that opts into Oracle query work
/// diagnostics capture. An ordinary `metrics` recorder alone must leave work
/// capture off.
pub(crate) const WORK_DIAGNOSTICS_ENV: &str = "WYRD_ORACLE_WORK_DIAGNOSTICS";

/// Local warehouse fixture pairing an `OracleResources` governor, a local
/// `BifrostStorage` with `ImmutableFileCache`, and a `BifrostIcebergStorage`.
struct RealFileFixture {
    /// Temp directory backing the local object store.
    _dir: tempfile::TempDir,
    /// Shared Oracle memory governor used to inspect live cache reservations.
    oracle: OracleResources,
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
            oracle,
            warehouse,
        }
    }

    /// Returns the live governed bytes currently reserved in `OracleResources`.
    ///
    /// # Panics
    ///
    /// Panics if the resource snapshot lock is poisoned.
    fn oracle_memory_used_bytes(&self) -> usize {
        self.oracle
            .snapshot()
            .expect("oracle resource snapshot")
            .oracle_memory_used_bytes
    }
}

/// Thin `TableProvider` serving one real Vortex file through the production
/// `vortex_source_with_options` + `hot_file_scan` seam.
#[derive(Debug)]
struct RealHotVortexTable {
    /// Table Arrow schema.
    schema: SchemaRef,
    /// Production warehouse owning the object store and `ImmutableFileCache`.
    warehouse: Arc<BifrostIcebergStorage>,
    /// Owning tenant identity for cache keying and seal validation.
    tenant: DataTenantId,
    /// Object path inside the warehouse store.
    location: String,
    /// Persisted object size in bytes.
    size_bytes: usize,
    /// Whether cache misses admit unwrapped segments into `ImmutableFileCache`.
    cache_writes: bool,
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
            self.cache_writes,
            None,
        );
        let plan = hot_file_scan(
            source,
            vec![HotFileSource {
                location: self.location.clone(),
                size_bytes: self.size_bytes,
                row_count: None,
                event_time: EventTimeStatistics::Unusable(EventTimeBoundsDefect::Missing),
            }],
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

/// Collects persisted data `Flat` leaf arrays and their optional Zstd-wrapper
/// uncompressed lengths from a Vortex column layout, skipping `Zoned` stats.
///
/// # Errors
///
/// Returns a `VortexError` when layout traversal, segment decoding, or Zstd
/// unwrapping fails.
async fn collect_persisted_flat_leaves(
    file: &vortex::file::VortexFile,
    layout: &LayoutRef,
) -> VortexResult<Vec<(VortexArrayRef, usize, Option<u64>)>> {
    /// Recursively collects data `Flat` nodes while skipping `Zoned` stats.
    fn collect_data_flats(layout: &LayoutRef, flats: &mut Vec<LayoutRef>) -> VortexResult<()> {
        if layout.is::<Flat>() {
            flats.push(layout.clone());
            return Ok(());
        }
        let children = layout.children()?;
        if layout.is::<Zoned>() {
            if let Some(data_child) = children.first() {
                collect_data_flats(data_child, flats)?;
            }
            return Ok(());
        }
        for child in children {
            collect_data_flats(&child, flats)?;
        }
        Ok(())
    }

    let mut flats = Vec::new();
    collect_data_flats(layout, &mut flats)?;
    let mut out = Vec::with_capacity(flats.len());
    for node in flats {
        let flat = node.as_::<Flat>();
        let raw_segment = file.segment_source().request(flat.segment_id()).await?;
        let disk_len = raw_segment.len();
        let zstd_len = flat.zstd_uncompressed_len();
        let layer1_segment = if let Some(raw_len) = zstd_len {
            unwrap_flat_segment(raw_segment, raw_len, file.session())?
        } else {
            raw_segment
        };
        let parts = if let Some(array_tree) = flat.array_tree().cloned() {
            SerializedArray::from_flatbuffer_and_segment(array_tree, layer1_segment)?
        } else {
            SerializedArray::try_from(layer1_segment)?
        };
        let array = parts.decode(
            flat.dtype(),
            usize::try_from(flat.row_count()).expect("row count fits usize"),
            flat.array_ctx(),
            file.session(),
        )?;
        out.push((array, disk_len, zstd_len));
    }
    Ok(out)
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

/// Builds a deterministic 30,720-row (30 x 1,024 FastLanes tiles) batch with a
/// low-entropy nullable `Int8` column (`val`) that skips Pco, compresses with
/// Layer-1 FastLanes BitPacking under `WYRD_2026_12_0` two-layer compaction,
/// and wraps with the outer Zstd-3 wrapper.
///
/// Returns `(batch, expected_count, expected_sum, expected_avg, expected_min, expected_max)`.
fn build_eligible_scalar_batch() -> (RecordBatch, i64, i64, f64, i8, i8) {
    let n = 30_720_usize;
    let ts: Vec<i64> = (0..i64::try_from(n).expect("fits i64"))
        .map(|i| 1_700_000_000_000_000 + i)
        .collect();
    let mut count = 0_i64;
    let mut sum = 0_i64;
    let mut min_v = i8::MAX;
    let mut max_v = i8::MIN;
    let vals: Vec<Option<i8>> = (0..n)
        .map(|i| {
            if i % 1024 == 0 {
                None
            } else {
                let v = i8::try_from((i % 64) + 1).expect("fits i8");
                count += 1;
                sum += i64::from(v);
                min_v = min_v.min(v);
                max_v = max_v.max(v);
                Some(v)
            }
        })
        .collect();
    let avg = sum as f64 / count as f64;
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("val", DataType::Int8, true),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(Int8Array::from(vals)),
        ],
    )
    .expect("build eligible scalar batch");
    (batch, count, sum, avg, min_v, max_v)
}

/// Executes a SQL query against a registered `RealHotVortexTable`, fusing via
/// `fuse_vortex_plans` and returning `(fused_plan, batches)`.
async fn execute_fused_scalar_sql(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    location: &str,
    size_bytes: usize,
    sql: &str,
) -> (Arc<dyn ExecutionPlan>, Vec<RecordBatch>) {
    let ctx = SessionContext::new();
    let table = Arc::new(RealHotVortexTable {
        schema,
        warehouse,
        tenant,
        location: location.to_owned(),
        size_bytes,
        cache_writes: true,
    });
    ctx.register_table("t", table).expect("register real table");
    let df = ctx.sql(sql).await.expect("parse scalar SQL");
    let baseline_plan = df.create_physical_plan().await.expect("plan scalar SQL");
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
        .expect("execute fused scalar plan");
    (fused, batches)
}

/// Real-file seam proof for Acceptance 3.2 and REQ-011:
///
/// 1. Writes a real `WYRD_2026_12_0` two-layer compacted Vortex file via
///    `BifrostVortexWriter`.
/// 2. Asserts the persisted `val` column uses an eligible Layer-1 integer
///    encoding wrapped by the outer Zstd-3 wrapper.
/// 3. Reads through `ImmutableFileCache` + `pin_charged_unwrapped_segment`
///    and executes `COUNT/SUM/AVG/MIN/MAX` through `fuse_vortex_plans`.
/// 4. Asserts exact SQL results and retained `OracleResources` charge across
///    `ImmutableFileCache::clear()` while a borrowed unwrapped segment lives.
/// 5. Asserts `prepared_tiles_consumed > 0` and `generic_decode_spans == 0` on
///    the executed plan and folded `QueryProfile`.
///
/// # Panics
///
/// Panics if the written encoding/wrapper, SQL result, retained charge across
/// eviction, or work-diagnostic counts violate the Journey 3.2 contract.
#[tokio::test]
async fn prepared_scalar_real_file_consumes_prepared_tiles_and_retains_charge() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let (batch, expected_count, expected_sum, expected_avg, expected_min, expected_max) =
        build_eligible_scalar_batch();

    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        batch.schema_ref(),
        "prepared-scalar-eligible",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open two-layer BifrostVortexWriter");
    writer.write(&batch).expect("write eligible batch");
    let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish two-layer file");
    let file_bytes = Bytes::from(raw_bytes);

    // 1. Assert written edition/encoding on the persisted Vortex file.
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
    let val_leaves = collect_persisted_flat_leaves(&opened, &root_children[1])
        .await
        .expect("collect val flat leaves");
    assert!(
        !val_leaves.is_empty(),
        "persisted val column must have at least one flat leaf"
    );
    for (arr, _disk_len, zstd_len) in &val_leaves {
        assert!(
            zstd_len.is_some(),
            "two-layer new-edition fixture must carry an outer Zstd wrapper so Layer-1 unwrapped segments are admitted into ImmutableFileCache"
        );
        assert!(
            matches!(
                arr.encoding_id().as_ref(),
                "fastlanes.bitpacked"
                    | "fastlanes.bitpacked.v2"
                    | "fastlanes.for"
                    | "fastlanes.rle"
                    | "vortex.primitive"
                    | "vortex.constant"
            ),
            "expected eligible Layer-1 integer encoding, got {}",
            arr.encoding_id()
        );
    }

    // 2. Store object and run scalar aggregate through `fuse_vortex_plans`.
    let rel_path = "tenant/prepared_scalar_eligible.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel_path), file_bytes.clone().into())
        .await
        .expect("put eligible vortex object");

    let sql = "SELECT COUNT(val), SUM(val), AVG(val), MIN(val), MAX(val) FROM t";
    let (fused, batches) = execute_fused_scalar_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        batch.schema(),
        rel_path,
        file_bytes.len(),
        sql,
    )
    .await;

    // 3. Assert exact SQL output parity.
    assert_eq!(batches.len(), 1, "scalar aggregate emits one batch");
    let out = &batches[0];
    assert_eq!(out.num_rows(), 1);
    let cnt = out
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("COUNT is Int64")
        .value(0);
    let total = out
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("SUM(Int64) is Int64")
        .value(0);
    let avg = out
        .column(2)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("AVG is Float64")
        .value(0);
    let min_v = out
        .column(3)
        .as_any()
        .downcast_ref::<Int8Array>()
        .expect("MIN(Int8) is Int8")
        .value(0);
    let max_v = out
        .column(4)
        .as_any()
        .downcast_ref::<Int8Array>()
        .expect("MAX(Int8) is Int8")
        .value(0);
    assert_eq!(cnt, expected_count);
    assert_eq!(total, expected_sum);
    assert!(
        (avg - expected_avg).abs() < 1e-9,
        "avg={avg} expected={expected_avg}"
    );
    assert_eq!(min_v, expected_min);
    assert_eq!(max_v, expected_max);

    // 4. Assert retained charge while borrowed across ImmutableFileCache eviction.
    let file_cache = fixture
        .warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable file cache");
    let object = ObjectIdentity::from_path(rel_path, None);
    let admitted = opened
        .footer()
        .layout()
        .depth_first_traversal()
        .filter_map(Result::ok)
        .flat_map(|layout| layout.segment_ids())
        .find_map(|seg_id| {
            file_cache.get_unwrapped_segment(&UnwrappedSegmentKey {
                tenant_id: tenant,
                object,
                segment_id: *seg_id,
            })
        })
        .expect("scan must admit at least one unwrapped Layer-1 segment into ImmutableFileCache");
    let borrowed_charge = admitted.retained_bytes();
    assert!(
        borrowed_charge > 0,
        "admitted unwrapped segment must carry nonzero charge"
    );
    assert!(fixture.oracle_memory_used_bytes() >= borrowed_charge);

    file_cache.clear();
    assert_eq!(
        file_cache.unwrapped_segments_accounted_bytes().0,
        0,
        "cache clear must evict all resident table entries"
    );
    let mem_while_borrowed = fixture.oracle_memory_used_bytes();
    assert!(
        mem_while_borrowed >= borrowed_charge,
        "eviction must retain MetadataReservation ({borrowed_charge} B) while borrower lives (live={mem_while_borrowed} B)"
    );
    drop(admitted);
    let mem_after_drop = fixture.oracle_memory_used_bytes();
    assert_eq!(
        mem_while_borrowed.saturating_sub(mem_after_drop),
        borrowed_charge,
        "dropping the final borrower must release the exact retained segment charge"
    );

    // 5. Assert prepared tile consumption and zero generic decode on eligible input.
    let prepared_tiles = sum_plan_count_metric(fused.as_ref(), PREPARED_TILES_CONSUMED_METRIC);
    let generic_spans = sum_plan_count_metric(fused.as_ref(), GENERIC_DECODE_SPANS_METRIC);
    assert!(
        prepared_tiles > 0,
        "eligible new-edition scalar aggregate must report {PREPARED_TILES_CONSUMED_METRIC} > 0, got {prepared_tiles}"
    );
    assert_eq!(
        generic_spans, 0,
        "fully eligible new-edition scalar aggregate must report {GENERIC_DECODE_SPANS_METRIC} == 0, got {generic_spans}"
    );

    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        let profile = QueryProfile::new();
        profile.fold_root(fused.as_ref());
        drop(profile);
    });
    let counters = recorder.snapshot().counters;
    assert_eq!(
        sum_recorder_profile_metric(&counters, PREPARED_TILES_CONSUMED_METRIC),
        prepared_tiles,
        "QueryProfile must fold {PREPARED_TILES_CONSUMED_METRIC} faithfully: {counters:?}"
    );
}

/// Real-file seam proof for Acceptance 3.2 and REQ-011 fallback accounting:
///
/// Writes a real Vortex file with an intentionally unsupported encoding/type
/// (`Float64` written under the legacy `two_layer_compact: false` strategy),
/// executes `COUNT/SUM/AVG/MIN/MAX` through `fuse_vortex_plans` and un-fused
/// DataFusion, asserts exact DataFusion-equivalent SQL output, and asserts
/// `generic_decode_spans > 0`.
///
/// # Panics
///
/// Panics if SQL parity fails or `generic_decode_spans` is not recorded.
#[tokio::test]
async fn prepared_scalar_unsupported_input_uses_generic_decode() {
    let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let n = 4_096_usize;
    let ts: Vec<i64> = (0..i64::try_from(n).expect("fits i64"))
        .map(|i| 1_700_000_000_000_000 + i)
        .collect();
    let vals: Vec<Option<f64>> = (0..n)
        .map(|i| {
            if i % 8 == 0 {
                None
            } else {
                Some((i as f64) * 0.25 + 1.5)
            }
        })
        .collect();
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("val", DataType::Float64, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(Float64Array::from(vals)),
        ],
    )
    .expect("build unsupported Float64 batch");

    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        batch.schema_ref(),
        "prepared-scalar-unsupported",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: false,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open legacy BifrostVortexWriter");
    writer.write(&batch).expect("write unsupported batch");
    let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish legacy file");
    let file_bytes = Bytes::from(raw_bytes);

    let rel_path = "tenant/prepared_scalar_unsupported.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel_path), file_bytes.clone().into())
        .await
        .expect("put unsupported vortex object");

    let sql = "SELECT COUNT(val), SUM(val), AVG(val), MIN(val), MAX(val) FROM t";

    // Baseline un-fused DataFusion execution for exact parity.
    let baseline_ctx = SessionContext::new();
    baseline_ctx
        .register_table(
            "t",
            Arc::new(RealHotVortexTable {
                schema: Arc::clone(&schema),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                location: rel_path.to_owned(),
                size_bytes: file_bytes.len(),
                cache_writes: true,
            }),
        )
        .expect("register baseline table");
    let baseline_plan = baseline_ctx
        .sql(sql)
        .await
        .expect("parse baseline SQL")
        .create_physical_plan()
        .await
        .expect("plan baseline SQL");
    let baseline_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let baseline_grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
    bind_plan_attempt_context(
        baseline_plan.as_ref(),
        Some(baseline_grant.cancellation.clone()),
        Some(Arc::clone(&baseline_pool)),
    );
    let baseline_batches = collect(
        Arc::clone(&baseline_plan),
        bind_test_session(SessionConfig::new(), baseline_pool, baseline_grant),
    )
    .await
    .expect("execute baseline plan");

    // Fused execution on the same unsupported file.
    let (fused, fused_batches) = execute_fused_scalar_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        schema,
        rel_path,
        file_bytes.len(),
        sql,
    )
    .await;

    assert_eq!(fused_batches.len(), 1);
    assert_eq!(baseline_batches.len(), 1);
    assert_eq!(
        fused_batches[0].column(0).as_ref(),
        baseline_batches[0].column(0).as_ref(),
        "COUNT must match DataFusion baseline"
    );
    for col_idx in 1..5 {
        let got = fused_batches[0]
            .column(col_idx)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("Float64 aggregate column")
            .value(0);
        let expected = baseline_batches[0]
            .column(col_idx)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("Float64 baseline column")
            .value(0);
        assert!(
            (got - expected).abs() <= 1e-6 * expected.abs().max(1.0),
            "column {col_idx} mismatch: got={got} expected={expected}"
        );
    }

    let generic_spans = sum_plan_count_metric(fused.as_ref(), GENERIC_DECODE_SPANS_METRIC);
    assert!(
        generic_spans > 0,
        "unsupported input must record {GENERIC_DECODE_SPANS_METRIC} > 0, got {generic_spans}"
    );
}

/// REQ-011 opt-in boundary proof:
///
/// Installing an ordinary `metrics` recorder enables `QueryProfile` emission
/// (`oracle_query_profiles_total == 1`), but MUST NOT enable work-diagnostic
/// counters (`prepared_tiles_consumed` / `generic_decode_spans`) when
/// `WYRD_ORACLE_WORK_DIAGNOSTICS=1` is not set.
///
/// # Panics
///
/// Panics if `WYRD_ORACLE_WORK_DIAGNOSTICS=1` is active in the test process,
/// if ordinary `QueryProfile` fails to emit, or if any work-diagnostic counter
/// is recorded or emitted without explicit opt-in.
#[test]
fn work_diagnostics_stays_off_with_ordinary_metrics_recorder_only() {
    let _off_guard = crate::oracle::profile::lock_work_diagnostics_off_for_test();
    assert_ne!(
        std::env::var(WORK_DIAGNOSTICS_ENV).as_deref(),
        Ok("1"),
        "this test proves work diagnostics stays off when {WORK_DIAGNOSTICS_ENV} is not set to 1"
    );

    let recorder = wyrd_bench::BenchmarkRecorder::default();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current-thread test runtime");

    // Keep the ordinary `metrics` recorder active across fixture setup,
    // planning, `fuse_vortex_plans`, execution, and `QueryProfile::fold_root`
    // so any recorder-triggered work capture at any stage is caught.
    let (fused, batches, expected_count) = metrics::with_local_recorder(&recorder, || {
        rt.block_on(async {
            let fixture = RealFileFixture::new();
            let tenant = DataTenantId::new_v7();
            let (batch, expected_count, _, _, _, _) = build_eligible_scalar_batch();

            let mut writer = BifrostVortexWriter::try_new_with_options(
                Vec::new(),
                batch.schema_ref(),
                "prepared-scalar-diag-off",
                VortexWriterOptions {
                    time_column: Some("wyrd_ingested_at"),
                    two_layer_compact: true,
                    ..VortexWriterOptions::default()
                },
            )
            .expect("open two-layer writer");
            writer.write(&batch).expect("write batch");
            let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish file");
            let file_bytes = Bytes::from(raw_bytes);

            let rel_path = "tenant/prepared_scalar_diag_off.vortex";
            fixture
                .warehouse
                .storage()
                .objects()
                .put(&ObjectPath::from(rel_path), file_bytes.clone().into())
                .await
                .expect("put vortex object");

            let sql = "SELECT COUNT(val), SUM(val), AVG(val), MIN(val), MAX(val) FROM t";
            let (fused, batches) = execute_fused_scalar_sql(
                Arc::clone(&fixture.warehouse),
                tenant,
                batch.schema(),
                rel_path,
                file_bytes.len(),
                sql,
            )
            .await;

            let profile = QueryProfile::new_if_enabled()
                .expect("ordinary metrics recorder must enable QueryProfile");
            profile.fold_root(fused.as_ref());
            drop(profile);

            (fused, batches, expected_count)
        })
    });

    assert_eq!(batches.len(), 1);
    assert_eq!(
        batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("COUNT")
            .value(0),
        expected_count
    );

    let counters = recorder.snapshot().counters;
    assert_eq!(
        counters.get("oracle_query_profiles_total").copied(),
        Some(1),
        "ordinary metrics recorder must still emit one QueryProfile: {counters:?}"
    );
    assert_eq!(
        sum_plan_count_metric(fused.as_ref(), PREPARED_TILES_CONSUMED_METRIC),
        0,
        "plan metrics must not record {PREPARED_TILES_CONSUMED_METRIC} without {WORK_DIAGNOSTICS_ENV}=1"
    );
    assert_eq!(
        sum_plan_count_metric(fused.as_ref(), GENERIC_DECODE_SPANS_METRIC),
        0,
        "plan metrics must not record {GENERIC_DECODE_SPANS_METRIC} without {WORK_DIAGNOSTICS_ENV}=1"
    );
    assert!(
        !counters
            .keys()
            .any(|k| k.contains(PREPARED_TILES_CONSUMED_METRIC)
                || k.contains(GENERIC_DECODE_SPANS_METRIC)),
        "ordinary metrics recorder alone must not emit work-diagnostic counters: {counters:?}"
    );
}
