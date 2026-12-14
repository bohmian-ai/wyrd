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

/// Writes `batch` to a real Vortex file via [`BifrostVortexWriter`] with the
/// requested `two_layer_compact` strategy.
///
/// # Panics
///
/// Panics if writing or finishing the Vortex file fails.
fn write_vortex_batch(
    batch: &RecordBatch,
    tenant: DataTenantId,
    label: &str,
    two_layer_compact: bool,
) -> Bytes {
    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        batch.schema_ref(),
        label,
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open BifrostVortexWriter");
    writer.write(batch).expect("write batch");
    let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish vortex file");
    Bytes::from(raw_bytes)
}

/// Opens `file_bytes` and asserts that column 1 (`val`) carries at least one
/// outer-Zstd-wrapped flat leaf with an eligible Layer-1 integer encoding,
/// returning the opened [`vortex::file::VortexFile`].
///
/// # Panics
///
/// Panics if opening, leaf collection, Zstd wrapper, or Layer-1 encoding checks fail.
async fn assert_eligible_layer1_encoding(file_bytes: &Bytes) -> vortex::file::VortexFile {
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
    opened
}

/// Asserts exact `COUNT/SUM/AVG/MIN/MAX` scalar aggregate output for the
/// eligible `Int8` fixture batch.
///
/// # Panics
///
/// Panics if batch count, row count, column types, or aggregate values disagree.
fn assert_scalar_int8_aggregate_output(
    batches: &[RecordBatch],
    expected_count: i64,
    expected_sum: i64,
    expected_avg: f64,
    expected_min: i8,
    expected_max: i8,
) {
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
}

/// Verifies that an admitted unwrapped Layer-1 segment retains its
/// `MetadataReservation` across `ImmutableFileCache::clear()` while borrowed
/// and releases the exact charge when the final borrower drops.
///
/// # Panics
///
/// Panics if no segment was admitted, if eviction drops the live charge early,
/// or if dropping the borrower does not release the exact retained bytes.
fn assert_retained_segment_charge_across_eviction(
    fixture: &RealFileFixture,
    tenant: DataTenantId,
    rel_path: &str,
    opened: &vortex::file::VortexFile,
) {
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

    let file_bytes = write_vortex_batch(&batch, tenant, "prepared-scalar-eligible", true);
    let opened = assert_eligible_layer1_encoding(&file_bytes).await;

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

    assert_scalar_int8_aggregate_output(
        &batches,
        expected_count,
        expected_sum,
        expected_avg,
        expected_min,
        expected_max,
    );
    assert_retained_segment_charge_across_eviction(&fixture, tenant, rel_path, &opened);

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

/// Builds a 4,096-row nullable `Float64` batch used to exercise the generic
/// Arrow decode fallback path on legacy non-two-layer Vortex files.
///
/// # Panics
///
/// Panics if `RecordBatch::try_new` fails.
fn build_unsupported_float64_batch() -> RecordBatch {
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
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(Float64Array::from(vals)),
        ],
    )
    .expect("build unsupported Float64 batch")
}

