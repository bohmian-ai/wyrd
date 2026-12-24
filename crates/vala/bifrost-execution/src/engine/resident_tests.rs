use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use arrow::array::{ArrayRef, Float64Array, UInt64Array};
use arrow::datatypes::DataType;
use arrow::record_batch::RecordBatch;
use datafusion::datasource::MemTable;
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use datafusion::prelude::{SessionConfig, SessionContext};

use super::*;
use crate::aggregate_exec::key_layout::{FixedKeySchema, KeyLayout};
use crate::engine::owner::{
    OwnerFold, TABLE_RETRIES, fill_threshold, fold_one_round_with_recovery,
    fold_one_round_with_recovery_observed,
};
use crate::engine::probe::{CountCandidates, FUSED_KERNELS, HitLayout, KernelId, TableProbe};
use crate::engine::region::{GroupKeyKind, OwnerPlan, OwnerRegion, ResultForm, TABLE_HDR_BYTES};
use crate::engine::t1::{MachineFacts, PARTITION_WIDE_MIN_BITS, T1, T1Plan};
use crate::engine::topk::{CancelFlag, CancelPoll};
use crate::engine::{FoldDesc, SlotKind, fold_record};

/// Where a fixture worker's records end up after ingest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Residency {
    /// Everything stays in `T1` storage (live slots, maybe chains).
    Resident,
    /// Pool flushes spilled some records; chains and live slots stay resident.
    Mixed,
    /// Every record is drained and flushed to the store before retention.
    Spilled,
}

/// Partitions of every fixture worker's `T1` (`4` bits).
const PARTS: u32 = 16;

/// Distinct fixture keys: more than the 1,024-slot fixture table holds, so
/// evictions fill chains, yet fewer than one 4,096-insert observe window,
/// so no fixture `T1` turns to bypass and drains its live slots.
const KEYS: u64 = 3_000;

/// Mixing multiplier spreading fixture keys over every partition.
const MIX: u64 = 0x9E37_79B9_7F4A_7C15;

/// A fixture key pushed thousands of extra times to skew one partition.
const HEAVY: u64 = 5_u64.wrapping_mul(MIX);

/// `KEYS` mixed keys, each pushed `reps` times in a row.
fn keys(reps: u64) -> impl Iterator<Item = u64> {
    (0..reps * KEYS).map(move |i| (i / reps).wrapping_mul(MIX))
}

/// `[key; kw][COUNT = 1]` rows for `keys`, deriving each further key word
/// from the first so word `0` alone identifies a key.
fn counted(kw: usize, keys: impl Iterator<Item = u64>) -> impl Iterator<Item = Vec<u64>> {
    keys.map(move |k| {
        std::iter::successors(Some(k), |w| Some(w.rotate_left(7)))
            .take(kw)
            .chain([1])
            .collect()
    })
}

/// Exact per-key multiplicity of `keys`.
fn tally(keys: impl Iterator<Item = u64>) -> BTreeMap<u64, u64> {
    keys.fold(BTreeMap::new(), |mut m, k| {
        *m.entry(k).or_insert(0) += 1;
        m
    })
}

/// `[key, COUNT(*)]` record layout.
///
/// # Errors
///
/// Returns the descriptor's rejection.
fn count_desc() -> DataFusionResult<RecordDesc> {
    RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false)
}

/// Pushes `rows` into a fresh worker `T1` of
/// `storage_bytes` opened under `plan` (which must pin its partition bits,
/// as phase plans do), drains and flushes everything when
/// `mode` is [`Residency::Spilled`], and retains the worker's partitions.
///
/// # Errors
///
/// Propagates a failed charge, open, push, or flush.
///
/// # Panics
///
/// Panics if the opened fanout differs from `plan`'s pinned bits.
fn ingest_with(
    pool: &Arc<dyn MemoryPool>,
    (desc, plan): (&RecordDesc, T1Plan),
    storage_bytes: usize,
    rows: impl Iterator<Item = Vec<u64>>,
    mode: Residency,
) -> DataFusionResult<WorkerPartitions> {
    let (store, guard, state) = push_worker(pool, (desc, plan), storage_bytes, rows, mode)?;
    WorkerPartitions::retain(store, guard, state, desc, &CancellationToken::new())
}

/// [`ingest_with`] stopped before retention: the worker's spilled store,
/// `T1` storage, and suspended state, its live slots still ungrouped.
///
/// # Errors
///
/// Propagates a failed charge, open, push, or flush.
///
/// # Panics
///
/// Panics if the opened fanout differs from `plan`'s pinned bits.
fn push_worker(
    pool: &Arc<dyn MemoryPool>,
    (desc, plan): (&RecordDesc, T1Plan),
    storage_bytes: usize,
    rows: impl Iterator<Item = Vec<u64>>,
    mode: Residency,
) -> DataFusionResult<(BlockStore, T1StorageGuard, T1State)> {
    let mut res = TrackedReservation::new("t1", pool);
    res.sync_exact(storage_bytes)?;
    let mut buf = vec![0_u64; storage_bytes / 8];
    let mut t1 = T1::try_open(&mut buf, desc, plan)?;
    let parts = t1.geometry().parts;
    let pinned = plan.pinned_partition_bits.map(|b| 1_usize << b);
    assert_eq!(Some(parts), pinned, "workers share pinned fanout");
    let mut store = BlockStore::new(parts, desc.words(), TrackedReservation::new("bs", pool))?;
    for row in rows {
        t1.push(&row, &mut store)?;
    }
    if mode == Residency::Spilled {
        t1.flush_and_drain(&mut store)?;
    }
    let state = t1.suspend();
    let guard = T1StorageGuard {
        buf,
        res,
        region: RegionDepot::governing(pool),
    };
    Ok((store, guard, state))
}

/// A [`PARTS`]-partition worker plan over a 1,024-slot table.
fn fixture_plan(desc: &RecordDesc) -> T1Plan {
    T1Plan {
        partition_bits: Some(4),
        pinned_partition_bits: Some(4),
        groups: 1,
        table_request_override: Some(1_024 * desc.bytes()),
        ..T1Plan::default()
    }
}

/// [`ingest_with`] at [`PARTS`] partitions, asserting where the records
/// landed: spilled store blocks, resident chains, and live table slots.
///
/// # Errors
///
/// Propagates a failed ingest.
///
/// # Panics
///
/// Panics if the residency does not match `mode`.
fn ingest(
    pool: &Arc<dyn MemoryPool>,
    desc: &RecordDesc,
    storage_bytes: usize,
    rows: impl Iterator<Item = Vec<u64>>,
    mode: Residency,
) -> DataFusionResult<WorkerPartitions> {
    let plan = fixture_plan(desc);
    let mut rows = rows.peekable();
    let pushed = rows.peek().is_some();
    let worker = ingest_with(pool, (desc, plan), storage_bytes, rows, mode)?;
    let spilled = (0..PARTS).any(|p| worker.store.estimated_records(p) > 0);
    let (chains, slots) = worker
        .resident
        .as_ref()
        .map_or((0, 0), |r| (r.state.buffered, r.state.len));
    let got = (spilled, slots > 0);
    let expected = match mode {
        _ if !pushed => (false, false),
        Residency::Resident => (false, true),
        Residency::Mixed => (true, true),
        Residency::Spilled => (true, false),
    };
    assert_eq!(got, expected, "{mode:?}");
    assert!(mode != Residency::Mixed || chains > 0, "mixed keeps chains");
    assert!(mode != Residency::Spilled || chains == 0, "spilled drains");
    Ok(worker)
}

