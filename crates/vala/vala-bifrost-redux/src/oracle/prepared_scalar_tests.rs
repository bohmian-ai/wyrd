//! Real-file seam and work-diagnostic tests for Journey 3.2 (prepared scalar
//! SQL execution and REQ-011 work-count instrumentation).
//!
//! These tests exercise the real production Vortex writer
//! (`BifrostVortexWriter`), the unified `ImmutableFileCache` +
//! `pin_charged_unwrapped_segment` reader path (`vortex_source_with_options`),
//! `fuse_vortex_plans`, and `QueryProfile` metric folding.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arrow::array::{
    Array, Float64Array, Int8Array, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use bytes::Bytes;
use datafusion::catalog::Session;
use datafusion::datasource::TableProvider;
use datafusion::datasource::TableType;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{
    GreedyMemoryPool, MemoryConsumer, MemoryLimit, MemoryPool, MemoryReservation,
};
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

    let sql = "SELECT COUNT(val), SUM(val), AVG(val), MIN(val), MAX(val) FROM t WHERE val IS NULL OR val >= -128";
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

/// Bounded [`GreedyMemoryPool`] wrapper recording peak live reserved bytes so
/// tests can assert live charge ownership, typed OOM refusal, and eventual zero
/// settlement.
#[derive(Debug)]
pub(super) struct PeakTrackingMemoryPool {
    /// Underlying DataFusion bounded greedy pool.
    inner: GreedyMemoryPool,
    /// Maximum `inner.reserved()` observed across the pool's lifetime.
    peak_reserved: AtomicUsize,
}

impl PeakTrackingMemoryPool {
    /// Creates a new bounded tracking pool with `limit` bytes.
    pub(super) fn new(limit: usize) -> Self {
        Self {
            inner: GreedyMemoryPool::new(limit),
            peak_reserved: AtomicUsize::new(0),
        }
    }

    /// Returns the peak live reserved bytes observed on this pool.
    pub(super) fn peak_reserved(&self) -> usize {
        self.peak_reserved.load(Ordering::SeqCst)
    }

    /// Updates `peak_reserved` from `inner.reserved()`.
    fn record_peak(&self) {
        self.peak_reserved
            .fetch_max(self.inner.reserved(), Ordering::SeqCst);
    }
}

impl std::fmt::Display for PeakTrackingMemoryPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PeakTrackingMemoryPool({})", self.inner)
    }
}

impl MemoryPool for PeakTrackingMemoryPool {
    fn name(&self) -> &'static str {
        "peak_tracking_greedy"
    }

    fn register(&self, consumer: &MemoryConsumer) {
        self.inner.register(consumer);
    }

    fn unregister(&self, consumer: &MemoryConsumer) {
        self.inner.unregister(consumer);
    }

    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        self.inner.grow(reservation, additional);
        self.record_peak();
    }

    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        self.inner.shrink(reservation, shrink);
    }

    fn try_grow(&self, reservation: &MemoryReservation, additional: usize) -> DataFusionResult<()> {
        self.inner.try_grow(reservation, additional)?;
        self.record_peak();
        Ok(())
    }

    fn reserved(&self) -> usize {
        self.inner.reserved()
    }

    fn memory_limit(&self) -> MemoryLimit {
        self.inner.memory_limit()
    }
}