/// Executes an un-fused baseline DataFusion SQL query against one persisted
/// `RealHotVortexTable`.
///
/// # Panics
///
/// Panics if table registration, SQL planning, or execution fails.
async fn execute_baseline_scalar_sql(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    location: &str,
    size_bytes: usize,
    sql: &str,
) -> Vec<RecordBatch> {
    let baseline_ctx = SessionContext::new();
    baseline_ctx
        .register_table(
            "t",
            Arc::new(RealHotVortexTable {
                schema,
                warehouse,
                tenant,
                location: location.to_owned(),
                size_bytes,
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
    collect(
        Arc::clone(&baseline_plan),
        bind_test_session(SessionConfig::new(), baseline_pool, baseline_grant),
    )
    .await
    .expect("execute baseline plan")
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
    let batch = build_unsupported_float64_batch();
    let schema = batch.schema();

    let file_bytes = write_vortex_batch(&batch, tenant, "prepared-scalar-unsupported", false);
    let rel_path = "tenant/prepared_scalar_unsupported.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel_path), file_bytes.clone().into())
        .await
        .expect("put unsupported vortex object");

    let sql = "SELECT COUNT(val), SUM(val), AVG(val), MIN(val), MAX(val) FROM t";
    let baseline_batches = execute_baseline_scalar_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&schema),
        rel_path,
        file_bytes.len(),
        sql,
    )
    .await;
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

/// Runs an eligible prepared-scalar query and folds `QueryProfile` inside an
/// already-installed ordinary `metrics` recorder without work diagnostics.
///
/// # Panics
///
/// Panics if fixture setup, execution, or `QueryProfile::new_if_enabled` fails.
async fn run_diag_off_scalar_query() -> (Arc<dyn ExecutionPlan>, Vec<RecordBatch>, i64) {
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let (batch, expected_count, _, _, _, _) = build_eligible_scalar_batch();

    let file_bytes = write_vortex_batch(&batch, tenant, "prepared-scalar-diag-off", true);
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

    let profile =
        QueryProfile::new_if_enabled().expect("ordinary metrics recorder must enable QueryProfile");
    profile.fold_root(fused.as_ref());
    drop(profile);

    (fused, batches, expected_count)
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

    let (fused, batches, expected_count) =
        metrics::with_local_recorder(&recorder, || rt.block_on(run_diag_off_scalar_query()));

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

/// Verifies that a tight pool (`limit_bytes`) refuses prepared scalar execution
/// with [`DataFusionError::ResourcesExhausted`] before entering
/// `PreparedPrimitive::try_new` and settles back to `0` reserved bytes.
///
/// # Panics
///
/// Panics if execution succeeds, enters preparation, or leaks reserved bytes.
async fn assert_tight_prepared_scalar_refusal(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
    sql: &str,
    limit_bytes: usize,
) {
    let tight_pool = Arc::new(PeakTrackingMemoryPool::new(limit_bytes));
    super::fused::scan::reset_scalar_prepared_entries();
    let err = execute_fused_scalar_with_pool(
        warehouse,
        tenant,
        schema,
        files,
        sql,
        Arc::clone(&tight_pool) as Arc<dyn MemoryPool>,
        1,
    )
    .await
    .expect_err("tight pool must refuse prepared scalar execution");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted for {limit_bytes} B pool, got {err:?}"
    );
    assert_eq!(
        super::fused::scan::scalar_prepared_entries(),
        0,
        "{limit_bytes} B pool must refuse before entering PreparedPrimitive::try_new"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "{limit_bytes} B pool must settle to 0 bytes after refusal"
    );
}

/// Verifies single-file prepared-scalar memory accounting under ample (64 MiB),
/// scratch-tight (1024 B), and preparation-tight (5000 B) pools.
///
/// # Panics
///
/// Panics if ample execution skips preparation or fails to charge > 4096 B,
/// if tight pools fail to refuse, or if any pool leaks bytes.
async fn assert_prepared_scalar_single_file_pressure(
    fixture: &RealFileFixture,
    tenant: DataTenantId,
) {
    let (batch, expected_count, expected_sum, _, _, _) = build_eligible_scalar_batch();
    let file_bytes = write_vortex_batch(&batch, tenant, "prepared-scalar-mem-pressure", true);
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

    assert_tight_prepared_scalar_refusal(
        Arc::clone(&fixture.warehouse),
        tenant,
        batch.schema(),
        single_file.clone(),
        sql,
        1024,
    )
    .await;
    assert_tight_prepared_scalar_refusal(
        Arc::clone(&fixture.warehouse),
        tenant,
        batch.schema(),
        single_file,
        sql,
        5000,
    )
    .await;
}

/// Writes two real Vortex files carrying 16 KiB minimum and maximum strings
/// for multi-file scalar `MIN`/`MAX` reservation-handoff verification.
///
/// # Panics
///
/// Panics if batch construction, writing, or upload fails.
async fn prepare_large_string_scalar_files(
    fixture: &RealFileFixture,
    tenant: DataTenantId,
) -> (SchemaRef, Vec<(String, usize)>, String, String) {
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

    let bytes1 = write_vortex_batch(&batch_f1, tenant, "scalar-str-f1", false);
    let bytes2 = write_vortex_batch(&batch_f2, tenant, "scalar-str-f2", false);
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

    let str_files = vec![
        (rel1.to_owned(), bytes1.len()),
        (rel2.to_owned(), bytes2.len()),
    ];
    (str_schema, str_files, big_a, big_z)
}

/// Verifies multi-file variable-width `MIN`/`MAX` scalar accumulator handoff
/// retains `final_acc` charges across files and refuses under a tight merge pool.
///
/// # Panics
///
/// Panics if multi-file peak does not exceed single-file peak, if values
/// disagree, if tight merge pool fails to refuse, or if any pool leaks bytes.
async fn assert_multi_file_string_scalar_pressure(fixture: &RealFileFixture, tenant: DataTenantId) {
    let (str_schema, str_files, big_a, big_z) =
        prepare_large_string_scalar_files(fixture, tenant).await;
    let str_sql = "SELECT MIN(s), MAX(s) FROM t";

    let single_str_pool = Arc::new(PeakTrackingMemoryPool::new(64 * 1024 * 1024));
    execute_fused_scalar_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&str_schema),
        vec![str_files[0].clone()],
        str_sql,
        Arc::clone(&single_str_pool) as Arc<dyn MemoryPool>,
        1,
    )
    .await
    .expect("single-file string scalar must succeed");
    let single_file_peak = single_str_pool.peak_reserved();
    assert_eq!(single_str_pool.reserved(), 0);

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

    assert_prepared_scalar_single_file_pressure(&fixture, tenant).await;
    assert_multi_file_string_scalar_pressure(&fixture, tenant).await;
}

mod sql_and_fastlanes;

/// Verifies empty, all-filtered, and all-null scalar aggregates in single and partial/final modes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sql_empty_all_filtered_and_all_null_scalar_single_and_partial_final() {
    sql_and_fastlanes::run_sql_empty_all_filtered_and_all_null_scalar_single_and_partial_final()
        .await;
}

/// Verifies Q03 `UInt64` average above `i64::MAX` and Q06 `Date32` min/max parity.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sql_q03_uint64_avg_above_i64_max_and_q06_date32_minmax() {
    sql_and_fastlanes::run_sql_q03_uint64_avg_above_i64_max_and_q06_date32_minmax().await;
}

/// Verifies scalar planner rejection matrix and limited-scan decline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scalar_planner_rejection_matrix_and_limited_scan_decline() {
    sql_and_fastlanes::run_scalar_planner_rejection_matrix_and_limited_scan_decline().await;
}

/// Verifies compressed FastLanes parity and zero per-tile heap allocations.
#[test]
fn consume_scan_batch_compressed_fastlanes_parity_and_zero_per_tile_allocs() {
    sql_and_fastlanes::run_consume_scan_batch_compressed_fastlanes_parity_and_zero_per_tile_allocs(
    );
}
