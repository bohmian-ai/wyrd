//! Real-file seam, value-identity, and REQ-011 work-diagnostic tests for
//! Journey 3.3 (string dictionary-domain grouped counts, live-code transforms,
//! deferred `MIN`, and cross-file value identity).
//!
//! These tests exercise the real production Vortex writer
//! (`BifrostVortexWriter`), persisted `DictLayout`/`FlatDict` inspection, the
//! unified `ImmutableFileCache` reader path (`vortex_source_with_options`),
//! `fuse_vortex_plans`, `MergeTable<GermanStr>`, and `QueryProfile` folding.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{
    Array, BooleanArray, Float64Array, Int32Array, Int64Array, LargeStringArray, RecordBatch,
    StringArray, StringViewArray, TimestampMicrosecondArray,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use bytes::Bytes;
use datafusion::catalog::Session;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::datasource::{TableProvider, TableType};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::physical_plan::metrics::MetricValue;
use datafusion::physical_plan::{ExecutionPlan, collect};
use datafusion::prelude::{Expr, SessionConfig, SessionContext};
use object_store::ObjectStoreExt as _;
use object_store::path::Path as ObjectPath;
use vortex::array::arrays::VarBinView;
use vortex::array::serde::SerializedArray;
use vortex::array::{ArrayRef as VortexArrayRef, VortexSessionExecute as _};
use vortex::buffer::ByteBuffer;
use vortex::dtype::{DType, PType};
use vortex::error::VortexResult;
use vortex::file::OpenOptionsSessionExt as _;
use vortex::layout::LayoutRef;
use vortex::layout::layouts::dict::{Dict, decode_front_coded_utf8_default};
use vortex::layout::layouts::flat::{Flat, unwrap_flat_segment};
use vortex::layout::layouts::zoned::Zoned;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::QueryClass;

use super::bindings::{OracleExecutionGrant, bind_test_session};
use super::exec::{HotFileSource, HotObjects, hot_file_scan};
use super::prepared_scalar_tests::PeakTrackingMemoryPool;
use super::profile::QueryProfile;
use super::vortex_engine::fuse_vortex_plans;
use super::vortex_engine::german_str::{GermanStr, HashedGermanStr, StrArena, StrStore};
use super::vortex_engine::key_layout::GroupKey;
use super::vortex_scan::{
    bind_plan_attempt_context, oracle_vortex_session, vortex_source_with_options,
};
use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::resources::{OracleResources, OracleSessionShape};
use crate::storage::dictionary::hash::BYTE_HASHER_SEED;
use crate::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};
use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

/// Pinned REQ-011 work-diagnostic counter name for selected rows processed in
/// the dictionary code domain without per-row full-string decoding.
pub(crate) const CODE_DOMAIN_ROWS_METRIC: &str = "code_domain_rows";

/// Pinned REQ-011 work-diagnostic counter name for deferred dictionary-entry
/// materializations (e.g. `LOWER(val)` / `MIN(val)` evaluated on live codes).
pub(crate) const DEFERRED_MATERIALIZATIONS_METRIC: &str = "deferred_materializations";

/// Pinned REQ-011 work-diagnostic counter name for selected rows that fell back
/// to full-string processing on non-dictionary or ineligible inputs.
pub(crate) const FULL_STRING_FALLBACK_ROWS_METRIC: &str = "full_string_fallback_rows";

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
        let dir = tempfile::tempdir().expect("tempdir for dictionary-group fixture");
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

/// Thin `TableProvider` serving one or more real Vortex files through the
/// production `vortex_source_with_options` + `hot_file_scan` seam.
#[derive(Debug)]
struct RealHotVortexMultiTable {
    /// Table Arrow schema.
    schema: SchemaRef,
    /// Production warehouse owning the object store and `ImmutableFileCache`.
    warehouse: Arc<BifrostIcebergStorage>,
    /// Owning tenant identity for cache keying and seal validation.
    tenant: DataTenantId,
    /// Persisted `(location, size_bytes)` pairs backing this table.
    files: Vec<(String, usize)>,
    /// Whether cache misses admit unwrapped segments into `ImmutableFileCache`.
    cache_writes: bool,
}

#[async_trait::async_trait]
impl TableProvider for RealHotVortexMultiTable {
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
            self.cache_writes,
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

/// Recursively locates the first `Dict` layout node under `layout`.
///
/// # Errors
///
/// Returns a `VortexError` if reading layout children from the footer fails.
fn find_dict_layout(layout: &LayoutRef) -> VortexResult<Option<LayoutRef>> {
    if layout.is::<Dict>() {
        return Ok(Some(layout.clone()));
    }
    for child in layout.children()? {
        if let Some(found) = find_dict_layout(&child)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Collects persisted data `Flat` leaf arrays from a Vortex layout, skipping
/// `Zoned` stats.
///
/// # Errors
///
/// Returns a `VortexError` when layout traversal, segment decoding, or Zstd
/// unwrapping fails.
async fn collect_persisted_flat_leaves(
    file: &vortex::file::VortexFile,
    layout: &LayoutRef,
) -> VortexResult<Vec<VortexArrayRef>> {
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
        let layer1_segment = if let Some(raw_len) = flat.zstd_uncompressed_len() {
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
        out.push(array);
    }
    Ok(out)
}

/// Inspects a real written Vortex file's `col_idx` column and returns the
/// decoded dictionary values in exact code order (`code 0, code 1, ...`).
///
/// Fails the test immediately if the column was not persisted as a sorted
/// front-coded `DictLayout` with logical `U32` codes.
///
/// # Panics
///
/// Panics if the file cannot be opened, does not contain a `DictLayout` on
/// `col_idx`, is not sorted/front-coded with `U32` codes, or cannot decode its
/// persisted dictionary values.
async fn inspect_real_dict_values(
    file_bytes: &Bytes,
    col_idx: usize,
    label: &str,
) -> Vec<Option<String>> {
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
    let dict_layout = find_dict_layout(&root_children[col_idx])
        .expect("traverse column layout")
        .unwrap_or_else(|| {
            panic!(
                "{label}: expected real DictLayout on col {col_idx}, but writer emitted flat layout"
            )
        });
    let dict = dict_layout.as_::<Dict>();
    assert!(dict.is_sorted(), "{label}: DictLayout must be sorted");
    assert!(
        dict.is_front_coded(),
        "{label}: DictLayout must be front-coded"
    );

    let dict_children = dict_layout.children().expect("dict layout children");
    let codes_dtype = dict_children[1].dtype();
    assert!(
        matches!(codes_dtype, DType::Primitive(PType::U32, _)),
        "{label}: DictLayout codes must be logical U32, got {codes_dtype:?}"
    );

    let values_leaves = collect_persisted_flat_leaves(&opened, &dict_children[0])
        .await
        .expect("collect dict values flat leaves");
    assert!(
        !values_leaves.is_empty(),
        "{label}: DictLayout must have at least one persisted values leaf"
    );

    let mut exec_ctx = opened.session().create_execution_ctx();
    let mut values = Vec::new();
    for leaf in values_leaves {
        let decoded = decode_front_coded_utf8_default(leaf, &mut exec_ctx)
            .expect("decode front-coded dictionary values");
        let vbv = decoded
            .as_opt::<VarBinView>()
            .expect("decoded dictionary values must be VarBinView");
        let mask = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut exec_ctx))
            .expect("execute dictionary values validity mask");
        for i in 0..vbv.len() {
            if mask.value(i) {
                let s = std::str::from_utf8(vbv.bytes_at(i).as_slice())
                    .expect("dictionary value is valid UTF-8")
                    .to_owned();
                values.push(Some(s));
            } else {
                values.push(None);
            }
        }
    }
    values
}

/// Writes one `RecordBatch` to a real `WYRD_2026_12_0` two-layer compacted
/// Vortex file via `BifrostVortexWriter`.
///
/// # Panics
///
/// Panics if writing or finishing the Vortex file fails.
fn write_two_layer_vortex(batch: &RecordBatch, tenant: DataTenantId, label: &str) -> Bytes {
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
    .expect("open two-layer BifrostVortexWriter");
    writer.write(batch).expect("write batch");
    let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish two-layer file");
    Bytes::from(raw_bytes)
}

/// Builds a `RecordBatch` with schema `(wyrd_ingested_at, keep, val)`.
///
/// # Panics
///
/// Panics if `RecordBatch::try_new` fails.
fn build_keep_val_batch(
    base_ts: i64,
    rows: &[(bool, Option<&str>)],
    keep_name: &str,
    val_name: &str,
) -> RecordBatch {
    let ts: Vec<i64> = (0..rows.len())
        .map(|i| base_ts + i64::try_from(i).expect("fits i64"))
        .collect();
    let keeps: Vec<bool> = rows.iter().map(|(keep, _)| *keep).collect();
    let vals: Vec<Option<&str>> = rows.iter().map(|(_, val)| *val).collect();
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new(keep_name, DataType::Boolean, false),
        Field::new(val_name, DataType::Utf8, true),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(BooleanArray::from(keeps)),
            Arc::new(StringArray::from(vals)),
        ],
    )
    .expect("build keep/val batch")
}