/// Sums every visited record's trailing count by its first key word,
/// asserting a partition holding
/// records never estimates `0` (owners skip zero-estimate partitions).
///
/// # Errors
///
/// Propagates a failed visit.
///
/// # Panics
///
/// Panics if a non-empty partition estimates `0`.
fn fold_counts(input: &EnginePartitionInput<'_>) -> DataFusionResult<BTreeMap<u64, u64>> {
    let mut counts = BTreeMap::new();
    let w = input.desc.words();
    for p in 0..PARTS {
        let mut visited = 0;
        input.visit_partition(p, &mut |block| {
            for rec in block.chunks_exact(w) {
                *counts.entry(rec[0]).or_insert(0) += rec[w - 1];
                visited += 1;
            }
            Ok(ControlFlow::Continue(()))
        })?;
        assert!(
            visited == 0 || input.estimated_records(p) > 0,
            "partition {p}"
        );
    }
    Ok(counts)
}

/// Resident-only, mixed, and fully spilled workers of narrow and wide
/// records, with one heavily repeated key, read and owner-fold to the same
/// exact per-key counts alone and combined: no record is lost or
/// duplicated across the store, resident chains, and live table slots.
///
/// # Errors
///
/// Propagates a failed descriptor, ingest, visit, or fold.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn reset_1c_resident_mixed_spill_equivalence() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
    let cancel = CancelFlag::new(CancellationToken::new());
    let skewed = || keys(3).chain(std::iter::repeat_n(HEAVY, 5_000));
    let expected = tally(skewed());
    let tripled: BTreeMap<u64, u64> = expected.iter().map(|(&k, &c)| (k, 3 * c)).collect();
    for kw in [1, 3] {
        let desc = RecordDesc::try_new(kw, 1, &[SlotKind::Count], Some(0), false)?;
        let plan = count_owner_plan(&desc, 4, 16);
        let small = 2_048 * desc.bytes();
        let mut all = Vec::new();
        for (mode, bytes) in [
            (Residency::Resident, 8 << 20),
            (Residency::Mixed, small),
            (Residency::Spilled, small),
        ] {
            let one = [ingest(&pool, &desc, bytes, counted(kw, skewed()), mode)?];
            let input = EnginePartitionInput::new(&one, &desc, &cancel);
            assert_eq!(fold_counts(&input)?, expected, "kw={kw} {mode:?}");
            let folded = last_words(&owner_fold(&plan, &input, &pool)?.0);
            assert_eq!(folded, expected, "kw={kw} {mode:?} owner");
            all.extend(one);
        }
        let input = EnginePartitionInput::new(&all, &desc, &cancel);
        assert_eq!(fold_counts(&input)?, tripled, "kw={kw}");
        let folded = last_words(&owner_fold(&plan, &input, &pool)?.0);
        assert_eq!(folded, tripled, "kw={kw} owner");
    }
    assert_eq!(pool.reserved(), 0, "every T1 and store charge released");
    Ok(())
}

/// Retention drains nothing: every record a resident or mixed worker kept
/// in `T1` storage is lent to the owner in place, so the visited bytes
/// outside `T1` storage are exactly the blocks pool pressure spilled during
/// ingest, a resident-only worker spilled none, and the eligible
/// terminal-copy bytes are zero.
///
/// # Errors
///
/// Propagates a failed ingest or visit.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn reset_1c_terminal_copy_budget() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let desc = count_desc()?;
    let cancel = CancelFlag::new(CancellationToken::new());
    let rec_bytes = desc.bytes() as u64;
    for (mode, bytes) in [(Residency::Resident, 8 << 20), (Residency::Mixed, 32 << 10)] {
        let one = [ingest(&pool, &desc, bytes, counted(1, keys(2)), mode)?];
        let worker = &one[0];
        let spilled: u64 = (0..PARTS)
            .map(|p| worker.store.estimated_records(p) as u64 * rec_bytes)
            .sum();
        let t1 = worker
            .resident
            .as_ref()
            .map(|r| r.storage.buf.as_ptr_range());
        let (mut borrowed, mut outside) = (0_u64, 0_u64);
        let input = EnginePartitionInput::new(&one, &desc, &cancel);
        for p in 0..PARTS {
            input.visit_partition(p, &mut |block| {
                let bytes = 8 * block.len() as u64;
                if t1.as_ref().is_some_and(|r| r.contains(&block.as_ptr())) {
                    borrowed += bytes;
                } else {
                    outside += bytes;
                }
                Ok(ControlFlow::Continue(()))
            })?;
        }
        assert!(
            worker.resident_records() > 0,
            "{mode:?} keeps records resident"
        );
        assert_eq!(borrowed, worker.resident_records() * rec_bytes, "{mode:?}");
        assert_eq!(outside - spilled, 0, "{mode:?}: terminal-copy bytes");
        assert_eq!(spilled == 0, mode == Residency::Resident, "{mode:?}");
    }
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// A retained worker holds its `T1` storage, one record count per partition,
/// and its spilled blocks, and nothing its ingest used along the way.
///
/// # Errors
///
/// Propagates a failed ingest.
///
/// # Panics
///
/// Panics if the pool holds more or less than that.
#[test]
fn retained_worker_holds_exactly_its_live_bytes() -> DataFusionResult<()> {
    const STORAGE: usize = 256 << 10;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let desc = count_desc()?;
    for (mode, bytes, reps) in [
        (Residency::Resident, STORAGE, 1),
        (Residency::Mixed, 32 << 10, 8),
        (Residency::Spilled, STORAGE, 1),
    ] {
        let worker = ingest(&pool, &desc, bytes, counted(1, keys(reps)), mode)?;
        let resident = worker.resident.as_ref().map_or(0, |r| {
            assert_eq!(size_of_val(r.storage.buf.as_slice()), bytes, "{mode:?}");
            bytes + size_of_val(r.records.as_ref())
        });
        assert_eq!(resident > 0, mode != Residency::Spilled, "{mode:?}");
        assert_eq!(
            pool.reserved(),
            resident + worker.store.reserved_bytes(),
            "{mode:?}"
        );
        drop(worker);
        assert_eq!(pool.reserved(), 0, "{mode:?}");
    }
    Ok(())
}

/// A worker that ingested no records retains no `T1` and releases its
/// storage at once.
///
/// # Errors
///
/// Propagates a failed ingest or visit.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn empty_worker_releases_storage_at_retention() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let desc = count_desc()?;
    let worker = ingest(
        &pool,
        &desc,
        256 << 10,
        std::iter::empty(),
        Residency::Resident,
    )?;
    assert!(worker.resident.is_none());
    assert_eq!(pool.reserved(), 0);
    let cancel = CancelFlag::new(CancellationToken::new());
    let one = [worker];
    let input = EnginePartitionInput::new(&one, &desc, &cancel);
    assert!(fold_counts(&input)?.is_empty());
    Ok(())
}