/// Thin `TableProvider` serving multiple real Vortex files through the
/// production `vortex_source_with_options` + `hot_file_scan` seam.
#[derive(Debug)]
struct RealHotVortexMultiFileTable {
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
impl TableProvider for RealHotVortexMultiFileTable {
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

/// Executes a fused scalar SQL query against `files` under a caller-supplied
/// [`MemoryPool`] and `target_partitions`.
async fn execute_fused_scalar_with_pool(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
    sql: &str,
    pool: Arc<dyn MemoryPool>,
    target_partitions: usize,
) -> DataFusionResult<(Arc<dyn ExecutionPlan>, Vec<RecordBatch>)> {
    let ctx = SessionContext::new();
    let table = Arc::new(RealHotVortexMultiFileTable {
        schema,
        warehouse,
        tenant,
        files,
    });
    ctx.register_table("t", table)?;
    let df = ctx.sql(sql).await?;
    let baseline_plan = df.create_physical_plan().await?;
    let fused = fuse_vortex_plans(baseline_plan);

    let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
    bind_plan_attempt_context(
        fused.as_ref(),
        Some(grant.cancellation.clone()),
        Some(Arc::clone(&pool)),
    );
    let session_cfg = SessionConfig::new().with_target_partitions(target_partitions);
    let task_ctx = bind_test_session(session_cfg, pool, grant);
    let batches = collect(Arc::clone(&fused), task_ctx).await?;
    Ok((fused, batches))
}

/// REQ-004 bounded `GreedyMemoryPool` pressure proof for Journey 3.2:
///
/// 1. Prepared-tile scalar execution accounts scratch AND preparation auxiliary
///    buffers (`PreparedPrimitive` validity/metadata) against `FusedReservation`:
///    a sufficient pool observes `peak_reserved > 4096` and settles to `0`; a
///    pool smaller than scratch (`1024 B`) or smaller than scratch + prepared
///    aux (`5000 B`) fails with typed `DataFusionError::ResourcesExhausted` and
///    settles to `0`.
/// 2. Multi-file variable-width `MIN`/`MAX` scalar execution retains
///    accumulator reservation across file handoff and merge through emission:
///    a sufficient pool observes peak charge exceeding a single file's scratch
///    floor and settles to `0`; a tight pool below the retained merge budget
///    fails with `DataFusionError::ResourcesExhausted` and settles to `0`.
///
/// # Panics
///
/// Panics if live charges are not retained, if tight pools fail to refuse with
/// `ResourcesExhausted`, or if any pool fails to settle to `0` bytes.
#[tokio::test]
async fn prepared_scalar_memory_reservation_pressure_refusal_and_zero_settlement() {
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let (batch, expected_count, expected_sum, _, _, _) = build_eligible_scalar_batch();

    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        batch.schema_ref(),
        "prepared-scalar-mem-pressure",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open two-layer writer");
    writer.write(&batch).expect("write eligible batch");
    let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish file");
    let file_bytes = Bytes::from(raw_bytes);
    let rel_path = "tenant/prepared_scalar_mem_pressure.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel_path), file_bytes.clone().into())
        .await
        .expect("put eligible vortex object");

    let sql = "SELECT COUNT(val), SUM(val), AVG(val), MIN(val), MAX(val) FROM t WHERE val IS NULL OR val >= -128";
    let single_file = vec![(rel_path.to_owned(), file_bytes.len())];

    // 1a. Sufficient pool: observes live scratch + preparation aux charge and settles to 0.
    let ample_pool = Arc::new(PeakTrackingMemoryPool::new(64 * 1024 * 1024));
    super::fused::scan::reset_scalar_prepared_entries();
    let (_plan, batches) = execute_fused_scalar_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        batch.schema(),
        single_file.clone(),
        sql,
        Arc::clone(&ample_pool) as Arc<dyn MemoryPool>,
        1,
    )
    .await
    .expect("ample pool must succeed");
    assert!(
        super::fused::scan::scalar_prepared_entries() > 0,
        "ample pool control must enter PreparedPrimitive::try_new"
    );
    assert_eq!(
        batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("COUNT")
            .value(0),
        expected_count
    );
    assert_eq!(
        batches[0]
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("SUM")
            .value(0),
        expected_sum
    );
    assert!(
        ample_pool.peak_reserved() > 4096,
        "prepared scalar scan must charge scratch + preparation aux buffers (> 4096 B), got {}",
        ample_pool.peak_reserved()
    );
    assert_eq!(
        ample_pool.reserved(),
        0,
        "pool must settle to 0 bytes after completion"
    );

