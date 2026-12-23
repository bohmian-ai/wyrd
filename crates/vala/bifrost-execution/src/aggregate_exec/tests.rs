//! Acceptance and behavioral test suite for [`super::VortexAggregateExec`].

pub(crate) mod admission;
pub(crate) mod byte_extrema;
pub(crate) mod column_dict;
pub(crate) mod composite;
pub(crate) mod dictionary;
pub(crate) mod expressions;
pub(crate) mod ingest;
pub(crate) mod layouts;
pub(crate) mod lifecycle;
pub(crate) mod memory;
pub(crate) mod output;
pub(crate) mod parity;
pub(crate) mod support;
pub(crate) mod top_k;

use self::support::assert_fused_scalar_parity;
use self::support::assert_partial_parity;
use self::support::assert_sql_parity;
use self::support::batches_to_sorted_lines;
use self::support::build_test_batch;
use self::support::setup_vortex_table;
use crate::fused::fuse_vortex_plans;
use crate::vortex_scan::vector::DictValuesCache;
use crate::vortex_scan::vector::peel_scan_batch;
use arrow::array::ArrayRef;
use arrow::array::BooleanArray;
use arrow::array::Date32Array;
use arrow::array::Float64Array;
use arrow::array::Int16Array;
use arrow::array::Int32Array;
use arrow::array::Int64Array;
use arrow::array::RecordBatch;
use arrow::array::StringArray;
use arrow::array::UInt64Array;
use arrow::datatypes::DataType;
use arrow::datatypes::Field;
use arrow::datatypes::Schema;
use datafusion::error::DataFusionError;
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::GreedyMemoryPool;
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::physical_plan::collect;
use datafusion::physical_plan::displayable;
use datafusion::prelude::SessionContext;
use std::sync::Arc;
use vortex::array::IntoArray as _;
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::DictArray;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::arrays::StructArray;
use vortex::array::arrays::VarBinViewArray;
use vortex::array::validity::Validity;
use vortex::dtype::FieldNames;
use vortex::layout::arrays::shared::Shared;
use vortex_datafusion::VortexScanBatch;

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

    // 5. SingleString (NULL vs "" vs inline <= 12B vs out-of-line > 12B)
    assert_sql_parity(
        &ctx,
        "SELECT k_str, COUNT(*), SUM(v_i32), MIN(k_str2), MAX(k_str2) FROM t GROUP BY k_str",
        "layout=SingleString",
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

    // 7. Composite (two string columns)
    assert_sql_parity(
        &ctx,
        "SELECT k_str, k_str2, COUNT(*), SUM(v_i32) FROM t GROUP BY k_str, k_str2",
        "layout=CompositeDict",
    )
    .await;
}

#[tokio::test]
async fn count_distinct_mixed_and_two_level_single_distinct_to_group_by_parity() {
    let batch = build_test_batch();
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    // Global COUNT(DISTINCT) via 2-level SingleDistinctToGroupBy (Q04-style)
    assert_sql_parity(
        &ctx,
        "SELECT COUNT(DISTINCT k_i64_null) FROM t",
        "FusedDistinctRidersExec",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT COUNT(DISTINCT k_str) FROM t",
        "FusedDistinctRidersExec",
    )
    .await;

    // Grouped COUNT(DISTINCT) via 2-level SingleDistinctToGroupBy (Q05-style)
    assert_sql_parity(
        &ctx,
        "SELECT k_i32_nn, COUNT(DISTINCT k_i64_null) FROM t GROUP BY k_i32_nn",
        "FusedDistinctRidersExec",
    )
    .await;

    // Mixed COUNT(DISTINCT) + SUM + COUNT + AVG (Q08-style: single AggregateExec with is_distinct())
    assert_sql_parity(
        &ctx,
        "SELECT k_i32_nn, COUNT(DISTINCT k_i64_null), COUNT(*), SUM(v_i32), AVG(v_f64) FROM t GROUP BY k_i32_nn",
        "FusedDistinctRidersExec",
    )
    .await;
    assert_sql_parity(
        &ctx,
        "SELECT k_i32_nn, COUNT(DISTINCT k_str), SUM(v_i16) FROM t GROUP BY k_i32_nn",
        "FusedDistinctRidersExec",
    )
    .await;
}