/// A visitor's `Break` stops the walk across store, resident records, and
/// later workers, in either pass order.
///
/// # Errors
///
/// Propagates a failed ingest or visit.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn break_stops_across_store_resident_and_workers() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let desc = count_desc()?;
    let cancel = CancelFlag::new(CancellationToken::new());
    let workers = [
        ingest(
            &pool,
            &desc,
            32 << 10,
            counted(1, keys(1)),
            Residency::Mixed,
        )?,
        ingest(
            &pool,
            &desc,
            8 << 20,
            counted(1, keys(1)),
            Residency::Resident,
        )?,
    ];
    for oldest_first in [true, false] {
        let input = EnginePartitionInput {
            oldest_first,
            ..EnginePartitionInput::new(&workers, &desc, &cancel)
        };
        for stop_after in [1, 2, usize::MAX] {
            let mut blocks = 0_usize;
            input.visit_partition(0, &mut |_| {
                blocks += 1;
                Ok(if blocks >= stop_after {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            })?;
            if stop_after == usize::MAX {
                assert!(blocks > 2, "partition 0 spans several blocks");
            } else {
                assert_eq!(blocks, stop_after, "oldest_first={oldest_first}");
            }
        }
    }
    Ok(())
}

/// Resident traversal observes cancellation, and a cancelled visit leaves
/// the input readable for an exact retry.
///
/// # Errors
///
/// Propagates a failed ingest or retried visit.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn resident_walk_observes_cancellation_and_retries_exactly() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let desc = count_desc()?;
    let workers = [ingest(
        &pool,
        &desc,
        8 << 20,
        counted(1, keys(1)),
        Residency::Resident,
    )?];
    let cancelled = CancelFlag::new(CancellationToken::new());
    cancelled.token().cancel();
    let input = EnginePartitionInput::new(&workers, &desc, &cancelled);
    assert!(
        input
            .visit_partition(0, &mut |_| Ok(ControlFlow::Continue(())))
            .is_err()
    );

    let live = CancelFlag::new(CancellationToken::new());
    let retry = EnginePartitionInput::new(&workers, &desc, &live);
    let counts = fold_counts(&retry)?;
    assert_eq!(counts.len(), 3_000);
    assert!(counts.values().all(|&c| c == 1));
    drop(workers);
    assert_eq!(pool.reserved(), 0, "retained T1 released on drop");
    Ok(())
}

/// Per-shard inputs of one merge borrow its single [`CancelFlag`]: building
/// them, estimating, and visiting every partition spawns no watcher task,
/// and a cancel issued without yielding (so the watcher never ran) stops
/// the next partition visit at its boundary check.
///
/// # Errors
///
/// Propagates a failed ingest or live visit.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test(flavor = "current_thread")]
async fn shared_flag_spawns_no_watchers_and_sees_unyielded_cancel() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let desc = count_desc()?;
    let workers = [
        ingest(
            &pool,
            &desc,
            32 << 10,
            counted(1, keys(1)),
            Residency::Mixed,
        )?,
        ingest(
            &pool,
            &desc,
            8 << 20,
            counted(1, keys(1)),
            Residency::Resident,
        )?,
    ];
    let token = CancellationToken::new();
    let flag = CancelFlag::new(token.clone());
    let metrics = tokio::runtime::Handle::current().metrics();
    let alive = metrics.num_alive_tasks();
    let mut estimated = 0_usize;
    for shard in 0..workers.len() {
        let input = EnginePartitionInput::new(&workers[shard..=shard], &desc, &flag);
        for p in 0..PARTS {
            estimated += input.estimated_records(p);
            input.visit_partition(p, &mut |_| Ok(ControlFlow::Continue(())))?;
        }
    }
    assert_eq!(estimated, 2 * 3_000, "exact O(1) per-partition counts");
    assert_eq!(metrics.num_alive_tasks(), alive, "no per-shard watcher");
    token.cancel();
    assert!(flag.check_hot(1).is_ok(), "watcher has not run");
    let input = EnginePartitionInput::new(&workers, &desc, &flag);
    let visit = input.visit_partition(0, &mut |_| Ok(ControlFlow::Continue(())));
    assert!(visit.is_err(), "unyielded cancel seen at the boundary");
    Ok(())
}

/// Retention honours cancellation without yielding: a pre-cancelled token
/// fails retention and releases the worker's charges, a pre-cancelled flag
/// fails the first visit, and live-slot grouping polls mid-pass.
///
/// # Errors
///
/// Propagates a failed ingest or `T1` resume.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test(flavor = "current_thread")]
async fn retention_observes_cancel_without_yielding() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let desc = count_desc()?;
    let resident = || counted(1, keys(1));
    let plan = (&desc, fixture_plan(&desc));
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let (store, guard, state) = push_worker(&pool, plan, 8 << 20, resident(), Residency::Resident)?;
    let retained = WorkerPartitions::retain(store, guard, state, &desc, &cancelled);
    assert!(retained.is_err(), "pre-cancelled retention fails");
    assert_eq!(pool.reserved(), 0, "cancelled retention releases charges");

    let workers = [ingest(
        &pool,
        &desc,
        8 << 20,
        resident(),
        Residency::Resident,
    )?];
    let flag = CancelFlag::new(cancelled.clone());
    let input = EnginePartitionInput::new(&workers, &desc, &flag);
    assert!(
        input
            .visit_partition(0, &mut |_| Ok(ControlFlow::Continue(())))
            .is_err()
    );

    let (_, mut guard, state) = push_worker(&pool, plan, 8 << 20, resident(), Residency::Resident)?;
    let mut t1 = T1::resume(&mut guard.buf, &desc, state)?;
    let token = CancellationToken::new();
    let cap = state.geo.cap;
    let split = split_rows(&mut t1, 0..cap, &token, |_, row| {
        if row == cap / 2 {
            token.cancel();
        }
        true
    });
    assert!(split.is_err(), "grouping polls mid-pass");
    Ok(())
}

/// [`owner_fold`]'s emitted records by first key word, with the
/// `(retries or splits, splits)` the owner took.
type FoldRowsWithCounts = (BTreeMap<u64, Vec<u64>>, (u64, u64));

/// Folds every partition of `input` under `plan`, returning each emitted
/// record by its first key word and the `(retries or splits, splits)` the
/// owner took.
///
/// # Errors
///
/// Propagates a failed fold.
///
/// # Panics
///
/// Panics if the fold emits a key twice.
fn owner_fold(
    plan: &OwnerPlan,
    input: &EnginePartitionInput<'_>,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<FoldRowsWithCounts> {
    let parts: Vec<u32> = (0..1_u32 << plan.pbits).collect();
    let observed = (AtomicU64::new(0), AtomicU64::new(0));
    let mut got = BTreeMap::new();
    let w = plan.fold.record.words();
    fold_one_round_with_recovery_observed(
        "resident-owner",
        plan,
        input,
        &parts,
        (pool, input.cancel.token()),
        &observed,
        |out| {
            for rec in decode_runs(out.words(), w) {
                assert!(
                    got.insert(rec[0], rec.clone()).is_none(),
                    "key {} twice",
                    rec[0]
                );
            }
            Ok(())
        },
    )?;
    let counts = (
        observed.0.load(Ordering::Relaxed),
        observed.1.load(Ordering::Relaxed),
    );
    Ok((got, counts))
}

/// Each record's trailing word (its count) by key.
fn last_words(records: &BTreeMap<u64, Vec<u64>>) -> BTreeMap<u64, u64> {
    records
        .iter()
        .map(|(&k, r)| (k, r.last().copied().unwrap_or(0)))
        .collect()
}

