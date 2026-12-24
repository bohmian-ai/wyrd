//! Attempt lifecycle, early sibling-failure release, and originating-error
//! preservation tests for [`crate::aggregate_exec::VortexAggregateExec`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use arrow::array::{ArrayRef, Int32Array, Int64Array};
use arrow::record_batch::RecordBatch;
use datafusion::common::test_util::batches_to_sort_string;
use datafusion::common::tree_node::{Transformed, TreeNode as _};
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer, MemoryPool};
use datafusion::physical_plan::{ExecutionPlan, collect};
use futures_util::StreamExt as _;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use super::support::{
    batches_to_sorted_lines, build_test_batch, find_vortex_agg, setup_vortex_table,
};
use crate::aggregate_exec::IngestError;
use crate::aggregate_exec::execution::{
    SharedEngineIngest, publish_ingest, publish_terminal_failure,
};
use crate::fused::fuse_vortex_plans;

/// Failing partition must release shared ingest backing immediately even while
/// sibling partition streams remain alive and unpolled.
#[tokio::test]
async fn failed_partition_releases_shared_ingest_with_unpolled_siblings() {
    let batch = RecordBatch::try_from_iter([
        (
            "k",
            Arc::new(Int32Array::from((0..256).collect::<Vec<_>>())) as ArrayRef,
        ),
        (
            "v",
            Arc::new(Int64Array::from((0..256).collect::<Vec<_>>())) as ArrayRef,
        ),
    ])
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, None).await;
    let plan = ctx
        .sql("SELECT k, SUM(v) FROM t GROUP BY k")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    let agg = find_vortex_agg(&fused).expect("admitted VortexAggregateExec");
    assert_eq!(agg.properties().partitioning.partition_count(), 4);

    // Execute all 4 partition streams; drop partition 0 early to trigger terminal
    // abort while partitions 1..4 remain alive and unpolled.
    let mut s0 = agg.execute(0, ctx.task_ctx()).expect("p0");
    let mut s1 = agg.execute(1, ctx.task_ctx()).expect("p1");
    let s2 = agg.execute(2, ctx.task_ctx()).expect("p2");
    let s3 = agg.execute(3, ctx.task_ctx()).expect("p3");

    // Poll partition 0 once so Phase-1 ingest runs and populates shared backing,
    // then drop partition 0 before completion (before EOF) while siblings are alive.
    let first = s0.next().await;
    assert!(first.is_some());
    drop(s0);

    // Siblings 1..3 are still alive and unpolled; shared ingest must ALREADY be
    // released (and polling a sibling must surface the terminal error, not
    // resurrect the shared payload).
    let res1 = s1.next().await;
    assert!(
        matches!(res1, Some(Err(_))),
        "unpolled sibling must observe terminal error, got {res1:?}"
    );
    drop(first);
    // Measure pool balance BEFORE dropping remaining unpolled siblings s2, s3!
    assert_eq!(
        ctx.runtime_env().memory_pool.reserved(),
        0,
        "shared ingest backing must be released before unpolled siblings drop"
    );
    drop(s1);
    drop(s2);
    drop(s3);
}

/// If a sibling fails while ingestion is concurrently finishing, the completed
/// ingest cannot resurrect the failed attempt or publish its success payload.
#[tokio::test]
async fn concurrent_ingest_completion_cannot_resurrect_failed_attempt() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let aborted = AtomicBool::new(false);
    let abort_error: OnceLock<IngestError> = OnceLock::new();
    let ingest_cell: SharedEngineIngest = Arc::new(OnceCell::new());
    let cancel = CancellationToken::new();

    // Simulate a reservation held by an in-flight ingest payload.
    let res = MemoryConsumer::new("in_flight_ingest").register(&pool);
    res.try_grow(4_096).expect("grow");
    assert_eq!(pool.reserved(), 4_096);

    // Terminal failure arrives before ingest completes.
    let orig = IngestError::ResourcesExhausted("injected OOM before publish".to_owned());
    let preserved = publish_terminal_failure(&aborted, &abort_error, &ingest_cell, &cancel, orig);
    assert!(aborted.load(Ordering::Acquire));
    assert!(cancel.is_cancelled());
    assert!(matches!(preserved, IngestError::ResourcesExhausted(_)));

    let err = publish_ingest(&aborted, &abort_error, res)
        .expect_err("a payload finished after failure must not be published");
    assert!(matches!(
        err.into_df(),
        DataFusionError::ResourcesExhausted(ref msg) if msg.contains("injected OOM")
    ));
    assert_eq!(pool.reserved(), 0);
}

