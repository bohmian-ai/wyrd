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
use super::german_str::{GermanStr, SharedBorrowedDictRegistry, StrArena, StrStore};
use super::ingest::{SegmentScratchBufs, WorkerState};
use super::key_layout::KeyLayout;
use super::vector::{DictValuesCache, WorkerScratch, peel_scan_batch};
use super::{VortexAggregateExec, fuse_vortex_plans};
use crate::storage::dictionary::hash::BYTE_HASHER_SEED;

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
    let mut cols = build_test_batch_key_cols(n);
    cols.extend(build_test_batch_value_cols(n));
    RecordBatch::try_new(schema, cols).expect("build batch")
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

    let struct_arr = build_chunked_sliced_shared_dict_onpair(&mut ctx);
    let segs = peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], &mut ctx).expect("peel");
    assert_eq!(
        segs.len(),
        2,
        "common-refinement should yield 2 sub-segments"
    );
    assert_eq!(segs[0].len + segs[1].len, 11);

    let arena = ingest_segments_into_german_str_worker(&segs, &shared_dicts, &mut ctx);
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

    assert_sql_parity(
        &ctx,
        "SELECT k_str, COUNT(*) AS c FROM t GROUP BY k_str ORDER BY c DESC, k_str ASC LIMIT 3",
        "top_k=3",
    )
    .await;
    assert_having_and_unpushable_having_topk_parity(&ctx).await;
    assert_unordered_limit_and_fallback_parity(&ctx).await;
    assert_tiny_pool_oom_releases_memory(batch).await;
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
    let (explain, base, fused) = plan_and_collect_sql_parity(
        &ctx,
        "SELECT k_i32_nn, COUNT(*) FILTER (WHERE v_i32 > 100) FROM t GROUP BY k_i32_nn",
    )
    .await;
    assert!(
        !explain.contains("VortexAggregateExec"),
        "FILTER (WHERE ...) aggregate must not fuse:\n{explain}"
    );
    assert_eq!(base, fused);

    // 2. Lossy CAST (Float64 -> Int64) inside SUM MUST NOT be lossily unwrapped;
    //    `dict_eval` evaluates `CastExpr` faithfully as a ComputedColSpec with exact SQL parity!
    let (_, base, fused) = plan_and_collect_sql_parity(
        &ctx,
        "SELECT k_i32_nn, SUM(CAST(v_f64 AS BIGINT)) FROM t GROUP BY k_i32_nn",
    )
    .await;
    assert_eq!(
        base, fused,
        "CAST(v_f64 AS BIGINT) inside SUM must preserve exact SQL truncation parity"
    );

    // 3. HashJoinExec over two FinalPartitioned aggregates MUST preserve hash partitioning parity.
    let join_sql = "SELECT a.k_i32_nn, a.c1, b.c2 \
                    FROM (SELECT k_i32_nn, COUNT(*) AS c1 FROM t GROUP BY k_i32_nn) a \
                    JOIN (SELECT k_i32_nn, SUM(v_i32) AS c2 FROM t GROUP BY k_i32_nn) b \
                    ON a.k_i32_nn = b.k_i32_nn";
    let (_, base, fused) = plan_and_collect_sql_parity(&ctx, join_sql).await;
    assert_eq!(
        base, fused,
        "HashJoin over grouped aggregates must preserve exact parity"
    );

    // 4. RowBytes + ORDER BY second key col LIMIT 3 MUST NOT push down top_k on key cols.
    let (explain, base, fused) = plan_and_collect_sql_parity(
        &ctx,
        "SELECT k_str, k_str2, COUNT(*) AS c FROM t GROUP BY k_str, k_str2 ORDER BY k_str2 DESC, k_str ASC LIMIT 3",
    )
    .await;
    assert!(
        explain.contains("layout=RowBytes") && !explain.contains("top_k="),
        "RowBytes must decline top_k pushdown on key cols:\n{explain}"
    );
    assert_eq!(base, fused);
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

    assert_q34_projection_topk_order_parity(&ctx).await;
    assert_q17_unordered_limit_fixed_plus_str_parity(&ctx).await;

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
    let batch = build_dict_lifted_expr_batch();
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    assert_q28_dict_lifted_having_topk_parity(&ctx).await;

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
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

    verify_native_byte_length_no_onpair_decompress(&session, &mut vx_ctx, &pool);
    verify_fallible_cast_unreferenced_dict_entry(&session, &mut vx_ctx, &pool);
}

/// Checks shared dictionary reuse and mixed dictionary merge results.
///
/// # Panics
///
/// Panics if setup fails or the result or memory contract is violated.
#[tokio::test]
async fn compressed_onpair_shared_dict_zero_decompression_and_mixed_dict_parity() {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut vx_ctx = session.create_execution_ctx();
    let pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());

    verify_shared_onpair_zero_decompression(&pool, &mut vx_ctx);
    let (chunk_a_strs, chunk_b_strs, segs_a, segs_b) = build_mixed_onpair_segments(&mut vx_ctx);
    verify_mixed_onpair_redecode_parity(
        &chunk_a_strs,
        &chunk_b_strs,
        &segs_a,
        &segs_b,
        &pool,
        &mut vx_ctx,
    );
    verify_evicted_compressed_dict_revisit(
        &segs_a,
        &segs_b,
        chunk_a_strs[0].as_deref(),
        &pool,
        &mut vx_ctx,
    );
    verify_shared_sliced_non_onpair_vbv(&pool, &mut vx_ctx);
}

#[tokio::test]
async fn vortex_aggregate_exec_abort_preserves_originating_error_for_unstarted_siblings() {
    use std::sync::Mutex;

    use datafusion::execution::memory_pool::MemoryConsumer;
    use futures_util::TryStreamExt as _;

    use super::top_k::{TopKSortCol, TopKSpec};

    const NUM_OUT: usize = 4;
    const POOL_LIMIT: usize = 8 << 20;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(POOL_LIMIT));
    let top_k = TopKSpec {
        limit: 1_000_000,
        sort_cols: Arc::from([TopKSortCol {
            output_col: 1,
            descending: true,
            nulls_first: false,
        }]),
    };
    let retained_ingest = build_abort_test_ingest_output(&pool, &top_k, NUM_OUT);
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
    let exec = build_abort_test_exec(source.clone(), Some(top_k), NUM_OUT);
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
    assert_streams_preserve_oom_msg(streams, &originating_msg, "sibling").await;
    assert_eq!(pool.reserved(), 0);

    verify_ingest_failure_preserves_error_for_siblings(source, &context, &pool).await;
}

include!("tests/root_helpers.rs");
include!("tests/scatter.rs");
include!("tests/dictionary.rs");
include!("tests/layouts.rs");
include!("tests/preaggregation.rs");

/// Phase-1 ingest counters are registered once for the whole ingest, never
/// under a partition, so a multi-partition string aggregate's work evidence
/// folds as complete rather than as missing from every partition but the first.
///
/// # Panics
///
/// Panics if any ingest counter is registered under a partition.
#[test]
fn ingest_metrics_are_global() {
    let metrics = datafusion::physical_plan::metrics::ExecutionPlanMetricsSet::new();
    let _ingest = super::IngestMetrics::new(&metrics, true);
    let registered = metrics.clone_inner();
    assert!(registered.iter().next().is_some(), "counters registered");
    assert!(registered.iter().all(|metric| metric.partition().is_none()));
}
