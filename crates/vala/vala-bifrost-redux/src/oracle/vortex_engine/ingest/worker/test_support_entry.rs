//! Thin `test-support` production entry point observing real scatter-block
//! cancellation polling and memory-pool cleanup on [`WorkerKeyState`].

use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use tokio_util::sync::CancellationToken;

use super::{SCATTER_CANCEL_POLLS, WorkerKeyState};
use crate::oracle::hash_partition::PartitionPlan;
use crate::oracle::vortex_engine::agg_state::ScatterSpec;

/// Observable outcome from exercising real [`WorkerKeyState`] block-boundary
/// scatter cancellation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScatterCancellationObservation {
    /// Number of cancellation-token polls evaluated across block rollovers.
    pub polls: usize,
    /// Number of scatter records retained before cancellation took effect.
    pub retained_records: usize,
    /// Whether `worker.oom_err` recorded `"query cancelled"` before `finish`.
    pub cancelled: bool,
    /// Query memory pool bytes still reserved after dropping the worker.
    pub reserved_after_drop: usize,
}

/// Instantiates a real [`WorkerKeyState`] with a [`CancellationToken`], fills
/// one physical scatter block, cancels the token, attempts the next rollover,
/// observes `oom_err` before `finish`, and drops the worker to verify cleanup.
///
/// # Errors
///
/// Returns [`DataFusionError`] if constructing the initial [`WorkerKeyState`]
/// exceeds `pool`.
pub fn observe_scatter_cancellation(
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<ScatterCancellationObservation> {
    let cancel = CancellationToken::new();
    let mut worker = WorkerKeyState::<u64>::new_with_plan(
        &[],
        &ScatterSpec::build(&[]),
        Some(pool),
        PartitionPlan::default_plan(),
    )?
    .with_cancel(cancel.clone());

    let block_len = worker.block_records[0];
    SCATTER_CANCEL_POLLS.set(0);
    for k in 0..block_len as u64 {
        worker.push_scatter_keys_burst(0, &[k]);
    }

    cancel.cancel();
    worker.push_scatter_keys_burst(0, &[u64::MAX]);

    let polls = SCATTER_CANCEL_POLLS.get();
    let retained_records: usize = worker.completed_scatter_parts[0]
        .iter()
        .map(|part| part.keys.len())
        .sum::<usize>()
        .saturating_add(worker.scatter_parts[0].keys.len());
    let cancelled = matches!(
        &worker.oom_err,
        Some(DataFusionError::Execution(msg)) if msg == "query cancelled"
    );
    drop(worker);
    let reserved_after_drop = pool.reserved();

    Ok(ScatterCancellationObservation {
        polls,
        retained_records,
        cancelled,
        reserved_after_drop,
    })
}