    // 1b. Tight pool below scratch floor (1024 B): must refuse before scratch allocation.
    let tiny_pool = Arc::new(PeakTrackingMemoryPool::new(1024));
    super::fused::scan::reset_scalar_prepared_entries();
    let tiny_err = execute_fused_scalar_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        batch.schema(),
        single_file.clone(),
        sql,
        Arc::clone(&tiny_pool) as Arc<dyn MemoryPool>,
        1,
    )
    .await
    .expect_err("1024 B pool must refuse before scratch allocation");
    assert!(
        matches!(tiny_err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {tiny_err:?}"
    );
    assert_eq!(
        super::fused::scan::scalar_prepared_entries(),
        0,
        "1024 B pool must refuse before entering PreparedPrimitive::try_new"
    );
    assert_eq!(
        tiny_pool.reserved(),
        0,
        "tiny pool must settle to 0 bytes after refusal"
    );

    // 1c. Tight pool above 4096 B scratch floor but below scratch + prepared aux (~7,900+ B):
    // must refuse before entering PreparedPrimitive::try_new and settle to 0.
    let prep_tight_pool = Arc::new(PeakTrackingMemoryPool::new(5000));
    super::fused::scan::reset_scalar_prepared_entries();
    let prep_err = execute_fused_scalar_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        batch.schema(),
        single_file,
        sql,
        Arc::clone(&prep_tight_pool) as Arc<dyn MemoryPool>,
        1,
    )
    .await
    .expect_err("5000 B pool must refuse when preparation auxiliary buffers exceed budget");
    assert!(
        matches!(prep_err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted during preparation, got {prep_err:?}"
    );
    assert_eq!(
        super::fused::scan::scalar_prepared_entries(),
        0,
        "5000 B pool must refuse before entering PreparedPrimitive::try_new"
    );
    assert_eq!(
        prep_tight_pool.reserved(),
        0,
        "prep-tight pool must settle to 0 bytes after refusal"
    );

    // 2. Multi-file variable-width MIN/MAX string accumulator handoff + merge:
    let str_schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("s", DataType::Utf8, true),
    ]));
    let big_a = format!("a_{}", "x".repeat(16 * 1024));
    let big_z = format!("z_{}", "y".repeat(16 * 1024));
    let batch_f1 = RecordBatch::try_new(
        Arc::clone(&str_schema),
        vec![
            Arc::new(
                TimestampMicrosecondArray::from(vec![1_700_000_000_000_000, 1_700_000_000_000_001])
                    .with_timezone("UTC"),
            ),
            Arc::new(StringArray::from(vec![Some(big_a.as_str()), Some("m_mid")])),
        ],
    )
    .expect("build string file 1");
    let batch_f2 = RecordBatch::try_new(
        Arc::clone(&str_schema),
        vec![
            Arc::new(
                TimestampMicrosecondArray::from(vec![1_700_000_001_000_000, 1_700_000_001_000_001])
                    .with_timezone("UTC"),
            ),
            Arc::new(StringArray::from(vec![Some("n_mid"), Some(big_z.as_str())])),
        ],
    )
    .expect("build string file 2");

    let mut w1 = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        &str_schema,
        "scalar-str-f1",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: false,
            ..VortexWriterOptions::default()
        },
    )
    .expect("writer 1");
    w1.write(&batch_f1).expect("write f1");
    let (_, _, raw1) = w1.finish(tenant, None).expect("finish f1");
    let bytes1 = Bytes::from(raw1);

    let mut w2 = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        &str_schema,
        "scalar-str-f2",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: false,
            ..VortexWriterOptions::default()
        },
    )
    .expect("writer 2");
    w2.write(&batch_f2).expect("write f2");
    let (_, _, raw2) = w2.finish(tenant, None).expect("finish f2");
    let bytes2 = Bytes::from(raw2);

    let rel1 = "tenant/prepared_scalar_str_f1.vortex";
    let rel2 = "tenant/prepared_scalar_str_f2.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel1), bytes1.clone().into())
        .await
        .expect("put f1");
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel2), bytes2.clone().into())
        .await
        .expect("put f2");

    let str_sql = "SELECT MIN(s), MAX(s) FROM t";
    let str_files = vec![
        (rel1.to_owned(), bytes1.len()),
        (rel2.to_owned(), bytes2.len()),
    ];

    // Single-file peak establishes the baseline for one file's scan + accumulator.
    let single_str_pool = Arc::new(PeakTrackingMemoryPool::new(64 * 1024 * 1024));
    execute_fused_scalar_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&str_schema),
        vec![(rel1.to_owned(), bytes1.len())],
        str_sql,
        Arc::clone(&single_str_pool) as Arc<dyn MemoryPool>,
        1,
    )
    .await
    .expect("single-file string scalar must succeed");
    let single_file_peak = single_str_pool.peak_reserved();
    assert_eq!(single_str_pool.reserved(), 0);

    // Multi-file sequential (`target_partitions = 1`) must retain file-1's
    // `final_acc` charge across file-2's scan and merge, so peak > single-file peak.
    let multi_str_pool = Arc::new(PeakTrackingMemoryPool::new(64 * 1024 * 1024));
    let (_plan, str_batches) = execute_fused_scalar_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&str_schema),
        str_files.clone(),
        str_sql,
        Arc::clone(&multi_str_pool) as Arc<dyn MemoryPool>,
        1,
    )
    .await
    .expect("multi-file string scalar with ample pool must succeed");
    assert_eq!(
        str_batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("MIN(s)")
            .value(0),
        big_a.as_str()
    );
    assert_eq!(
        str_batches[0]
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("MAX(s)")
            .value(0),
        big_z.as_str()
    );
    let multi_file_peak = multi_str_pool.peak_reserved();
    assert!(
        multi_file_peak > single_file_peak,
        "multi-file variable-width scalar merge must retain final_acc charge across files (multi={multi_file_peak} B, single={single_file_peak} B)"
    );
    assert_eq!(multi_str_pool.reserved(), 0);

    // Tight pool sized between single-file peak and multi-file peak must refuse
    // with ResourcesExhausted and settle back to 0.
    let tight_merge_limit = single_file_peak + (multi_file_peak - single_file_peak) / 2;
    let tight_merge_pool = Arc::new(PeakTrackingMemoryPool::new(tight_merge_limit));
    let merge_err = execute_fused_scalar_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        str_schema,
        str_files,
        str_sql,
        Arc::clone(&tight_merge_pool) as Arc<dyn MemoryPool>,
        1,
    )
    .await
    .expect_err("tight pool below multi-file retained merge peak must refuse");
    assert!(
        matches!(merge_err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted on multi-file merge, got {merge_err:?}"
    );
    assert_eq!(
        tight_merge_pool.reserved(),
        0,
        "tight merge pool must settle to 0 bytes after refusal"
    );
}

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