/// Executes `sql` against a `RealHotVortexMultiTable`, optionally applying
/// `fuse_vortex_plans`, and returns `(executed_plan, batches)`.
///
/// # Errors
///
/// Returns any planning or execution `DataFusionError`.
async fn execute_multi_file_sql(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
    sql: &str,
    fuse: bool,
) -> DataFusionResult<(Arc<dyn ExecutionPlan>, Vec<RecordBatch>)> {
    let ctx = SessionContext::new();
    let table = Arc::new(RealHotVortexMultiTable {
        schema,
        warehouse,
        tenant,
        files,
        cache_writes: true,
    });
    ctx.register_table("t", table)?;
    let df = ctx.sql(sql).await?;
    let baseline_plan = df.create_physical_plan().await?;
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
    let batches = collect(Arc::clone(&plan), task_ctx).await?;
    Ok((plan, batches))
}

/// Extracts an optional UTF-8 string at `row` from any Arrow UTF-8 column
/// (`StringArray`, `LargeStringArray`, or `StringViewArray`).
///
/// # Panics
///
/// Panics if `col` is not a supported Arrow UTF-8 array type.
fn opt_str_at(col: &dyn Array, row: usize) -> Option<String> {
    if col.is_null(row) {
        return None;
    }
    if let Some(arr) = col.as_any().downcast_ref::<StringArray>() {
        return Some(arr.value(row).to_owned());
    }
    if let Some(arr) = col.as_any().downcast_ref::<StringViewArray>() {
        return Some(arr.value(row).to_owned());
    }
    if let Some(arr) = col.as_any().downcast_ref::<LargeStringArray>() {
        return Some(arr.value(row).to_owned());
    }
    panic!("expected UTF-8 string array, got {:?}", col.data_type());
}

/// Collects `(key, count, min_val)` rows across `batches` and sorts them for
/// unordered multiset comparison.
///
/// # Panics
///
/// Panics if any column has an unexpected Arrow type.
fn collect_sorted_key_count_min(
    batches: &[RecordBatch],
) -> Vec<(Option<String>, i64, Option<String>)> {
    let mut rows = Vec::new();
    for batch in batches {
        let counts = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("COUNT(*) must be Int64");
        for row in 0..batch.num_rows() {
            rows.push((
                opt_str_at(batch.column(0).as_ref(), row),
                counts.value(row),
                opt_str_at(batch.column(2).as_ref(), row),
            ));
        }
    }
    rows.sort();
    rows
}

/// Collects `(int_key, count)` rows across `batches` and sorts them for
/// unordered multiset comparison.
///
/// # Panics
///
/// Panics if any column has an unexpected Arrow type.
fn collect_sorted_int_count(batches: &[RecordBatch]) -> Vec<(Option<i32>, i64)> {
    let mut rows = Vec::new();
    for batch in batches {
        let keys = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("CAST(val AS INT) must be Int32");
        let counts = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("COUNT(*) must be Int64");
        for row in 0..batch.num_rows() {
            let key = if keys.is_null(row) {
                None
            } else {
                Some(keys.value(row))
            };
            rows.push((key, counts.value(row)));
        }
    }
    rows.sort();
    rows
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
fn sum_recorder_profile_metric(counters: &HashMap<String, u64>, metric_name: &str) -> u64 {
    let suffix = format!(".{metric_name}\"}}");
    counters
        .iter()
        .filter(|(key, _)| {
            key.starts_with("oracle_query_profile_count_total{") && key.ends_with(&suffix)
        })
        .map(|(_, value)| *value)
        .sum()
}

/// Writes two real two-layer Vortex files whose `val` columns persist sorted
/// front-coded `DictLayout`s with differing local codes for `"a"` and differing
/// values at code `0`, uploads them, and returns `(schema, files)`.
///
/// # Panics
///
/// Panics if either file fails to emit the expected `DictLayout`, if cross-slice
/// code invariants fail, or if object-store upload fails.
async fn prepare_cross_slice_dict_files(
    fixture: &RealFileFixture,
    tenant: DataTenantId,
) -> (SchemaRef, Vec<(String, usize)>) {
    let batch1 = build_keep_val_batch(
        1_700_000_000_000_000,
        &[
            (true, Some("A")),
            (true, Some("a")),
            (true, None),
            (false, Some("A")),
            (false, Some("A")),
            (false, Some("a")),
            (false, Some("a")),
        ],
        "keep",
        "val",
    );
    let batch2 = build_keep_val_batch(
        1_700_000_001_000_000,
        &[
            (true, Some("a")),
            (true, Some("b")),
            (false, Some("a")),
            (false, Some("a")),
            (false, Some("b")),
            (false, Some("b")),
        ],
        "keep",
        "val",
    );

    let file1_bytes = write_two_layer_vortex(&batch1, tenant, "dict-group-slice-1");
    let file2_bytes = write_two_layer_vortex(&batch2, tenant, "dict-group-slice-2");

    let dict1 = inspect_real_dict_values(&file1_bytes, 2, "file1").await;
    let dict2 = inspect_real_dict_values(&file2_bytes, 2, "file2").await;
    let dict1_non_null: Vec<&str> = dict1.iter().filter_map(Option::as_deref).collect();
    let dict2_non_null: Vec<&str> = dict2.iter().filter_map(Option::as_deref).collect();
    assert_eq!(
        dict1_non_null,
        vec!["A", "a"],
        "file1 must persist sorted FlatDict [\"A\", \"a\"] (full={dict1:?})"
    );
    assert_eq!(
        dict2_non_null,
        vec!["a", "b"],
        "file2 must persist sorted FlatDict [\"a\", \"b\"] (full={dict2:?})"
    );
    let code_a_file1 = dict1
        .iter()
        .position(|v| v.as_deref() == Some("a"))
        .expect("\"a\" must exist in file1 dict");
    let code_a_file2 = dict2
        .iter()
        .position(|v| v.as_deref() == Some("a"))
        .expect("\"a\" must exist in file2 dict");
    assert_ne!(
        code_a_file1, code_a_file2,
        "\"a\" must have different local codes across slices (file1={code_a_file1}, file2={code_a_file2})"
    );
    assert_ne!(
        dict1[0], dict2[0],
        "code 0 must denote different values across slices (file1={:?}, file2={:?})",
        dict1[0], dict2[0]
    );

    let rel1 = "tenant/dict_group_slice_1.vortex";
    let rel2 = "tenant/dict_group_slice_2.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel1), file1_bytes.clone().into())
        .await
        .expect("put file1");
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel2), file2_bytes.clone().into())
        .await
        .expect("put file2");

    let files = vec![
        (rel1.to_owned(), file1_bytes.len()),
        (rel2.to_owned(), file2_bytes.len()),
    ];
    (batch1.schema(), files)
}

/// Asserts REQ-011 dictionary-domain work counts on `fused_plan` and verifies
/// `QueryProfile::fold_root` folds both counters faithfully.
///
/// # Panics
///
/// Panics if code-domain or deferred-materialization counts are zero, if
/// fallback rows are nonzero, or if `QueryProfile` folding disagrees.
fn assert_cross_slice_lower_work_counts(fused_plan: &dyn ExecutionPlan) {
    let code_domain_rows = sum_plan_count_metric(fused_plan, CODE_DOMAIN_ROWS_METRIC);
    let deferred_mats = sum_plan_count_metric(fused_plan, DEFERRED_MATERIALIZATIONS_METRIC);
    let fallback_rows = sum_plan_count_metric(fused_plan, FULL_STRING_FALLBACK_ROWS_METRIC);
    assert!(
        code_domain_rows > 0,
        "eligible dictionary-domain group-by must report {CODE_DOMAIN_ROWS_METRIC} > 0, got {code_domain_rows}"
    );
    assert!(
        deferred_mats > 0,
        "eligible dictionary-domain group-by with LOWER+MIN must report {DEFERRED_MATERIALIZATIONS_METRIC} > 0, got {deferred_mats}"
    );
    assert_eq!(
        fallback_rows, 0,
        "fully eligible dictionary-domain group-by must report {FULL_STRING_FALLBACK_ROWS_METRIC} == 0, got {fallback_rows}"
    );

    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        let profile = QueryProfile::new();
        profile.fold_root(fused_plan);
        drop(profile);
    });
    let counters = recorder.snapshot().counters;
    assert_eq!(
        sum_recorder_profile_metric(&counters, CODE_DOMAIN_ROWS_METRIC),
        code_domain_rows,
        "QueryProfile must fold {CODE_DOMAIN_ROWS_METRIC} faithfully: {counters:?}"
    );
    assert_eq!(
        sum_recorder_profile_metric(&counters, DEFERRED_MATERIALIZATIONS_METRIC),
        deferred_mats,
        "QueryProfile must fold {DEFERRED_MATERIALIZATIONS_METRIC} faithfully: {counters:?}"
    );
}