/// [`PartitionInput`] over `inner` that may override its estimate and
/// records the records each visit delivered, in visit order.
struct CountingInput<'a> {
    /// Input read through.
    inner: &'a dyn PartitionInput,
    /// Record width in words.
    words: usize,
    /// Estimate reported instead of `inner`'s, when set.
    est: Option<usize>,
    /// Records delivered by each visit.
    visits: RefCell<Vec<usize>>,
}

impl PartitionInput for CountingInput<'_> {
    fn estimated_records(&self, partition: u32) -> usize {
        self.est
            .unwrap_or_else(|| self.inner.estimated_records(partition))
    }

    fn visit_partition(
        &self,
        partition: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        let mut n = 0;
        let res = self.inner.visit_partition(partition, &mut |block| {
            n += block.len() / self.words;
            visitor(block)
        });
        self.visits.borrow_mut().push(n);
        res
    }
}

/// Subdivision nodes `(est, groups, depth, reread)` in visit order.
type Nodes = Vec<(usize, usize, u8, u8)>;

/// Folds `parts` of `input` through one owner under `plan`, returning each
/// emitted record by its first key word and every subdivision node.
///
/// # Errors
///
/// Propagates a failed region open, fold, or finish.
///
/// # Panics
///
/// Panics if the fold emits a key twice.
fn observed_fold(
    plan: &OwnerPlan,
    input: &CountingInput<'_>,
    parts: Range<u32>,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<(BTreeMap<u64, Vec<u64>>, Nodes)> {
    let res = TrackedReservation::new("resident-observed", pool);
    let region = OwnerRegion::try_open(res, 256 << 10, plan)?;
    let mut fold = OwnerFold::try_open(plan.clone(), region, CancellationToken::new())?;
    let nodes = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&nodes);
    fold.set_sub_observer(move |e, g, d, r| seen.borrow_mut().push((e, g, d, r)));
    for p in parts {
        fold.fold_partition(p, input)?;
    }
    let mut got = BTreeMap::new();
    for rec in decode_runs(fold.finish()?.words(), plan.fold.record.words()) {
        assert!(
            got.insert(rec[0], rec.clone()).is_none(),
            "key {} twice",
            rec[0]
        );
    }
    Ok((got, nodes.take()))
}

/// `COUNT(*)` owner plan over `pbits` partitions with `groups` per owner.
fn count_owner_plan(desc: &RecordDesc, pbits: u8, groups: usize) -> OwnerPlan {
    OwnerPlan {
        fold: FoldDesc::ordinary(desc.clone()),
        group_key: GroupKeyKind::UnsignedInt,
        groups,
        rows: None,
        pbits,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    }
}

/// An owner capped at a 64-slot table overflows on every partition of a
/// skewed mixed and resident input and splits eight ways: each node rereads
/// the partition once, only nodes that filled stop early, every completed
/// replay delivers each of the partition's records exactly once, and the
/// leaves fold exact counts.
///
/// # Errors
///
/// Propagates a failed ingest or fold.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn reset_1c_subdivision_replay() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
    let desc = count_desc()?;
    let cancel = CancelFlag::new(CancellationToken::new());
    let skewed = || keys(2).chain(std::iter::repeat_n(HEAVY, 3_000));
    let workers = [
        ingest(
            &pool,
            &desc,
            32 << 10,
            counted(1, skewed()),
            Residency::Mixed,
        )?,
        ingest(
            &pool,
            &desc,
            8 << 20,
            counted(1, skewed()),
            Residency::Resident,
        )?,
    ];
    let resident = EnginePartitionInput::new(&workers, &desc, &cancel);
    let mut plan = count_owner_plan(&desc, 4, 16);
    plan.table_cap_override = Some(TABLE_HDR_BYTES + 64 * 16);
    let mut got = BTreeMap::new();
    for p in 0..PARTS {
        let input = CountingInput {
            inner: &resident,
            words: desc.words(),
            est: None,
            visits: RefCell::default(),
        };
        let (out, nodes) = observed_fold(&plan, &input, p..p + 1, &pool)?;
        let visits = input.visits.take();
        let records = visits.iter().copied().max().unwrap_or(0);
        let children = nodes.iter().filter(|n| n.2 > 0 && n.3 == 0).count();
        let rereads = nodes.iter().filter(|n| n.3 > 0).count();
        assert!(
            children > 0 && children % 8 == 0,
            "partition {p} splits eight ways"
        );
        assert_eq!(
            visits.len(),
            nodes.len(),
            "partition {p}: one replay per node"
        );
        let stopped = visits.iter().filter(|&&v| v < records).count();
        assert_eq!(
            stopped,
            children / 8 + rereads,
            "partition {p}: only full nodes stop"
        );
        for (k, rec) in out {
            assert!(got.insert(k, rec[1]).is_none(), "key {k} in two partitions");
        }
    }
    let doubled: BTreeMap<u64, u64> = tally(skewed()).iter().map(|(&k, &c)| (k, 2 * c)).collect();
    assert_eq!(got, doubled);
    drop(workers);
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// A partition whose 64-slot table fills under a grant clamp follows the
/// reference saturation recovery: with `groups < est` it rereads once at
/// the same depth with `groups = est` although both sizes clamp to the
/// same capacity, then splits eight ways with child estimate
/// `max(est / 8 + 1, n / 8 + 1)` and child groups `n / 8 + 1`; with
/// `groups == est` it splits without retrying. The production
/// [`TABLE_RETRIES`] counter counts exactly the one retry. Visits, route
/// depth, and the folded counts match in both cases.
///
/// # Errors
///
/// Propagates a failed ingest or fold.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn reset_1c_grant_clamped_retry() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let desc = count_desc()?;
    let cancel = CancelFlag::new(CancellationToken::new());
    let one = [ingest(
        &pool,
        &desc,
        8 << 20,
        counted(1, keys(1)),
        Residency::Resident,
    )?];
    let resident = EnginePartitionInput::new(&one, &desc, &cancel);
    let mut part0 = BTreeMap::new();
    resident.visit_partition(0, &mut |block| {
        part0.extend(block.as_chunks::<2>().0.iter().map(|r| (r[0], r[1])));
        Ok(ControlFlow::Continue(()))
    })?;
    let records = part0.len();
    let mut plan = count_owner_plan(&desc, 4, 16);
    plan.table_cap_override = Some(TABLE_HDR_BYTES + 64 * 16);
    let child_groups = fill_threshold(64) / 8 + 1;
    assert!(
        records > fill_threshold(64),
        "partition 0 overflows the table"
    );
    // Root groups are `min(est, 1 MiB / 16 B)`; both clamp to 64 slots.
    for (est, root_groups, retry) in [(100_000, 65_536, true), (65_536, 65_536, false)] {
        let input = CountingInput {
            inner: &resident,
            words: desc.words(),
            est: Some(est),
            visits: RefCell::default(),
        };
        let retries = TABLE_RETRIES.load(Ordering::Relaxed);
        let (out, nodes) = observed_fold(&plan, &input, 0..1, &pool)?;
        let counted = TABLE_RETRIES.load(Ordering::Relaxed) - retries;
        assert_eq!(counted, u64::from(retry), "est={est}: retry counter");
        let mut want = vec![(est, root_groups, 0, 0)];
        if retry {
            want.push((est, est, 0, 1));
        }
        want.extend([((est / 8 + 1).max(child_groups), child_groups, 1, 0); 8]);
        assert_eq!(nodes, want, "est={est}");
        let visits = input.visits.take();
        let (full, leaves) = visits.split_at(want.len() - 8);
        assert!(full.iter().all(|&v| v < records), "est={est}: {visits:?}");
        assert!(
            leaves.iter().all(|&v| v == records),
            "est={est}: {visits:?}"
        );
        assert_eq!(last_words(&out), part0, "est={est}");
    }
    Ok(())
}

