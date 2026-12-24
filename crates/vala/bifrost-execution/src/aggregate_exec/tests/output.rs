//! Output admission, backing retention, and partition release tests for
//! [`crate::aggregate_exec::VortexAggregateExec`].

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arrow::array::{
    ArrayRef, AsArray as _, BinaryViewArray, Int64Array, LargeStringArray, RecordBatch,
    StringArray, StringViewArray,
};
use arrow::datatypes::Int64Type;
use datafusion::error::DataFusionError;
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::{FairSpillPool, MemoryPool};
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::{ExecutionPlan as _, collect};
use futures_util::TryStreamExt as _;

use super::support::{find_vortex_agg, plan_sql, setup_vortex_table};
use super::top_k::RefusingPool;
use crate::aggregate_exec::output::OUTPUT_BATCH_ROWS;
use crate::fused::fuse_vortex_plans;

/// Builds `groups` distinct `Int64` keys with one value each.
///
/// # Panics
///
/// Panics if the batch cannot be built.
fn keyed_batch(groups: i64) -> RecordBatch {
    RecordBatch::try_from_iter([
        (
            "k",
            Arc::new(Int64Array::from_iter_values(0..groups)) as ArrayRef,
        ),
        ("v", Arc::new(Int64Array::from_iter_values(0..groups))),
    ])
    .expect("batch")
}

/// Consuming one partition leaves exactly the shared ingest charged, and that
/// backing is released once the last partition is consumed even while
/// the plan stays alive.
#[tokio::test]
async fn successive_outputs_release_partition_backing() {
    let ctx = setup_vortex_table(&[keyed_batch(60_000)], 4, None).await;
    let sql = "SELECT k, SUM(v) AS s FROM t GROUP BY k";
    let plan = fuse_vortex_plans(plan_sql(&ctx, sql).await);
    let agg = find_vortex_agg(&plan).expect("native");
    let parts = agg.properties().partitioning.partition_count();
    assert_eq!(parts, 4);
    let pool = Arc::clone(&ctx.runtime_env().memory_pool);
    let mut streams: Vec<_> = (0..parts)
        .map(|p| agg.execute(p, ctx.task_ctx()).expect("stream"))
        .collect();
    let (mut rows, mut retained) = (0, None);
    while let Some(stream) = streams.pop() {
        let batches: Vec<RecordBatch> = stream.try_collect().await.expect("partition");
        rows += batches.iter().map(RecordBatch::num_rows).sum::<usize>();
        drop(batches);
        if !streams.is_empty() {
            let ingest = *retained.get_or_insert_with(|| pool.reserved());
            assert!(ingest > 0, "pending siblings hold the ingest");
            assert_eq!(pool.reserved(), ingest, "a consumed output keeps no charge");
        }
    }
    assert_eq!(rows, 60_000);
    assert_eq!(pool.reserved(), 0);
}

/// Every consumer of a chunked output shares one backing charge, including a
/// slice held past the end of its stream.
#[tokio::test]
async fn sliced_output_retains_one_backing_charge() {
    let groups = i64::try_from(OUTPUT_BATCH_ROWS * 5).expect("groups");
    let ctx = setup_vortex_table(&[keyed_batch(groups)], 1, None).await;
    let sql = "SELECT k, SUM(v) AS s FROM t GROUP BY k";
    let plan = fuse_vortex_plans(plan_sql(&ctx, sql).await);
    let agg = find_vortex_agg(&plan).expect("native");
    let stream = agg.execute(0, ctx.task_ctx()).expect("stream");
    let mut slices: Vec<RecordBatch> = stream.try_collect().await.expect("rows");
    assert_eq!(
        slices.iter().map(RecordBatch::num_rows).sum::<usize>(),
        OUTPUT_BATCH_ROWS * 5
    );
    assert!(slices.len() >= 5);
    let pool = Arc::clone(&ctx.runtime_env().memory_pool);
    let last = slices.remove(3);
    let sum: i64 = last
        .column(0)
        .as_primitive::<Int64Type>()
        .values()
        .iter()
        .sum();
    drop((slices, plan));
    assert_eq!(
        pool.reserved(),
        last.get_array_memory_size(),
        "the held slice keeps its shared backing charged, once"
    );
    assert_eq!(
        last.column(0)
            .as_primitive::<Int64Type>()
            .values()
            .iter()
            .sum::<i64>(),
        sum
    );
    drop(last);
    assert_eq!(pool.reserved(), 0);
}

/// A refused output charge fails every variable-width key type with that
/// refusal, before a batch reaches the consumer, and leaves no charge behind.
#[tokio::test]
async fn variable_width_output_refuses_before_decode() {
    let text: Vec<String> = (0..16)
        .map(|i| format!("{i:02}-{}", "x".repeat(9_000)))
        .collect();
    let text = || text.iter().map(String::as_str);
    let columns: [ArrayRef; 4] = [
        Arc::new(StringArray::from_iter_values(text())),
        Arc::new(LargeStringArray::from_iter_values(text())),
        Arc::new(StringViewArray::from_iter_values(text())),
        Arc::new(BinaryViewArray::from_iter_values(text().map(str::as_bytes))),
    ];
    for column in columns {
        let label = column.data_type().clone();
        let batch = RecordBatch::try_from_iter([
            ("s", column),
            (
                "v",
                Arc::new(Int64Array::from_iter_values(0..16)) as ArrayRef,
            ),
        ])
        .expect("batch");
        let ctx = setup_vortex_table(&[batch], 1, None).await;
        let sql = "SELECT s, COUNT(*) AS c, SUM(v) AS t FROM t GROUP BY s";
        let plan = fuse_vortex_plans(plan_sql(&ctx, sql).await);
        assert!(
            find_vortex_agg(&plan).is_some(),
            "{label} keys must run natively"
        );
        let pool = Arc::new(RefusingPool {
            inner: FairSpillPool::new(256 << 20),
            refuse: "VortexAggregateExec::output",
            refused: AtomicUsize::new(0),
        });
        let runtime = RuntimeEnvBuilder::from_runtime_env(&ctx.runtime_env())
            .with_memory_pool(Arc::clone(&pool) as Arc<dyn MemoryPool>)
            .build_arc()
            .expect("runtime");
        let task = Arc::new(TaskContext::from(&ctx.state()).with_runtime(runtime));
        let err = collect(plan, task).await.expect_err("output is refused");
        assert!(
            matches!(err.find_root(), DataFusionError::ResourcesExhausted(m) if m == "refused output"),
            "{label}: {err}"
        );
        assert_eq!(
            pool.refused.load(Ordering::Relaxed),
            1,
            "{label}: no retry after refusal"
        );
        assert_eq!(pool.reserved(), 0, "{label}");
    }
}