/// Verifies typed lowering for `UPPER(val)` over the cross-slice dictionary
/// fixture, asserting exact results and code-domain/deferred-materialization metrics.
///
/// # Panics
///
/// Panics if execution fails, results diverge, or work counts disagree.
async fn assert_cross_slice_upper_lowering(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
) {
    let upper_sql = "SELECT UPPER(val) AS uk, COUNT(*) AS cnt, MIN(val) AS min_raw FROM t WHERE keep = true GROUP BY UPPER(val)";
    let (upper_plan, upper_batches) =
        execute_multi_file_sql(warehouse, tenant, schema, files, upper_sql, true)
            .await
            .expect("execute fused UPPER dictionary-group plan");
    assert_eq!(
        collect_sorted_key_count_min(&upper_batches),
        vec![
            (None, 1, None),
            (Some("A".to_owned()), 3, Some("A".to_owned())),
            (Some("B".to_owned()), 1, Some("b".to_owned())),
        ],
        "UPPER(val) grouped query must produce exact multiset"
    );
    assert!(
        sum_plan_count_metric(upper_plan.as_ref(), CODE_DOMAIN_ROWS_METRIC) > 0,
        "UPPER(val) typed lowering must report {CODE_DOMAIN_ROWS_METRIC} > 0"
    );
    assert!(
        sum_plan_count_metric(upper_plan.as_ref(), DEFERRED_MATERIALIZATIONS_METRIC) > 0,
        "UPPER(val) typed lowering must report {DEFERRED_MATERIALIZATIONS_METRIC} > 0"
    );
    assert_eq!(
        sum_plan_count_metric(upper_plan.as_ref(), FULL_STRING_FALLBACK_ROWS_METRIC),
        0,
        "UPPER(val) on eligible dictionaries must report {FULL_STRING_FALLBACK_ROWS_METRIC} == 0"
    );
}

/// Real-file seam proof for Acceptance 3.3 and REQ-011:
///
/// 1. Writes two real `WYRD_2026_12_0` Vortex files with filtered-out repeats
///    so both admit sorted front-coded `DictLayout`s:
///    - File 1: `["A", "a"]` (selected: `A`, `a`, `NULL`).
///    - File 2: `["a", "b"]` (selected: `a`, `b`).
/// 2. Pre-query asserts both files' real dictionary value orders, that `"a"`
///    has different codes across slices (`1` vs `0`), and that code `0` denotes
///    different values across slices (`"A"` vs `"a"`).
/// 3. Executes `SELECT LOWER(val) AS k, COUNT(*) AS c, MIN(val) AS m FROM t
///    WHERE keep = true GROUP BY LOWER(val)` through `fuse_vortex_plans` and
///    asserts exact multiset `{(NULL, 1, NULL), ("a", 3, "A"), ("b", 1, "b")}`.
/// 4. Asserts REQ-011 work counts: `code_domain_rows > 0`,
///    `deferred_materializations > 0`, and `full_string_fallback_rows == 0`,
///    folded faithfully through `QueryProfile`.
/// 5. Repeats with a different eligible expression (`UPPER(val)`) to prove
///    typed lowering rather than SQL-string matching.
///
/// # Panics
///
/// Panics if either file fails to emit a real dictionary, if cross-slice code
/// order invariants do not hold, if SQL results diverge, or if REQ-011
/// code-domain / deferred-materialization work counts are missing.
#[tokio::test]
async fn dictionary_group_cross_slice_lower_count_min_and_work_counts() {
    let _work_diag = super::profile::enable_work_diagnostics_for_test().await;
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let (schema, files) = prepare_cross_slice_dict_files(&fixture, tenant).await;

    let sql = "SELECT LOWER(val) AS k, COUNT(*) AS c, MIN(val) AS m FROM t WHERE keep = true GROUP BY LOWER(val)";
    let (_baseline_plan, baseline_batches) = execute_multi_file_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&schema),
        files.clone(),
        sql,
        false,
    )
    .await
    .expect("execute baseline DataFusion plan");
    let (fused_plan, fused_batches) = execute_multi_file_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&schema),
        files.clone(),
        sql,
        true,
    )
    .await
    .expect("execute fused dictionary-group plan");

    let expected = vec![
        (None, 1, None),
        (Some("a".to_owned()), 3, Some("A".to_owned())),
        (Some("b".to_owned()), 1, Some("b".to_owned())),
    ];
    assert_eq!(
        collect_sorted_key_count_min(&baseline_batches),
        expected,
        "DataFusion baseline must produce expected multiset"
    );
    assert_eq!(
        collect_sorted_key_count_min(&fused_batches),
        expected,
        "fused dictionary-domain execution must match expected multiset"
    );

    assert_cross_slice_lower_work_counts(fused_plan.as_ref());
    assert_cross_slice_upper_lowering(Arc::clone(&fixture.warehouse), tenant, schema, files).await;
}

/// Real-file seam proof for REQ-011 full-string fallback accounting:
///
/// Writes a high-NDV string column (`NDV/rows = 1.0 > 0.65`) that the real
/// writer persists as flat strings (no `DictLayout`), executes the same
/// `LOWER(val)` + `COUNT(*)` + `MIN(val)` query, asserts exact parity with
/// DataFusion baseline, and asserts `full_string_fallback_rows > 0` with
/// `code_domain_rows == 0`.
///
/// # Panics
///
/// Panics if the high-NDV fixture unexpectedly emits a `DictLayout`, if SQL
/// results disagree, or if `full_string_fallback_rows` is not recorded.
#[tokio::test]
async fn dictionary_group_flat_string_fallback_reports_fallback_rows() {
    let _work_diag = super::profile::enable_work_diagnostics_for_test().await;
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();

    let owned_strings: Vec<String> = (0..24).map(|i| format!("UniqueVal_{i:02}")).collect();
    let rows: Vec<(bool, Option<&str>)> = owned_strings
        .iter()
        .enumerate()
        .map(|(i, s)| (i % 2 == 0, Some(s.as_str())))
        .collect();
    let batch = build_keep_val_batch(1_700_000_010_000_000, &rows, "keep", "val");
    let file_bytes = write_two_layer_vortex(&batch, tenant, "dict-group-flat-fallback");

    // Pre-query assertion: high-NDV file must NOT be dictionary-encoded.
    let opened = oracle_vortex_session()
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(file_bytes.to_vec()))
        .expect("open high-NDV Vortex file");
    let root_children = opened
        .footer()
        .layout()
        .children()
        .expect("root layout children");
    assert!(
        find_dict_layout(&root_children[2])
            .expect("traverse col layout")
            .is_none(),
        "high-NDV fixture (NDV/rows == 1.0) must persist as flat strings, not DictLayout"
    );

    let rel = "tenant/dict_group_flat_fallback.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel), file_bytes.clone().into())
        .await
        .expect("put flat fallback file");
    let files = vec![(rel.to_owned(), file_bytes.len())];
    let sql = "SELECT LOWER(val) AS k, COUNT(*) AS c, MIN(val) AS m FROM t WHERE keep = true GROUP BY LOWER(val)";

    let (_baseline_plan, baseline_batches) = execute_multi_file_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        batch.schema(),
        files.clone(),
        sql,
        false,
    )
    .await
    .expect("execute baseline on flat strings");
    let (fused_plan, fused_batches) = execute_multi_file_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        batch.schema(),
        files,
        sql,
        true,
    )
    .await
    .expect("execute fused on flat strings");

    assert_eq!(
        collect_sorted_key_count_min(&fused_batches),
        collect_sorted_key_count_min(&baseline_batches),
        "flat-string fallback must match DataFusion baseline"
    );
    let fallback_rows =
        sum_plan_count_metric(fused_plan.as_ref(), FULL_STRING_FALLBACK_ROWS_METRIC);
    let code_domain_rows = sum_plan_count_metric(fused_plan.as_ref(), CODE_DOMAIN_ROWS_METRIC);
    assert!(
        fallback_rows > 0,
        "non-dictionary flat-string input must report {FULL_STRING_FALLBACK_ROWS_METRIC} > 0, got {fallback_rows}"
    );
    assert_eq!(
        code_domain_rows, 0,
        "non-dictionary flat-string input must report {CODE_DOMAIN_ROWS_METRIC} == 0, got {code_domain_rows}"
    );
}

/// Writes a fallible-cast dictionary test file, asserts `"not_an_int"` resides
/// in the persisted `DictLayout`, uploads it, and returns `(schema, files)`.
///
/// # Panics
///
/// Panics if the `DictLayout` lacks `"not_an_int"` or upload fails.
async fn write_fallible_dict_file(
    fixture: &RealFileFixture,
    tenant: DataTenantId,
    base_ts: i64,
    rows: &[(bool, Option<&str>)],
    label: &str,
    rel_path: &str,
) -> (SchemaRef, Vec<(String, usize)>) {
    let batch = build_keep_val_batch(base_ts, rows, "keep", "val");
    let bytes = write_two_layer_vortex(&batch, tenant, label);
    let dict = inspect_real_dict_values(&bytes, 2, label).await;
    assert!(
        dict.iter().any(|v| v.as_deref() == Some("not_an_int")),
        "{label}: fallible value must reside in the real DictLayout: {dict:?}"
    );
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel_path), bytes.clone().into())
        .await
        .expect("put fallible dict file");
    (batch.schema(), vec![(rel_path.to_owned(), bytes.len())])
}