/// Folds `block` into a fresh 64-slot table at subdivision `depth`
/// (sub-partition zero) with one `visit_block` call per `chunk` words
/// (stopping when the table fills),
/// returning the table and `[processed, ops, observed_n, table_len,
/// filled]`.
///
/// # Errors
///
/// Propagates a failed probe.
fn probe_progress(
    desc: &RecordDesc,
    depth: u8,
    block: &[u64],
    chunk: usize,
) -> DataFusionResult<(Vec<u64>, [usize; 5])> {
    let cap = 64;
    let cancel = CancelFlag::new(CancellationToken::new());
    let mut table = vec![0_u64; cap * desc.words()];
    let mut probe = TableProbe {
        table: &mut table,
        desc,
        cancel: &cancel,
        cap,
        full_at: fill_threshold(cap),
        used_bits: 0,
        pbits: 0,
        depth,
        sub: 0,
        pure_dedup: false,
        table_len: 0,
        observed_n: 0,
        filled: false,
        processed: 0,
        ops: 0,
        compact_2x4_blocks: 0,
        compact_2x4_records: 0,
        cand: CountCandidates::none(),
    };
    for b in block.chunks(chunk.max(1)) {
        if probe.visit_block(b)?.is_break() {
            break;
        }
    }
    let p = &probe;
    let stats = [
        p.processed,
        p.ops,
        p.observed_n,
        p.table_len,
        usize::from(p.filled),
    ];
    Ok((table, stats))
}

/// The seeded 16-entry prefetch ring folds a block exactly as one-record
/// blocks do, on the fused `CountRep` `4x6` count/min-code kernel and on
/// the pipelined fallback loop the five-key `COUNT`/`AVG` layout takes (no
/// fused kernel admits it): `n` record iterations, the same probe visits,
/// updates, and table around the ring's seeding boundary and with repeated
/// keys. A table that fills stops on the same record, having hashed the 16
/// records past it into the ring, also at depth one where only one record
/// in eight routes to the table: the ring advances per input record, before
/// routing, not per kept record.
///
/// # Errors
///
/// Propagates a failed descriptor or probe.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn reset_1c_seeded_probe_progression() -> DataFusionResult<()> {
    let min_code = [SlotKind::Count, SlotKind::MinCode];
    let avg = [SlotKind::Count, SlotKind::AvgF64];
    for (desc, kernel) in [
        (
            RecordDesc::try_new(4, 4, &min_code, Some(0), false)?,
            Some((HitLayout::CountRep, 4, 6)),
        ),
        (RecordDesc::try_new(5, 5, &avg, Some(0), false)?, None),
    ] {
        let kw = desc.key_words;
        let row = |i: u64, distinct: u64| -> Vec<u64> {
            let k = i % distinct;
            let tail = if desc.words() - kw == 2 {
                vec![1, i]
            } else {
                vec![1, (i as f64 * 0.5).to_bits(), 1]
            };
            [k, k + 1, k ^ 0x1F, k * 9, k + 3][..kw]
                .iter()
                .copied()
                .chain(tail)
                .collect()
        };
        for (depth, n, distinct) in [
            (0, 0, 1),
            (0, 1, 1),
            (0, 15, 23),
            (0, 16, 23),
            (0, 17, 23),
            (0, 200, 23),
            (0, 200, 200),
            (1, 1000, 1000),
        ] {
            let block: Vec<u64> = (0..n as u64).flat_map(|i| row(i, distinct)).collect();
            let (seeded, got) = probe_progress(&desc, depth, &block, block.len())?;
            let (single, want) = probe_progress(&desc, depth, &block, desc.words())?;
            let case = format!("kw={kw} depth={depth} n={n} distinct={distinct}");
            assert_eq!(seeded, single, "{case}: table");
            assert!(depth == 0 || got[4] == 1, "{case}: sparse saturation");
            if got[4] == 0 {
                assert_eq!(got, want, "{case}");
                assert_eq!([got[0], got[2]], [n; 2], "{case}: n iterations and updates");
            } else {
                assert_eq!(got[1..], want[1..], "{case}: fill");
                assert_eq!(got[0], (want[0] + 16).min(n), "{case}: ring lookahead");
            }
        }
        let ran = fused_blocks(&desc);
        let fused = matches!(ran.as_slice(), [(id, b)] if Some(*id) == kernel && *b > 0);
        assert!(
            fused || (kernel.is_none() && ran.is_empty()),
            "kw={kw}: {ran:?}"
        );
    }
    Ok(())
}

/// Fused kernel instances that folded blocks for `desc` in this process,
/// with their block counts.
fn fused_blocks(desc: &RecordDesc) -> Vec<(KernelId, usize)> {
    let seen = FUSED_KERNELS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    seen.iter()
        .filter(|(_, d, _)| d == desc)
        .map(|(id, _, blocks)| (*id, *blocks))
        .collect()
}

/// Folds every record `input` delivers with the generic [`fold_record`],
/// per key in delivery order, starting from the key's first record.
///
/// # Errors
///
/// Propagates a failed visit or fold.
fn generic_fold(input: &EnginePartitionInput<'_>) -> DataFusionResult<BTreeMap<u64, Vec<u64>>> {
    let mut out: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for p in 0..PARTS {
        input.visit_partition(p, &mut |block| {
            for rec in block.chunks_exact(input.desc.words()) {
                match out.get_mut(&rec[0]) {
                    Some(dst) => fold_record(input.desc, dst, rec)?,
                    None => {
                        out.insert(rec[0], rec.to_vec());
                    }
                }
            }
            Ok(ControlFlow::Continue(()))
        })?;
    }
    Ok(out)
}

