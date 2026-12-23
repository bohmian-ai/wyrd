use std::collections::BTreeMap;
use std::io::{Seek as _, SeekFrom, Write as _};
use std::ops::ControlFlow;
use std::sync::Arc;

use datafusion::error::DataFusionError;
use datafusion::execution::disk_manager::{DiskManager, DiskManagerBuilder, DiskManagerMode};
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use tokio_util::sync::CancellationToken;
use wyrd_runtime::resources::ByteLedger;

use super::{
    NO_FRAME, SPILL_HEADER_BYTES, SPILL_IO_BUF_BYTES, SealedSpillRun, SpillStore, next_frame_index,
};
use crate::engine::owner::PartitionInput;
use crate::resources::memory::TrackedReservation;

/// Builds a governed [`DiskManager`] over a tempdir whose scratch [`ByteLedger`]
/// holds `cap_bytes`. The per-query disk cap stays larger, so only the ledger
/// can refuse a write.
fn governed_disk_manager(dir: &std::path::Path, cap_bytes: u64) -> (Arc<DiskManager>, ByteLedger) {
    let ledger = ByteLedger::new(cap_bytes);
    let (factory, _lazy) = crate::resources::spill::charged_spill_factory(dir, 64 << 20, &ledger)
        .expect("charged spill factory");
    let dm = Arc::new(
        DiskManagerBuilder::default()
            .with_temp_file_factory(factory)
            .build()
            .expect("disk manager"),
    );
    (dm, ledger)
}

#[test]
fn governed_disk_spill_refills_all_records_and_releases_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (dm, ledger) = governed_disk_manager(dir.path(), 8 << 20);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 << 20));
    let rw = 2usize;

    let mut store = SpillStore::new(&dm, 4, rw, &pool).expect("open spill store");
    let mut expected: BTreeMap<u32, Vec<(u64, u64)>> = BTreeMap::new();
    for p in 0..4u32 {
        let mut blk = Vec::new();
        for i in 0..500u64 {
            let k = u64::from(p) * 10_000 + i;
            let v = i + 1;
            blk.extend_from_slice(&[k, v]);
            expected.entry(p).or_default().push((k, v));
        }
        store.write_block(p, &blk, None).expect("write block");
    }
    let sealed: Arc<SealedSpillRun> = store.seal(None).expect("seal");
    assert!(sealed.bytes_written() > 0);
    assert_eq!(sealed.frames_written(), 4);
    assert_eq!(sealed.records_spilled(), 2_000);
    let spill_path = sealed.path().to_path_buf();
    assert!(spill_path.exists(), "spill file must exist on disk");
    assert!(ledger.used() > 0, "scratch ledger must charge spill bytes");

    for p in 0..4u32 {
        assert_eq!(sealed.estimated_records(p), 500);
        let mut got = Vec::new();
        sealed
            .visit_partition(p, &mut |words| {
                for rec in words.chunks_exact(rw) {
                    got.push((rec[0], rec[1]));
                }
                Ok(ControlFlow::Continue(()))
            })
            .expect("refill partition");
        assert_eq!(got, expected[&p]);
    }
    assert_eq!(sealed.frames_read(), 4);

    drop(sealed);
    assert!(
        !spill_path.exists(),
        "dropping SealedSpillRun must delete spill file"
    );
    assert_eq!(ledger.used(), 0, "scratch ledger must settle to 0");
    assert_eq!(pool.reserved(), 0, "memory pool must settle to 0");
}