/// Verifies Case A of fallible-expression semantics: `"not_an_int"` lives in
/// the dictionary only on unselected (`keep = false`) rows, so both baseline
/// and fused execution succeed in the dictionary code domain.
///
/// # Panics
///
/// Panics if execution fails, results disagree, or code-domain rows are zero.
async fn assert_unselected_fallible_succeeds(
    fixture: &RealFileFixture,
    tenant: DataTenantId,
    sql: &str,
) {
    let (schema, unselected_files) = write_fallible_dict_file(
        fixture,
        tenant,
        1_700_000_020_000_000,
        &[
            (true, Some("10")),
            (true, Some("20")),
            (true, Some("10")),
            (false, Some("not_an_int")),
            (false, Some("not_an_int")),
            (false, Some("10")),
            (false, Some("20")),
        ],
        "dict-fallible-unselected",
        "tenant/dict_fallible_unselected.vortex",
    )
    .await;

    let (_, baseline_ok) = execute_multi_file_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&schema),
        unselected_files.clone(),
        sql,
        false,
    )
    .await
    .expect("baseline DataFusion must succeed when fallible value is unselected");
    let (fused_ok_plan, fused_ok) = execute_multi_file_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        schema,
        unselected_files,
        sql,
        true,
    )
    .await
    .expect("fused dictionary-domain plan must succeed when fallible value is unselected");
    let expected_ok = vec![(Some(10), 2), (Some(20), 1)];
    assert_eq!(collect_sorted_int_count(&baseline_ok), expected_ok);
    assert_eq!(collect_sorted_int_count(&fused_ok), expected_ok);
    let unselected_code_rows =
        sum_plan_count_metric(fused_ok_plan.as_ref(), CODE_DOMAIN_ROWS_METRIC);
    assert!(
        unselected_code_rows > 0,
        "unselected-fallible CAST success must execute in the dictionary code domain ({CODE_DOMAIN_ROWS_METRIC} > 0), got {unselected_code_rows}"
    );
}

/// Verifies Case B of fallible-expression semantics: `"not_an_int"` is on a
/// selected (`keep = true`) row, so both baseline and fused execution fail
/// with a cast error naming `"not_an_int"`.
///
/// # Panics
///
/// Panics if either execution succeeds or fails without naming `"not_an_int"`.
async fn assert_selected_fallible_errors(
    fixture: &RealFileFixture,
    tenant: DataTenantId,
    sql: &str,
) {
    let (schema, selected_files) = write_fallible_dict_file(
        fixture,
        tenant,
        1_700_000_030_000_000,
        &[
            (true, Some("10")),
            (true, Some("not_an_int")),
            (false, Some("10")),
            (false, Some("10")),
            (false, Some("not_an_int")),
            (false, Some("not_an_int")),
        ],
        "dict-fallible-selected",
        "tenant/dict_fallible_selected.vortex",
    )
    .await;

    let baseline_err = execute_multi_file_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&schema),
        selected_files.clone(),
        sql,
        false,
    )
    .await
    .expect_err("baseline DataFusion must fail when fallible value is selected");
    let fused_err = execute_multi_file_sql(
        Arc::clone(&fixture.warehouse),
        tenant,
        schema,
        selected_files,
        sql,
        true,
    )
    .await
    .expect_err("fused dictionary-domain plan must fail when fallible value is selected");

    let baseline_msg = baseline_err.to_string();
    let fused_msg = fused_err.to_string();
    assert!(
        baseline_msg.contains("not_an_int") && fused_msg.contains("not_an_int"),
        "both baseline and fused errors must report the invalid cast value: baseline={baseline_msg:?} fused={fused_msg:?}"
    );
}

/// Real-file seam proof for Acceptance 3.3 fallible-expression semantics:
///
/// Uses the same predicate (`WHERE keep = true`) and fallible operation
/// (`CAST(val AS INT)` in `GROUP BY`) across two real dictionary-encoded files:
/// - **Unselected invalid**: `"not_an_int"` appears in the real `DictLayout`
///   only on rows where `keep = false`. Both DataFusion baseline and
///   `fuse_vortex_plans` MUST succeed with identical multiset results (proving
///   dictionary transforms evaluate only live/selected codes).
/// - **Selected invalid**: `"not_an_int"` appears on a row where `keep = true`.
///   Both DataFusion baseline and `fuse_vortex_plans` MUST fail with the
///   DataFusion cast error (proving deferral never hides a required error).
///
/// # Panics
///
/// Panics if either fixture fails to create a real `DictLayout`, if unselected
/// invalid rows fail, or if selected invalid rows succeed or diverge from
/// DataFusion's error behavior.
#[tokio::test]
async fn dictionary_group_fallible_expression_unselected_succeeds_selected_errors() {
    let _work_diag = super::profile::enable_work_diagnostics_for_test().await;
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let sql = "SELECT CAST(val AS INT) AS k, COUNT(*) AS c FROM t WHERE keep = true GROUP BY CAST(val AS INT)";

    assert_unselected_fallible_succeeds(&fixture, tenant, sql).await;
    assert_selected_fallible_errors(&fixture, tenant, sql).await;
}

/// Probes `buckets` for an exact byte-equal `HashedGermanStr` slot, inserting
/// `key` into a new slot when no existing entry matches.
///
/// # Panics
///
/// Panics if `GroupKey::try_eq_key` returns an error.
fn probe_or_insert_forced_hash_key(
    key: HashedGermanStr,
    store: &StrStore<'_>,
    hasher: &LocalByteHasher,
    cmp_scratch: &mut crate::oracle::vortex_engine::german_str::StrComparisonScratch,
    keys: &mut Vec<HashedGermanStr>,
    buckets: &mut HashMap<u64, Vec<usize>>,
) -> (usize, bool) {
    let h = key.hash_key(store, hasher);
    let entry = buckets.entry(h).or_default();
    if let Some(&slot) = entry
        .iter()
        .find(|&&slot| keys[slot].try_eq_key(key, store, cmp_scratch).expect("eq"))
    {
        return (slot, false);
    }
    let slot = keys.len();
    keys.push(key);
    entry.push(slot);
    (slot, true)
}

/// Unit proof for Acceptance 3.3 value-identity collision safety:
///
/// Constructs distinct inline (`<= 12 B`) and out-of-line arena (`> 12 B`,
/// identical 4-byte prefix and identical byte length) `HashedGermanStr` keys
/// with an identical forced 64-bit hash and verifies that `GroupKey::hash_key`,
/// `GroupKey::eq_key`, and a hash-bucketed `HashTable`-style lookup keep every
/// distinct byte string in its own slot under exact byte comparison.
///
/// # Panics
///
/// Panics if a forced 64-bit hash collision treats distinct byte strings as
/// equal or merges them into the same slot.
#[test]
fn dictionary_group_value_identity_forced_hash_collision_stays_distinct() {
    const FORCED_HASH: u64 = 0xdead_beef_cafe_babe;

    let mut arena = StrArena::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    let inline_a = HashedGermanStr::new(
        GermanStr::from_bytes_in_arena(b"alpha", &mut arena),
        FORCED_HASH,
    );
    let inline_b = HashedGermanStr::new(
        GermanStr::from_bytes_in_arena(b"beta", &mut arena),
        FORCED_HASH,
    );
    let long_a = HashedGermanStr::new(
        GermanStr::from_bytes_in_arena(b"same_prefix_collision_A", &mut arena),
        FORCED_HASH,
    );
    let long_b = HashedGermanStr::new(
        GermanStr::from_bytes_in_arena(b"same_prefix_collision_B", &mut arena),
        FORCED_HASH,
    );

    let store = StrStore::single(&[], arena.as_slice());
    let mut cmp_scratch = crate::oracle::vortex_engine::german_str::StrComparisonScratch::default();
    for key in [inline_a, inline_b, long_a, long_b] {
        assert_eq!(key.hash_key(&store, &hasher), FORCED_HASH);
        assert!(
            key.try_eq_key(key, &store, &mut cmp_scratch).expect("eq"),
            "key must equal itself"
        );
    }

    for (lhs, rhs) in [
        (inline_a, inline_b),
        (long_a, long_b),
        (inline_a, long_a),
        (inline_b, long_b),
    ] {
        assert!(!lhs.try_eq_key(rhs, &store, &mut cmp_scratch).expect("eq"));
    }

    let mut keys: Vec<HashedGermanStr> = Vec::new();
    let mut buckets: HashMap<u64, Vec<usize>> = HashMap::new();
    let probe =
        |k: HashedGermanStr,
         keys: &mut Vec<HashedGermanStr>,
         buckets: &mut HashMap<u64, Vec<usize>>,
         scratch: &mut crate::oracle::vortex_engine::german_str::StrComparisonScratch| {
            probe_or_insert_forced_hash_key(k, &store, &hasher, scratch, keys, buckets)
        };

    let (slot_ia, ins_ia) = probe(inline_a, &mut keys, &mut buckets, &mut cmp_scratch);
    let (slot_ib, ins_ib) = probe(inline_b, &mut keys, &mut buckets, &mut cmp_scratch);
    let (slot_la, ins_la) = probe(long_a, &mut keys, &mut buckets, &mut cmp_scratch);
    let (slot_lb, ins_lb) = probe(long_b, &mut keys, &mut buckets, &mut cmp_scratch);
    assert!(ins_ia && ins_ib && ins_la && ins_lb);

    assert_eq!(
        probe(inline_a, &mut keys, &mut buckets, &mut cmp_scratch),
        (slot_ia, false)
    );
    assert_eq!(
        probe(inline_b, &mut keys, &mut buckets, &mut cmp_scratch),
        (slot_ib, false)
    );
    assert_eq!(
        probe(long_a, &mut keys, &mut buckets, &mut cmp_scratch),
        (slot_la, false)
    );
    assert_eq!(
        probe(long_b, &mut keys, &mut buckets, &mut cmp_scratch),
        (slot_lb, false)
    );

    assert_eq!(
        keys.len(),
        4,
        "all four distinct strings must remain distinct despite identical 64-bit hash"
    );
    assert_eq!(buckets[&FORCED_HASH].len(), 4);
}