/// Per-key `AVG(v)` over three resident, mixed, or fully spilled Float64
/// workers whose values cancel only in sequence (`(1e16 + 1) - 1e16 == 0`
/// but `(1e16 - 1e16) + 1 == 1`, rotated per key) folds on the fused
/// `AvgCount` `1x6` kernel to the generic [`fold_record`] over the same
/// record stream word for word: sums stay Float64, added in worker order,
/// and divide by the integer count to DataFusion's `AVG` bit for bit.
///
/// # Errors
///
/// Propagates a failed descriptor, ingest, fold, or DataFusion query.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test]
async fn reset_1c_float64_avg_order() -> DataFusionResult<()> {
    const SEQ: [f64; 3] = [1.0e16, 1.0, -1.0e16];
    let reassociated = (SEQ[0] + SEQ[2]) + SEQ[1];
    assert_eq!([(SEQ[0] + SEQ[1]) + SEQ[2], reassociated], [0.0, 1.0]);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::AvgF64, SlotKind::Count], None, true)?;
    let cancel = CancelFlag::new(CancellationToken::new());
    let value = |w: usize, i: usize| SEQ[(w + i) % 3];
    let rows = |w: usize| {
        keys(1)
            .enumerate()
            .map(move |(i, k)| vec![k, value(w, i).to_bits(), 1, 1, 1, 0b111])
    };
    let ks = (0..3).flat_map(|_| keys(1));
    let vs = (0..3).flat_map(|w| keys(1).enumerate().map(move |(i, _)| value(w, i)));
    let batch = RecordBatch::try_from_iter([
        ("k", Arc::new(UInt64Array::from_iter_values(ks)) as ArrayRef),
        (
            "v",
            Arc::new(Float64Array::from_iter_values(vs)) as ArrayRef,
        ),
    ])?;
    let ctx = SessionContext::new();
    ctx.register_batch("t", batch)?;
    let mut want = BTreeMap::new();
    for b in ctx
        .sql("SELECT k, AVG(v) FROM t GROUP BY k")
        .await?
        .collect()
        .await?
    {
        let k = b.column(0).as_any().downcast_ref::<UInt64Array>();
        let v = b.column(1).as_any().downcast_ref::<Float64Array>();
        let (Some(k), Some(v)) = (k, v) else {
            return Err(DataFusionError::Internal(
                "unexpected AVG schema".to_owned(),
            ));
        };
        want.extend(
            k.values()
                .iter()
                .zip(v.values())
                .map(|(&k, v)| (k, v.to_bits())),
        );
    }
    let plan = count_owner_plan(&desc, 4, 16);
    for (mode, bytes) in [
        (Residency::Resident, 8 << 20),
        (Residency::Mixed, 2_048 * desc.bytes()),
        (Residency::Spilled, 2_048 * desc.bytes()),
    ] {
        let workers = (0..3)
            .map(|w| ingest(&pool, &desc, bytes, rows(w), mode))
            .collect::<DataFusionResult<Vec<_>>>()?;
        let input = EnginePartitionInput::new(&workers, &desc, &cancel);
        let got = owner_fold(&plan, &input, &pool)?.0;
        assert_eq!(
            got,
            generic_fold(&input)?,
            "{mode:?}: fused vs generic fold"
        );
        let avg = |r: &Vec<u64>| (f64::from_bits(r[1]) / r[2] as f64).to_bits();
        let got: BTreeMap<u64, u64> = got.iter().map(|(&k, r)| (k, avg(r))).collect();
        assert_eq!(got, want, "{mode:?}: DataFusion AVG");
    }
    let ran = fused_blocks(&desc);
    assert!(
        matches!(ran.as_slice(), [((HitLayout::AvgCount, 1, 6), b)] if *b > 0),
        "{ran:?}"
    );
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// One key's Float64 `AVG` whose first two values a worker spilled as
/// separate records (`1e16`, then `1`) and whose last (`-1e16`) stayed
/// resident folds in ingest order on the owner and the generic fold, to
/// DataFusion's `AVG` over the same values arriving in that order bit for
/// bit (`0`); reading the resident tail first would give `1/3`.
///
/// # Errors
///
/// Propagates a failed descriptor, ingest, fold, or DataFusion query.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test]
async fn reset_1c_float64_avg_asymmetric_spill() -> DataFusionResult<()> {
    const SEQ: [f64; 3] = [1.0e16, 1.0, -1.0e16];
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::AvgF64, SlotKind::Count], None, true)?;
    let cancel = CancelFlag::new(CancellationToken::new());
    let plan = T1Plan {
        partition_bits: Some(4),
        pinned_partition_bits: Some(4),
        groups: 1,
        table_request_override: Some(1_024 * desc.bytes()),
        ..T1Plan::default()
    };
    let bytes = 8 << 20;
    let mut res = TrackedReservation::new("t1", &pool);
    res.sync_exact(bytes)?;
    let mut buf = vec![0_u64; bytes / 8];
    let mut t1 = T1::try_open(&mut buf, &desc, plan)?;
    let parts = t1.geometry().parts;
    let mut store = BlockStore::new(parts, desc.words(), TrackedReservation::new("bs", &pool))?;
    for (i, v) in SEQ.iter().enumerate() {
        t1.push(&[HEAVY, v.to_bits(), 1, 1, 1, 0b111], &mut store)?;
        if i + 1 < SEQ.len() {
            t1.flush_and_drain(&mut store)?;
        }
    }
    let state = t1.suspend();
    let region = RegionDepot::governing(&pool);
    let workers = [WorkerPartitions::retain(
        store,
        T1StorageGuard { buf, res, region },
        state,
        &desc,
        cancel.token(),
    )?];
    assert_eq!(workers[0].store.total_records(), 2, "two spilled records");
    assert_eq!(workers[0].resident_records(), 1, "one resident record");

    // One row per batch on one partition: DataFusion folds batches in
    // arrival order, while a single batch would sum in SIMD lanes.
    let arrivals = SEQ.map(|v| {
        RecordBatch::try_from_iter([("v", Arc::new(Float64Array::from(vec![v])) as ArrayRef)])
    });
    let arrivals = arrivals.into_iter().collect::<Result<Vec<_>, _>>()?;
    let table = MemTable::try_new(arrivals[0].schema(), vec![arrivals])?;
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(1));
    ctx.register_table("t", Arc::new(table))?;
    let out = ctx.sql("SELECT AVG(v) FROM t").await?.collect().await?;
    let want = out[0]
        .column(0)
        .as_any()
        .downcast_ref::<Float64Array>()
        .map(|a| a.value(0).to_bits());
    assert_eq!(want, Some(0.0_f64.to_bits()), "DataFusion AVG");

    let avg = |r: &Vec<u64>| (f64::from_bits(r[1]) / r[2] as f64).to_bits();
    let input = EnginePartitionInput::new(&workers, &desc, &cancel);
    let owner = owner_fold(&count_owner_plan(&desc, 4, 16), &input, &pool)?.0;
    assert_eq!(owner.get(&HEAVY).map(avg), want, "owner fold");
    assert_eq!(
        generic_fold(&input)?.get(&HEAVY).map(avg),
        want,
        "generic fold"
    );
    let resident_first = EnginePartitionInput {
        oldest_first: false,
        ..input
    };
    let reordered = generic_fold(&resident_first)?.get(&HEAVY).map(avg);
    assert_eq!(reordered, Some((1.0_f64 / 3.0).to_bits()), "order matters");
    drop(owner);
    drop(workers);
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// [`PartitionInput`] that cancels `token` on its `after`-th visit.
struct CancelOnVisit<'a> {
    /// Input read through.
    inner: &'a dyn PartitionInput,
    /// Token cancelled once `visits` reaches `after`.
    token: &'a CancellationToken,
    /// Visit that cancels.
    after: usize,
    /// Visits so far.
    visits: std::cell::Cell<usize>,
}

impl PartitionInput for CancelOnVisit<'_> {
    fn estimated_records(&self, partition: u32) -> usize {
        self.inner.estimated_records(partition)
    }

    fn visit_partition(
        &self,
        partition: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        self.visits.set(self.visits.get() + 1);
        if self.visits.get() == self.after {
            self.token.cancel();
        }
        self.inner.visit_partition(partition, visitor)
    }
}

