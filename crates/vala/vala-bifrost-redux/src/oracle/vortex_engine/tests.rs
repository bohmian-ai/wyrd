//! Comprehensive unit, parity, distributed `Partial`, zero-copy, and OOM tests
//! for the orthogonal Vortex OLAP engine.

use std::sync::Arc;

use arrow::array::{
    ArrayRef, BooleanArray, Date32Array, Float64Array, Int16Array, Int32Array, Int64Array,
    RecordBatch, StringArray, StringViewArray, UInt64Array,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::common::tree_node::{Transformed, TreeNode as _};
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
use datafusion::datasource::source::DataSourceExec;
use datafusion::error::DataFusionError;
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::{FairSpillPool, GreedyMemoryPool, MemoryPool};
use datafusion::execution::object_store::ObjectStoreUrl;
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::aggregates::AggregateExec;
use datafusion::physical_plan::{ExecutionPlan, collect, displayable};
use datafusion::prelude::{SessionConfig, SessionContext};
use object_store::memory::InMemory;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt as _};
use vortex::array::IntoArray as _;
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::{
    ChunkedArray, DictArray, PrimitiveArray, SliceArray, StructArray, VarBinViewArray,
};
use vortex::array::validity::Validity;
use vortex::arrow::ArrowSessionExt as _;
use vortex::dtype::FieldNames;
use vortex::file::WriteOptionsSessionExt as _;
use vortex::layout::arrays::shared::Shared;
use vortex_datafusion::{VortexScanBatch, VortexSource};

use super::agg_state::{AccSlot, AggKind, ScatterColKind, ScatterSpec, TypedScatterCol};
use super::german_str::{
    BYTE_HASHER_SEED, GermanStr, SharedBorrowedDictRegistry, StrArena, StrStore,
};
use super::ingest::{INGEST_L2_MAX_ENTRIES, SegmentScratchBufs, WorkerState};
use super::key_layout::KeyLayout;
use super::vector::{DictValuesCache, WorkerScratch, peel_scan_batch};
use super::{VortexAggregateExec, fuse_vortex_plans};

/// Writes `batches` into an in-memory Vortex store and returns a [`SessionContext`]
/// with table `"t"` registered over real [`VortexSource`].
pub(super) async fn setup_vortex_table(
    batches: &[RecordBatch],
    target_partitions: usize,
    memory_limit_bytes: Option<usize>,
) -> SessionContext {
    let schema = batches[0].schema();
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());

    let mut file_groups = Vec::with_capacity(batches.len());
    for (idx, b) in batches.iter().enumerate() {
        let vx_arr = session
            .arrow()
            .from_arrow_record_batch(b.clone(), &b.schema())
            .expect("record batch to vortex");
        let mut buf = Vec::new();
        session
            .write_options()
            .write(&mut buf, vx_arr.to_array_stream())
            .await
            .expect("write vortex file");
        let path = format!("part-{idx}.vortex");
        let size = buf.len() as u64;
        store
            .put(
                &ObjectPath::from(path.as_str()),
                bytes::Bytes::from(buf).into(),
            )
            .await
            .expect("put vortex file");
        file_groups.push(FileGroup::new(vec![PartitionedFile::new(path, size)]));
    }

    let mut rt_builder = RuntimeEnvBuilder::new();
    if let Some(limit) = memory_limit_bytes {
        rt_builder = rt_builder.with_memory_pool(Arc::new(GreedyMemoryPool::new(limit)));
    } else {
        rt_builder = rt_builder.with_memory_pool(Arc::new(FairSpillPool::new(256 * 1024 * 1024)));
    }
    let runtime = rt_builder.build_arc().expect("runtime env");
    let url = ObjectStoreUrl::parse("memory://test").expect("url");
    runtime.register_object_store(url.as_ref(), store);

    let config = SessionConfig::new().with_target_partitions(target_partitions);
    let ctx = SessionContext::new_with_config_rt(config, runtime);
    let provider = TestVortexProvider {
        schema,
        object_store_url: url,
        file_groups,
        session,
    };
    ctx.register_table("t", Arc::new(provider))
        .expect("register table");
    ctx
}

#[derive(Debug)]
struct TestVortexProvider {
    schema: SchemaRef,
    object_store_url: ObjectStoreUrl,
    file_groups: Vec<FileGroup>,
    session: vortex::session::VortexSession,
}

#[async_trait::async_trait]
impl datafusion::datasource::TableProvider for TestVortexProvider {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }
    fn table_type(&self) -> datafusion::datasource::TableType {
        datafusion::datasource::TableType::Base
    }
    async fn scan(
        &self,
        _state: &dyn datafusion::catalog::Session,
        projection: Option<&[usize]>,
        _filters: &[datafusion::prelude::Expr],
        limit: Option<usize>,
    ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
        let source = VortexSource::new(
            datafusion_datasource::TableSchema::from(Arc::clone(&self.schema)),
            self.session.clone(),
        );
        let mut builder =
            FileScanConfigBuilder::new(self.object_store_url.clone(), Arc::new(source))
                .with_file_groups(self.file_groups.clone())
                .with_projection_indices(projection.map(<[usize]>::to_vec))?;
        if let Some(l) = limit {
            builder = builder.with_limit(Some(l));
        }
        Ok(DataSourceExec::from_data_source(builder.build()))
    }
}

/// Converts RecordBatches into sorted canonical text rows for order-independent parity checks.
fn batches_to_sorted_lines(batches: &[RecordBatch]) -> Vec<String> {
    let mut rows = Vec::new();
    for batch in batches {
        let formatters: Vec<_> = batch
            .columns()
            .iter()
            .map(|c| {
                arrow::util::display::ArrayFormatter::try_new(
                    c.as_ref(),
                    &arrow::util::display::FormatOptions::default(),
                )
                .expect("formatter")
            })
            .collect();
        for r in 0..batch.num_rows() {
            let vals: Vec<String> = formatters.iter().map(|f| f.value(r).to_string()).collect();
            rows.push(vals.join("|"));
        }
    }
    rows.sort();
    rows
}

/// Builds a rich multi-type test batch exercising all 7 KeyLayouts, NULLs, `""`, and numeric widths.
fn build_test_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k_i32_nn", DataType::Int32, false),
        Field::new("k_i32_null", DataType::Int32, true),
        Field::new("k_i64_nn", DataType::Int64, false),
        Field::new("k_i64_null", DataType::Int64, true),
        Field::new("k_str", DataType::Utf8, true),
        Field::new("k_str2", DataType::Utf8, true),
        Field::new("v_i16", DataType::Int16, true),
        Field::new("v_i32", DataType::Int32, true),
        Field::new("v_i64", DataType::Int64, true),
        Field::new("v_f64", DataType::Float64, true),
    ]));

    let n = 400;
    let k_i32_nn: Vec<i32> = (0..n).map(|i| i % 7).collect();
    let k_i32_null: Vec<Option<i32>> = (0..n)
        .map(|i| if i % 9 == 0 { None } else { Some(i % 5) })
        .collect();
    let k_i64_nn: Vec<i64> = (0..n).map(|i| i64::from(i % 11) * 1000).collect();
    let k_i64_null: Vec<Option<i64>> = (0..n)
        .map(|i| {
            if i % 8 == 0 {
                None
            } else {
                Some(i64::from(i % 6) * 10_000_000_000)
            }
        })
        .collect();
    let k_str: Vec<Option<String>> = (0..n)
        .map(|i| match i % 6 {
            0 => None,
            1 => Some(String::new()), // "" distinct from NULL!
            2 => Some("short".to_owned()),
            3 => Some("exactly12chr".to_owned()),
            4 => Some("a_much_longer_string_exceeding_12_bytes_alpha".to_owned()),
            _ => Some("a_much_longer_string_exceeding_12_bytes_beta!".to_owned()),
        })
        .collect();
    let k_str2: Vec<Option<String>> = (0..n)
        .map(|i| match i % 4 {
            0 => None,
            1 => Some(String::new()),
            2 => Some("tag_a".to_owned()),
            _ => Some("longer_second_string_key_value".to_owned()),
        })
        .collect();
    let v_i16: Vec<Option<i16>> = (0..n)
        .map(|i| {
            if i % 13 == 0 {
                None
            } else {
                Some((i % 50) as i16)
            }
        })
        .collect();
    let v_i32: Vec<Option<i32>> = (0..n)
        .map(|i| if i % 10 == 0 { None } else { Some(i * 3) })
        .collect();
    let v_i64: Vec<Option<i64>> = (0..n)
        .map(|i| {
            if i % 12 == 0 {
                None
            } else {
                Some(i64::from(i) * 17)
            }
        })
        .collect();
    let v_f64: Vec<Option<f64>> = (0..n)
        .map(|i| {
            if i % 15 == 0 {
                None
            } else {
                Some(f64::from(i) * 0.5)
            }
        })
        .collect();

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(k_i32_nn)) as ArrayRef,
            Arc::new(Int32Array::from(k_i32_null)),
            Arc::new(Int64Array::from(k_i64_nn)),
            Arc::new(Int64Array::from(k_i64_null)),
            Arc::new(StringArray::from(k_str)),
            Arc::new(StringArray::from(k_str2)),
            Arc::new(Int16Array::from(v_i16)),
            Arc::new(Int32Array::from(v_i32)),
            Arc::new(Int64Array::from(v_i64)),
            Arc::new(Float64Array::from(v_f64)),
        ],
    )
    .expect("build batch")
}

/// Executes `sql` against both DataFusion's baseline plan and the fused
/// [`VortexAggregateExec`] plan, asserting the expected key layout and exact
/// row-by-row output parity.
async fn assert_sql_parity(ctx: &SessionContext, sql: &str, expect_layout: &str) {
    let df_base = ctx.sql(sql).await.expect("parse sql");
    let baseline_plan = df_base.create_physical_plan().await.expect("create plan");
    let df_fused = ctx.sql(sql).await.expect("parse sql");
    let fused_plan = fuse_vortex_plans(df_fused.create_physical_plan().await.expect("create plan"));
    let explain = displayable(fused_plan.as_ref()).indent(true).to_string();
    let owned_by_fused = explain.contains("FusedDictGroupExec")
        || explain.contains("FusedDistinctRidersExec")
        || explain.contains("FusedUnorderedLimitExec")
        || explain.contains("FusedTwoPassTopKExec")
        || explain.contains("FusedScalarAggregateExec");
    assert!(
        owned_by_fused
            || (explain.contains("VortexAggregateExec") && explain.contains(expect_layout)),
        "SQL `{sql}` did not fuse to expected layout `{expect_layout}` or an owning `oracle/fused/` operator:\n{explain}"
    );
    let baseline = collect(baseline_plan, ctx.task_ctx())
        .await
        .expect("baseline exec");
    let fused = collect(fused_plan, ctx.task_ctx())
        .await
        .expect("fused exec");
    assert_eq!(
        batches_to_sorted_lines(&baseline),
        batches_to_sorted_lines(&fused),
        "SQL parity mismatch for `{sql}`\nplan:\n{explain}"
    );
}

/// Executes `sql` against both DataFusion's baseline plan and the post-fusion
/// plan without requiring a fused operator (for declined fallback shapes),
/// asserting exact row-by-row output parity.
async fn assert_fallback_sql_parity(ctx: &SessionContext, sql: &str) {
    let base_plan = ctx
        .sql(sql)
        .await
        .expect("parse sql")
        .create_physical_plan()
        .await
        .expect("create plan");
    let fused_plan = fuse_vortex_plans(
        ctx.sql(sql)
            .await
            .expect("parse sql")
            .create_physical_plan()
            .await
            .expect("create plan"),
    );
    assert_eq!(
        batches_to_sorted_lines(&collect(base_plan, ctx.task_ctx()).await.expect("base")),
        batches_to_sorted_lines(&collect(fused_plan, ctx.task_ctx()).await.expect("fused")),
        "fallback SQL parity mismatch for `{sql}`"
    );
}

/// Executes a global scalar `sql` query against DataFusion's baseline plan and
/// the fused plan, asserting that it fuses into [`FusedScalarAggregateExec`]
/// with exact row-by-row output parity.
async fn assert_fused_scalar_parity(ctx: &SessionContext, sql: &str) {
    let df = ctx.sql(sql).await.expect("parse sql");
    let baseline_plan = df.create_physical_plan().await.expect("create plan");
    let fused_plan = fuse_vortex_plans(Arc::clone(&baseline_plan));
    let explain = displayable(fused_plan.as_ref()).indent(true).to_string();
    assert!(
        explain.contains("FusedScalarAggregateExec"),
        "scalar aggregate `{sql}` must fuse into FusedScalarAggregateExec:\n{explain}"
    );
    let baseline = collect(baseline_plan, ctx.task_ctx())
        .await
        .expect("baseline exec");
    let fused = collect(fused_plan, ctx.task_ctx())
        .await
        .expect("fused exec");
    assert_eq!(
        batches_to_sorted_lines(&baseline),
        batches_to_sorted_lines(&fused),
        "SQL parity mismatch for `{sql}`\nplan:\n{explain}"
    );
}

#[tokio::test]
async fn all_seven_key_layouts_and_null_vs_empty_parity() {
    let batch = build_test_batch();
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // 1. Global scalar aggregate (retired from VortexAggregateExec -> FusedScalarAggregateExec).
    assert_fused_scalar_parity(
        &ctx,
        "SELECT COUNT(*), COUNT(v_i16), SUM(v_i16), SUM(v_i32), SUM(v_i64), AVG(v_f64), MIN(v_i32), MAX(v_i64), MIN(k_str), MAX(k_str) FROM t",
    )
    .await;

    // 2. FixedU32 (non-null i32)
    assert_sql_parity(
        &ctx,
        "SELECT k_i32_nn, COUNT(*), SUM(v_i16), AVG(v_f64) FROM t GROUP BY k_i32_nn",
        "layout=FixedU32",
    )
    .await;

    // 3. FixedU32 (nullable i32 via single-col NULL side accumulator) & FixedU64 (i64 / nullable i64)
    assert_sql_parity(
        &ctx,
        "SELECT k_i32_null, COUNT(*), SUM(v_i32), MIN(v_i16), MAX(v_i64) FROM t GROUP BY k_i32_null",
        "layout=FixedU32",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k_i64_nn, COUNT(*), SUM(v_i64) FROM t GROUP BY k_i64_nn",
        "layout=FixedU64",
    )
    .await;

    // 4. FixedU64 (nullable i64 via single-col NULL side accumulator) & FixedU128 ((i64, nullable i32) -> 97 bits)
    assert_sql_parity(
        &ctx,
        "SELECT k_i64_null, COUNT(*), SUM(v_i32) FROM t GROUP BY k_i64_null",
        "layout=FixedU64",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k_i64_nn, k_i32_null, COUNT(*), SUM(v_i16) FROM t GROUP BY k_i64_nn, k_i32_null",
        "layout=FixedU128",
    )
    .await;

    // 5. GermanStr (NULL vs "" vs inline <= 12B vs out-of-line > 12B)
    assert_sql_parity(
        &ctx,
        "SELECT k_str, COUNT(*), SUM(v_i32), MIN(k_str2), MAX(k_str2) FROM t GROUP BY k_str",
        "layout=GermanStr",
    )
    .await;

    // 6. FixedPlusStr (both column orders, structurally separating NULL vs "")
    assert_sql_parity(
        &ctx,
        "SELECT k_i32_null, k_str, COUNT(*), SUM(v_i16) FROM t GROUP BY k_i32_null, k_str",
        "layout=FixedPlusStr",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k_str, k_i32_nn, COUNT(*), AVG(v_f64) FROM t GROUP BY k_str, k_i32_nn",
        "layout=FixedPlusStr",
    )
    .await;

    // 7. RowBytes fallback (two string columns)
    assert_sql_parity(
        &ctx,
        "SELECT k_str, k_str2, COUNT(*), SUM(v_i32) FROM t GROUP BY k_str, k_str2",
        "layout=RowBytes",
    )
    .await;
}

#[tokio::test]
async fn zero_copy_german_str_over_shared_dict_onpair_and_chunked_slice() {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);

    // Build a Dict(Shared(OnPair)) with strings > 12 bytes, "" and NULL.
    let dict_vals: Vec<Option<&str>> = vec![
        Some("https://example.com/long/path/segment/alpha/001"),
        Some("https://example.com/long/path/segment/beta/002"),
        Some(""),
        Some("short"),
        None,
    ];
    let vbv = VarBinViewArray::from_iter_nullable_str(dict_vals);
    let onpair = vortex_onpair::onpair_compress(
        &vbv.into_array(),
        vortex_onpair::Config::default(),
        &mut ctx,
    )
    .expect("onpair compress");
    let shared_vals = Shared::new(onpair.into_array()).into_array();

    // Two chunks sharing the EXACT same `vortex.shared` Dict values, wrapped in Chunked + Slice!
    let codes1 = PrimitiveArray::from_iter([0u16, 1, 2, 3, 4, 0, 1]).into_array();
    let codes2 = PrimitiveArray::from_iter([1u16, 0, 2, 4, 3, 1]).into_array();
    let dict1 = DictArray::try_new(codes1, shared_vals.clone())
        .expect("dict1")
        .into_array();
    let dict2 = DictArray::try_new(codes2, shared_vals)
        .expect("dict2")
        .into_array();
    let chunked_str =
        ChunkedArray::try_new(vec![dict1.clone(), dict2.clone()], dict1.dtype().clone())
            .expect("chunked")
            .into_array();
    let sliced_str = SliceArray::new(chunked_str, 1..12).into_array(); // 11 rows across chunk boundary!

    let struct_arr = StructArray::try_new(
        FieldNames::from(["url"]),
        vec![sliced_str],
        11,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();

    let segs = peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], &mut ctx).expect("peel");
    assert_eq!(
        segs.len(),
        2,
        "common-refinement should yield 2 sub-segments"
    );
    assert_eq!(segs[0].len + segs[1].len, 11);

    let layout = KeyLayout::choose(&[(0, Arc::new(Field::new("url", DataType::Utf8View, true)))]);
    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let mut state = WorkerState::new(&layout, &aggs, &scatter_spec, None);
    let mut dict_cache = DictValuesCache::default();
    let mut arena = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    let mut local_dicts = shared_dicts.snapshot();
    let mut bufs = SegmentScratchBufs::default();
    let mut scratch = WorkerScratch {
        dict_cache: &mut dict_cache,
        shared_dicts: &shared_dicts,
        shared_eval: None,
        local_dicts: &mut local_dicts,
        arena: &mut arena,
        hasher: &hasher,
        ctx: &mut ctx,
    };
    for seg in &segs {
        state
            .ingest_segment(seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
            .expect("ingest");
    }
    state
        .flush_pending_dict_pre_agg(&aggs, &mut scratch)
        .expect("flush pending dict");

    // Zero arena bytes copied for Dict(Shared(OnPair)) strings > 12 B!
    assert_eq!(
        arena.len(),
        0,
        "expected 0 arena bytes copied for zero-copy Dict(Shared(OnPair)) GermanStr"
    );
    let frozen = shared_dicts.freeze().expect("freeze");
    assert_eq!(
        frozen.len(),
        1,
        "expected exactly 1 shared dictionary reservation across both chunks"
    );
    drop(frozen);
    assert_eq!(pool.reserved(), 0, "memory pool must return to 0 on drop");
}

#[tokio::test]
async fn count_distinct_mixed_and_two_level_single_distinct_to_group_by_parity() {
    let batch = build_test_batch();
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // Global COUNT(DISTINCT) via 2-level SingleDistinctToGroupBy (Q04-style)
    assert_sql_parity(
        &ctx,
        "SELECT COUNT(DISTINCT k_i64_null) FROM t",
        "layout=Empty",
    )
    .await;
    assert_sql_parity(&ctx, "SELECT COUNT(DISTINCT k_str) FROM t", "layout=Empty").await;

    // Grouped COUNT(DISTINCT) via 2-level SingleDistinctToGroupBy (Q05-style)
    assert_sql_parity(
        &ctx,
        "SELECT k_i32_nn, COUNT(DISTINCT k_i64_null) FROM t GROUP BY k_i32_nn",
        "layout=FixedU32",
    )
    .await;

    // Mixed COUNT(DISTINCT) + SUM + COUNT + AVG (Q08-style: single AggregateExec with is_distinct())
    assert_sql_parity(
        &ctx,
        "SELECT k_i32_nn, COUNT(DISTINCT k_i64_null), COUNT(*), SUM(v_i32), AVG(v_f64) FROM t GROUP BY k_i32_nn",
        "layout=FixedU32",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k_i32_nn, COUNT(DISTINCT k_str), SUM(v_i16) FROM t GROUP BY k_i32_nn",
        "layout=FixedU32",
    )
    .await;
}

#[tokio::test]
async fn distributed_partial_to_final_end_to_end_parity() {
    let batch = build_test_batch();
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    let queries = [
        "SELECT COUNT(*), COUNT(v_i16), SUM(v_i16), SUM(v_i64), AVG(v_f64), MIN(v_i32), MAX(v_i64), MIN(k_str), MAX(k_str) FROM t",
        "SELECT k_i32_nn, COUNT(*), COUNT(v_i16), SUM(v_i32), AVG(v_f64), MIN(v_i16), MAX(v_i64) FROM t GROUP BY k_i32_nn",
        "SELECT k_str, COUNT(*), SUM(v_i64), AVG(v_f64), MIN(k_str2), MAX(k_str2) FROM t GROUP BY k_str",
        "SELECT k_i32_null, k_str, COUNT(*), SUM(v_i16), AVG(v_f64) FROM t GROUP BY k_i32_null, k_str",
    ];

    for sql in queries {
        let df = ctx.sql(sql).await.expect("sql");
        let baseline_plan = df.create_physical_plan().await.expect("plan");

        // Simulate follower.rs::PhysicalPlanFollower::decode: fuse ONLY the
        // `AggregateExec(Partial)` leaf subtree below `AggregateExec(Final)` so the
        // follower executes `VortexAggregateExec(Partial)` and the leader runs
        // DataFusion's `AggregateExec(Final)`!
        let distributed_plan = Arc::clone(&baseline_plan)
            .transform_down(|node| {
                if let Some(agg) = node.downcast_ref::<AggregateExec>()
                    && *agg.mode() == datafusion::physical_plan::aggregates::AggregateMode::Partial
                {
                    let fused = fuse_vortex_plans(Arc::clone(&node));
                    return Ok(Transformed::yes(fused));
                }
                Ok(Transformed::no(node))
            })
            .expect("transform")
            .data;

        let explain = displayable(distributed_plan.as_ref())
            .indent(true)
            .to_string();
        assert!(
            explain.contains("VortexAggregateExec: mode=Partial")
                || explain.contains("FusedScalarAggregateExec: mode=Partial")
                || explain.contains("FusedDictGroupExec: mode=Partial"),
            "expected follower Partial fusion for `{sql}`:\n{explain}"
        );

        let baseline = collect(baseline_plan, ctx.task_ctx())
            .await
            .expect("baseline");
        let distributed = collect(distributed_plan, ctx.task_ctx())
            .await
            .expect("distributed");
        assert_eq!(
            batches_to_sorted_lines(&baseline),
            batches_to_sorted_lines(&distributed),
            "distributed Partial -> Final parity mismatch for `{sql}`"
        );
    }
}

#[tokio::test]
async fn high_cardinality_l2_overflow_and_adaptive_merge_sub_buckets_parity() {
    // 40,000 rows with 22,000 distinct keys -> forces Phase 1 L2 overflow (> 16,384)
    // and tests both narrow (<= 2 scatter cols -> 64 sub-buckets) and wide (> 2 scatter cols -> 32 sub-buckets).
    let n = 40_000i32;
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("a", DataType::Int16, true),
        Field::new("b", DataType::Int32, true),
        Field::new("c", DataType::Int64, true),
        Field::new("d", DataType::Float64, true),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from_iter_values((0..n).map(|i| i % 22_000))) as ArrayRef,
            Arc::new(Int16Array::from_iter(
                (0..n).map(|i| (i % 7 != 0).then_some((i % 100) as i16)),
            )),
            Arc::new(Int32Array::from_iter(
                (0..n).map(|i| (i % 11 != 0).then_some(i)),
            )),
            Arc::new(Int64Array::from_iter(
                (0..n).map(|i| Some(i64::from(i) * 3)),
            )),
            Arc::new(Float64Array::from_iter(
                (0..n).map(|i| Some(f64::from(i) * 0.25)),
            )),
        ],
    )
    .expect("batch");
    const { assert!(22_000 > INGEST_L2_MAX_ENTRIES) };
    let ctx = setup_vortex_table(&[batch], 2, None).await;

    // Narrow (0 scatter cols: COUNT(*))
    assert_sql_parity(
        &ctx,
        "SELECT k, COUNT(*) FROM t GROUP BY k",
        "layout=FixedU32",
    )
    .await;

    // Wide (4 scatter cols -> adaptive 32 sub-buckets)
    assert_sql_parity(
        &ctx,
        "SELECT k, SUM(a), SUM(b), SUM(c), AVG(d) FROM t GROUP BY k",
        "layout=FixedU32",
    )
    .await;
}

#[tokio::test]
async fn top_k_having_guard_unordered_limit_and_oom_pool_zero() {
    let batch = build_test_batch();
    let ctx = setup_vortex_table(std::slice::from_ref(&batch), 4, None).await;

    // Streaming Top-K parity
    assert_sql_parity(
        &ctx,
        "SELECT k_str, COUNT(*) AS c FROM t GROUP BY k_str ORDER BY c DESC, k_str ASC LIMIT 3",
        "top_k=3",
    )
    .await;

    // Pushable HAVING COUNT(*) > 50 pushes BOTH having=1 and top_k=2!
    let having_sql = "SELECT k_i32_nn, COUNT(*) AS c FROM t GROUP BY k_i32_nn HAVING COUNT(*) > 50 ORDER BY c DESC, k_i32_nn ASC LIMIT 2";
    let df = ctx.sql(having_sql).await.expect("having sql");
    let baseline_plan = df.create_physical_plan().await.expect("plan");
    let fused_plan = fuse_vortex_plans(Arc::clone(&baseline_plan));
    let explain = displayable(fused_plan.as_ref()).indent(true).to_string();
    assert!(
        explain.contains("having=1") && explain.contains("top_k=2"),
        "Pushable HAVING + SortExec(fetch=2) should push both having=1 and top_k=2:\n{explain}"
    );
    let base_having =
        batches_to_sorted_lines(&collect(baseline_plan, ctx.task_ctx()).await.unwrap());
    let fused_having = batches_to_sorted_lines(&collect(fused_plan, ctx.task_ctx()).await.unwrap());
    assert_eq!(base_having, fused_having, "HAVING explain:\n{explain}");

    // Unpushable HAVING (arithmetic expression) MUST NOT be crossed by SortExec(fetch=K) pushdown!
    let unpushable_having_sql = "SELECT k_i32_nn, COUNT(*) AS c FROM t GROUP BY k_i32_nn HAVING COUNT(*) + 1 > 50 ORDER BY c DESC, k_i32_nn ASC LIMIT 2";
    let df_u = ctx.sql(unpushable_having_sql).await.expect("having sql");
    let baseline_u = df_u.create_physical_plan().await.expect("plan");
    let fused_u = fuse_vortex_plans(Arc::clone(&baseline_u));
    let explain_u = displayable(fused_u.as_ref()).indent(true).to_string();
    assert!(
        !explain_u.contains("top_k="),
        "TopK MUST NOT cross an unpushable FilterExec/HAVING:\n{explain_u}"
    );
    assert_eq!(
        batches_to_sorted_lines(&collect(baseline_u, ctx.task_ctx()).await.unwrap()),
        batches_to_sorted_lines(&collect(fused_u, ctx.task_ctx()).await.unwrap()),
    );

    // Unordered LIMIT K (locked semi-join path: K = 3 <= 7 distinct keys)
    let lim_sql = "SELECT k_i32_nn, COUNT(*), SUM(v_i32) FROM t GROUP BY k_i32_nn LIMIT 3";
    let df = ctx.sql(lim_sql).await.expect("lim sql");
    let fused_plan = fuse_vortex_plans(df.create_physical_plan().await.unwrap());
    let explain = displayable(fused_plan.as_ref()).indent(true).to_string();
    assert!(
        explain.contains("FusedUnorderedLimitExec: limit=3")
            || (explain.contains("fetch=3") && explain.contains("VortexAggregateExec")),
        "expected FusedUnorderedLimitExec(limit=3) or fetch=3 over VortexAggregateExec:\n{explain}"
    );
    let lim_batches = collect(fused_plan, ctx.task_ctx()).await.unwrap();
    let lim_rows: usize = lim_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(lim_rows, 3);

    // Verify exact counts on every returned key against full aggregation!
    let full_df = ctx
        .sql("SELECT k_i32_nn, COUNT(*), SUM(v_i32) FROM t GROUP BY k_i32_nn")
        .await
        .unwrap();
    let full_lines = batches_to_sorted_lines(&full_df.collect().await.unwrap());
    for line in batches_to_sorted_lines(&lim_batches) {
        assert!(
            full_lines.contains(&line),
            "unordered_limit returned inexact aggregate row: {line}"
        );
    }

    // Unordered LIMIT K fallback path (K = 50 > 7 distinct keys)
    let fb_sql = "SELECT k_i32_nn, COUNT(*) FROM t GROUP BY k_i32_nn LIMIT 50";
    let df = ctx.sql(fb_sql).await.expect("fb sql");
    let fused_plan = fuse_vortex_plans(df.create_physical_plan().await.unwrap());
    let fb_batches = collect(fused_plan, ctx.task_ctx()).await.unwrap();
    let fb_rows: usize = fb_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(fb_rows, 7);

    // OOM ResourcesExhausted check: tiny 64-byte pool must fail cleanly and leave pool.reserved() == 0!
    let oom_ctx = setup_vortex_table(&[batch], 2, Some(64)).await;
    let df = oom_ctx
        .sql("SELECT k_str, COUNT(*), SUM(v_i32) FROM t GROUP BY k_str")
        .await
        .unwrap();
    let fused_plan = fuse_vortex_plans(df.create_physical_plan().await.unwrap());
    let task_ctx: Arc<TaskContext> = oom_ctx.task_ctx();
    let err = collect(fused_plan, Arc::clone(&task_ctx))
        .await
        .expect_err("expected ResourcesExhausted OOM");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got: {err:?}"
    );
    assert_eq!(
        task_ctx.memory_pool().reserved(),
        0,
        "memory pool must be 0 after OOM drop"
    );
}

#[test]
fn typed_scatter_col_lazy_nulls_and_native_widths() {
    let mut i16_col = TypedScatterCol::new(ScatterColKind::I16);
    assert_eq!(i16_col.allocated_bytes(), 0);
    let spec = ScatterSpec::build(&[
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 0,
            input_type: DataType::Int16,
            output_type: DataType::Int64,
            input_nullable: true,
        },
        AggKind::Avg {
            proj_col: 0,
            input_type: DataType::Int16,
            input_nullable: true,
        },
    ]);
    // COUNT(*) scatters 0 cols; SUM(col0) + AVG(col0) deduplicate to 1 I16 col!
    assert_eq!(spec.cols.len(), 1);
    assert_eq!(spec.agg_to_col, vec![None, Some(0), Some(0)]);
    let _ = (
        &mut i16_col,
        AccSlot::default(),
        GermanStr::EMPTY,
        StrStore::single(&[], &[]),
    );
    let _ = StringViewArray::from(vec!["a"]);
    let _ = std::any::type_name::<VortexAggregateExec>();
}

#[tokio::test]
async fn q40_date32_extension_primitive_dict_and_constant_parity() {
    // Regression test for Gate 2a Q40: EventDate (DataType::Date32, stored in
    // Vortex as `vortex.date` Extension) grouped with Int64 URLHash.
    let schema = Arc::new(Schema::new(vec![
        Field::new("url_hash", DataType::Int64, false),
        Field::new("event_date", DataType::Date32, false),
        Field::new("const_date", DataType::Date32, true),
    ]));
    // 2013-07-15 = 15901 days since 1970-01-01; 2013-07-16 = 15902.
    let n = 300i32;
    let url_hash: Vec<i64> = (0..n)
        .map(|i| i64::from(i % 17) - 5_968_684_202_638_057_156)
        .collect();
    let event_date: Vec<i32> = (0..n)
        .map(|i| if i % 2 == 0 { 15_901 } else { 15_902 })
        .collect();
    let const_date: Vec<Option<i32>> = vec![Some(15_901); 300];
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(url_hash)) as ArrayRef,
            Arc::new(Date32Array::from(event_date)),
            Arc::new(Date32Array::from(const_date)),
        ],
    )
    .expect("q40 batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT url_hash, event_date, COUNT(*) AS pv FROM t GROUP BY url_hash, event_date ORDER BY pv DESC, url_hash ASC, event_date ASC LIMIT 10",
        "layout=FixedU128",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT const_date, COUNT(*) FROM t GROUP BY const_date",
        "layout=FixedU32",
    )
    .await;

    // Confirm decoded string is exact ISO date "2013-07-15" (never "").
    let df = ctx
        .sql("SELECT const_date, COUNT(*) FROM t GROUP BY const_date")
        .await
        .unwrap();
    let fused = fuse_vortex_plans(df.create_physical_plan().await.unwrap());
    let lines = batches_to_sorted_lines(&collect(fused, ctx.task_ctx()).await.unwrap());
    assert_eq!(lines, vec!["2013-07-15|300"]);
}

#[tokio::test]
async fn planner_safety_filter_where_lossy_cast_hash_join_and_rowbytes_topk() {
    let batch = build_test_batch();
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // 1. FILTER (WHERE ...) on aggregate MUST NOT fuse.
    let filter_sql =
        "SELECT k_i32_nn, COUNT(*) FILTER (WHERE v_i32 > 100) FROM t GROUP BY k_i32_nn";
    let baseline = ctx
        .sql(filter_sql)
        .await
        .unwrap()
        .create_physical_plan()
        .await
        .unwrap();
    let fused = fuse_vortex_plans(
        ctx.sql(filter_sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap(),
    );
    let explain = displayable(fused.as_ref()).indent(true).to_string();
    assert!(
        !explain.contains("VortexAggregateExec"),
        "FILTER (WHERE ...) aggregate must not fuse:\n{explain}"
    );
    assert_eq!(
        batches_to_sorted_lines(&collect(baseline, ctx.task_ctx()).await.unwrap()),
        batches_to_sorted_lines(&collect(fused, ctx.task_ctx()).await.unwrap()),
    );

    // 2. Lossy CAST (Float64 -> Int64) inside SUM MUST NOT be lossily unwrapped;
    //    `dict_eval` evaluates `CastExpr` faithfully as a ComputedColSpec with exact SQL parity!
    let cast_sql = "SELECT k_i32_nn, SUM(CAST(v_f64 AS BIGINT)) FROM t GROUP BY k_i32_nn";
    let baseline = ctx
        .sql(cast_sql)
        .await
        .unwrap()
        .create_physical_plan()
        .await
        .unwrap();
    let fused = fuse_vortex_plans(
        ctx.sql(cast_sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap(),
    );
    assert_eq!(
        batches_to_sorted_lines(&collect(baseline, ctx.task_ctx()).await.unwrap()),
        batches_to_sorted_lines(&collect(fused, ctx.task_ctx()).await.unwrap()),
        "CAST(v_f64 AS BIGINT) inside SUM must preserve exact SQL truncation parity"
    );

    // 3. HashJoinExec over two FinalPartitioned aggregates MUST preserve hash partitioning parity.
    let join_sql = "SELECT a.k_i32_nn, a.c1, b.c2 \
                    FROM (SELECT k_i32_nn, COUNT(*) AS c1 FROM t GROUP BY k_i32_nn) a \
                    JOIN (SELECT k_i32_nn, SUM(v_i32) AS c2 FROM t GROUP BY k_i32_nn) b \
                    ON a.k_i32_nn = b.k_i32_nn";
    let baseline = ctx
        .sql(join_sql)
        .await
        .unwrap()
        .create_physical_plan()
        .await
        .unwrap();
    let fused = fuse_vortex_plans(
        ctx.sql(join_sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap(),
    );
    assert_eq!(
        batches_to_sorted_lines(&collect(baseline, ctx.task_ctx()).await.unwrap()),
        batches_to_sorted_lines(&collect(fused, ctx.task_ctx()).await.unwrap()),
        "HashJoin over grouped aggregates must preserve exact parity"
    );

    // 4. RowBytes + ORDER BY second key col LIMIT 3 MUST NOT push down top_k on key cols.
    let rb_sql = "SELECT k_str, k_str2, COUNT(*) AS c FROM t GROUP BY k_str, k_str2 ORDER BY k_str2 DESC, k_str ASC LIMIT 3";
    let baseline = ctx
        .sql(rb_sql)
        .await
        .unwrap()
        .create_physical_plan()
        .await
        .unwrap();
    let fused = fuse_vortex_plans(
        ctx.sql(rb_sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap(),
    );
    let explain = displayable(fused.as_ref()).indent(true).to_string();
    assert!(
        explain.contains("layout=RowBytes") && !explain.contains("top_k="),
        "RowBytes must decline top_k pushdown on key cols:\n{explain}"
    );
    assert_eq!(
        batches_to_sorted_lines(&collect(baseline, ctx.task_ctx()).await.unwrap()),
        batches_to_sorted_lines(&collect(fused, ctx.task_ctx()).await.unwrap()),
    );
}

#[tokio::test]
async fn uint64_unsigned_semantics_count_bool_str_and_limit_zero() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::UInt64, false),
        Field::new("v_u64", DataType::UInt64, true),
        Field::new("b_col", DataType::Boolean, true),
        Field::new("s_col", DataType::Utf8, true),
    ]));
    let hi1 = u64::MAX - 10;
    let hi2 = u64::MAX - 1;
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(UInt64Array::from(vec![1, 1, 2, 2, hi1, hi1])) as ArrayRef,
            Arc::new(UInt64Array::from(vec![
                Some(5),
                Some(hi2),
                Some(hi1),
                None,
                Some(10),
                Some(20),
            ])),
            Arc::new(BooleanArray::from(vec![
                Some(true),
                None,
                Some(false),
                Some(true),
                None,
                Some(false),
            ])),
            Arc::new(StringArray::from(vec![
                Some("a_very_long_string_that_must_not_enter_arena_for_count"),
                None,
                Some(""),
                Some("short"),
                None,
                Some("another_very_long_string_for_count_validity_check"),
            ])),
        ],
    )
    .expect("u64 batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;

    // Unsigned UInt64 MIN/MAX/AVG + TopK ordering on values > i64::MAX!
    assert_sql_parity(
        &ctx,
        "SELECT k, MIN(v_u64) AS mn, MAX(v_u64) AS mx, AVG(v_u64), COUNT(b_col), COUNT(s_col) FROM t GROUP BY k ORDER BY mx DESC, k DESC LIMIT 2",
        "layout=FixedU64",
    )
    .await;

    // Verify ScatterSpec uses 1-byte Bool validity-only scatter for COUNT(str_col).
    let spec = ScatterSpec::build(&[AggKind::Count {
        proj_col: 3,
        input_type: DataType::Utf8,
    }]);
    assert_eq!(spec.cols, vec![(3, ScatterColKind::Bool)]);

    // LIMIT 0 short-circuits cleanly with 0 rows and 0 reserved memory.
    let df = ctx
        .sql("SELECT k, COUNT(*) FROM t GROUP BY k LIMIT 0")
        .await
        .unwrap();
    let fused = fuse_vortex_plans(df.create_physical_plan().await.unwrap());
    let task_ctx = ctx.task_ctx();
    let batches = collect(fused, Arc::clone(&task_ctx)).await.unwrap();
    let total_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(total_rows, 0);
    assert_eq!(task_ctx.memory_pool().reserved(), 0);
}

#[tokio::test]
async fn high_cardinality_grouped_count_distinct_merge_sub_buckets_parity() {
    // > 32,768 rows in Phase 2 partition with grouped COUNT(DISTINCT) to exercise
    // sub-bucketing of both main group streams and distinct pair streams.
    let n = 40_000i32;
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int32, false),
        Field::new("d", DataType::Int32, true),
        Field::new("v", DataType::Int64, true),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from_iter_values((0..n).map(|i| i % 20_000))) as ArrayRef,
            Arc::new(Int32Array::from_iter(
                (0..n).map(|i| (i % 5 != 0).then_some(i % 7)),
            )),
            Arc::new(Int64Array::from_iter_values((0..n).map(i64::from))),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(DISTINCT d), SUM(v) FROM t GROUP BY g",
        "layout=FixedU32",
    )
    .await;
}

#[tokio::test]
async fn reset_state_reexecution_produces_identical_results_and_zero_reserved_memory() {
    let batch = build_test_batch();
    let ctx = setup_vortex_table(&[batch], 4, None).await;
    let sql = "SELECT k_str, COUNT(*), SUM(v_i32), AVG(v_f64) FROM t GROUP BY k_str";
    let df = ctx.sql(sql).await.unwrap();
    let fused = fuse_vortex_plans(df.create_physical_plan().await.unwrap());

    let task_ctx1 = ctx.task_ctx();
    let run1 = batches_to_sorted_lines(
        &collect(Arc::clone(&fused), Arc::clone(&task_ctx1))
            .await
            .unwrap(),
    );

    // Reset state recursively across all nodes (consuming `fused`, releasing its Phase 1
    // arenas/dictionaries back to 0) and re-execute!
    let reset = fused
        .transform_up(|n| Ok(Transformed::yes(n.reset_state()?)))
        .expect("reset_state")
        .data;
    assert_eq!(task_ctx1.memory_pool().reserved(), 0);
    let task_ctx2 = ctx.task_ctx();
    let run2 = batches_to_sorted_lines(&collect(reset, Arc::clone(&task_ctx2)).await.unwrap());
    assert_eq!(
        run1, run2,
        "re-execution after reset_state() must match first run"
    );
    assert_eq!(task_ctx2.memory_pool().reserved(), 0);
}

#[tokio::test]
async fn topk_unordered_limit_int16_scatter_and_dict_distinct_parity() {
    let batch = build_test_batch();
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // 1. Q34-style `SELECT 1, k_str, COUNT(*) AS c ... GROUP BY 1, k_str ORDER BY c DESC LIMIT 3`
    //    must push `top_k_limit=3` into `FusedDictGroupExec` through the
    //    `ProjectionExec(1, k_str, c)` and preserve exact ORDER BY output order!
    let q34_sql = "SELECT 1, k_str, COUNT(*) AS c FROM t GROUP BY 1, k_str ORDER BY c DESC, k_str ASC LIMIT 3";
    let q34_base_plan = ctx
        .sql(q34_sql)
        .await
        .expect("parse Q34 SQL")
        .create_physical_plan()
        .await
        .expect("plan Q34 baseline");
    let q34_fused_plan = fuse_vortex_plans(
        ctx.sql(q34_sql)
            .await
            .expect("parse Q34 SQL for fusion")
            .create_physical_plan()
            .await
            .expect("plan Q34 for fusion"),
    );
    let q34_explain = displayable(q34_fused_plan.as_ref())
        .indent(true)
        .to_string();
    assert!(
        q34_explain.contains("FusedDictGroupExec") && q34_explain.contains("top_k_limit=3"),
        "Q34-style query must push top_k_limit=3 into FusedDictGroupExec through ProjectionExec:\n{q34_explain}"
    );
    let q34_base_batches = collect(q34_base_plan, ctx.task_ctx())
        .await
        .expect("collect Q34 baseline");
    let q34_fused_batches = collect(q34_fused_plan, ctx.task_ctx())
        .await
        .expect("collect Q34 fused");
    let format_ordered_rows = |batches: &[RecordBatch]| -> Vec<String> {
        let mut out = Vec::new();
        for b in batches {
            for r in 0..b.num_rows() {
                let row: Vec<String> = b
                    .columns()
                    .iter()
                    .map(|c| {
                        arrow::util::display::array_value_to_string(c.as_ref(), r)
                            .unwrap_or_else(|_| "<err>".to_owned())
                    })
                    .collect();
                out.push(row.join("|"));
            }
        }
        out
    };
    let q34_base_ordered = format_ordered_rows(&q34_base_batches);
    let q34_fused_ordered = format_ordered_rows(&q34_fused_batches);
    assert_eq!(q34_fused_ordered.len(), 3);
    assert_eq!(
        q34_fused_ordered, q34_base_ordered,
        "Q34 fused output must match baseline in exact ORDER BY order"
    );

    // 2. Q17-style `SELECT k_i64_null, k_str, COUNT(*) FROM t GROUP BY k_i64_null, k_str LIMIT 3`
    //    (nullable Int64 = 65 bits + Utf8 -> MUST choose FixedPlusStr, NOT RowBytes, AND fire unordered_limit=3!)
    let q17_sql = "SELECT k_i64_null, k_str, COUNT(*) FROM t GROUP BY k_i64_null, k_str LIMIT 3";
    let fused = fuse_vortex_plans(
        ctx.sql(q17_sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap(),
    );
    let explain = displayable(fused.as_ref()).indent(true).to_string();
    assert!(
        explain.contains("FusedUnorderedLimitExec: limit=3"),
        "Q17-style nullable Int64 + Str query must fuse into FusedUnorderedLimitExec(limit=3):\n{explain}"
    );
    let lim_batches = collect(fused, ctx.task_ctx()).await.unwrap();
    let lim_rows: usize = lim_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(lim_rows, 3);
    let full_lines = batches_to_sorted_lines(
        &ctx.sql("SELECT k_i64_null, k_str, COUNT(*) FROM t GROUP BY k_i64_null, k_str")
            .await
            .unwrap()
            .collect()
            .await
            .unwrap(),
    );
    for line in batches_to_sorted_lines(&lim_batches) {
        assert!(
            full_lines.contains(&line),
            "Q17 unordered_limit returned inexact row: {line}"
        );
    }

    // 3. Q32-style Int16 SUM/AVG must scatter at native ScatterColKind::I16 (not I32).
    let spec = ScatterSpec::build(&[
        AggKind::Sum {
            proj_col: 0,
            input_type: DataType::Int16,
            output_type: DataType::Int64,
            input_nullable: true,
        },
        AggKind::Avg {
            proj_col: 0,
            input_type: DataType::Int16,
            input_nullable: true,
        },
    ]);
    assert_eq!(spec.cols, vec![(0, ScatterColKind::I16)]);
    assert_sql_parity(
        &ctx,
        "SELECT k_i64_nn, k_i32_nn, COUNT(*) AS c, SUM(v_i16), AVG(v_i16) FROM t GROUP BY k_i64_nn, k_i32_nn ORDER BY c DESC, k_i64_nn ASC, k_i32_nn ASC LIMIT 5",
        "top_k=5",
    )
    .await;
}

#[tokio::test]
async fn dict_lifted_expressions_and_having_guard_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, true),
        Field::new("counter_id", DataType::Int32, false),
        Field::new("event_time", DataType::Int32, false),
        Field::new("referer", DataType::Utf8, true),
        Field::new("url", DataType::Utf8, true),
        Field::new("phrase", DataType::Utf8, true),
    ]));
    let n = 400i32;
    let user_id: Vec<Option<i64>> = (0..n)
        .map(|i| (i % 19 != 0).then(|| i64::from(i % 11) * 1_000_000))
        .collect();
    let counter_id: Vec<i32> = (0..n).map(|i| i % 9).collect();
    let event_time: Vec<i32> = (0..n).map(|i| 1_373_846_400 + (i % 7) * 60).collect();
    let referer: Vec<Option<String>> = (0..n)
        .map(|i| match i % 6 {
            0 => None,
            1 => Some(String::new()),
            2 => Some("https://www.example.com/path/alpha/123".to_owned()),
            3 => Some("http://news.example.org/story/456".to_owned()),
            4 => Some("https://www.example.com/other/page/789".to_owned()),
            _ => Some("https://docs.wyrd.dev/reference/vortex".to_owned()),
        })
        .collect();
    let url: Vec<Option<String>> = (0..n)
        .map(|i| match i % 4 {
            0 => None,
            1 => Some(String::new()),
            2 => Some("https://example.com/short".to_owned()),
            _ => Some("https://example.com/a/much/longer/url/with/utf8/🚀".to_owned()),
        })
        .collect();
    let phrase: Vec<Option<String>> = (0..n)
        .map(|i| match i % 3 {
            0 => Some(String::new()),
            1 => Some("vortex olap".to_owned()),
            _ => None,
        })
        .collect();
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(user_id)) as ArrayRef,
            Arc::new(Int32Array::from(counter_id)),
            Arc::new(Int32Array::from(event_time)),
            Arc::new(StringArray::from(referer)),
            Arc::new(StringArray::from(url)),
            Arc::new(StringArray::from(phrase)),
        ],
    )
    .expect("dict-lifted expr batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // 1. Q28-style REGEXP_REPLACE + AVG(octet_length) + MIN + HAVING (TopK MUST NOT cross HAVING!)
    let q28_sql = "SELECT REGEXP_REPLACE(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, \
                   AVG(octet_length(referer)) AS l, COUNT(*) AS c, MIN(referer) \
                   FROM t WHERE referer <> '' \
                   GROUP BY k HAVING COUNT(*) > 50 \
                   ORDER BY l DESC, k ASC LIMIT 25";
    let baseline = ctx
        .sql(q28_sql)
        .await
        .unwrap()
        .create_physical_plan()
        .await
        .unwrap();
    let fused = fuse_vortex_plans(
        ctx.sql(q28_sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap(),
    );
    let explain = displayable(fused.as_ref()).indent(true).to_string();
    assert!(
        explain.contains("VortexAggregateExec")
            && explain.contains("having=1")
            && explain.contains("top_k=25"),
        "Q28 must fuse with pushed-down having=1 and top_k=25:\n{explain}"
    );
    assert_eq!(
        batches_to_sorted_lines(&collect(baseline, ctx.task_ctx()).await.unwrap()),
        batches_to_sorted_lines(&collect(fused, ctx.task_ctx()).await.unwrap()),
        "Q28 SQL parity mismatch"
    );

    // 2. Q18-style extract(minute FROM to_timestamp_seconds(event_time)) + nullable Int64 + Str -> FixedPlusStr!
    assert_sql_parity(
        &ctx,
        "SELECT user_id, extract(minute FROM to_timestamp_seconds(event_time)) AS m, phrase, COUNT(*) AS c \
         FROM t GROUP BY user_id, m, phrase ORDER BY c DESC, user_id ASC, m ASC, phrase ASC LIMIT 10",
        "layout=FixedPlusStr",
    )
    .await;

    // 3. Q27-style AVG(octet_length(url))
    assert_sql_parity(
        &ctx,
        "SELECT counter_id, AVG(octet_length(url)) AS l, COUNT(*) AS c \
         FROM t GROUP BY counter_id ORDER BY l DESC, counter_id ASC LIMIT 10",
        "layout=FixedU32",
    )
    .await;

    // 4. COALESCE(referer, 'missing') with NULL values
    assert_sql_parity(
        &ctx,
        "SELECT COALESCE(referer, 'missing') AS r, COUNT(*) FROM t GROUP BY r",
        "layout=GermanStr",
    )
    .await;

    // 5. Boolean computed expression over Dict column (`GROUP BY referer IS NULL`)
    assert_sql_parity(
        &ctx,
        "SELECT referer IS NULL AS is_null_ref, COUNT(*) FROM t GROUP BY is_null_ref",
        "layout=FixedU32",
    )
    .await;

    // 6. Self-referencing alias (`counter_id + 1 AS counter_id`) inside nested ProjectionExec
    //    must compose cleanly via TreeNodeRecursion::Jump without re-traversing substituted nodes!
    assert_sql_parity(
        &ctx,
        "SELECT counter_id, COUNT(*) FROM (SELECT counter_id + 1 AS counter_id FROM t) sub GROUP BY counter_id",
        "layout=FixedU64",
    )
    .await;
}

#[tokio::test]
async fn native_byte_length_zero_decompression_and_fallible_cast_over_dict() {
    use datafusion::physical_expr::expressions::{CastExpr, Column};
    use vortex::layout::arrays::shared::SharedArrayExt as _;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();

    // 1. Native ByteLength over Dict(Shared(OnPair)) MUST NOT decompress OnPair!
    let raw_vals: Vec<Option<&str>> = vec![
        Some("https://example.com/alpha/001"),
        Some("🚀🎉_utf8_bytes"),
        Some(""),
        None,
    ];
    let vbv = VarBinViewArray::from_iter_nullable_str(raw_vals).into_array();
    let onpair =
        vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair");
    let shared = Shared::new(onpair.into_array());
    let codes = PrimitiveArray::from_iter([0u16, 1, 2, 3, 0, 1, 2, 0]).into_array();
    let dict_arr = DictArray::try_new(codes, shared.clone().into_array())
        .expect("dict")
        .into_array();
    let struct_arr = StructArray::try_new(
        FieldNames::from(["url"]),
        vec![dict_arr],
        8,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    let mut segs =
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], &mut vx_ctx).expect("peel");

    // Build an `octet_length(col0)` ComputedColSpec.
    let in_schema = super::dict_eval::single_col_schema(&Field::new("url", DataType::Utf8, true));
    let df_ctx = SessionContext::new();
    let octet_fn = df_ctx.state().scalar_functions()["octet_length"].clone();
    let octet_expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> =
        Arc::new(datafusion::physical_expr::ScalarFunctionExpr::new(
            "octet_length",
            octet_fn,
            vec![Arc::new(Column::new("url", 0))],
            Arc::new(Field::new("len", DataType::Int32, true)),
            datafusion::config::ConfigOptions::default().into(),
        ));
    let spec = super::dict_eval::ComputedColSpec::new(
        octet_expr,
        vec![0],
        Arc::clone(&in_schema),
        Arc::new(Field::new("len", DataType::Int32, true)),
    );
    assert_eq!(
        spec.native_kernel,
        Some(super::dict_eval::NativeKernel::ByteLength)
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let shared_eval = super::dict_eval::SharedDictEvalRegistry::new(&pool);
    let mut eval_cache = super::dict_eval::DictEvalCache::default();
    let mut eval_ctx = super::dict_eval::DictEvalCtx {
        cache: &mut eval_cache,
        shared_eval: &shared_eval,
        shared_dicts: None,
        session: &session,
        ctx: &mut vx_ctx,
    };
    super::dict_eval::materialize_computed_cols(&mut segs[0], &[spec], &mut eval_ctx)
        .expect("materialize byte_length");
    assert!(
        !shared.is_cached(),
        "Native ByteLength over Dict(Shared(OnPair)) MUST NOT decompress OnPair!"
    );

    // 2. Fallible CAST(str AS INT) over Dict with an unreferenced invalid entry MUST NOT fail!
    let dict_vals = VarBinViewArray::from_iter_nullable_str(vec![
        Some("42"),
        Some("100"),
        Some("not_an_integer"), // unreferenced by codes!
    ])
    .into_array();
    let codes = PrimitiveArray::from_iter([0u16, 1, 0, 1]).into_array();
    let dict_arr = DictArray::try_new(codes, dict_vals)
        .expect("dict")
        .into_array();
    let struct_arr = StructArray::try_new(
        FieldNames::from(["s"]),
        vec![dict_arr],
        4,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    let mut segs =
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], &mut vx_ctx).expect("peel");
    let cast_schema = super::dict_eval::single_col_schema(&Field::new("s", DataType::Utf8, true));
    let cast_expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> = Arc::new(CastExpr::new(
        Arc::new(Column::new("s", 0)),
        DataType::Int32,
        None,
    ));
    let cast_spec = super::dict_eval::ComputedColSpec::new(
        cast_expr,
        vec![0],
        cast_schema,
        Arc::new(Field::new("c", DataType::Int32, true)),
    );
    let shared_eval2 = super::dict_eval::SharedDictEvalRegistry::new(&pool);
    let mut eval_cache2 = super::dict_eval::DictEvalCache::default();
    let mut eval_ctx2 = super::dict_eval::DictEvalCtx {
        cache: &mut eval_cache2,
        shared_eval: &shared_eval2,
        shared_dicts: None,
        session: &session,
        ctx: &mut vx_ctx,
    };
    super::dict_eval::materialize_computed_cols(&mut segs[0], &[cast_spec], &mut eval_ctx2)
        .expect("fallible CAST on unreferenced dict entry must fall back cleanly without failing");
    let mut dict_cache = DictValuesCache::default();
    let mut vals = Vec::new();
    let mut valid = Vec::new();
    let has_nulls = super::vector::resolve_i64_segment(
        &segs[0].columns[1],
        4,
        &mut dict_cache,
        &mut vx_ctx,
        &mut vals,
        &mut valid,
    )
    .expect("resolve cast");
    assert!(!has_nulls);
    assert_eq!(vals, vec![42, 100, 42, 100]);
}

/// Checks shared dictionary reuse and mixed dictionary merge results.
///
/// # Panics
///
/// Panics if setup fails or the result or memory contract is violated.
#[tokio::test]
async fn compressed_onpair_shared_dict_zero_decompression_and_mixed_dict_parity() {
    use arrow::array::Array as _;
    use vortex::layout::arrays::shared::SharedArrayExt as _;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());

    // 1. Shared-dict test: two separate OnPair chunks sharing the EXACT same OnPair dictionary
    //    must keep compressed tokens through Phase 1 AND Phase 2 with ZERO decompression!
    let mut all_urls: Vec<Option<String>> = Vec::new();
    for i in 0..200 {
        let s = match i % 5 {
            0 => Some(format!(
                "https://news.ycombinator.com/item?id={}",
                1000 + (i % 7)
            )),
            1 => Some(format!(
                "https://docs.vortex.dev/encodings/onpair/section/{}",
                i % 3
            )),
            2 => Some("short".to_owned()),
            3 => Some(String::new()),
            _ => None,
        };
        all_urls.push(s);
    }
    let full_vbv =
        VarBinViewArray::from_iter_nullable_str(all_urls.iter().map(Option::as_deref)).into_array();
    let full_onpair =
        vortex_onpair::onpair_compress(&full_vbv, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair compress")
            .into_array();
    let chunk1 = full_onpair.slice(0..100).expect("slice 0..100");
    let chunk2 = full_onpair.slice(100..200).expect("slice 100..200");
    let shared1 = Shared::new(chunk1);
    let shared2 = Shared::new(chunk2);

    let struct1 = StructArray::try_new(
        FieldNames::from(["url"]),
        vec![shared1.clone().into_array()],
        100,
        Validity::NonNullable,
    )
    .expect("struct1")
    .into_array();
    let struct2 = StructArray::try_new(
        FieldNames::from(["url"]),
        vec![shared2.clone().into_array()],
        100,
        Validity::NonNullable,
    )
    .expect("struct2")
    .into_array();

    let segs1 = peel_scan_batch(VortexScanBatch::Vortex(struct1), &[0], &mut vx_ctx).expect("p1");
    let segs2 = peel_scan_batch(VortexScanBatch::Vortex(struct2), &[0], &mut vx_ctx).expect("p2");

    let layout = KeyLayout::GermanStr(super::key_layout::StrKeySchema {
        proj_col: 0,
        data_type: DataType::Utf8View,
        nullable: true,
    });
    let aggs = vec![super::agg_state::AggKind::CountStar];
    let scatter_spec = super::agg_state::ScatterSpec::build(&aggs);
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, true);
    let mut state = super::ingest::WorkerState::new(&layout, &aggs, &scatter_spec, None);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = shared_dicts.snapshot();
    let mut arena = StrArena::new();
    let mut bufs = super::ingest::SegmentScratchBufs::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    for seg in segs1.iter().chain(segs2.iter()) {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        state
            .ingest_segment(seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
            .expect("ingest shared onpair");
    }
    {
        let mut scratch = super::vector::WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        state
            .flush_pending_dict_pre_agg(&aggs, &mut scratch)
            .expect("flush pending dict");
    }
    dict_cache.clear();
    let frozen_dicts = shared_dicts.freeze().expect("freeze");
    assert!(
        frozen_dicts.has_any_compressed(),
        "shared OnPair chunks must register as compressed"
    );
    assert!(
        !frozen_dicts.has_mixed_compressed(),
        "shared OnPair chunks with identical dictionary must NOT trigger mixed fallback"
    );
    assert!(
        !shared1.is_cached() && !shared2.is_cached(),
        "Phase 1 over shared OnPair chunks MUST NOT decompress OnPair!"
    );

    let arenas = vec![arena.into_vec()];
    let store = StrStore::new(frozen_dicts.as_slice(), &arenas);
    let p1_res = super::memory::IngestReservationPool::default();
    let plan = crate::oracle::hash_partition::PartitionPlan::default_plan();
    let mut data = super::assemble_ingest_partitions(
        vec![state],
        &layout,
        &aggs,
        &store,
        plan.num_partitions(),
        &pool,
        &p1_res,
    )
    .expect("assemble");
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8View, true),
        Field::new("c", DataType::Int64, false),
    ]));
    let ingest = Arc::new(super::partitions::IngestOutput {
        merge_grant: super::merge::MergeAdmission::acquire(&mut data, &aggs, None, &pool, 1)
            .expect("admit merge"),
        borrowed_dicts: Arc::clone(&frozen_dicts),
        worker_arenas: arenas,
        partition_plan: plan,
        data,
        total_rows: 200,
        ingest_reservations: p1_res,
    });
    let mut actual_counts: std::collections::BTreeMap<Option<String>, i64> =
        std::collections::BTreeMap::new();
    let batches = super::merge::aggregate_output_partition(super::merge::MergeRunRequest {
        out_part: 0,
        num_out_parts: 1,
        ingest: &ingest,
        aggs: &aggs,
        scatter_spec: &scatter_spec,
        mode: super::agg_state::AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        output_schema: &out_schema,
        memory_pool: &pool,
    })
    .expect("merge");
    for rb in batches {
        let urls = rb
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::StringViewArray>()
            .expect("Utf8View");
        let cnts = rb
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("Int64");
        for r in 0..rb.num_rows() {
            let k = if urls.is_null(r) {
                None
            } else {
                Some(urls.value(r).to_owned())
            };
            *actual_counts.entry(k).or_insert(0) += cnts.value(r);
        }
    }
    assert!(
        !shared1.is_cached() && !shared2.is_cached(),
        "Phase 2 + output decoding over shared OnPair chunks MUST NOT bulk-decompress Shared(OnPair)!"
    );
    let mut expected_counts: std::collections::BTreeMap<Option<String>, i64> =
        std::collections::BTreeMap::new();
    for u in &all_urls {
        *expected_counts.entry(u.clone()).or_insert(0) += 1;
    }
    assert_eq!(
        actual_counts, expected_counts,
        "shared-dict compressed OnPair group counts mismatch"
    );

    // 2. Mixed-dict test: two OnPair chunks trained on DIFFERENT dictionaries with
    //    overlapping strings must detect mixed dicts, reconcile via `redecode_dirty_workers`,
    //    and produce 100% exact group counts!
    let mut chunk_a_strs: Vec<Option<String>> = Vec::new();
    let mut chunk_b_strs: Vec<Option<String>> = Vec::new();
    for i in 0..80 {
        chunk_a_strs.push(Some(format!(
            "https://alpha-only-corpus-aaaa.example.com/path/{}",
            i % 4
        )));
        chunk_b_strs.push(Some(format!(
            "https://zzzz-beta-corpus-9999.example.org/item/{}",
            i % 4
        )));
    }
    // Overlapping strings present in BOTH chunks under different OnPair dictionaries:
    for _ in 0..20 {
        chunk_a_strs.push(Some(
            "https://shared-overlap.example.net/very/long/url/that/exceeds/twelve/bytes".to_owned(),
        ));
        chunk_b_strs.push(Some(
            "https://shared-overlap.example.net/very/long/url/that/exceeds/twelve/bytes".to_owned(),
        ));
        chunk_a_strs.push(Some("tiny".to_owned()));
        chunk_b_strs.push(Some("tiny".to_owned()));
        chunk_a_strs.push(Some(String::new()));
        chunk_b_strs.push(Some(String::new()));
        chunk_a_strs.push(None);
        chunk_b_strs.push(None);
    }

    let onpair_a = vortex_onpair::onpair_compress(
        &VarBinViewArray::from_iter_nullable_str(chunk_a_strs.iter().map(Option::as_deref))
            .into_array(),
        vortex_onpair::Config::default(),
        &mut vx_ctx,
    )
    .expect("onpair_a")
    .into_array();
    let onpair_b = vortex_onpair::onpair_compress(
        &VarBinViewArray::from_iter_nullable_str(chunk_b_strs.iter().map(Option::as_deref))
            .into_array(),
        vortex_onpair::Config::default(),
        &mut vx_ctx,
    )
    .expect("onpair_b")
    .into_array();

    let s_a = StructArray::try_new(
        FieldNames::from(["url"]),
        vec![onpair_a],
        chunk_a_strs.len(),
        Validity::NonNullable,
    )
    .expect("s_a")
    .into_array();
    let s_b = StructArray::try_new(
        FieldNames::from(["url"]),
        vec![onpair_b],
        chunk_b_strs.len(),
        Validity::NonNullable,
    )
    .expect("s_b")
    .into_array();

    let segs_a = peel_scan_batch(VortexScanBatch::Vortex(s_a), &[0], &mut vx_ctx).expect("sa");
    let segs_b = peel_scan_batch(VortexScanBatch::Vortex(s_b), &[0], &mut vx_ctx).expect("sb");

    let shared_dicts_m = SharedBorrowedDictRegistry::new(&pool, true);
    let mut state_m = super::ingest::WorkerState::new(&layout, &aggs, &scatter_spec, None);
    let mut dict_cache_m = DictValuesCache::default();
    let mut local_dicts_m = shared_dicts_m.snapshot();
    let mut arena_m = StrArena::new();
    let mut bufs_m = super::ingest::SegmentScratchBufs::default();

    for seg in segs_a.iter().chain(segs_b.iter()) {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache_m,
            shared_dicts: &shared_dicts_m,
            shared_eval: None,
            local_dicts: &mut local_dicts_m,
            arena: &mut arena_m,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        state_m
            .ingest_segment(seg, &aggs, &scatter_spec, &mut scratch, &mut bufs_m)
            .expect("ingest mixed onpair");
    }
    {
        let mut scratch = super::vector::WorkerScratch {
            dict_cache: &mut dict_cache_m,
            shared_dicts: &shared_dicts_m,
            shared_eval: None,
            local_dicts: &mut local_dicts_m,
            arena: &mut arena_m,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        state_m
            .flush_pending_dict_pre_agg(&aggs, &mut scratch)
            .expect("flush pending dict mixed");
    }
    let saw_compressed_m = dict_cache_m.saw_compressed();
    assert!(
        saw_compressed_m,
        "worker observing compressed OnPair dict must set saw_compressed"
    );
    dict_cache_m.clear();
    state_m.flush_l2();
    let frozen_m = shared_dicts_m.freeze().expect("freeze mixed");
    assert!(
        frozen_m.has_mixed_compressed(),
        "two different OnPair dictionaries must be detected as mixed"
    );

    let mut worker_states_m = vec![state_m];
    let mut worker_arenas_m = vec![arena_m];
    let mut worker_res_m = vec![super::memory::TrackedReservation::new(
        "test[redecode]".to_owned(),
        &pool,
    )];
    super::redecode_dirty_workers(
        &mut worker_states_m,
        &mut worker_arenas_m,
        &mut worker_res_m,
        &[saw_compressed_m],
        &frozen_m,
    )
    .expect("redecode mixed");
    let arenas_m: Vec<Vec<u8>> = worker_arenas_m
        .into_iter()
        .map(StrArena::into_vec)
        .collect();
    let p1_res_m = super::memory::IngestReservationPool::default();
    let plan_m = crate::oracle::hash_partition::PartitionPlan::default_plan();
    let mut data_m = {
        let store_m = StrStore::new(frozen_m.as_slice(), &arenas_m);
        super::assemble_ingest_partitions(
            worker_states_m,
            &layout,
            &aggs,
            &store_m,
            plan_m.num_partitions(),
            &pool,
            &p1_res_m,
        )
        .expect("assemble")
    };
    let ingest_m = Arc::new(super::partitions::IngestOutput {
        merge_grant: super::merge::MergeAdmission::acquire(&mut data_m, &aggs, None, &pool, 1)
            .expect("admit merge"),
        borrowed_dicts: frozen_m,
        worker_arenas: arenas_m,
        partition_plan: plan_m,
        data: data_m,
        total_rows: (chunk_a_strs.len() + chunk_b_strs.len()) as u64,
        ingest_reservations: p1_res_m,
    });
    let mut actual_mixed: std::collections::BTreeMap<Option<String>, i64> =
        std::collections::BTreeMap::new();
    let batches = super::merge::aggregate_output_partition(super::merge::MergeRunRequest {
        out_part: 0,
        num_out_parts: 1,
        ingest: &ingest_m,
        aggs: &aggs,
        scatter_spec: &scatter_spec,
        mode: super::agg_state::AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        output_schema: &out_schema,
        memory_pool: &pool,
    })
    .expect("merge mixed");
    for rb in batches {
        let urls = rb
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::StringViewArray>()
            .expect("Utf8View");
        let cnts = rb
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("Int64");
        for r in 0..rb.num_rows() {
            let k = if urls.is_null(r) {
                None
            } else {
                Some(urls.value(r).to_owned())
            };
            *actual_mixed.entry(k).or_insert(0) += cnts.value(r);
        }
    }
    let mut expected_mixed: std::collections::BTreeMap<Option<String>, i64> =
        std::collections::BTreeMap::new();
    for u in chunk_a_strs.iter().chain(chunk_b_strs.iter()) {
        *expected_mixed.entry(u.clone()).or_insert(0) += 1;
    }
    assert_eq!(
        actual_mixed, expected_mixed,
        "mixed-dict OnPair reconciliation group counts mismatch"
    );

    // 3. Regression test (P1 #1): revisiting an evicted compressed OnPair dict after mixed
    //    mode disables compression must allocate a SEPARATE decoded slot (never alias the
    //    compressed slot index!).
    let shared_dicts_evict = SharedBorrowedDictRegistry::new(&pool, true);
    let mut dict_cache_e = DictValuesCache::default();
    let mut local_dicts_e = shared_dicts_evict.snapshot();
    let mut arena_e = StrArena::new();
    let (slot_a_comp, slot_a_dec, gstr_dec) = {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache_e,
            shared_dicts: &shared_dicts_evict,
            shared_eval: None,
            local_dicts: &mut local_dicts_e,
            arena: &mut arena_e,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        let a_ref = match &segs_a[0].columns[0] {
            super::vector::VortexColumn::OnPair { array, .. } => array.clone(),
            _ => panic!("expected OnPair column"),
        };
        let b_ref = match &segs_b[0].columns[0] {
            super::vector::VortexColumn::OnPair { array, .. } => array.clone(),
            _ => panic!("expected OnPair column"),
        };
        let slot_a_comp = scratch.get_or_decode_str(&a_ref).expect("a comp").dict_slot;
        // Second dict with different OnPair dictionary flips registry to Mixed.
        let _slot_b = scratch.get_or_decode_str(&b_ref).expect("b dec").dict_slot;
        assert!(
            !shared_dicts_evict.allow_compressed(),
            "mixed dict must disable compressed mode"
        );
        // Evict worker MRU cache and revisit `a_ref` while compressed mode is disabled!
        scratch.dict_cache.clear();
        let cached_a_dec = scratch.get_or_decode_str(&a_ref).expect("a dec revisit");
        let slot_a_dec = cached_a_dec.dict_slot;
        let (gs, _) = cached_a_dec.resolve(0, &hasher);
        (slot_a_comp, slot_a_dec, gs)
    };
    assert_ne!(
        slot_a_comp, slot_a_dec,
        "decoded revisit of evicted compressed dict must allocate a separate slot"
    );
    assert!(
        !gstr_dec.is_compressed_ref(),
        "decoded revisit must produce a non-compressed GermanStr"
    );
    let frozen_e = shared_dicts_evict.freeze().expect("freeze evict");
    let store_e = StrStore::new(frozen_e.as_slice(), &[]);
    store_e.with_bytes(gstr_dec, |opt| {
        assert_eq!(
            opt.map(|b| std::str::from_utf8(b).expect("valid utf8")),
            chunk_a_strs[0].as_deref(),
            "decoded revisit GermanStr must resolve to exact UTF-8 bytes"
        );
    });

    // 4. Regression test (P1 #2): Shared(Slice(non-OnPair VarBinView)) must NOT double-add
    //    slice_range.start to the ArrowFallback offset!
    let raw_non_onpair = VarBinViewArray::from_iter_str([
        "row_00_long_string",
        "row_01_long_string",
        "row_02_long_string",
        "row_03_long_string",
        "row_04_long_string",
        "row_05_long_string",
        "row_06_long_string",
    ])
    .into_array();
    let sliced_vbv = raw_non_onpair.slice(3..7).expect("slice 3..7");
    let shared_sliced_vbv = Shared::new(sliced_vbv);
    let s_vbv = StructArray::try_new(
        FieldNames::from(["s"]),
        vec![shared_sliced_vbv.into_array()],
        4,
        Validity::NonNullable,
    )
    .expect("struct shared slice vbv")
    .into_array();
    let segs_vbv = peel_scan_batch(VortexScanBatch::Vortex(s_vbv), &[0], &mut vx_ctx)
        .expect("peel shared slice vbv");
    let shared_dicts_v = SharedBorrowedDictRegistry::new(&pool, true);
    let mut dict_cache_v = DictValuesCache::default();
    let mut local_dicts_v = shared_dicts_v.snapshot();
    let mut arena_v = StrArena::new();
    let mut resolved_v = Vec::new();
    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache_v,
            shared_dicts: &shared_dicts_v,
            shared_eval: None,
            local_dicts: &mut local_dicts_v,
            arena: &mut arena_v,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        super::vector::resolve_str_segment(
            &segs_vbv[0].columns[0],
            4,
            &mut scratch,
            &mut resolved_v,
        )
        .expect("resolve shared slice vbv");
    }
    let store_v = StrStore::single(&local_dicts_v, arena_v.as_slice());
    let actual_v: Vec<String> = resolved_v
        .iter()
        .map(|&(gs, _)| {
            store_v.with_bytes(gs, |opt| {
                std::str::from_utf8(opt.expect("non-null"))
                    .expect("utf8")
                    .to_owned()
            })
        })
        .collect();
    assert_eq!(
        actual_v,
        vec![
            "row_03_long_string",
            "row_04_long_string",
            "row_05_long_string",
            "row_06_long_string",
        ],
        "Shared(Slice(non-OnPair)) must preserve exact slice window without double-offsetting"
    );
}

/// Verifies parallel global `COUNT(DISTINCT)` and parallel 64-sub-bucket skewed
/// grouped `COUNT(DISTINCT)` parity across integer and string value types.
#[tokio::test]
async fn parallel_count_distinct_global_and_skewed_grouped_parity() {
    // 1. Global parallel COUNT(DISTINCT) over multiple Vortex files with NULLs and `""`.
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int32, false),
        Field::new("uid", DataType::Int64, true),
        Field::new("tag", DataType::Utf8View, true),
    ]));
    let build_batch = |offset: i32, count: i32| -> RecordBatch {
        let g: Vec<i32> = (0..count)
            .map(|i| if i % 5 == 0 { 0 } else { (i % 7) + 1 })
            .collect();
        let uid: Vec<Option<i64>> = (0..count)
            .map(|i| {
                if i % 11 == 0 {
                    None
                } else {
                    Some(i64::from((offset + i) % 9_000))
                }
            })
            .collect();
        let tag: Vec<Option<String>> = (0..count)
            .map(|i| match i % 13 {
                0 => None,
                1 => Some(String::new()),
                _ => Some(format!("tag_{}", (offset + i) % 3_500)),
            })
            .collect();
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(g)),
                Arc::new(Int64Array::from(uid)),
                Arc::new(arrow::array::StringViewArray::from(tag)),
            ],
        )
        .expect("batch")
    };
    let ctx = setup_vortex_table(
        &[build_batch(0, 12_000), build_batch(6_000, 12_000)],
        4,
        None,
    )
    .await;

    assert_sql_parity(
        &ctx,
        "SELECT COUNT(DISTINCT uid), COUNT(DISTINCT tag), COUNT(*) FROM t",
        "layout=Empty",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(DISTINCT uid), COUNT(DISTINCT tag), COUNT(*) FROM t GROUP BY g ORDER BY g",
        "layout=FixedU32",
    )
    .await;
}

/// Verifies hoisted same-dict co-pre-aggregation and L2 buffer reuse across
/// `INGEST_L2_MAX_ENTRIES` flush with `COUNT(*)`, `AVG`, `MIN`, and `MAX` bytes.
#[tokio::test]
async fn same_dict_co_pre_agg_l2_flush_reuse_parity() {
    // >16,384 distinct dictionary keys so `ingest_pre_resolved_dict_run` crosses
    // `INGEST_L2_MAX_ENTRIES` and exercises `flush_l2_to_parts(true)` L2 buffer reuse
    // with CountStar + Avg(octet_length) + MinBytes + MaxBytes.
    let schema = Arc::new(Schema::new(vec![Field::new(
        "referer",
        DataType::Utf8View,
        true,
    )]));
    let n = 40_000i32;
    let mut refs: Vec<Option<String>> = Vec::with_capacity(usize::try_from(n).expect("positive"));
    for i in 0..n {
        if i % 50 == 0 {
            refs.push(None);
        } else {
            let domain_id = i % 19_000;
            refs.push(Some(format!(
                "https://domain-{domain_id:05}.example.com/page/{}",
                i % 3
            )));
        }
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(arrow::array::StringViewArray::from(refs))],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 1, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT regexp_replace(referer, '^https?://([^/]+)/.*$', '$1') AS host, \
                COUNT(*) AS c, \
                AVG(octet_length(referer)) AS avg_len, \
                MIN(referer) AS min_ref, \
                MAX(referer) AS max_ref \
         FROM t \
         GROUP BY host \
         ORDER BY c DESC, host ASC \
         LIMIT 25",
        "layout=GermanStr",
    )
    .await;
}

/// Verifies monomorphized Phase 1 (`ResolvedScatterCol::scatter_by_indices`) and
/// Phase 2 (`TypedScatterCol::scatter_by_indices`) scatter with mixed nullable and
/// non-nullable `I16`, `I32`, `I64`, `F64`, `Bool`/`COUNT`, and `Str` columns,
/// skewing >32,768 rows into one partition so Phase 2 32-way sub-bucket scatter
/// is guaranteed to execute.
#[tokio::test]
async fn monomorphized_scatter_mixed_nullable_and_non_nullable_parity() {
    // First 20,000 rows have distinct keys (crossing INGEST_L2_MAX_ENTRIES into
    // Phase 1 Scattered mode); remaining 38,000 rows share key 0 so its partition
    // exceeds PHASE2_DIRECT_THRESHOLD (32,768) and runs Phase 2 32-way sub-bucket
    // `TypedScatterCol::scatter_by_indices`.
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("v_i16_nn", DataType::Int16, false),
        Field::new("v_i16_null", DataType::Int16, true),
        Field::new("v_i32_nn", DataType::Int32, false),
        Field::new("v_i32_null", DataType::Int32, true),
        Field::new("v_i64_null", DataType::Int64, true),
        Field::new("v_f64_nn", DataType::Float64, false),
        Field::new("v_f64_null", DataType::Float64, true),
        Field::new("v_str", DataType::Utf8View, true),
    ]));
    let n = 58_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut k = Vec::with_capacity(cap);
    let mut v_i16_nn = Vec::with_capacity(cap);
    let mut v_i16_null = Vec::with_capacity(cap);
    let mut v_i32_nn = Vec::with_capacity(cap);
    let mut v_i32_null = Vec::with_capacity(cap);
    let mut v_i64_null = Vec::with_capacity(cap);
    let mut v_f64_nn = Vec::with_capacity(cap);
    let mut v_f64_null = Vec::with_capacity(cap);
    let mut v_str = Vec::with_capacity(cap);
    for i in 0..n {
        k.push(if i < 20_000 { i } else { 0 });
        let s16 = i16::try_from(i % 500).expect("fits i16");
        v_i16_nn.push(s16);
        v_i16_null.push((i % 7 != 0).then_some(s16));
        v_i32_nn.push(i % 10_000);
        v_i32_null.push((i % 9 != 0).then_some(i % 10_000));
        v_i64_null.push((i % 11 != 0).then_some(i64::from(i) * 3));
        v_f64_nn.push(f64::from(i % 250) * 0.5);
        v_f64_null.push((i % 5 != 0).then_some(f64::from(i % 250) * 1.25));
        v_str.push((i % 13 != 0).then(|| format!("val_{:05}", i % 1000)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(k)),
            Arc::new(arrow::array::Int16Array::from(v_i16_nn)),
            Arc::new(arrow::array::Int16Array::from(v_i16_null)),
            Arc::new(Int32Array::from(v_i32_nn)),
            Arc::new(Int32Array::from(v_i32_null)),
            Arc::new(Int64Array::from(v_i64_null)),
            Arc::new(arrow::array::Float64Array::from(v_f64_nn)),
            Arc::new(arrow::array::Float64Array::from(v_f64_null)),
            Arc::new(arrow::array::StringViewArray::from(v_str)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 1, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT k, \
                SUM(v_i16_nn), SUM(v_i16_null), \
                SUM(v_i32_nn), COUNT(v_i32_null), \
                SUM(v_i64_null), \
                AVG(v_f64_nn), MIN(v_f64_null), \
                MIN(v_str), MAX(v_str) \
         FROM t \
         GROUP BY k \
         ORDER BY k ASC \
         LIMIT 30",
        "layout=FixedU32",
    )
    .await;
}

/// Verifies chunked Phase 1 `PartitionScatter` block rolling across
/// `SCATTER_BLOCK_CAP` (`8,192`) with >16,384 rows in a single partition for
/// both mixed nullable/non-nullable scatter columns and `COUNT(*)` RLE blocks.
#[tokio::test]
async fn chunked_ingest_scatter_block_rolling_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("v_i16", DataType::Int16, true),
        Field::new("v_i64", DataType::Int64, false),
        Field::new("v_f64", DataType::Float64, true),
        Field::new("v_str", DataType::Utf8View, true),
    ]));
    // First 20,000 rows overflow L2 into Scattered mode; next 25,000 rows alternate
    // between two keys in the same partition (breaking RLE) to roll multiple 8,192-row
    // scatter blocks in one partition.
    let n = 45_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut k = Vec::with_capacity(cap);
    let mut v_i16 = Vec::with_capacity(cap);
    let mut v_i64 = Vec::with_capacity(cap);
    let mut v_f64 = Vec::with_capacity(cap);
    let mut v_str = Vec::with_capacity(cap);
    for i in 0..n {
        let key = if i < 20_000 {
            i
        } else if i % 2 == 0 {
            0
        } else {
            16
        };
        k.push(key);
        v_i16.push((i % 5 != 0).then(|| i16::try_from(i % 200).expect("fits i16")));
        v_i64.push(i64::from(i % 1000) * 7);
        v_f64.push((i % 7 != 0).then(|| f64::from(i % 300) * 0.25));
        v_str.push((i % 11 != 0).then(|| format!("blk_{:04}", i % 500)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(k)),
            Arc::new(arrow::array::Int16Array::from(v_i16)),
            Arc::new(Int64Array::from(v_i64)),
            Arc::new(arrow::array::Float64Array::from(v_f64)),
            Arc::new(arrow::array::StringViewArray::from(v_str)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 1, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT k, COUNT(*) AS c, SUM(v_i16), SUM(v_i64), AVG(v_f64), MIN(v_str), MAX(v_str) \
         FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 20",
        "layout=FixedU32",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k, COUNT(*) AS c FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 20",
        "layout=FixedU32",
    )
    .await;
}

/// Verifies hoisted `FixedKeySchema::pack_segment_u128` (zero-`memset` first column
/// and hoisted `PType` / `Dict` code dispatch) across signed/unsigned integer types,
/// nullable columns, dictionary-encoded integers, and multi-column key packing.
#[tokio::test]
async fn hoisted_pack_segment_u128_all_ptypes_and_dict_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("c_i8", DataType::Int8, true),
        Field::new("c_i16", DataType::Int16, false),
        Field::new("c_i32", DataType::Int32, true),
        Field::new("c_i64", DataType::Int64, true),
        Field::new("c_u8", DataType::UInt8, false),
        Field::new("c_u16", DataType::UInt16, true),
        Field::new("c_u32", DataType::UInt32, false),
        Field::new("c_u64", DataType::UInt64, true),
        Field::new("val", DataType::Int64, false),
    ]));
    let n = 8_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut c_i8 = Vec::with_capacity(cap);
    let mut c_i16 = Vec::with_capacity(cap);
    let mut c_i32 = Vec::with_capacity(cap);
    let mut c_i64 = Vec::with_capacity(cap);
    let mut c_u8 = Vec::with_capacity(cap);
    let mut c_u16 = Vec::with_capacity(cap);
    let mut c_u32 = Vec::with_capacity(cap);
    let mut c_u64 = Vec::with_capacity(cap);
    let mut val = Vec::with_capacity(cap);
    for i in 0..n {
        c_i8.push((i % 9 != 0).then(|| i8::try_from((i % 11) - 5).expect("fits i8")));
        c_i16.push(i16::try_from((i % 23) - 10).expect("fits i16"));
        c_i32.push((i % 7 != 0).then_some((i % 31) - 15));
        c_i64.push((i % 13 != 0).then_some(i64::from((i % 19) - 9) * 1_000_000_000));
        c_u8.push(u8::try_from(i % 7).expect("fits u8"));
        c_u16.push((i % 5 != 0).then(|| u16::try_from(i % 13).expect("fits u16")));
        c_u32.push(u32::try_from(i % 17).expect("fits u32"));
        c_u64.push((i % 11 != 0).then(|| u64::try_from(i % 29).expect("fits u64") + (1u64 << 62)));
        val.push(i64::from(i));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(arrow::array::Int8Array::from(c_i8)),
            Arc::new(arrow::array::Int16Array::from(c_i16)),
            Arc::new(Int32Array::from(c_i32)),
            Arc::new(Int64Array::from(c_i64)),
            Arc::new(arrow::array::UInt8Array::from(c_u8)),
            Arc::new(arrow::array::UInt16Array::from(c_u16)),
            Arc::new(arrow::array::UInt32Array::from(c_u32)),
            Arc::new(arrow::array::UInt64Array::from(c_u64)),
            Arc::new(Int64Array::from(val)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;

    // FixedU32 multi-column: nullable i8 + non-null i16 (9 + 16 = 25 bits).
    assert_sql_parity(
        &ctx,
        "SELECT c_i8, c_i16, SUM(val), COUNT(*) FROM t GROUP BY c_i8, c_i16 ORDER BY c_i8, c_i16",
        "layout=FixedU32",
    )
    .await;
    // FixedU64 multi-column (COUNT(*) stays FixedU64; non-null SUM(i64) promotes
    // to FixedU128 with inline payload packing since 58 + 64 = 122 <= 128 bits).
    assert_sql_parity(
        &ctx,
        "SELECT c_i32, c_u8, c_u16, COUNT(*) \
         FROM t GROUP BY c_i32, c_u8, c_u16 ORDER BY c_i32, c_u8, c_u16 LIMIT 50",
        "layout=FixedU64",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT c_i32, c_u8, c_u16, SUM(val), COUNT(*) \
         FROM t GROUP BY c_i32, c_u8, c_u16 ORDER BY c_i32, c_u8, c_u16 LIMIT 50",
        "layout=FixedU128",
    )
    .await;
    // FixedU128 multi-column: nullable i64 + non-null u32 (65 + 32 = 97 bits).
    assert_sql_parity(
        &ctx,
        "SELECT c_i64, c_u32, SUM(val), COUNT(*) \
         FROM t GROUP BY c_i64, c_u32 ORDER BY c_i64, c_u32 LIMIT 50",
        "layout=FixedU128",
    )
    .await;
    // FixedU128: nullable u64 + non-null u8 (65 + 8 = 73 bits).
    assert_sql_parity(
        &ctx,
        "SELECT c_u64, c_u8, SUM(val), COUNT(*) \
         FROM t GROUP BY c_u64, c_u8 ORDER BY c_u64, c_u8 LIMIT 50",
        "layout=FixedU128",
    )
    .await;
}

/// Verifies worker-scoped `redecode_dirty_workers` parity when multiple Vortex
/// files across multiple workers mix compressed `OnPair` dictionaries with
/// distinct dictionaries and plain/short strings (some workers `saw_compressed = true`,
/// others `false`).
#[tokio::test]
async fn worker_scoped_redecode_mixed_compressed_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("uid", DataType::Int64, true),
        Field::new("url", DataType::Utf8View, true),
        Field::new("v", DataType::Int64, false),
    ]));
    // Build 4 distinct files with different string distributions so Vortex produces
    // distinct OnPair dictionaries across files while parallel workers process them.
    let make_file_batch = |prefix: &str, seed: i32| -> RecordBatch {
        let n = 6_000i32;
        let cap = usize::try_from(n).expect("positive");
        let mut uid = Vec::with_capacity(cap);
        let mut url = Vec::with_capacity(cap);
        let mut v = Vec::with_capacity(cap);
        for i in 0..n {
            uid.push((i % 19 != 0).then_some(i64::from((i + seed) % 40)));
            let u = match i % 23 {
                0 => None,
                1 => Some(String::new()),
                _ => Some(format!(
                    "https://{prefix}.wyrd-analytics.example.org/events/segment-{}/item-{}?src=redecode",
                    (i + seed) % 120,
                    (i * 7 + seed) % 35
                )),
            };
            url.push(u);
            v.push(i64::from(i % 100));
        }
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(uid)),
                Arc::new(arrow::array::StringViewArray::from(url)),
                Arc::new(Int64Array::from(v)),
            ],
        )
        .expect("batch")
    };
    let batches = vec![
        make_file_batch("alpha-region-east", 0),
        make_file_batch("beta-region-west", 13),
        make_file_batch("gamma-region-north", 29),
        make_file_batch("delta-region-south", 47),
    ];
    let ctx = setup_vortex_table(&batches, 4, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT url, COUNT(*) AS c, SUM(v) FROM t GROUP BY url ORDER BY c DESC, url ASC LIMIT 25",
        "layout=GermanStr",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT uid, url, COUNT(*) AS c, SUM(v) \
         FROM t GROUP BY uid, url ORDER BY c DESC, uid ASC, url ASC LIMIT 25",
        "layout=FixedPlusStr",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT COUNT(DISTINCT url), COUNT(*) FROM t",
        "layout=Empty",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT uid, COUNT(DISTINCT url), COUNT(*) FROM t GROUP BY uid ORDER BY uid ASC",
        "layout=FixedU64",
    )
    .await;
}

/// Verifies single-column nullable fixed-key 1-slot `NULL` side accumulators
/// (`Int32` -> `FixedU32`, `Int64` -> `FixedU64`) with real `NULL` rows,
/// `COUNT(DISTINCT)`, `ORDER BY ... NULLS FIRST/LAST LIMIT K`, and unordered `LIMIT K`.
#[tokio::test]
async fn single_col_null_side_accumulator_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k32", DataType::Int32, true),
        Field::new("k64", DataType::Int64, true),
        Field::new("uid", DataType::Int64, true),
        Field::new("v", DataType::Int64, true),
    ]));
    let n = 10_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut k32 = Vec::with_capacity(cap);
    let mut k64 = Vec::with_capacity(cap);
    let mut uid = Vec::with_capacity(cap);
    let mut v = Vec::with_capacity(cap);
    for i in 0..n {
        k32.push((i % 10 != 0).then_some(i % 25));
        k64.push((i % 8 != 0).then_some(i64::from(i % 30) * 100_000_000_000));
        uid.push((i % 13 != 0).then_some(i64::from(i % 500)));
        v.push((i % 7 != 0).then_some(i64::from(i % 100)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(k32)),
            Arc::new(Int64Array::from(k64)),
            Arc::new(Int64Array::from(uid)),
            Arc::new(Int64Array::from(v)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // Nullable Int32 stays FixedU32 (4 B) with NULL side accumulator + COUNT(DISTINCT).
    assert_sql_parity(
        &ctx,
        "SELECT k32, COUNT(*) AS c, SUM(v), AVG(v), COUNT(DISTINCT uid) \
         FROM t GROUP BY k32 ORDER BY k32 ASC NULLS FIRST",
        "layout=FixedU32",
    )
    .await;
    // Nullable Int64 stays FixedU64 (8 B) with NULL side accumulator + TopK NULLS LAST.
    assert_sql_parity(
        &ctx,
        "SELECT k64, COUNT(*) AS c, SUM(v), COUNT(DISTINCT uid) \
         FROM t GROUP BY k64 ORDER BY k64 DESC NULLS LAST LIMIT 15",
        "layout=FixedU64",
    )
    .await;
    // Unordered LIMIT K with nullable Int32 (FixedU32) including NULL key.
    let df_vortex = ctx
        .sql("SELECT k32, COUNT(*) AS c FROM t GROUP BY k32 LIMIT 5")
        .await
        .expect("sql");
    let rows: usize = df_vortex
        .collect()
        .await
        .expect("collect")
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    assert_eq!(rows, 5);
}

/// Verifies generic `HAVING` predicate pushdown (standalone and fused with
/// `SortExec(fetch = K)`) plus fast numeric single-column `StreamingTopK`.
#[tokio::test]
async fn having_pushdown_and_fast_numeric_topk_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int32, false),
        Field::new("host", DataType::Utf8View, true),
        Field::new("v", DataType::Int64, true),
    ]));
    let n = 12_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut g = Vec::with_capacity(cap);
    let mut host = Vec::with_capacity(cap);
    let mut v = Vec::with_capacity(cap);
    for i in 0..n {
        let grp = if i % 3 == 0 { i % 10 } else { 10 + (i % 400) };
        g.push(grp);
        host.push(Some(format!("host-{grp:04}.example.com")));
        v.push((i % 17 != 0).then_some(i64::from(grp) * 10 + i64::from(i % 5)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(g)),
            Arc::new(arrow::array::StringViewArray::from(host)),
            Arc::new(Int64Array::from(v)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // Q28-shaped HAVING COUNT(*) > N ORDER BY COUNT(*) DESC LIMIT 10 -> pushes BOTH having & top_k!
    assert_sql_parity(
        &ctx,
        "SELECT host, COUNT(*) AS c, AVG(v) AS a \
         FROM t GROUP BY host HAVING COUNT(*) > 100 ORDER BY c DESC, host ASC LIMIT 10",
        "having=1, top_k=10",
    )
    .await;
    // Conjunctive HAVING with SUM and AVG.
    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(*) AS c, SUM(v) AS s, AVG(v) AS a \
         FROM t GROUP BY g HAVING SUM(v) >= 500 AND AVG(v) > 20.0 ORDER BY s DESC LIMIT 12",
        "having=2, top_k=12",
    )
    .await;
    // Standalone HAVING on global scalar aggregate (FilterExec over FusedScalarAggregateExec -> 0 rows).
    assert_fused_scalar_parity(
        &ctx,
        "SELECT COUNT(*) AS c FROM t HAVING COUNT(*) > 1000000",
    )
    .await;
    // Unsupported HAVING expression stays in outer FilterExec with exact parity.
    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(*) AS c, SUM(v) AS s \
         FROM t GROUP BY g HAVING SUM(v) + COUNT(*) > 1000 ORDER BY g ASC LIMIT 15",
        "layout=FixedU32",
    )
    .await;
}

/// Verifies `Q17` fixed-first short-circuit on `LockedKeys::FixedPlusStr` and
/// vectorized `FixedPlusStr` batched split across L2 and scattered modes.
#[tokio::test]
async fn fixed_first_locked_key_and_fixed_plus_str_batched_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("uid", DataType::Int64, true),
        Field::new("phrase", DataType::Utf8View, true),
        Field::new("v", DataType::Int64, true),
    ]));
    let n = 28_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut uid = Vec::with_capacity(cap);
    let mut phrase = Vec::with_capacity(cap);
    let mut v = Vec::with_capacity(cap);
    for i in 0..n {
        uid.push(Some(i64::from(i % 20_000)));
        phrase.push(match i % 7 {
            0 => Some(String::new()),
            1 => None,
            _ => Some(format!("search-phrase-{}", i % 200)),
        });
        v.push((i % 9 != 0).then_some(i64::from(i % 50)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(uid)),
            Arc::new(arrow::array::StringViewArray::from(phrase)),
            Arc::new(Int64Array::from(v)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // Batched FixedPlusStr split crossing L2 -> Scattered mode with empty, NULL, and non-empty strings.
    assert_sql_parity(
        &ctx,
        "SELECT uid, phrase, COUNT(*) AS c, SUM(v) \
         FROM t GROUP BY uid, phrase ORDER BY c DESC, uid ASC, phrase ASC LIMIT 20",
        "layout=FixedPlusStr",
    )
    .await;
    // Unordered LIMIT 10 (Q17-shaped) hitting FixedPlusStr fixed-first short-circuit.
    let df = ctx
        .sql("SELECT uid, phrase, COUNT(*) AS c FROM t GROUP BY uid, phrase LIMIT 10")
        .await
        .expect("sql");
    let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("plan"));
    let display = datafusion::physical_plan::displayable(plan.as_ref())
        .indent(true)
        .to_string();
    assert!(
        display.contains("FusedUnorderedLimitExec: limit=10"),
        "expected FusedUnorderedLimitExec: limit=10 in plan:\n{display}"
    );
    let rows: usize = collect(plan, ctx.task_ctx())
        .await
        .expect("collect")
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    assert_eq!(rows, 10);
}

/// Verifies skew-free `pair_hash` 2-stage grouped `COUNT(DISTINCT)` and chunked
/// 8,192-entry `DistinctWorkerStream` blocks under heavy Moscow-style key skew.
#[tokio::test]
async fn skewed_pair_hash_grouped_count_distinct_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("region", DataType::Int32, true),
        Field::new("uid", DataType::Int64, true),
        Field::new("tag", DataType::Utf8View, true),
    ]));
    let n = 36_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut region = Vec::with_capacity(cap);
    let mut uid = Vec::with_capacity(cap);
    let mut tag = Vec::with_capacity(cap);
    for i in 0..n {
        // 50% of rows hit region 229 (heavy skew), crossing multiple 8,192-entry blocks.
        let r = if i % 2 == 0 {
            Some(229)
        } else if i % 31 == 0 {
            None
        } else {
            Some(i % 20)
        };
        region.push(r);
        uid.push((i % 19 != 0).then_some(i64::from((i * 13) % 15_000)));
        tag.push((i % 17 != 0).then(|| format!("t_{}", (i * 7) % 4_000)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(region)),
            Arc::new(Int64Array::from(uid)),
            Arc::new(arrow::array::StringViewArray::from(tag)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT region, COUNT(DISTINCT uid), COUNT(DISTINCT tag), COUNT(*) \
         FROM t GROUP BY region ORDER BY region ASC NULLS FIRST",
        "layout=FixedU32",
    )
    .await;
}

/// Verifies native `TimestampSecondsPart` kernel (`second`, `minute`, `hour`)
/// against DataFusion `date_part(to_timestamp_seconds(...))` across positive,
/// zero, negative, and `NULL` epoch timestamps.
#[tokio::test]
async fn native_timestamp_seconds_part_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("ts32", DataType::Int32, true),
        Field::new("ts64", DataType::Int64, true),
    ]));
    let ts32_vals: Vec<Option<i32>> = vec![
        None,
        Some(0),
        Some(1),
        Some(59),
        Some(60),
        Some(3599),
        Some(3600),
        Some(86_399),
        Some(1_374_739_200),
        Some(-1),
        Some(-60),
        Some(-61),
        Some(-3600),
        Some(-3601),
        Some(-86_401),
    ];
    let ts64_vals: Vec<Option<i64>> = ts32_vals.iter().map(|v| v.map(i64::from)).collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(ts32_vals)),
            Arc::new(Int64Array::from(ts64_vals)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT date_part('minute', to_timestamp_seconds(ts32)) AS m, COUNT(*) \
         FROM t GROUP BY m ORDER BY m ASC NULLS FIRST",
        "VortexAggregateExec",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT date_part('hour', to_timestamp_seconds(ts64)) AS h, \
                date_part('second', to_timestamp_seconds(ts32)) AS s, COUNT(*) \
         FROM t GROUP BY h, s ORDER BY h ASC NULLS FIRST, s ASC NULLS FIRST",
        "VortexAggregateExec",
    )
    .await;
}

/// Verifies fused single-pass `FixedPlusStr` `COUNT(*)` scatter
/// (`scatter_spec.cols.is_empty()`) across `L2 -> Scattered` transitions with
/// `""`, `NULL`, and non-empty strings for both Vortex `Dict` and non-`Dict` columns.
#[tokio::test]
async fn fused_fixed_plus_str_count_only_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("uid", DataType::Int64, false),
        Field::new("dict_phrase", DataType::Utf8View, true),
        Field::new("raw_phrase", DataType::Utf8View, true),
    ]));
    // Two 38,000-row batches on a single worker: batch 1 overflows BOTH `main`
    // and `empty_str` past INGEST_L2_MAX_ENTRIES (16,384) into `scattered_mode`,
    // and batch 2 enters the hoisted `main.scattered_mode && es.scattered_mode` path.
    let make_batch = |offset: i32| {
        let n = 38_000i32;
        let cap = usize::try_from(n).expect("positive");
        let mut uid = Vec::with_capacity(cap);
        let mut dict_phrase = Vec::with_capacity(cap);
        let mut raw_phrase = Vec::with_capacity(cap);
        for j in 0..n {
            let i = offset + j;
            // ~19,000 distinct empty-string keys (j % 2 == 0) + ~19,000 non-empty/NULL
            // keys (j % 2 == 1) per batch so both L2 tables overflow on batch 1.
            uid.push(i64::from(i / 2));
            let kind = if j % 2 == 0 {
                0
            } else if j % 6 == 1 {
                1
            } else {
                2
            };
            dict_phrase.push(match kind {
                0 => Some(String::new()),
                1 => None,
                _ => Some(format!("d-{}", i % 32)),
            });
            raw_phrase.push(match kind {
                0 => Some(String::new()),
                1 => None,
                _ => Some(format!("unique-payload-row-{i}-{}", i % 7_919)),
            });
        }
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(uid)),
                Arc::new(arrow::array::StringViewArray::from(dict_phrase)),
                Arc::new(arrow::array::StringViewArray::from(raw_phrase)),
            ],
        )
        .expect("batch")
    };
    let ctx = setup_vortex_table(&[make_batch(0), make_batch(10_000)], 1, None).await;

    // Dict FixedPlusStr COUNT(*) (Q16/Q18 shape).
    assert_sql_parity(
        &ctx,
        "SELECT uid, dict_phrase, COUNT(*) AS c \
         FROM t GROUP BY uid, dict_phrase ORDER BY c DESC, uid ASC, dict_phrase ASC LIMIT 25",
        "layout=FixedPlusStr",
    )
    .await;
    // Non-Dict FixedPlusStr COUNT(*).
    assert_sql_parity(
        &ctx,
        "SELECT uid, raw_phrase, COUNT(*) AS c \
         FROM t GROUP BY uid, raw_phrase ORDER BY c DESC, uid ASC, raw_phrase ASC LIMIT 25",
        "layout=FixedPlusStr",
    )
    .await;
}

/// Verifies runtime `PartitionPlan` (`group_hash & plan.mask`) grouped `COUNT(DISTINCT)` parity across
/// both uniform high-cardinality groups (`Q13` shape) and heavily skewed groups
/// (`Q09` shape), plus global `COUNT(DISTINCT)` without thread oversubscription.
#[tokio::test]
async fn skewed_and_uniform_group_hash_count_distinct_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("skew_key", DataType::Int32, false),
        Field::new("unif_key", DataType::Utf8View, true),
        Field::new("uid", DataType::Int64, true),
    ]));
    let n = 24_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut skew_key = Vec::with_capacity(cap);
    let mut unif_key = Vec::with_capacity(cap);
    let mut uid = Vec::with_capacity(cap);
    for i in 0..n {
        skew_key.push(if i % 2 == 0 { 229 } else { i % 15 });
        unif_key.push((i % 23 != 0).then(|| format!("phrase_{}", i % 2_000)));
        uid.push((i % 17 != 0).then_some(i64::from((i * 11) % 6_000)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(skew_key)),
            Arc::new(arrow::array::StringViewArray::from(unif_key)),
            Arc::new(Int64Array::from(uid)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT skew_key, COUNT(DISTINCT uid) AS d, COUNT(*) AS c \
         FROM t GROUP BY skew_key ORDER BY d DESC, skew_key ASC",
        "layout=FixedU32",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT unif_key, COUNT(DISTINCT uid) AS d, COUNT(*) AS c \
         FROM t GROUP BY unif_key ORDER BY d DESC, unif_key ASC NULLS LAST LIMIT 30",
        "layout=GermanStr",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT COUNT(DISTINCT uid), COUNT(DISTINCT unif_key) FROM t",
        "layout=Empty",
    )
    .await;
}

/// Verifies compact word-packed `AccWordLayout` (`1 word = 8 B` for
/// `CountStar`/`Count`/`CountDistinct`, `2 words = 16 B` for `Sum`/`Avg`/`Min`/
/// `Max`/`MinBytes`/`MaxBytes`) across both `Final` and `Partial -> Final` modes.
#[tokio::test]
async fn compact_acc_words_all_aggs_final_and_partial_parity() {
    use super::agg_state::{AccWordLayout, AggKind};

    let sample_aggs = vec![
        AggKind::CountStar,
        AggKind::Count {
            proj_col: 1,
            input_type: DataType::Int64,
        },
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: true,
        },
        AggKind::Avg {
            proj_col: 2,
            input_type: DataType::Float64,
            input_nullable: true,
        },
        AggKind::Min {
            proj_col: 1,
            data_type: DataType::Int64,
            input_nullable: true,
        },
        AggKind::Max {
            proj_col: 1,
            data_type: DataType::Int64,
            input_nullable: true,
        },
        AggKind::MinBytes {
            proj_col: 3,
            data_type: DataType::Utf8View,
        },
        AggKind::MaxBytes {
            proj_col: 3,
            data_type: DataType::Utf8View,
        },
    ];
    let wl = AccWordLayout::new(&sample_aggs);
    assert_eq!(wl.offsets, vec![0, 1, 2, 4, 6, 8, 10, 12]);
    assert_eq!(
        wl.stride, 14,
        "2x 1-word + 6x 2-word = 14 words (112 B vs 128 B)"
    );

    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("vi", DataType::Int64, true),
        Field::new("vf", DataType::Float64, true),
        Field::new("vs", DataType::Utf8View, true),
        Field::new("vd", DataType::Int32, true),
    ]));
    let n = 6_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut k = Vec::with_capacity(cap);
    let mut vi = Vec::with_capacity(cap);
    let mut vf = Vec::with_capacity(cap);
    let mut vs = Vec::with_capacity(cap);
    let mut vd = Vec::with_capacity(cap);
    for i in 0..n {
        k.push(i % 250);
        vi.push((i % 7 != 0).then_some(i64::from(i % 97) - 30));
        vf.push((i % 9 != 0).then_some(f64::from(i % 53) * 0.5));
        vs.push((i % 11 != 0).then(|| format!("s_{:03}", i % 40)));
        vd.push((i % 13 != 0).then_some(i % 31));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(k)),
            Arc::new(Int64Array::from(vi)),
            Arc::new(Float64Array::from(vf)),
            Arc::new(arrow::array::StringViewArray::from(vs)),
            Arc::new(Int32Array::from(vd)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // COUNT(DISTINCT) with string MIN/MAX riders is declined by `FusedDistinctRidersExec`
    // (and `vortex_engine/count_distinct.rs` is retired), so verify exact SQL parity
    // on the fallback path while the non-distinct query below verifies `VortexAggregateExec`.
    assert_fallback_sql_parity(
        &ctx,
        "SELECT k, COUNT(*), COUNT(vi), SUM(vi), AVG(vf), MIN(vi), MAX(vi), MIN(vs), MAX(vs), COUNT(DISTINCT vd) \
         FROM t GROUP BY k ORDER BY k ASC LIMIT 40",
    )
    .await;
    // Partial -> Final parity (without COUNT(DISTINCT), which stays Final-only).
    assert_sql_parity(
        &ctx,
        "SELECT k, COUNT(*), COUNT(vi), SUM(vi), AVG(vf), MIN(vi), MAX(vi), MIN(vs), MAX(vs) \
         FROM t GROUP BY k ORDER BY k ASC LIMIT 40",
        "VortexAggregateExec",
    )
    .await;
}

/// Verifies streaming L1 `FastLanes` `BitPacked` dictionary code unpack
/// (`DictCodes::Packed` + `visit_dict_codes`) across `U8`, `U16`, and `U32`
/// codes, non-zero slice offsets, and nullable validity masks.
#[test]
fn fastlanes_bitpacked_dict_codes_streaming_parity() {
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;
    use vortex::session::VortexSession;

    use super::vector::{DictCodes, visit_dict_codes};

    let session = VortexSession::default();
    let mut ctx = session.create_execution_ctx();
    let len = 3_100usize; // > 3 FastLanes 1,024-element blocks + tail

    // U8 codes (bit_width = 5)
    let u8_vals: Vec<u8> = (0..len)
        .map(|i| u8::try_from(i % 29).expect("u8"))
        .collect();
    let u8_prim = PrimitiveArray::new(
        Buffer::from_iter(u8_vals.iter().copied()),
        Validity::NonNullable,
    );
    let u8_bp = bitpack_encode(&u8_prim, 5, None, &mut ctx)
        .expect("bitpack u8")
        .into_array();
    let u8_packed = DictCodes::Packed(u8_bp);
    for (off, slice_len) in [(0, len), (17, 2_050), (1_024, 1_025), (2_900, 200)] {
        let mut got = Vec::with_capacity(slice_len);
        visit_dict_codes(&u8_packed, off, slice_len, &mut ctx, |r, c| {
            assert_eq!(r, got.len());
            got.push(c);
        })
        .expect("visit u8");
        let expected: Vec<usize> = u8_vals[off..off + slice_len]
            .iter()
            .map(|&v| usize::from(v))
            .collect();
        assert_eq!(
            got, expected,
            "u8 packed mismatch at off={off}, len={slice_len}"
        );
    }

    // U16 codes (bit_width = 11, with nulls via Validity::from_iter)
    let u16_vals: Vec<u16> = (0..len)
        .map(|i| u16::try_from((i * 37) % 1_900).expect("u16"))
        .collect();
    let validity = Validity::from_iter((0..len).map(|i| i % 13 != 0));
    let u16_prim = PrimitiveArray::new(Buffer::from_iter(u16_vals.iter().copied()), validity);
    let u16_bp = bitpack_encode(&u16_prim, 11, None, &mut ctx)
        .expect("bitpack u16")
        .into_array();
    let u16_packed = DictCodes::Packed(u16_bp);
    for (off, slice_len) in [(0, len), (513, 1_537), (2_048, 1_052)] {
        let mut got = Vec::with_capacity(slice_len);
        visit_dict_codes(&u16_packed, off, slice_len, &mut ctx, |r, c| {
            assert_eq!(r, got.len());
            got.push(c);
        })
        .expect("visit u16");
        let expected: Vec<usize> = u16_vals[off..off + slice_len]
            .iter()
            .map(|&v| usize::from(v))
            .collect();
        assert_eq!(
            got, expected,
            "u16 packed mismatch at off={off}, len={slice_len}"
        );
    }

    // U32 codes (bit_width = 17)
    let u32_vals: Vec<u32> = (0..len)
        .map(|i| u32::try_from((i * 1_009) % 120_000).expect("u32"))
        .collect();
    let u32_prim = PrimitiveArray::new(
        Buffer::from_iter(u32_vals.iter().copied()),
        Validity::NonNullable,
    );
    let u32_bp = bitpack_encode(&u32_prim, 17, None, &mut ctx)
        .expect("bitpack u32")
        .into_array();
    let u32_packed = DictCodes::Packed(u32_bp);
    for (off, slice_len) in [(0, len), (33, 2_500)] {
        let mut got = Vec::with_capacity(slice_len);
        visit_dict_codes(&u32_packed, off, slice_len, &mut ctx, |r, c| {
            assert_eq!(r, got.len());
            got.push(c);
        })
        .expect("visit u32");
        let expected: Vec<usize> = u32_vals[off..off + slice_len]
            .iter()
            .map(|&v| usize::try_from(v).expect("usize"))
            .collect();
        assert_eq!(
            got, expected,
            "u32 packed mismatch at off={off}, len={slice_len}"
        );
    }
}

/// Verifies zero-copy [`CompressedOnPairDict`] (token bytes, offsets,
/// empty strings, NULLs, dictionary identity, and sliced `OnPair` arrays)
/// against [`vortex_onpair::OnPairCompressedView`].
#[test]
fn zero_copy_compressed_onpair_dict_parity() {
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::array::optimizer::ArrayOptimizer as _;
    use vortex::session::VortexSession;
    use vortex_onpair::{Config as OnPairConfig, OnPair, OnPairCompressedView, onpair_compress};

    use super::german_str::CompressedOnPairDict;

    let session = VortexSession::default();
    let mut ctx = session.create_execution_ctx();
    let rows: Vec<Option<String>> = (0..500)
        .map(|i| match i % 11 {
            0 => None,
            1 => Some(String::new()),
            _ => Some(format!(
                "https://example.com/path/segment-{}/item-{}",
                i % 17,
                i % 43
            )),
        })
        .collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(rows.iter().map(|s| s.as_deref()));
    let onpair_arr = onpair_compress(&vbv.into_array(), OnPairConfig::default(), &mut ctx)
        .expect("onpair compress")
        .into_array();
    let sliced_arr = onpair_arr
        .slice(25..325)
        .expect("slice onpair")
        .optimize_ctx(&ctx)
        .expect("optimize slice");

    let comp_full = CompressedOnPairDict::try_new(&onpair_arr, &mut ctx)
        .expect("try_new full")
        .expect("is OnPair");
    let comp_slice = CompressedOnPairDict::try_new(&sliced_arr, &mut ctx)
        .expect("try_new slice")
        .expect("is OnPair");

    assert!(comp_full.shares_dictionary_with(&comp_slice));
    assert!(comp_full.allocated_bytes() > 0);
    assert_eq!(comp_full.len(), rows.len());
    assert_eq!(comp_slice.len(), 300);

    let full_view =
        OnPairCompressedView::try_new(onpair_arr.as_opt::<OnPair>().expect("onpair"), &mut ctx)
            .expect("full view");
    for (i, expected_opt) in rows.iter().enumerate() {
        assert_eq!(comp_full.validity().value(i), expected_opt.is_some());
        assert_eq!(
            comp_full.is_empty_str(i),
            matches!(expected_opt.as_deref(), Some(""))
        );
        let expected_bytes: Vec<u8> = full_view
            .row_codes(i)
            .iter()
            .flat_map(|c| c.to_le_bytes())
            .collect();
        assert_eq!(comp_full.token_bytes_at(i), expected_bytes.as_slice());
    }

    let slice_view =
        OnPairCompressedView::try_new(sliced_arr.as_opt::<OnPair>().expect("onpair"), &mut ctx)
            .expect("slice view");
    for i in 0..300 {
        assert_eq!(comp_slice.validity().value(i), slice_view.is_valid(i));
        let expected_bytes: Vec<u8> = slice_view
            .row_codes(i)
            .iter()
            .flat_map(|c| c.to_le_bytes())
            .collect();
        assert_eq!(comp_slice.token_bytes_at(i), expected_bytes.as_slice());
    }
}

/// Verifies sparse `Dict` active-code `take()` decompression
/// (`len * 4 < values.len()`) matches full-dictionary decoding bit-for-bit
/// across duplicate codes, `NULL` codes, empty strings, and non-zero offsets,
/// without registering/decompressing the full dictionary.
#[test]
fn sparse_dict_active_code_take_parity() {
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::mask::Mask;
    use vortex::session::VortexSession;
    use vortex_onpair::{Config as OnPairConfig, onpair_compress};

    use super::german_str::{
        BYTE_HASHER_SEED, BorrowedDict, SharedBorrowedDictRegistry, StrArena, StrStore,
    };
    use super::vector::{
        DictCodes, DictValuesCache, VortexColumn, WorkerScratch, resolve_str_segment,
    };

    let session = VortexSession::default();
    let mut ctx = session.create_execution_ctx();
    let dict_len = 2_000usize;
    let dict_rows: Vec<Option<String>> = (0..dict_len)
        .map(|i| match i {
            0 => Some(String::new()),
            1 => None,
            _ => Some(format!("https://news.example.org/article/{i}/title-body")),
        })
        .collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(dict_rows.iter().map(|s| s.as_deref()));
    let values_arr = onpair_compress(&vbv.into_array(), OnPairConfig::default(), &mut ctx)
        .expect("onpair")
        .into_array();

    let total_codes = 200usize;
    let offset = 37usize;
    let slice_len = 120usize; // 120 * 4 = 480 < 2,000 -> sparse path!
    let codes_vec: Vec<u16> = (0..total_codes)
        .map(|i| u16::try_from((i * 19) % 40).expect("u16"))
        .collect();
    let codes_prim = PrimitiveArray::new(Buffer::from(codes_vec), Validity::NonNullable);
    let codes_validity = Mask::from_iter((0..total_codes).map(|i| i % 9 != 0));
    let col = VortexColumn::Dict {
        codes: DictCodes::Primitive(codes_prim),
        codes_validity,
        values: values_arr.clone(),
        compacted: None,
        offset,
        len: slice_len,
    };

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let shared_sparse = SharedBorrowedDictRegistry::new(&pool, false);
    let mut dict_cache_sparse = DictValuesCache::default();
    let mut local_dicts_sparse: Vec<BorrowedDict> = Vec::new();
    let mut arena_sparse = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut out_sparse = Vec::new();
    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache_sparse,
            shared_dicts: &shared_sparse,
            shared_eval: None,
            local_dicts: &mut local_dicts_sparse,
            arena: &mut arena_sparse,
            hasher: &hasher,
            ctx: &mut ctx,
        };
        resolve_str_segment(&col, slice_len, &mut scratch, &mut out_sparse)
            .expect("sparse resolve");
    }
    assert!(
        !shared_sparse.contains(&values_arr).expect("contains"),
        "sparse take() must NOT decompress or register the full dictionary"
    );

    // Compare against full-dictionary decode (pre-populate cache so sparse gate skips).
    let shared_full = SharedBorrowedDictRegistry::new(&pool, false);
    let mut dict_cache_full = DictValuesCache::default();
    let mut local_dicts_full: Vec<BorrowedDict> = Vec::new();
    let mut arena_full = StrArena::new();
    let mut out_full = Vec::new();
    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache_full,
            shared_dicts: &shared_full,
            shared_eval: None,
            local_dicts: &mut local_dicts_full,
            arena: &mut arena_full,
            hasher: &hasher,
            ctx: &mut ctx,
        };
        let _ = scratch.get_or_decode_str(&values_arr).expect("full decode");
        resolve_str_segment(&col, slice_len, &mut scratch, &mut out_full).expect("full resolve");
    }

    let frozen_sparse = shared_sparse.freeze().expect("freeze sparse");
    let frozen_full = shared_full.freeze().expect("freeze full");
    let arenas_sparse = vec![arena_sparse.into_vec()];
    let arenas_full = vec![arena_full.into_vec()];
    let store_sparse = StrStore::new(frozen_sparse.as_slice(), &arenas_sparse);
    let store_full = StrStore::new(frozen_full.as_slice(), &arenas_full);

    assert_eq!(out_sparse.len(), slice_len);
    assert_eq!(out_full.len(), slice_len);
    for r in 0..slice_len {
        let (gs_s, h_s) = out_sparse[r];
        let (gs_f, h_f) = out_full[r];
        assert_eq!(h_s, h_f, "hash mismatch at row {r}");
        let bs_s = store_sparse.with_bytes(gs_s, |b| b.map(<[u8]>::to_vec));
        let bs_f = store_full.with_bytes(gs_f, |b| b.map(<[u8]>::to_vec));
        assert_eq!(bs_s, bs_f, "string bytes mismatch at row {r}");
    }
}

/// Verifies runtime [`crate::oracle::hash_partition::PartitionPlan`] wide-width
/// fanout (`>= 64` partitions for 16 output partitions) and dynamic merge radix
/// shift parity with `COUNT(DISTINCT)`, `HAVING`, and `TopK`.
#[tokio::test]
async fn num_partitions_32_and_merge_shift5_parity() {
    use crate::oracle::hash_partition::{PartitionPlan, T1_DEFAULT_BYTES};

    let plan = PartitionPlan::for_estimate(0, 32, 16, 0, T1_DEFAULT_BYTES);
    assert_eq!(plan.num_partitions(), 64);
    assert_eq!(plan.radix_shift(), 6);

    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("d", DataType::Int64, true),
        Field::new("v", DataType::Int64, false),
    ]));
    let n = 40_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut k = Vec::with_capacity(cap);
    let mut d = Vec::with_capacity(cap);
    let mut v = Vec::with_capacity(cap);
    for i in 0..n {
        k.push(i % 2_500);
        d.push((i % 13 != 0).then_some(i64::from((i * 7) % 500)));
        v.push(i64::from(i % 31));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(k)),
            Arc::new(Int64Array::from(d)),
            Arc::new(Int64Array::from(v)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 16, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT k, COUNT(*) AS c, SUM(v) AS sv, COUNT(DISTINCT d) AS cd \
         FROM t GROUP BY k HAVING COUNT(*) > 10 ORDER BY cd DESC, k ASC LIMIT 30",
        "layout=FixedU32",
    )
    .await;
}

/// Verifies fused single-pass `Fixed` ingest scatter (`FixedU32`,
/// `FixedU64`, `FixedU128`) in `scattered_mode` across both `COUNT(*)` and
/// scattered-column aggregates (`SUM`, `MIN`).
#[tokio::test]
async fn fused_fixed_ingest_scatter_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k32", DataType::Int32, false),
        Field::new("k64", DataType::Int64, false),
        Field::new("k64b", DataType::Int64, false),
        Field::new("v", DataType::Int64, true),
    ]));
    // Two 22,000-row batches on 1 worker: batch 1 overflows INGEST_L2_MAX_ENTRIES
    // (16,384) into `scattered_mode`, and batch 2 enters `scatter_fixed_segment_fused`.
    let make_batch = |offset: i32| {
        let n = 22_000i32;
        let cap = usize::try_from(n).expect("positive");
        let mut k32 = Vec::with_capacity(cap);
        let mut k64 = Vec::with_capacity(cap);
        let mut k64b = Vec::with_capacity(cap);
        let mut v = Vec::with_capacity(cap);
        for j in 0..n {
            let i = offset + j;
            k32.push(i % 20_000);
            k64.push(i64::from(i % 20_000) * 1_000_003);
            k64b.push(i64::from(i % 20_000) * 7);
            v.push((j % 11 != 0).then_some(i64::from(j % 97)));
        }
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(k32)),
                Arc::new(Int64Array::from(k64)),
                Arc::new(Int64Array::from(k64b)),
                Arc::new(Int64Array::from(v)),
            ],
        )
        .expect("batch")
    };
    let ctx = setup_vortex_table(&[make_batch(0), make_batch(5_000)], 1, None).await;

    // FixedU32 COUNT(*) (count-only fused scatter).
    assert_sql_parity(
        &ctx,
        "SELECT k32, COUNT(*) AS c FROM t GROUP BY k32 ORDER BY c DESC, k32 ASC LIMIT 25",
        "layout=FixedU32",
    )
    .await;
    // FixedU64 with SUM + MIN (non-empty scatter_spec fused scatter).
    assert_sql_parity(
        &ctx,
        "SELECT k64, COUNT(*) AS c, SUM(v), MIN(v) \
         FROM t GROUP BY k64 ORDER BY c DESC, k64 ASC LIMIT 25",
        "layout=FixedU64",
    )
    .await;
    // FixedU128 (two Int64 keys -> u128) with SUM + MIN (Q32 shape).
    assert_sql_parity(
        &ctx,
        "SELECT k64, k64b, COUNT(*) AS c, SUM(v), MIN(v) \
         FROM t GROUP BY k64, k64b ORDER BY c DESC, k64 ASC, k64b ASC LIMIT 25",
        "layout=FixedU128",
    )
    .await;
}

/// Verifies `COUNT(DISTINCT)`-only ingest skip fast path preserves
/// `COUNT(DISTINCT) = 0` for groups whose distinct inputs are ALL `NULL`,
/// exact counts for mixed `NULL`/non-`NULL` groups, and exact counts for
/// non-null groups across both integer and string distinct columns.
#[tokio::test]
async fn count_distinct_only_all_null_and_mixed_groups_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("g", DataType::Int32, true),
        Field::new("d_int", DataType::Int64, true),
        Field::new("d_str", DataType::Utf8View, true),
    ]));
    let mut g = Vec::new();
    let mut d_int = Vec::new();
    let mut d_str = Vec::new();
    for i in 0..12_000i32 {
        match i % 4 {
            0 => {
                // Group 100..110: ALL distinct inputs are NULL -> MUST emit 0!
                g.push(Some(100 + (i % 10)));
                d_int.push(None);
                d_str.push(None);
            }
            1 => {
                // Group 200..210: mixed NULL and non-NULL distinct inputs.
                g.push(Some(200 + (i % 10)));
                d_int.push((i % 3 != 0).then_some(i64::from(i % 40)));
                d_str.push((i % 5 != 0).then(|| format!("s_{}", i % 25)));
            }
            2 => {
                // Group 300..310: zero NULLs (hits pure skip fast path).
                g.push(Some(300 + (i % 10)));
                d_int.push(Some(i64::from(i % 60)));
                d_str.push(Some(format!("p_{}", i % 35)));
            }
            _ => {
                // NULL group key with mixed NULL / non-NULL distinct inputs.
                g.push(None);
                d_int.push((i % 7 != 0).then_some(i64::from(i % 20)));
                d_str.push((i % 7 != 0).then(|| format!("n_{}", i % 15)));
            }
        }
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(g)),
            Arc::new(Int64Array::from(d_int)),
            Arc::new(arrow::array::StringViewArray::from(d_str)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(DISTINCT d_int) AS c FROM t GROUP BY g ORDER BY g ASC NULLS FIRST",
        "layout=FixedU32",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(DISTINCT d_str) AS c FROM t GROUP BY g ORDER BY g ASC NULLS FIRST",
        "layout=FixedU32",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT g, COUNT(DISTINCT d_int) AS ci, COUNT(DISTINCT d_str) AS cs \
         FROM t GROUP BY g ORDER BY g ASC NULLS FIRST",
        "layout=FixedU32",
    )
    .await;
}

/// Verifies `PrimaryWordThreshold` fast-reject preserves exact
/// multi-column `ORDER BY` tie-breaking at the Top-K cutoff boundary for both
/// `COUNT(*)` and signed `SUM(Int64)`.
#[tokio::test]
async fn topk_primary_word_fast_reject_tie_breaking_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("v", DataType::Int64, true),
    ]));
    let mut k = Vec::new();
    let mut v = Vec::new();
    // 5 winners with count=10 (sum=100), 200 tied groups at count=5 (sum=50),
    // and 500 losers with count=1..3 (rejected by PrimaryWordThreshold).
    for g in 0..5i32 {
        for _ in 0..10 {
            k.push(1_000 + g);
            v.push(Some(10));
        }
    }
    for g in 0..200i32 {
        for _ in 0..5 {
            k.push(2_000 + g);
            v.push(Some(10));
        }
    }
    for g in 0..500i32 {
        let reps = (g % 3) + 1;
        for _ in 0..reps {
            k.push(3_000 + g);
            v.push(Some(10));
        }
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int32Array::from(k)), Arc::new(Int64Array::from(v))],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // Limit 12 crosses the 200-way tie at count=5; secondary `k ASC` must pick 2000..2006.
    assert_sql_parity(
        &ctx,
        "SELECT k, COUNT(*) AS c FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 12",
        "top_k=12",
    )
    .await;
    // Same tie-breaking test on signed SUM(Int64).
    assert_sql_parity(
        &ctx,
        "SELECT k, SUM(v) AS sv FROM t GROUP BY k ORDER BY sv DESC, k ASC LIMIT 12",
        "top_k=12",
    )
    .await;
}

/// Verifies inline compressed `OnPair` [`GermanStr`] handles (`<= 12`
/// token bytes) and out-of-line compressed handles (`> 12` token bytes) across
/// both `SingleCompressed` register equality/decoding AND `SingleCompressed ->
/// Mixed` reconciliation.
#[test]
fn inline_compressed_onpair_single_and_mixed_parity() {
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::session::VortexSession;
    use vortex_onpair::{Config as OnPairConfig, onpair_compress};

    use super::german_str::{
        BYTE_HASHER_SEED, CompressedOnPairDict, GermanStr, SharedBorrowedDictRegistry, StrArena,
        StrOutputDecoder, StrStore, hash_opt_bytes,
    };

    let session = VortexSession::default();
    let mut ctx = session.create_execution_ctx();
    // Mix of short strings (compress to <= 12 token bytes -> inline!) and long
    // strings (compress to > 12 token bytes -> out-of-line dict ref!).
    let dict1_rows: Vec<Option<String>> = (0..300)
        .map(|i| match i % 5 {
            0 => Some(String::new()),
            1 => None,
            2 => Some(format!("short-{i}")),
            3 => Some(format!("https://a.io/{i}")),
            _ => Some(format!(
                "https://very-long-domain.example.com/section-{i}/subpath/alpha/beta/gamma/delta/epsilon/zeta/eta/theta/{i}"
            )),
        })
        .collect();
    let vbv1 = VarBinViewArray::from_iter_nullable_str(dict1_rows.iter().map(|s| s.as_deref()));
    let onpair1 = onpair_compress(&vbv1.into_array(), OnPairConfig::default(), &mut ctx)
        .expect("onpair1")
        .into_array();

    // Second distinct OnPair dict to trigger `SingleCompressed -> Mixed`.
    let dict2_rows: Vec<Option<String>> = (0..200)
        .map(|i| Some(format!("completely-different-vocab-{i}-zzzz-qqqq-xxxx")))
        .collect();
    let vbv2 = VarBinViewArray::from_iter_nullable_str(dict2_rows.iter().map(|s| s.as_deref()));
    let onpair2 = onpair_compress(&vbv2.into_array(), OnPairConfig::default(), &mut ctx)
        .expect("onpair2")
        .into_array();

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&pool, true);
    let comp1 = Arc::new(
        CompressedOnPairDict::try_new(&onpair1, &mut ctx)
            .expect("try_new 1")
            .expect("is OnPair"),
    );
    let (slot1, _) = reg
        .try_register_compressed(&onpair1, &comp1)
        .expect("reg1")
        .expect("single compressed");

    let mut handles = Vec::with_capacity(dict1_rows.len());
    let mut saw_inline_compressed = false;
    let mut saw_out_of_line_compressed = false;
    for (idx, row_opt) in dict1_rows.iter().enumerate() {
        let gs = if row_opt.is_none() {
            GermanStr::NULL
        } else {
            let tok = comp1.token_bytes_at(idx);
            let h =
                GermanStr::from_compressed_dict_entry(tok, slot1, u32::try_from(idx).expect("u32"));
            if h.is_compressed_inline() {
                saw_inline_compressed = true;
            } else if h.is_compressed_ref() {
                saw_out_of_line_compressed = true;
            }
            h
        };
        handles.push(gs);
    }
    assert!(
        saw_inline_compressed,
        "must exercise inline compressed OnPair"
    );
    assert!(
        saw_out_of_line_compressed,
        "must exercise out-of-line compressed OnPair"
    );

    // Trigger SingleCompressed -> Mixed by registering incompatible dict2.
    let comp2 = Arc::new(
        CompressedOnPairDict::try_new(&onpair2, &mut ctx)
            .expect("try_new 2")
            .expect("is OnPair"),
    );
    assert!(
        reg.try_register_compressed(&onpair2, &comp2)
            .expect("reg2")
            .is_none(),
        "incompatible dict must trigger Mixed mode"
    );
    let frozen = reg.freeze().expect("freeze");
    assert!(frozen.has_mixed_compressed());

    let arenas: Vec<Vec<u8>> = Vec::new();
    let store = StrStore::new(frozen.as_slice(), &arenas);
    let mut decoder = StrOutputDecoder::new();
    let mut redecode_arena = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    for (idx, (&gs, expected_opt)) in handles.iter().zip(dict1_rows.iter()).enumerate() {
        // Reflexive equality (2-instruction inline register compare for inline compressed!).
        assert!(store.eq(gs, gs), "reflexive eq failed at {idx}");
        let decoded: Option<String> = decoder
            .with_decoded_bytes(&store, gs, |opt| {
                opt.map(|b| String::from_utf8(b.to_vec()).expect("utf8"))
            })
            .expect("decode");
        assert_eq!(
            &decoded,
            expected_opt,
            "decoded mismatch at idx={idx} (inline={})",
            gs.is_compressed_inline()
        );
        // Simulate Mixed reconciliation into `redecode_arena`.
        if gs.is_compressed_ref() {
            let (redec_gs, redec_h) = decoder
                .with_decoded_bytes(&store, gs, |opt| {
                    (
                        GermanStr::from_opt_bytes_in_arena(opt, &mut redecode_arena),
                        hash_opt_bytes(&hasher, opt),
                    )
                })
                .expect("redecode");
            assert!(!redec_gs.is_compressed_ref());
            assert_eq!(
                redec_h,
                hash_opt_bytes(&hasher, expected_opt.as_deref().map(str::as_bytes))
            );
        }
    }
}

/// Verifies narrow `u64` (`total_bits <= 64`) AND wide `u128`
/// (`total_bits > 64`) `EmptyStrKeyState` sides in `FixedPlusStr` with empty
/// strings `""`, `NULL`s, and non-empty strings.
#[tokio::test]
async fn narrow_u64_and_wide_u128_empty_str_fixed_plus_str_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k1", DataType::Int64, false),
        Field::new("k2", DataType::Int64, false),
        Field::new("phrase", DataType::Utf8View, true),
        Field::new("v", DataType::Int64, true),
    ]));
    let n = 10_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut k1 = Vec::with_capacity(cap);
    let mut k2 = Vec::with_capacity(cap);
    let mut phrase = Vec::with_capacity(cap);
    let mut v = Vec::with_capacity(cap);
    for i in 0..n {
        k1.push(i64::from(i % 2_000));
        k2.push(i64::from((i * 7) % 1_500));
        phrase.push(match i % 4 {
            0 => Some(String::new()),
            1 => None,
            _ => Some(format!("p_{}", i % 40)),
        });
        v.push((i % 9 != 0).then_some(i64::from(i % 23)));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(k1)),
            Arc::new(Int64Array::from(k2)),
            Arc::new(arrow::array::StringViewArray::from(phrase)),
            Arc::new(Int64Array::from(v)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // Narrow u64 empty_str (k1: Int64 -> 64 bits <= 64) with COUNT(*) and SUM(v).
    assert_sql_parity(
        &ctx,
        "SELECT k1, phrase, COUNT(*) AS c FROM t GROUP BY k1, phrase ORDER BY c DESC, k1 ASC, phrase ASC LIMIT 25",
        "layout=FixedPlusStr",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k1, phrase, COUNT(*) AS c, SUM(v) FROM t GROUP BY k1, phrase ORDER BY c DESC, k1 ASC, phrase ASC LIMIT 25",
        "layout=FixedPlusStr",
    )
    .await;
    // Wide u128 empty_str (k1 + k2: 128 bits > 64) with COUNT(*) and SUM(v).
    assert_sql_parity(
        &ctx,
        "SELECT k1, k2, phrase, COUNT(*) AS c FROM t GROUP BY k1, k2, phrase ORDER BY c DESC, k1 ASC, k2 ASC, phrase ASC LIMIT 25",
        "layout=FixedPlusStr",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k1, k2, phrase, COUNT(*) AS c, SUM(v) FROM t GROUP BY k1, k2, phrase ORDER BY c DESC, k1 ASC, k2 ASC, phrase ASC LIMIT 25",
        "layout=FixedPlusStr",
    )
    .await;
}

/// Verifies cross-segment L1 same-dict pre-aggregation across multiple
/// segments sharing a computed `Dict` key (`REGEXP_REPLACE(referer, ...)`) with
/// `COUNT(*)`, `AVG(octet_length(referer))`, `MIN(referer)`, `HAVING`, and `NULL`s
/// (both `Final` and `Partial` modes).
#[tokio::test]
async fn cross_segment_same_dict_pre_agg_parity() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "referer",
        DataType::Utf8View,
        true,
    )]));
    let mut batches = Vec::new();
    for b in 0..4i32 {
        let mut refs = Vec::with_capacity(3_000);
        for i in 0..3_000i32 {
            let v = match (i + b) % 17 {
                0 => None,
                1 => Some(String::new()),
                _ => {
                    let dom = (i + b * 3) % 12;
                    let path = (i * 7 + b) % 80;
                    Some(format!(
                        "https://www.host{dom}.example.org/page/{path}?q={b}"
                    ))
                }
            };
            refs.push(v);
        }
        batches.push(
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(arrow::array::StringViewArray::from(refs))],
            )
            .expect("batch"),
        );
    }
    let ctx = setup_vortex_table(&batches, 2, None).await;
    assert_sql_parity(
        &ctx,
        "SELECT REGEXP_REPLACE(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, \
                AVG(octet_length(referer)) AS l, COUNT(*) AS c, MIN(referer) AS m \
         FROM t \
         WHERE referer <> '' \
         GROUP BY k \
         HAVING COUNT(*) > 50 \
         ORDER BY l DESC, k ASC LIMIT 20",
        "layout=GermanStr",
    )
    .await;
    // Also exercise nullable key + COUNT(*)-only cross-segment dict accumulation.
    assert_sql_parity(
        &ctx,
        "SELECT referer, COUNT(*) AS c FROM t GROUP BY referer ORDER BY c DESC, referer ASC LIMIT 25",
        "layout=GermanStr",
    )
    .await;

    // Verify distributed `Partial -> Final` parity on the same cross-segment
    // same-dict pre-aggregation queries (simulating follower `VortexAggregateExec(Partial)`
    // feeding leader `AggregateExec(Final)`).
    for sql in [
        "SELECT REGEXP_REPLACE(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, \
                AVG(octet_length(referer)) AS l, COUNT(*) AS c, MIN(referer) AS m \
         FROM t \
         WHERE referer <> '' \
         GROUP BY k \
         HAVING COUNT(*) > 50 \
         ORDER BY l DESC, k ASC LIMIT 20",
        "SELECT referer, COUNT(*) AS c FROM t GROUP BY referer ORDER BY c DESC, referer ASC LIMIT 25",
    ] {
        let df = ctx.sql(sql).await.expect("sql");
        let baseline_plan = df.create_physical_plan().await.expect("plan");
        let distributed_plan = Arc::clone(&baseline_plan)
            .transform_down(|node| {
                if let Some(agg) = node.downcast_ref::<AggregateExec>()
                    && *agg.mode() == datafusion::physical_plan::aggregates::AggregateMode::Partial
                {
                    return Ok(Transformed::yes(fuse_vortex_plans(Arc::clone(&node))));
                }
                Ok(Transformed::no(node))
            })
            .expect("transform")
            .data;
        let explain = displayable(distributed_plan.as_ref())
            .indent(true)
            .to_string();
        assert!(
            explain.contains("VortexAggregateExec: mode=Partial")
                || explain.contains("FusedScalarAggregateExec: mode=Partial")
                || explain.contains("FusedDictGroupExec: mode=Partial"),
            "expected follower Partial fusion for `{sql}`:\n{explain}"
        );
        let baseline = collect(baseline_plan, ctx.task_ctx())
            .await
            .expect("baseline");
        let distributed = collect(distributed_plan, ctx.task_ctx())
            .await
            .expect("distributed");
        assert_eq!(
            batches_to_sorted_lines(&baseline),
            batches_to_sorted_lines(&distributed),
            "K1 distributed Partial -> Final parity mismatch for `{sql}`"
        );
    }
}

/// Verifies single-flight deduplication in [`SharedBorrowedDictRegistry`]
/// across 8 concurrent threads simultaneously requesting both compressed `OnPair`
/// registration and decoded `VarBinViewArray` registration on the same dictionary.
#[test]
fn shared_dict_registry_single_flight_dedup_concurrent() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use datafusion::execution::memory_pool::UnboundedMemoryPool;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

    use super::german_str::{
        CompressedOnPairDict, SharedBorrowedDictRegistry, varbinview_allocated_bytes,
    };

    let strings: Vec<&str> = (0..128)
        .map(|i| match i % 4 {
            0 => "https://alpha.example.com/path/segment/one",
            1 => "https://beta.example.com/path/segment/two",
            2 => "https://gamma.example.com/path/segment/three",
            _ => "https://delta.example.com/path/segment/four",
        })
        .collect();
    let vbv = VarBinViewArray::from_iter_str(strings);
    let mut vx_ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
    let onpair_arr = vortex_onpair::onpair_compress(
        &vbv.into_array(),
        vortex_onpair::Config::default(),
        &mut vx_ctx,
    )
    .expect("onpair compress")
    .into_array();

    let pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
        Arc::new(UnboundedMemoryPool::default());
    let registry = Arc::new(SharedBorrowedDictRegistry::new(&pool, true));
    let n_threads = 8usize;

    // 1. Single-flight compressed OnPair registration: `build` must execute exactly once.
    let barrier = Arc::new(Barrier::new(n_threads));
    let comp_builds = Arc::new(AtomicUsize::new(0));
    let comp_results: Vec<(u32, usize)> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(n_threads);
        for _ in 0..n_threads {
            let reg = Arc::clone(&registry);
            let arr = onpair_arr.clone();
            let bar = Arc::clone(&barrier);
            let cnt = Arc::clone(&comp_builds);
            handles.push(s.spawn(move || {
                let mut local_ctx =
                    vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
                bar.wait();
                let (slot, comp) = reg
                    .get_or_try_register_compressed(&arr, || {
                        cnt.fetch_add(1, Ordering::SeqCst);
                        CompressedOnPairDict::try_new(&arr, &mut local_ctx).map(|o| o.map(Arc::new))
                    })
                    .expect("compressed register")
                    .expect("compressed hit");
                (slot, Arc::as_ptr(&comp) as usize)
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });
    assert_eq!(
        comp_builds.load(Ordering::SeqCst),
        1,
        "concurrent compressed OnPair registration must unpack at most once"
    );
    for r in &comp_results[1..] {
        assert_eq!(
            *r, comp_results[0],
            "all threads must share identical slot & Arc"
        );
    }

    // 2. Single-flight decoded VarBinViewArray registration: `decode` must execute exactly once.
    let barrier2 = Arc::new(Barrier::new(n_threads));
    let dec_builds = Arc::new(AtomicUsize::new(0));
    let dec_results: Vec<(u32, usize)> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(n_threads);
        for _ in 0..n_threads {
            let reg = Arc::clone(&registry);
            let arr = onpair_arr.clone();
            let bar = Arc::clone(&barrier2);
            let cnt = Arc::clone(&dec_builds);
            handles.push(s.spawn(move || {
                let mut local_ctx =
                    vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
                bar.wait();
                let (slot, dec) = reg
                    .get_or_register_decoded(&arr, || {
                        cnt.fetch_add(1, Ordering::SeqCst);
                        let decoded = arr
                            .clone()
                            .execute::<VarBinViewArray>(&mut local_ctx)
                            .expect("decode");
                        let validity = decoded
                            .validity()
                            .expect("validity")
                            .execute_mask(decoded.len(), &mut local_ctx)
                            .expect("mask");
                        let bytes = varbinview_allocated_bytes(&decoded, &validity);
                        Ok(Arc::new(
                            crate::storage::CachedDecodedVarBinView::new_uncached_with_bytes(
                                decoded, bytes,
                            ),
                        ))
                    })
                    .expect("decoded register");
                (slot, Arc::as_ptr(&dec) as usize)
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });
    assert_eq!(
        dec_builds.load(Ordering::SeqCst),
        1,
        "concurrent decoded dictionary registration must decompress at most once"
    );
    for r in &dec_results[1..] {
        assert_eq!(
            *r, dec_results[0],
            "all threads must share identical slot & Arc"
        );
    }
}

/// Verifies direct run-aware `RunEnd` scanning across sliced windows
/// (non-zero `ree.offset()` + segment slice offset), with and without NULL runs,
/// and for `DictCodes::RunEnd` dictionary code iteration.
#[test]
fn runend_direct_scan_sliced_with_and_without_nulls_parity() {
    use arrow::array::Array as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::runend::RunEndArrayExt as _;
    use vortex::array::arrays::{PrimitiveArray, RunEnd};
    use vortex::array::validity::Validity;

    use super::key_layout::vortex_col_to_arrow_slice;
    use super::vector::{
        DictCodes, DictValuesCache, VortexColumn, pack_fixed_col_into_u128, read_i64_col_row,
        resolve_f64_segment, resolve_i64_segment, resolve_u64_segment, visit_dict_codes,
    };

    let mut ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());

    // Runs: [10 x 5, NULL x 3, -7 x 4, 42 x 6] -> total 18 rows.
    let ends = PrimitiveArray::from_iter([5u32, 8, 12, 18]).into_array();
    let vals = PrimitiveArray::new(
        vortex::buffer::Buffer::from(vec![10i64, 0, -7, 42]),
        Validity::from_iter([true, false, true, true]),
    )
    .into_array();
    // Slice with non-zero ree.offset() = 3, length = 13 -> logical rows [3..16):
    // [10, 10, NULL, NULL, NULL, -7, -7, -7, -7, 42, 42, 42, 42]
    let ree =
        RunEnd::try_new_offset_length(ends.clone(), vals.clone(), 3, 13, &mut ctx).expect("ree");
    let expected: Vec<Option<i64>> = vec![
        Some(10),
        Some(10),
        None,
        None,
        None,
        Some(-7),
        Some(-7),
        Some(-7),
        Some(-7),
        Some(42),
        Some(42),
        Some(42),
        Some(42),
    ];

    // Further slice window inside VortexColumn::RunEnd (source_offset = 1, len = 10 -> expected[1..11]).
    let slice_off = 1usize;
    let slice_len = 10usize;
    let expected_win = &expected[slice_off..slice_off + slice_len];

    let ends_prim = ends.execute::<PrimitiveArray>(&mut ctx).expect("ends");
    let vals_prim = vals.execute::<PrimitiveArray>(&mut ctx).expect("vals");
    let vals_validity = vals_prim
        .as_ref()
        .validity()
        .expect("validity")
        .execute_mask(vals_prim.len(), &mut ctx)
        .expect("mask");
    let col = VortexColumn::RunEnd {
        ends: ends_prim.clone(),
        values: vals_prim,
        values_validity: vals_validity,
        offset: ree.offset() + slice_off,
        len: slice_len,
        source: ree.into_array(),
        source_offset: slice_off,
    };

    let mut dict_cache = DictValuesCache::default();
    let mut out_i64 = Vec::new();
    let mut out_valid = Vec::new();
    let has_nulls = resolve_i64_segment(
        &col,
        slice_len,
        &mut dict_cache,
        &mut ctx,
        &mut out_i64,
        &mut out_valid,
    )
    .expect("resolve_i64");
    assert!(has_nulls);
    for (r, &exp) in expected_win.iter().enumerate() {
        let got = (out_valid[r] != 0).then_some(out_i64[r]);
        assert_eq!(got, exp, "resolve_i64 mismatch at row {r}");
        assert_eq!(
            read_i64_col_row(&col, r, &mut dict_cache, &mut ctx).expect("row"),
            exp,
            "read_i64_col_row mismatch at row {r}"
        );
    }

    // Verify pack_fixed_col_into_u128 parity against expected window.
    let mut packed = Vec::new();
    let mut pack_valid = Vec::new();
    let pack_seg = super::vector::DecodedSegment {
        len: slice_len,
        columns: vec![col],
    };
    let pack_key_col = super::key_layout::FixedKeyCol {
        proj_col: 0,
        data_type: DataType::Int64,
        nullable: true,
        bit_offset: 0,
        bit_width: 64,
        null_bit: Some(64),
    };
    let pack_nulls = pack_fixed_col_into_u128(
        &pack_seg,
        &pack_key_col,
        super::vector::PackColMode {
            is_first: true,
            canonicalize_floats: true,
        },
        &mut dict_cache,
        &mut ctx,
        &mut packed,
        Some(&mut pack_valid),
    )
    .expect("pack_fixed");
    assert!(pack_nulls);
    for (r, &exp) in expected_win.iter().enumerate() {
        assert_eq!(pack_valid[r] != 0, exp.is_some());
        if let Some(v) = exp {
            let expected_word = (1u128 << 64) | u128::from(v.cast_unsigned());
            assert_eq!(packed[r], expected_word, "packed mismatch at row {r}");
        } else {
            assert_eq!(packed[r], 0, "null packed word must be 0 at row {r}");
        }
    }

    // Verify resolve_f64_segment & vortex_col_to_arrow_slice parity.
    let mut out_f64 = Vec::new();
    let f64_nulls = resolve_f64_segment(
        &pack_seg.columns[0],
        slice_len,
        &mut dict_cache,
        &mut ctx,
        &mut out_f64,
        &mut out_valid,
    )
    .expect("resolve_f64");
    assert!(f64_nulls);
    for (r, &exp) in expected_win.iter().enumerate() {
        let got = (out_valid[r] != 0).then_some(out_f64[r]);
        assert_eq!(got, exp.map(|v| v as f64));
    }
    let arrow_arr =
        vortex_col_to_arrow_slice(&pack_seg.columns[0], &DataType::Int64, &mut ctx).expect("arrow");
    let arrow_i64 = arrow_arr
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("Int64Array");
    assert_eq!(arrow_i64.len(), slice_len);
    for (r, &exp) in expected_win.iter().enumerate() {
        let got = (!arrow_i64.is_null(r)).then(|| arrow_i64.value(r));
        assert_eq!(got, exp);
    }

    // Verify non-null unsigned RunEnd (`resolve_u64_segment`) + `DictCodes::RunEnd`.
    let u_vals = PrimitiveArray::from_iter([1u32, 3, 2, 0]);
    let u_ree = RunEnd::try_new_offset_length(
        ends_prim.clone().into_array(),
        u_vals.clone().into_array(),
        2,
        14,
        &mut ctx,
    )
    .expect("u_ree");
    let u_col = VortexColumn::RunEnd {
        ends: ends_prim.clone(),
        values: u_vals.clone(),
        values_validity: vortex::mask::Mask::new_true(u_vals.len()),
        offset: u_ree.offset(),
        len: 14,
        source: u_ree.clone().into_array(),
        source_offset: 0,
    };
    let mut out_u64 = Vec::new();
    let u_nulls = resolve_u64_segment(
        &u_col,
        14,
        &mut dict_cache,
        &mut ctx,
        &mut out_u64,
        &mut out_valid,
    )
    .expect("resolve_u64");
    assert!(!u_nulls);
    let expected_codes = vec![1u64, 1, 1, 3, 3, 3, 2, 2, 2, 2, 0, 0, 0, 0];
    assert_eq!(out_u64, expected_codes);

    let dict_codes = DictCodes::RunEnd {
        ends: ends_prim,
        values: u_vals,
        ree_offset: u_ree.offset(),
        source: u_ree.into_array(),
    };
    let mut visited = Vec::new();
    visit_dict_codes(&dict_codes, 1, 10, &mut ctx, |r, c| {
        assert_eq!(r, visited.len());
        visited.push(u64::try_from(c).expect("u64"));
    })
    .expect("visit_dict_codes");
    assert_eq!(visited, expected_codes[1..11]);
    assert_eq!(dict_codes.read_at(4, &mut ctx).expect("read_at"), 3);
}

/// Verifies agg-outer, row-inner L2 accumulator updates across
/// mid-segment L2-to-scattered overflow (`> INGEST_L2_MAX_ENTRIES = 16,384`
/// distinct keys in a single segment) with `SUM`, `COUNT(*)`, `AVG`, `MIN(str)`
/// (exercising `StrStore::cmp_non_null` common-prefix register fast path), and
/// `COUNT(DISTINCT)` in both `Final` and `Partial -> Final` modes.
#[tokio::test]
async fn columnar_l2_mid_segment_overflow_and_cmp_fast_path_parity() {
    use super::german_str::{GermanStr, StrArena, StrStore};

    // 1. Unit-verify `StrStore::cmp_non_null` across every prefix/length boundary.
    let mut arena = StrArena::default();
    let samples = [
        "",
        "http",
        "http:",
        "http://a.com",
        "http://b.com",
        "http://www.example.org/a",
        "http://www.example.org/b",
        "https://a.com",
        "https://www.example.org/a",
    ];
    let gstrs: Vec<GermanStr> = samples
        .iter()
        .map(|s| GermanStr::from_bytes_in_arena(s.as_bytes(), &mut arena))
        .collect();
    let store = StrStore::single(&[], arena.as_slice());
    for (i, &sa) in samples.iter().enumerate() {
        for (j, &sb) in samples.iter().enumerate() {
            assert_eq!(
                store.cmp_non_null(gstrs[i], gstrs[j]),
                sa.as_bytes().cmp(sb.as_bytes()),
                "cmp_non_null mismatch for `{sa}` vs `{sb}`"
            );
        }
    }

    // 2. Mid-segment L2-to-scattered overflow (> 16,384 distinct keys in one batch)
    //    with SUM, COUNT(*), AVG, MIN(str), and COUNT(DISTINCT).
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, true),
        Field::new("adv", DataType::Int32, true),
        Field::new("res", DataType::Int32, true),
        Field::new("uid", DataType::Int64, true),
        Field::new("url", DataType::Utf8View, true),
    ]));
    let n = 22_000i32;
    let cap = usize::try_from(n).expect("positive");
    let mut k = Vec::with_capacity(cap);
    let mut adv = Vec::with_capacity(cap);
    let mut res = Vec::with_capacity(cap);
    let mut uid = Vec::with_capacity(cap);
    let mut url = Vec::with_capacity(cap);
    for i in 0..n {
        // First 18,000 rows insert 18,000 distinct keys (triggering L2 overflow at 16,384
        // mid-segment); remaining 4,000 rows hit existing keys across both L2 and scattered!
        let key = if i < 18_000 { i } else { i % 17_500 };
        k.push((i % 251 != 0).then_some(key));
        adv.push((i % 13 != 0).then_some(i % 7));
        res.push((i % 17 != 0).then_some(640 + (i % 5) * 160));
        uid.push((i % 19 != 0).then_some(i64::from(i % 9_000)));
        url.push((i % 23 != 0).then(|| {
            if i % 2 == 0 {
                format!("http://www.host{}.example.org/p/{}", i % 11, i % 97)
            } else {
                format!("https://www.host{}.example.org/p/{}", i % 11, i % 97)
            }
        }));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(k)),
            Arc::new(Int32Array::from(adv)),
            Arc::new(Int32Array::from(res)),
            Arc::new(Int64Array::from(uid)),
            Arc::new(arrow::array::StringViewArray::from(url)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;
    // COUNT(DISTINCT) with a string MIN(url) rider declines to ordinary DataFusion
    // execution now that `vortex_engine/count_distinct.rs` is retired; verify exact parity.
    assert_fallback_sql_parity(
        &ctx,
        "SELECT k, SUM(adv) AS s, COUNT(*) AS c, AVG(res) AS a, MIN(url) AS m, COUNT(DISTINCT uid) AS d \
         FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 30",
    )
    .await;
    // Also verify non-distinct Partial -> Final parity on the exact same mid-segment overflow table.
    let partial_sql = "SELECT k, SUM(adv) AS s, COUNT(*) AS c, AVG(res) AS a, MIN(url) AS m \
                       FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 30";
    let df = ctx.sql(partial_sql).await.expect("sql");
    let baseline_plan = df.create_physical_plan().await.expect("plan");
    let distributed_plan = Arc::clone(&baseline_plan)
        .transform_down(|node| {
            if let Some(agg) = node.downcast_ref::<AggregateExec>()
                && *agg.mode() == datafusion::physical_plan::aggregates::AggregateMode::Partial
            {
                return Ok(Transformed::yes(fuse_vortex_plans(Arc::clone(&node))));
            }
            Ok(Transformed::no(node))
        })
        .expect("transform")
        .data;
    let explain = displayable(distributed_plan.as_ref())
        .indent(true)
        .to_string();
    assert!(
        explain.contains("VortexAggregateExec: mode=Partial"),
        "expected follower Partial fusion:\n{explain}"
    );
    let baseline = collect(baseline_plan, ctx.task_ctx())
        .await
        .expect("baseline");
    let distributed = collect(distributed_plan, ctx.task_ctx())
        .await
        .expect("distributed");
    assert_eq!(
        batches_to_sorted_lines(&baseline),
        batches_to_sorted_lines(&distributed),
        "L4 mid-segment overflow Partial -> Final parity mismatch"
    );
}

/// Verifies that `WorkerState::flush_pending_dict_pre_agg` retires
/// `PendingDictPreAgg` scratch capacities before final reservation
/// synchronization so freed dictionary scratch does not remain charged against
/// a tight [`GreedyMemoryPool`] during merge.
#[test]
fn pending_dict_pre_agg_retires_reservation_before_merge_under_tight_pool() {
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, VarBinViewArray};
    use vortex::session::VortexSession;

    use super::agg_state::{AggKind, ScatterSpec};
    use super::german_str::{BYTE_HASHER_SEED, SharedBorrowedDictRegistry, StrArena};
    use super::ingest::{SegmentScratchBufs, WorkerState};
    use super::key_layout::{KeyLayout, StrKeySchema};
    use super::memory::TrackedReservation;
    use super::vector::{DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch};

    // Build a large dictionary (65,536 entries => >= 512 KiB `dict_counts` vector)
    // with only 4 distinct active codes touched so the flushed L2 output is tiny
    // while `PendingDictPreAgg` temporarily allocates > 512 KiB.
    let dict_len = 65_536usize;
    let dict_strs: Vec<String> = (0..dict_len).map(|i| format!("k{i:06}")).collect();
    let dict_refs: Vec<&str> = dict_strs.iter().map(String::as_str).collect();
    let dict_values = VarBinViewArray::from_iter_str(dict_refs).into_array();
    let codes_arr = PrimitiveArray::from_iter((0..1_024u32).map(|i| i % 4));
    let _dict_check = DictArray::try_new(codes_arr.clone().into_array(), dict_values.clone())
        .expect("valid dict");

    let seg = DecodedSegment {
        len: 1_024,
        columns: vec![VortexColumn::Dict {
            codes: DictCodes::Primitive(codes_arr),
            codes_validity: vortex::mask::Mask::new_true(1_024),
            values: dict_values,
            compacted: None,
            offset: 0,
            len: 1_024,
        }],
    };

    let layout = KeyLayout::GermanStr(StrKeySchema {
        proj_col: 0,
        data_type: DataType::Utf8View,
        nullable: false,
    });
    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);

    let pool_limit = 4 * 1024 * 1024;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_limit));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let session = VortexSession::default();
    let mut vx_ctx = session.create_execution_ctx();

    let mut state = WorkerState::new(&layout, &aggs, &scatter_spec, None);
    let mut bufs = SegmentScratchBufs::default();
    let mut tracked = TrackedReservation::new("test::ingest_dict_retire", &pool);

    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        state
            .ingest_segment(&seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
            .expect("ingest dict segment");
    }
    let bytes_during_ingest = state.allocated_bytes();
    tracked
        .sync_exact(bytes_during_ingest)
        .expect("reserve during ingest");
    let reserved_during_ingest = pool.reserved();
    assert!(
        reserved_during_ingest >= dict_len * size_of::<u64>(),
        "expected PendingDictPreAgg::dict_counts to be pre-reserved during ingest (got {reserved_during_ingest})"
    );

    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        state
            .flush_pending_dict_pre_agg(&aggs, &mut scratch)
            .expect("flush and retire pending dict");
    }
    state.flush_l2();
    let final_bytes = state.allocated_bytes();
    assert!(
        final_bytes < 64 * 1024,
        "expected retired PendingDictPreAgg scratch to be released before merge handoff (got {final_bytes})"
    );
    tracked
        .sync_exact(final_bytes)
        .expect("shrink reservation to final handoff bytes");

    let reserved_after_sync = pool.reserved();

    // Verify the reclaimed headroom is genuinely available in the tight pool
    // while `shared_dicts` remains live for merge: request strictly more than
    // would have fit if the >= 512 KiB dict scratch had remained charged.
    let headroom_without_reclaim =
        pool_limit.saturating_sub(reserved_after_sync.saturating_add(reserved_during_ingest));
    let merge_request = headroom_without_reclaim + dict_len * size_of::<u64>() / 2;
    let mut merge_probe = TrackedReservation::new("test::merge_headroom", &pool);
    merge_probe
        .sync_exact(merge_request)
        .expect("reclaimed dict scratch headroom must be available during merge");
    drop(merge_probe);

    // Dropping `shared_dicts` proves zero `PendingDictPreAgg` scratch remains
    // charged (only `tracked`'s `final_bytes` remain).
    drop(shared_dicts);
    assert_eq!(
        pool.reserved(),
        final_bytes,
        "expected only final handoff bytes to remain reserved after retiring PendingDictPreAgg"
    );
}

/// Verifies `NativeKernel::PrefixDelimExtract` directly over compressed `OnPair`
/// dictionaries matches DataFusion's `regexp_replace` across `http://`, `https://`,
/// `www.`, `http://www./...` backtracking, empty host `http:///...`, missing
/// trailing `/`, non-matching strings, empty strings, NULLs, multi-byte UTF-8,
/// and embedded newlines without decompressing the `Shared(OnPair)` array.
#[tokio::test]
async fn prefix_delim_extract_onpair_parity_with_datafusion() {
    use arrow::array::Array as _;
    use datafusion::common::ScalarValue;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;
    use vortex::layout::arrays::shared::{Shared, SharedArrayExt as _};

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let df_ctx = SessionContext::new();
    let re_fn = df_ctx.state().scalar_functions()["regexp_replace"].clone();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    let samples: Vec<Option<&str>> = vec![
        Some("http://example.com/path/to/page?x=1&y=2"),
        Some("https://www.example.com/a/b/c/d/e"),
        Some("http://www.www.example.com/nested"),
        Some("http://www./only-www-host"),
        Some("http:///empty-host"),
        Some("https:///empty-https"),
        Some("http://no-trailing-slash.example.com"),
        Some("https://www.no-trailing-slash.example.com"),
        Some("foo/bar/no-scheme"),
        Some(""),
        None,
        Some("https://www.bücher.de/pfad/日本語"),
        Some("http://sub.домен.рф/путь"),
    ];

    let check_cases = |raw_vals: &[Option<&str>],
                       pattern: &str,
                       replacement: &str,
                       expected_strip_www: bool,
                       vx_ctx: &mut vortex::array::ExecutionCtx| {
        let vbv = VarBinViewArray::from_iter_nullable_str(raw_vals.iter().copied()).into_array();
        let onpair = vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), vx_ctx)
            .expect("onpair");
        let shared = Shared::new(onpair.into_array());
        let n = raw_vals.len();
        let codes =
            PrimitiveArray::from_iter((0..n).map(|i| u16::try_from(i).expect("u16"))).into_array();
        let dict_arr = DictArray::try_new(codes, shared.clone().into_array())
            .expect("dict")
            .into_array();
        let struct_arr = StructArray::try_new(
            FieldNames::from(["url"]),
            vec![dict_arr],
            n,
            Validity::NonNullable,
        )
        .expect("struct")
        .into_array();
        let mut segs =
            peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], vx_ctx).expect("peel");

        let in_schema =
            super::dict_eval::single_col_schema(&Field::new("url", DataType::Utf8, true));
        let expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "regexp_replace",
            Arc::clone(&re_fn),
            vec![
                Arc::new(Column::new("url", 0)),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(pattern.to_owned())))),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(
                    replacement.to_owned(),
                )))),
            ],
            Arc::new(Field::new("host", DataType::Utf8, true)),
            datafusion::config::ConfigOptions::default().into(),
        ));
        let spec = super::dict_eval::ComputedColSpec::new(
            Arc::clone(&expr),
            vec![0],
            Arc::clone(&in_schema),
            Arc::new(Field::new("host", DataType::Utf8, true)),
        );
        assert_eq!(
            spec.native_kernel,
            Some(super::dict_eval::NativeKernel::PrefixDelimExtract(
                super::dict_eval::PrefixDelimPattern {
                    strip_www: expected_strip_www,
                }
            )),
            "expected PrefixDelimExtract detection for pattern {pattern}"
        );

        let shared_eval = super::dict_eval::SharedDictEvalRegistry::new(&pool);
        let mut eval_cache = super::dict_eval::DictEvalCache::default();
        let mut eval_ctx = super::dict_eval::DictEvalCtx {
            cache: &mut eval_cache,
            shared_eval: &shared_eval,
            shared_dicts: None,
            session: &session,
            ctx: vx_ctx,
        };
        super::dict_eval::materialize_computed_cols(&mut segs[0], &[spec], &mut eval_ctx)
            .expect("materialize prefix_delim");
        assert!(
            !shared.is_cached(),
            "PrefixDelimExtract over OnPair must not decompress Shared(OnPair)"
        );

        let actual_arrow = super::key_layout::vortex_col_to_arrow_slice(
            &segs[0].columns[1],
            &DataType::Utf8,
            vx_ctx,
        )
        .expect("actual arrow");
        let actual = actual_arrow
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
            .expect("Utf8 array");

        // Compare element-by-element against DataFusion's own regexp_replace.
        let ref_input: ArrayRef = Arc::new(arrow::array::StringArray::from(raw_vals.to_vec()));
        let ref_batch = RecordBatch::try_new(in_schema, vec![ref_input]).expect("ref batch");
        let expected_arrow = expr
            .evaluate(&ref_batch)
            .expect("df eval")
            .into_array(n)
            .expect("into_array");
        let expected = expected_arrow
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
            .expect("expected Utf8");

        assert_eq!(actual.len(), expected.len());
        for (i, raw) in raw_vals.iter().enumerate() {
            assert_eq!(
                actual.is_null(i),
                expected.is_null(i),
                "null mismatch at row {i} ({raw:?}) for pattern {pattern}",
            );
            if !expected.is_null(i) {
                assert_eq!(
                    actual.value(i),
                    expected.value(i),
                    "value mismatch at row {i} ({raw:?}) for pattern {pattern}",
                );
            }
        }
    };

    check_cases(
        &samples,
        r"^https?://(?:www\.)?([^/]+)/.*$",
        r"\1",
        true,
        &mut vx_ctx,
    );
    check_cases(&samples, r"^https?://([^/]+)/.*$", "$1", false, &mut vx_ctx);

    let newline_samples: Vec<Option<&str>> = vec![
        Some("http://example.com/line1\nline2/very/long/tail/after/newline"),
        Some("https://www.example.com/ok/path/with/a/very/long/tail/segment/0123456789/abcdef"),
        Some("http://host\nline/tail/with/many/trailing/bytes/0123456789/abcdef"),
        Some("https://www.alpha.example.org/deep/nested/url/path/query?foo=bar&baz=qux"),
        None,
    ];
    check_cases(
        &newline_samples,
        r"^https?://(?:www\.)?([^/]+)/.*$",
        r"\1",
        true,
        &mut vx_ctx,
    );

    // Explicitly verify that production OnPair dictionaries (which always seed
    // all 256 single-byte tokens including `b'\n'`) still take the prefix-only
    // early-stop path and skip decoding trailing tokens on matching rows.
    let vbv_nl =
        VarBinViewArray::from_iter_nullable_str(newline_samples.iter().copied()).into_array();
    let onpair_nl =
        vortex_onpair::onpair_compress(&vbv_nl, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair with newline");
    assert!(
        onpair_nl
            .as_opt::<vortex_onpair::OnPair>()
            .expect("onpair array")
            .dict_bytes()
            .as_slice()
            .contains(&b'\n'),
        "expected OnPair dictionary to contain b'\\n' token"
    );
    let out_field = Field::new("host", DataType::Utf8, true);
    let (_, stats) = super::dict_eval::eval_native_prefix_delim_with_stats(
        &onpair_nl,
        super::dict_eval::PrefixDelimPattern { strip_www: true },
        &out_field,
        false,
        &mut vx_ctx,
    )
    .expect("eval with stats")
    .expect("onpair fast path");
    assert!(
        stats.early_stopped_rows >= 3,
        "expected matching rows without tail newline to stop early at '/' even when OnPair dict contains b'\\n' (stats={stats:?})"
    );
    assert!(
        stats.tail_tokens_skipped > 0,
        "expected trailing URL tokens to be skipped without decoding (stats={stats:?})"
    );
}

/// Verifies `SharedDictEvalRegistry` preserves strict single-flight exclusion
/// across fallback (`Ok(None)`) retries without splitting flights, duplicates
/// neither entries nor reservations, and accurately accounts for retained
/// `source_values` exactly once across multiple expressions on the same dict.
#[test]
fn shared_dict_eval_single_flight_fallback_retry_and_source_accounting() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use vortex::array::arrays::VarBinViewArray;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let registry = Arc::new(super::dict_eval::SharedDictEvalRegistry::new(&pool));
    let source_vals =
        VarBinViewArray::from_iter_str((0..256).map(|i| {
            format!("https://www.example-{i:03}.com/very/long/shared/path/segment/{i:04}")
        }))
        .into_array();
    let source_bytes = usize::try_from(source_vals.nbytes()).expect("nbytes fits in usize");
    assert!(source_bytes > 0);

    let result_arr_0 =
        VarBinViewArray::from_iter_str((0..256).map(|i| format!("host-{i:03}"))).into_array();
    let result_0_bytes = usize::try_from(result_arr_0.nbytes()).expect("nbytes fits in usize");

    let active_builders = Arc::new(AtomicUsize::new(0));
    let max_concurrent = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::new(AtomicUsize::new(0));
    let a_in_flight = Arc::new(Barrier::new(2));
    let release_a = Arc::new(Barrier::new(2));
    let b_in_flight = Arc::new(Barrier::new(2));
    let release_b = Arc::new(Barrier::new(2));

    // 1. Thread A enters flight #1 and blocks inside `build`.
    let thread_a = {
        let reg = Arc::clone(&registry);
        let src = source_vals.clone();
        let active = Arc::clone(&active_builders);
        let max_c = Arc::clone(&max_concurrent);
        let att = Arc::clone(&attempts);
        let entered = Arc::clone(&a_in_flight);
        let release = Arc::clone(&release_a);
        std::thread::spawn(move || {
            reg.get_or_eval(&src, 0, |_| {
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(cur, Ordering::SeqCst);
                att.fetch_add(1, Ordering::SeqCst);
                entered.wait();
                release.wait();
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(None)
            })
        })
    };
    a_in_flight.wait();

    // 2. Thread B joins and deterministically parks waiting on Thread A's flight.
    let thread_b = {
        let reg = Arc::clone(&registry);
        let src = source_vals.clone();
        let res_arr = result_arr_0.clone();
        let active = Arc::clone(&active_builders);
        let max_c = Arc::clone(&max_concurrent);
        let att = Arc::clone(&attempts);
        let entered = Arc::clone(&b_in_flight);
        let release = Arc::clone(&release_b);
        std::thread::spawn(move || {
            reg.get_or_eval(&src, 0, |_| {
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(cur, Ordering::SeqCst);
                att.fetch_add(1, Ordering::SeqCst);
                entered.wait();
                release.wait();
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(Some(super::dict_eval::CachedEvalResult::Values {
                    values: res_arr,
                    compacted: None,
                }))
            })
        })
    };
    registry.wait_until_waiters(1);

    // 3. Release Thread A to return fallback (`Ok(None)`), waking Thread B to start flight #2.
    release_a.wait();
    assert!(
        thread_a
            .join()
            .expect("thread A join")
            .expect("thread A ok")
            .is_none()
    );

    // 4. Wait until Thread B is actively inside flight #2.
    b_in_flight.wait();

    // 5. Spawn newcomer Thread C while Thread B is actively inside flight #2 and
    //    verify Thread C deterministically parks waiting instead of starting flight #3.
    let thread_c = {
        let reg = Arc::clone(&registry);
        let src = source_vals.clone();
        let res_arr = result_arr_0.clone();
        let active = Arc::clone(&active_builders);
        let max_c = Arc::clone(&max_concurrent);
        let att = Arc::clone(&attempts);
        std::thread::spawn(move || {
            reg.get_or_eval(&src, 0, |_| {
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(cur, Ordering::SeqCst);
                att.fetch_add(1, Ordering::SeqCst);
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(Some(super::dict_eval::CachedEvalResult::Values {
                    values: res_arr,
                    compacted: None,
                }))
            })
        })
    };
    registry.wait_until_waiters(1);

    // 6. Release Thread B to succeed; Thread C must wake and receive the cached entry.
    release_b.wait();
    assert!(
        thread_b
            .join()
            .expect("thread B join")
            .expect("thread B ok")
            .is_some()
    );
    assert!(
        thread_c
            .join()
            .expect("thread C join")
            .expect("thread C ok")
            .is_some()
    );

    assert_eq!(
        max_concurrent.load(Ordering::SeqCst),
        1,
        "single-flight must never run two concurrent evaluations for the same key"
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        2,
        "expected exactly 1 failed/fallback attempt + 1 successful retry"
    );
    assert_eq!(registry.entry_count(), 1);
    assert_eq!(
        registry.reserved_bytes(),
        result_0_bytes + source_bytes,
        "reservation must account for evaluated result + retained source_values once"
    );

    // Evaluating a second expression (`expr_idx = 1`) over the SAME `source_values`
    // must charge only the second result, never double-charging `source_values`.
    let result_arr_1 =
        VarBinViewArray::from_iter_str((0..256).map(|i| format!("alt-{i:03}"))).into_array();
    let result_1_bytes = usize::try_from(result_arr_1.nbytes()).expect("nbytes fits in usize");
    let res1 = registry
        .get_or_eval(&source_vals, 1, |_| {
            Ok(Some(super::dict_eval::CachedEvalResult::Values {
                values: result_arr_1,
                compacted: None,
            }))
        })
        .expect("expr 1 ok");
    assert!(res1.is_some());
    assert_eq!(registry.entry_count(), 2);
    assert_eq!(
        registry.reserved_bytes(),
        result_0_bytes + result_1_bytes + source_bytes,
        "shared source_values must not be double-charged across expressions"
    );

    drop(res1);
    drop(registry);
    assert_eq!(
        pool.reserved(),
        0,
        "dropping SharedDictEvalRegistry must release all result and source reservations"
    );
}

/// Verifies compacted `SharedDictEvalRegistry` evaluation, bounded-pool
/// reservation accounting, and exact SQL parity in both `Final` and `Partial`
/// aggregation modes with NULLs and low-cardinality extracted GROUP BY keys.
#[tokio::test]
async fn shared_dict_eval_compaction_parity_final_and_partial_modes() {
    use datafusion::common::ScalarValue;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;

    // 1. Direct unit check of compaction + SharedDictEvalRegistry reservation lifecycle.
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let df_ctx = SessionContext::new();
    let re_fn = df_ctx.state().scalar_functions()["regexp_replace"].clone();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));

    let dict_len = 512usize;
    let urls: Vec<Option<String>> = (0..dict_len)
        .map(|i| {
            if i % 37 == 0 {
                None
            } else {
                Some(format!(
                    "https://www.host-{:02}.example.com/path/segment/{i}",
                    i % 16
                ))
            }
        })
        .collect();
    let url_refs: Vec<Option<&str>> = urls.iter().map(|s| s.as_deref()).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(url_refs).into_array();
    let onpair =
        vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair")
            .into_array();
    let codes = PrimitiveArray::from_iter((0..1_024u16).map(|i| i % 512)).into_array();
    let dict_arr = DictArray::try_new(codes, onpair)
        .expect("dict")
        .into_array();
    let struct_arr = StructArray::try_new(
        FieldNames::from(["referer"]),
        vec![dict_arr],
        1_024,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    let mut segs =
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], &mut vx_ctx).expect("peel");

    let in_schema =
        super::dict_eval::single_col_schema(&Field::new("referer", DataType::Utf8, true));
    let expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "regexp_replace",
        re_fn,
        vec![
            Arc::new(Column::new("referer", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
            )))),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
        ],
        Arc::new(Field::new("host", DataType::Utf8, true)),
        datafusion::config::ConfigOptions::default().into(),
    ));
    let spec = super::dict_eval::ComputedColSpec::new(
        expr,
        vec![0],
        in_schema,
        Arc::new(Field::new("host", DataType::Utf8, true)),
    )
    .with_group_key(true);

    let shared_eval = super::dict_eval::SharedDictEvalRegistry::new(&pool);
    assert_eq!(shared_eval.reserved_bytes(), 0);
    let mut eval_cache = super::dict_eval::DictEvalCache::default();
    let mut eval_ctx = super::dict_eval::DictEvalCtx {
        cache: &mut eval_cache,
        shared_eval: &shared_eval,
        shared_dicts: None,
        session: &session,
        ctx: &mut vx_ctx,
    };
    super::dict_eval::materialize_computed_cols(&mut segs[0], &[spec], &mut eval_ctx)
        .expect("materialize compacted");
    assert!(
        shared_eval.reserved_bytes() > 0,
        "SharedDictEvalRegistry must charge its MemoryReservation"
    );
    match &segs[0].columns[1] {
        super::vector::VortexColumn::Dict { compacted, .. } => {
            let comp = compacted
                .as_ref()
                .expect("512 -> 16 unique hosts must trigger automatic compaction");
            assert_eq!(comp.remap.len(), dict_len);
            assert_eq!(comp.unique_values.len(), 16);
            assert_eq!(comp.remap[0], super::dict_eval::COMPACT_NULL_ID);
            assert_eq!(comp.remap[37], super::dict_eval::COMPACT_NULL_ID);
        }
        _ => panic!("expected Dict column"),
    }
    eval_cache.clear();
    drop(segs);
    drop(shared_eval);
    assert_eq!(
        pool.reserved(),
        0,
        "dropping SharedDictEvalRegistry must release all reserved memory"
    );

    // 2. End-to-end SQL parity in Final AND Partial modes over a Vortex file.
    let schema = Arc::new(Schema::new(vec![Field::new(
        "referer",
        DataType::Utf8View,
        true,
    )]));
    let mut refs: Vec<Option<String>> = Vec::with_capacity(4_096);
    for i in 0..4_096usize {
        if i % 29 == 0 {
            refs.push(None);
        } else if i % 41 == 0 {
            refs.push(Some(String::new()));
        } else {
            let host_id = i % 16;
            let path_id = i % 512;
            refs.push(Some(format!(
                "https://www.domain-{host_id:02}.example.com/shared/prefix/segment/{path_id:04}"
            )));
        }
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(arrow::array::StringViewArray::from(refs))],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;
    let sql = "SELECT regexp_replace(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS host, \
                      COUNT(*) AS c, \
                      AVG(octet_length(referer)) AS avg_len, \
                      MIN(referer) AS min_ref, \
                      MAX(referer) AS max_ref \
               FROM t \
               GROUP BY host \
               ORDER BY c DESC, host ASC";

    // Final mode parity.
    assert_sql_parity(&ctx, sql, "layout=GermanStr").await;

    // Partial mode parity: fuse the Partial AggregateExec inside a 2-phase plan.
    let plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let expected = datafusion::physical_plan::collect(Arc::clone(&plan), ctx.task_ctx())
        .await
        .expect("ref");
    let fused_partial = datafusion::common::tree_node::TreeNode::transform_down(plan, |node| {
        if let Some(agg) = node.downcast_ref::<AggregateExec>()
            && matches!(agg.mode(), AggregateMode::Partial)
        {
            let transformed = fuse_vortex_plans(Arc::clone(&node));
            return Ok(datafusion::common::tree_node::Transformed::yes(transformed));
        }
        Ok(datafusion::common::tree_node::Transformed::no(node))
    })
    .expect("transform")
    .data;
    let explain = datafusion::physical_plan::displayable(fused_partial.as_ref())
        .indent(true)
        .to_string();
    assert!(
        explain.contains("VortexAggregateExec: mode=Partial"),
        "expected Partial AggregateExec to fuse:\n{explain}"
    );
    let actual = datafusion::physical_plan::collect(fused_partial, ctx.task_ctx())
        .await
        .expect("partial exec");
    assert_eq!(
        batches_to_sorted_lines(&actual),
        batches_to_sorted_lines(&expected),
        "Partial mode compacted SharedDictEvalRegistry mismatch"
    );
}

/// Verifies lazy prefix-first `MIN`/`MAX` (`OnPairCompressedView::cmp_rows_lazy`)
/// over a compressed `OnPair` dictionary inside `PendingDictPreAgg` with shared
/// URL prefixes and NULLs, matching full decompressed `MIN`/`MAX` without
/// registering the full `OnPair` dictionary in `SharedBorrowedDictRegistry`.
#[tokio::test]
async fn lazy_onpair_minmax_compacted_preagg_parity() {
    use std::collections::BTreeMap;

    use datafusion::common::ScalarValue;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;

    use super::agg_state::{AggKind, ScatterSpec};
    use super::german_str::{BYTE_HASHER_SEED, SharedBorrowedDictRegistry, StrArena, StrStore};
    use super::ingest::{SegmentScratchBufs, WorkerState};
    use super::key_layout::{KeyLayout, StrKeySchema};
    use super::vector::{DictValuesCache, WorkerScratch};

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let df_ctx = SessionContext::new();
    let re_fn = df_ctx.state().scalar_functions()["regexp_replace"].clone();

    let dict_len = 512usize;
    let raw_urls: Vec<Option<String>> = (0..dict_len)
        .map(|i| {
            if i % 23 == 0 {
                None
            } else {
                let host = i % 12;
                let suffix = (i * 73) % 1000;
                Some(format!(
                    "https://www.shared-domain-{host:02}.example.com/common/very/long/url/prefix/{suffix:03}/leaf-{i:04}"
                ))
            }
        })
        .collect();
    let raw_refs: Vec<Option<&str>> = raw_urls.iter().map(|s| s.as_deref()).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(raw_refs).into_array();
    let onpair =
        vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair")
            .into_array();

    let n_rows = 2_048usize;
    let row_codes: Vec<u16> = (0..n_rows)
        .map(|r| u16::try_from((r * 17) % dict_len).expect("u16"))
        .collect();
    let code_validity = Validity::from_iter((0..n_rows).map(|r| r % 31 != 0));
    let codes_arr = PrimitiveArray::new(
        vortex::buffer::Buffer::from(row_codes.clone()),
        code_validity,
    )
    .into_array();
    let dict_arr = DictArray::try_new(codes_arr, onpair.clone())
        .expect("dict")
        .into_array();
    let struct_arr = StructArray::try_new(
        FieldNames::from(["referer"]),
        vec![dict_arr],
        n_rows,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    let mut segs =
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], &mut vx_ctx).expect("peel");

    let in_schema =
        super::dict_eval::single_col_schema(&Field::new("referer", DataType::Utf8, true));
    let expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "regexp_replace",
        re_fn,
        vec![
            Arc::new(Column::new("referer", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
            )))),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
        ],
        Arc::new(Field::new("host", DataType::Utf8, true)),
        datafusion::config::ConfigOptions::default().into(),
    ));
    let spec = super::dict_eval::ComputedColSpec::new(
        expr,
        vec![0],
        in_schema,
        Arc::new(Field::new("host", DataType::Utf8, true)),
    )
    .with_group_key(true);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
    let shared_eval = super::dict_eval::SharedDictEvalRegistry::new(&pool);
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let mut eval_cache = super::dict_eval::DictEvalCache::default();
    {
        let mut eval_ctx = super::dict_eval::DictEvalCtx {
            cache: &mut eval_cache,
            shared_eval: &shared_eval,
            shared_dicts: Some(&shared_dicts),
            session: &session,
            ctx: &mut vx_ctx,
        };
        super::dict_eval::materialize_computed_cols(&mut segs[0], &[spec], &mut eval_ctx)
            .expect("materialize host");
    }

    let layout = KeyLayout::GermanStr(StrKeySchema {
        proj_col: 1,
        data_type: DataType::Utf8,
        nullable: true,
    });
    let aggs = vec![
        AggKind::CountStar,
        AggKind::MinBytes {
            proj_col: 0,
            data_type: DataType::Utf8,
        },
        AggKind::MaxBytes {
            proj_col: 0,
            data_type: DataType::Utf8,
        },
    ];
    let scatter_spec = ScatterSpec::build(&aggs);
    let mut state = WorkerState::new(&layout, &aggs, &scatter_spec, None);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = shared_dicts.snapshot();
    let mut arena = StrArena::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut bufs = SegmentScratchBufs::default();
    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        state
            .ingest_segment(&segs[0], &aggs, &scatter_spec, &mut scratch, &mut bufs)
            .expect("ingest segment");
        state
            .flush_pending_dict_pre_agg(&aggs, &mut scratch)
            .expect("flush pending dict");
    }
    state.flush_l2();

    assert!(
        !shared_dicts.contains(&onpair).expect("contains"),
        "lazy OnPair MIN/MAX must never register/decompress the full OnPair Referer dictionary"
    );

    // Collect actual flushed groups from WorkerState::GermanStr.
    let frozen = shared_dicts.freeze().expect("freeze");
    let arena_bytes = arena.into_vec();
    let store = StrStore::single(frozen.as_slice(), &arena_bytes);
    let mut actual: BTreeMap<Option<String>, (u64, Option<String>, Option<String>)> =
        BTreeMap::new();
    let WorkerState::GermanStr { state: ks, .. } = state else {
        panic!("expected GermanStr worker state");
    };
    let finished = ks.finish(0, &aggs);
    for part_flushed in finished.flushed {
        for chunk in part_flushed {
            for (gi, hk) in chunk.keys.iter().enumerate() {
                let k_str = store.with_bytes(hk.str, |opt| {
                    opt.map(|b| std::str::from_utf8(b).expect("utf8").to_owned())
                });
                let base = gi * aggs.len();
                let cnt = chunk.accs[base].lo;
                let min_gs = super::german_str::GermanStr::from_u64_pair(
                    chunk.accs[base + 1].lo,
                    chunk.accs[base + 1].hi,
                );
                let max_gs = super::german_str::GermanStr::from_u64_pair(
                    chunk.accs[base + 2].lo,
                    chunk.accs[base + 2].hi,
                );
                let min_s = store.with_bytes(min_gs, |opt| {
                    opt.map(|b| std::str::from_utf8(b).expect("utf8").to_owned())
                });
                let max_s = store.with_bytes(max_gs, |opt| {
                    opt.map(|b| std::str::from_utf8(b).expect("utf8").to_owned())
                });
                actual.insert(k_str, (cnt, min_s, max_s));
            }
        }
    }

    // Compute exact ground-truth reference from raw_urls.
    let mut expected: BTreeMap<Option<String>, (u64, Option<String>, Option<String>)> =
        BTreeMap::new();
    for (r, &code) in row_codes.iter().enumerate() {
        let url = if r % 31 == 0 {
            None
        } else {
            raw_urls[code as usize].as_deref()
        };
        let host = url.map(|u| {
            let after_scheme = u
                .strip_prefix("https://")
                .or_else(|| u.strip_prefix("http://"))
                .expect("scheme");
            let after_www = after_scheme.strip_prefix("www.").unwrap_or(after_scheme);
            after_www.split('/').next().expect("host").to_owned()
        });
        let entry = expected.entry(host).or_insert((0, None, None));
        entry.0 += 1;
        if let Some(u) = url {
            entry.1 = Some(match entry.1.take() {
                Some(prev) => prev.min(u.to_owned()),
                None => u.to_owned(),
            });
            entry.2 = Some(match entry.2.take() {
                Some(prev) => prev.max(u.to_owned()),
                None => u.to_owned(),
            });
        }
    }

    assert_eq!(actual, expected);
}

/// Verifies (1) fused `FlatTagTable` compaction abort fallback when
/// `unique_len > n / 2` (reconstructing `0..row` cleanly and producing an
/// exact full `N`-entry `VarBinViewArray` matching DataFusion) and (2) safe
/// consumption of compacted `VortexColumn::Dict` (where `values.len() == unique_len`)
/// across non-pre-agg consumers (`resolve_str_segment`, `read_str_col_row`,
/// `col_is_valid_row`, `resolve_valid_segment`, `vortex_col_to_arrow_slice`,
/// `FixedPlusStr`, and `COUNT(DISTINCT)`).
#[tokio::test]
async fn fused_compaction_abort_and_non_preagg_compacted_consumers_parity() {
    use arrow::array::Array as _;
    use datafusion::common::ScalarValue;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::dtype::FieldNames;

    use super::german_str::{BYTE_HASHER_SEED, SharedBorrowedDictRegistry, StrArena, StrStore};
    use super::vector::{
        DictValuesCache, WorkerScratch, col_is_valid_row, read_str_col_row, resolve_str_segment,
        resolve_valid_segment,
    };

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let df_ctx = SessionContext::new();
    let re_fn = df_ctx.state().scalar_functions()["regexp_replace"].clone();

    // 1. High-cardinality OnPair dict (N = 300, 250 distinct hosts > N/2) ->
    //    must abort fused compaction cleanly and match DataFusion row-for-row.
    let n_abort = 300usize;
    let abort_urls: Vec<Option<String>> = (0..n_abort)
        .map(|i| {
            if i % 29 == 0 {
                None
            } else if i % 43 == 0 {
                Some(format!("no-scheme-entry-{i}"))
            } else {
                Some(format!("https://www.uniq-{i:04}.example.com/tail/path/{i}"))
            }
        })
        .collect();
    let abort_refs: Vec<Option<&str>> = abort_urls.iter().map(|s| s.as_deref()).collect();
    let vbv_abort = VarBinViewArray::from_iter_nullable_str(abort_refs.clone()).into_array();
    let onpair_abort =
        vortex_onpair::onpair_compress(&vbv_abort, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair abort");
    let out_field = Field::new("host", DataType::Utf8, true);
    let (res_abort, stats_abort) = super::dict_eval::eval_native_prefix_delim_with_stats(
        &onpair_abort,
        super::dict_eval::PrefixDelimPattern { strip_www: true },
        &out_field,
        true,
        &mut vx_ctx,
    )
    .expect("eval abort")
    .expect("onpair fast path");
    assert!(
        stats_abort.early_stopped_rows > 0 && stats_abort.tail_tokens_skipped > 0,
        "expected prefix-only early stopping during compaction abort path"
    );
    let abort_vals = match res_abort {
        super::dict_eval::CachedEvalResult::Values { values, compacted } => {
            assert!(
                compacted.is_none(),
                "unique_len > N/2 must abort compaction and return compacted = None"
            );
            assert_eq!(values.len(), n_abort);
            values
        }
        super::dict_eval::CachedEvalResult::Constant(_) => panic!("expected Values"),
    };
    let in_schema =
        super::dict_eval::single_col_schema(&Field::new("referer", DataType::Utf8, true));
    let expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "regexp_replace",
        Arc::clone(&re_fn),
        vec![
            Arc::new(Column::new("referer", 0)),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(
                r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
            )))),
            Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
        ],
        Arc::new(Field::new("host", DataType::Utf8, true)),
        datafusion::config::ConfigOptions::default().into(),
    ));
    let ref_batch = RecordBatch::try_new(
        Arc::clone(&in_schema),
        vec![Arc::new(arrow::array::StringArray::from(abort_refs)) as ArrayRef],
    )
    .expect("ref batch");
    let expected_arr = expr
        .evaluate(&ref_batch)
        .expect("df eval")
        .into_array(n_abort)
        .expect("into_array");
    let expected_utf8 = expected_arr
        .as_any()
        .downcast_ref::<arrow::array::StringArray>()
        .expect("expected Utf8");
    let actual_arr =
        vortex::arrow::ExecuteArrowExt::execute_arrow(abort_vals, Some(&out_field), &mut vx_ctx)
            .expect("actual arrow");
    let actual_utf8 = actual_arr
        .as_any()
        .downcast_ref::<arrow::array::StringArray>()
        .expect("actual Utf8");
    for i in 0..n_abort {
        assert_eq!(actual_utf8.is_null(i), expected_utf8.is_null(i));
        if !expected_utf8.is_null(i) {
            assert_eq!(actual_utf8.value(i), expected_utf8.value(i));
        }
    }

    // 2. Low-cardinality compacted dict (`values.len() == 8 < raw_dict_len == 512`):
    //    exercise every non-pre-agg VortexColumn::Dict consumer directly!
    let n_comp = 512usize;
    let comp_urls: Vec<Option<String>> = (0..n_comp)
        .map(|i| {
            if i % 19 == 0 {
                None
            } else {
                Some(format!(
                    "https://www.site-{:02}.example.org/long/path/{i:04}",
                    i % 8
                ))
            }
        })
        .collect();
    let comp_refs: Vec<Option<&str>> = comp_urls.iter().map(|s| s.as_deref()).collect();
    let vbv_comp = VarBinViewArray::from_iter_nullable_str(comp_refs).into_array();
    let onpair_comp =
        vortex_onpair::onpair_compress(&vbv_comp, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair comp");
    let seg_rows = 64usize;
    let seg_codes: Vec<u16> = (0..seg_rows)
        .map(|r| u16::try_from((r * 7) % n_comp).expect("u16"))
        .collect();
    let codes_arr = PrimitiveArray::new(
        vortex::buffer::Buffer::from(seg_codes.clone()),
        Validity::from_iter((0..seg_rows).map(|r| r % 11 != 0)),
    )
    .into_array();
    let dict_arr = DictArray::try_new(codes_arr, onpair_comp)
        .expect("dict")
        .into_array();
    let struct_arr = StructArray::try_new(
        FieldNames::from(["referer"]),
        vec![dict_arr],
        seg_rows,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    let mut segs =
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], &mut vx_ctx).expect("peel");

    let spec = super::dict_eval::ComputedColSpec::new(
        expr,
        vec![0],
        in_schema,
        Arc::new(Field::new("host", DataType::Utf8, true)),
    )
    .with_group_key(true);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let shared_eval = super::dict_eval::SharedDictEvalRegistry::new(&pool);
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let mut eval_cache = super::dict_eval::DictEvalCache::default();
    {
        let mut eval_ctx = super::dict_eval::DictEvalCtx {
            cache: &mut eval_cache,
            shared_eval: &shared_eval,
            shared_dicts: Some(&shared_dicts),
            session: &session,
            ctx: &mut vx_ctx,
        };
        super::dict_eval::materialize_computed_cols(&mut segs[0], &[spec], &mut eval_ctx)
            .expect("materialize compacted");
    }
    let comp_col = &segs[0].columns[1];
    match comp_col {
        super::vector::VortexColumn::Dict {
            values, compacted, ..
        } => {
            assert_eq!(
                values.len(),
                8,
                "fused compaction must skip 512-entry array"
            );
            assert_eq!(compacted.as_ref().expect("compacted").remap.len(), n_comp);
        }
        _ => panic!("expected Dict column"),
    }

    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = shared_dicts.snapshot();
    let mut arena = StrArena::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut resolved = Vec::new();
    let mut valid_vec = Vec::new();
    let mut row_strs = Vec::new();
    let mut row_valids = Vec::new();
    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: Some(&shared_eval),
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        resolve_str_segment(comp_col, seg_rows, &mut scratch, &mut resolved)
            .expect("resolve_str_segment");
        resolve_valid_segment(comp_col, seg_rows, &mut scratch, &mut valid_vec)
            .expect("resolve_valid_segment");
        for r in 0..seg_rows {
            row_strs.push(read_str_col_row(comp_col, r, &mut scratch).expect("read_str_col_row"));
            row_valids.push(col_is_valid_row(comp_col, r, &mut scratch).expect("col_is_valid_row"));
        }
    }
    let arrow_slice =
        super::key_layout::vortex_col_to_arrow_slice(comp_col, &DataType::Utf8, &mut vx_ctx)
            .expect("vortex_col_to_arrow_slice");
    let arrow_utf8 = arrow_slice
        .as_any()
        .downcast_ref::<arrow::array::StringArray>()
        .expect("Utf8");

    let frozen = shared_dicts.freeze().expect("freeze");
    let arena_bytes = arena.into_vec();
    let store = StrStore::single(frozen.as_slice(), &arena_bytes);
    for (r, &code) in seg_codes.iter().enumerate() {
        let exp: Option<String> = if r % 11 == 0 || (code as usize).is_multiple_of(19) {
            None
        } else {
            Some(format!("site-{:02}.example.org", (code as usize) % 8))
        };
        let got_seg = store.with_bytes(resolved[r].0, |b| {
            b.map(|s| std::str::from_utf8(s).expect("utf8").to_owned())
        });
        let got_row = store.with_bytes(row_strs[r].0, |b| {
            b.map(|s| std::str::from_utf8(s).expect("utf8").to_owned())
        });
        let got_arrow = (!arrow_utf8.is_null(r)).then(|| arrow_utf8.value(r).to_owned());
        assert_eq!(got_seg, exp);
        assert_eq!(got_row, exp);
        assert_eq!(got_arrow, exp);
        assert_eq!(valid_vec[r] != 0, exp.is_some());
        assert_eq!(row_valids[r], exp.is_some());
    }

    // 3. End-to-end SQL parity for FixedPlusStr and COUNT(DISTINCT) over a
    //    compacted GROUP BY key expression.
    let schema = Arc::new(Schema::new(vec![
        Field::new("grp", DataType::Int32, false),
        Field::new("referer", DataType::Utf8View, true),
        Field::new("user_id", DataType::Int32, false),
    ]));
    let mut grps = Vec::with_capacity(2_048);
    let mut refs = Vec::with_capacity(2_048);
    let mut uids = Vec::with_capacity(2_048);
    for i in 0..2_048usize {
        grps.push(i32::try_from(i % 4).expect("i32"));
        uids.push(i32::try_from(i % 50).expect("i32"));
        if i % 23 == 0 {
            refs.push(None);
        } else {
            refs.push(Some(format!(
                "https://www.host-{:02}.example.com/path/{:04}",
                i % 10,
                i % 400
            )));
        }
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(arrow::array::Int32Array::from(grps)),
            Arc::new(arrow::array::StringViewArray::from(refs)),
            Arc::new(arrow::array::Int32Array::from(uids)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;
    assert_sql_parity(
        &ctx,
        "SELECT grp, \
                regexp_replace(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS host, \
                COUNT(*) AS c \
         FROM t \
         GROUP BY grp, host \
         ORDER BY grp ASC, host ASC",
        "layout=FixedPlusStr",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT regexp_replace(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS host, \
                COUNT(DISTINCT user_id) AS u \
         FROM t \
         GROUP BY host \
         ORDER BY host ASC",
        "layout=FixedPlusStr",
    )
    .await;
}

/// Verifies `SharedDictEvalRegistry::get_or_build_onpair_view` single-flight
/// concurrent reuse (one unpacked `SharedOnPairView` shared across threads),
/// exact `MemoryReservation` accounting (including nullable `Mask::Values`
/// bytes and deduplicated `source_values`), OOM rollback on a tight pool, and
/// full reservation release on drop.
#[tokio::test]
async fn shared_onpair_view_single_flight_reuse_oom_and_release() {
    use std::sync::Barrier;

    use vortex::array::arrays::VarBinViewArray;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();

    // Build a nullable OnPair dictionary so `Mask::Values` bytes are non-zero.
    let urls: Vec<Option<String>> = (0..512usize)
        .map(|i| {
            if i % 17 == 0 {
                None
            } else {
                Some(format!(
                    "https://www.host-{:02}.example.com/shared/path/segment/{i:04}",
                    i % 16
                ))
            }
        })
        .collect();
    let url_refs: Vec<Option<&str>> = urls.iter().map(|s| s.as_deref()).collect();
    let vbv = VarBinViewArray::from_iter_nullable_str(url_refs).into_array();
    let onpair =
        vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair");
    let source_bytes = usize::try_from(onpair.nbytes()).expect("nbytes fits in usize");

    // 1. Concurrent callers share a single unpacked `SharedOnPairView` (`Arc::ptr_eq`)
    //    with exact reservation accounting (`view.allocated_bytes() + source_bytes`).
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let registry = Arc::new(super::dict_eval::SharedDictEvalRegistry::new(&pool));
    let n_threads = 4usize;
    let start_barrier = Arc::new(Barrier::new(n_threads));
    let mut handles = Vec::with_capacity(n_threads);
    for _ in 0..n_threads {
        let reg = Arc::clone(&registry);
        let src = onpair.clone();
        let sess = session.clone();
        let bar = Arc::clone(&start_barrier);
        handles.push(std::thread::spawn(move || {
            let mut local_ctx = sess.create_execution_ctx();
            bar.wait();
            reg.get_or_build_onpair_view(&src, &mut local_ctx)
                .expect("build onpair view")
                .expect("is onpair")
        }));
    }
    let views: Vec<Arc<super::german_str::CompressedOnPairDict>> = handles
        .into_iter()
        .map(|h| h.join().expect("join"))
        .collect();
    for v in &views[1..] {
        assert!(
            Arc::ptr_eq(&views[0], v),
            "all concurrent callers must share one unpacked SharedOnPairView"
        );
    }
    assert_eq!(registry.onpair_view_count(), 1);
    let expected_reserved = views[0].allocated_bytes().saturating_add(source_bytes);
    assert_eq!(
        registry.reserved_bytes(),
        expected_reserved,
        "reservation must equal view.allocated_bytes() (including Mask::Values) + source_bytes"
    );
    drop(views);
    drop(registry);
    assert_eq!(
        pool.reserved(),
        0,
        "dropping SharedDictEvalRegistry must release all SharedOnPairView reservations"
    );

    // 2. Tight-pool OOM rejection must roll back cleanly (0 cached views, 0 reserved bytes).
    let tight_pool: Arc<dyn MemoryPool> =
        Arc::new(GreedyMemoryPool::new(expected_reserved.saturating_sub(1)));
    let tight_reg = super::dict_eval::SharedDictEvalRegistry::new(&tight_pool);
    let err = tight_reg
        .get_or_build_onpair_view(&onpair, &mut vx_ctx)
        .err()
        .expect("tight pool must reject SharedOnPairView reservation");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    assert_eq!(tight_reg.onpair_view_count(), 0);
    assert_eq!(tight_reg.reserved_bytes(), 0);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Verifies [`crate::storage::DecodedOnPairCache`] shares the exact same
/// `Arc<CompressedOnPairDict>` across both [`SharedBorrowedDictRegistry`] and
/// [`SharedDictEvalRegistry`] (zero duplicate unpacks), and that unified
/// `cmp_rows_lazy` / `decode_row_into` match canonical UTF-8 on nullable `OnPair`.
#[tokio::test]
async fn decoded_onpair_cache_shared_across_borrowed_and_eval_registries() {
    use vortex::array::arrays::VarBinViewArray;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();

    let urls: Vec<Option<String>> = (0..256usize)
        .map(|i| {
            if i % 13 == 0 {
                None
            } else {
                Some(format!(
                    "https://www.site-{:02}.example.com/path/segment/{i:04}",
                    i % 12
                ))
            }
        })
        .collect();
    let vbv =
        VarBinViewArray::from_iter_nullable_str(urls.iter().map(|s| s.as_deref())).into_array();
    let onpair =
        vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair");

    let oracle = crate::resources::OracleResources::for_test();
    let cache = Arc::new(crate::storage::DecodedOnPairCache::new(
        16 * 1024 * 1024,
        Some(oracle.metadata()),
    ));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let borrowed_reg = super::german_str::SharedBorrowedDictRegistry::with_onpair_cache(
        &pool,
        true,
        Some(Arc::clone(&cache)),
    );
    let eval_reg = super::dict_eval::SharedDictEvalRegistry::with_onpair_cache(
        &pool,
        Some(Arc::clone(&cache)),
    );

    let (_, from_borrowed) = borrowed_reg
        .get_or_try_build_compressed(&onpair, &mut vx_ctx)
        .expect("borrowed build")
        .expect("is onpair");
    let from_eval = eval_reg
        .get_or_build_onpair_view(&onpair, &mut vx_ctx)
        .expect("eval build")
        .expect("is onpair");

    assert!(
        Arc::ptr_eq(&from_borrowed, &from_eval),
        "SharedBorrowedDictRegistry and SharedDictEvalRegistry must share one cached Arc<CompressedOnPairDict>"
    );
    assert!(
        from_borrowed.is_cache_charged(),
        "cached dict must carry its shared MetadataReservation"
    );
    let source_bytes = usize::try_from(onpair.nbytes()).expect("nbytes fits in usize");
    assert_eq!(
        eval_reg.reserved_bytes(),
        source_bytes,
        "SharedDictEvalRegistry must not double-charge a cache-owned CompressedOnPairDict"
    );
    assert_eq!(cache.entry_count(), 1);

    // Verify lazy comparison and single-row decode parity on nullable OnPair.
    let mut scratch = Vec::new();
    for i in 1..40usize {
        if let (Some(a), Some(b)) = (&urls[i], &urls[i + 1]) {
            assert_eq!(
                from_eval.cmp_rows_lazy(i, i + 1),
                a.as_bytes().cmp(b.as_bytes()),
                "cmp_rows_lazy mismatch for rows {i} vs {}",
                i + 1
            );
            scratch.clear();
            from_eval.decode_row_into(i, &mut scratch);
            assert_eq!(scratch.as_slice(), a.as_bytes());
        }
    }
}

/// Returns the shared hot keys after checking every decoded group count.
pub(super) fn mixed_dictionary_counts(
    plan: crate::oracle::hash_partition::PartitionPlan,
) -> Vec<String> {
    use std::collections::HashMap;

    use datafusion::common::hash_utils::LocalByteHasher;
    use vortex::array::arrays::VarBinViewArray;

    use super::agg_state::{AggKind, ScatterSpec};
    use super::german_str::{
        BYTE_HASHER_SEED, CompressedOnPairDict, GermanStr, HashedGermanStr,
        SharedBorrowedDictRegistry, StrArena, StrOutputDecoder, StrStore, hash_opt_bytes,
    };
    use super::ingest::{RedecodeCtx, WorkerKeyState};
    use super::memory::TrackedReservation;

    // --- Part 1: Direct WorkerKeyState<HashedGermanStr> heavy-hitter + redecode proof ---
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&pool, true);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

    // Build two distinct OnPair dictionaries sharing 32 hot Zipfian URLs plus
    // 17,000 unique tail URLs (> INGEST_L2_MAX_ENTRIES = 16,384) to force scatter mode.
    let hot_urls: Vec<String> = (0..32usize)
        .map(|i| format!("https://hot-portal-{i:02}.example.com/landing/index.html?src=top"))
        .collect();
    let mut dict1_strs: Vec<String> = hot_urls.clone();
    for i in 0..17_000usize {
        dict1_strs.push(format!(
            "https://tail-a-{:04}.example.org/page/{i:06}/detail",
            i % 100
        ));
    }
    let vbv1 = VarBinViewArray::from_iter_str(dict1_strs.iter().map(String::as_str)).into_array();
    let onpair1 =
        vortex_onpair::onpair_compress(&vbv1, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair1");
    let (slot1, comp1) = reg
        .get_or_try_register_compressed(&onpair1, || {
            CompressedOnPairDict::try_new(&onpair1, &mut vx_ctx).map(|o| o.map(Arc::new))
        })
        .expect("reg1")
        .expect("comp1");

    // Second dictionary uses a distinct vocabulary (triggering mixed mode) while
    // repeating the exact same 32 hot URLs.
    let mut dict2_strs: Vec<String> = hot_urls.clone();
    for i in 0..256usize {
        dict2_strs.push(format!(
            "https://alt-vocab-{i:04}.completely-different-host.net/z/{i:05}"
        ));
    }
    let vbv2 = VarBinViewArray::from_iter_str(dict2_strs.iter().map(String::as_str)).into_array();
    let (slot2, dec2) = reg
        .get_or_register_decoded(&vbv2, || {
            let v = vbv2
                .clone()
                .execute::<VarBinViewArray>(&mut vx_ctx)
                .expect("vbv2");
            Ok(Arc::new(
                crate::storage::CachedDecodedVarBinView::new_uncached_with_bytes(v, 65_536),
            ))
        })
        .expect("reg2");

    let local_dicts = reg.snapshot();
    let mut arena = StrArena::new();
    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let mut state: WorkerKeyState<HashedGermanStr> =
        WorkerKeyState::new_with_plan(&aggs, &scatter_spec, None, plan).expect("worker");
    let mut expected_counts: HashMap<String, u64> = HashMap::new();

    // 1a. Ingest all 17,032 entries from dict1 to overflow L2 into scattered_mode.
    for (i, s) in dict1_strs.iter().enumerate() {
        let tok = comp1.token_bytes_at(i);
        let gs = GermanStr::from_compressed_dict_entry(tok, slot1, u32::try_from(i).expect("u32"));
        let h = hash_opt_bytes(&hasher, Some(tok));
        state.ingest_count_run(
            HashedGermanStr::new(gs, h),
            h,
            1,
            &aggs,
            &local_dicts,
            &arena,
        );
        *expected_counts.entry(s.clone()).or_insert(0) += 1;
    }
    assert!(
        state.is_scattered(),
        "17,032 distinct keys must overflow L2 into scattered_mode"
    );

    // 1b. Repeat the 32 hot compressed URLs 50 times each in scattered_mode.
    for _round in 0..50usize {
        for (i, s) in hot_urls.iter().enumerate() {
            let tok = comp1.token_bytes_at(i);
            let gs =
                GermanStr::from_compressed_dict_entry(tok, slot1, u32::try_from(i).expect("u32"));
            let h = hash_opt_bytes(&hasher, Some(tok));
            state.ingest_count_run(
                HashedGermanStr::new(gs, h),
                h,
                3,
                &aggs,
                &local_dicts,
                &arena,
            );
            *expected_counts.entry(s.clone()).or_insert(0) += 3;
        }
    }
    // Also ingest the decoded hot URLs from dict2 in scattered_mode.
    for _round in 0..20usize {
        for (i, s) in hot_urls.iter().enumerate() {
            let bytes = super::german_str::varbinview_bytes_at(&dec2, i);
            let gs = GermanStr::from_dict_entry(bytes, slot2, u32::try_from(i).expect("u32"));
            let h = hash_opt_bytes(&hasher, Some(bytes));
            state.ingest_count_run(
                HashedGermanStr::new(gs, h),
                h,
                2,
                &aggs,
                &local_dicts,
                &arena,
            );
            *expected_counts.entry(s.clone()).or_insert(0) += 2;
        }
    }

    // 1c. Redecode compressed keys, finish worker, and verify exact total counts.
    let frozen_dicts = reg.freeze().expect("freeze");
    assert!(frozen_dicts.has_mixed_compressed());
    let dict_only_store = StrStore::new(frozen_dicts.as_slice(), &[]);
    let mut decoder = StrOutputDecoder::new();
    let mut tracked = TrackedReservation::new("test_hh_redecode", &pool);
    let mut rctx = RedecodeCtx {
        store: &dict_only_store,
        decoder: &mut decoder,
        arena: &mut arena,
        arena_id: 0,
        hasher: &hasher,
    };
    state
        .redecode_compressed(&mut rctx, &mut tracked, 0)
        .expect("redecode_compressed");
    assert_eq!(
        tracked.reserved(),
        state.allocated_bytes() + arena.allocated_bytes()
    );
    let finished = state.finish(0, &aggs);
    let arenas = vec![arena.into_vec()];
    let final_store = StrStore::new(frozen_dicts.as_slice(), &arenas);

    let mut actual_counts: HashMap<String, u64> = HashMap::new();
    for part in &finished.flushed {
        for fp in part {
            for (i, k) in fp.keys.iter().enumerate() {
                assert!(!k.str.is_compressed_ref(), "flushed key must be redecoded");
                let s = final_store.with_bytes(k.str, |opt| {
                    std::str::from_utf8(opt.expect("non-null"))
                        .expect("utf8")
                        .to_owned()
                });
                *actual_counts.entry(s).or_insert(0) += fp.accs[i].lo;
            }
        }
    }
    for part in &finished.scattered {
        for sp in part {
            for (i, k) in sp.keys.iter().enumerate() {
                assert!(
                    !k.str.is_compressed_ref(),
                    "scattered key must be redecoded"
                );
                let s = final_store.with_bytes(k.str, |opt| {
                    std::str::from_utf8(opt.expect("non-null"))
                        .expect("utf8")
                        .to_owned()
                });
                *actual_counts.entry(s).or_insert(0) += u64::from(sp.run_lens[i]);
            }
        }
    }
    assert_eq!(actual_counts, expected_counts);

    hot_urls
}

/// Verifies the 4,096-slot direct-mapped L2 heavy-hitter filter on
/// `WorkerKeyState<HashedGermanStr>`:
/// Verifies high-cardinality `HashedGermanStr` count-only scatter:
/// 1. Transitions cleanly from L2 pre-aggregation into direct partitioned scatter
///    after L2 overflow and preserves exact counts across `redecode_compressed`.
/// 2. Matches DataFusion SQL results exactly in both `Final` and `Partial`
///    modes on multi-file Zipfian `GROUP BY url` `COUNT(*)` workloads that
///    overflow L2 and mix multiple `OnPair` dictionaries.
#[tokio::test]
async fn hashed_german_str_scatter_redecode_and_sql_parity() {
    let hot_urls =
        mixed_dictionary_counts(crate::oracle::hash_partition::PartitionPlan::default_plan());
    // --- Part 2: End-to-end Final + Partial SQL parity across 3 Vortex files ---
    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let mut file_batches = Vec::new();
    for file_idx in 0..3usize {
        let mut col: Vec<Option<String>> = Vec::with_capacity(7_000);
        // 32 Zipfian heavy-hitter URLs repeated across every file.
        for r in 0..960usize {
            col.push(Some(hot_urls[r % hot_urls.len()].clone()));
        }
        // 6,000 distinct per-file URLs (18,000 total > INGEST_L2_MAX_ENTRIES)
        // plus nulls so scattered_mode + heavy_hitter + NULLs all exercise together.
        for i in 0..6_000usize {
            if i % 500 == 0 {
                col.push(None);
            } else {
                col.push(Some(format!(
                    "https://file-{file_idx}-host-{:03}.example.com/item/{file_idx}/{i:05}",
                    i % 128
                )));
            }
        }
        file_batches.push(
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(StringArray::from(col)) as ArrayRef],
            )
            .expect("batch"),
        );
    }

    // Use target_partitions = 1 so the single worker deterministically ingests
    // all 18,000+ distinct URLs (> INGEST_L2_MAX_ENTRIES = 16,384) and exercises
    // scattered mode in both Final and Partial modes.
    let ctx = setup_vortex_table(&file_batches, 1, None).await;
    let sql = "SELECT url, COUNT(*) AS c FROM t GROUP BY url ORDER BY c DESC, url ASC LIMIT 50";
    // Final mode parity
    assert_sql_parity(&ctx, sql, "layout=GermanStr").await;

    // Partial mode parity (simulating follower VortexAggregateExec(Partial) -> Final)
    let df_base = ctx.sql(sql).await.expect("sql base");
    let base_plan = df_base.create_physical_plan().await.expect("plan base");
    let base_batches = collect(base_plan, ctx.task_ctx())
        .await
        .expect("collect base");

    let df_part = ctx.sql(sql).await.expect("sql part");
    let part_plan = df_part.create_physical_plan().await.expect("plan part");
    let mut saw_partial = false;
    let rewritten = part_plan
        .transform_up(|node| {
            if let Some(agg) = node.downcast_ref::<AggregateExec>()
                && *agg.mode() == datafusion::physical_plan::aggregates::AggregateMode::Partial
            {
                let fused = fuse_vortex_plans(Arc::clone(&node));
                if fused.downcast_ref::<VortexAggregateExec>().is_some()
                    || fused.name() == "FusedDictGroupExec"
                {
                    saw_partial = true;
                    return Ok(Transformed::yes(fused));
                }
            }
            Ok(Transformed::no(node))
        })
        .expect("transform")
        .data;
    assert!(saw_partial, "expected Partial VortexAggregateExec fusion");
    let part_batches = collect(rewritten, ctx.task_ctx())
        .await
        .expect("collect part");
    assert_eq!(
        batches_to_sorted_lines(&base_batches),
        batches_to_sorted_lines(&part_batches),
        "Partial mode scattered execution must match DataFusion baseline exactly"
    );
}

/// Helper verifying that `sql` fuses its follower `AggregateExec(Partial)` into
/// `VortexAggregateExec(Partial)` and matches DataFusion's baseline output.
async fn assert_partial_sql_parity(ctx: &SessionContext, sql: &str) {
    let df_base = ctx.sql(sql).await.expect("sql base");
    let base_plan = df_base.create_physical_plan().await.expect("plan base");
    let base_batches = collect(base_plan, ctx.task_ctx())
        .await
        .expect("collect base");

    let df_part = ctx.sql(sql).await.expect("sql part");
    let part_plan = df_part.create_physical_plan().await.expect("plan part");
    let mut saw_partial = false;
    let rewritten = part_plan
        .transform_up(|node| {
            if let Some(agg) = node.downcast_ref::<AggregateExec>()
                && *agg.mode() == datafusion::physical_plan::aggregates::AggregateMode::Partial
            {
                let fused = fuse_vortex_plans(Arc::clone(&node));
                if fused.downcast_ref::<VortexAggregateExec>().is_some()
                    || fused.name() == "FusedDictGroupExec"
                {
                    saw_partial = true;
                    return Ok(Transformed::yes(fused));
                }
            }
            Ok(Transformed::no(node))
        })
        .expect("transform")
        .data;
    assert!(
        saw_partial,
        "expected Partial VortexAggregateExec fusion for `{sql}`"
    );
    let part_batches = collect(rewritten, ctx.task_ctx())
        .await
        .expect("collect part");
    assert_eq!(
        batches_to_sorted_lines(&base_batches),
        batches_to_sorted_lines(&part_batches),
        "Partial mode parity mismatch for `{sql}`"
    );
}

/// Verifies inline-in-`u128`-key payload packing and sign-extending extraction
/// across `i8`, `i16`, `i32`, `i64`, `u16`, `u32`, `f32`, and `f64` (including
/// negative values) in both `Final` and `Partial` modes on high-cardinality
/// (`> INGEST_L2_MAX_ENTRIES`) data so scatter and merge paths both execute.
#[tokio::test]
async fn inline_in_key_packing_all_types_final_and_partial_parity() {
    use super::agg_state::{AggKind, InlineValKind, ScatterSpec};
    use super::key_layout::KeyLayout;

    // 1. Direct register sign-extension & bit-extraction verification for every InlineValKind.
    let w_i8 = u128::from((-42i8).cast_unsigned()) << 96;
    assert_eq!(InlineValKind::I8.extract_i64(w_i8, 96), -42);
    assert!((InlineValKind::I8.extract_f64(w_i8, 96) - (-42.0)).abs() < 1e-9);
    let w_i8_min = u128::from(i8::MIN.cast_unsigned()) << 120;
    assert_eq!(
        InlineValKind::I8.extract_i64(w_i8_min, 120),
        i64::from(i8::MIN)
    );

    let w_i16 = u128::from((-12345i16).cast_unsigned()) << 96;
    assert_eq!(InlineValKind::I16.extract_i64(w_i16, 96), -12345);
    assert!((InlineValKind::I16.extract_f64(w_i16, 96) - (-12345.0)).abs() < 1e-9);
    let w_i16_min = u128::from(i16::MIN.cast_unsigned()) << 112;
    assert_eq!(
        InlineValKind::I16.extract_i64(w_i16_min, 112),
        i64::from(i16::MIN)
    );

    let w_i32 = u128::from((-987_654_321i32).cast_unsigned()) << 96;
    assert_eq!(InlineValKind::I32.extract_i64(w_i32, 96), -987_654_321);
    assert!((InlineValKind::I32.extract_f64(w_i32, 96) - (-987_654_321.0)).abs() < 1e-6);

    let w_i64 = u128::from((-123_456_789_012i64).cast_unsigned()) << 64;
    assert_eq!(InlineValKind::I64.extract_i64(w_i64, 64), -123_456_789_012);

    let w_u16 = u128::from(60_000u16) << 96;
    assert_eq!(InlineValKind::U16.extract_i64(w_u16, 96), 60_000);
    assert_eq!(InlineValKind::U16.extract_u64(w_u16, 96), 60_000);

    let w_u32 = u128::from(3_500_000_000u32) << 96;
    assert_eq!(InlineValKind::U32.extract_i64(w_u32, 96), 3_500_000_000);
    assert_eq!(InlineValKind::U32.extract_u64(w_u32, 96), 3_500_000_000);

    let w_f32 = u128::from((-123.5f32).to_bits()) << 96;
    assert!((InlineValKind::F32.extract_f64(w_f32, 96) - (-123.5)).abs() < 1e-6);

    let w_f64 = u128::from((-456.75f64).to_bits()) << 64;
    assert!((InlineValKind::F64.extract_f64(w_f64, 64) - (-456.75)).abs() < 1e-12);

    // 2. Structural ScatterSpec::build_with_inline checks:
    //    (Int64, Int32) = 96 bits + i16 (16 bits) + i16 (16 bits) = 128 bits -> inline active.
    let q32_keys: Vec<(usize, arrow::datatypes::FieldRef)> = vec![
        (0, Arc::new(Field::new("watch_id", DataType::Int64, false))),
        (1, Arc::new(Field::new("client_ip", DataType::Int32, false))),
    ];
    let q32_aggs = vec![
        AggKind::Sum {
            proj_col: 2,
            input_type: DataType::Int16,
            output_type: DataType::Int64,
            input_nullable: false,
        },
        AggKind::Avg {
            proj_col: 3,
            input_type: DataType::Int16,
            input_nullable: false,
        },
        AggKind::CountStar,
    ];
    let mut layout = KeyLayout::choose(&q32_keys);
    let spec = ScatterSpec::build_with_inline(&q32_aggs, &[], &q32_keys, &mut layout);
    assert!(matches!(layout, KeyLayout::FixedU128(_)));
    assert!(spec.cols.is_empty());
    let inline = spec.inline_payload.as_ref().expect("inline active for Q32");
    assert_eq!(inline.key_mask, (1u128 << 96) - 1);
    assert_eq!(inline.cols.len(), 2);
    assert_eq!(inline.cols[0].fixed_col.bit_offset, 96);
    assert_eq!(inline.cols[1].fixed_col.bit_offset, 112);

    // Nullable aggregate input must NOT activate inline packing.
    let nullable_aggs = vec![AggKind::Sum {
        proj_col: 2,
        input_type: DataType::Int16,
        output_type: DataType::Int64,
        input_nullable: true,
    }];
    let mut layout_null = KeyLayout::choose(&q32_keys);
    let spec_null =
        ScatterSpec::build_with_inline(&nullable_aggs, &[], &q32_keys, &mut layout_null);
    assert!(spec_null.inline_payload.is_none());
    assert_eq!(spec_null.cols.len(), 1);

    // Exceeding 128 bits (96 + 64 = 160) must NOT activate inline packing.
    let wide_aggs = vec![AggKind::Sum {
        proj_col: 2,
        input_type: DataType::Int64,
        output_type: DataType::Int64,
        input_nullable: false,
    }];
    let mut layout_wide = KeyLayout::choose(&q32_keys);
    let spec_wide = ScatterSpec::build_with_inline(&wide_aggs, &[], &q32_keys, &mut layout_wide);
    assert!(spec_wide.inline_payload.is_none());

    // 3. End-to-end Final + Partial parity with > 16,384 distinct groups so workers
    //    overflow L2 and execute inline-in-key scatter and merge across all types.
    let schema = Arc::new(Schema::new(vec![
        Field::new("watch_id", DataType::Int64, false),
        Field::new("client_ip", DataType::Int32, false),
        Field::new("v_i8", DataType::Int8, false),
        Field::new("v_i16_a", DataType::Int16, false),
        Field::new("v_i16_b", DataType::Int16, false),
        Field::new("v_i32", DataType::Int32, false),
        Field::new("v_i64", DataType::Int64, false),
        Field::new("v_u16", DataType::UInt16, false),
        Field::new("v_u32", DataType::UInt32, false),
        Field::new("v_f32", DataType::Float32, false),
        Field::new("v_f64", DataType::Float64, false),
    ]));
    let n = 22_000usize;
    let mut watch_id = Vec::with_capacity(n);
    let mut client_ip = Vec::with_capacity(n);
    let mut v_i8 = Vec::with_capacity(n);
    let mut v_i16_a = Vec::with_capacity(n);
    let mut v_i16_b = Vec::with_capacity(n);
    let mut v_i32 = Vec::with_capacity(n);
    let mut v_i64 = Vec::with_capacity(n);
    let mut v_u16 = Vec::with_capacity(n);
    let mut v_u32 = Vec::with_capacity(n);
    let mut v_f32 = Vec::with_capacity(n);
    let mut v_f64 = Vec::with_capacity(n);
    for i in 0..n {
        // 19,000 distinct keys (> INGEST_L2_MAX_ENTRIES = 16,384) with repeats.
        let g = i % 19_000;
        let gi = i64::try_from(g).expect("fits");
        watch_id.push(gi * 1000 - 500_000);
        client_ip.push(i32::try_from((g % 701).cast_signed() - 350).expect("fits"));
        v_i8.push(i8::try_from((i % 200).cast_signed() - 100).expect("fits"));
        v_i16_a.push(i16::try_from((i % 5000).cast_signed() - 2500).expect("fits"));
        v_i16_b.push(i16::try_from((i % 4096).cast_signed() - 2048).expect("fits"));
        v_i32.push(i32::try_from((i % 100_000).cast_signed() - 50_000).expect("fits"));
        v_i64.push(i64::try_from(i).expect("fits") * 17 - 100_000);
        v_u16.push(u16::try_from(i % 60_000).expect("fits"));
        v_u32.push(u32::try_from(i * 1000 + 7).expect("fits"));
        v_f32.push(f32::from(i16::try_from((i % 251).cast_signed() - 125).expect("fits")) * 0.5);
        v_f64.push(f64::from(i16::try_from((i % 503).cast_signed() - 251).expect("fits")) * 0.25);
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(watch_id)),
            Arc::new(Int32Array::from(client_ip)),
            Arc::new(arrow::array::Int8Array::from(v_i8)),
            Arc::new(arrow::array::Int16Array::from(v_i16_a)),
            Arc::new(arrow::array::Int16Array::from(v_i16_b)),
            Arc::new(Int32Array::from(v_i32)),
            Arc::new(Int64Array::from(v_i64)),
            Arc::new(arrow::array::UInt16Array::from(v_u16)),
            Arc::new(arrow::array::UInt32Array::from(v_u32)),
            Arc::new(arrow::array::Float32Array::from(v_f32)),
            Arc::new(arrow::array::Float64Array::from(v_f64)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;

    // Q32-shaped: (i64, i32) + SUM(i16), AVG(i16), COUNT(*) = 128 bits exact.
    let q32_sql = "SELECT watch_id, client_ip, SUM(v_i16_a) AS s, AVG(v_i16_b) AS a, COUNT(*) AS c \
                   FROM t GROUP BY watch_id, client_ip ORDER BY c DESC, watch_id ASC, client_ip ASC LIMIT 40";
    assert_sql_parity(&ctx, q32_sql, "layout=FixedU128").await;
    assert_partial_sql_parity(&ctx, q32_sql).await;

    // FixedU64 promoted to FixedU128 with negative i8 + u16 + i32 + f32/f64 payloads.
    let mixed_sqls = [
        "SELECT watch_id, SUM(v_i8) AS s8, MIN(v_i8) AS mn8, MAX(v_i8) AS mx8, AVG(v_u16) AS au16, SUM(v_i32) AS s32, COUNT(*) AS c \
         FROM t GROUP BY watch_id ORDER BY c DESC, watch_id ASC LIMIT 30",
        "SELECT watch_id, SUM(v_i64) AS s64, COUNT(*) AS c \
         FROM t GROUP BY watch_id ORDER BY s64 DESC, watch_id ASC LIMIT 30",
        "SELECT watch_id, SUM(v_u32) AS su32, AVG(v_f32) AS af32, COUNT(*) AS c \
         FROM t GROUP BY watch_id ORDER BY c DESC, watch_id ASC LIMIT 30",
        "SELECT watch_id, SUM(v_f64) AS sf64, AVG(v_f64) AS af64, COUNT(*) AS c \
         FROM t GROUP BY watch_id ORDER BY c DESC, watch_id ASC LIMIT 30",
    ];
    for sql in mixed_sqls {
        assert_sql_parity(&ctx, sql, "layout=FixedU128").await;
        assert_partial_sql_parity(&ctx, sql).await;
    }
}

/// Verifies deduplicated non-null `COUNT(*)` / `AVG` count words in
/// [`AccWordLayout`] and end-to-end `Final` + `Partial` parity, including
/// proving that nullable `AVG` never shares the `COUNT(*)` word.
#[tokio::test]
async fn shared_non_null_avg_count_word_final_and_partial_parity() {
    use super::agg_state::{AccWordLayout, AggKind};

    // 1. Structural layout checks.
    let q32_wl = AccWordLayout::new(&[
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int16,
            output_type: DataType::Int64,
            input_nullable: false,
        },
        AggKind::Avg {
            proj_col: 2,
            input_type: DataType::Int16,
            input_nullable: false,
        },
        AggKind::CountStar,
    ]);
    assert_eq!(
        q32_wl.stride, 4,
        "SUM(2) + shared-AVG(1) + COUNT*(1) = 4 words (32 B)"
    );
    assert_eq!(q32_wl.offsets, vec![0, 2, 3]);
    assert_eq!(q32_wl.shared_count_offsets, vec![None, Some(3), None]);

    let count_then_avg = AccWordLayout::new(&[
        AggKind::CountStar,
        AggKind::Avg {
            proj_col: 1,
            input_type: DataType::Int32,
            input_nullable: false,
        },
    ]);
    assert_eq!(count_then_avg.stride, 2);
    assert_eq!(count_then_avg.shared_count_offsets, vec![None, Some(0)]);

    let two_nn_avgs = AccWordLayout::new(&[
        AggKind::Avg {
            proj_col: 1,
            input_type: DataType::Int32,
            input_nullable: false,
        },
        AggKind::Avg {
            proj_col: 2,
            input_type: DataType::Int16,
            input_nullable: false,
        },
    ]);
    assert_eq!(
        two_nn_avgs.stride, 3,
        "first AVG owns (sum,count)=2, second shares count=1"
    );
    assert_eq!(two_nn_avgs.shared_count_offsets, vec![None, Some(1)]);

    let nullable_avg = AccWordLayout::new(&[
        AggKind::CountStar,
        AggKind::Avg {
            proj_col: 1,
            input_type: DataType::Int32,
            input_nullable: true,
        },
    ]);
    assert_eq!(
        nullable_avg.stride, 3,
        "nullable AVG must keep its own count word"
    );
    assert_eq!(nullable_avg.shared_count_offsets, vec![None, None]);

    // 2. End-to-end Final + Partial SQL parity (including NULL rows in nullable AVG).
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("nn_a", DataType::Int16, false),
        Field::new("nn_b", DataType::Int16, false),
        Field::new("opt_c", DataType::Int32, true),
    ]));
    let n = 20_000usize;
    let mut k = Vec::with_capacity(n);
    let mut nn_a = Vec::with_capacity(n);
    let mut nn_b = Vec::with_capacity(n);
    let mut opt_c = Vec::with_capacity(n);
    for i in 0..n {
        k.push(i64::try_from(i % 17_500).expect("fits"));
        nn_a.push(i16::try_from((i % 200).cast_signed() - 100).expect("fits"));
        nn_b.push(i16::try_from((i % 300).cast_signed() - 150).expect("fits"));
        opt_c.push(
            (i % 3 != 0).then(|| i32::try_from((i % 500).cast_signed() - 250).expect("fits")),
        );
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(k)),
            Arc::new(arrow::array::Int16Array::from(nn_a)),
            Arc::new(arrow::array::Int16Array::from(nn_b)),
            Arc::new(Int32Array::from(opt_c)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;

    let sqls = [
        (
            "SELECT k, SUM(nn_a) AS s, AVG(nn_b) AS a, COUNT(*) AS c FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 30",
            "layout=FixedU128",
        ),
        (
            "SELECT k, AVG(nn_a) AS a1, AVG(nn_b) AS a2 FROM t GROUP BY k ORDER BY a1 DESC, k ASC LIMIT 30",
            "layout=FixedU128",
        ),
        (
            "SELECT k, COUNT(*) AS c, AVG(opt_c) AS a_opt FROM t GROUP BY k ORDER BY c DESC, k ASC LIMIT 30",
            "layout=FixedU64",
        ),
    ];
    for (sql, layout_str) in sqls {
        assert_sql_parity(&ctx, sql, layout_str).await;
        assert_partial_sql_parity(&ctx, sql).await;
    }
}

/// Verifies the bounded source-run fold merge engine on inline-payload `u128`
/// partitions with forced 8-way subdivision for both exact parity and memory
/// accounting (`pool.reserved() == 0` on normal drop and on OOM).
#[test]
fn source_fold_inline_payload_parity_and_memory_accounting() {
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::agg_state::{AccSlot, AggKind, AggregateOutputMode, ScatterSpec};
    use super::german_str::{BYTE_HASHER_SEED, StrStore};
    use super::key_layout::KeyLayout;
    use super::memory::{IngestReservationPool, TrackedReservation};
    use super::merge::{MergeContext, execute_merge_partition_with_max_groups};
    use super::partitions::{FlushedPart, PartitionInput, PartitionScatter};
    use super::top_k::BorrowedSortVal;

    type ExpectedMap = std::collections::HashMap<(i64, i32), (i64, f64, i64)>;

    let key_cols: Vec<(usize, arrow::datatypes::FieldRef)> = vec![
        (0, Arc::new(Field::new("k0", DataType::Int64, false))),
        (1, Arc::new(Field::new("k1", DataType::Int32, false))),
    ];
    let aggs = vec![
        AggKind::Sum {
            proj_col: 2,
            input_type: DataType::Int16,
            output_type: DataType::Int64,
            input_nullable: false,
        },
        AggKind::Avg {
            proj_col: 3,
            input_type: DataType::Int16,
            input_nullable: false,
        },
        AggKind::CountStar,
    ];
    let mut layout = KeyLayout::choose(&key_cols);
    let scatter_spec = ScatterSpec::build_with_inline(&aggs, &[], &key_cols, &mut layout);
    assert!(scatter_spec.cols.is_empty());
    assert!(scatter_spec.inline_payload.is_some());
    let KeyLayout::FixedU128(fixed_schema) = &layout else {
        panic!("expected FixedU128");
    };

    let output_schema = Arc::new(Schema::new(vec![
        Field::new("k0", DataType::Int64, false),
        Field::new("k1", DataType::Int32, false),
        Field::new("sum_a", DataType::Int64, true),
        Field::new("avg_b", DataType::Float64, true),
        Field::new("cnt", DataType::Int64, false),
    ]));

    let build_input = || -> (PartitionInput<u128>, ExpectedMap) {
        let mut expected: ExpectedMap = std::collections::HashMap::new();
        let mut flushed = FlushedPart::<u128> {
            keys: Vec::new(),
            accs: Vec::new(),
        };
        for g in 0i64..200 {
            let k0 = g * 10;
            let k1 = i32::try_from(g % 37).expect("fits");
            let key_u128 = u128::from(k0.cast_unsigned()) | (u128::from(k1.cast_unsigned()) << 64);
            flushed.keys.push(key_u128);
            flushed.accs.push(AccSlot {
                lo: 5i64.cast_unsigned(),
                hi: 1,
            });
            flushed.accs.push(AccSlot {
                lo: (-2.0f64).to_bits(),
                hi: 1,
            });
            flushed.accs.push(AccSlot { lo: 1, hi: 0 });
            let e = expected.entry((k0, k1)).or_insert((0, 0.0, 0));
            e.0 += 5;
            e.1 += -2.0;
            e.2 += 1;
        }
        let mut scattered = PartitionScatter::<u128>::new(&scatter_spec);
        for i in 0usize..2_000 {
            let g = i64::try_from(i % 500).expect("fits");
            let k0 = g * 10;
            let k1 = i32::try_from(g % 37).expect("fits");
            let a = i16::try_from((i % 100).cast_signed() - 50).expect("fits");
            let b = i16::try_from((i % 80).cast_signed() - 40).expect("fits");
            let packed = u128::from(k0.cast_unsigned())
                | (u128::from(k1.cast_unsigned()) << 64)
                | (u128::from(a.cast_unsigned()) << 96)
                | (u128::from(b.cast_unsigned()) << 112);
            scattered.keys.push(packed);
            let e = expected.entry((k0, k1)).or_insert((0, 0.0, 0));
            e.0 += i64::from(a);
            e.1 += f64::from(b);
            e.2 += 1;
        }
        (
            PartitionInput {
                flushed: vec![flushed],
                scattered: vec![scattered],
                ..Default::default()
            },
            expected,
        )
    };

    // 1. Parity with forced 8-way subdivision (`max_groups = 64` for 500 keys)
    //    and zero reservation leak on normal drop.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
    let store = StrStore::new(&[], &[]);
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let ingest_res = IngestReservationPool::default();
    let ctx = MergeContext {
        aggs: &aggs,
        scatter_spec: &scatter_spec,
        mode: AggregateOutputMode::Final,
        having: &[],
        top_k: None,
        num_key_cols: 2,
        arrow_rows: false,
        store: &store,
        hasher: &hasher,
        output_schema: &output_schema,
        ingest_res: &ingest_res,
    };
    let (inp, expected) = build_input();
    let mut tracked = TrackedReservation::new("test_source_fold".to_owned(), &pool);
    let batches = execute_merge_partition_with_max_groups(
        inp,
        &ctx,
        &mut tracked,
        64,
        &|k_opt, ci| match k_opt {
            Some(k) => fixed_schema.borrowed_sort_val(k, ci),
            None => BorrowedSortVal::I64(None),
        },
        &|ks| Ok(fixed_schema.decode_keys_opt(ks)),
    )
    .expect("source-run fold merge succeeds");
    drop(tracked);
    assert_eq!(
        pool.reserved(),
        0,
        "pool reservation must return to 0 after source-run fold merge"
    );

    let mut actual: std::collections::HashMap<(i64, i32), (i64, f64, i64)> =
        std::collections::HashMap::new();
    for b in &batches {
        let k0s = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("k0");
        let k1s = b
            .column(1)
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("k1");
        let sums = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum");
        let avgs = b
            .column(3)
            .as_any()
            .downcast_ref::<arrow::array::Float64Array>()
            .expect("avg");
        let cnts = b
            .column(4)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");
        for r in 0..b.num_rows() {
            actual.insert(
                (k0s.value(r), k1s.value(r)),
                (sums.value(r), avgs.value(r), cnts.value(r)),
            );
        }
    }
    assert_eq!(actual.len(), expected.len());
    for (k, (exp_s, exp_sum_b, exp_c)) in &expected {
        let (act_s, act_avg_b, act_c) = actual[k];
        assert_eq!(act_s, *exp_s);
        assert_eq!(act_c, *exp_c);
        let exp_avg = *exp_sum_b / (*exp_c as f64);
        assert!((act_avg_b - exp_avg).abs() < 1e-9);
    }

    // 2. OOM on tiny pool must return Err(ResourcesExhausted) and leave pool.reserved() == 0.
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let (inp_oom, _) = build_input();
    let mut tracked_oom = TrackedReservation::new("test_source_fold_oom".to_owned(), &tiny_pool);
    let err = execute_merge_partition_with_max_groups(
        inp_oom,
        &ctx,
        &mut tracked_oom,
        64,
        &|k_opt, ci| match k_opt {
            Some(k) => fixed_schema.borrowed_sort_val(k, ci),
            None => BorrowedSortVal::I64(None),
        },
        &|ks| Ok(fixed_schema.decode_keys_opt(ks)),
    )
    .expect_err("tiny pool must OOM on source-run fold merge");
    assert!(
        matches!(
            err,
            datafusion::error::DataFusionError::ResourcesExhausted(_)
        ),
        "expected ResourcesExhausted, got {err:?}"
    );
    drop(tracked_oom);
    assert_eq!(
        tiny_pool.reserved(),
        0,
        "pool reservation must return to 0 after source-run fold OOM"
    );
}

/// Verifies that [`IngestSwwcStage`], [`IngestRleSwwcStage`], and
/// [`IngestSwwcRunStage`] flush every row — including partial-burst remainders
/// of size 1, 2, and 3 across all 32 partitions — with zero lost rows before
/// handoff.
#[test]
fn ingest_swwc_stage_flush_completeness_with_partial_bursts() {
    use super::agg_state::{AggKind, ScatterSpec};
    use super::german_str::{StrStore, mix_u128};
    use super::ingest::{IngestRleSwwcStage, IngestSwwcRunStage, IngestSwwcStage, WorkerKeyState};

    let aggs = vec![AggKind::CountStar];
    let spec = ScatterSpec::build(&aggs);
    let plan = crate::oracle::hash_partition::PartitionPlan::default_plan();

    // 1. Non-RLE IngestSwwcStage across tricky row counts (1, 2, 3, 5, 13, 127, 257).
    for total in [1usize, 2, 3, 5, 13, 127, 257] {
        let mut state = WorkerKeyState::<u128>::new_with_plan(&aggs, &spec, None, plan)
            .expect("test directories fit");
        let mut stage = IngestSwwcStage::<u128>::new(plan);
        let mut expected_keys = Vec::with_capacity(total);
        for i in 0..total {
            let k = u128::try_from(i + 1).expect("fits") * 0x1_0001_0001;
            let h = mix_u128(k);
            stage.push(k, h, &mut state);
            expected_keys.push(k);
        }
        stage.flush(&mut state);
        let finished = state.finish(0, &aggs);
        let mut collected = Vec::new();
        for blocks in &finished.scattered {
            for sp in blocks {
                assert!(
                    sp.run_lens.is_empty(),
                    "non-RLE SWWC must not allocate run_lens"
                );
                collected.extend_from_slice(&sp.keys);
            }
        }
        collected.sort_unstable();
        expected_keys.sort_unstable();
        assert_eq!(
            collected, expected_keys,
            "IngestSwwcStage lost or corrupted rows for total={total}"
        );
    }

    // 2. RLE IngestRleSwwcStage with consecutive duplicates + partial bursts.
    let store = StrStore::new(&[], &[]);
    let mut state = WorkerKeyState::<u128>::new_with_plan(&aggs, &spec, None, plan)
        .expect("test directories fit");
    let mut rle_stage = IngestRleSwwcStage::<u128>::new(plan);
    let mut expected_counts: std::collections::HashMap<u128, u64> =
        std::collections::HashMap::new();
    for i in 0u128..193 {
        // Emit runs of length 1, 2, 3, 5 across distinct keys to exercise both
        // L1 RLE collapsing and partial-burst flushes.
        let run = (i % 5) + 1;
        let k = (i % 73) + 1000;
        let h = mix_u128(k);
        for _ in 0..run {
            rle_stage.push(k, h, &store, &mut state);
        }
        *expected_counts.entry(k).or_insert(0) += u64::try_from(run).expect("fits");
    }
    rle_stage.flush(&mut state);
    let finished = state.finish(0, &aggs);
    let mut actual_counts: std::collections::HashMap<u128, u64> = std::collections::HashMap::new();
    for blocks in &finished.scattered {
        for sp in blocks {
            assert_eq!(sp.keys.len(), sp.run_lens.len());
            for (&k, &rl) in sp.keys.iter().zip(sp.run_lens.iter()) {
                *actual_counts.entry(k).or_insert(0) += u64::from(rl);
            }
        }
    }
    assert_eq!(
        actual_counts, expected_counts,
        "IngestRleSwwcStage counts must match exactly including partial bursts"
    );

    // 3. Pre-collapsed IngestSwwcRunStage with 1-register RLE + partial bursts.
    let mut run_state = WorkerKeyState::<u128>::new_with_plan(&aggs, &spec, None, plan)
        .expect("test directories fit");
    let mut run_stage = IngestSwwcRunStage::<u128>::new(plan);
    let mut prev_k: Option<(u128, u64)> = None;
    let mut run_len = 0u16;
    for i in 0u128..193 {
        let run = (i % 5) + 1;
        let k = (i % 73) + 1000;
        for _ in 0..run {
            if let Some((pk, _)) = prev_k
                && pk == k
                && run_len < u16::MAX
            {
                run_len += 1;
            } else {
                if let Some((pk, ph)) = prev_k {
                    run_stage.push_run(pk, ph, run_len, &mut run_state);
                }
                prev_k = Some((k, mix_u128(k)));
                run_len = 1;
            }
        }
    }
    if let Some((pk, ph)) = prev_k {
        run_stage.push_run(pk, ph, run_len, &mut run_state);
    }
    run_stage.flush(&mut run_state);
    let run_finished = run_state.finish(0, &aggs);
    let mut run_actual: std::collections::HashMap<u128, u64> = std::collections::HashMap::new();
    for blocks in &run_finished.scattered {
        for sp in blocks {
            assert_eq!(sp.keys.len(), sp.run_lens.len());
            for (&k, &rl) in sp.keys.iter().zip(sp.run_lens.iter()) {
                *run_actual.entry(k).or_insert(0) += u64::from(rl);
            }
        }
    }
    assert_eq!(
        run_actual, expected_counts,
        "IngestSwwcRunStage counts must match exactly including final run and partial bursts"
    );
}

/// Regression test verifying that inline-in-`u128`-key float packing preserves
/// raw IEEE-754 bits (never canonicalizing `-0.0` to `+0.0` or negative `NaN`
/// to positive `NaN`) for `MIN`/`MAX` across the L2→scatter transition in both
/// `Final` and `Partial` modes.
#[tokio::test]
async fn inline_in_key_float_neg_zero_and_neg_nan_minmax_parity() {
    let neg_nan_f64 = f64::from_bits(0xFFF8_0000_0000_0001);
    let neg_nan_f32 = f32::from_bits(0xFFC0_0001);
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("vf64", DataType::Float64, false),
        Field::new("vf32", DataType::Float32, false),
    ]));
    // 19,000 distinct keys (> INGEST_L2_MAX_ENTRIES = 16,384) so tail groups
    // strictly execute through inline-in-key scatter and merge.
    let n = 19_000usize;
    let mut k = Vec::with_capacity(n);
    let mut vf64 = Vec::with_capacity(n);
    let mut vf32 = Vec::with_capacity(n);
    for i in 0..n {
        let gi = i64::try_from(i).expect("fits");
        k.push(gi);
        match i % 4 {
            0 => {
                vf64.push(-0.0f64);
                vf32.push(-0.0f32);
            }
            1 => {
                vf64.push(0.0f64);
                vf32.push(0.0f32);
            }
            2 => {
                vf64.push(neg_nan_f64);
                vf32.push(neg_nan_f32);
            }
            _ => {
                vf64.push(-1.5f64);
                vf32.push(-1.5f32);
            }
        }
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(k)),
            Arc::new(arrow::array::Float64Array::from(vf64)),
            Arc::new(arrow::array::Float32Array::from(vf32)),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;

    // Run over ALL 19,000 keys (no WHERE filter!) so workers strictly overflow
    // INGEST_L2_MAX_ENTRIES (16,384) into inline-in-key scatter, then inspect
    // the exact IEEE-754 sign bits for scattered tail groups (k >= 17,000) in
    // both Final and Partial modes.
    for (sql, is_f64) in [
        (
            "SELECT k, MIN(vf64) AS mn, MAX(vf64) AS mx FROM t GROUP BY k",
            true,
        ),
        (
            "SELECT k, MIN(vf32) AS mn, MAX(vf32) AS mx FROM t GROUP BY k",
            false,
        ),
    ] {
        // Final mode: fuse and verify exact sign bits on -0.0 and negative NaN.
        let df = ctx.sql(sql).await.expect("sql");
        let plan = df.create_physical_plan().await.expect("plan");
        let fused = fuse_vortex_plans(plan);
        let plan_str = displayable(fused.as_ref()).indent(true).to_string();
        assert!(
            plan_str.contains("layout=FixedU128"),
            "expected FixedU128 inline payload for `{sql}`, got:\n{plan_str}"
        );
        let final_batches = collect(fused, ctx.task_ctx()).await.expect("collect final");

        // Partial mode: fuse follower Partial AggregateExec underneath Final.
        let df_p = ctx.sql(sql).await.expect("sql part");
        let part_plan = df_p.create_physical_plan().await.expect("plan part");
        let mut saw_partial = false;
        let rewritten = part_plan
            .transform_up(|node| {
                if let Some(agg) = node.downcast_ref::<AggregateExec>()
                    && *agg.mode() == datafusion::physical_plan::aggregates::AggregateMode::Partial
                {
                    let f = fuse_vortex_plans(Arc::clone(&node));
                    if f.downcast_ref::<VortexAggregateExec>().is_some() {
                        saw_partial = true;
                        return Ok(Transformed::yes(f));
                    }
                }
                Ok(Transformed::no(node))
            })
            .expect("transform")
            .data;
        assert!(saw_partial, "expected Partial fusion for `{sql}`");
        let part_batches = collect(rewritten, ctx.task_ctx())
            .await
            .expect("collect part");

        for batches in [&final_batches, &part_batches] {
            let mut saw_neg_zero = 0usize;
            let mut saw_neg_nan = 0usize;
            for b in batches {
                let ks = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("k");
                if is_f64 {
                    let mns = b
                        .column(1)
                        .as_any()
                        .downcast_ref::<arrow::array::Float64Array>()
                        .expect("mn");
                    let mxs = b
                        .column(2)
                        .as_any()
                        .downcast_ref::<arrow::array::Float64Array>()
                        .expect("mx");
                    for r in 0..b.num_rows() {
                        if ks.value(r) < 17_000 {
                            continue;
                        }
                        match ks.value(r) % 4 {
                            0 => {
                                assert_eq!(
                                    mns.value(r).to_bits(),
                                    (-0.0f64).to_bits(),
                                    "MIN(-0.0f64) must preserve negative zero sign bit"
                                );
                                assert_eq!(
                                    mxs.value(r).to_bits(),
                                    (-0.0f64).to_bits(),
                                    "MAX(-0.0f64) must preserve negative zero sign bit"
                                );
                                saw_neg_zero += 1;
                            }
                            2 => {
                                assert!(mns.value(r).is_nan() && mns.value(r).is_sign_negative());
                                assert!(mxs.value(r).is_nan() && mxs.value(r).is_sign_negative());
                                saw_neg_nan += 1;
                            }
                            _ => {}
                        }
                    }
                } else {
                    let mns = b
                        .column(1)
                        .as_any()
                        .downcast_ref::<arrow::array::Float32Array>()
                        .expect("mn");
                    let mxs = b
                        .column(2)
                        .as_any()
                        .downcast_ref::<arrow::array::Float32Array>()
                        .expect("mx");
                    for r in 0..b.num_rows() {
                        if ks.value(r) < 17_000 {
                            continue;
                        }
                        match ks.value(r) % 4 {
                            0 => {
                                assert_eq!(
                                    mns.value(r).to_bits(),
                                    (-0.0f32).to_bits(),
                                    "MIN(-0.0f32) must preserve negative zero sign bit"
                                );
                                assert_eq!(
                                    mxs.value(r).to_bits(),
                                    (-0.0f32).to_bits(),
                                    "MAX(-0.0f32) must preserve negative zero sign bit"
                                );
                                saw_neg_zero += 1;
                            }
                            2 => {
                                assert!(mns.value(r).is_nan() && mns.value(r).is_sign_negative());
                                assert!(mxs.value(r).is_nan() && mxs.value(r).is_sign_negative());
                                saw_neg_nan += 1;
                            }
                            _ => {}
                        }
                    }
                }
            }
            assert!(saw_neg_zero > 0, "expected scattered -0.0 groups");
            assert!(saw_neg_nan > 0, "expected scattered negative NaN groups");
        }
    }
}

/// Verifies that Iceberg-style `nullable = true` Arrow schemas with exact
/// `Precision::Exact(0)` per-file column statistics activate both `InlineInKey`
/// and shared `AVG` count words (even under projected scans), while
/// `Precision::Absent` or `Precision::Exact(1)` keeps `input_nullable = true`.
#[tokio::test]
async fn iceberg_nullable_schema_exact_zero_null_stats_activates_r3() {
    use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};
    use datafusion::datasource::physical_plan::FileScanConfigBuilder;
    use vortex::file::WriteOptionsSessionExt as _;

    use super::agg_state::AccWordLayout;
    use super::planner::scan_col_has_exact_zero_nulls;

    // Leading unused `pad` column verifies projected `raw_schema` -> `file_schema`
    // index mapping when DataFusion projects `[watch_id, client_ip, is_refresh, res_width]`.
    let schema = Arc::new(Schema::new(vec![
        Field::new("pad", DataType::Int64, true),
        Field::new("watch_id", DataType::Int64, true),
        Field::new("client_ip", DataType::Int32, true),
        Field::new("is_refresh", DataType::Int16, true),
        Field::new("res_width", DataType::Int16, true),
    ]));
    let n = 400usize;
    let pad: Vec<i64> = (0..n).map(|i| i64::try_from(i).expect("fits")).collect();
    let watch_id: Vec<i64> = (0..n)
        .map(|i| i64::try_from((i % 80) * 100).expect("fits"))
        .collect();
    let client_ip: Vec<i32> = (0..n)
        .map(|i| i32::try_from((i % 20).cast_signed() - 10).expect("fits"))
        .collect();
    let is_refresh: Vec<i16> = (0..n)
        .map(|i| i16::try_from(i % 2).expect("fits"))
        .collect();
    let res_width: Vec<i16> = (0..n)
        .map(|i| i16::try_from(1000 + (i % 500)).expect("fits"))
        .collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(pad)),
            Arc::new(Int64Array::from(watch_id)),
            Arc::new(Int32Array::from(client_ip)),
            Arc::new(arrow::array::Int16Array::from(is_refresh)),
            Arc::new(arrow::array::Int16Array::from(res_width)),
        ],
    )
    .expect("batch");

    let vx_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let mut file_entries = Vec::new();
    for idx in 0..2 {
        let vx_arr = vx_session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &schema)
            .expect("to vortex");
        let mut buf = Vec::new();
        vx_session
            .write_options()
            .write(&mut buf, vx_arr.to_array_stream())
            .await
            .expect("write vortex");
        let path = format!("iceberg-part-{idx}.vortex");
        let size = buf.len() as u64;
        store
            .put(
                &ObjectPath::from(path.as_str()),
                bytes::Bytes::from(buf).into(),
            )
            .await
            .expect("put");
        file_entries.push((path, size));
    }

    let url = ObjectStoreUrl::parse("memory://iceberg_r3").expect("url");
    let make_ctx_with_null_counts = |null_counts: [Precision<usize>; 5]| -> SessionContext {
        let runtime = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::new(FairSpillPool::new(64 * 1024 * 1024)))
            .build_arc()
            .expect("runtime");
        runtime.register_object_store(url.as_ref(), Arc::clone(&store));
        let config = SessionConfig::new().with_target_partitions(2);
        let ctx = SessionContext::new_with_config_rt(config, runtime);
        let stats = Arc::new(Statistics {
            num_rows: Precision::Exact(n),
            total_byte_size: Precision::Absent,
            column_statistics: null_counts
                .into_iter()
                .map(|nc| ColumnStatistics {
                    null_count: nc,
                    ..Default::default()
                })
                .collect(),
        });
        let file_groups: Vec<FileGroup> = file_entries
            .iter()
            .map(|(p, sz)| {
                FileGroup::new(vec![
                    PartitionedFile::new(p.clone(), *sz).with_statistics(Arc::clone(&stats)),
                ])
            })
            .collect();
        let provider = TestVortexProvider {
            schema: Arc::clone(&schema),
            object_store_url: url.clone(),
            file_groups,
            session: vx_session.clone(),
        };
        ctx.register_table("t", Arc::new(provider))
            .expect("register");
        ctx
    };

    let sql = "SELECT watch_id, client_ip, SUM(is_refresh) AS s, AVG(res_width) AS a, COUNT(*) AS c \
               FROM t GROUP BY watch_id, client_ip ORDER BY c DESC, watch_id ASC, client_ip ASC";

    // 1. Exact(0) on all Q32 columns (even with `pad` having Absent!) activates
    //    both InlineInKey (cols.is_empty()) and shared AVG count word (stride == 4).
    let ctx_exact = make_ctx_with_null_counts([
        Precision::Absent,
        Precision::Exact(0),
        Precision::Exact(0),
        Precision::Exact(0),
        Precision::Exact(0),
    ]);
    let df_exact = ctx_exact.sql(sql).await.expect("sql");
    let plan_exact = fuse_vortex_plans(df_exact.create_physical_plan().await.expect("plan"));
    let mut found_exec = false;
    plan_exact
        .apply(|node| {
            if let Some(vx) = node.downcast_ref::<VortexAggregateExec>() {
                found_exec = true;
                assert!(
                    vx.spec.scatter_spec.inline_payload.is_some(),
                    "Exact(0) Iceberg stats must activate InlineInKey"
                );
                assert!(vx.spec.scatter_spec.cols.is_empty());
                assert_eq!(
                    AccWordLayout::new(&vx.spec.aggs).stride,
                    4,
                    "Exact(0) Iceberg stats must share AVG count word with COUNT(*)"
                );
            }
            Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
        })
        .expect("walk");
    assert!(found_exec, "expected VortexAggregateExec");
    assert_sql_parity(&ctx_exact, sql, "layout=FixedU128").await;
    assert_partial_sql_parity(&ctx_exact, sql).await;

    // 2. Precision::Absent or Precision::Exact(1) must keep input_nullable = true
    //    (no InlineInKey, no shared AVG count word).
    for nc in [Precision::Absent, Precision::Exact(1)] {
        let ctx_null = make_ctx_with_null_counts([
            Precision::Exact(0),
            Precision::Exact(0),
            Precision::Exact(0),
            Precision::Exact(0),
            nc,
        ]);
        let df_null = ctx_null.sql(sql).await.expect("sql");
        let plan_null = fuse_vortex_plans(df_null.create_physical_plan().await.expect("plan"));
        let mut checked = false;
        plan_null
            .apply(|node| {
                if let Some(vx) = node.downcast_ref::<VortexAggregateExec>() {
                    checked = true;
                    assert!(
                        vx.spec.scatter_spec.inline_payload.is_none(),
                        "nullable stats {nc:?} must NOT activate InlineInKey"
                    );
                    assert_eq!(
                        AccWordLayout::new(&vx.spec.aggs).stride,
                        5,
                        "nullable stats {nc:?} must NOT share AVG count word"
                    );
                }
                Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
            })
            .expect("walk");
        assert!(checked);
    }

    // 3. Empty file_groups must return false for scan_col_has_exact_zero_nulls.
    let empty_source = Arc::new(VortexSource::new(
        datafusion_datasource::TableSchema::from(Arc::clone(&schema)),
        vx_session,
    ));
    let empty_fsc = FileScanConfigBuilder::new(url, empty_source)
        .with_file_groups(Vec::new())
        .build();
    assert!(!scan_col_has_exact_zero_nulls(&empty_fsc, &schema, None, 1));
}

/// Verifies that Iceberg-widened `Int32` columns with `nullable = true` Arrow
/// schemas, `Precision::Exact(0)` null counts, and `Precision::Exact` integer
/// bounds (`[0, 1]` → `I8`, `[0, 1920]` → `I16`, `[-100, 100]` → `I8`) narrow
/// into `InlineInKey` (`cols.is_empty()`, `inline_payload.is_some()`) and pass
/// exact `Final` and `Partial` parity across L2→scatter overflow.
#[tokio::test]
async fn iceberg_widened_i32_exact_bounds_narrows_into_inline_in_key() {
    use datafusion::common::stats::{ColumnStatistics, Precision, Statistics};
    use datafusion::datasource::physical_plan::FileScanConfigBuilder;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column as PhysColumn, Literal};
    use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
    use datafusion::scalar::ScalarValue;
    use datafusion_datasource::file::FileSource as _;
    use vortex::file::WriteOptionsSessionExt as _;

    use super::agg_state::{AccWordLayout, InlineValKind};
    use super::planner::{scan_col_exact_i64_bounds, scan_col_has_exact_zero_nulls};

    let schema = Arc::new(Schema::new(vec![
        Field::new("watch_id", DataType::Int64, true),
        Field::new("client_ip", DataType::Int32, true),
        Field::new("is_refresh", DataType::Int32, true),
        Field::new("res_width", DataType::Int32, true),
        Field::new("signed_delta", DataType::Int32, true),
    ]));
    // 19,000 distinct groups (> INGEST_L2_MAX_ENTRIES = 16,384) to exercise
    // narrowed inline-in-key scatter and sign-extending merge unpacking.
    let n = 19_000usize;
    let mut watch_id = Vec::with_capacity(n);
    let mut client_ip = Vec::with_capacity(n);
    let mut is_refresh = Vec::with_capacity(n);
    let mut res_width = Vec::with_capacity(n);
    let mut signed_delta = Vec::with_capacity(n);
    for i in 0..n {
        watch_id.push(i64::try_from(i).expect("fits") * 100);
        client_ip.push(i32::try_from((i % 500).cast_signed() - 250).expect("fits"));
        is_refresh.push(i32::try_from(i % 2).expect("fits"));
        res_width.push(i32::try_from((i * 17) % 1921).expect("fits"));
        signed_delta.push(i32::try_from((i % 201).cast_signed() - 100).expect("fits"));
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(watch_id)),
            Arc::new(Int32Array::from(client_ip)),
            Arc::new(Int32Array::from(is_refresh)),
            Arc::new(Int32Array::from(res_width)),
            Arc::new(Int32Array::from(signed_delta)),
        ],
    )
    .expect("batch");

    let vx_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let mut file_entries = Vec::new();
    for idx in 0..2 {
        let vx_arr = vx_session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &schema)
            .expect("to vortex");
        let mut buf = Vec::new();
        vx_session
            .write_options()
            .write(&mut buf, vx_arr.to_array_stream())
            .await
            .expect("write vortex");
        let path = format!("iceberg-wide-i32-{idx}.vortex");
        let size = buf.len() as u64;
        store
            .put(
                &ObjectPath::from(path.as_str()),
                bytes::Bytes::from(buf).into(),
            )
            .await
            .expect("put");
        file_entries.push((path, size));
    }

    let url = ObjectStoreUrl::parse("memory://iceberg_wide_i32").expect("url");
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::new(FairSpillPool::new(128 * 1024 * 1024)))
        .build_arc()
        .expect("runtime");
    runtime.register_object_store(url.as_ref(), store);
    let config = SessionConfig::new().with_target_partitions(2);
    let ctx = SessionContext::new_with_config_rt(config, runtime);
    let stats = Arc::new(Statistics {
        num_rows: Precision::Exact(n),
        total_byte_size: Precision::Absent,
        column_statistics: vec![
            ColumnStatistics {
                null_count: Precision::Exact(0),
                ..Default::default()
            },
            ColumnStatistics {
                null_count: Precision::Exact(0),
                ..Default::default()
            },
            ColumnStatistics {
                null_count: Precision::Exact(0),
                min_value: Precision::Exact(ScalarValue::Int32(Some(0))),
                max_value: Precision::Exact(ScalarValue::Int32(Some(1))),
                ..Default::default()
            },
            ColumnStatistics {
                null_count: Precision::Exact(0),
                min_value: Precision::Exact(ScalarValue::Int32(Some(0))),
                max_value: Precision::Exact(ScalarValue::Int32(Some(1920))),
                ..Default::default()
            },
            ColumnStatistics {
                null_count: Precision::Exact(0),
                min_value: Precision::Exact(ScalarValue::Int32(Some(-100))),
                max_value: Precision::Exact(ScalarValue::Int32(Some(100))),
                ..Default::default()
            },
        ],
    });
    let file_groups: Vec<FileGroup> = file_entries
        .iter()
        .map(|(p, sz)| {
            FileGroup::new(vec![
                PartitionedFile::new(p.clone(), *sz).with_statistics(Arc::clone(&stats)),
            ])
        })
        .collect();
    let provider = TestVortexProvider {
        schema: Arc::clone(&schema),
        object_store_url: url,
        file_groups,
        session: vx_session,
    };
    ctx.register_table("t", Arc::new(provider))
        .expect("register");

    // 8B(watch_id) + 4B(client_ip) + 1B(is_refresh: I8) + 2B(res_width: I16)
    // + 1B(signed_delta: I8) = 16 B exact in u128!
    let sql = "SELECT watch_id, client_ip, SUM(is_refresh) AS sr, AVG(res_width) AS aw, \
                      SUM(signed_delta) AS sd, COUNT(*) AS c \
               FROM t GROUP BY watch_id, client_ip \
               ORDER BY c DESC, watch_id ASC, client_ip ASC LIMIT 40";
    let df = ctx.sql(sql).await.expect("sql");
    let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("plan"));
    let mut verified = false;
    plan.apply(|node| {
        if let Some(vx) = node.downcast_ref::<VortexAggregateExec>() {
            verified = true;
            assert!(vx.spec.scatter_spec.cols.is_empty());
            let inline = vx
                .spec
                .scatter_spec
                .inline_payload
                .as_ref()
                .expect("narrowed Int32 payloads must activate InlineInKey");
            assert_eq!(inline.cols.len(), 3);
            assert_eq!(inline.cols[0].val_kind, InlineValKind::I8);
            assert_eq!(inline.cols[1].val_kind, InlineValKind::I16);
            assert_eq!(inline.cols[2].val_kind, InlineValKind::I8);
            assert_eq!(
                AccWordLayout::new(&vx.spec.aggs).stride,
                6,
                "SUM(2) + shared-AVG(1) + SUM(2) + COUNT*(1) = 6 words"
            );
        }
        Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
    })
    .expect("walk");
    assert!(verified, "expected VortexAggregateExec");
    assert_sql_parity(&ctx, sql, "layout=FixedU128").await;
    assert_partial_sql_parity(&ctx, sql).await;

    // Negative check: a pushed non-column projection expression aliased to a
    // physical column name (`(is_refresh + 1000) AS is_refresh`) must NOT
    // borrow physical `is_refresh`'s [0, 1] bounds or zero-null stats.
    let pushed_expr = Arc::new(BinaryExpr::new(
        Arc::new(PhysColumn::new("is_refresh", 2)),
        Operator::Plus,
        Arc::new(Literal::new(ScalarValue::Int32(Some(1000)))),
    ));
    let proj_exprs = ProjectionExprs::new(vec![ProjectionExpr::new(pushed_expr, "is_refresh")]);
    let base_source = VortexSource::new(
        datafusion_datasource::TableSchema::from(Arc::clone(&schema)),
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current()),
    );
    let projected_source = base_source
        .try_pushdown_projection(&proj_exprs)
        .expect("pushdown ok")
        .unwrap_or_else(|| Arc::new(base_source));
    if projected_source.projection().is_some() {
        let pushed_fsc = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://iceberg_wide_i32").expect("url"),
            projected_source,
        )
        .with_file_groups(
            file_entries
                .iter()
                .map(|(p, sz)| {
                    FileGroup::new(vec![
                        PartitionedFile::new(p.clone(), *sz).with_statistics(Arc::clone(&stats)),
                    ])
                })
                .collect(),
        )
        .build();
        let aliased_raw_schema = Arc::new(Schema::new(vec![Field::new(
            "is_refresh",
            DataType::Int32,
            true,
        )]));
        assert!(
            !scan_col_has_exact_zero_nulls(&pushed_fsc, &aliased_raw_schema, None, 0),
            "pushed expression aliased to physical column name must NOT borrow zero-null stats"
        );
        assert_eq!(
            scan_col_exact_i64_bounds(&pushed_fsc, &aliased_raw_schema, None, 0),
            None,
            "pushed expression aliased to physical column name must NOT borrow physical bounds"
        );
    }
}

/// Verifies `DenseU32Table` direct-indexed `FixedU32` aggregation across:
/// - `Final` and `Partial` parity on non-null small-range keys with mixed
///   `COUNT(*)`, `SUM`, `AVG`, `MIN`, `MAX`, `AVG(octet_length(url))`, and `COUNT(DISTINCT)`;
/// - nullable `Int32` keys routing `NULL`s through `null_acc` / `null_distinct`;
/// - negative `Int32` keys crossing zero (`-250..=250`);
/// - dynamic growth (`0..200` → `40_000`) and mid-stream `Dense` → `Hash`
///   fallback when an out-of-range key (`500_000`) arrives mid-batch.
#[tokio::test]
async fn dense_u32_direct_indexed_parity_nullable_negative_and_fallback() {
    // 1. Non-null small-range + dictionary-encoded URL length + COUNT(DISTINCT)
    //    followed by growth (40_000) and mid-segment out-of-range fallback (500_000).
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("k_null", DataType::Int32, true),
        Field::new("k_neg", DataType::Int32, false),
        Field::new("v_i64", DataType::Int64, false),
        Field::new("v_f64", DataType::Float64, false),
        Field::new("uid", DataType::Int64, false),
        Field::new("url", DataType::Utf8, false),
    ]));

    let make_batch =
        |keys: Vec<i32>, k_null: Vec<Option<i32>>, k_neg: Vec<i32>, base_uid: i64| -> RecordBatch {
            let n = keys.len();
            let v_i64: Vec<i64> = (0..n)
                .map(|i| i64::try_from(i % 97).expect("fits") - 40)
                .collect();
            let v_f64: Vec<f64> = (0..n)
                .map(|i| f64::from(u32::try_from(i % 53).expect("fits")) * 0.5)
                .collect();
            let uid: Vec<i64> = (0..n)
                .map(|i| base_uid + i64::try_from(i % 29).expect("fits"))
                .collect();
            let urls = [
                "https://example.com/a",
                "https://example.com/longer/path",
                "https://wyrd.dev",
                "https://example.com/x/y/z",
            ];
            let url: Vec<&str> = (0..n).map(|i| urls[i % urls.len()]).collect();
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int32Array::from(keys)),
                    Arc::new(Int32Array::from(k_null)),
                    Arc::new(Int32Array::from(k_neg)),
                    Arc::new(Int64Array::from(v_i64)),
                    Arc::new(Float64Array::from(v_f64)),
                    Arc::new(Int64Array::from(uid)),
                    Arc::new(StringArray::from(url)),
                ],
            )
            .expect("batch")
        };

    // Batch 0: small range [0..200] (initializes DenseU32Table anchored at 0).
    let b0 = make_batch(
        (0..1_200).map(|i| i % 200).collect(),
        (0..1_200)
            .map(|i| if i % 11 == 0 { None } else { Some(i % 150) })
            .collect(),
        (0..1_200).map(|i| (i % 501) - 250).collect(),
        10_000,
    );
    // Batch 1: triggers DenseU32Table::grow_to (key = 40_000 < DENSE_U32_MAX_RANGE)
    // and then mid-batch out-of-range fallback (key = 500_000 > DENSE_U32_MAX_RANGE).
    let mut b1_keys: Vec<i32> = (0..600)
        .map(|i| if i % 50 == 0 { 40_000 } else { i % 200 })
        .collect();
    b1_keys.extend((0..400).map(|i| {
        if i % 7 == 0 {
            500_000 + (i % 13)
        } else {
            i % 200
        }
    }));
    let b1_null: Vec<Option<i32>> = (0..1_000)
        .map(|i| {
            if i % 9 == 0 {
                None
            } else if i > 700 && i % 5 == 0 {
                Some(600_000 + (i % 7))
            } else {
                Some(i % 150)
            }
        })
        .collect();
    let b1_neg: Vec<i32> = (0..1_000).map(|i| (i % 501) - 250).collect();
    let b1 = make_batch(b1_keys, b1_null, b1_neg, 10_010);

    // Use 1 partition so a single worker observes Batch 0 -> grow -> mid-batch fallback in Batch 1.
    let ctx = setup_vortex_table(&[b0, b1], 1, None).await;

    // Mixed aggs + AVG(octet_length(url)) + COUNT(DISTINCT uid) across dense -> grow -> fallback.
    let sql_mixed_distinct = "SELECT k, COUNT(*) AS c, SUM(v_i64) AS s, AVG(v_f64) AS af, \
                                     MIN(v_i64) AS mn, MAX(v_f64) AS mx, \
                                     AVG(octet_length(url)) AS al, COUNT(DISTINCT uid) AS du \
                              FROM t GROUP BY k ORDER BY k ASC";
    assert_sql_parity(&ctx, sql_mixed_distinct, "layout=FixedU32").await;

    // Mixed non-distinct aggs + AVG(octet_length(url)) in both Final and Partial modes.
    let sql_mixed_partial = "SELECT k, COUNT(*) AS c, SUM(v_i64) AS s, AVG(v_f64) AS af, \
                                    MIN(v_i64) AS mn, MAX(v_f64) AS mx, \
                                    AVG(octet_length(url)) AS al \
                             FROM t GROUP BY k ORDER BY k ASC";
    assert_sql_parity(&ctx, sql_mixed_partial, "layout=FixedU32").await;
    assert_partial_sql_parity(&ctx, sql_mixed_partial).await;

    // Single-pass COUNT(*)-only specialization across dense -> grow -> fallback.
    let sql_count = "SELECT k, COUNT(*) AS c FROM t GROUP BY k ORDER BY k ASC";
    assert_sql_parity(&ctx, sql_count, "layout=FixedU32").await;
    assert_partial_sql_parity(&ctx, sql_count).await;

    // Nullable Int32 key (NULL side accumulator + COUNT(DISTINCT) in Final, plus Partial parity).
    let sql_null_distinct = "SELECT k_null, COUNT(*) AS c, SUM(v_i64) AS s, COUNT(DISTINCT uid) AS du \
                             FROM t GROUP BY k_null ORDER BY k_null ASC NULLS FIRST";
    assert_sql_parity(&ctx, sql_null_distinct, "layout=FixedU32").await;
    let sql_null_partial = "SELECT k_null, COUNT(*) AS c, SUM(v_i64) AS s \
                            FROM t GROUP BY k_null ORDER BY k_null ASC NULLS FIRST";
    assert_partial_sql_parity(&ctx, sql_null_partial).await;

    // Negative Int32 keys crossing zero (-250..=250).
    let sql_neg = "SELECT k_neg, COUNT(*) AS c, SUM(v_i64) AS s, AVG(v_f64) AS a \
                   FROM t GROUP BY k_neg ORDER BY k_neg ASC";
    assert_sql_parity(&ctx, sql_neg, "layout=FixedU32").await;
    assert_partial_sql_parity(&ctx, sql_neg).await;
}

/// Verifies `DenseU32Table` memory reservation accounting: `pool.reserved() == 0`
/// after flush/drop and on OOM (`ResourcesExhausted`).
#[tokio::test]
async fn dense_u32_memory_accounting_drop_and_oom() {
    use super::ingest::{DenseU32Table, WorkerKeyState};
    use super::memory::TrackedReservation;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let aggs = vec![
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: false,
        },
    ];
    let scatter_spec = ScatterSpec::build(&aggs);

    {
        let mut tracked = TrackedReservation::new("dense_u32_test", &pool);
        let keys_small: Vec<u32> = (0..500).collect();
        let mut tbl = DenseU32Table::try_init(&keys_small, &aggs).expect("fits dense");
        let initial_bytes = tbl.allocated_bytes();
        assert!(initial_bytes > 0);
        tracked.sync_exact(initial_bytes).expect("reserve initial");
        assert_eq!(pool.reserved(), initial_bytes);

        // Trigger grow_to via a higher in-range key (20_000 < DENSE_U32_MAX_RANGE).
        let mut slot_indices = Vec::new();
        let consumed = tbl.prepare_slots(&[1, 20_000], &aggs, &mut slot_indices);
        assert_eq!(consumed, 2);
        let grown_bytes = tbl.allocated_bytes();
        assert!(grown_bytes > initial_bytes);
        tracked.sync_exact(grown_bytes).expect("reserve grown");
        assert_eq!(pool.reserved(), grown_bytes);

        // Flush into WorkerKeyState<u32> and verify dense bytes are released.
        let mut wks = WorkerKeyState::<u32>::new(&aggs, &scatter_spec);
        tbl.flush_into_parts(&mut wks);
        tracked
            .sync_exact(wks.allocated_bytes())
            .expect("sync post-flush");
        assert_eq!(pool.reserved(), wks.allocated_bytes());
    }
    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must return to 0 on drop"
    );

    // End-to-end OOM check with tiny 4 KiB pool: must return ResourcesExhausted
    // and leave pool.reserved() == 0.
    let schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int32, false),
        Field::new("v", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(
                (0..8_000).map(|i| i % 4_000).collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from(
                (0..8_000).map(i64::from).collect::<Vec<_>>(),
            )),
        ],
    )
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 1, Some(4_096)).await;
    let sql = "SELECT k, COUNT(*) AS c, SUM(v) AS s FROM t GROUP BY k";
    let df = ctx.sql(sql).await.expect("sql");
    let plan = fuse_vortex_plans(df.create_physical_plan().await.expect("plan"));
    let err = datafusion::physical_plan::collect(plan, ctx.task_ctx())
        .await
        .expect_err("tiny pool must trigger ResourcesExhausted");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got: {err:?}"
    );
    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "pool.reserved() must be 0 after OOM"
    );
}

/// Verifies end-to-end `COUNT(DISTINCT)` `Final` parity on `i32`, `i64`, and
/// `Utf8` (`GermanStr`, including compressed `OnPair` dictionaries exercising
/// `redecode_compressed`) for both global and grouped queries, leaving
/// `pool.reserved() == 0`.
#[tokio::test]
async fn distinct_dedup_filter_redecode_compressed_and_final_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("region_id", DataType::Int32, false),
        Field::new("phrase", DataType::Utf8, true),
        Field::new("uid_i64", DataType::Int64, true),
        Field::new("code_i32", DataType::Int32, true),
        Field::new("tag_str", DataType::Utf8, true),
    ]));

    let phrases: Vec<String> = (0..40)
        .map(|i| format!("search_phrase_with_common_prefix_for_onpair_compression_{i:03}"))
        .collect();
    let tags: Vec<String> = (0..50)
        .map(|i| format!("distinct_tag_value_with_shared_tokens_onpair_{i:03}"))
        .collect();

    let n = 6_000usize;
    let region_id: Vec<i32> = (0..n)
        .map(|i| i32::try_from(i % 37).expect("fits"))
        .collect();
    let phrase: Vec<Option<&str>> = (0..n)
        .map(|i| {
            if i % 41 == 0 {
                None
            } else if i % 5 == 0 {
                Some("")
            } else {
                Some(phrases[i % phrases.len()].as_str())
            }
        })
        .collect();
    let uid_i64: Vec<Option<i64>> = (0..n)
        .map(|i| {
            if i % 31 == 0 {
                None
            } else {
                Some(1_000_000 + i64::try_from(i % 113).expect("fits"))
            }
        })
        .collect();
    let code_i32: Vec<Option<i32>> = (0..n)
        .map(|i| {
            if i % 29 == 0 {
                None
            } else {
                Some(i32::try_from(i % 89).expect("fits") - 44)
            }
        })
        .collect();
    let tag_str: Vec<Option<&str>> = (0..n)
        .map(|i| {
            if i % 37 == 0 {
                None
            } else {
                Some(tags[i % tags.len()].as_str())
            }
        })
        .collect();

    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(region_id)),
            Arc::new(StringArray::from(phrase)),
            Arc::new(Int64Array::from(uid_i64)),
            Arc::new(Int32Array::from(code_i32)),
            Arc::new(StringArray::from(tag_str)),
        ],
    )
    .expect("batch");

    let ctx = setup_vortex_table(&[batch.clone(), batch], 2, None).await;

    // Global COUNT(DISTINCT) over i64, i32, and Utf8.
    let sql_global = "SELECT COUNT(DISTINCT uid_i64) AS d64, \
                             COUNT(DISTINCT code_i32) AS d32, \
                             COUNT(DISTINCT tag_str) AS ds \
                      FROM t";
    assert_sql_parity(&ctx, sql_global, "layout=Empty").await;

    // Grouped FixedU32 COUNT(DISTINCT) over i64, i32, and Utf8.
    let sql_grouped_u32 = "SELECT region_id, \
                                  COUNT(DISTINCT uid_i64) AS d64, \
                                  COUNT(DISTINCT code_i32) AS d32, \
                                  COUNT(DISTINCT tag_str) AS ds \
                           FROM t GROUP BY region_id ORDER BY region_id ASC";
    assert_sql_parity(&ctx, sql_grouped_u32, "layout=FixedU32").await;

    // Grouped GermanStr (compressed OnPair dict) COUNT(DISTINCT) over i64 and Utf8.
    let sql_grouped_str = "SELECT phrase, \
                                  COUNT(DISTINCT uid_i64) AS d64, \
                                  COUNT(DISTINCT tag_str) AS ds, \
                                  COUNT(*) AS c \
                           FROM t GROUP BY phrase ORDER BY phrase ASC NULLS FIRST";
    assert_sql_parity(&ctx, sql_grouped_str, "layout=GermanStr").await;

    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "pool.reserved() must be 0 after COUNT(DISTINCT) queries"
    );
}

/// Verifies end-to-end `Q28`-shaped dictionary aggregation:
/// `REGEXP_REPLACE(referer, '^https?://(?:www\.)?([^/]+)/.*$', '\1') AS k`,
/// `AVG(length(referer)) AS l`, `COUNT(*) AS c`, `MIN(referer)`,
/// `WHERE referer <> ''`, `GROUP BY k`, `HAVING COUNT(*) > ...`,
/// `ORDER BY l DESC, k ASC LIMIT 25` over > 256 unique dictionary entries
/// (triggering compacted `FlatDict` host extraction, native UTF-8 `length()`,
/// and sorted-dict `MIN(referer)` folding) with ASCII + multi-byte UTF-8 URLs,
/// non-matching strings, empty strings, and `NULL`s.
#[tokio::test]
async fn q28_regexp_replace_avg_char_length_min_referer_parity() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "referer",
        DataType::Utf8View,
        true,
    )]));
    let mut batches = Vec::new();
    for b in 0..4i32 {
        let mut refs = Vec::with_capacity(4_000);
        for i in 0..4_000i32 {
            let v = match (i + b) % 29 {
                0 => None,
                1 => Some(String::new()),
                2 => Some(format!("direct-ref-{}", (i + b) % 4)),
                3 => Some(format!(
                    "https://пример.рф/путь/{:03}?q=тест{}",
                    (i * 5 + b) % 45,
                    b
                )),
                4 => Some(format!(
                    "http://café.example.org/page/{:03}/résumé",
                    (i * 3 + b) % 45
                )),
                _ => {
                    let dom = (i + b * 3) % 10;
                    let path = (i * 7 + b) % 60;
                    let scheme = if (i + b) % 2 == 0 {
                        "https://www."
                    } else {
                        "http://"
                    };
                    Some(format!("{scheme}host{dom:02}.example.org/item/{path:03}"))
                }
            };
            refs.push(v);
        }
        batches.push(
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(arrow::array::StringViewArray::from(refs))],
            )
            .expect("batch"),
        );
    }
    let ctx = setup_vortex_table(&batches, 2, None).await;
    let sql = "SELECT REGEXP_REPLACE(referer, '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') AS k, \
                      AVG(length(referer)) AS l, COUNT(*) AS c, MIN(referer) AS m \
               FROM t \
               WHERE referer <> '' \
               GROUP BY k \
               HAVING COUNT(*) > 50 \
               ORDER BY l DESC, k ASC LIMIT 25";
    assert_sql_parity(&ctx, sql, "layout=GermanStr").await;

    // Also verify distributed `Partial -> Final` parity.
    let df = ctx.sql(sql).await.expect("sql");
    let baseline_plan = df.create_physical_plan().await.expect("plan");
    let distributed_plan = Arc::clone(&baseline_plan)
        .transform_down(|node| {
            if let Some(agg) = node.downcast_ref::<AggregateExec>()
                && *agg.mode() == datafusion::physical_plan::aggregates::AggregateMode::Partial
            {
                return Ok(Transformed::yes(fuse_vortex_plans(Arc::clone(&node))));
            }
            Ok(Transformed::no(node))
        })
        .expect("transform")
        .data;
    let explain = displayable(distributed_plan.as_ref())
        .indent(true)
        .to_string();
    assert!(
        explain.contains("VortexAggregateExec: mode=Partial"),
        "expected VortexAggregateExec: mode=Partial in plan:\n{explain}"
    );
    let baseline_batches = datafusion::physical_plan::collect(baseline_plan, ctx.task_ctx())
        .await
        .expect("baseline collect");
    let distributed_batches = datafusion::physical_plan::collect(distributed_plan, ctx.task_ctx())
        .await
        .expect("distributed collect");
    assert_eq!(
        batches_to_sorted_lines(&baseline_batches),
        batches_to_sorted_lines(&distributed_batches),
        "Q28 distributed Partial -> Final parity mismatch"
    );

    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "pool.reserved() must be 0 after Q28 query"
    );
}

/// Verifies that `PendingDictPreAgg` admits a `> 262,144`-entry (`300,000`-entry)
/// sorted [`crate::storage::file_cache::FlatDict`] compacted to 100 domains with
/// `COUNT(*)`, `AVG(octet_length)`, and `MIN(Referer)` in direct-compacted mode
/// across multiple segments sharing distinct outer `ArrayRef` wrappers over the
/// same canonical `FlatDict`, proving exact parity, zero row-by-row fallback,
/// and compact memory usage well below raw-dictionary size (`300_000 * 8 B = 2.4 MiB`).
#[test]
fn pending_dict_pre_agg_admits_large_compacted_sorted_flat_dict_with_exact_parity() {
    use std::collections::BTreeMap;

    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use uuid::Uuid;
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::dtype::{DType, Nullability};
    use vortex::mask::Mask;
    use vortex::session::VortexSession;
    use wyrd_spec::DataTenantId;

    use super::agg_state::{AccSlot, AggKind, ScatterSpec};
    use super::dict_eval::CompactedDict;
    use super::german_str::{
        BYTE_HASHER_SEED, GermanStr, SharedBorrowedDictRegistry, StrArena, StrStore,
    };
    use super::ingest::{PendingDictPreAgg, WorkerKeyState};
    use super::vector::{DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch};
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
        varbin_array_from_retained_flat_dict,
    };

    let num_domains = 100usize;
    let per_domain = 3_000usize;
    let raw_dict_len = num_domains * per_domain; // 300,000 > 262,144

    // Build a strictly lexicographically sorted 300,000-entry FlatDict and its
    // 100-domain compacted target (`remap[raw_code] = domain_id`) + octet_length dict.
    let mut offsets = Vec::with_capacity(raw_dict_len + 1);
    let mut bytes = Vec::with_capacity(raw_dict_len * 48);
    let mut remap = Vec::with_capacity(raw_dict_len);
    let mut octet_lens = Vec::with_capacity(raw_dict_len);
    offsets.push(0u32);
    for d in 0..num_domains {
        for p in 0..per_domain {
            // Varying suffix lengths so AVG(octet_length) is non-trivial.
            let extra = (p % 7) + 1;
            let s = format!(
                "https://domain-{d:03}.example.com/p/{p:06}/{}",
                "x".repeat(extra)
            );
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(u32::try_from(bytes.len()).expect("offset fits in u32"));
            remap.push(u32::try_from(d).expect("domain id fits in u32"));
            octet_lens.push(i32::try_from(s.len()).expect("len fits in i32"));
        }
    }
    let flat = FlatDict {
        offsets: vortex::buffer::Buffer::from(offsets),
        bytes,
        is_sorted: true,
        empty_code: None,
        is_binary: false,
    };
    let cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
    let tenant_id = DataTenantId::new(Uuid::now_v7()).expect("valid tenant id");
    let raw_est = flat.retained_bytes();
    let CacheOutcome::Cached(raw_entry) = cache
        .get_or_insert_flat_dict(
            FlatDictKey {
                tenant_id,
                object: ObjectIdentity::from_path("test/q28_300k_raw.vortex", None),
                col_id: 0,
                dict_slice_id: 0,
            },
            raw_est,
            || Ok::<_, ()>(flat.clone()),
        )
        .expect("cache raw flat dict")
    else {
        panic!("expected cached raw flat dict");
    };

    // Build distinct outer ArrayRefs (non-nullable vs nullable) wrapping the
    // exact same canonical FlatDict to verify canonical identity matching.
    let raw_arr_seg1 = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(Arc::clone(&raw_entry)),
        DType::Utf8(Nullability::NonNullable),
    );
    let raw_arr_seg2 = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(Arc::clone(&raw_entry)),
        DType::Utf8(Nullability::Nullable),
    );
    assert!(
        !vortex::array::ArrayRef::ptr_eq(&raw_arr_seg1, &raw_arr_seg2),
        "test setup must use distinct outer ArrayRef wrappers over the same FlatDict"
    );

    // Build 100-domain unique_values FlatDict.
    let mut dom_offsets = Vec::with_capacity(num_domains + 1);
    let mut dom_bytes = Vec::new();
    dom_offsets.push(0u32);
    for d in 0..num_domains {
        let dom = format!("domain-{d:03}.example.com");
        dom_bytes.extend_from_slice(dom.as_bytes());
        dom_offsets.push(u32::try_from(dom_bytes.len()).expect("offset fits in u32"));
    }
    let dom_flat = FlatDict {
        offsets: vortex::buffer::Buffer::from(dom_offsets),
        bytes: dom_bytes,
        is_sorted: true,
        empty_code: None,
        is_binary: false,
    };
    let dom_est = dom_flat.retained_bytes();
    let CacheOutcome::Cached(dom_entry) = cache
        .get_or_insert_flat_dict(
            FlatDictKey {
                tenant_id,
                object: ObjectIdentity::from_path("test/q28_300k_dom.vortex", None),
                col_id: 0,
                dict_slice_id: 0,
            },
            dom_est,
            || Ok::<_, ()>(dom_flat.clone()),
        )
        .expect("cache domain flat dict")
    else {
        panic!("expected cached domain flat dict");
    };
    let unique_values = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(Arc::clone(&dom_entry)),
        DType::Utf8(Nullability::NonNullable),
    );

    let compacted = CompactedDict {
        remap: Arc::new(remap),
        unique_values,
    };
    let len_dict_values = PrimitiveArray::from_iter(octet_lens.clone()).into_array();

    // Two segments spanning codes across all 100 domains, including codes > 262,144.
    let seg1_codes: Vec<u32> = (0..2_000u32)
        .map(|i| {
            let d = (i as usize) % num_domains;
            let p = ((i as usize) * 37 + 150) % per_domain;
            u32::try_from(d * per_domain + p).expect("code fits")
        })
        .collect();
    let seg2_codes: Vec<u32> = (0..2_000u32)
        .map(|i| {
            let d = (i as usize) % num_domains;
            let p = ((i as usize) * 19 + 5) % per_domain;
            u32::try_from(d * per_domain + p).expect("code fits")
        })
        .collect();

    // Compute exact reference results per domain.
    let mut expected: BTreeMap<String, (u64, f64, String)> = BTreeMap::new();
    for &code in seg1_codes.iter().chain(seg2_codes.iter()) {
        let d = (code as usize) / per_domain;
        let dom = format!("domain-{d:03}.example.com");
        let s = std::str::from_utf8(flat.get_bytes(code).expect("valid code"))
            .expect("utf8")
            .to_owned();
        let l = f64::from(octet_lens[code as usize]);
        expected
            .entry(dom)
            .and_modify(|(cnt, sum, min_s)| {
                *cnt += 1;
                *sum += l;
                if s < *min_s {
                    *min_s = s.clone();
                }
            })
            .or_insert((1, l, s));
    }

    let make_seg = |codes_vec: Vec<u32>, raw_arr: vortex::array::ArrayRef| {
        let len = codes_vec.len();
        let prim = PrimitiveArray::from_iter(codes_vec);
        let shared_codes = DictCodes::Primitive(prim);
        let mask = Mask::new_true(len);
        DecodedSegment {
            len,
            columns: vec![
                VortexColumn::Dict {
                    codes: shared_codes.clone(),
                    codes_validity: mask.clone(),
                    values: raw_arr.clone(),
                    compacted: Some(compacted.clone()),
                    offset: 0,
                    len,
                },
                VortexColumn::Dict {
                    codes: shared_codes.clone(),
                    codes_validity: mask.clone(),
                    values: len_dict_values.clone(),
                    compacted: None,
                    offset: 0,
                    len,
                },
                VortexColumn::Dict {
                    codes: shared_codes,
                    codes_validity: mask,
                    values: raw_arr,
                    compacted: None,
                    offset: 0,
                    len,
                },
            ],
        }
    };

    let seg1 = make_seg(seg1_codes, raw_arr_seg1);
    let seg2 = make_seg(seg2_codes, raw_arr_seg2);

    let aggs = vec![
        AggKind::CountStar,
        AggKind::Avg {
            proj_col: 1,
            input_type: DataType::Int32,
            input_nullable: false,
        },
        AggKind::MinBytes {
            proj_col: 2,
            data_type: DataType::Utf8View,
        },
    ];
    let scatter_spec = ScatterSpec::build(&aggs);

    // Tight pool (1 MiB) — strictly smaller than a raw 300,000-entry `dict_counts`
    // array (`2.4 MiB`), proving direct-compacted streaming allocates only
    // `compacted_len`-sized arrays (~6 KiB).
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let session = VortexSession::default();
    let mut vx_ctx = session.create_execution_ctx();

    let mut wks = WorkerKeyState::new(&aggs, &scatter_spec);
    let initial_wks_bytes = wks.allocated_bytes();
    let mut pending = PendingDictPreAgg::default();

    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        assert!(
            pending
                .try_ingest_segment(&mut wks, 0, &seg1, &aggs, &mut scratch)
                .expect("ingest seg1"),
            "PendingDictPreAgg must admit 300,000-entry compacted sorted FlatDict seg1 without fallback"
        );
        // Canonical FlatDict identity: seg2 uses a distinct outer ArrayRef wrapper
        // over the same FlatDict, so seg1 must NOT have flushed into `wks` yet.
        assert!(
            pending
                .try_ingest_segment(&mut wks, 0, &seg2, &aggs, &mut scratch)
                .expect("ingest seg2"),
            "PendingDictPreAgg must admit seg2 via canonical FlatDict identity without fallback"
        );
        assert_eq!(
            wks.allocated_bytes(),
            initial_wks_bytes,
            "canonical FlatDict match must accumulate across seg1 and seg2 without mid-slice flush"
        );
        pending
            .flush_into(&mut wks, &aggs, &mut scratch)
            .expect("flush direct-compacted pre-agg");
    }
    drop(pending);
    let finished = wks.finish(0, &aggs);

    let store = StrStore::single(&local_dicts, arena.as_slice());
    let mut actual: BTreeMap<String, (u64, f64, String)> = BTreeMap::new();
    for part in &finished.flushed {
        for fp in part {
            for (i, hk) in fp.keys.iter().enumerate() {
                let mut key_str = String::new();
                store.with_bytes(hk.str, |opt| {
                    key_str = std::str::from_utf8(opt.expect("non-null domain"))
                        .expect("utf8")
                        .to_owned();
                });
                let base = i * aggs.len();
                let cnt = fp.accs[base].lo;
                let avg_slot: AccSlot = fp.accs[base + 1];
                assert_eq!(avg_slot.hi, cnt);
                let avg_sum = f64::from_bits(avg_slot.lo);
                let min_slot = fp.accs[base + 2];
                let min_gs = GermanStr::from_u64_pair(min_slot.lo, min_slot.hi);
                let mut min_str = String::new();
                store.with_bytes(min_gs, |opt| {
                    min_str = std::str::from_utf8(opt.expect("non-null min"))
                        .expect("utf8")
                        .to_owned();
                });
                actual.insert(key_str, (cnt, avg_sum, min_str));
            }
        }
    }

    assert_eq!(actual.len(), expected.len());
    for (dom, (exp_cnt, exp_sum, exp_min)) in &expected {
        let (act_cnt, act_sum, act_min) = actual
            .get(dom)
            .unwrap_or_else(|| panic!("missing domain {dom}"));
        assert_eq!(act_cnt, exp_cnt, "COUNT(*) mismatch for {dom}");
        assert!(
            (act_sum - exp_sum).abs() < 1e-9,
            "AVG sum mismatch for {dom}: got {act_sum}, expected {exp_sum}"
        );
        assert_eq!(act_min, exp_min, "MIN(Referer) mismatch for {dom}");
    }
    drop(shared_dicts);
    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must return to 0 after dropping pre-agg and registry"
    );
}

/// Verifies that a tight [`datafusion::execution::memory_pool::GreedyMemoryPool`]
/// rejects an oversized uncompacted `PendingDictPreAgg` pre-allocation BEFORE
/// allocating, falling back cleanly (`Ok(false)`) with `pool.reserved() == 0`.
#[test]
fn pending_dict_pre_agg_rejects_oversized_alloc_under_tight_pool_with_zero_reserved() {
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use uuid::Uuid;
    use vortex::VortexSessionDefault as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::dtype::{DType, Nullability};
    use vortex::mask::Mask;
    use vortex::session::VortexSession;
    use wyrd_spec::DataTenantId;

    use super::agg_state::{AggKind, ScatterSpec};
    use super::german_str::{BYTE_HASHER_SEED, SharedBorrowedDictRegistry, StrArena};
    use super::ingest::{PendingDictPreAgg, WorkerKeyState};
    use super::vector::{DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch};
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
        varbin_array_from_retained_flat_dict,
    };

    // Build a 300,000-entry uncompacted FlatDict requiring >= 2.4 MiB for `dict_counts`.
    let dict_len = 300_000usize;
    let mut offsets = Vec::with_capacity(dict_len + 1);
    let mut bytes = Vec::with_capacity(dict_len * 16);
    offsets.push(0u32);
    for i in 0..dict_len {
        let s = format!("key-{i:06}");
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(u32::try_from(bytes.len()).expect("offset fits in u32"));
    }
    let flat = FlatDict {
        offsets: vortex::buffer::Buffer::from(offsets),
        bytes,
        is_sorted: true,
        empty_code: None,
        is_binary: false,
    };
    let cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
    let est = flat.retained_bytes();
    let CacheOutcome::Cached(entry) = cache
        .get_or_insert_flat_dict(
            FlatDictKey {
                tenant_id: DataTenantId::new(Uuid::now_v7()).expect("valid tenant id"),
                object: ObjectIdentity::from_path("test/tight_pool_300k.vortex", None),
                col_id: 0,
                dict_slice_id: 0,
            },
            est,
            || Ok::<_, ()>(flat),
        )
        .expect("cache flat dict")
    else {
        panic!("expected cached flat dict");
    };
    let values = varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Cached(entry),
        DType::Utf8(Nullability::NonNullable),
    );
    let codes = PrimitiveArray::from_iter((0..64u32).map(|i| i * 1_000));
    let seg = DecodedSegment {
        len: 64,
        columns: vec![VortexColumn::Dict {
            codes: DictCodes::Primitive(codes),
            codes_validity: Mask::new_true(64),
            values,
            compacted: None,
            offset: 0,
            len: 64,
        }],
    };

    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    // 64 KiB pool: far below the 2.4 MiB needed for 300,000-entry `dict_counts`.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let session = VortexSession::default();
    let mut vx_ctx = session.create_execution_ctx();
    let mut wks = WorkerKeyState::new(&aggs, &scatter_spec);
    let mut pending = PendingDictPreAgg::default();

    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        let admitted = pending
            .try_ingest_segment(&mut wks, 0, &seg, &aggs, &mut scratch)
            .expect("oversized pre-agg must cleanly fall back rather than panicking");
        assert!(
            !admitted,
            "tight 64 KiB pool must reject 2.4 MiB PendingDictPreAgg pre-allocation"
        );
    }

    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must remain 0 after rejecting oversized PendingDictPreAgg pre-allocation"
    );
    drop(pending);
    drop(shared_dicts);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies exact `COUNT`, `SUM`, `AVG`, and `MIN` parity across
/// `fallback-compacted -> direct-compacted (multi-segment) -> raw -> direct-compacted`
/// transitions in `PendingDictPreAgg` with overlapping compacted IDs,
/// different length distributions, and NULL keys, proving no stale
/// `active_cids` or `direct_active_flags` survive across mode switches.
#[test]
fn pending_dict_pre_agg_fallback_compacted_to_direct_compacted_exact_parity() {
    use std::collections::BTreeMap;

    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use uuid::Uuid;
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::dtype::{DType, Nullability};
    use vortex::mask::Mask;
    use vortex::session::VortexSession;
    use wyrd_spec::DataTenantId;

    use super::agg_state::{AccSlot, AggKind, ScatterSpec};
    use super::dict_eval::{COMPACT_NULL_ID, CompactedDict};
    use super::german_str::{
        BYTE_HASHER_SEED, GermanStr, SharedBorrowedDictRegistry, StrArena, StrStore,
    };
    use super::ingest::{PendingDictPreAgg, WorkerKeyState};
    use super::vector::{DecodedSegment, DictCodes, DictValuesCache, VortexColumn, WorkerScratch};
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
        varbin_array_from_retained_flat_dict,
    };

    type RefAgg = (u64, i64, f64, u64, String);

    let cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
    let tenant_id = DataTenantId::new(Uuid::now_v7()).expect("valid tenant id");

    let build_flat_arr = |path: &str, entries: &[String], is_sorted: bool| {
        let mut offsets = Vec::with_capacity(entries.len() + 1);
        let mut bytes = Vec::new();
        offsets.push(0u32);
        for s in entries {
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(u32::try_from(bytes.len()).expect("offset fits in u32"));
        }
        let flat = FlatDict {
            offsets: vortex::buffer::Buffer::from(offsets),
            bytes,
            is_sorted,
            empty_code: None,
            is_binary: false,
        };
        let est = flat.retained_bytes();
        let CacheOutcome::Cached(entry) = cache
            .get_or_insert_flat_dict(
                FlatDictKey {
                    tenant_id,
                    object: ObjectIdentity::from_path(path, None),
                    col_id: 0,
                    dict_slice_id: 0,
                },
                est,
                || Ok::<_, ()>(flat),
            )
            .expect("cache flat dict")
        else {
            panic!("expected cached flat dict");
        };
        varbin_array_from_retained_flat_dict(
            RetainedFlatDict::Cached(entry),
            DType::Utf8(Nullability::NonNullable),
        )
    };

    // Helper to record reference aggregates per domain (Option<String> for NULL keys).
    let mut expected: BTreeMap<Option<String>, RefAgg> = BTreeMap::new();
    let mut record_expected = |dom: Option<String>, url: &str, len: i32| {
        expected
            .entry(dom)
            .and_modify(|(cnt, sum_i64, avg_sum, avg_cnt, min_s)| {
                *cnt += 1;
                *sum_i64 += i64::from(len);
                *avg_sum += f64::from(len);
                *avg_cnt += 1;
                if url < min_s.as_str() {
                    min_s.clear();
                    min_s.push_str(url);
                }
            })
            .or_insert_with(|| (1, i64::from(len), f64::from(len), 1, url.to_owned()));
    };

    // Target 1 (fallback-compacted): unsorted FlatDict (`is_sorted = false`) forces
    // `prepare_direct_compacted_sources` to return `None`, exercising `flush_compacted_into`.
    // 6 domains (cids 0..6) + 1 COMPACT_NULL_ID raw entry, short URL lengths (~30..45 B).
    let t1_domains: Vec<String> = (0..6).map(|d| format!("dom-{d:02}.example.com")).collect();
    let mut t1_urls = Vec::new();
    let mut t1_remap = Vec::new();
    let mut t1_lens = Vec::new();
    // Intentionally unsorted order across domains.
    for d in (0..6).rev() {
        for p in 0..4 {
            let s = format!(
                "https://dom-{d:02}.example.com/s/{p}/{}",
                "a".repeat(p * 3 + 1)
            );
            t1_lens.push(i32::try_from(s.len()).expect("len fits"));
            t1_urls.push(s);
            t1_remap.push(u32::try_from(d).expect("cid fits"));
        }
    }
    // Add one raw entry mapping to COMPACT_NULL_ID.
    let null_url_1 = "https://null-1.example.com/z".to_owned();
    t1_lens.push(i32::try_from(null_url_1.len()).expect("len fits"));
    t1_urls.push(null_url_1);
    t1_remap.push(COMPACT_NULL_ID);

    let t1_raw_arr = build_flat_arr("test/wave_e_t1_raw.vortex", &t1_urls, false);
    let t1_unique_arr = build_flat_arr("test/wave_e_t1_dom.vortex", &t1_domains, true);
    let t1_compacted = CompactedDict {
        remap: Arc::new(t1_remap.clone()),
        unique_values: t1_unique_arr,
    };
    let t1_len_arr = PrimitiveArray::from_iter(t1_lens.clone()).into_array();
    let t1_codes: Vec<u32> = (0..t1_urls.len() * 3)
        .map(|i| u32::try_from(i % t1_urls.len()).expect("code fits"))
        .collect();
    for &c in &t1_codes {
        let cu = c as usize;
        let cid = t1_remap[cu];
        let dom = (cid != COMPACT_NULL_ID).then(|| t1_domains[cid as usize].clone());
        record_expected(dom, &t1_urls[cu], t1_lens[cu]);
    }

    // Target 2 (direct-compacted, 2 segments): sorted FlatDict (`is_sorted = true`) with
    // overlapping compacted IDs (cids 0..6 matching `dom-00..dom-05`) and much longer URLs
    // (~100..135 B) so any duplicate emission of stale `active_cids` immediately skews AVG.
    let t2_domains: Vec<String> = (0..6).map(|d| format!("dom-{d:02}.example.com")).collect();
    let mut t2_urls = Vec::new();
    let mut t2_remap = Vec::new();
    let mut t2_lens = Vec::new();
    for d in 0..6 {
        for p in 0..5 {
            let s = format!(
                "https://dom-{d:02}.example.com/long/{p:02}/{}",
                "x".repeat(65 + d * 4 + p * 3)
            );
            t2_lens.push(i32::try_from(s.len()).expect("len fits"));
            t2_urls.push(s);
            t2_remap.push(u32::try_from(d).expect("cid fits"));
        }
    }
    let null_url_2 = format!("https://z-null-2.example.com/{}", "n".repeat(80));
    t2_lens.push(i32::try_from(null_url_2.len()).expect("len fits"));
    t2_urls.push(null_url_2);
    t2_remap.push(COMPACT_NULL_ID);

    let t2_raw_arr = build_flat_arr("test/wave_e_t2_raw.vortex", &t2_urls, true);
    let t2_unique_arr = build_flat_arr("test/wave_e_t2_dom.vortex", &t2_domains, true);
    let t2_compacted = CompactedDict {
        remap: Arc::new(t2_remap.clone()),
        unique_values: t2_unique_arr,
    };
    let t2_len_arr = PrimitiveArray::from_iter(t2_lens.clone()).into_array();
    let t2_codes_seg1: Vec<u32> = (0..60)
        .map(|i| u32::try_from((i * 7) % t2_urls.len()).expect("code fits"))
        .collect();
    let t2_codes_seg2: Vec<u32> = (0..45)
        .map(|i| u32::try_from((i * 11 + 3) % t2_urls.len()).expect("code fits"))
        .collect();
    for &c in t2_codes_seg1.iter().chain(t2_codes_seg2.iter()) {
        let cu = c as usize;
        let cid = t2_remap[cu];
        let dom = (cid != COMPACT_NULL_ID).then(|| t2_domains[cid as usize].clone());
        record_expected(dom, &t2_urls[cu], t2_lens[cu]);
    }

    // Target 3 (raw uncompacted): `compacted = None`, overlapping domain keys `dom-00..dom-03`.
    let t3_domains: Vec<String> = (0..4).map(|d| format!("dom-{d:02}.example.com")).collect();
    let t3_lens: Vec<i32> = vec![19, 23, 29, 31];
    let t3_raw_arr = build_flat_arr("test/wave_e_t3_raw.vortex", &t3_domains, true);
    let t3_len_arr = PrimitiveArray::from_iter(t3_lens.clone()).into_array();
    let t3_codes: Vec<u32> = (0..20)
        .map(|i| u32::try_from(i % 4).expect("code fits"))
        .collect();
    for &c in &t3_codes {
        let cu = c as usize;
        record_expected(Some(t3_domains[cu].clone()), &t3_domains[cu], t3_lens[cu]);
    }

    // Target 4 (direct-compacted with smaller `unique_len = 3`): verifies shrinking
    // `unique_len` after raw and prior larger compacted targets leaves no stale flags.
    let t4_domains: Vec<String> = (0..3).map(|d| format!("dom-{d:02}.example.com")).collect();
    let mut t4_urls = Vec::new();
    let mut t4_remap = Vec::new();
    let mut t4_lens = Vec::new();
    for d in 0..3 {
        for p in 0..3 {
            let s = format!(
                "https://dom-{d:02}.example.com/t4/{p}/{}",
                "q".repeat(15 + p * 5)
            );
            t4_lens.push(i32::try_from(s.len()).expect("len fits"));
            t4_urls.push(s);
            t4_remap.push(u32::try_from(d).expect("cid fits"));
        }
    }
    let t4_raw_arr = build_flat_arr("test/wave_e_t4_raw.vortex", &t4_urls, true);
    let t4_unique_arr = build_flat_arr("test/wave_e_t4_dom.vortex", &t4_domains, true);
    let t4_compacted = CompactedDict {
        remap: Arc::new(t4_remap.clone()),
        unique_values: t4_unique_arr,
    };
    let t4_len_arr = PrimitiveArray::from_iter(t4_lens.clone()).into_array();
    let t4_codes: Vec<u32> = (0..27)
        .map(|i| u32::try_from((i * 5) % t4_urls.len()).expect("code fits"))
        .collect();
    for &c in &t4_codes {
        let cu = c as usize;
        let cid = t4_remap[cu];
        record_expected(
            Some(t4_domains[cid as usize].clone()),
            &t4_urls[cu],
            t4_lens[cu],
        );
    }

    let make_seg = |codes_vec: Vec<u32>,
                    raw_arr: vortex::array::ArrayRef,
                    len_arr: vortex::array::ArrayRef,
                    compacted: Option<CompactedDict>| {
        let len = codes_vec.len();
        let prim = PrimitiveArray::from_iter(codes_vec);
        let shared_codes = DictCodes::Primitive(prim);
        let mask = Mask::new_true(len);
        DecodedSegment {
            len,
            columns: vec![
                VortexColumn::Dict {
                    codes: shared_codes.clone(),
                    codes_validity: mask.clone(),
                    values: raw_arr.clone(),
                    compacted,
                    offset: 0,
                    len,
                },
                VortexColumn::Dict {
                    codes: shared_codes.clone(),
                    codes_validity: mask.clone(),
                    values: len_arr,
                    compacted: None,
                    offset: 0,
                    len,
                },
                VortexColumn::Dict {
                    codes: shared_codes,
                    codes_validity: mask,
                    values: raw_arr,
                    compacted: None,
                    offset: 0,
                    len,
                },
            ],
        }
    };

    let seg_t1 = make_seg(t1_codes, t1_raw_arr, t1_len_arr, Some(t1_compacted));
    let seg_t2_a = make_seg(
        t2_codes_seg1,
        t2_raw_arr.clone(),
        t2_len_arr.clone(),
        Some(t2_compacted.clone()),
    );
    let seg_t2_b = make_seg(t2_codes_seg2, t2_raw_arr, t2_len_arr, Some(t2_compacted));
    let seg_t3 = make_seg(t3_codes, t3_raw_arr, t3_len_arr, None);
    let seg_t4 = make_seg(t4_codes, t4_raw_arr, t4_len_arr, Some(t4_compacted));

    let aggs = vec![
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int32,
            output_type: DataType::Int64,
            input_nullable: false,
        },
        AggKind::Avg {
            proj_col: 1,
            input_type: DataType::Int32,
            input_nullable: false,
        },
        AggKind::MinBytes {
            proj_col: 2,
            data_type: DataType::Utf8View,
        },
    ];
    let scatter_spec = ScatterSpec::build(&aggs);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024 * 1024));
    let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::default();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let session = VortexSession::default();
    let mut vx_ctx = session.create_execution_ctx();
    let mut wks = WorkerKeyState::new(&aggs, &scatter_spec);
    let mut pending = PendingDictPreAgg::default();

    {
        let mut scratch = WorkerScratch {
            dict_cache: &mut dict_cache,
            shared_dicts: &shared_dicts,
            shared_eval: None,
            local_dicts: &mut local_dicts,
            arena: &mut arena,
            hasher: &hasher,
            ctx: &mut vx_ctx,
        };
        for (label, seg) in [
            ("t1 fallback-compacted", &seg_t1),
            ("t2a direct-compacted", &seg_t2_a),
            ("t2b direct-compacted same-target", &seg_t2_b),
            ("t3 raw uncompacted", &seg_t3),
            ("t4 direct-compacted smaller", &seg_t4),
        ] {
            assert!(
                pending
                    .try_ingest_segment(&mut wks, 0, seg, &aggs, &mut scratch)
                    .unwrap_or_else(|e| panic!("ingest {label} failed: {e}")),
                "{label} must be admitted by PendingDictPreAgg"
            );
        }
        pending
            .flush_into(&mut wks, &aggs, &mut scratch)
            .expect("final flush");
    }
    drop(pending);
    let finished = wks.finish(0, &aggs);

    let store = StrStore::single(&local_dicts, arena.as_slice());
    let mut actual: BTreeMap<Option<String>, RefAgg> = BTreeMap::new();
    for part in &finished.flushed {
        for fp in part {
            for (i, hk) in fp.keys.iter().enumerate() {
                let mut key_opt = None;
                store.with_bytes(hk.str, |opt| {
                    key_opt = opt.map(|b| std::str::from_utf8(b).expect("utf8").to_owned());
                });
                let base = i * aggs.len();
                let cnt = fp.accs[base].lo;
                let sum_i64 = fp.accs[base + 1].lo.cast_signed();
                let avg_slot: AccSlot = fp.accs[base + 2];
                let avg_sum = f64::from_bits(avg_slot.lo);
                let avg_cnt = avg_slot.hi;
                let min_slot = fp.accs[base + 3];
                let min_gs = GermanStr::from_u64_pair(min_slot.lo, min_slot.hi);
                let mut min_str = String::new();
                store.with_bytes(min_gs, |opt| {
                    min_str = std::str::from_utf8(opt.expect("non-null min"))
                        .expect("utf8")
                        .to_owned();
                });
                let prev =
                    actual.insert(key_opt.clone(), (cnt, sum_i64, avg_sum, avg_cnt, min_str));
                assert!(prev.is_none(), "duplicate flushed key {key_opt:?}");
            }
        }
    }

    assert_eq!(actual.len(), expected.len());
    for (dom, (exp_cnt, exp_sum, exp_avg_sum, exp_avg_cnt, exp_min)) in &expected {
        let (act_cnt, act_sum, act_avg_sum, act_avg_cnt, act_min) = actual
            .get(dom)
            .unwrap_or_else(|| panic!("missing group {dom:?}"));
        assert_eq!(act_cnt, exp_cnt, "COUNT(*) mismatch for {dom:?}");
        assert_eq!(act_sum, exp_sum, "SUM mismatch for {dom:?}");
        assert_eq!(act_avg_cnt, exp_avg_cnt, "AVG count mismatch for {dom:?}");
        assert!(
            (act_avg_sum - exp_avg_sum).abs() < 1e-9,
            "AVG sum mismatch for {dom:?}: got {act_avg_sum}, expected {exp_avg_sum}"
        );
        let act_avg = act_avg_sum / (*act_avg_cnt as f64);
        let exp_avg = exp_avg_sum / (*exp_avg_cnt as f64);
        assert!(
            (act_avg - exp_avg).abs() < 1e-12,
            "AVG mismatch for {dom:?}: got {act_avg}, expected {exp_avg}"
        );
        assert_eq!(act_min, exp_min, "MIN mismatch for {dom:?}");
    }

    drop(shared_dicts);
    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must return to 0 after dropping pre-agg and registry"
    );
}

#[test]
fn dict_handle_cross_slot_constant_uniqueness_and_forced_hash_collision() {
    use super::german_str::{
        BYTE_HASHER_SEED, DictHandle, GermanStr, HashedGermanStr, SharedBorrowedDictRegistry,
        StrArena, StrStore,
    };
    use super::key_layout::GroupKey as _;
    use crate::storage::CachedDecodedVarBinView;
    use datafusion::common::hash_utils::LocalByteHasher;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&pool, false);

    // Slot 0: dictionary with duplicate entries ("shared" at code 1 and code 3, "" at code 0).
    let d0_src = VarBinViewArray::from_iter_str([
        "",
        "https://example.com/shared",
        "https://example.com/alpha",
        "https://example.com/shared",
    ])
    .into_array();
    let d0_cached = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str([
            "",
            "https://example.com/shared",
            "https://example.com/alpha",
            "https://example.com/shared",
        ]),
    ));
    let (slot0, d0_reg) = reg.register(&d0_src, &d0_cached).expect("register d0");

    // Slot 1: distinct dictionary containing the same semantic string at code 0 and a different string at code 1.
    let d1_src =
        VarBinViewArray::from_iter_str(["https://example.com/shared", "https://example.com/beta"])
            .into_array();
    let d1_cached = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(["https://example.com/shared", "https://example.com/beta"]),
    ));
    let (slot1, d1_reg) = reg.register(&d1_src, &d1_cached).expect("register d1");

    // Constant entries for "" and "https://example.com/shared".
    let (const_empty, const_empty_hash) = reg.register_constant(b"").expect("const empty");
    let (const_shared, const_shared_hash) = reg
        .register_constant(b"https://example.com/shared")
        .expect("const shared");
    // Re-registering identical constant deduplicates to the exact same handle.
    let (const_shared_dup, _) = reg
        .register_constant(b"https://example.com/shared")
        .expect("const shared dup");
    assert_eq!(const_shared, const_shared_dup);

    let h0 = reg
        .entry_hashes_for_decoded(slot0, &d0_reg)
        .expect("hashes slot0");
    let h1 = reg
        .entry_hashes_for_decoded(slot1, &d1_reg)
        .expect("hashes slot1");
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    assert_eq!(h0.as_slice()[0], const_empty_hash);
    assert_eq!(h0.as_slice()[1], h0.as_slice()[3]);
    assert_eq!(h0.as_slice()[1], h1.as_slice()[0]);
    assert_eq!(h0.as_slice()[1], const_shared_hash);
    assert_eq!(
        const_shared_hash,
        hasher.hash_bytes(b"https://example.com/shared")
    );

    let frozen = reg.freeze().expect("freeze");
    let mut arena = StrArena::new();

    // Build composite records (fixed_class=1 -> 8B fixed, 2 string cols -> 1B mask + 16B handles = 25B).
    let make_rec = |fixed: u64,
                    v0: bool,
                    s0: DictHandle,
                    v1: bool,
                    s1: DictHandle,
                    arena: &mut StrArena|
     -> GermanStr {
        let mut buf = [0u8; 25];
        buf[0..8].copy_from_slice(&fixed.to_le_bytes());
        let mask: u8 = u8::from(v0) | (u8::from(v1) << 1);
        buf[8] = mask;
        buf[9..17].copy_from_slice(&if v0 { s0 } else { DictHandle::ZERO }.to_le_bytes());
        buf[17..25].copy_from_slice(&if v1 { s1 } else { DictHandle::ZERO }.to_le_bytes());
        let p = (fixed ^ u64::from(mask)).to_le_bytes();
        GermanStr::from_composite_bytes_in_arena(&buf, 1, 2, [p[0], p[1], p[2], p[3]], arena)
    };

    // Equal semantic strings across different slots, duplicate codes, and constants.
    let k_slot0_c1 = make_rec(
        42,
        true,
        DictHandle::new(slot0, 1),
        true,
        DictHandle::new(slot0, 0),
        &mut arena,
    );
    let k_slot0_c3 = make_rec(
        42,
        true,
        DictHandle::new(slot0, 3),
        true,
        const_empty,
        &mut arena,
    );
    let k_slot1_const = make_rec(
        42,
        true,
        DictHandle::new(slot1, 0),
        true,
        const_empty,
        &mut arena,
    );
    let k_const_shared = make_rec(42, true, const_shared, true, const_empty, &mut arena);

    // Distinct string ("beta" vs "alpha") for forced hash collision test.
    let k_alpha = make_rec(
        42,
        true,
        DictHandle::new(slot0, 2),
        true,
        const_empty,
        &mut arena,
    );
    let k_beta = make_rec(
        42,
        true,
        DictHandle::new(slot1, 1),
        true,
        const_empty,
        &mut arena,
    );

    // NULL vs "" vs code 0 (all 4 combinations must be distinct).
    let k_null_empty = make_rec(42, false, DictHandle::ZERO, true, const_empty, &mut arena);
    let k_empty_null = make_rec(
        42,
        true,
        DictHandle::new(slot0, 0),
        false,
        DictHandle::ZERO,
        &mut arena,
    );
    let k_null_null = make_rec(
        42,
        false,
        DictHandle::ZERO,
        false,
        DictHandle::ZERO,
        &mut arena,
    );
    let k_empty_empty = make_rec(
        42,
        true,
        DictHandle::new(slot0, 0),
        true,
        const_empty,
        &mut arena,
    );

    let store = StrStore::single(frozen.as_slice(), arena.as_slice());

    // Direct DictHandle equality checks.
    assert!(store.eq_dict_handles(DictHandle::new(slot0, 1), DictHandle::new(slot0, 3)));
    assert!(store.eq_dict_handles(DictHandle::new(slot0, 1), DictHandle::new(slot1, 0)));
    assert!(store.eq_dict_handles(DictHandle::new(slot0, 1), const_shared));
    assert!(store.eq_dict_handles(DictHandle::new(slot0, 0), const_empty));
    assert!(!store.eq_dict_handles(DictHandle::new(slot0, 2), DictHandle::new(slot1, 1)));
    // Same-slot uniqueness fast-path only when proven unique.
    assert!(store.eq_dict_handles_unique(
        DictHandle::new(slot0, 1),
        DictHandle::new(slot0, 3),
        false
    ));
    assert!(!store.eq_dict_handles_unique(
        DictHandle::new(slot1, 0),
        DictHandle::new(slot1, 1),
        true
    ));

    // Composite equality across slots, duplicate codes, and constants.
    assert!(store.eq(k_slot0_c1, k_slot0_c3));
    assert!(store.eq(k_slot0_c1, k_slot1_const));
    assert!(store.eq(k_slot0_c1, k_const_shared));

    // Forced hash collision: identical 64-bit hash on HashedGermanStr must still reject unequal bytes.
    let forced_hash = 0xDEAD_BEEF_CAFE_BABEu64;
    let hk_alpha = HashedGermanStr::new(k_alpha, forced_hash);
    let hk_beta = HashedGermanStr::new(k_beta, forced_hash);
    assert!(!hk_alpha.eq_key(hk_beta, &store));
    assert!(
        HashedGermanStr::new(k_slot0_c1, forced_hash)
            .eq_key(HashedGermanStr::new(k_slot1_const, forced_hash), &store)
    );

    // NULL vs "" separation.
    let four = [k_null_empty, k_empty_null, k_null_null, k_empty_empty];
    for i in 0..four.len() {
        assert!(store.eq(four[i], four[i]));
        for j in (i + 1)..four.len() {
            assert!(!store.eq(four[i], four[j]), "pair ({i}, {j}) must differ");
        }
    }

    drop(h0);
    drop(h1);
    drop(frozen);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn dict_handle_uncached_hash_ownership_oom_and_cancellation() {
    use super::german_str::SharedBorrowedDictRegistry;
    use crate::storage::CachedDecodedVarBinView;
    use tokio_util::sync::CancellationToken;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

    // 1. Uncached dictionary charges both dict and hash buffer until SharedBorrowedDicts drops.
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let reg = SharedBorrowedDictRegistry::new(&pool, false);
    let rows: Vec<String> = (0..256)
        .map(|i| format!("https://uncached.example.org/entry/{i:04}/payload"))
        .collect();
    let src = VarBinViewArray::from_iter_str(rows.iter().map(String::as_str)).into_array();
    let cached = Arc::new(CachedDecodedVarBinView::new_uncached(
        VarBinViewArray::from_iter_str(rows.iter().map(String::as_str)),
    ));
    let (slot, registered) = reg.register(&src, &cached).expect("register uncached");
    let reserved_after_dict = pool.reserved();
    assert!(reserved_after_dict > 0, "uncached dict must be charged");

    let hashes = reg
        .entry_hashes_for_decoded(slot, &registered)
        .expect("compute uncached hashes");
    let reserved_after_hashes = pool.reserved();
    assert!(
        reserved_after_hashes >= reserved_after_dict + 256 * size_of::<u64>(),
        "uncached hash buffer must be charged on MemoryPool"
    );

    let frozen = reg.freeze().expect("freeze");
    assert_eq!(
        pool.reserved(),
        reserved_after_hashes,
        "hash buffer and dict must remain charged after freeze until last consumer drops"
    );
    drop(hashes);
    assert_eq!(pool.reserved(), reserved_after_hashes);
    drop(frozen);
    assert_eq!(pool.reserved(), 0, "all reservations must release on drop");

    // 2. Tight-pool OOM on register_constant releases all memory.
    let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16));
    let tiny_reg = SharedBorrowedDictRegistry::new(&tiny_pool, false);
    let err = tiny_reg
        .register_constant(b"this constant exceeds 16 bytes easily")
        .expect_err("tight pool must reject constant registration");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    drop(tiny_reg);
    assert_eq!(tiny_pool.reserved(), 0);

    // 3. Cancelled token aborts entry_hashes_for_decoded cleanly with zero leaked reservations.
    let cancel = CancellationToken::new();
    let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let cancel_reg =
        SharedBorrowedDictRegistry::new(&cancel_pool, false).with_cancellation(cancel.clone());
    let (c_slot, c_reg) = cancel_reg
        .register(&src, &cached)
        .expect("register before cancel");
    cancel.cancel();
    let cancel_err = cancel_reg.entry_hashes_for_decoded(c_slot, &c_reg);
    assert!(
        cancel_err.is_err(),
        "cancelled token must abort hash computation"
    );
    drop(cancel_reg);
    assert_eq!(cancel_pool.reserved(), 0);
}

#[tokio::test]
async fn composite_dict_q39_case_null_predicates_offset_ties_and_mixed_encodings() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("trafic_source_id", DataType::Int16, true),
        Field::new("search_engine_id", DataType::Int16, true),
        Field::new("adv_engine_id", DataType::Int16, true),
        Field::new("referer", DataType::Utf8, true),
        Field::new("url", DataType::Utf8, true),
    ]));

    // File 1: low-cardinality dict-friendly strings with NULLs, empty strings, and NULL predicates.
    let batch1 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int16Array::from(vec![
                Some(1),
                Some(1),
                Some(1),
                Some(1),
                Some(2),
                Some(2),
                Some(2),
                Some(3),
                Some(3),
                None,
                None,
                Some(1),
            ])),
            Arc::new(Int16Array::from(vec![
                Some(0),
                Some(0),
                None, // NULL predicate -> must take ELSE ''
                Some(5),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
            ])),
            Arc::new(Int16Array::from(vec![
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                None, // NULL predicate -> must take ELSE ''
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
            ])),
            Arc::new(StringArray::from(vec![
                Some("https://ref.example.com/a/very/long/path"),
                Some(""),
                Some("https://ignored-because-null-pred.example.com/x"),
                Some("https://ignored-because-false-pred.example.com/y"),
                None,
                Some("https://ignored-because-null-adv.example.com/z"),
                Some("https://ref.example.com/a/very/long/path"),
                Some("https://ref.example.com/b/tie"),
                Some("https://ref.example.com/c/tie"),
                Some(""),
                None,
                Some("https://ref.example.com/a/very/long/path"),
            ])),
            Arc::new(StringArray::from(vec![
                Some("https://dst.example.com/page/one/long"),
                Some("https://dst.example.com/page/one/long"),
                Some("https://dst.example.com/page/one/long"),
                Some("https://dst.example.com/page/one/long"),
                Some(""),
                Some(""),
                None,
                Some("https://dst.example.com/tie/1"),
                Some("https://dst.example.com/tie/2"),
                Some(""),
                None,
                Some("https://dst.example.com/page/one/long"),
            ])),
        ],
    )
    .expect("batch1");

    // File 2: high-cardinality mixed-encoding file containing overlapping strings from File 1
    // plus unique strings so Vortex selects different encodings/dictionaries across files.
    let mut ts2 = Vec::new();
    let mut se2 = Vec::new();
    let mut ae2 = Vec::new();
    let mut ref2: Vec<Option<String>> = Vec::new();
    let mut url2: Vec<Option<String>> = Vec::new();
    for i in 0..48i16 {
        ts2.push(Some(if i % 4 == 0 { 1 } else { i % 7 }));
        se2.push(Some(i16::from(i % 3 != 0)));
        ae2.push(Some(0));
        if i % 4 == 0 {
            ref2.push(Some("https://ref.example.com/a/very/long/path".to_owned()));
            url2.push(Some("https://dst.example.com/page/one/long".to_owned()));
        } else {
            ref2.push(Some(format!(
                "https://unique-ref-{i:03}.example.net/segment/{i}"
            )));
            url2.push(Some(format!(
                "https://unique-dst-{i:03}.example.net/target/{i}"
            )));
        }
    }
    let batch2 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int16Array::from(ts2)),
            Arc::new(Int16Array::from(se2)),
            Arc::new(Int16Array::from(ae2)),
            Arc::new(StringArray::from(ref2)),
            Arc::new(StringArray::from(url2)),
        ],
    )
    .expect("batch2");

    let ctx = setup_vortex_table(&[batch1, batch2], 2, None).await;

    // 1. Q39-shaped query with CASE WHEN (... AND ...) THEN referer ELSE '' END,
    //    multi-string + fixed composite keys, ORDER BY aggregate DESC + tie-breakers, LIMIT + OFFSET.
    let q39_sql = "SELECT trafic_source_id, search_engine_id, adv_engine_id, \
                   CASE WHEN (search_engine_id = 0 AND adv_engine_id = 0) THEN referer ELSE '' END AS src, \
                   url AS dst, COUNT(*) AS page_views \
                   FROM t \
                   GROUP BY trafic_source_id, search_engine_id, adv_engine_id, src, dst \
                   ORDER BY page_views DESC, trafic_source_id, src, dst \
                   LIMIT 5 OFFSET 2";
    let baseline = ctx
        .sql(q39_sql)
        .await
        .unwrap()
        .create_physical_plan()
        .await
        .unwrap();
    let fused = fuse_vortex_plans(
        ctx.sql(q39_sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap(),
    );
    let explain = displayable(fused.as_ref()).indent(true).to_string();
    assert!(
        explain.contains("layout=RowBytes(CompositeDict)"),
        "expected CompositeDict layout in EXPLAIN:\n{explain}"
    );
    assert_eq!(
        batches_to_sorted_lines(&collect(baseline, ctx.task_ctx()).await.unwrap()),
        batches_to_sorted_lines(&collect(fused, ctx.task_ctx()).await.unwrap()),
    );

    // 2. Q39-shaped query sorting purely by aggregate DESC (triggers Top-K pushdown + delayed string decode).
    let q39_topk_sql = "SELECT trafic_source_id, search_engine_id, adv_engine_id, \
                        CASE WHEN (search_engine_id = 0 AND adv_engine_id = 0) THEN referer ELSE '' END AS src, \
                        url AS dst, COUNT(*) AS page_views \
                        FROM t \
                        GROUP BY trafic_source_id, search_engine_id, adv_engine_id, src, dst \
                        ORDER BY page_views DESC \
                        LIMIT 3";
    let baseline_tk = ctx
        .sql(q39_topk_sql)
        .await
        .unwrap()
        .create_physical_plan()
        .await
        .unwrap();
    let fused_tk = fuse_vortex_plans(
        ctx.sql(q39_topk_sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap(),
    );
    let explain_tk = displayable(fused_tk.as_ref()).indent(true).to_string();
    assert!(
        explain_tk.contains("layout=RowBytes(CompositeDict)") && explain_tk.contains("top_k="),
        "expected CompositeDict + top_k pushdown:\n{explain_tk}"
    );
    let base_rows = collect(baseline_tk, ctx.task_ctx()).await.unwrap();
    let fused_rows = collect(fused_tk, ctx.task_ctx()).await.unwrap();
    assert_eq!(
        base_rows.iter().map(RecordBatch::num_rows).sum::<usize>(),
        fused_rows.iter().map(RecordBatch::num_rows).sum::<usize>()
    );

    // 3. Full unfiltered GROUP BY parity including CASE ... ELSE NULL and NULL vs "" separation.
    assert_sql_parity(
        &ctx,
        "SELECT trafic_source_id, \
         CASE WHEN (search_engine_id = 0 AND adv_engine_id = 0) THEN referer ELSE '' END AS src, \
         url AS dst, COUNT(*) AS c \
         FROM t \
         GROUP BY trafic_source_id, src, dst",
        "layout=RowBytes(CompositeDict)",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT trafic_source_id, \
         CASE WHEN (search_engine_id = 0 AND adv_engine_id = 0) THEN referer ELSE NULL END AS src, \
         url AS dst, COUNT(*) AS c \
         FROM t \
         GROUP BY trafic_source_id, src, dst",
        "layout=RowBytes(CompositeDict)",
    )
    .await;
}

#[tokio::test]
async fn composite_dict_tight_pool_oom_releases_all_memory() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("k1", DataType::Int32, false),
        Field::new("s1", DataType::Utf8, true),
        Field::new("s2", DataType::Utf8, true),
    ]));
    let n = 2048i32;
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from_iter_values(0..n)),
            Arc::new(StringArray::from_iter_values((0..n).map(|i| {
                format!("https://s1.example.com/item/{i:05}/extra-payload-bytes")
            }))),
            Arc::new(StringArray::from_iter_values((0..n).map(|i| {
                format!("https://s2.example.com/dest/{i:05}/extra-payload-bytes")
            }))),
        ],
    )
    .expect("batch");

    let ctx = setup_vortex_table(&[batch], 2, Some(8 * 1024)).await;
    let pool = Arc::clone(&ctx.runtime_env().memory_pool);
    let sql = "SELECT k1, s1, s2, COUNT(*) FROM t GROUP BY k1, s1, s2";
    let plan = fuse_vortex_plans(
        ctx.sql(sql)
            .await
            .unwrap()
            .create_physical_plan()
            .await
            .unwrap(),
    );
    let res = collect(plan, ctx.task_ctx()).await;
    assert!(
        matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
        "tight 8 KiB pool must fail cleanly with ResourcesExhausted, got: {res:?}"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "tight-pool OOM must release all memory reservations"
    );
}

#[tokio::test]
async fn shared_length_and_emptiness_eval_q27_parity_and_cache_reuse() {
    use super::dict_eval::{
        ComputedColSpec, DictEvalCache, DictEvalCtx, SharedDictEvalRegistry,
        materialize_computed_cols,
    };
    use super::vector::{DecodedSegment, DictCodes, VortexColumn};
    use arrow::array::{Array as _, BooleanArray};
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
    use datafusion::scalar::ScalarValue;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;
    use vortex::mask::Mask;

    // 1. Unit-level verification that octet_length(url) and url <> '' share one
    //    CachedDictByteLengths entry over an OnPair dictionary with zero leaks.
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let dict_vals = VarBinViewArray::from_iter_nullable_str([
        Some(""),
        Some("https://alpha.example.com/long/path/001"),
        None,
        Some("https://beta.example.com/long/path/002"),
    ])
    .into_array();
    let onpair_vals =
        vortex_onpair::onpair_compress(&dict_vals, vortex_onpair::Config::default(), &mut vx_ctx)
            .expect("onpair compress");

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
    let shared_eval = SharedDictEvalRegistry::new(&pool);
    let mut cache = DictEvalCache::default();

    let input_schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let df_ctx = SessionContext::new();
    let octet_fn = df_ctx.state().scalar_functions()["octet_length"].clone();
    let octet_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "octet_length",
        octet_fn,
        vec![Arc::new(Column::new("url", 0))],
        Arc::new(Field::new("l", DataType::Int32, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let non_empty_expr: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::new(Column::new("url", 0)),
        Operator::NotEq,
        Arc::new(Literal::new(ScalarValue::Utf8(Some(String::new())))),
    ));
    let specs = vec![
        ComputedColSpec::new(
            octet_expr,
            vec![0],
            Arc::clone(&input_schema),
            Arc::new(Field::new("l", DataType::Int32, true)),
        ),
        ComputedColSpec::new(
            non_empty_expr,
            vec![0],
            Arc::clone(&input_schema),
            Arc::new(Field::new("ne", DataType::Boolean, true)),
        ),
    ];

    let codes = PrimitiveArray::new(
        Buffer::from(vec![0u32, 1, 2, 3, 0, 1]),
        Validity::NonNullable,
    );
    let mut seg = DecodedSegment {
        columns: vec![VortexColumn::Dict {
            codes: DictCodes::Primitive(codes),
            codes_validity: Mask::new_true(6),
            values: onpair_vals,
            compacted: None,
            offset: 0,
            len: 6,
        }],
        len: 6,
    };
    let mut eval_ctx = DictEvalCtx {
        cache: &mut cache,
        shared_eval: &shared_eval,
        shared_dicts: None,
        session: &session,
        ctx: &mut vx_ctx,
    };
    materialize_computed_cols(&mut seg, &specs, &mut eval_ctx).expect("materialize");

    assert_eq!(
        shared_eval.byte_length_cache_count(),
        1,
        "octet_length and <> '' must share one native byte-length cache entry"
    );
    let VortexColumn::ArrowFallback { array, .. } = &seg.columns[2] else {
        panic!("expected Boolean ArrowFallback for IsNonEmpty");
    };
    let bools = array
        .as_any()
        .downcast_ref::<BooleanArray>()
        .expect("BooleanArray");
    assert_eq!(
        (0..6)
            .map(|i| (!bools.is_null(i)).then(|| bools.value(i)))
            .collect::<Vec<_>>(),
        vec![
            Some(false),
            Some(true),
            None,
            Some(true),
            Some(false),
            Some(true),
        ]
    );
    drop(seg);
    cache.clear();
    drop(shared_eval);
    assert_eq!(pool.reserved(), 0);

    // 2. End-to-end Q27-shaped SQL parity (DenseU32 + AVG(octet_length(url)) + WHERE url <> '' + HAVING).
    let q27_schema = Arc::new(Schema::new(vec![
        Field::new("counter_id", DataType::Int32, false),
        Field::new("url", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&q27_schema),
        vec![
            Arc::new(Int32Array::from(vec![
                10, 10, 10, 10, 20, 20, 20, 30, 30, 10, 20, 30,
            ])),
            Arc::new(StringArray::from(vec![
                Some("https://a.example.com/1"),
                Some(""),
                Some("https://a.example.com/22"),
                None,
                Some("https://b.example.com/longer/path"),
                Some("https://b.example.com/short"),
                Some(""),
                Some("https://c.example.com/x"),
                Some(""),
                Some("https://a.example.com/333"),
                Some("https://b.example.com/mid/path"),
                None,
            ])),
        ],
    )
    .expect("q27 batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;
    assert_sql_parity(
        &ctx,
        "SELECT counter_id, AVG(octet_length(url)) AS l, COUNT(*) AS c \
         FROM t \
         WHERE url <> '' \
         GROUP BY counter_id \
         HAVING COUNT(*) >= 2 \
         ORDER BY l DESC \
         LIMIT 10",
        "layout=FixedU32",
    )
    .await;
}

/// Verifies numeric-key `VortexAggregateExec` folds `AVG(LENGTH(url))` and
/// `SUM(OCTET_LENGTH(url))` with `WHERE url <> ''` directly over multi-file
/// dictionary-encoded UTF-8 columns containing ASCII, multi-byte UTF-8, empty
/// strings, and `NULL`s, asserting `VortexAggregateExec` selection, exact
/// DataFusion SQL parity, `full_string_fallback_rows == 0`, and
/// `pool.reserved() == 0`.
#[tokio::test]
async fn numeric_group_by_dict_length_agg_skips_string_materialization() {
    use datafusion::physical_plan::metrics::MetricValue;

    /// Recursively locates the first [`VortexAggregateExec`] node in `plan`.
    fn find_vortex_agg(plan: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
        if plan.name() == "VortexAggregateExec" {
            return Some(Arc::clone(plan));
        }
        for child in plan.children() {
            if let Some(found) = find_vortex_agg(child) {
                return Some(found);
            }
        }
        None
    }

    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int32, false),
        Field::new("url", DataType::Utf8, true),
    ]));

    // Repeated dictionary-friendly URLs spanning ASCII, 2/3/4-byte UTF-8,
    // empty strings, and NULLs across 3 Vortex files.
    let url_pool: [Option<&str>; 8] = [
        Some("https://example.org/ascii/path"),
        Some("https://example.org/café/über"),
        Some("https://example.org/日本語/パス"),
        Some("https://example.org/rocket/🚀/launch"),
        Some(""),
        None,
        Some("https://short.io/a"),
        Some("https://example.org/longer/ascii/segment/index.html"),
    ];

    let mut batches = Vec::with_capacity(3);
    for file_idx in 0..3_i32 {
        let mut user_ids = Vec::with_capacity(256);
        let mut urls = Vec::with_capacity(256);
        for row in 0..256_i32 {
            // Mix dense user_ids (1..=8) and wide user_ids to exercise numeric-key paths.
            let uid = match row % 6 {
                0 => 100 + file_idx,
                1 => 200,
                2 => 300,
                3 => 400 + (row % 3),
                4 => 500,
                _ => 1_000_000 + (row % 4),
            };
            let url_idx = usize::try_from(row + file_idx * 3).expect("non-negative index");
            let url = url_pool[url_idx % url_pool.len()];
            user_ids.push(uid);
            urls.push(url);
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from(user_ids)),
                Arc::new(StringArray::from(urls)),
            ],
        )
        .expect("q27-shaped batch");
        batches.push(batch);
    }

    let ctx = setup_vortex_table(&batches, 2, Some(64 * 1024 * 1024)).await;
    let queries = [
        "SELECT user_id, AVG(LENGTH(url)) AS avg_len, COUNT(*) AS c \
         FROM t \
         WHERE url <> '' \
         GROUP BY user_id \
         HAVING COUNT(*) >= 2 \
         ORDER BY avg_len DESC, user_id ASC \
         LIMIT 10",
        "SELECT user_id, SUM(OCTET_LENGTH(url)) AS sum_bytes, AVG(CHARACTER_LENGTH(url)) AS avg_chars, COUNT(*) AS c \
         FROM t \
         WHERE url <> '' \
         GROUP BY user_id \
         HAVING COUNT(*) >= 2 \
         ORDER BY sum_bytes DESC, user_id ASC \
         LIMIT 10",
        "SELECT user_id, AVG(LENGTH(CAST(url AS VARCHAR))) AS avg_len, COUNT(*) AS c \
         FROM t \
         WHERE url <> '' \
         GROUP BY user_id \
         ORDER BY avg_len DESC, user_id ASC \
         LIMIT 10",
    ];

    for sql in queries {
        let base_plan = ctx
            .sql(sql)
            .await
            .expect("parse base sql")
            .create_physical_plan()
            .await
            .expect("create base plan");
        let fused_plan = fuse_vortex_plans(
            ctx.sql(sql)
                .await
                .expect("parse fused sql")
                .create_physical_plan()
                .await
                .expect("create fused plan"),
        );
        let explain = displayable(fused_plan.as_ref()).indent(true).to_string();
        let vortex_agg = find_vortex_agg(&fused_plan)
            .unwrap_or_else(|| panic!("expected VortexAggregateExec for `{sql}`:\n{explain}"));
        assert!(
            explain.contains("layout=FixedU32"),
            "expected FixedU32 layout for `{sql}`:\n{explain}"
        );

        let baseline = collect(base_plan, ctx.task_ctx())
            .await
            .expect("baseline exec");
        let fused = collect(Arc::clone(&fused_plan), ctx.task_ctx())
            .await
            .expect("fused exec");
        assert_eq!(
            batches_to_sorted_lines(&baseline),
            batches_to_sorted_lines(&fused),
            "SQL parity mismatch for `{sql}`\nplan:\n{explain}"
        );

        let metrics = vortex_agg
            .metrics()
            .expect("VortexAggregateExec must emit metrics");
        let fallback_rows: usize = metrics
            .iter()
            .filter_map(|m| match m.value() {
                MetricValue::Count { name, count }
                    if name == crate::oracle::profile::FULL_STRING_FALLBACK_ROWS_METRIC =>
                {
                    Some(count.value())
                }
                _ => None,
            })
            .sum();
        assert_eq!(
            fallback_rows, 0,
            "full_string_fallback_rows must be 0 for `{sql}`"
        );
        drop(vortex_agg);
        drop(fused_plan);
        drop(fused);
        drop(baseline);
        assert_eq!(
            ctx.runtime_env().memory_pool.reserved(),
            0,
            "memory pool must drain to 0 after `{sql}`"
        );
    }
}

/// Verifies `detect_native_kernel` validates concrete built-in DataFusion
/// `CharacterLengthFunc` / `OctetLengthFunc` identity (rejecting same-named
/// custom UDFs) and peels only guaranteed-lossless casts.
#[test]
fn detect_native_kernel_checks_builtin_udf_identity_and_lossless_casts() {
    use datafusion::common::ScalarValue;
    use datafusion::error::Result as DataFusionResult;
    use datafusion::logical_expr::{
        ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
    };
    use datafusion::physical_expr::expressions::{CastExpr, Column};
    use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};

    use super::dict_eval::{NativeKernel, detect_native_kernel, single_col_schema};

    /// Minimal custom scalar UDF stub used to verify that `detect_native_kernel`
    /// declines same-named user UDFs rather than matching by string name.
    #[derive(Debug, PartialEq, Eq, Hash)]
    struct FakeLengthUdf {
        /// Registered SQL function name.
        name: String,
        /// Function signature accepting one arbitrary argument.
        sig: Signature,
    }

    impl ScalarUDFImpl for FakeLengthUdf {
        /// Returns the custom SQL name.
        fn name(&self) -> &str {
            &self.name
        }
        /// Returns the single-argument signature.
        fn signature(&self) -> &Signature {
            &self.sig
        }
        /// Returns `Int32` for any input type.
        fn return_type(&self, _: &[DataType]) -> DataFusionResult<DataType> {
            Ok(DataType::Int32)
        }
        /// Returns a constant `0_i32` scalar.
        fn invoke_with_args(&self, _: ScalarFunctionArgs) -> DataFusionResult<ColumnarValue> {
            Ok(ColumnarValue::Scalar(ScalarValue::Int32(Some(0))))
        }
    }

    let utf8_schema = single_col_schema(&Field::new("url", DataType::Utf8, true));
    let large_schema = single_col_schema(&Field::new("url", DataType::LargeUtf8, true));
    let col0: Arc<dyn PhysicalExpr> = Arc::new(Column::new("url", 0));

    // 1. Custom UDFs named `character_length` or `octet_length` MUST be declined.
    for fake_name in ["character_length", "octet_length"] {
        let fake_udf = Arc::new(ScalarUDF::from(FakeLengthUdf {
            name: fake_name.to_owned(),
            sig: Signature::any(1, Volatility::Immutable),
        }));
        let expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            fake_name,
            fake_udf,
            vec![Arc::clone(&col0)],
            Arc::new(Field::new("out", DataType::Int32, true)),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ));
        assert_eq!(
            detect_native_kernel(&expr, &utf8_schema),
            None,
            "custom UDF `{fake_name}` must not match native length kernel"
        );
    }

    // 2. Built-in CharacterLengthFunc with lossless Utf8 -> LargeUtf8 and Int32 -> Float64 is accepted.
    let char_udf = datafusion::functions::unicode::character_length();
    let lossless_str: Arc<dyn PhysicalExpr> =
        Arc::new(CastExpr::new(Arc::clone(&col0), DataType::LargeUtf8, None));
    let char_call: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "character_length",
        Arc::clone(&char_udf),
        vec![lossless_str],
        Arc::new(Field::new("out", DataType::Int64, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let widened: Arc<dyn PhysicalExpr> =
        Arc::new(CastExpr::new(char_call, DataType::Float64, None));
    assert_eq!(
        detect_native_kernel(&widened, &utf8_schema),
        Some(NativeKernel::CharLength)
    );

    // 3. Narrowing LargeUtf8 -> Utf8 MUST be declined.
    let narrowing_str: Arc<dyn PhysicalExpr> =
        Arc::new(CastExpr::new(Arc::clone(&col0), DataType::Utf8, None));
    let narrow_call: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "character_length",
        char_udf,
        vec![narrowing_str],
        Arc::new(Field::new("out", DataType::Int32, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    assert_eq!(detect_native_kernel(&narrow_call, &large_schema), None);

    // 4. Built-in OctetLengthFunc with lossless widening is accepted; narrowing Int64 -> Int32 declined.
    let octet_udf = datafusion::functions::string::octet_length();
    let octet_call: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "octet_length",
        octet_udf,
        vec![Arc::clone(&col0)],
        Arc::new(Field::new("out", DataType::Int64, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let narrowed_num: Arc<dyn PhysicalExpr> =
        Arc::new(CastExpr::new(octet_call, DataType::Int32, None));
    assert_eq!(detect_native_kernel(&narrowed_num, &large_schema), None);

    // 5. Outer cast peeling on `Int32` `bit_length(Utf8)` MUST be declined so
    //    `i32` wrapping semantics (`len * 8`) are never bypassed.
    let bit_udf = datafusion::functions::string::bit_length();
    let bit_call_i32: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "bit_length",
        Arc::clone(&bit_udf),
        vec![Arc::clone(&col0)],
        Arc::new(Field::new("out", DataType::Int32, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let widened_bit_i32: Arc<dyn PhysicalExpr> =
        Arc::new(CastExpr::new(bit_call_i32, DataType::Int64, None));
    assert_eq!(detect_native_kernel(&widened_bit_i32, &utf8_schema), None);

    let bit_call_i64: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
        "bit_length",
        bit_udf,
        vec![Arc::clone(&col0)],
        Arc::new(Field::new("out", DataType::Int64, true)),
        Arc::new(datafusion::config::ConfigOptions::default()),
    ));
    let widened_bit_i64: Arc<dyn PhysicalExpr> =
        Arc::new(CastExpr::new(bit_call_i64, DataType::Float64, None));
    assert_eq!(
        detect_native_kernel(&widened_bit_i64, &large_schema),
        Some(NativeKernel::BitLength)
    );
}

/// Verifies `PartitionScatter<(u128, HashedGermanStr)>` recycles large
/// (`>= 4 KiB`) key buffers through `oracle_region_depot()` on drop/checkout.
#[test]
fn composite_scatter_buffers_recycle_through_region_depot() {
    use super::german_str::HashedGermanStr;
    use super::partitions::PartitionScatter;
    use crate::oracle::hash_partition::PartitionPlan;

    let depot = crate::oracle::memory::oracle_region_depot();
    let spec = ScatterSpec::build(&[]);
    let template = PartitionScatter::<(u128, HashedGermanStr)>::new(&spec);
    let block_cap =
        PartitionPlan::default_plan().block_records(
            PartitionScatter::<(u128, HashedGermanStr)>::row_width_bytes(&template, false),
        );

    let first = PartitionScatter::with_capacity_like(&template, block_cap, false);
    assert!(first.keys.capacity() >= block_cap);
    drop(first);

    let takes_before = depot.takes();
    let second = PartitionScatter::with_capacity_like(&template, block_cap, false);
    assert!(
        depot.takes() > takes_before,
        "expected second composite PartitionScatter checkout to hit oracle_region_depot"
    );
    drop(second);
}

/// Verifies runtime partition fanout above `64` (including `128`, `512`, and
/// the `2,048`-partition format ceiling) through `WorkerKeyState` SWWC scatter,
/// wide-bank payload column scatter, `assemble_ingest_partitions`, and
/// `aggregate_output_partition` with exact row/sum conservation and zero
/// residual memory reservations.
///
/// # Panics
///
/// Panics if setup fails or the result or memory contract is violated.
#[test]
fn runtime_partition_fanout_up_to_2048_conserves_counts_and_sums() {
    use super::agg_state::{AggKind, AggregateOutputMode, ScatterSpec};
    use super::german_str::SharedBorrowedDictRegistry;
    use super::ingest::{SegmentScratchBufs, WorkerKeyState, WorkerState};
    use super::key_layout::{FixedKeySchema, KeyLayout};
    use super::vector::{DecodedSegment, DictValuesCache, VortexColumn, WorkerScratch};
    use crate::oracle::hash_partition::{PARTITION_MAX_BITS, PartitionPlan};
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::array::arrays::PrimitiveArray;
    use vortex::mask::Mask;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let aggs = vec![
        AggKind::CountStar,
        AggKind::Sum {
            proj_col: 1,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: false,
        },
    ];
    let scatter_spec = ScatterSpec::build(&aggs);
    let fixed_schema =
        FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false).expect("FixedU64");
    let layout = KeyLayout::FixedU64(fixed_schema);
    let out_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("c", DataType::Int64, false),
        Field::new("s", DataType::Int64, true),
    ]));

    let n = 4_096usize;
    let keys_i64: Vec<i64> = (0..n)
        .map(|i| i64::try_from(i % 1_024).expect("fits"))
        .collect();
    let vals_i64: Vec<i64> = (0..n)
        .map(|i| i64::try_from((i % 97) + 1).expect("fits"))
        .collect();
    let mut expected: std::collections::HashMap<i64, (i64, i64)> = std::collections::HashMap::new();
    for (&k, &v) in keys_i64.iter().zip(vals_i64.iter()) {
        let entry = expected.entry(k).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += v;
    }

    let key_prim = PrimitiveArray::from_iter(keys_i64.clone());
    let val_prim = PrimitiveArray::from_iter(vals_i64.clone());
    let seg = DecodedSegment {
        len: n,
        columns: vec![
            VortexColumn::Primitive {
                array: key_prim,
                validity: Mask::new_true(n),
                offset: 0,
                len: n,
            },
            VortexColumn::Primitive {
                array: val_prim,
                validity: Mask::new_true(n),
                offset: 0,
                len: n,
            },
        ],
    };

    for bits in [7u8, 9u8, PARTITION_MAX_BITS] {
        let plan = PartitionPlan::with_bits(bits);
        assert_eq!(plan.num_partitions(), 1usize << bits);

        // Force immediate scatter mode (l2_max_entries = 0) so every row flows
        // through runtime-partitioned wide-bank scatter (up to 2,048 parts).
        let mut ws = WorkerState::FixedU64 {
            schema: match &layout {
                KeyLayout::FixedU64(s) => s.clone(),
                _ => unreachable!(),
            },
            state: WorkerKeyState::new_with_plan(&aggs, &scatter_spec, Some(&pool), plan)
                .expect("test directories fit")
                .with_l2_max_entries(0),
        };
        let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
        let mut local_dicts = Vec::new();
        let mut arena = super::german_str::StrArena::new();
        let hasher = LocalByteHasher::with_seed(super::german_str::BYTE_HASHER_SEED);
        let mut dict_cache = DictValuesCache::default();
        let mut ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
        let mut bufs = SegmentScratchBufs::default();
        {
            let mut scratch = WorkerScratch {
                shared_dicts: &shared_dicts,
                local_dicts: &mut local_dicts,
                arena: &mut arena,
                hasher: &hasher,
                dict_cache: &mut dict_cache,
                shared_eval: None,
                ctx: &mut ctx,
            };
            ws.ingest_segment(&seg, &aggs, &scatter_spec, &mut scratch, &mut bufs)
                .expect("wide-fanout ingest");
        }
        drop(bufs);
        let p1_wide = super::memory::IngestReservationPool::default();
        ws.take_scatter_reservations(&p1_wide)
            .expect("scatter slots");
        let frozen_dicts = shared_dicts.freeze().expect("freeze");
        let arenas = vec![arena.into_vec()];
        let store = super::german_str::StrStore::new(frozen_dicts.as_slice(), &arenas);
        let mut data = super::assemble_ingest_partitions(
            vec![ws],
            &layout,
            &aggs,
            &store,
            plan.num_partitions(),
            &pool,
            &p1_wide,
        )
        .expect("assemble");
        let num_out = 4usize;
        let ingest = Arc::new(super::partitions::IngestOutput {
            merge_grant: super::merge::MergeAdmission::acquire(
                &mut data, &aggs, None, &pool, num_out,
            )
            .expect("admit merge"),
            borrowed_dicts: frozen_dicts,
            worker_arenas: arenas,
            partition_plan: plan,
            data,
            total_rows: n as u64,
            ingest_reservations: p1_wide,
        });

        let mut actual: std::collections::HashMap<i64, (i64, i64)> =
            std::collections::HashMap::new();
        for out_part in 0..num_out {
            let batches = super::merge::aggregate_output_partition(super::merge::MergeRunRequest {
                out_part,
                num_out_parts: num_out,
                ingest: &ingest,
                aggs: &aggs,
                scatter_spec: &scatter_spec,
                mode: AggregateOutputMode::Final,
                having: &[],
                top_k: None,
                output_schema: &out_schema,
                memory_pool: &pool,
            })
            .expect("wide-fanout merge");
            for rb in batches {
                let ks = rb
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("k");
                let cs = rb
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("c");
                let ss = rb
                    .column(2)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("s");
                for r in 0..rb.num_rows() {
                    let prev = actual.insert(ks.value(r), (cs.value(r), ss.value(r)));
                    assert!(prev.is_none(), "duplicate key at bits={bits}");
                }
            }
        }
        assert_eq!(actual, expected, "exact parity failed at bits={bits}");
        drop(ingest);
        assert_eq!(pool.reserved(), 0, "residual pool bytes at bits={bits}");
    }
}