/// Executes `sql` against `RealHotVortexMultiTable` with `fuse_vortex_plans`
/// under a caller-supplied [`MemoryPool`] and `target_partitions`.
async fn execute_fused_multi_file_sql_with_pool(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
    sql: &str,
    pool: Arc<dyn MemoryPool>,
    target_partitions: usize,
) -> DataFusionResult<(Arc<dyn ExecutionPlan>, Vec<RecordBatch>)> {
    let ctx = SessionContext::new();
    let table = Arc::new(RealHotVortexMultiTable {
        schema,
        warehouse,
        tenant,
        files,
        cache_writes: true,
    });
    ctx.register_table("t", table)?;
    let df = ctx.sql(sql).await?;
    let baseline_plan = df.create_physical_plan().await?;
    let plan = fuse_vortex_plans(baseline_plan);

    let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
    bind_plan_attempt_context(
        plan.as_ref(),
        Some(grant.cancellation.clone()),
        Some(Arc::clone(&pool)),
    );
    let session_cfg = SessionConfig::new().with_target_partitions(target_partitions);
    let task_ctx = bind_test_session(session_cfg, pool, grant);
    let batches = collect(Arc::clone(&plan), task_ctx).await?;
    Ok((plan, batches))
}

/// Writes two real two-layer Vortex files holding 200 disjoint ~128-byte keys
/// each (400 total), asserts both persist real `DictLayout`s of size 200,
/// uploads them, and returns `(schema, files)`.
///
/// # Panics
///
/// Panics if either file fails to emit a 200-entry `DictLayout` or upload fails.
async fn prepare_disjoint_long_key_dict_files(
    fixture: &RealFileFixture,
    tenant: DataTenantId,
) -> (SchemaRef, Vec<(String, usize)>) {
    let keys_f1: Vec<String> = (0..200)
        .map(|i| format!("file1_group_{i:04}_{}", "a".repeat(110)))
        .collect();
    let keys_f2: Vec<String> = (0..200)
        .map(|i| format!("file2_group_{i:04}_{}", "b".repeat(110)))
        .collect();

    let rows_f1: Vec<(bool, Option<&str>)> = keys_f1
        .iter()
        .flat_map(|s| {
            [
                (true, Some(s.as_str())),
                (false, Some(s.as_str())),
                (false, Some(s.as_str())),
            ]
        })
        .collect();
    let rows_f2: Vec<(bool, Option<&str>)> = keys_f2
        .iter()
        .flat_map(|s| {
            [
                (true, Some(s.as_str())),
                (false, Some(s.as_str())),
                (false, Some(s.as_str())),
            ]
        })
        .collect();

    let batch1 = build_keep_val_batch(1_700_000_040_000_000, &rows_f1, "keep", "val");
    let batch2 = build_keep_val_batch(1_700_000_050_000_000, &rows_f2, "keep", "val");
    let file1_bytes = write_two_layer_vortex(&batch1, tenant, "dict-mem-pressure-1");
    let file2_bytes = write_two_layer_vortex(&batch2, tenant, "dict-mem-pressure-2");

    let dict1 = inspect_real_dict_values(&file1_bytes, 2, "mem-pressure-f1").await;
    let dict2 = inspect_real_dict_values(&file2_bytes, 2, "mem-pressure-f2").await;
    assert_eq!(dict1.len(), 200);
    assert_eq!(dict2.len(), 200);

    let rel1 = "tenant/dict_mem_pressure_1.vortex";
    let rel2 = "tenant/dict_mem_pressure_2.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel1), file1_bytes.clone().into())
        .await
        .expect("put file1");
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel2), file2_bytes.clone().into())
        .await
        .expect("put file2");

    let files = vec![
        (rel1.to_owned(), file1_bytes.len()),
        (rel2.to_owned(), file2_bytes.len()),
    ];
    (batch1.schema(), files)
}

/// REQ-004 bounded multi-file `GreedyMemoryPool` pressure proof for Journey 3.3:
///
/// 1. Writes two real `WYRD_2026_12_0` dictionary-encoded Vortex files with
///    large disjoint sets of long string groups (200 distinct 128-byte keys
///    per file, 400 total merged groups).
/// 2. Runs sequentially (`target_partitions = 1`) so file 1 completes and hands
///    off to `final_acc` before file 2 starts: asserts multi-file peak live
///    reservation strictly exceeds single-file peak (proving `FusedReservation`
///    is carried across handoff and `final_acc` remains charged across files
///    through emission) and settles back to `0`.
/// 3. Runs with a bounded `GreedyMemoryPool` sized above single-file peak but
///    below the retained multi-file merged peak: asserts typed
///    `DataFusionError::ResourcesExhausted` refusal and eventual `0`-byte
///    settlement.
///
/// # Panics
///
/// Panics if either file fails to persist a real `DictLayout`, if retained
/// multi-file charges do not exceed single-file charges, if tight merged pool
/// fails to refuse with `ResourcesExhausted`, or if any pool fails to settle
/// to `0` bytes.
#[tokio::test]
async fn dictionary_group_multi_file_memory_reservation_pressure_and_settlement() {
    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let (schema, files) = prepare_disjoint_long_key_dict_files(&fixture, tenant).await;
    let sql = "SELECT LOWER(val) AS k, COUNT(*) AS c, MIN(val) AS m FROM t WHERE keep = true GROUP BY LOWER(val)";

    let single_pool = Arc::new(PeakTrackingMemoryPool::new(64 * 1024 * 1024));
    let (_, single_batches) = execute_fused_multi_file_sql_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&schema),
        vec![files[0].clone()],
        sql,
        Arc::clone(&single_pool) as Arc<dyn MemoryPool>,
        1,
    )
    .await
    .expect("single-file dict group must succeed");
    assert_eq!(collect_sorted_key_count_min(&single_batches).len(), 200);
    let single_peak = single_pool.peak_reserved();
    assert!(
        single_peak > 4096,
        "single-file dict group must charge accumulator memory beyond 4096 B floor, got {single_peak}"
    );
    assert_eq!(single_pool.reserved(), 0);

    let multi_pool = Arc::new(PeakTrackingMemoryPool::new(64 * 1024 * 1024));
    let (_, multi_batches) = execute_fused_multi_file_sql_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&schema),
        files.clone(),
        sql,
        Arc::clone(&multi_pool) as Arc<dyn MemoryPool>,
        1,
    )
    .await
    .expect("multi-file dict group with ample pool must succeed");
    assert_eq!(
        collect_sorted_key_count_min(&multi_batches).len(),
        400,
        "all 400 disjoint groups across both files must be emitted"
    );
    let multi_peak = multi_pool.peak_reserved();
    assert!(
        multi_peak > single_peak,
        "multi-file disjoint groups must retain live merged charges above single-file peak (multi={multi_peak} B, single={single_peak} B)"
    );
    assert_eq!(
        multi_pool.reserved(),
        0,
        "ample multi-file pool must settle to 0 bytes after completion"
    );

    let tight_limit = single_peak + (multi_peak - single_peak) / 2;
    let tight_pool = Arc::new(PeakTrackingMemoryPool::new(tight_limit));
    let err = execute_fused_multi_file_sql_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        schema,
        files,
        sql,
        Arc::clone(&tight_pool) as Arc<dyn MemoryPool>,
        1,
    )
    .await
    .expect_err("tight pool below multi-file merged state must refuse");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted when merged state exceeds pool, got {err:?}"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "tight pool must settle to 0 bytes after refusal"
    );
}

/// Walks an `ExecutionPlan` tree to find the first [`FusedDictGroupExec`].
fn find_fused_dict_group_exec(
    plan: &Arc<dyn ExecutionPlan>,
) -> Option<&crate::oracle::fused::FusedDictGroupExec> {
    if let Some(exec) = plan.downcast_ref::<crate::oracle::fused::FusedDictGroupExec>() {
        return Some(exec);
    }
    for child in plan.children() {
        if let Some(found) = find_fused_dict_group_exec(child) {
            return Some(found);
        }
    }
    None
}

/// Returns `true` when `plan` contains a `ProjectionExec` whose subtree
/// directly contains a [`FusedDictGroupExec`] (proving Q34 Top-K pushdown
/// traversed `ProjectionExec` and preserved it above the fused operator).
fn has_projection_over_fused_dict_group(plan: &Arc<dyn ExecutionPlan>) -> bool {
    if let Some(proj) = plan.downcast_ref::<datafusion::physical_plan::projection::ProjectionExec>()
        && find_fused_dict_group_exec(proj.input()).is_some()
    {
        return true;
    }
    plan.children()
        .into_iter()
        .any(has_projection_over_fused_dict_group)
}

/// Extracts `(url, count)` pairs and total emitted UTF-8 buffer byte length
/// from `(Utf8, Int64)` batches while preserving exact row order.
///
/// # Panics
///
/// Panics if column 0 is not `StringArray` or column 1 is not `Int64Array`.
fn collect_ordered_url_counts(batches: &[RecordBatch]) -> (Vec<(String, i64)>, usize) {
    let mut rows = Vec::new();
    let mut emitted_str_bytes = 0_usize;
    for b in batches {
        let urls = b
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("url");
        let cnts = b
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c");
        emitted_str_bytes += urls.value_data().len();
        for r in 0..b.num_rows() {
            rows.push((urls.value(r).to_owned(), cnts.value(r)));
        }
    }
    (rows, emitted_str_bytes)
}

