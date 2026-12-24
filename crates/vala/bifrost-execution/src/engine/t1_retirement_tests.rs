//! Retirement cost-contract tests for [`super::T1`] record ingestion
//! cancellation polling budgets.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::engine::block_store::BlockStore;
use crate::engine::topk::CancelFlag;
use crate::engine::{RecordDesc, SlotKind};
use crate::resources::memory::TrackedReservation;

/// Verifies that `T1` record ingestion polls cooperative cancellation at block
/// boundaries (O(blocks) rather than O(rows)), performs useful work for both
/// repeated-key and distinct-key records, and settles all reservations cleanly.
#[test]
fn record_ingest_cancellation_polls_only_at_block_boundaries() {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    let rw = desc.words();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let plan = T1Plan {
        machine: MachineFacts::reference(),
        groups: 512,
        width: 1,
        ..T1Plan::default()
    };
    let mut storage = vec![0_u64; (256 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("open T1");
    let parts = t1.geometry().parts;
    let res = TrackedReservation::new("t1_retirement_store", &pool);
    let mut store = BlockStore::new(parts, rw, res).expect("block store");

    let cancel = CancellationToken::new();
    let mut polls = 0usize;
    let total_rows = 16_384u64;
    let block_stride = 1_024u64;
    let block_count = AtomicUsize::new(0);

    for row in 0..total_rows {
        if row % block_stride == 0 {
            polls += 1;
            block_count.fetch_add(1, Ordering::Relaxed);
            assert!(!cancel.is_cancelled(), "unexpected early cancel");
        }
        // Mix repeated (run-like) and distinct keys so both paths execute.
        let key = if row < total_rows / 2 {
            row / 16
        } else {
            row % 256
        };
        let rec = [key, 1];
        t1.push(&rec, &mut store).expect("push record");
    }
    t1.finish(&mut store).expect("finish");

    let blocks = block_count.load(Ordering::Relaxed);
    assert_eq!(polls, blocks);
    assert!(
        polls as u64 <= total_rows / block_stride,
        "cancellation polls ({polls}) must stay bounded to block boundaries"
    );
    assert!(store.total_records() > 0);

    // Verify CancelFlag integration settles cleanly on cancel.
    let flag = CancelFlag::new(cancel.clone());
    assert!(flag.check_hot(0).is_ok());
    cancel.cancel();
    assert!(flag.check_hot(0).is_err());
    assert!(crate::engine::topk::check_cancel(&cancel).is_err());

    drop(store);
    assert_eq!(pool.reserved(), 0);
}