/// Native partial state, as a follower produces it, finalizes in DataFusion to
/// the baseline rows for scalar, fixed, string, and mixed keys.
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
        assert_partial_parity(&ctx, sql).await;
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
        "FusedDictGroupExec, top_k_limit=3",
    )
    .await;
    assert_having_and_unpushable_having_topk_parity(&ctx).await;
    assert_unordered_limit_and_fallback_parity(&ctx).await;
    assert_tiny_pool_oom_releases_memory(batch).await;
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
        "layout=FixedU128, top_k=10",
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

    // 4. Two string keys + ORDER BY second key col LIMIT 3 MUST NOT push down top_k on key cols.
    let (explain, base, fused) = plan_and_collect_sql_parity(
        &ctx,
        "SELECT k_str, k_str2, COUNT(*) AS c FROM t GROUP BY k_str, k_str2 ORDER BY k_str2 DESC, k_str ASC LIMIT 3",
    )
    .await;
    assert!(
        explain.contains("layout=CompositeDict") && !explain.contains("top_k="),
        "composite string keys must decline top_k pushdown on key cols:\n{explain}"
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
        "layout=FixedU64, top_k=2",
    )
    .await;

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
        "FusedDistinctRidersExec",
    )
    .await;
}

#[tokio::test]
async fn topk_unordered_limit_int16_scatter_and_dict_distinct_parity() {
    let batch = build_test_batch();
    let ctx = setup_vortex_table(&[batch], 4, None).await;

    assert_q34_projection_topk_order_parity(&ctx).await;
    assert_q17_unordered_limit_fixed_plus_str_parity(&ctx).await;

    assert_sql_parity(
        &ctx,
        "SELECT k_i64_nn, k_i32_nn, COUNT(*) AS c, SUM(v_i16), AVG(v_i16) FROM t GROUP BY k_i64_nn, k_i32_nn ORDER BY c DESC, k_i64_nn ASC, k_i32_nn ASC LIMIT 5",
        "layout=FixedU128, top_k=5",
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
        "FusedDictGroupExec",
    )
    .await;

    // 5. Boolean computed expression over Dict column (`GROUP BY referer IS NULL`)
    assert_sql_parity(
        &ctx,
        "SELECT referer IS NULL AS is_null_ref, COUNT(*) FROM t GROUP BY is_null_ref",
        "FusedDictGroupExec",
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

/// Plans `sql` for both baseline DataFusion and `fuse_vortex_plans`, executes both,
/// and returns `(fused_explain, baseline_sorted_lines, fused_sorted_lines)`.
///
/// # Panics
///
/// Panics if SQL parsing, physical planning, or plan execution fails.
async fn plan_and_collect_sql_parity(
    ctx: &SessionContext,
    sql: &str,
) -> (String, Vec<String>, Vec<String>) {
    let baseline = ctx
        .sql(sql)
        .await
        .expect("parse sql")
        .create_physical_plan()
        .await
        .expect("create baseline plan");
    let fused = fuse_vortex_plans(
        ctx.sql(sql)
            .await
            .expect("parse sql")
            .create_physical_plan()
            .await
            .expect("create fused plan"),
    );
    let explain = displayable(fused.as_ref()).indent(true).to_string();
    let base_lines = batches_to_sorted_lines(&collect(baseline, ctx.task_ctx()).await.unwrap());
    let fused_lines = batches_to_sorted_lines(&collect(fused, ctx.task_ctx()).await.unwrap());
    (explain, base_lines, fused_lines)
}

/// Verifies pushable `HAVING` + `TopK` fusion and ensures unpushable `HAVING`
/// prevents `TopK` pushdown while maintaining exact SQL parity.
///
/// # Panics
///
/// Panics if plan shapes or query outputs diverge from baseline DataFusion.
async fn assert_having_and_unpushable_having_topk_parity(ctx: &SessionContext) {
    let having_sql = "SELECT k_i32_nn, COUNT(*) AS c FROM t GROUP BY k_i32_nn HAVING COUNT(*) > 50 ORDER BY c DESC, k_i32_nn ASC LIMIT 2";
    let (explain, base_having, fused_having) = plan_and_collect_sql_parity(ctx, having_sql).await;
    assert!(
        !explain.contains("FilterExec") && explain.contains("top_k=2"),
        "Pushable HAVING + SortExec(fetch=2) should push both HAVING and top_k=2:\n{explain}"
    );
    assert_eq!(base_having, fused_having, "HAVING explain:\n{explain}");

    let unpushable_having_sql = "SELECT k_i32_nn, COUNT(*) AS c FROM t GROUP BY k_i32_nn HAVING COUNT(*) + 1 > 50 ORDER BY c DESC, k_i32_nn ASC LIMIT 2";
    let (explain_u, base_u, fused_u) =
        plan_and_collect_sql_parity(ctx, unpushable_having_sql).await;
    assert!(
        !explain_u.contains("top_k="),
        "TopK MUST NOT cross an unpushable FilterExec/HAVING:\n{explain_u}"
    );
    assert_eq!(base_u, fused_u);
}

/// Verifies unordered `LIMIT` semi-join exactness (`K <= distinct keys`) and
/// fallback completeness (`K > distinct keys`).
///
/// # Panics
///
/// Panics if the plan fails to fuse or returned aggregate rows are inexact.
async fn assert_unordered_limit_and_fallback_parity(ctx: &SessionContext) {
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

    let fb_sql = "SELECT k_i32_nn, COUNT(*) FROM t GROUP BY k_i32_nn LIMIT 50";
    let df = ctx.sql(fb_sql).await.expect("fb sql");
    let fused_plan = fuse_vortex_plans(df.create_physical_plan().await.unwrap());
    let fb_batches = collect(fused_plan, ctx.task_ctx()).await.unwrap();
    let fb_rows: usize = fb_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(fb_rows, 7);
}

/// Verifies a 64-byte [`GreedyMemoryPool`] fails cleanly with `ResourcesExhausted`
/// and returns `pool.reserved()` to `0`.
///
/// # Panics
///
/// Panics if execution unexpectedly succeeds, returns a non-OOM error, or leaks memory.
async fn assert_tiny_pool_oom_releases_memory(batch: RecordBatch) {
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

/// Formats [`RecordBatch`] rows in their exact emitted order as pipe-delimited strings.
fn format_ordered_batch_rows(batches: &[RecordBatch]) -> Vec<String> {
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
}

/// Verifies Q34-style `SELECT 1, k_str, COUNT(*)` pushes `top_k_limit=3` through
/// `ProjectionExec` into `FusedDictGroupExec` and preserves exact output ordering.
///
/// # Panics
///
/// Panics if fusion fails or ordered output diverges from baseline DataFusion.
async fn assert_q34_projection_topk_order_parity(ctx: &SessionContext) {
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
    let q34_base_ordered = format_ordered_batch_rows(&q34_base_batches);
    let q34_fused_ordered = format_ordered_batch_rows(&q34_fused_batches);
    assert_eq!(q34_fused_ordered.len(), 3);
    assert_eq!(
        q34_fused_ordered, q34_base_ordered,
        "Q34 fused output must match baseline in exact ORDER BY order"
    );
}

/// Verifies Q17-style nullable `Int64 + Utf8` unordered `LIMIT 3` fuses into
/// `FusedUnorderedLimitExec` and returns exact aggregate counts for each group.
///
/// # Panics
///
/// Panics if fusion fails or any returned row is absent from full aggregation.
async fn assert_q17_unordered_limit_fixed_plus_str_parity(ctx: &SessionContext) {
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
}

/// Builds the 6-column test batch used by [`dict_lifted_expressions_and_having_guard_parity`].
///
/// # Panics
///
/// Panics if [`RecordBatch::try_new`] fails.
fn build_dict_lifted_expr_batch() -> RecordBatch {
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
    RecordBatch::try_new(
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
    .expect("dict-lifted expr batch")
}

/// Verifies Q28-style `REGEXP_REPLACE` + `AVG(octet_length)` + `MIN` + `HAVING`
/// fuses with the `HAVING` count floor pushed down and matches baseline DataFusion.
///
/// # Panics
///
/// Panics if plan fusion or output parity assertions fail.
async fn assert_q28_dict_lifted_having_topk_parity(ctx: &SessionContext) {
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
    assert_sql_parity(ctx, q28_sql, "FusedDictGroupExec").await;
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
        explain.contains("FusedDictGroupExec") && explain.contains("having_min_count=51"),
        "Q28 must prune groups below the HAVING floor:\n{explain}"
    );
    assert_eq!(
        batches_to_sorted_lines(&collect(baseline, ctx.task_ctx()).await.unwrap()),
        batches_to_sorted_lines(&collect(fused, ctx.task_ctx()).await.unwrap()),
        "Q28 SQL parity mismatch"
    );
}

/// Verifies `NativeKernel::ByteLength` over `Dict(Shared(OnPair))` never triggers
/// `Shared` decompression.
///
/// # Panics
///
/// Panics if native kernel detection, materialization, or zero-decompression fails.
fn verify_native_byte_length_no_onpair_decompress(
    session: &vortex::session::VortexSession,
    vx_ctx: &mut vortex::array::ExecutionCtx,
    pool: &Arc<dyn MemoryPool>,
) {
    use datafusion::physical_expr::expressions::Column;
    use vortex::layout::arrays::shared::SharedArrayExt as _;

    let raw_vals: Vec<Option<&str>> = vec![
        Some("https://example.com/alpha/001"),
        Some("🚀🎉_utf8_bytes"),
        Some(""),
        None,
    ];
    let vbv = VarBinViewArray::from_iter_nullable_str(raw_vals).into_array();
    let onpair = vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), vx_ctx)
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
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], vx_ctx).expect("peel");

    let in_schema =
        crate::vortex_scan::dict_eval::single_col_schema(&Field::new("url", DataType::Utf8, true));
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
    let spec = crate::vortex_scan::dict_eval::ComputedColSpec::new(
        octet_expr,
        vec![0],
        Arc::clone(&in_schema),
        Arc::new(Field::new("len", DataType::Int32, true)),
    );
    assert_eq!(
        spec.native_kernel,
        Some(crate::vortex_scan::dict_eval::NativeKernel::ByteLength)
    );
    let shared_eval = crate::vortex_scan::dict_eval::SharedDictEvalRegistry::new(pool);
    let mut eval_cache = crate::vortex_scan::dict_eval::DictEvalCache::default();
    let mut eval_ctx = crate::vortex_scan::dict_eval::DictEvalCtx {
        cache: &mut eval_cache,
        shared_eval: &shared_eval,
        session,
        ctx: vx_ctx,
    };
    crate::vortex_scan::dict_eval::materialize_computed_cols(&mut segs[0], &[spec], &mut eval_ctx)
        .expect("materialize byte_length");
    assert!(
        !shared.is_cached(),
        "Native ByteLength over Dict(Shared(OnPair)) MUST NOT decompress OnPair!"
    );
}