#[test]
fn spill_disabled_refuses_without_creating_files() {
    let dm = Arc::new(
        DiskManagerBuilder::default()
            .with_mode(DiskManagerMode::Disabled)
            .build()
            .expect("disabled disk manager"),
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let err = SpillStore::new(&dm, 4, 2, &pool)
        .err()
        .expect("spill disabled must fail");
    assert!(
        err.to_string().to_lowercase().contains("disabled")
            || matches!(err, DataFusionError::ResourcesExhausted(_)),
        "unexpected error: {err:?}"
    );
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn scratch_refusal_prevents_unfunded_spill_write() {
    let dir = tempfile::tempdir().expect("tempdir");
    // 1 KiB scratch cap refuses a 32 KiB spill write.
    let (dm, ledger) = governed_disk_manager(dir.path(), 1024);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 << 20));
    let mut store = SpillStore::new(&dm, 2, 2, &pool).expect("open spill store");
    let big_block: Vec<u64> = (0..8_192).collect();
    let res = store
        .write_block(0, &big_block, None)
        .and_then(|()| store.seal(None));
    assert!(
        res.is_err(),
        "oversized spill write must be refused by scratch ledger"
    );
    drop(res);
    assert_eq!(ledger.used(), 0);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn truncated_and_invalid_frames_fail_before_fold() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (dm, ledger) = governed_disk_manager(dir.path(), 4 << 20);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 << 20));

    // Case 1: corrupt magic bytes in frame header.
    let mut store = SpillStore::new(&dm, 2, 2, &pool).expect("open");
    store.write_block(0, &[10, 1, 20, 2], None).expect("write");
    let sealed = store.seal(None).expect("seal");
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(sealed.path())
            .expect("open for corruption");
        f.seek(SeekFrom::Start(0)).expect("seek");
        f.write_all(&0xDEAD_BEEFu32.to_le_bytes()).expect("corrupt");
        f.sync_all().expect("sync");
    }
    let mut visited = 0usize;
    let err = sealed
        .visit_partition(0, &mut |_| {
            visited += 1;
            Ok(ControlFlow::Continue(()))
        })
        .expect_err("corrupt magic must fail before visiting");
    assert!(err.to_string().contains("magic"), "got: {err:?}");
    assert_eq!(visited, 0);
    drop(sealed);

    // Case 2: truncated payload.
    let mut store2 = SpillStore::new(&dm, 2, 2, &pool).expect("open2");
    store2
        .write_block(0, &[10, 1, 20, 2, 30, 3, 40, 4], None)
        .expect("write2");
    let sealed2 = store2.seal(None).expect("seal2");
    {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(sealed2.path())
            .expect("open for truncation");
        f.set_len((SPILL_HEADER_BYTES + 8) as u64)
            .expect("truncate");
    }
    let mut visited2 = 0usize;
    let err2 = sealed2
        .visit_partition(0, &mut |_| {
            visited2 += 1;
            Ok(ControlFlow::Continue(()))
        })
        .expect_err("truncated payload must fail before visiting");
    assert!(err2.to_string().contains("truncated"), "got: {err2:?}");
    assert_eq!(visited2, 0);
    drop(sealed2);

    // Case 3: header claims one record while the payload length says two.
    let mut store3 = SpillStore::new(&dm, 2, 2, &pool).expect("open3");
    store3
        .write_block(0, &[10, 1, 20, 2], None)
        .expect("write3");
    let sealed3 = store3.seal(None).expect("seal3");
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(sealed3.path())
            .expect("open for length corruption");
        f.seek(SeekFrom::Start(12)).expect("seek record count");
        f.write_all(&1u32.to_le_bytes()).expect("corrupt count");
    }
    let mut visited3 = 0usize;
    let err3 = sealed3
        .visit_partition(0, &mut |_| {
            visited3 += 1;
            Ok(ControlFlow::Continue(()))
        })
        .expect_err("contradictory frame length must fail before visiting");
    assert!(
        err3.to_string().contains("length mismatch"),
        "got: {err3:?}"
    );
    assert_eq!(visited3, 0);
    drop(sealed3);

    assert_eq!(ledger.used(), 0);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn cancel_during_write_and_refill_settles_ownership() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (dm, ledger) = governed_disk_manager(dir.path(), 4 << 20);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 << 20));
    let cancel = CancellationToken::new();

    // Cancel during write.
    let mut store = SpillStore::new(&dm, 2, 2, &pool).expect("open");
    store.write_block(0, &[1, 1], Some(&cancel)).expect("write");
    cancel.cancel();
    let err = store
        .write_block(0, &[2, 2], Some(&cancel))
        .expect_err("cancelled write must fail");
    assert!(err.to_string().contains("cancelled"));
    drop(store);
    assert_eq!(ledger.used(), 0);
    assert_eq!(pool.reserved(), 0);

    // Cancel during refill.
    let cancel2 = CancellationToken::new();
    let mut store2 = SpillStore::new(&dm, 2, 2, &pool).expect("open2");
    store2
        .write_block(0, &[10, 1, 20, 2], Some(&cancel2))
        .expect("write2");
    let sealed = store2.seal(Some(&cancel2)).expect("seal2");
    cancel2.cancel();
    let err2 = sealed
        .visit_partition_with_cancel(0, Some(&cancel2), &mut |_| Ok(ControlFlow::Continue(())))
        .expect_err("cancelled refill must fail");
    assert!(err2.to_string().contains("cancelled"));
    drop(sealed);
    assert_eq!(ledger.used(), 0);
    assert_eq!(pool.reserved(), 0);
}