/// Writes two real Vortex files for Q33/Q34 with 150 distinct 120-byte URLs
/// (top 15 strictly distinct counts) and returns `(schema, files, expected_top10)`.
///
/// # Panics
///
/// Panics if writing or uploading either file fails.
async fn prepare_q33_q34_url_files(
    fixture: &RealFileFixture,
    tenant: DataTenantId,
) -> (SchemaRef, Vec<(String, usize)>, Vec<(String, i64)>) {
    let urls: Vec<String> = (0..150_usize)
        .map(|i| format!("https://example.com/q33-q34/url/{i:04}/{}", "u".repeat(80)))
        .collect();
    let mut rows_f1: Vec<(bool, Option<&str>)> = Vec::new();
    let mut rows_f2: Vec<(bool, Option<&str>)> = Vec::new();
    let mut oracle: HashMap<String, i64> = HashMap::new();
    for (i, url) in urls.iter().enumerate() {
        let c1 = if i < 15 { 30 - i } else { 1 };
        let c2 = if i < 15 { 20 - i } else { 1 };
        for _ in 0..c1 {
            rows_f1.push((true, Some(url.as_str())));
        }
        for _ in 0..c2 {
            rows_f2.push((true, Some(url.as_str())));
        }
        *oracle.entry(url.clone()).or_insert(0) += i64::try_from(c1 + c2).expect("count fits i64");
    }
    let mut expected_ordered: Vec<(String, i64)> = oracle.into_iter().collect();
    expected_ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let expected_top10 = expected_ordered[..10].to_vec();

    let batch1 = build_keep_val_batch(1_700_000_060_000_000, &rows_f1, "keep", "url");
    let batch2 = build_keep_val_batch(1_700_000_070_000_000, &rows_f2, "keep", "url");
    let schema = batch1.schema();
    let bytes1 = write_two_layer_vortex(&batch1, tenant, "q33-q34-part1");
    let bytes2 = write_two_layer_vortex(&batch2, tenant, "q33-q34-part2");

    let rel1 = "data/q33_q34_part1.vortex";
    let rel2 = "data/q33_q34_part2.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel1), bytes1.clone().into())
        .await
        .expect("put part1");
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel2), bytes2.clone().into())
        .await
        .expect("put part2");
    let files = vec![
        (rel1.to_owned(), bytes1.len()),
        (rel2.to_owned(), bytes2.len()),
    ];
    (schema, files, expected_top10)
}

/// Verifies Q33 dictionary Top-K pushdown, bounded 10-row emission, exact
/// ordered parity, bounded string materialization, and 0-byte pool settlement.
///
/// # Panics
///
/// Panics if Q33 fails, Top-K metadata disagrees, output differs, or pool leaks.
async fn assert_q33_dict_top_k(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
    expected_top10: &[(String, i64)],
) {
    use crate::oracle::fused::dictionary::countwalk::DictTopKSpec;
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let q33_sql = "SELECT url, COUNT(*) AS c FROM t GROUP BY url ORDER BY c DESC LIMIT 10";
    let q33_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 * 1024 * 1024,
    ))));
    let (q33_plan, q33_batches) = execute_fused_multi_file_sql_with_pool(
        warehouse,
        tenant,
        schema,
        files,
        q33_sql,
        Arc::clone(&q33_pool) as Arc<dyn MemoryPool>,
        2,
    )
    .await
    .expect("Q33 must succeed");
    let q33_exec =
        find_fused_dict_group_exec(&q33_plan).expect("Q33 plan must contain FusedDictGroupExec");
    assert_eq!(
        q33_exec.spec().output_mode,
        crate::oracle::fused::spec::AggregateOutputMode::Final,
        "Q33 multi-partition SQL must push Top-K into completed Final mode"
    );
    assert_eq!(
        q33_exec.top_k(),
        Some(DictTopKSpec {
            limit: 10,
            count_agg_idx: 0,
            key_tie_break: None,
        }),
        "Q33 must push exact DictTopKSpec(limit=10, count_agg_idx=0, key_tie_break=None)"
    );
    assert_eq!(
        q33_exec.metrics().and_then(|m| m.output_rows()),
        Some(10),
        "FusedDictGroupExec itself must emit only 10 rows into Arrow before outer SortExec"
    );
    let (q33_actual, q33_emitted_str_bytes) = collect_ordered_url_counts(&q33_batches);
    assert_eq!(
        q33_actual.as_slice(),
        expected_top10,
        "Q33 output must match oracle in exact ORDER BY c DESC order"
    );
    let expected_top10_str_bytes: usize = expected_top10.iter().map(|(u, _)| u.len()).sum();
    assert_eq!(
        q33_emitted_str_bytes, expected_top10_str_bytes,
        "Q33 must materialize only the 10 winning strings"
    );
    assert_eq!(q33_pool.reserved(), 0);
}

/// Verifies Q34 Top-K pushdown through `ProjectionExec`, exact ordered output,
/// bounded string materialization, and 0-byte pool settlement.
///
/// # Panics
///
/// Panics if `ProjectionExec` is missing above `FusedDictGroupExec`, Top-K
/// metadata disagrees, output differs, or pool leaks.
async fn assert_q34_dict_top_k(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
    expected_top10: &[(String, i64)],
) {
    use crate::oracle::fused::dictionary::countwalk::DictTopKSpec;
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let q34_sql = "SELECT 1, url, COUNT(*) AS c FROM t GROUP BY 1, url ORDER BY c DESC LIMIT 10";
    let q34_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 * 1024 * 1024,
    ))));
    let (q34_plan, q34_batches) = execute_fused_multi_file_sql_with_pool(
        warehouse,
        tenant,
        schema,
        files,
        q34_sql,
        Arc::clone(&q34_pool) as Arc<dyn MemoryPool>,
        2,
    )
    .await
    .expect("Q34 must succeed");
    assert!(
        has_projection_over_fused_dict_group(&q34_plan),
        "Q34 plan must retain ProjectionExec directly above FusedDictGroupExec"
    );
    let q34_exec =
        find_fused_dict_group_exec(&q34_plan).expect("Q34 plan must contain FusedDictGroupExec");
    assert_eq!(
        q34_exec.spec().output_mode,
        crate::oracle::fused::spec::AggregateOutputMode::Final,
        "Q34 multi-partition SQL must push Top-K into completed Final mode"
    );
    assert_eq!(
        q34_exec.top_k(),
        Some(DictTopKSpec {
            limit: 10,
            count_agg_idx: 0,
            key_tie_break: None,
        }),
        "Q34 must push exact DictTopKSpec(limit=10) through ProjectionExec"
    );
    assert_eq!(
        q34_exec.metrics().and_then(|m| m.output_rows()),
        Some(10),
        "Q34 FusedDictGroupExec itself must emit only 10 rows into Arrow before ProjectionExec/SortExec"
    );
    let mut q34_actual: Vec<(i64, String, i64)> = Vec::new();
    let mut q34_emitted_str_bytes = 0_usize;
    for b in &q34_batches {
        let ones = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("literal 1");
        let urls = b
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("url");
        let cnts = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c");
        q34_emitted_str_bytes += urls.value_data().len();
        for r in 0..b.num_rows() {
            q34_actual.push((ones.value(r), urls.value(r).to_owned(), cnts.value(r)));
        }
    }
    let expected_q34: Vec<(i64, String, i64)> = expected_top10
        .iter()
        .map(|(u, c)| (1, u.clone(), *c))
        .collect();
    let expected_top10_str_bytes: usize = expected_top10.iter().map(|(u, _)| u.len()).sum();
    assert_eq!(
        q34_actual, expected_q34,
        "Q34 output must match oracle in exact ORDER BY c DESC order"
    );
    assert_eq!(
        q34_emitted_str_bytes, expected_top10_str_bytes,
        "Q34 must materialize only the 10 winning strings"
    );
    assert_eq!(q34_pool.reserved(), 0);
}

/// Real-file SQL proof for Q33 (`SELECT url, COUNT(*) AS c ... ORDER BY c DESC LIMIT 10`)
/// and Q34 (`SELECT 1, url, COUNT(*) AS c ... GROUP BY 1, url ORDER BY c DESC LIMIT 10`):
///
/// 1. Asserts the executed `FusedDictGroupExec` carries the exact
///    `DictTopKSpec` (including through `ProjectionExec` for Q34 and in `Final`
///    mode across multiple files).
/// 2. Verifies exact ordered output against an independent oracle (preserving
///    `ORDER BY` order, NOT sorted lines).
/// 3. Verifies bounded string materialization and 0-byte pool settlement via
///    `oracle/fused/test_support::PeakTrackingPool`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q33_and_q34_real_sql_push_exact_dict_top_k_spec_and_preserve_order() {
    use crate::oracle::fused::dictionary::countwalk::DictTopKSpec;
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let (schema, files, expected_top10) = prepare_q33_q34_url_files(&fixture, tenant).await;

    assert_q33_dict_top_k(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&schema),
        files.clone(),
        &expected_top10,
    )
    .await;
    assert_q34_dict_top_k(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&schema),
        files.clone(),
        &expected_top10,
    )
    .await;

    let q34_tie_sql =
        "SELECT 1, url, COUNT(*) AS c FROM t GROUP BY 1, url ORDER BY c DESC, url ASC LIMIT 10";
    let q34_tie_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 * 1024 * 1024,
    ))));
    let (q34_tie_plan, _) = execute_fused_multi_file_sql_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        schema,
        files,
        q34_tie_sql,
        Arc::clone(&q34_tie_pool) as Arc<dyn MemoryPool>,
        2,
    )
    .await
    .expect("Q34 tie-break must succeed");
    let q34_tie_exec = find_fused_dict_group_exec(&q34_tie_plan)
        .expect("Q34 tie-break plan must contain FusedDictGroupExec");
    assert_eq!(
        q34_tie_exec.top_k(),
        Some(DictTopKSpec {
            limit: 10,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        }),
        "Q34 tie-break must remap secondary key sort through ProjectionExec"
    );
    assert_eq!(q34_tie_pool.reserved(), 0);
}

