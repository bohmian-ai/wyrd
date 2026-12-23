//! Output backing-charge retention and exact one-byte-short admission tests for
//! [`crate::aggregate_exec`].

use std::sync::Arc;

use arrow::array::{ArrayRef, Int64Array, StringArray};
use arrow::record_batch::RecordBatch;
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

use crate::aggregate_exec::output::claim_batch_output_charge;

/// Multiple slices derived from one claimed output [`RecordBatch`] must share
/// a single backing charge and release it only when the final slice drops.
#[test]
fn retained_output_slices_share_one_backing_charge() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let batch = RecordBatch::try_from_iter([
        (
            "k",
            Arc::new(StringArray::from(
                (0..64)
                    .map(|i| format!("retained-output-group-key-{i:04}"))
                    .collect::<Vec<_>>(),
            )) as ArrayRef,
        ),
        (
            "c",
            Arc::new(Int64Array::from((0..64).collect::<Vec<_>>())) as ArrayRef,
        ),
    ])
    .expect("batch");
    let expected_bytes = batch.get_array_memory_size();
    assert!(expected_bytes > 0);

    claim_batch_output_charge(&batch, &pool).expect("claim charge");
    assert_eq!(pool.reserved(), expected_bytes);

    let slice_a = batch.slice(0, 16);
    let slice_b = batch.slice(16, 16);
    // Slicing shares the single backing charge without double-charging.
    assert_eq!(pool.reserved(), expected_bytes);

    drop(batch);
    assert_eq!(pool.reserved(), expected_bytes);
    drop(slice_a);
    assert_eq!(pool.reserved(), expected_bytes);
    drop(slice_b);
    assert_eq!(pool.reserved(), 0);
}

/// A memory pool one byte short of the batch's exact byte size must refuse
/// [`claim_batch_output_charge`] cleanly with zero lingering reservation.
#[test]
fn one_byte_short_refuses_before_payload_allocation() {
    let batch = RecordBatch::try_from_iter([
        (
            "k",
            Arc::new(StringArray::from(vec!["alpha", "beta", "gamma", "delta"])) as ArrayRef,
        ),
        (
            "c",
            Arc::new(Int64Array::from(vec![1, 2, 3, 4])) as ArrayRef,
        ),
    ])
    .expect("batch");
    let exact_bytes = batch.get_array_memory_size();
    assert!(exact_bytes > 1);

    let short_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(exact_bytes - 1));
    let err =
        claim_batch_output_charge(&batch, &short_pool).expect_err("one byte short must refuse");
    assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
    assert_eq!(short_pool.reserved(), 0);

    let exact_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(exact_bytes));
    claim_batch_output_charge(&batch, &exact_pool).expect("exact budget succeeds");
    assert_eq!(exact_pool.reserved(), exact_bytes);
    drop(batch);
    assert_eq!(exact_pool.reserved(), 0);
}

/// One grouped query under shrinking pools either returns the exact result,
/// moving records to disk when they outgrow memory, or fails with typed
/// exhaustion; each outcome leaves the pool empty.
#[tokio::test]
async fn byte_governed_memory_depot_and_engine_ingest_contract() {
    use super::support::{assert_ordered_typed_eq, find_vortex_agg, plan_sql, setup_vortex_table};
    use crate::fused::fuse_vortex_plans;

    let rows = 120_000_i64;
    let batch = RecordBatch::try_from_iter([
        (
            "k",
            Arc::new(Int64Array::from_iter_values(
                (0..rows).map(|i| i * 48_271 % 60_013),
            )) as ArrayRef,
        ),
        (
            "v",
            Arc::new(Int64Array::from_iter_values(
                (0..rows).map(|i| i % 997 - 400),
            )),
        ),
    ])
    .expect("batch");
    let sql = "SELECT k, COUNT(*) AS c, SUM(v) AS s FROM t GROUP BY k";
    let ordered = |batches: &[RecordBatch]| {
        let all = arrow::compute::concat_batches(&batches[0].schema(), batches).expect("concat");
        let order = arrow::compute::sort_to_indices(all.column(0), None, None).expect("order");
        arrow::compute::take_record_batch(&all, &order).expect("sorted")
    };
    let mut outcomes = (0, 0);
    let mut expected = None;
    for pool_bytes in [64 << 20, 16 << 20, 8 << 20, 4 << 20, 1 << 20, 64 << 10] {
        let ctx = setup_vortex_table(std::slice::from_ref(&batch), 2, Some(pool_bytes)).await;
        let plan = fuse_vortex_plans(plan_sql(&ctx, sql).await);
        assert!(find_vortex_agg(&plan).is_some(), "native");
        match datafusion::physical_plan::collect(plan, ctx.task_ctx()).await {
            Ok(batches) => {
                let got = ordered(&batches);
                assert_eq!(got.num_rows(), 60_013);
                let expected = expected.get_or_insert_with(|| got.clone());
                assert_ordered_typed_eq(&got, expected, "pool size changes no row");
                outcomes.0 += 1;
            }
            Err(err) => {
                assert!(
                    matches!(err.find_root(), DataFusionError::ResourcesExhausted(_)),
                    "{pool_bytes}: {err}"
                );
                outcomes.1 += 1;
            }
        }
        expected = expected.map(|batch: RecordBatch| {
            arrow::compute::take_record_batch(
                &batch,
                &arrow::array::UInt32Array::from_iter_values((0..).take(batch.num_rows())),
            )
            .expect("detached copy")
        });
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0, "{pool_bytes}");
    }
    assert!(
        outcomes.0 >= 1 && outcomes.1 >= 1,
        "both outcomes are reached: {outcomes:?}"
    );
}