/// Verifies SQL-level empty relation, all-filtered relation, and all-null
/// column scalar aggregation across both `Single` and `Partial -> Final`
/// execution modes: exactly 1 output row, `COUNT = 0`, nullable
/// `SUM`/`AVG`/`MIN`/`MAX`, and exact Arrow output types matching DataFusion.
///
/// # Panics
///
/// Panics if `FusedScalarAggregateExec` is not admitted or if any output row
/// count, nullability, value, or Arrow type diverges from SQL semantics.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sql_empty_all_filtered_and_all_null_scalar_single_and_partial_final() {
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

    // Write two files: one with non-null values (for all-filtered), one with all-null values.
    let write_file = |rel: &str, vals: Vec<Option<i64>>| {
        let n = vals.len();
        let ts: Vec<i64> = (0..n)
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
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            &schema,
            rel,
            VortexWriterOptions {
                time_column: Some("wyrd_ingested_at"),
                two_layer_compact: true,
                ..VortexWriterOptions::default()
            },
        )
        .expect("open writer");
        writer.write(&batch).expect("write batch");
        let (_, _, raw) = writer.finish(tenant, None).expect("finish writer");
        Bytes::from(raw)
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

    let expected_types = [
        DataType::Int64,
        DataType::Int64,
        DataType::Int64,
        DataType::Float64,
        DataType::Int64,
        DataType::Int64,
    ];

    let assert_scalar_result = |tag: &str, batches: &[RecordBatch], expected_count_star: i64| {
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
    };

    for (label, files, sql, expected_count_star) in cases {
        // Mode A: Single-stage fused scalar execution (`mode=Single`).
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let ctx =
                SessionContext::new_with_config(SessionConfig::new().with_target_partitions(1));
            let table = Arc::new(RealHotVortexMultiFileTable {
                schema: Arc::clone(&schema),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files: files.clone(),
            });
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
            let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
            bind_plan_attempt_context(
                fused.as_ref(),
                Some(grant.cancellation.clone()),
                Some(Arc::clone(&pool)),
            );
            let task_ctx = bind_test_session(
                SessionConfig::new().with_target_partitions(1),
                Arc::clone(&pool),
                grant,
            );
            let batches = collect(Arc::clone(&fused), task_ctx)
                .await
                .unwrap_or_else(|e| panic!("{label} (Single) failed: {e}"));
            assert_scalar_result(&format!("{label} (Single)"), &batches, expected_count_star);
            assert_eq!(pool.reserved(), 0);
        }

        // Mode B: Two-stage `FusedScalarAggregateExec(Partial)` feeding
        // DataFusion's `AggregateExec(Final)` (`Partial -> Final`).
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let ctx =
                SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
            let table = Arc::new(RealHotVortexMultiFileTable {
                schema: Arc::clone(&schema),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files: files.clone(),
            });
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
            let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
            bind_plan_attempt_context(
                partial_to_final.as_ref(),
                Some(grant.cancellation.clone()),
                Some(Arc::clone(&pool)),
            );
            let task_ctx = bind_test_session(
                SessionConfig::new().with_target_partitions(4),
                Arc::clone(&pool),
                grant,
            );
            let batches = collect(Arc::clone(&partial_to_final), task_ctx)
                .await
                .unwrap_or_else(|e| panic!("{label} (Partial->Final) failed: {e}"));
            assert_scalar_result(
                &format!("{label} (Partial->Final)"),
                &batches,
                expected_count_star,
            );
            assert_eq!(pool.reserved(), 0);
        }
    }
}