/// Bursts of distinct keys that outgrow a tight grant move to disk, every key
/// comes back exactly once per burst, and a later cancelled spill settles both
/// the pool and the scratch ledger.
#[test]
fn burst_non_rle_scatter_spills_to_disk_and_recovers_all_keys() {
    use crate::engine::block_store::BlockStore;
    use crate::engine::t1::BlockSink as _;
    use crate::resources::memory::TrackedReservation;

    let dir = tempfile::tempdir().expect("tempdir");
    let (dm, ledger) = governed_disk_manager(dir.path(), 16 << 20);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 << 20));
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 10));
    let open = |cancel: Option<CancellationToken>| {
        BlockStore::new(8, 2, TrackedReservation::new("burst", &tight))
            .expect("store")
            .with_spill_manager(Arc::clone(&dm), Arc::clone(&pool), cancel)
    };
    let burst = |batch: u64| -> Vec<u64> { (0..64).flat_map(|i| [batch * 64 + i, 1]).collect() };

    let mut store = open(None);
    for batch in 0..800_u64 {
        store
            .flush_block((batch % 8) as u32, &burst(batch), 64)
            .expect("resident or spilled");
    }
    store.seal_spill().expect("seal");
    assert!(
        store
            .sealed_spill()
            .expect("excess bursts reach disk")
            .bytes_written()
            > 0
    );
    let mut seen = BTreeMap::new();
    for part in 0..8_u32 {
        store
            .visit_partition(part, &mut |words| {
                for rec in words.as_chunks::<2>().0 {
                    assert_eq!(rec[0] / 64 % 8, u64::from(part), "key left its partition");
                    *seen.entry(rec[0]).or_insert(0) += rec[1];
                }
                Ok(ControlFlow::Continue(()))
            })
            .expect("refill");
    }
    assert_eq!(seen.len(), 800 * 64);
    assert!(seen.values().all(|&n| n == 1));
    drop(store);
    assert_eq!(
        (tight.reserved(), pool.reserved(), ledger.used()),
        (0, 0, 0)
    );

    let cancel = CancellationToken::new();
    let mut store = open(Some(cancel.clone()));
    for batch in 0..800_u64 {
        store
            .flush_block((batch % 8) as u32, &burst(batch), 64)
            .expect("resident or spilled");
    }
    cancel.cancel();
    let err = (800..900_u64)
        .try_for_each(|batch| store.flush_block((batch % 8) as u32, &burst(batch), 64))
        .expect_err("a cancelled spill refuses further bursts");
    assert!(err.to_string().contains("cancelled"), "{err}");
    drop(store);
    assert_eq!(
        (tight.reserved(), pool.reserved(), ledger.used()),
        (0, 0, 0)
    );
}

/// Frame indexes run up to, and never reach, the value that ends a chain.
///
/// # Panics
///
/// Panics if a valid index is refused or an unusable one is returned.
#[test]
fn frame_index_stops_below_the_chain_end() {
    let last = NO_FRAME - 1;
    assert_eq!(next_frame_index(0).expect("first"), 0);
    assert_eq!(next_frame_index(last as usize).expect("last"), last);
    for frames in [NO_FRAME as usize, NO_FRAME as usize + 1] {
        let err = next_frame_index(frames).expect_err("no index is left");
        assert!(matches!(err, DataFusionError::Execution(_)), "{err}");
    }
}

/// Reading a partition back charges its buffers first: a refused charge
/// visits nothing and keeps nothing, and the same read succeeds later.
///
/// # Panics
///
/// Panics if the read is not refused, visits a record, or leaks its charge.
#[test]
fn refused_refill_buffers_visit_nothing() {
    const CAP: usize = 2 << 20;
    let dir = tempfile::tempdir().expect("tempdir");
    let (dm, _ledger) = governed_disk_manager(dir.path(), 4 << 20);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(CAP));
    let mut store = SpillStore::new(&dm, 2, 2, &pool).expect("open");
    store.write_block(1, &[10, 1, 20, 2], None).expect("write");
    let sealed = store.seal(None).expect("seal");
    let read = || {
        let mut words = Vec::new();
        sealed
            .visit_partition(1, &mut |block| {
                words.extend_from_slice(block);
                Ok(ControlFlow::Continue(()))
            })
            .map_err(|err| (err, words.len()))?;
        Ok(words)
    };

    let mut hog = TrackedReservation::new("hog", &pool);
    hog.sync_exact(CAP - pool.reserved() - SPILL_IO_BUF_BYTES)
        .expect("hog");
    let held = pool.reserved();
    let (err, visited) = read().expect_err("the word buffers do not fit");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "{err}"
    );
    assert_eq!((visited, pool.reserved()), (0, held));

    drop(hog);
    assert_eq!(read().expect("read"), [10, 1, 20, 2]);
    drop(sealed);
    assert_eq!(pool.reserved(), 0);
}