/// Verifies fallible `CAST(Utf8 AS Int32)` over a dictionary with an unreferenced
/// non-numeric entry falls back cleanly without failing.
///
/// # Panics
///
/// Panics if materialization fails or resolved integers mismatch.
fn verify_fallible_cast_unreferenced_dict_entry(
    session: &vortex::session::VortexSession,
    vx_ctx: &mut vortex::array::ExecutionCtx,
    pool: &Arc<dyn MemoryPool>,
) {
    use datafusion::physical_expr::expressions::{CastExpr, Column};

    let dict_vals = VarBinViewArray::from_iter_nullable_str(vec![
        Some("42"),
        Some("100"),
        Some("not_an_integer"),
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
        peel_scan_batch(VortexScanBatch::Vortex(struct_arr), &[0], vx_ctx).expect("peel");
    let cast_schema =
        crate::vortex_scan::dict_eval::single_col_schema(&Field::new("s", DataType::Utf8, true));
    let cast_expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> = Arc::new(CastExpr::new(
        Arc::new(Column::new("s", 0)),
        DataType::Int32,
        None,
    ));
    let cast_spec = crate::vortex_scan::dict_eval::ComputedColSpec::new(
        cast_expr,
        vec![0],
        cast_schema,
        Arc::new(Field::new("c", DataType::Int32, true)),
    );
    let shared_eval = crate::vortex_scan::dict_eval::SharedDictEvalRegistry::new(pool);
    let mut eval_cache = crate::vortex_scan::dict_eval::DictEvalCache::default();
    let mut eval_ctx = crate::vortex_scan::dict_eval::DictEvalCtx {
        cache: &mut eval_cache,
        shared_eval: &shared_eval,
        session,
        ctx: &mut *vx_ctx,
    };
    crate::vortex_scan::dict_eval::materialize_computed_cols(
        &mut segs[0],
        &[cast_spec],
        &mut eval_ctx,
    )
    .expect("fallible CAST on unreferenced dict entry must fall back cleanly without failing");
    let mut dict_cache = DictValuesCache::default();
    let values = [0, 1, 2, 3].map(|row| {
        let col = &segs[0].columns[1];
        crate::vortex_scan::vector::read_i64_col_row(col, row, &mut dict_cache, vx_ctx)
            .expect("read cast")
    });
    assert_eq!(values, [42, 100, 42, 100].map(Some));
}