/// Unpolled sibling streams must receive the originating typed failure (e.g.
/// `ResourcesExhausted`), never overwritten by a secondary cancellation error.
#[tokio::test]
async fn unpolled_siblings_receive_originating_typed_failure() {
    let aborted = AtomicBool::new(false);
    let abort_error: OnceLock<IngestError> = OnceLock::new();
    let ingest_cell: SharedEngineIngest = Arc::new(OnceCell::new());
    let cancel = CancellationToken::new();

    // First failure: typed ResourcesExhausted.
    let first = publish_terminal_failure(
        &aborted,
        &abort_error,
        &ingest_cell,
        &cancel,
        IngestError::ResourcesExhausted("originating pool exhaustion".to_owned()),
    );
    assert!(matches!(first, IngestError::ResourcesExhausted(_)));

    // Secondary cancellation must NOT overwrite the originating typed failure.
    let second = publish_terminal_failure(
        &aborted,
        &abort_error,
        &ingest_cell,
        &cancel,
        IngestError::Execution("query cancelled".to_owned()),
    );
    assert!(matches!(
        second.into_df(),
        DataFusionError::ResourcesExhausted(ref msg) if msg.contains("originating pool exhaustion")
    ));

    // Also verify end-to-end through multi-partition VortexAggregateExec on a
    // 1-byte pool where partition 0 triggers ResourcesExhausted and unpolled
    // sibling partition 1 receives the originating ResourcesExhausted error.
    let batch = RecordBatch::try_from_iter([
        (
            "k",
            Arc::new(Int32Array::from(vec![1, 2, 3, 4])) as ArrayRef,
        ),
        (
            "v",
            Arc::new(Int64Array::from(vec![10, 20, 30, 40])) as ArrayRef,
        ),
    ])
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 2, Some(1)).await;
    let plan = ctx
        .sql("SELECT k, SUM(v) FROM t GROUP BY k")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    let agg = find_vortex_agg(&fused).expect("admitted");
    let mut s0 = agg.execute(0, ctx.task_ctx()).expect("p0");
    let mut s1 = agg.execute(1, ctx.task_ctx()).expect("p1");

    let err0 = s0.next().await.expect("item0").expect_err("oom0");
    assert!(
        matches!(err0, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted on p0, got {err0:?}"
    );
    let err1 = s1.next().await.expect("item1").expect_err("oom1");
    assert!(
        matches!(err1, DataFusionError::ResourcesExhausted(_)),
        "expected originating ResourcesExhausted on unpolled sibling p1, got {err1:?}"
    );
    drop(s0);
    drop(s1);
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// An operator restored from a finished one, by source rebinding or by
/// `reset_state`, starts a fresh attempt and returns the complete result again.
#[tokio::test]
async fn restored_operator_never_reuses_a_finished_attempt() {
    let batch = RecordBatch::try_from_iter([
        (
            "k",
            Arc::new(Int32Array::from(vec![1, 2, 1, 3])) as ArrayRef,
        ),
        (
            "v",
            Arc::new(Int64Array::from(vec![10, 20, 30, 40])) as ArrayRef,
        ),
    ])
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 2, None).await;
    let plan = ctx
        .sql("SELECT k, SUM(v) FROM t GROUP BY k")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = fuse_vortex_plans(plan);
    let agg = find_vortex_agg(&fused).expect("admitted");
    let run = |plan: Arc<dyn ExecutionPlan>| {
        let task = ctx.task_ctx();
        async move {
            let rows = collect(plan, task).await.expect("fresh attempt");
            batches_to_sort_string(&rows)
        }
    };

    let source = Arc::clone(&agg.spec.vortex_source);
    let first = agg.rebind_vortex_source(Arc::clone(&source));
    let expected = run(Arc::clone(&first) as Arc<dyn ExecutionPlan>).await;
    assert!(expected.contains("40"), "{expected}");
    let rebound = first.rebind_vortex_source(source);
    assert_eq!(run(rebound).await, expected);
    let reset = Arc::clone(&first).reset_state().expect("reset");
    assert_eq!(run(reset).await, expected);
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Resetting an executed plan releases its state and re-executes to the same
/// rows.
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

/// Ingest counters are registered once for the whole ingest, never under a
/// partition, so a multi-partition aggregate's work evidence folds as complete
/// rather than as missing from every partition but the first.
#[test]
fn ingest_metrics_are_global() {
    let metrics = datafusion::physical_plan::metrics::ExecutionPlanMetricsSet::new();
    let _ingest = crate::aggregate_exec::ingest::EngineIngestMetrics::new(&metrics, true);
    let registered = metrics.clone_inner();
    assert!(registered.iter().next().is_some(), "counters registered");
    assert!(registered.iter().all(|metric| metric.partition().is_none()));
}

/// Serves 20,000 distinct keys over four output partitions under `pool_bytes`.
async fn wide_grouped_plan(
    pool_bytes: usize,
) -> (datafusion::prelude::SessionContext, Arc<dyn ExecutionPlan>) {
    let batch = RecordBatch::try_from_iter([
        (
            "k",
            Arc::new(Int64Array::from_iter_values(0..20_000)) as ArrayRef,
        ),
        ("v", Arc::new(Int64Array::from_iter_values(0..20_000))),
    ])
    .expect("batch");
    let ctx = setup_vortex_table(&[batch], 4, Some(pool_bytes)).await;
    let plan = super::support::plan_sql(&ctx, "SELECT k, SUM(v) AS s FROM t GROUP BY k").await;
    (ctx, fuse_vortex_plans(plan))
}

/// A partition refused after ingest fails with its own exhaustion, frees the
/// shared ingest at once, and every unstarted sibling reports that same error.
#[tokio::test]
async fn vortex_aggregate_exec_abort_preserves_originating_error_for_unstarted_siblings() {
    const LIMIT: usize = 64 << 20;
    let (ctx, plan) = wide_grouped_plan(LIMIT).await;
    let agg = find_vortex_agg(&plan).expect("native");
    let pool = Arc::clone(&ctx.runtime_env().memory_pool);
    let mut streams: Vec<_> = (0..4)
        .map(|p| agg.execute(p, ctx.task_ctx()).expect("stream"))
        .collect();

    // The last partition runs the shared ingest and completes.
    let mut done = streams.pop().expect("last");
    while let Some(batch) = done.next().await {
        batch.expect("healthy partition");
    }
    drop(done);
    assert!(pool.reserved() > 0, "siblings retain the ingest");
    let pressure = MemoryConsumer::new("pressure").register(&pool);
    pressure
        .try_grow(LIMIT - pool.reserved())
        .expect("fill the pool");

    let err = streams
        .remove(0)
        .next()
        .await
        .expect("item")
        .expect_err("no room for output");
    let DataFusionError::ResourcesExhausted(origin) = err else {
        panic!("expected exhaustion, got {err:?}");
    };
    drop(pressure);
    assert_eq!(pool.reserved(), 0, "unpolled siblings hold nothing");
    for mut sibling in streams {
        let err = sibling.next().await.expect("item").expect_err("aborted");
        assert!(
            matches!(&err, DataFusionError::ResourcesExhausted(msg) if msg.contains(&origin)),
            "expected {origin}, got {err:?}"
        );
    }
    assert_eq!(pool.reserved(), 0);
}

/// Refusing the first owner region fails that partition, and siblings that
/// never started report the refusal without asking the pool for a region.
#[tokio::test]
async fn merge_admission_preserves_originating_error_for_unstarted_siblings() {
    use datafusion::execution::TaskContext;
    use datafusion::execution::memory_pool::FairSpillPool;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;

    let (ctx, plan) = wide_grouped_plan(64 << 20).await;
    let agg = find_vortex_agg(&plan).expect("native");
    let pool = Arc::new(super::top_k::RefusingPool {
        inner: FairSpillPool::new(256 << 20),
        refuse: "VortexAggregateExec[owner]",
        refused: std::sync::atomic::AtomicUsize::new(0),
    });
    let runtime = RuntimeEnvBuilder::from_runtime_env(&ctx.runtime_env())
        .with_memory_pool(Arc::clone(&pool) as Arc<dyn MemoryPool>)
        .build_arc()
        .expect("runtime");
    let task = Arc::new(TaskContext::from(&ctx.state()).with_runtime(runtime));
    let mut streams: Vec<_> = (0..4)
        .map(|p| agg.execute(p, Arc::clone(&task)).expect("stream"))
        .collect();
    let mut refusals = 0;
    for stream in &mut streams {
        let err = stream.next().await.expect("item").expect_err("refused");
        assert!(
            matches!(&err, DataFusionError::ResourcesExhausted(m) if m.contains("refused output")),
            "{err:?}"
        );
        let seen = pool.refused.load(Ordering::Relaxed);
        assert!(seen > 0);
        assert!(
            refusals == 0 || refusals == seen,
            "siblings never retry admission"
        );
        refusals = seen;
        assert_eq!(pool.reserved(), 0);
    }
}

/// Dropping or draining unpolled partitions releases the shared ingest while
/// the plan stays alive.
#[tokio::test]
async fn vortex_multi_partition_drop_unpolled_streams_releases_grant_with_plan_alive() {
    for drain in [false, true] {
        let (ctx, plan) = wide_grouped_plan(64 << 20).await;
        let agg = find_vortex_agg(&plan).expect("native");
        let pool = Arc::clone(&ctx.runtime_env().memory_pool);
        let mut streams: Vec<_> = (0..4)
            .map(|p| agg.execute(p, ctx.task_ctx()).expect("stream"))
            .collect();
        let mut first = streams.remove(0);
        let mut rows = 0;
        while let Some(batch) = first.next().await {
            rows += batch.expect("partition zero").num_rows();
        }
        drop(first);
        assert!(rows > 0);
        assert!(pool.reserved() > 0, "unstarted owners retain the ingest");
        if drain {
            for mut stream in streams {
                while let Some(batch) = stream.next().await {
                    rows += batch.expect("sibling").num_rows();
                }
            }
            assert_eq!(rows, 20_000, "a completed partition aborts nothing");
        } else {
            drop(streams);
        }
        assert_eq!(pool.reserved(), 0);
    }
}