/// Cancelling an owner fold midway over resident and mixed workers fails
/// the fold, releases the owner region and every partial output, leaves
/// the workers' guards as the only charges, and dropping the workers
/// returns the pool to zero.
///
/// # Errors
///
/// Propagates a failed ingest.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn reset_1c_owner_cancel_release() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
    let desc = count_desc()?;
    let cancel = CancellationToken::new();
    let workers = [
        ingest(
            &pool,
            &desc,
            32 << 10,
            counted(1, keys(2)),
            Residency::Mixed,
        )?,
        ingest(
            &pool,
            &desc,
            8 << 20,
            counted(1, keys(2)),
            Residency::Resident,
        )?,
    ];
    let guards = pool.reserved();
    assert!(guards > 0, "workers hold their T1 and store charges");
    let flag = CancelFlag::new(cancel.clone());
    let resident = EnginePartitionInput::new(&workers, &desc, &flag);
    let input = CancelOnVisit {
        inner: &resident,
        token: &cancel,
        after: 5,
        visits: std::cell::Cell::new(0),
    };
    let plan = count_owner_plan(&desc, 4, 16);
    let parts: Vec<u32> = (0..PARTS).collect();
    let mut partial = Vec::new();
    let res = fold_one_round_with_recovery(
        "resident-cancel",
        &plan,
        &input,
        &parts,
        &pool,
        &cancel,
        |out| {
            partial.push(out);
            Ok(())
        },
    );
    let Err(err) = res else {
        return Err(DataFusionError::Internal(
            "cancelled fold succeeded".to_owned(),
        ));
    };
    assert!(err.to_string().contains("cancel"), "{err}");
    assert!(input.visits.get() >= 5 && input.visits.get() < PARTS as usize);
    drop(partial);
    assert_eq!(
        pool.reserved(),
        guards,
        "owner region and partial output released"
    );
    drop(workers);
    assert_eq!(pool.reserved(), 0, "worker guards released");
    Ok(())
}

/// Fifteen 1M-row files (15M rows) grouped by a non-null `Int16` key plan
/// only the wide-worker floor of partitions, fewer than an `Int64` key, and
/// both keep every planned partition inside the slice; an owner then
/// folds the `Int16` key's full 65,536-group domain, resident in a worker
/// `T1` at the reduced fanout, with zero retries or splits.
///
/// # Errors
///
/// Propagates a failed key schema, plan, ingest, or fold.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn low_ndv_fixed_key_plans_fewer_partitions_and_folds_without_recovery() -> DataFusionResult<()> {
    let rows = 15 * 1_000_000;
    let desc = count_desc()?;
    let facts = MachineFacts::with_l2(Some(512 << 10));
    let groups = |dt| -> DataFusionResult<u64> {
        let schema = FixedKeySchema::try_new(&[(0, dt, false)], 64, false)
            .ok_or_else(|| DataFusionError::Internal("fixed key schema".to_owned()))?;
        Ok(crate::aggregate_exec::ingest::estimate_groups(
            &KeyLayout::FixedU64(schema),
            rows,
        ))
    };
    let plan = |groups| T1Plan::plan_phase(&desc, rows, groups, 32, 1 << 30, facts);
    let (low_groups, high_groups) = (groups(DataType::Int16)?, groups(DataType::Int64)?);
    let (low, high) = (plan(low_groups)?, plan(high_groups)?);
    assert_eq!((low_groups, high_groups), (1 << 16, rows / 4));
    assert_eq!(low.common_pbits, PARTITION_WIDE_MIN_BITS);
    assert!(low.common_pbits < high.common_pbits);
    for (g, p) in [(low_groups, &low), (high_groups, &high)] {
        let per_part = (g * desc.bytes() as u64) >> p.common_pbits;
        assert!(per_part <= facts.partition_slice_bytes as u64, "{per_part}");
    }

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 30));
    let cancel = CancelFlag::new(CancellationToken::new());
    let keys = (0..4_u64 << 16).map(|i| (i & 0xFFFF).wrapping_mul(MIX));
    let one = [ingest_with(
        &pool,
        (&desc, low.t1_plan),
        low.worker_storage_bytes,
        counted(1, keys),
        Residency::Resident,
    )?];
    assert!(one[0].resident_records() > 0);
    let input = EnginePartitionInput::new(&one, &desc, &cancel);
    let parts = 1_u32 << low.common_pbits;
    let records: usize = (0..parts).map(|p| input.estimated_records(p)).sum();
    let owner = count_owner_plan(&desc, low.common_pbits, (records / 4).max(16));
    let (got, recoveries) = owner_fold(&owner, &input, &pool)?;
    assert_eq!(recoveries, (0, 0), "low-NDV owner folds without recovery");
    assert_eq!(got.len(), 1 << 16);
    assert!(got.values().all(|r| r[1] == 4));
    Ok(())
}

/// Decodes the `w`-word records of an owner `Runs` output.
///
/// # Panics
///
/// Panics if `words` is shorter than its run directory claims.
fn decode_runs(words: &[u64], w: usize) -> Vec<Vec<u64>> {
    use crate::engine::topk::unpack_u32_pair;
    let (_, nruns) = unpack_u32_pair(words[1]);
    let mut out = Vec::new();
    for r in 0..nruns as usize {
        let (off_b, cnt) = unpack_u32_pair(words[crate::engine::region::RUN_DIR_OFF / 8 + r]);
        let base = off_b as usize / 8;
        out.extend(
            words[base..base + w * cnt as usize]
                .chunks_exact(w)
                .map(<[u64]>::to_vec),
        );
    }
    out
}

/// [`EnginePartitionInput::new`] reads counts and integer layouts resident
/// first, and floating sums and averages in ingest order.
///
/// # Errors
///
/// Propagates a rejected descriptor.
///
/// # Panics
///
/// Panics when a count layout reads in ingest order or a floating layout
/// reads resident first.
#[test]
fn new_reads_float_layouts_in_ingest_order() -> DataFusionResult<()> {
    let cancel = CancelFlag::new(CancellationToken::new());
    let count = count_desc()?;
    assert!(!EnginePartitionInput::new(&[], &count, &cancel).oldest_first);
    for kind in [SlotKind::SumF32, SlotKind::SumF64, SlotKind::AvgF64] {
        let float = RecordDesc::try_new(1, 1, &[kind, SlotKind::Count], None, false)?;
        assert!(
            EnginePartitionInput::new(&[], &float, &cancel).oldest_first,
            "{kind:?}"
        );
    }
    Ok(())
}

/// Oldest first reads each worker's spilled blocks, then its resident
/// records, before the next worker starts; otherwise every worker's
/// resident records precede every spilled block.
///
/// # Errors
///
/// Propagates a failed ingest or visit.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn passes_follow_fold_order() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let desc = count_desc()?;
    let cancel = CancelFlag::new(CancellationToken::new());
    let mixed = || {
        ingest(
            &pool,
            &desc,
            32 << 10,
            counted(1, keys(1)),
            Residency::Mixed,
        )
    };
    let workers = [mixed()?, mixed()?];
    let (mut spilled, mut resident) = (Vec::new(), Vec::new());
    for worker in &workers {
        let (mut s, mut r) = (Vec::new(), Vec::new());
        worker.store.visit_partition(0, &mut |b: &[u64]| {
            s.push(b.as_ptr());
            Ok(ControlFlow::Continue(()))
        })?;
        let flow = worker.visit_resident(0, &desc, &mut || Ok(()), &mut |b| {
            r.push(b.as_ptr());
            Ok(ControlFlow::Continue(()))
        })?;
        assert!(flow.is_continue(), "a continuing visitor walks every block");
        assert!(
            !s.is_empty() && !r.is_empty(),
            "both tiers hold partition 0"
        );
        spilled.push(s);
        resident.push(r);
    }
    let ingest_order: Vec<_> = (0..workers.len())
        .flat_map(|w| spilled[w].iter().chain(&resident[w]).copied())
        .collect();
    let resident_first: Vec<_> = resident.iter().chain(&spilled).flatten().copied().collect();
    for (oldest_first, want) in [(true, ingest_order), (false, resident_first)] {
        let input = EnginePartitionInput {
            oldest_first,
            ..EnginePartitionInput::new(&workers, &desc, &cancel)
        };
        let mut seen = Vec::new();
        input.visit_partition(0, &mut |block| {
            seen.push(block.as_ptr());
            Ok(ControlFlow::Continue(()))
        })?;
        assert_eq!(seen, want, "oldest_first={oldest_first}");
    }
    Ok(())
}