/// Verifies Q03-shaped global `UInt64` `AVG` with values strictly above
/// `i64::MAX` and Q06-shaped scalar `Date32` `MIN`/`MAX` through real Vortex
/// files and `FusedScalarAggregateExec`.
///
/// # Panics
///
/// Panics if `FusedScalarAggregateExec` is not admitted or if `UInt64` `AVG`
/// or `Date32` `MIN`/`MAX` values/types diverge from exact expected answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sql_q03_uint64_avg_above_i64_max_and_q06_date32_minmax() {
    use arrow::array::{Date32Array, UInt64Array};

    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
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

    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        &schema,
        "q03-q06-scalar",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open writer");
    writer.write(&batch).expect("write batch");
    let (_, _, raw) = writer.finish(tenant, None).expect("finish writer");
    let bytes = Bytes::from(raw);
    let rel = "tenant/q03_q06_scalar.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel), bytes.clone().into())
        .await
        .expect("put file");
    let files = vec![(rel.to_owned(), bytes.len())];

    // Q03-shaped: global AVG(user_id) over UInt64 > i64::MAX.
    let pool_q03: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let (fused_q03, q03_batches) = execute_fused_scalar_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&schema),
        files.clone(),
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

    // Q06-shaped: scalar MIN(event_date), MAX(event_date) over Date32.
    let pool_q06: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let (fused_q06, q06_batches) = execute_fused_scalar_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        schema,
        files,
        "SELECT MIN(event_date), MAX(event_date) FROM t",
        Arc::clone(&pool_q06),
        2,
    )
    .await
    .expect("q06 date32 minmax");
    assert!(
        plan_contains_fused_scalar(&fused_q06),
        "Q06 Date32 MIN/MAX must fuse into FusedScalarAggregateExec"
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
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scalar_planner_rejection_matrix_and_limited_scan_decline() {
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::datasource::source::DataSourceExec;
    use datafusion::logical_expr::{AggregateUDF, Signature, Volatility};
    use datafusion::physical_expr::aggregate::AggregateExprBuilder;
    use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode, PhysicalGroupBy};
    use datafusion::scalar::ScalarValue;
    use vortex_datafusion::VortexSource;

    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("v", DataType::Int64, true),
        Field::new("dec", DataType::Decimal128(10, 2), true),
    ]));

    // 1. Direct physical plan with FileScanConfig.limit = Some(10) must NOT fuse.
    let vs = Arc::new(VortexSource::new(
        Arc::clone(&schema).into(),
        oracle_vortex_session(),
    ));
    let limited_fsc = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://limit-reject").expect("url"),
        Arc::clone(&vs) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![PartitionedFile::new(
        "f.vortex", 4096,
    )])])
    .with_limit(Some(10))
    .build();
    let limited_scan: Arc<dyn ExecutionPlan> = DataSourceExec::from_data_source(limited_fsc);
    let count_expr = Arc::new(
        AggregateExprBuilder::new(
            datafusion::functions_aggregate::count::count_udaf(),
            vec![Arc::new(
                datafusion::physical_expr::expressions::Literal::new(ScalarValue::Int64(Some(1))),
            )],
        )
        .schema(Arc::clone(&schema))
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
            Arc::clone(&schema),
        )
        .expect("limited agg"),
    );
    let fused_limited = fuse_vortex_plans(limited_agg);
    assert!(
        !plan_contains_fused_scalar(&fused_limited),
        "FileScanConfig.limit.is_some() must NOT fuse into FusedScalarAggregateExec"
    );

    // 2. Custom UDAF sharing the built-in name "sum" must NOT fuse.
    let unlimited_fsc = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://udaf-reject").expect("url"),
        Arc::clone(&vs) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![PartitionedFile::new(
        "f.vortex", 4096,
    )])])
    .build();
    let unlimited_scan: Arc<dyn ExecutionPlan> = DataSourceExec::from_data_source(unlimited_fsc);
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
        .schema(Arc::clone(&schema))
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
            Arc::clone(&schema),
        )
        .expect("fake sum agg"),
    );
    let fused_fake_sum = fuse_vortex_plans(fake_sum_agg);
    assert!(
        !plan_contains_fused_scalar(&fused_fake_sum),
        "custom UDAF named 'sum' must NOT fuse into FusedScalarAggregateExec"
    );

    // 3. Ordered aggregate rejection: DataFusion's `AggregateExprBuilder::build()`
    //    strips `order_by` from order-insensitive built-ins (`COUNT`/`SUM`/`AVG`/`MIN`/`MAX`),
    //    so use an order-sensitive `AggregateFunctionExpr` (`HardRequirement`) and
    //    assert `!order_bys().is_empty()` to exercise the `order_bys` guard in
    //    `has_unsupported_scalar_clauses`.
    let ordered_fsc = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://ordered-reject").expect("url"),
        Arc::clone(&vs) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    )
    .with_file_groups(vec![FileGroup::new(vec![PartitionedFile::new(
        "f.vortex", 4096,
    )])])
    .build();
    let ordered_scan: Arc<dyn ExecutionPlan> = DataSourceExec::from_data_source(ordered_fsc);
    let col_v: Arc<dyn datafusion::physical_expr::PhysicalExpr> =
        Arc::new(datafusion::physical_expr::expressions::Column::new("v", 1));
    let ordered_expr = Arc::new(
        AggregateExprBuilder::new(
            datafusion::functions_aggregate::first_last::first_value_udaf(),
            vec![Arc::clone(&col_v)],
        )
        .schema(Arc::clone(&schema))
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
            Arc::clone(&schema),
        )
        .expect("ordered agg"),
    );
    let fused_ordered = fuse_vortex_plans(ordered_agg);
    assert!(
        !plan_contains_fused_scalar(&fused_ordered),
        "ordered aggregate FIRST_VALUE(v ORDER BY v) must NOT fuse into FusedScalarAggregateExec"
    );

    // 4. SQL-level rejection matrix over real Vortex table.
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let ctx = SessionContext::new();
    let table = Arc::new(RealHotVortexMultiFileTable {
        schema: Arc::clone(&schema),
        warehouse: Arc::clone(&fixture.warehouse),
        tenant,
        files: vec![],
    });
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