/// A frame naming another partition or record width fails before any record is
/// visited.
///
/// # Panics
///
/// Panics if a mismatched frame is read.
#[test]
fn frames_of_another_partition_or_width_fail_before_fold() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (dm, _ledger) = governed_disk_manager(dir.path(), 4 << 20);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 << 20));
    // Four words are four records of one word or two of two, so the payload
    // length alone cannot reveal the wrong width.
    for (offset, value, field) in [(4, 0_u32, "partition"), (8, 1, "record_words")] {
        let mut store = SpillStore::new(&dm, 2, 2, &pool).expect("open");
        store.write_block(1, &[10, 1, 20, 2], None).expect("write");
        let sealed = store.seal(None).expect("seal");
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(sealed.path())
            .expect("open for corruption");
        f.seek(SeekFrom::Start(offset)).expect("seek");
        f.write_all(&value.to_le_bytes()).expect("corrupt");
        if field == "record_words" {
            f.write_all(&4_u32.to_le_bytes()).expect("matching count");
        }
        let mut visited = 0_usize;
        let err = sealed
            .visit_partition(1, &mut |_| {
                visited += 1;
                Ok(ControlFlow::Continue(()))
            })
            .expect_err("a foreign frame is refused");
        assert!(matches!(err, DataFusionError::Execution(_)), "{err}");
        assert!(
            err.to_string().contains(&format!("{field} mismatch")),
            "{err}"
        );
        assert_eq!(visited, 0);
    }
    assert_eq!(pool.reserved(), 0);
}

/// Long partition frame chains refill in exact write order without per-refill
/// offset vector allocation, poll cancellation during seal and refill, and
/// reject out-of-bounds or cyclic frame links cleanly.
///
/// # Panics
///
/// Panics if write order, cancellation, corrupt-link detection, or pool
/// settlement fails.
#[test]
fn long_chain_refill_preserves_order_polls_cancel_and_rejects_corrupt_links() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (dm, ledger) = governed_disk_manager(dir.path(), 8 << 20);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let mut store = SpillStore::new(&dm, 2, 2, &pool).expect("open");
    let mut expected = Vec::new();
    for frame_idx in 0..64_u64 {
        let k = frame_idx * 10 + 1;
        let v = frame_idx * 10 + 2;
        store.write_block(0, &[k, v], None).expect("write");
        expected.push((k, v));
    }
    let sealed = store.seal(None).expect("seal");
    assert_eq!(sealed.frames_written(), 64);

    // Full write-order traversal.
    let mut got = Vec::new();
    sealed
        .visit_partition(0, &mut |words| {
            for &[k, v] in words.as_chunks::<2>().0 {
                got.push((k, v));
            }
            Ok(ControlFlow::Continue(()))
        })
        .expect("refill");
    assert_eq!(got, expected);

    // Mid-chain cancellation stops immediately.
    let cancel = CancellationToken::new();
    let mut visited = 0_usize;
    let err = sealed
        .visit_partition_with_cancel(0, Some(&cancel), &mut |_| {
            visited += 1;
            if visited == 3 {
                cancel.cancel();
            }
            Ok(ControlFlow::Continue(()))
        })
        .expect_err("cancelled refill must fail");
    assert!(err.to_string().contains("cancelled"), "{err}");
    assert_eq!(visited, 3);

    // Corrupt out-of-bounds link and cyclic link fail cleanly.
    let mut store_oob = SpillStore::new(&dm, 2, 2, &pool).expect("open oob");
    store_oob.write_block(0, &[1, 2], None).expect("write");
    store_oob.frame_index[0].1 = 999;
    let err_oob = store_oob
        .seal(None)
        .err()
        .expect("out-of-bounds link must fail in seal");
    assert!(
        err_oob
            .to_string()
            .contains("corrupt spill frame index link")
    );

    let mut store_cyc = SpillStore::new(&dm, 2, 2, &pool).expect("open cyc");
    store_cyc.write_block(0, &[1, 2], None).expect("write1");
    store_cyc.write_block(0, &[3, 4], None).expect("write2");
    store_cyc.frame_index[0].1 = 1;
    let err_cyc = store_cyc
        .seal(None)
        .err()
        .expect("cyclic link must fail in seal");
    assert!(
        err_cyc
            .to_string()
            .contains("corrupt spill frame index cycle")
    );

    drop(sealed);
    assert_eq!(ledger.used(), 0);
    assert_eq!(pool.reserved(), 0);
}