/// Every partition's records, sorted, as `input` reads them.
///
/// # Errors
///
/// Propagates a failed visit.
fn sorted_partitions(input: &EnginePartitionInput<'_>) -> DataFusionResult<Vec<Vec<Vec<u64>>>> {
    let w = input.desc.words();
    let mut parts = vec![Vec::new(); PARTS as usize];
    for (p, recs) in (0..PARTS).zip(&mut parts) {
        input.visit_partition(p, &mut |b| {
            recs.extend(b.chunks_exact(w).map(<[u64]>::to_vec));
            Ok(ControlFlow::Continue(()))
        })?;
        recs.sort_unstable();
    }
    Ok(parts)
}

/// Sparse (listed) and dense (overflowed) tables, resident or spilling, two
/// workers one of which is skewed, read exactly the per-partition records
/// the ungrouped `T1View` walk reads before retention, estimate them
/// exactly, and a cancelled walk retries to the same result.
///
/// # Errors
///
/// Propagates a failed ingest or visit.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn grouped_live_slots_match_ungrouped_walk() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
    let desc = count_desc()?;
    let live = CancelFlag::new(CancellationToken::new());
    let small = 2_048 * desc.bytes();
    for (n, bytes, mode) in [
        (100, 8 << 20, Residency::Resident),
        (KEYS, 8 << 20, Residency::Resident),
        (KEYS, small, Residency::Mixed),
    ] {
        let (mut workers, mut want) = (Vec::new(), vec![Vec::new(); PARTS as usize]);
        for skew in [0, 5_000] {
            let ks = (0..n).map(|i| i.wrapping_mul(MIX));
            let rows = counted(1, ks.chain(std::iter::repeat_n(HEAVY, skew)));
            let (store, guard, state) =
                push_worker(&pool, (&desc, fixture_plan(&desc)), bytes, rows, mode)?;
            assert_eq!(
                state.opened == OPENED_OVER,
                n == KEYS,
                "n={n} list overflow"
            );
            let view = T1View::from_state(&guard.buf, &desc, &state)?;
            for (p, recs) in (0..PARTS).zip(&mut want) {
                let mut push = |b: &[u64]| {
                    recs.extend(b.chunks_exact(desc.words()).map(<[u64]>::to_vec));
                    Ok(ControlFlow::Continue(()))
                };
                store.visit_partition(p, &mut push)?;
                view.visit_partition(p, &mut CancelPoll::with_flag(&live, 0), &mut push)?;
                recs.sort_unstable();
            }
            workers.push(WorkerPartitions::retain(
                store,
                guard,
                state,
                &desc,
                live.token(),
            )?);
        }
        let cancelled = CancelFlag::new(CancellationToken::new());
        cancelled.token().cancel();
        let input = EnginePartitionInput::new(&workers, &desc, &cancelled);
        assert!(
            input
                .visit_partition(0, &mut |_| Ok(ControlFlow::Continue(())))
                .is_err()
        );
        let retry = EnginePartitionInput::new(&workers, &desc, &live);
        assert_eq!(sorted_partitions(&retry)?, want, "n={n} {mode:?}");
        for (p, recs) in (0..PARTS).zip(&want) {
            assert_eq!(
                retry.estimated_records(p),
                recs.len(),
                "n={n} p={p} estimate"
            );
        }
    }
    assert_eq!(pool.reserved(), 0, "every T1 and store charge released");
    Ok(())
}

/// A complete traversal of every partition, including out-of-range ones,
/// reads each grouped live slot exactly once: the live slices tile table
/// rows `0..len` in partition order with at most one slice per partition,
/// so the walk is `O(live slots)`, not `O(partitions * live slots)`.
///
/// # Errors
///
/// Propagates a failed ingest or visit.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn full_traversal_reads_each_live_slot_once() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let desc = count_desc()?;
    for n in [100, KEYS] {
        let rows = counted(1, (0..n).map(|i| i.wrapping_mul(MIX)));
        let worker = ingest(&pool, &desc, 8 << 20, rows, Residency::Resident)?;
        let r = worker.resident.as_ref().ok_or_else(|| {
            DataFusionError::Internal("resident worker retained nothing".to_owned())
        })?;
        let view = T1View::from_state(&r.storage.buf, &desc, &r.state)?;
        let table = view.table_words.as_ptr_range();
        let (mut next, mut rows_read) = (table.start, 0);
        for p in 0..2 * PARTS {
            let mut slices = 0;
            let flow = worker.visit_resident(p, &desc, &mut || Ok(()), &mut |b| {
                if table.contains(&b.as_ptr()) {
                    assert_eq!(b.as_ptr(), next, "n={n} p={p} continues the tiling");
                    next = b.as_ptr_range().end;
                    (slices, rows_read) = (slices + 1, rows_read + b.len() / 2);
                }
                Ok(ControlFlow::Continue(()))
            })?;
            assert!(flow.is_continue(), "n={n} p={p} walks to the end");
            assert!(slices <= 1, "n={n} p={p} one live slice");
        }
        assert!(r.state.len > 0, "n={n} keeps live slots");
        assert_eq!(rows_read, r.state.len, "n={n} each live slot read once");
    }
    Ok(())
}

/// A declared-bypass worker never clears its table, so retaining it over
/// dirty storage (non-zero sentinels, in-range partition labels) must read
/// only its chains and spills: every key folds to its exact count and no
/// dirty table row is read as a live record.
///
/// # Errors
///
/// Propagates a failed open, push, or visit.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn bypass_worker_over_dirty_storage_reads_no_table_rows() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let desc = count_desc()?;
    let mut plan = fixture_plan(&desc);
    plan.policy.declared_bypass = true;
    let bytes = 64 << 10;
    let mut res = TrackedReservation::new("t1", &pool);
    res.sync_exact(bytes)?;
    let mut buf = vec![(3 << 32) | 3; bytes / 8];
    let mut t1 = T1::try_open(&mut buf, &desc, plan)?;
    assert!(t1.is_bypass(), "declared bypass");
    let mut store = BlockStore::new(t1.geometry().parts, 2, TrackedReservation::new("bs", &pool))?;
    for row in counted(1, keys(2)) {
        t1.push(&row, &mut store)?;
    }
    let state = t1.suspend();
    assert!(state.len == 0 && state.buffered > 0, "chains only");
    let region = RegionDepot::governing(&pool);
    let cancel = CancelFlag::new(CancellationToken::new());
    let workers = [WorkerPartitions::retain(
        store,
        T1StorageGuard { buf, res, region },
        state,
        &desc,
        cancel.token(),
    )?];
    let input = EnginePartitionInput::new(&workers, &desc, &cancel);
    assert_eq!(fold_counts(&input)?, tally(keys(2)));
    Ok(())
}