/// Non-cheatable compressed FastLanes test driving real `BitPacked`, `FoR`
/// (over `BitPacked`), and `RLE` Vortex encodings directly through
/// [`super::fused::scan::consume_scan_batch`].
///
/// Verifies for every encoding:
/// 1. The column array is genuinely compressed (`fastlanes.bitpacked*`,
///    `fastlanes.for`, `fastlanes.rle` — never uncompressed `vortex.primitive`).
/// 2. Exact scalar aggregate parity (`COUNT(*)`, `COUNT(val)`, `SUM(val)`,
///    `AVG(val)`, `MIN(val)`, `MAX(val)`) under conjoined array nulls and
///    ancestor `StructArray` nulls.
/// 3. Exact prepared tile count (`ceil(rows / 1024)`) with
///    `generic_decode_spans == 0` (zero generic Arrow fallbacks).
/// 4. Zero per-tile heap reallocations: [`super::fused::scan::TypedTileScratch`]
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
#[test]
fn consume_scan_batch_compressed_fastlanes_parity_and_zero_per_tile_allocs() {
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::FileScanConfigBuilder;
    use datafusion::physical_plan::metrics::Count;
    use vortex::array::arrays::{BoolArray, PrimitiveArray, StructArray};
    use vortex::array::validity::Validity;
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    use vortex::dtype::FieldNames;
    use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;
    use vortex::encodings::fastlanes::{FL_CHUNK_SIZE, FoR, RLE};
    use vortex::scalar::Scalar;
    use vortex_datafusion::{VortexScanBatch, VortexSource};

    use super::fused::aggregate::{ScalarAggAccumulator, ScalarAggState};
    use super::fused::memory::FusedReservation;
    use super::fused::scan::{
        ScalarScanBatchCtx, TypedTileScratch, WorkDiagnosticCounts, consume_scan_batch,
    };
    use super::fused::spec::{AggregateOutputMode, FusedScalarSpec, ScalarAggKind};
    use super::fused::test_support::PeakTrackingPool;

    let vx_session = oracle_vortex_session();
    let mut ctx = vx_session.create_execution_ctx();

    let n = 4_500_usize;
    let expected_tiles = n.div_ceil(FL_CHUNK_SIZE);
    assert_eq!(expected_tiles, 5);

    // Ancestor StructArray validity (nulls every 11th row) conjoined with
    // per-column nullable validity on every encoding.
    let anc_bools: Vec<bool> = (0..n).map(|i| !i.is_multiple_of(11)).collect();
    let make_struct = |col: VortexArrayRef| -> VortexArrayRef {
        let anc_validity =
            Validity::Array(BoolArray::from_iter(anc_bools.iter().copied()).into_array());
        StructArray::try_new(FieldNames::from(["val"]), vec![col], n, anc_validity)
            .expect("build struct array")
            .into_array()
    };

    // 1. Real compressed `fastlanes.bitpacked` (nullable Int64 in [0..511]).
    let bp_vals: Vec<Option<i64>> = (0..n)
        .map(|i| (!i.is_multiple_of(7)).then_some(i64::try_from((i * 13) % 512).expect("fits")))
        .collect();
    let bp_prim = PrimitiveArray::from_option_iter(bp_vals.iter().copied());
    let bp_arr = bitpack_encode(&bp_prim, 9, None, &mut ctx)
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

    // 2. Real compressed `fastlanes.for` wrapping `fastlanes.bitpacked`
    //    (nullable Int64 shifted by +1_000_000_000).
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
        &mut ctx,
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

    // 3. Real compressed `fastlanes.rle` (nullable Int64 with 16-row runs).
    let rle_vals: Vec<Option<i64>> = (0..n)
        .map(|i| {
            let run = i / 16;
            (!run.is_multiple_of(6))
                .then_some(i64::try_from(run % 37).expect("fits i64") * 10 - 150)
        })
        .collect();
    let rle_prim = PrimitiveArray::from_option_iter(rle_vals.iter().copied());
    let rle_arr = RLE::encode(rle_prim.as_view(), &mut ctx)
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

    let cases: [(&str, VortexArrayRef, &[Option<i64>]); 3] = [
        ("fastlanes.bitpacked", make_struct(bp_arr), &bp_vals),
        ("fastlanes.for", make_struct(for_arr), &for_vals),
        ("fastlanes.rle", make_struct(rle_arr), &rle_vals),
    ];

    let inner_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let pool = Arc::new(PeakTrackingPool::new(inner_pool));
    let pool_dyn: Arc<dyn MemoryPool> = pool.clone();
    let mut reservation = FusedReservation::new("compressed-fastlanes-test", &pool_dyn);
    let mut scratch = TypedTileScratch::default();
    assert!(
        scratch.i64_scratch_ptr().is_none(),
        "tile scratch must start unallocated"
    );

    let mut scratch_ptr: Option<usize> = None;

    // Pass 1: warm scratch + high-water reservation across all 3 compressed
    // encodings and verify exact aggregate parity + zero generic fallbacks.
    for (label, batch_arr, vals) in &cases {
        let mut acc = ScalarAggAccumulator::new(&aggs);
        let diag = WorkDiagnosticCounts {
            prepared_tiles_consumed: Count::new(),
            generic_decode_spans: Count::new(),
        };
        let mut scan_ctx = ScalarScanBatchCtx {
            acc: &mut acc,
            scratch: &mut scratch,
            reservation: &mut reservation,
            ctx: &mut ctx,
            cancel: None,
            work_diag: Some(&diag),
        };
        consume_scan_batch(
            VortexScanBatch::Vortex(batch_arr.clone()),
            &spec,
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

    // Pass 2: once scratch and high-water headroom are warmed, consuming all 3
    // compressed encodings (15 tiles total) must trigger ZERO additional memory
    // pool growth, ZERO shrinks, ZERO generic decode spans, and reuse the exact
    // same `PrimitiveTileScratch<i64>` heap buffer.
    let grows_after_warmup = pool.grow_calls();
    assert_eq!(pool.shrink_calls(), 0);
    for (label, batch_arr, _) in &cases {
        let mut acc = ScalarAggAccumulator::new(&aggs);
        let diag = WorkDiagnosticCounts {
            prepared_tiles_consumed: Count::new(),
            generic_decode_spans: Count::new(),
        };
        let mut scan_ctx = ScalarScanBatchCtx {
            acc: &mut acc,
            scratch: &mut scratch,
            reservation: &mut reservation,
            ctx: &mut ctx,
            cancel: None,
            work_diag: Some(&diag),
        };
        let (res, observed_spans, tile_allocs) =
            super::fused::scan::observe_tile_loop_allocations(|| {
                consume_scan_batch(
                    VortexScanBatch::Vortex(batch_arr.clone()),
                    &spec,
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

    // Tight-pool OOM pre-admission check on compressed BitPacked input.
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
    let mut tight_res = FusedReservation::new("compressed-fastlanes-oom", &tight_pool);
    let mut tight_acc = ScalarAggAccumulator::new(&aggs);
    let mut tight_scratch = TypedTileScratch::default();
    let mut tight_ctx = ScalarScanBatchCtx {
        acc: &mut tight_acc,
        scratch: &mut tight_scratch,
        reservation: &mut tight_res,
        ctx: &mut ctx,
        cancel: None,
        work_diag: None,
    };
    let err = consume_scan_batch(
        VortexScanBatch::Vortex(cases[0].1.clone()),
        &spec,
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
