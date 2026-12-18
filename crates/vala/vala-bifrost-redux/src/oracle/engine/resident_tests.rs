use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use arrow::datatypes::DataType;
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

use super::*;
use crate::oracle::engine::owner::fold_one_round_with_recovery_observed;
use crate::oracle::engine::region::{GroupKeyKind, OwnerPlan, ResultForm, TABLE_HDR_BYTES};
use crate::oracle::engine::t1::{MachineFacts, PARTITION_WIDE_MIN_BITS, T1, T1Plan};
use crate::oracle::engine::{FoldDesc, SlotKind};
use crate::oracle::vortex_engine::key_layout::{FixedKeySchema, KeyLayout};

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

/// `KEYS` mixed keys, each pushed `reps` times in a row.
fn keys(reps: u64) -> impl Iterator<Item = u64> {
    (0..reps * KEYS).map(move |i| (i / reps).wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

/// `[key, COUNT(*)]` record layout.
///
/// # Errors
///
/// Returns the descriptor's rejection.
fn count_desc() -> DataFusionResult<RecordDesc> {
    RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false)
}

/// Pushes `keys` (each counted once) into a fresh worker `T1` of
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
    keys: impl Iterator<Item = u64>,
    mode: Residency,
) -> DataFusionResult<WorkerPartitions> {
    let mut res = TrackedReservation::new("t1", pool);
    res.sync_exact(storage_bytes)?;
    let mut buf = vec![0_u64; storage_bytes / 8];
    let mut t1 = T1::try_open(&mut buf, desc, plan)?;
    let parts = t1.geometry().parts;
    let pinned = plan.pinned_partition_bits.map(|b| 1_usize << b);
    assert_eq!(Some(parts), pinned, "workers share pinned fanout");
    let mut store = BlockStore::new(parts, desc.words(), TrackedReservation::new("bs", pool))?;
    for k in keys {
        t1.push(&[k, 1], &mut store)?;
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
    Ok(WorkerPartitions::retain(store, guard, state))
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
    keys: impl Iterator<Item = u64>,
    mode: Residency,
) -> DataFusionResult<WorkerPartitions> {
    let plan = T1Plan {
        partition_bits: Some(4),
        pinned_partition_bits: Some(4),
        groups: 1,
        table_request_override: Some(1_024 * desc.bytes()),
        ..T1Plan::default()
    };
    let mut keys = keys.peekable();
    let pushed = keys.peek().is_some();
    let worker = ingest_with(pool, (desc, plan), storage_bytes, keys, mode)?;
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

/// Sums every visited record's count by key, asserting a partition holding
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
    for p in 0..PARTS {
        let mut visited = 0;
        input.visit_partition(p, &mut |block| {
            for rec in block.as_chunks::<2>().0 {
                *counts.entry(rec[0]).or_insert(0) += rec[1];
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

/// Resident-only, mixed, and spilled-only workers, alone and combined,
/// fold to the same exact per-key counts: no record is lost or duplicated
/// across the store, resident chains, and live table slots.
///
/// # Errors
///
/// Propagates a failed ingest or visit.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn resident_mixed_and_spilled_workers_fold_identical_counts() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let desc = count_desc()?;
    let cancel = CancellationToken::new();
    let expected: BTreeMap<u64, u64> = keys(3).fold(BTreeMap::new(), |mut m, k| {
        *m.entry(k).or_insert(0) += 1;
        m
    });
    let mut all = Vec::new();
    for (mode, bytes) in [
        (Residency::Resident, 8 << 20),
        (Residency::Mixed, 32 << 10),
        (Residency::Spilled, 32 << 10),
    ] {
        let one = [ingest(&pool, &desc, bytes, keys(3), mode)?];
        let input = EnginePartitionInput::new(&one, &desc, &cancel);
        assert_eq!(fold_counts(&input)?, expected, "{mode:?}");
        all.extend(one);
    }
    let input = EnginePartitionInput::new(&all, &desc, &cancel);
    let tripled: BTreeMap<u64, u64> = expected.iter().map(|(&k, &c)| (k, 3 * c)).collect();
    assert_eq!(fold_counts(&input)?, tripled);
    drop(all);
    assert_eq!(pool.reserved(), 0, "every T1 and store charge released");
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
    let cancel = CancellationToken::new();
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
    let cancel = CancellationToken::new();
    let workers = [
        ingest(&pool, &desc, 32 << 10, keys(1), Residency::Mixed)?,
        ingest(&pool, &desc, 8 << 20, keys(1), Residency::Resident)?,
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
    let workers = [ingest(&pool, &desc, 8 << 20, keys(1), Residency::Resident)?];
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let input = EnginePartitionInput::new(&workers, &desc, &cancelled);
    assert!(
        input
            .visit_partition(0, &mut |_| Ok(ControlFlow::Continue(())))
            .is_err()
    );

    let live = CancellationToken::new();
    let retry = EnginePartitionInput::new(&workers, &desc, &live);
    let counts = fold_counts(&retry)?;
    assert_eq!(counts.len(), 3_000);
    assert!(counts.values().all(|&c| c == 1));
    drop(workers);
    assert_eq!(pool.reserved(), 0, "retained T1 released on drop");
    Ok(())
}

/// Folds every partition of `input` under `plan`, returning the exact
/// per-key counts and the `(retries or splits, splits)` the owner took.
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
) -> DataFusionResult<(BTreeMap<u64, u64>, (u64, u64))> {
    let parts: Vec<u32> = (0..1_u32 << plan.pbits).collect();
    let observed = (AtomicU64::new(0), AtomicU64::new(0));
    let mut got = BTreeMap::new();
    fold_one_round_with_recovery_observed(
        "resident-owner",
        plan,
        input,
        &parts,
        (pool, input.cancel),
        &observed,
        |out| {
            for (k, c) in decode_runs(out.words()) {
                assert!(got.insert(k, c).is_none(), "key {k} emitted twice");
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

/// An owner capped at a 64-slot table overflows on every partition of the
/// resident input (store blocks, chains, and live slots) and must sub-split
/// it, re-reading the resident `T1` records in place, yet folds exact counts.
///
/// # Errors
///
/// Propagates a failed ingest or fold.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn owner_retry_over_resident_input_folds_exact_counts() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
    let desc = count_desc()?;
    let cancel = CancellationToken::new();
    let workers = [
        ingest(&pool, &desc, 32 << 10, keys(2), Residency::Mixed)?,
        ingest(&pool, &desc, 8 << 20, keys(2), Residency::Resident)?,
    ];
    let input = EnginePartitionInput::new(&workers, &desc, &cancel);
    let mut plan = count_owner_plan(&desc, 4, 16);
    plan.table_cap_override = Some(TABLE_HDR_BYTES + 64 * 16);
    let (got, (recoveries, splits)) = owner_fold(&plan, &input, &pool)?;
    assert!(splits > 0, "the 64-slot owner table must sub-split");
    assert!(recoveries >= splits);
    assert_eq!(got.len(), 3_000);
    assert!(
        got.values().all(|&c| c == 4),
        "two workers x two pushes each"
    );
    drop(workers);
    assert_eq!(pool.reserved(), 0);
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
        Ok(
            crate::oracle::vortex_engine::engine_exec::ingest::estimate_groups(
                &KeyLayout::FixedU64(schema),
                rows,
            ),
        )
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
    let cancel = CancellationToken::new();
    let keys = (0..4_u64 << 16).map(|i| (i & 0xFFFF).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let one = [ingest_with(
        &pool,
        (&desc, low.t1_plan),
        low.worker_storage_bytes,
        keys,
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
    assert!(got.values().all(|&c| c == 4));
    Ok(())
}

/// Decodes `(key, count)` pairs from an owner `Runs` output.
///
/// # Panics
///
/// Panics if `words` is shorter than its run directory claims.
fn decode_runs(words: &[u64]) -> Vec<(u64, u64)> {
    use crate::oracle::engine::topk::unpack_u32_pair;
    let (_, nruns) = unpack_u32_pair(words[1]);
    let mut out = Vec::new();
    for r in 0..nruns as usize {
        let (off_b, cnt) =
            unpack_u32_pair(words[crate::oracle::engine::region::RUN_DIR_OFF / 8 + r]);
        let base = off_b as usize / 8;
        out.extend((0..cnt as usize).map(|j| (words[base + 2 * j], words[base + 2 * j + 1])));
    }
    out
}

/// [`EnginePartitionInput::new`] reads resident records first for every
/// layout, floating sums and averages included.
///
/// # Errors
///
/// Propagates a rejected descriptor.
#[test]
fn new_reads_resident_first_for_float_and_count_layouts() -> DataFusionResult<()> {
    let cancel = CancellationToken::new();
    let count = count_desc()?;
    let kinds = [SlotKind::SumF32, SlotKind::SumF64, SlotKind::AvgF64];
    let float = RecordDesc::try_new(1, 1, &kinds, None, false)?;
    assert!(!EnginePartitionInput::new(&[], &count, &cancel).oldest_first);
    assert!(!EnginePartitionInput::new(&[], &float, &cancel).oldest_first);
    Ok(())
}

/// Each pass spans every worker before the other starts: oldest first
/// reads all spilled blocks before any resident record (a later worker's
/// spills precede an earlier worker's resident records), and otherwise all
/// resident records before any spilled block.
///
/// # Errors
///
/// Propagates a failed ingest or visit.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn passes_span_all_workers_in_fold_order() -> DataFusionResult<()> {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let desc = count_desc()?;
    let cancel = CancellationToken::new();
    let workers = [
        ingest(&pool, &desc, 32 << 10, keys(1), Residency::Mixed)?,
        ingest(&pool, &desc, 32 << 10, keys(1), Residency::Mixed)?,
    ];
    assert!(workers.iter().all(|w| w.store.estimated_records(0) > 0));
    let resident = |block: &[u64]| {
        workers.iter().any(|w| {
            w.resident
                .as_ref()
                .is_some_and(|r| r.storage.buf.as_ptr_range().contains(&block.as_ptr()))
        })
    };
    for oldest_first in [true, false] {
        let input = EnginePartitionInput {
            oldest_first,
            ..EnginePartitionInput::new(&workers, &desc, &cancel)
        };
        let mut seen = Vec::new();
        input.visit_partition(0, &mut |block| {
            seen.push(resident(block));
            Ok(ControlFlow::Continue(()))
        })?;
        let spilled = seen.iter().filter(|r| !**r).count();
        assert!(spilled > 1 && spilled < seen.len(), "both passes run");
        let passes_in_order = if oldest_first {
            seen.is_sorted()
        } else {
            seen.iter().rev().is_sorted()
        };
        assert!(passes_in_order, "oldest_first={oldest_first}: {seen:?}");
    }
    Ok(())
}