/// Writes the 1,200-URL fixture used by the large-offset dictionary Top-K test
/// and returns `(schema, files, expected_slice_1000_to_1010)`.
///
/// # Panics
///
/// Panics if writing or uploading the fixture file fails.
async fn prepare_large_offset_dict_file(
    fixture: &RealFileFixture,
    tenant: DataTenantId,
) -> (SchemaRef, Vec<(String, usize)>, Vec<(String, i64)>) {
    let urls: Vec<String> = (0..1_200_usize)
        .map(|i| format!("https://example.com/offset/url/{i:05}"))
        .collect();
    let mut rows: Vec<(bool, Option<&str>)> = Vec::with_capacity(2_400);
    let mut oracle: HashMap<String, i64> = HashMap::new();
    for (i, url) in urls.iter().enumerate() {
        let count = if i % 3 == 0 {
            3
        } else if i % 2 == 0 {
            2
        } else {
            1
        };
        for _ in 0..count {
            rows.push((true, Some(url.as_str())));
        }
        oracle.insert(url.clone(), i64::from(count));
    }
    let mut expected_ordered: Vec<(String, i64)> = oracle.into_iter().collect();
    expected_ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let batch = build_keep_val_batch(1_700_000_080_000_000, &rows, "keep", "url");
    let schema = batch.schema();
    let bytes = write_two_layer_vortex(&batch, tenant, "large-offset-dict");
    let rel = "data/large_offset_dict.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel), bytes.clone().into())
        .await
        .expect("put large_offset_dict");
    (
        schema,
        vec![(rel.to_owned(), bytes.len())],
        expected_ordered[1000..1010].to_vec(),
    )
}

/// Real-file SQL proof for large-offset dictionary Top-K
/// (`LIMIT 10 OFFSET 1000` -> retention bound `1010`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_offset_dict_sql_pushes_limit_plus_offset_retention_bound() {
    use crate::oracle::fused::dictionary::countwalk::DictTopKSpec;
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let (schema, files, expected_slice) = prepare_large_offset_dict_file(&fixture, tenant).await;

    let sql = "SELECT url, COUNT(*) AS c FROM t GROUP BY url ORDER BY c DESC, url ASC LIMIT 10 OFFSET 1000";
    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 * 1024 * 1024,
    ))));
    let (plan, batches) = execute_fused_multi_file_sql_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        schema,
        files,
        sql,
        Arc::clone(&pool) as Arc<dyn MemoryPool>,
        2,
    )
    .await
    .expect("large-offset dict SQL must succeed");

    let exec = find_fused_dict_group_exec(&plan)
        .expect("large-offset SQL must contain FusedDictGroupExec");
    assert_eq!(
        exec.spec().output_mode,
        crate::oracle::fused::spec::AggregateOutputMode::Final,
        "large-offset SQL must push Top-K into completed Final mode"
    );
    assert_eq!(
        exec.top_k(),
        Some(DictTopKSpec {
            limit: 1010,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        }),
        "LIMIT 10 OFFSET 1000 must push retention bound 1010 into FusedDictGroupExec"
    );
    assert_eq!(
        exec.metrics().and_then(|m| m.output_rows()),
        Some(1010),
        "large-offset FusedDictGroupExec itself must emit only 1010 rows into Arrow before outer SortExec/GlobalLimitExec"
    );

    let (actual, _) = collect_ordered_url_counts(&batches);
    assert_eq!(
        actual.as_slice(),
        expected_slice.as_slice(),
        "LIMIT 10 OFFSET 1000 output must match oracle slice 1000..1010 in exact order"
    );
    assert_eq!(pool.reserved(), 0);
}

/// Row tuple for Q28 (`key, avg_len, count, min_referer`) parity assertions.
type Q28Row = (Option<String>, Option<f64>, i64, Option<String>);

/// Row tuple for the full `LENGTH`/`OCTET_LENGTH` aggregate matrix assertions.
type LengthMatrixRow = (
    Option<String>,
    Option<f64>,
    Option<f64>,
    Option<i64>,
    Option<i64>,
    Option<i32>,
    Option<i32>,
    i64,
);

/// Writes the two-file Q28 referer fixture (ASCII, multi-byte UTF-8, empty
/// strings, and `NULL`s), uploads both files, and returns `(schema, files)`.
///
/// # Panics
///
/// Panics if writing or uploading either file fails.
async fn prepare_q28_referer_files(
    fixture: &RealFileFixture,
    tenant: DataTenantId,
) -> (SchemaRef, Vec<(String, usize)>) {
    let mut rows_f1: Vec<(bool, Option<&str>)> = Vec::new();
    let mut rows_f2: Vec<(bool, Option<&str>)> = Vec::new();

    for _ in 0..8 {
        rows_f1.push((true, Some("https://www.alpha.example/short/1")));
        rows_f2.push((true, Some("http://alpha.example/much/longer/path/22222")));
    }
    for _ in 0..6 {
        rows_f1.push((true, Some("https://www.café.example/über/日本語/a")));
        rows_f2.push((true, Some("https://café.example/résumé/🚀/bbbbbb")));
    }
    for _ in 0..7 {
        rows_f1.push((
            true,
            Some("https://www.gamma.example/very/long/segment/0123456789/abcdefghij"),
        ));
        rows_f2.push((
            true,
            Some("https://gamma.example/another/long/segment/0123456789/klmnopqrst"),
        ));
    }
    for _ in 0..2 {
        rows_f1.push((true, Some("https://tiny.example/x")));
        rows_f2.push((true, Some("https://tiny.example/yy")));
    }
    for _ in 0..5 {
        rows_f1.push((true, Some("http://delta.example/🌟🌟🌟/p")));
        rows_f2.push((true, Some("http://www.delta.example/🌟/qqqqqqq")));
    }
    for _ in 0..4 {
        rows_f1.push((true, Some("")));
        rows_f2.push((true, Some("")));
        rows_f1.push((true, None));
        rows_f2.push((true, None));
    }

    let batch1 = build_keep_val_batch(1_700_000_090_000_000, &rows_f1, "keep", "referer");
    let batch2 = build_keep_val_batch(1_700_000_095_000_000, &rows_f2, "keep", "referer");
    let schema = batch1.schema();
    let bytes1 = write_two_layer_vortex(&batch1, tenant, "q28-part1");
    let bytes2 = write_two_layer_vortex(&batch2, tenant, "q28-part2");

    let rel1 = "data/q28_part1.vortex";
    let rel2 = "data/q28_part2.vortex";
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel1), bytes1.clone().into())
        .await
        .expect("put q28 part1");
    fixture
        .warehouse
        .storage()
        .objects()
        .put(&ObjectPath::from(rel2), bytes2.clone().into())
        .await
        .expect("put q28 part2");
    let files = vec![
        (rel1.to_owned(), bytes1.len()),
        (rel2.to_owned(), bytes2.len()),
    ];
    (schema, files)
}

/// Extracts Q28 output rows `(k, AVG(LENGTH), COUNT(*), MIN(referer))` in order.
///
/// # Panics
///
/// Panics if Arrow column types do not match `(Utf8, Float64, Int64, Utf8)`.
fn extract_q28_rows(batches: &[RecordBatch]) -> Vec<Q28Row> {
    let mut out = Vec::new();
    for b in batches {
        let avgs = b
            .column(1)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("AVG(LENGTH) must be Float64");
        let cnts = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("COUNT(*) must be Int64");
        for r in 0..b.num_rows() {
            out.push((
                opt_str_at(b.column(0).as_ref(), r),
                (!avgs.is_null(r)).then(|| avgs.value(r)),
                cnts.value(r),
                opt_str_at(b.column(3).as_ref(), r),
            ));
        }
    }
    out
}

