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
use super::ingest::{SegmentScratchBufs, WorkerState};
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
    assert_sql_parity(&ctx, q28_sql, "layout=GermanStr").await;
    // Exercise the dictionary evaluator directly even when another operator owns the SQL plan.
    let fused = super::planner::fuse_vortex_plans(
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
    store_e.resolve_resident_bytes(gstr_dec, |opt| {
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
            store_v.resolve_resident_bytes(gs, |opt| {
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

#[tokio::test]
async fn vortex_aggregate_exec_abort_preserves_originating_error_for_unstarted_siblings() {
    use std::sync::Mutex;

    use datafusion::execution::memory_pool::MemoryConsumer;
    use futures_util::TryStreamExt as _;

    use super::agg_state::AggregateOutputMode;
    use super::key_layout::FixedKeySchema;
    use super::merge::MergeAdmission;
    use super::partitions::{FlushedPart, IngestOutput};
    use super::top_k::{TopKSortCol, TopKSpec};
    use super::{IngestError, VortexAggregateSpec};
    use crate::oracle::hash_partition::PartitionPlan;
    use crate::oracle::memory::{IngestReservationPool, TrackedReservation};

    const NUM_OUT: usize = 4;
    const POOL_LIMIT: usize = 8 << 20;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(POOL_LIMIT));
    let aggs = vec![AggKind::CountStar];
    let scatter_spec = ScatterSpec::build(&aggs);
    let fixed_schema = FixedKeySchema::try_new(&[(0, DataType::Int64, false)], 64, false)
        .expect("fixed u64 key schema");
    let layout = KeyLayout::FixedU64(fixed_schema.clone());
    let output_schema = Arc::new(Schema::new(vec![
        Field::new("k", DataType::Int64, false),
        Field::new("n", DataType::Int64, false),
    ]));
    let plan = PartitionPlan::with_bits(2);
    let ingest_reservations = IngestReservationPool::with_capacity(&pool, 4).expect("pool");
    let frozen_dicts = SharedBorrowedDictRegistry::new(&pool, false)
        .freeze()
        .expect("freeze dicts");
    let empty_arena = StrArena::new();
    let store = StrStore::single(&[], empty_arena.as_slice());

    let mut state =
        super::ingest::WorkerKeyState::new_with_plan(&aggs, &scatter_spec, Some(&pool), plan)
            .expect("worker");
    let mut slot = AccSlot::init(&AggKind::CountStar);
    slot.add_count(5);
    state.push_flushed_parts(vec![
        FlushedPart {
            keys: vec![42],
            accs: vec![slot],
            depot: None,
        },
        FlushedPart {
            keys: vec![43],
            accs: vec![slot],
            depot: None,
        },
    ]);
    let mut charge = TrackedReservation::new("worker payload", &pool);
    charge
        .sync_exact(state.allocated_bytes() - state.scatter_preadmit_bytes())
        .expect("payload");
    ingest_reservations
        .push_reservation(charge)
        .expect("worker slot");
    let worker = WorkerState::FixedU64 {
        schema: fixed_schema.clone(),
        state,
    };
    let mut data = super::assemble_ingest_partitions(
        vec![worker],
        &layout,
        &aggs,
        &store,
        plan.num_partitions(),
        &pool,
        &ingest_reservations,
    )
    .expect("assemble ingest partitions");

    let top_k = TopKSpec {
        limit: 1_000_000,
        sort_cols: Arc::from([TopKSortCol {
            output_col: 1,
            descending: true,
            nulls_first: false,
        }]),
    };
    let merge_grant =
        MergeAdmission::acquire(&mut data, &aggs, Some(&top_k), &pool, NUM_OUT).expect("grant");
    assert!(pool.reserved() > 0, "phase grant and ingest must be live");

    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("runtime");
    let context = SessionContext::new_with_config_rt(SessionConfig::new(), runtime).task_ctx();
    let source = Arc::new(VortexSource::new(
        datafusion_datasource::TableSchema::from(Arc::new(Schema::new(vec![Field::new(
            "k",
            DataType::Int64,
            false,
        )]))),
        vortex::session::VortexSession::empty(),
    ));
    let exec = Arc::new(VortexAggregateExec::from_spec(VortexAggregateSpec {
        file_scan_config: FileScanConfigBuilder::new(
            ObjectStoreUrl::local_filesystem(),
            source.clone(),
        )
        .build(),
        vortex_source: source.clone(),
        needed_scan_cols: vec![0],
        computed_cols: Vec::new(),
        layout: KeyLayout::FixedU64(fixed_schema.clone()),
        aggs: aggs.clone(),
        scatter_spec: scatter_spec.clone(),
        output_mode: AggregateOutputMode::Final,
        having: Vec::new(),
        top_k: Some(top_k),
        unordered_limit: None,
        output_partitions: NUM_OUT,
        output_schema: Arc::clone(&output_schema),
    }));
    let retained_ingest = Arc::new(IngestOutput {
        borrowed_dicts: frozen_dicts,
        worker_arenas: Vec::new(),
        partition_plan: plan,
        data,
        total_rows: 2,
        ingest_reservations,
        merge_grant,
    });
    assert!(exec.ingest.set(Mutex::new(Ok(retained_ingest))).is_ok());

    let mut streams: Vec<_> = (0..NUM_OUT)
        .map(|part| exec.execute(part, Arc::clone(&context)).expect("execute"))
        .collect();

    // Exhaust the remaining pool so partition 0 fails during merge output reservation.
    let pressure = MemoryConsumer::new("remaining space").register(&pool);
    pressure
        .try_grow(POOL_LIMIT - pool.reserved())
        .expect("fill remaining pool");

    let first_err = streams
        .remove(0)
        .try_collect::<Vec<_>>()
        .await
        .expect_err("partition 0 must fail with ResourcesExhausted");
    let DataFusionError::ResourcesExhausted(originating_msg) = first_err else {
        panic!("expected ResourcesExhausted from partition 0, got: {first_err:?}");
    };

    // Releasing pressure must leave zero retained ingest/merge reservations even
    // while unstarted sibling streams have not yet been polled or dropped.
    drop(pressure);
    assert_eq!(pool.reserved(), 0);

    // Every unstarted sibling stream must observe the originating ResourcesExhausted
    // error rather than "query cancelled" or "merge phase already drained".
    for (idx, sibling) in streams.into_iter().enumerate() {
        let sibling_err = sibling
            .try_collect::<Vec<_>>()
            .await
            .expect_err("unstarted sibling must fail with originating error");
        match sibling_err {
            DataFusionError::ResourcesExhausted(msg) => {
                assert_eq!(
                    msg, originating_msg,
                    "sibling {idx} must preserve originating message"
                );
            }
            other => {
                panic!("sibling {idx} expected ResourcesExhausted, got: {other:?}");
            }
        }
    }
    assert_eq!(pool.reserved(), 0);

    // Also verify ingest failure preserves its originating error across unstarted siblings.
    let ingest_fail_exec = Arc::new(VortexAggregateExec::from_spec(VortexAggregateSpec {
        file_scan_config: FileScanConfigBuilder::new(
            ObjectStoreUrl::local_filesystem(),
            source.clone(),
        )
        .build(),
        vortex_source: source,
        needed_scan_cols: vec![0],
        computed_cols: Vec::new(),
        layout: KeyLayout::FixedU64(fixed_schema),
        aggs,
        scatter_spec,
        output_mode: AggregateOutputMode::Final,
        having: Vec::new(),
        top_k: None,
        unordered_limit: None,
        output_partitions: 2,
        output_schema,
    }));
    assert!(
        ingest_fail_exec
            .ingest
            .set(Mutex::new(Err(IngestError::ResourcesExhausted(
                "ingest budget exhausted".to_owned()
            ))))
            .is_ok()
    );
    let mut ingest_streams: Vec<_> = (0..2)
        .map(|part| {
            ingest_fail_exec
                .execute(part, Arc::clone(&context))
                .expect("execute")
        })
        .collect();
    for (part, stream) in ingest_streams.drain(..).enumerate() {
        let err = stream
            .try_collect::<Vec<_>>()
            .await
            .expect_err("ingest failure must surface on all partitions");
        match err {
            DataFusionError::ResourcesExhausted(msg) => {
                assert_eq!(
                    msg, "ingest budget exhausted",
                    "partition {part} must preserve ingest error"
                );
            }
            other => panic!("partition {part} expected ResourcesExhausted, got: {other:?}"),
        }
    }
    assert_eq!(pool.reserved(), 0);
}

include!("tests/scatter.rs");
include!("tests/dictionary.rs");
include!("tests/layouts.rs");
include!("tests/preaggregation.rs");