/// Executes Q28 on both baseline DataFusion and fused `FusedDictGroupExec`,
/// asserting fused selection, 0-byte pool settlement, and row-by-row parity.
///
/// # Panics
///
/// Panics if `FusedDictGroupExec` is not selected, pool retains bytes, or rows diverge.
async fn assert_q28_exact_parity(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
    q28_sql: &str,
) {
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let (_, ref_batches) = execute_multi_file_sql(
        Arc::clone(&warehouse),
        tenant,
        Arc::clone(&schema),
        files.clone(),
        q28_sql,
        false,
    )
    .await
    .expect("reference DataFusion Q28 must succeed");

    let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 * 1024 * 1024,
    ))));
    let (fused_plan, fused_batches) = execute_fused_multi_file_sql_with_pool(
        warehouse,
        tenant,
        schema,
        files,
        q28_sql,
        Arc::clone(&pool) as Arc<dyn MemoryPool>,
        2,
    )
    .await
    .expect("fused Q28 must succeed");

    assert!(
        find_fused_dict_group_exec(&fused_plan).is_some(),
        "Q28 plan must select FusedDictGroupExec, got:\n{}",
        datafusion::physical_plan::displayable(fused_plan.as_ref()).indent(true)
    );
    assert_eq!(
        pool.reserved(),
        0,
        "memory pool must settle to 0 after Q28 execution"
    );

    let ref_rows = extract_q28_rows(&ref_batches);
    let fused_rows = extract_q28_rows(&fused_batches);
    assert_eq!(ref_rows.len(), 3, "Q28 LIMIT 3 must return 3 rows");
    assert_eq!(fused_rows.len(), ref_rows.len());
    for (i, (f, r)) in fused_rows.iter().zip(ref_rows.iter()).enumerate() {
        assert_eq!(f.0, r.0, "Q28 row {i} key mismatch");
        assert_eq!(f.2, r.2, "Q28 row {i} count mismatch");
        assert_eq!(f.3, r.3, "Q28 row {i} MIN(referer) mismatch");
        match (f.1, r.1) {
            (Some(fv), Some(rv)) => assert!(
                (fv - rv).abs() <= 1e-12,
                "Q28 row {i} AVG(LENGTH) mismatch: fused={fv} vs ref={rv}"
            ),
            (None, None) => {}
            (fv, rv) => panic!("Q28 row {i} AVG(LENGTH) null mismatch: fused={fv:?} vs ref={rv:?}"),
        }
    }
}

/// Extracts rows from the full `LENGTH`/`OCTET_LENGTH` aggregate matrix query.
///
/// # Panics
///
/// Panics if Arrow column types disagree with the matrix projection schema.
fn extract_length_matrix_rows(batches: &[RecordBatch]) -> Vec<LengthMatrixRow> {
    let mut out = Vec::new();
    for b in batches {
        let avg_c = b
            .column(1)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("avg_c");
        let avg_b = b
            .column(2)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("avg_b");
        let sum_c = b
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum_c");
        let sum_b = b
            .column(4)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum_b");
        let min_c = b
            .column(5)
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("min_c");
        let max_b = b
            .column(6)
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("max_b");
        let cnt = b
            .column(7)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");
        for r in 0..b.num_rows() {
            out.push((
                opt_str_at(b.column(0).as_ref(), r),
                (!avg_c.is_null(r)).then(|| avg_c.value(r)),
                (!avg_b.is_null(r)).then(|| avg_b.value(r)),
                (!sum_c.is_null(r)).then(|| sum_c.value(r)),
                (!sum_b.is_null(r)).then(|| sum_b.value(r)),
                (!min_c.is_null(r)).then(|| min_c.value(r)),
                (!max_b.is_null(r)).then(|| max_b.value(r)),
                cnt.value(r),
            ));
        }
    }
    out
}

/// Executes the full `LENGTH`/`OCTET_LENGTH` matrix query and asserts exact
/// DataFusion parity plus `NULL`, empty-string, and multi-byte UTF-8 semantics.
///
/// # Panics
///
/// Panics if `FusedDictGroupExec` is not selected, results diverge, or edge
/// groups (`NULL`, `""`, multi-byte UTF-8) violate expected semantics.
async fn assert_length_matrix_parity(
    warehouse: Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    schema: SchemaRef,
    files: Vec<(String, usize)>,
) {
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let matrix_sql = "SELECT referer, \
                      AVG(LENGTH(referer)) AS avg_c, \
                      AVG(OCTET_LENGTH(referer)) AS avg_b, \
                      SUM(LENGTH(referer)) AS sum_c, \
                      SUM(OCTET_LENGTH(referer)) AS sum_b, \
                      MIN(LENGTH(referer)) AS min_c, \
                      MAX(OCTET_LENGTH(referer)) AS max_b, \
                      COUNT(*) AS cnt \
                      FROM t \
                      GROUP BY referer \
                      ORDER BY referer ASC NULLS LAST";

    let (_, ref_matrix_batches) = execute_multi_file_sql(
        Arc::clone(&warehouse),
        tenant,
        Arc::clone(&schema),
        files.clone(),
        matrix_sql,
        false,
    )
    .await
    .expect("reference DataFusion length matrix must succeed");

    let matrix_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
        64 * 1024 * 1024,
    ))));
    let (matrix_plan, fused_matrix_batches) = execute_fused_multi_file_sql_with_pool(
        warehouse,
        tenant,
        schema,
        files,
        matrix_sql,
        Arc::clone(&matrix_pool) as Arc<dyn MemoryPool>,
        2,
    )
    .await
    .expect("fused length matrix must succeed");

    assert!(
        find_fused_dict_group_exec(&matrix_plan).is_some(),
        "length matrix plan must select FusedDictGroupExec"
    );
    assert_eq!(matrix_pool.reserved(), 0);

    let ref_matrix = extract_length_matrix_rows(&ref_matrix_batches);
    let fused_matrix = extract_length_matrix_rows(&fused_matrix_batches);
    assert_eq!(
        fused_matrix, ref_matrix,
        "length matrix must match DataFusion row-for-row"
    );

    let null_row = fused_matrix
        .iter()
        .find(|r| r.0.is_none())
        .expect("NULL referer group must be present");
    assert_eq!(null_row.1, None);
    assert_eq!(null_row.2, None);
    assert_eq!(null_row.3, None);
    assert_eq!(null_row.4, None);
    assert_eq!(null_row.5, None);
    assert_eq!(null_row.6, None);
    assert_eq!(null_row.7, 8);

    let empty_row = fused_matrix
        .iter()
        .find(|r| r.0.as_deref() == Some(""))
        .expect("empty referer group must be present");
    assert_eq!(empty_row.1, Some(0.0));
    assert_eq!(empty_row.2, Some(0.0));
    assert_eq!(empty_row.3, Some(0));
    assert_eq!(empty_row.4, Some(0));
    assert_eq!(empty_row.5, Some(0));
    assert_eq!(empty_row.6, Some(0));
    assert_eq!(empty_row.7, 8);

    let utf8_row = fused_matrix
        .iter()
        .find(|r| r.0.as_deref() == Some("https://café.example/résumé/🚀/bbbbbb"))
        .expect("UTF-8 referer group must be present");
    assert!(
        utf8_row.1 < utf8_row.2 && utf8_row.3 < utf8_row.4,
        "multi-byte UTF-8 char_length must be strictly less than octet_length: {utf8_row:?}"
    );
}

/// Real-file SQL proof for Q28-shaped length-derived dictionary aggregate
/// riders on [`FusedDictGroupExec`]:
///
/// 1. Asserts `SELECT REGEXP_REPLACE(referer, '^https?://(?:www\.)?([^/]+)/.*$', '\1') AS k,
///    AVG(LENGTH(referer)) AS l, COUNT(*) AS c, MIN(referer) FROM t WHERE referer <> ''
///    GROUP BY k HAVING COUNT(*) > N ORDER BY l DESC LIMIT K` selects
///    `FusedDictGroupExec` (never falling back to `VortexAggregateExec`).
/// 2. Verifies exact row-by-row parity against ordinary DataFusion execution
///    across multi-file Vortex inputs containing ASCII URLs, multi-byte UTF-8
///    URLs (`char_length != octet_length`), empty strings, and `NULL`s.
/// 3. Verifies `AVG`/`SUM`/`MIN`/`MAX` of both `LENGTH` (`char_length`) and
///    `OCTET_LENGTH` (`byte_length`), `NULL` preservation when `count == 0`,
///    and `pool.reserved() == 0` on both normal completion and OOM refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q28_dict_length_rider_selects_fused_exec_and_matches_datafusion_parity() {
    use crate::oracle::fused::test_support::PeakTrackingPool;

    let fixture = RealFileFixture::new();
    let tenant = DataTenantId::new_v7();
    let (schema, files) = prepare_q28_referer_files(&fixture, tenant).await;

    let q28_sql = "SELECT REGEXP_REPLACE(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, \
                   AVG(LENGTH(referer)) AS l, \
                   COUNT(*) AS c, \
                   MIN(referer) AS m \
                   FROM t \
                   WHERE referer <> '' \
                   GROUP BY k \
                   HAVING COUNT(*) > 5 \
                   ORDER BY l DESC, k ASC \
                   LIMIT 3";
    assert_q28_exact_parity(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&schema),
        files.clone(),
        q28_sql,
    )
    .await;
    assert_length_matrix_parity(
        Arc::clone(&fixture.warehouse),
        tenant,
        Arc::clone(&schema),
        files.clone(),
    )
    .await;

    let tight_pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(64))));
    let oom = execute_fused_multi_file_sql_with_pool(
        Arc::clone(&fixture.warehouse),
        tenant,
        schema,
        files,
        q28_sql,
        Arc::clone(&tight_pool) as Arc<dyn MemoryPool>,
        2,
    )
    .await;
    assert!(
        matches!(oom, Err(DataFusionError::ResourcesExhausted(_))),
        "tight memory pool must return ResourcesExhausted, got {oom:?}"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "tight pool must settle to 0 bytes after OOM refusal"
    );
}
