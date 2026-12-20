use std::cell::Cell;
use std::collections::BTreeMap;

use datafusion::execution::memory_pool::GreedyMemoryPool;

use super::*;
use crate::engine::block_store::BlockStore;
use crate::engine::region::{DensePlan, GroupKeyKind, ROUND2_MIN_BYTES, RUN_DIR_OFF};
use crate::engine::{DistinctDesc, FoldDesc, SlotKind};
use crate::storage::dictionary::key::KeyHash;

fn decode_runs_u64(words: &[u64], rw: usize) -> Vec<Vec<u64>> {
    let (_, nruns) = unpack_u32_pair(words[1]);
    let mut out = Vec::new();
    for r in 0..nruns as usize {
        let (off_b, cnt) = unpack_u32_pair(words[RUN_DIR_OFF / 8 + r]);
        let base = off_b as usize / 8;
        for j in 0..cnt as usize {
            out.push(words[base + j * rw..base + (j + 1) * rw].to_vec());
        }
    }
    out
}

/// Overrides `estimated_records` and optionally counts `visit_partition` calls.
pub(crate) struct FixedEst<'a> {
    pub(crate) inner: &'a InMemoryPartitionInput,
    pub(crate) est: Option<usize>,
    pub(crate) visits: Option<&'a Cell<usize>>,
}

impl PartitionInput for FixedEst<'_> {
    fn estimated_records(&self, p: u32) -> usize {
        self.est.unwrap_or_else(|| self.inner.estimated_records(p))
    }

    /// Visits `p` in `inner`, incrementing `visits` when attached.
    ///
    /// # Errors
    ///
    /// Propagates any error from `inner` or `v`.
    fn visit_partition(
        &self,
        p: u32,
        v: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        if let Some(visits) = self.visits {
            visits.set(visits.get() + 1);
        }
        self.inner.visit_partition(p, v)
    }
}

fn collect_runs(out: &OwnedOutput, rw: usize, acc: &mut BTreeMap<u64, u64>) {
    let words = out.words();
    let (_, nruns) = unpack_u32_pair(words[1]);
    for r in 0..nruns as usize {
        let (off_b, cnt) = unpack_u32_pair(words[RUN_DIR_OFF / 8 + r]);
        let base = off_b as usize / 8;
        for j in 0..cnt as usize {
            let rec = &words[base + j * rw..base + (j + 1) * rw];
            let prev = acc.insert(rec[0], rec[1]);
            assert!(prev.is_none(), "duplicate key {} across runs", rec[0]);
        }
    }
}

#[test]
fn high_cardinality_partition_recovers_without_duplicates_or_omissions() {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    let rw = desc.words();
    let plan = OwnerPlan {
        fold: FoldDesc::ordinary(desc),
        group_key: GroupKeyKind::SignedInt,
        groups: 64,
        rows: None,
        pbits: 3,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let mut raw = InMemoryPartitionInput::new(rw);
    let mut blk = Vec::new();
    for k in 0..3_000_u64 {
        blk.extend_from_slice(&[k, 1]);
        if k % 3 == 0 {
            blk.extend_from_slice(&[k, 2]);
        }
    }
    raw.push_block(0, blk);
    let input = FixedEst {
        inner: &raw,
        est: Some(64),
        visits: None,
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let mut got = BTreeMap::new();
    fold_one_round_with_recovery(
        "recovery_test",
        &plan,
        &input,
        &[0],
        &pool,
        &CancellationToken::new(),
        |out| {
            collect_runs(&out, rw, &mut got);
            Ok(())
        },
    )
    .expect("recovery must succeed");
    assert_eq!(got.len(), 3_000);
    for k in 0..3_000_u64 {
        let expected = if k % 3 == 0 { 3 } else { 1 };
        assert_eq!(got.get(&k), Some(&expected));
    }
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn insufficient_grant_returns_typed_exhaustion_with_zero_retention() {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    let rw = desc.words();
    let plan = OwnerPlan {
        fold: FoldDesc::ordinary(desc),
        group_key: GroupKeyKind::SignedInt,
        groups: 64,
        rows: None,
        pbits: 3,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let mut raw = InMemoryPartitionInput::new(rw);
    let blk: Vec<u64> = (0..4_000_u64).flat_map(|k| [k, 1]).collect();
    raw.push_block(0, blk);
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 10));
    let err = fold_one_round_with_recovery(
        "tight_test",
        &plan,
        &raw,
        &[0],
        &tight_pool,
        &CancellationToken::new(),
        |_| Ok(()),
    );
    assert!(matches!(err, Err(DataFusionError::ResourcesExhausted(_))));
    assert_eq!(tight_pool.reserved(), 0);
}

#[test]
fn split_batches_succeed_and_release_between_halves() {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    let rw = desc.words();
    let plan = OwnerPlan {
        fold: FoldDesc::ordinary(desc),
        group_key: GroupKeyKind::SignedInt,
        groups: 64,
        rows: None,
        pbits: 3,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let mut raw = InMemoryPartitionInput::new(rw);
    for p in 0..4_u32 {
        let base = u64::from(p) * 2_500;
        let blk: Vec<u64> = (0..2_500_u64)
            .flat_map(|i| [KeyHash::word_preimage(base + i), 1])
            .collect();
        raw.push_block(p, blk);
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(160 << 10));
    let mut got = BTreeMap::new();
    let mut batches = 0_usize;
    fold_one_round_with_recovery(
        "split_test",
        &plan,
        &raw,
        &[0, 1, 2, 3],
        &pool,
        &CancellationToken::new(),
        |out| {
            batches += 1;
            collect_runs(&out, rw, &mut got);
            Ok(())
        },
    )
    .expect("split recovery must succeed");
    assert!(batches > 1);
    assert_eq!(got.len(), 10_000);
    assert_eq!(pool.reserved(), 0);
}

fn nullable_avg_dense_plan() -> OwnerPlan {
    let pair =
        RecordDesc::try_new(3, 1, &[SlotKind::Count, SlotKind::AvgF64], None, true).expect("p");
    let acc = RecordDesc::try_new(
        2,
        1,
        &[
            SlotKind::Count,
            SlotKind::Count,
            SlotKind::Count,
            SlotKind::AvgF64,
        ],
        Some(0),
        true,
    )
    .expect("a");
    let distinct = DistinctDesc {
        group_words: 1,
        argument_words: 1,
        tags: 1,
        flags_word: Some(2),
        null_argument_bit: Some(1),
        count_slots: Arc::from([1]),
    };
    OwnerPlan {
        fold: FoldDesc::try_distinct(pair, acc, distinct).expect("fold"),
        group_key: GroupKeyKind::SignedInt,
        groups: 16,
        rows: Some(100_000),
        pbits: 2,
        result: ResultForm::Runs,
        dense: Some(DensePlan {
            lo: -2,
            span: 8,
            rider_entries: 2,
        }),
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    }
}

fn nullable_avg_row(g: i64, arg: u64, fw: u64, avg: f64, valid: u64) -> Vec<u64> {
    vec![g.cast_unsigned(), arg, fw, 1, avg.to_bits(), 1, 1, valid]
}

#[test]
fn group_colocated_nullable_avg_skips_round2() {
    let plan = nullable_avg_dense_plan();
    let mut in_dense = InMemoryPartitionInput::new(8);
    in_dense.push_block(
        0,
        [
            nullable_avg_row(-2, 10, 0, 4.0, 0b11).as_slice(),
            nullable_avg_row(-2, 10, 0, 8.0, 0b11).as_slice(),
            nullable_avg_row(0, 0, 1, 12.0, 0b11).as_slice(),
            nullable_avg_row(0, 0, 3, 6.0, 0b11).as_slice(),
        ]
        .concat(),
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let reg = OwnerRegion::try_open(TrackedReservation::new("coloc", &pool), 2 << 20, &plan)
        .expect("open");
    let sched = [PartitionEntry {
        partition: 0,
        input: &in_dense,
    }];
    let mut fold =
        OwnerFold::try_open_group_colocated(plan, reg, &sched, None, CancellationToken::new())
            .expect("coloc");
    fold.fold_scheduled().expect("fold");
    assert!(fold.exec.region.initialized_words() < fold.exec.region.layout().total_words());
    let out = fold.finish().expect("finish");
    let rows = decode_runs_u64(out.words(), 8);
    assert_eq!(rows.len(), 2);
    let r_neg2 = rows
        .iter()
        .find(|r| r[0] == (-2_i64).cast_unsigned())
        .expect("-2");
    assert_eq!(
        (r_neg2[3], r_neg2[4], f64::from_bits(r_neg2[5]), r_neg2[6]),
        (1, 2, 12.0, 2)
    );
    let r_null = rows.iter().find(|r| r[1] == 1).expect("null");
    assert_eq!(
        (r_null[3], r_null[4], f64::from_bits(r_null[5]), r_null[6]),
        (1, 2, 18.0, 2)
    );
    drop(out);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn group_colocated_nullable_avg_domain_miss_recovers() {
    let plan = nullable_avg_dense_plan();
    let mut in_dense = InMemoryPartitionInput::new(8);
    in_dense.push_block(
        0,
        [
            nullable_avg_row(-2, 10, 0, 4.0, 0b11).as_slice(),
            nullable_avg_row(0, 0, 1, 12.0, 0b11).as_slice(),
        ]
        .concat(),
    );
    in_dense.push_block(1, nullable_avg_row(99, 5, 0, 2.0, 0b11));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let reg = OwnerRegion::try_open(TrackedReservation::new("miss", &pool), 2 << 20, &plan)
        .expect("open2");
    let sched = [
        PartitionEntry {
            partition: 0,
            input: &in_dense,
        },
        PartitionEntry {
            partition: 1,
            input: &in_dense,
        },
    ];
    let mut fold =
        OwnerFold::try_open_group_colocated(plan, reg, &sched, None, CancellationToken::new())
            .expect("coloc2");
    fold.fold_scheduled().expect("replay");
    let out = fold.finish().expect("finish2");
    assert_eq!(decode_runs_u64(out.words(), 8).len(), 3);
    drop(out);
    assert_eq!(pool.reserved(), 0);
}

/// Reusing one owner region across three partitions (20, 500, then 50 keys)
/// regrows it only for the larger partition, reuses it for the smaller one by
/// clearing the dirty table prefix (one contiguous clear for these two-word
/// records) instead of reinitializing the table, emits exactly each
/// partition's keys and counts, and releases the pool.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn fold_one_round_with_recovery_reusing_avoids_reinit_and_grows() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let plan = super::tests::make_ordinary_plan(3, 64);
    let mut input = InMemoryPartitionInput::new(2);
    input.push_block(0, (0..20_u64).flat_map(|k| [k, 1]).collect());
    input.push_block(1, (100..600_u64).flat_map(|k| [k, 2]).collect());
    input.push_block(2, (1_000..1_050_u64).flat_map(|k| [k, 3]).collect());
    let (mut reusable, mut emitted, mut counts) = (None, Vec::new(), Vec::new());
    for p in 0..3_u32 {
        let mut part = BTreeMap::new();
        fold_one_round_with_recovery_reusing(
            "reuse_runs",
            &plan,
            &input,
            &[p],
            (&pool, &CancellationToken::new()),
            &mut reusable,
            |words| {
                for (k, c) in runs_map(words) {
                    assert!(part.insert(k, c).is_none(), "partition {p} re-emits {k}");
                }
                Ok(())
            },
        )
        .expect("reuse fold");
        emitted.push(part);
        counts.push(reusable.as_ref().expect("reusable").init_counts());
    }
    let want = |keys: std::ops::Range<u64>, c| keys.map(|k| (k, c)).collect::<BTreeMap<_, _>>();
    assert_eq!(
        emitted,
        [want(0..20, 1), want(100..600, 2), want(1_000..1_050, 3)]
    );
    // The larger partition 1 regrows the region; the smaller partition 2
    // reuses it, clearing only its dirty prefix without zeroing fresh words.
    assert!(counts[1].reopen_grows > counts[0].reopen_grows);
    assert_eq!(counts[2].reopen_grows, counts[1].reopen_grows);
    assert_eq!(counts[2].table_inits, counts[1].table_inits);
    assert!(counts[2].dirty_clears > counts[1].dirty_clears);
    let cap_after_p1 = reusable.as_ref().expect("reusable").reserved_bytes();
    assert!(cap_after_p1 > 0);
    drop(reusable);
    assert_eq!(pool.reserved(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_flag_aborts_owner_probe_in_tokio_runtime() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let plan = super::tests::make_ordinary_plan(3, 64);
    let cancel = CancellationToken::new();
    let region = OwnerRegion::try_open(TrackedReservation::new("cflag", &pool), 256 << 10, &plan)
        .expect("open");
    let mut fold = OwnerFold::try_open(plan, region, cancel.clone()).expect("fold");
    cancel.cancel();
    tokio::task::yield_now().await;
    let mut input = InMemoryPartitionInput::new(2);
    input.push_block(0, (0..2_000_u64).flat_map(|k| [k, 1]).collect());
    let err = fold.fold_partition(0, &input).expect_err("must cancel");
    assert!(matches!(err, DataFusionError::Execution(_)));
    drop(fold);
    assert_eq!(pool.reserved(), 0);
}

/// Single-key `COUNT(*)` run-result plan over eight route partitions.
///
/// # Panics
///
/// Panics if the record descriptor is rejected.
fn count_runs_plan() -> OwnerPlan {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    OwnerPlan {
        fold: FoldDesc::ordinary(desc),
        group_key: GroupKeyKind::SignedInt,
        groups: 64,
        rows: None,
        pbits: 3,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    }
}

/// Fills every word of `region` with a nonzero poison, so any table slot a
/// later fold fails to clear reads as occupied by a stale key.
fn poison(region: &mut OwnerRegion) {
    let s = region.split();
    for words in [s.result, s.marker, s.dense, s.table, s.round2] {
        words.fill(0xA5A5_A5A5_A5A5_A5A5);
    }
}

/// Decodes `[key, count]` runs into a map, asserting each key appears once.
///
/// # Panics
///
/// Panics if `words` is not a well-formed run result or a key repeats.
fn runs_map(words: &[u64]) -> BTreeMap<u64, u64> {
    let mut map = BTreeMap::new();
    for rec in decode_runs_u64(words, 2) {
        assert!(map.insert(rec[0], rec[1]).is_none(), "duplicate {}", rec[0]);
    }
    map
}

/// Reopening a poisoned region at smaller, equal, larger-within-capacity, and
/// reallocated sizes must reproduce exact runs, including an empty partition
/// folded right after a partition that filled and subdivided its table.
#[test]
fn poisoned_reuse_matches_exact_runs_for_every_table_size() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let plan = count_runs_plan();
    let mut raw = InMemoryPartitionInput::new(2);
    raw.push_block(0, (0..3_000_u64).flat_map(|k| [k, 1 + k % 3]).collect());
    raw.push_block(2, (5_000..5_040_u64).flat_map(|k| [k, 2]).collect());
    let input = FixedEst {
        inner: &raw,
        est: Some(16),
        visits: None,
    };
    let mut want: BTreeMap<u64, u64> = (0..3_000_u64).map(|k| (k, 1 + k % 3)).collect();
    want.extend((5_000..5_040_u64).map(|k| (k, 2)));
    let mut region =
        OwnerRegion::try_open(TrackedReservation::new("poison", &pool), 512 << 10, &plan)
            .expect("open");
    for bytes in [128 << 10, 128 << 10, 512 << 10, 1 << 20] {
        poison(&mut region);
        let grows = region.init_counts().reopen_grows;
        let reopened = region.try_reopen_reusing(bytes, &plan).expect("reopen");
        // Only the size beyond the opened capacity reaches the reallocation path.
        let realloc = reopened.init_counts().reopen_grows > grows;
        assert_eq!(realloc, bytes > 512 << 10, "bytes {bytes}");
        let cancel = CancelFlag::new(CancellationToken::new());
        let mut fold =
            OwnerFold::try_open_with(plan.clone(), reopened, &[], None, true, false, cancel)
                .expect("fold");
        for p in 0..3 {
            fold.fold_partition(p, &input).expect("fold partition");
        }
        let used = fold.finalize_used_words().expect("used");
        assert_eq!(
            runs_map(fold.exec.region.active_words(used)),
            want,
            "bytes {bytes}"
        );
        region = fold.exec.region;
    }
    drop(region);
    assert_eq!(pool.reserved(), 0);
}

/// Run results initialize only the extent emitted runs need, yet accept
/// records up to exactly the result capacity and report exhaustion on the
/// first record beyond it.
#[test]
fn lazy_run_results_exhaust_exactly_at_result_capacity() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let plan = count_runs_plan();
    let open = || {
        OwnerRegion::try_open(TrackedReservation::new("cap", &pool), 128 << 10, &plan).expect("o")
    };
    let cap_recs = (open().layout().result_bytes() - RUN_OFF) / 16;
    let run = |n: u64| {
        let mut input = InMemoryPartitionInput::new(2);
        let parts = n.div_ceil(1_000);
        for p in 0..parts {
            let keys = p * 1_000..n.min((p + 1) * 1_000);
            input.push_block(
                u32::try_from(p).expect("p"),
                keys.flat_map(|k| [k, 1]).collect(),
            );
        }
        let mut fold =
            OwnerFold::try_open(plan.clone(), open(), CancellationToken::new()).expect("f");
        let res =
            (0..parts).try_for_each(|p| fold.fold_partition(u32::try_from(p).expect("p"), &input));
        let failure = fold.exec.last_failure;
        let region = &fold.exec.region;
        let lazy = (
            region.initialized_result_words(),
            region.init_counts().result_inits,
        );
        (res.is_ok(), failure, lazy)
    };
    assert_eq!(run(10), (true, None, (RUN_OFF / 8 + 20, 1)));
    let cap = u64::try_from(cap_recs).expect("cap");
    assert!(matches!(run(cap), (true, None, _)));
    let (ok, failure, _) = run(cap + 1);
    assert!(!ok && failure == Some(OwnerFailureKind::ResultExhausted));
    assert_eq!(pool.reserved(), 0);
}

/// A poisoned reusable region that saturates on an underestimated partition
/// must regrow through recovery and still emit every group exactly once.
#[test]
fn reused_recovery_regrows_after_saturation_with_exact_runs() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let plan = count_runs_plan();
    let mut raw = InMemoryPartitionInput::new(2);
    raw.push_block(0, (0..20_u64).flat_map(|k| [k, 1]).collect());
    raw.push_block(1, (100..20_100_u64).flat_map(|k| [k, 1 + k % 2]).collect());
    let input = FixedEst {
        inner: &raw,
        est: Some(16),
        visits: None,
    };
    let (mut reusable, mut got) = (None, BTreeMap::new());
    let mut primed = 0;
    for p in 0..2_u32 {
        if let Some(region) = reusable.as_mut() {
            poison(region);
            primed = region.reserved_bytes();
        }
        fold_one_round_with_recovery_reusing(
            "regrow",
            &plan,
            &input,
            &[p],
            (&pool, &CancellationToken::new()),
            &mut reusable,
            |words| {
                for (k, c) in runs_map(words) {
                    assert!(got.insert(k, c).is_none(), "duplicate {k}");
                }
                Ok(())
            },
        )
        .expect("recovery fold");
    }
    let want: BTreeMap<u64, u64> = (0..20_u64)
        .map(|k| (k, 1))
        .chain((100..20_100_u64).map(|k| (k, 1 + k % 2)))
        .collect();
    assert_eq!(got, want);
    let c = reusable.as_ref().expect("reused").init_counts();
    assert!(c.reopen_reuses == 1 && c.reopen_grows > 0, "{c:?}");
    assert!(reusable.as_ref().expect("reused").reserved_bytes() > primed && primed > 0);
    drop(reusable);
    assert_eq!(pool.reserved(), 0);
}

/// Opens a `T1` over `storage` with a `1,024`-slot table and `pbits` pinned
/// partition bits, pushes one count record per route hash in `hashes`, and
/// suspends it; pool overflow flushes to `sink`.
///
/// # Errors
///
/// Propagates a `T1` open or push failure.
fn filled_t1(
    storage: &mut [u64],
    desc: &RecordDesc,
    pbits: u8,
    hashes: impl Iterator<Item = u64>,
    sink: &mut BlockStore,
) -> DataFusionResult<T1State> {
    let plan = T1Plan {
        pinned_partition_bits: Some(pbits),
        groups: 1,
        table_request_override: Some(1_024 * desc.bytes()),
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(storage, desc, plan)?;
    for h in hashes {
        t1.push(&[KeyHash::word_preimage(h), 1], sink)?;
    }
    Ok(t1.suspend())
}

/// Consecutive short [`T1View`] walks over many chains share one watcher and
/// one persisted [`CancelPoll`], so a cancel the watcher has not mirrored (no
/// yield, no forced check) stops them within one full-check interval of
/// charged work; the spill sink then settles the pool to `0` B.
///
/// # Errors
///
/// Propagates a `T1` open, push, view, or uncancelled walk failure.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test(flavor = "current_thread")]
async fn short_t1_walks_see_unyielded_cancel_through_persisted_poll() -> DataFusionResult<()> {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false)?;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let mut storage = vec![0_u64; (256 << 10) / 8];
    let mut sink = BlockStore::new(16, desc.words(), TrackedReservation::new("short", &pool))?;
    let hashes = (0..9_000_u64).map(|i| (i / 3).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let state = filled_t1(&mut storage, &desc, 4, hashes, &mut sink)?;
    let view = T1View::from_state(&storage, &desc, &state)?;
    let metrics = tokio::runtime::Handle::current().metrics();
    let alive = metrics.num_alive_tasks();
    let token = CancellationToken::new();
    let flag = CancelFlag::new(token.clone());
    let mut poll = CancelPoll::with_flag(&flag, 0);
    let mut walked = 0_usize;
    for p in 0..16 {
        walked += view.partition_record_count(p, &mut poll)?;
    }
    assert!(
        state.buffered > 0 && walked > state.len,
        "chains and live slots"
    );
    assert!(
        poll.ops() < 1 << 16,
        "a full sweep is short: {}",
        poll.ops()
    );
    assert_eq!(
        metrics.num_alive_tasks(),
        alive + 1,
        "one watcher for all chains"
    );

    token.cancel();
    assert!(
        flag.check_hot(1).is_ok(),
        "watcher has not mirrored the cancel"
    );
    let mut poll = CancelPoll::with_flag(&flag, 0);
    let err = (0..16_u32)
        .cycle()
        .take(1_024)
        .find_map(|p| view.partition_record_count(p, &mut poll).err());
    assert!(matches!(err, Some(DataFusionError::Execution(_))));
    let bound = (1 << 16) + state.geo.block_recs.max(CANCEL_POLL_INTERVAL);
    assert!(poll.ops() <= bound, "stopped at {} ops", poll.ops());
    drop(sink);
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// One long [`T1View`] walk whose chain spans several full-check intervals
/// stops mid-walk on a cancel the watcher has not mirrored, from a fresh
/// [`CancelPoll`] and without a forced check; the sink settles to `0` B.
///
/// # Errors
///
/// Propagates a `T1` open, push, view, or uncancelled chain-count failure.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test(flavor = "current_thread")]
async fn long_t1_walk_sees_unyielded_cancel_mid_walk() -> DataFusionResult<()> {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false)?;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let mut storage = vec![0_u64; (4 << 20) / 8];
    let mut sink = BlockStore::new(16, desc.words(), TrackedReservation::new("long", &pool))?;
    let state = filled_t1(
        &mut storage,
        &desc,
        3,
        (0..200_000_u64).map(|i| i << 40),
        &mut sink,
    )?;
    let view = T1View::from_state(&storage, &desc, &state)?;
    let token = CancellationToken::new();
    let flag = CancelFlag::new(token.clone());
    let chain = view.chain_records(0, &mut CancelPoll::with_flag(&flag, 0))?;
    assert!(chain > 3 << 16, "one long chain: {chain}");

    token.cancel();
    assert!(
        flag.check_hot(1).is_ok(),
        "watcher has not mirrored the cancel"
    );
    let (mut poll, mut seen) = (CancelPoll::with_flag(&flag, 0), 0_usize);
    let err = view.visit_partition(0, &mut poll, &mut |block| {
        seen += block.len() / desc.words();
        Ok(ControlFlow::Continue(()))
    });
    assert!(matches!(err, Err(DataFusionError::Execution(_))));
    assert!(
        seen < (1 << 16) + state.geo.block_recs,
        "stopped mid-walk at {seen}"
    );
    drop(sink);
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Round-2 spill over a [`BlockStore`] that cancels `token` inside its
/// `cancel_on`-th partition read (`1`-based) and counts every read.
struct CancelOnRead {
    store: BlockStore,
    token: CancellationToken,
    cancel_on: usize,
    reads: std::cell::Cell<usize>,
}

impl BlockSink for CancelOnRead {
    /// Flushes `records` to the underlying [`BlockStore`].
    ///
    /// # Errors
    ///
    /// Propagates a [`BlockStore`] flush failure.
    fn flush_block(&mut self, part: u32, records: &[u64], count: usize) -> DataFusionResult<()> {
        self.store.flush_block(part, records, count)
    }
}

impl PartitionInput for CancelOnRead {
    /// Returns the underlying [`BlockStore`] estimate.
    fn estimated_records(&self, partition: u32) -> usize {
        self.store.estimated_records(partition)
    }

    /// Counts this read, cancels `token` (without yielding) when it is read
    /// `cancel_on`, then visits the underlying [`BlockStore`] partition.
    ///
    /// # Errors
    ///
    /// Propagates `visitor` errors.
    fn visit_partition(
        &self,
        partition: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        self.reads.set(self.reads.get() + 1);
        if self.reads.get() == self.cancel_on {
            self.token.cancel();
        }
        self.store.visit_partition(partition, visitor)
    }
}

/// Runs a two-round distinct Top-K fold whose Round 2 is flushed to a
/// [`CancelOnRead`] spill cancelling on read `cancel_on`, returning the
/// finish result and the spill read count after the pool settles to `0` B.
///
/// # Panics
///
/// Panics if setup fails, Round 1 does not flush to the spill, or the pool
/// does not settle.
fn run_spill_cancel(cancel_on: usize) -> (DataFusionResult<()>, usize) {
    let plan = super::tests::make_distinct_sum_plan(
        4,
        500,
        ResultForm::CountTopK {
            k: 8,
            count_slot: 1,
        },
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut input = InMemoryPartitionInput::new(4);
    input.push_block(0, (0..200_u64).flat_map(|g| [g, 1, 2, 1]).collect());
    let token = CancellationToken::new();
    let store = BlockStore::new(16, 4, TrackedReservation::new("r2", &pool)).expect("spill");
    let reads = std::cell::Cell::new(0);
    let mut spill = CancelOnRead {
        store,
        token: token.clone(),
        cancel_on,
        reads,
    };
    let bytes = OWNER_HDR_BYTES + 8 * 32 + 2 * ROUND2_MIN_BYTES;
    let region =
        OwnerRegion::try_open(TrackedReservation::new("own", &pool), bytes, &plan).expect("region");
    let schedule = [PartitionEntry {
        partition: 0,
        input: &input,
    }];
    let mut fold = OwnerFold::try_open_two_round(plan, region, &schedule, Some(&mut spill), token)
        .expect("fold");
    let result = fold.fold_scheduled().and_then(|()| {
        assert!(fold.round2_flushed(), "Round 2 replays the spill");
        fold.finish().map(drop)
    });
    let reads = spill.reads.get();
    drop(spill);
    assert_eq!(pool.reserved(), 0);
    (result, reads)
}

/// A cancel raised inside the first or the final Round-2 spill read, never
/// mirrored by the watcher, is caught at the next spill-replay boundary or
/// before finalized output is published, and the pool settles to `0` B.
///
/// # Panics
///
/// Panics if an uncancelled fold fails, a cancelled fold publishes output,
/// or a first-read cancel reads the spill again.
#[tokio::test(flavor = "current_thread")]
async fn spill_replay_sees_unyielded_cancel_on_first_and_final_read() {
    let (ok, reads) = run_spill_cancel(usize::MAX);
    assert!(ok.is_ok() && reads > 1, "uncancelled replay reads {reads}");
    let (first, after_first) = run_spill_cancel(1);
    assert!(matches!(first, Err(DataFusionError::Execution(_))));
    assert_eq!(after_first, 1, "no spill read after the cancelled one");
    let (last, after_last) = run_spill_cancel(reads);
    assert!(matches!(last, Err(DataFusionError::Execution(_))));
    assert_eq!(after_last, reads);
}

/// Recovery splits share one [`CancelFlag`] rather than a watcher per split
/// batch; a pre-cancelled token folds nothing, and a cancel raised after the
/// first batch is seen by the next recovery boundary without yielding.
///
/// # Errors
///
/// Propagates an uncancelled split recovery failure.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[tokio::test(flavor = "current_thread")]
async fn split_recovery_shares_one_flag_and_sees_unyielded_cancel() -> DataFusionResult<()> {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false)?;
    let plan = OwnerPlan {
        fold: FoldDesc::ordinary(desc),
        group_key: GroupKeyKind::SignedInt,
        groups: 64,
        rows: None,
        pbits: 3,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let mut raw = InMemoryPartitionInput::new(2);
    for p in 0..4_u32 {
        let base = u64::from(p) * 2_500;
        raw.push_block(
            p,
            (0..2_500)
                .flat_map(|i| [KeyHash::word_preimage(base + i), 1])
                .collect(),
        );
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(160 << 10));
    let parts = [0, 1, 2, 3];
    let pre = CancellationToken::new();
    pre.cancel();
    let err = fold_one_round_with_recovery("pre", &plan, &raw, &parts, &pool, &pre, |_| Ok(()));
    assert!(matches!(err, Err(DataFusionError::Execution(_))));

    let metrics = tokio::runtime::Handle::current().metrics();
    let (alive, mut peak, mut batches) = (metrics.num_alive_tasks(), 0, 0);
    let live = CancellationToken::new();
    fold_one_round_with_recovery("split", &plan, &raw, &parts, &pool, &live, |_| {
        batches += 1;
        peak = peak.max(metrics.num_alive_tasks());
        Ok(())
    })?;
    assert!(batches > 1, "split into several batches");
    assert!(peak <= alive + 1, "one watcher for every split batch");

    let err = fold_one_round_with_recovery("cancel", &plan, &raw, &parts, &pool, &live, |_| {
        live.cancel();
        Ok(())
    });
    assert!(matches!(err, Err(DataFusionError::Execution(_))));
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Captured diagnostic event `(event_name, string_fields, numeric_fields)`.
pub(crate) type WorkDiagEvent = (String, BTreeMap<String, String>, BTreeMap<String, u64>);

/// Captured diagnostic events emitted to `bifrost_execution::work_diag`.
#[derive(Clone, Default)]
struct WorkDiagCapture(
    Arc<std::sync::Mutex<Vec<WorkDiagEvent>>>,
    Arc<std::sync::Mutex<std::collections::HashMap<std::thread::ThreadId, Vec<u64>>>>,
);

impl tracing::Subscriber for WorkDiagCapture {
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        meta.is_span() || meta.target() == "bifrost_execution::work_diag"
    }
    fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        struct IdVis<'a>(&'a mut u64);
        impl tracing::field::Visit for IdVis<'_> {
            fn record_u64(&mut self, f: &tracing::field::Field, v: u64) {
                if f.name() == "req" {
                    *self.0 = v;
                }
            }
            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
        }
        let mut req = 0_u64;
        attrs.record(&mut IdVis(&mut req));
        let id = if req > 0 {
            req
        } else if attrs.is_contextual() {
            self.1
                .lock()
                .expect("span lock")
                .get(&std::thread::current().id())
                .and_then(|s| s.last().copied())
                .unwrap_or(1)
        } else {
            1
        };
        tracing::span::Id::from_u64(id)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Vis {
            name: String,
            strs: BTreeMap<String, String>,
            nums: BTreeMap<String, u64>,
        }
        impl tracing::field::Visit for Vis {
            fn record_u64(&mut self, f: &tracing::field::Field, v: u64) {
                self.nums.insert(f.name().to_owned(), v);
            }
            fn record_i64(&mut self, f: &tracing::field::Field, v: i64) {
                if let Ok(u) = u64::try_from(v) {
                    self.nums.insert(f.name().to_owned(), u);
                }
            }
            fn record_str(&mut self, f: &tracing::field::Field, v: &str) {
                if f.name() == "event" {
                    self.name = v.to_owned();
                } else {
                    self.strs.insert(f.name().to_owned(), v.to_owned());
                }
            }
            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
        }
        let mut vis = Vis {
            name: String::new(),
            strs: BTreeMap::new(),
            nums: BTreeMap::new(),
        };
        event.record(&mut vis);
        if let Some(&id) = self
            .1
            .lock()
            .expect("span lock")
            .get(&std::thread::current().id())
            .and_then(|s| s.last())
        {
            vis.nums.insert("span_req".to_owned(), id);
        }
        self.0
            .lock()
            .expect("capture lock")
            .push((vis.name, vis.strs, vis.nums));
    }
    fn enter(&self, id: &tracing::span::Id) {
        self.1
            .lock()
            .expect("span lock")
            .entry(std::thread::current().id())
            .or_default()
            .push(id.into_u64());
    }
    fn exit(&self, _: &tracing::span::Id) {
        if let Some(s) = self
            .1
            .lock()
            .expect("span lock")
            .get_mut(&std::thread::current().id())
        {
            let _ = s.pop();
        }
    }
}

/// Runs `f` with a thread-local subscriber capturing `bifrost_execution::work_diag` events.
///
/// # Panics
///
/// Panics if the capture mutex is poisoned.
pub(crate) fn capture_work_diag<R>(f: impl FnOnce() -> R) -> (R, Vec<WorkDiagEvent>) {
    let cap = WorkDiagCapture::default();
    let res = tracing::subscriber::with_default(cap.clone(), f);
    let events = cap.0.lock().expect("capture lock").clone();
    (res, events)
}

/// Verifies mode isolation, growing reread (`unchanged_cap_rereads == 0`), grant-clamped
/// saturation (`unchanged_cap_rereads == 1`), borrowed reuse (`outcome == "ok"`), and
/// failure/cancellation attribution with zero retained charge.
///
/// # Panics
///
/// Panics if mode isolation, event counts, outcomes, or reread counters diverge.
#[test]
fn owner_diagnostics_mode_isolation_and_saturation_attribution() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let off = crate::diagnostics::lock_work_diagnostics_off_for_test();
    let (visits, off_ev) = capture_work_diag(|| super::tests::run_growing_reread_check(&pool));
    drop(off);
    assert_eq!(visits, 2);
    assert!(off_ev.is_empty(), "disabled emitted: {off_ev:?}");

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("rt");
    let _on = rt.block_on(crate::diagnostics::enable_work_diagnostics_for_test());
    let (visits, grow_ev) = capture_work_diag(|| super::tests::run_growing_reread_check(&pool));
    assert_eq!((visits, grow_ev.len()), (2, 1));
    assert_eq!(
        (
            grow_ev[0].1["outcome"].as_str(),
            grow_ev[0].1["failure"].as_str()
        ),
        ("ok", "none")
    );
    let g = &grow_ev[0].2;
    assert_eq!(
        (
            g["root_visits"],
            g["rereads"],
            g["unchanged_cap_rereads"],
            g["saturated_visits"],
            g["reread_words"],
            g["input_words"]
        ),
        (1, 1, 0, 1, 256_000, 512_000)
    );

    let (_, clamp_ev) = capture_work_diag(|| {
        super::tests::run_sub_branch_check(&pool, Some(250), super::tests::wide_count_block(120))
    });
    assert_eq!(clamp_ev.len(), 1);
    let c = &clamp_ev[0].2;
    assert_eq!(
        (
            c["root_visits"],
            c["rereads"],
            c["unchanged_cap_rereads"],
            c["child_visits"]
        ),
        (1, 1, 1, 8)
    );
    assert_eq!(
        (c["reread_words"], c["child_words"], c["maximum_depth"]),
        (122_880, 983_040, 1)
    );

    let plan = super::tests::make_ordinary_plan(3, 64);
    let mut raw = InMemoryPartitionInput::new(2);
    raw.push_block(0, (0..16_u64).flat_map(|k| [k, 1]).collect());
    let mut reusable = None;
    let ((), reuse_ev) = capture_work_diag(|| {
        fold_one_round_with_recovery_reusing(
            "reuse",
            &plan,
            &raw,
            &[0],
            (&pool, &CancellationToken::new()),
            &mut reusable,
            |_| Ok(()),
        )
        .expect("reuse");
    });
    drop(reusable);
    assert_eq!(reuse_ev.len(), 1);
    assert_eq!(
        (
            reuse_ev[0].1["outcome"].as_str(),
            reuse_ev[0].2["input_words"]
        ),
        ("ok", 32)
    );

    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(300 << 10));
    let ((), fail_ev) = capture_work_diag(|| {
        let p = super::tests::make_ordinary_plan(3, 8);
        let reg = OwnerRegion::try_open(TrackedReservation::new("post", &tight), 256 << 10, &p)
            .expect("open");
        let mut f = OwnerFold::try_open(p, reg, CancellationToken::new()).expect("fold");
        let mut big = InMemoryPartitionInput::new(2);
        big.push_block(0, (0..10_000_u64).flat_map(|i| [i, 1]).collect());
        assert!(matches!(
            f.fold_partition(0, &big),
            Err(DataFusionError::ResourcesExhausted(_))
        ));
    });
    assert_eq!(fail_ev.len(), 1);
    assert_eq!(
        (
            fail_ev[0].1["outcome"].as_str(),
            fail_ev[0].1["failure"].as_str()
        ),
        ("error", "result_exhausted")
    );

    assert_owner_lifecycle_and_dense_diag(&pool, &raw);
    assert_eq!((pool.reserved(), tight.reserved()), (0, 0));
}

/// Asserts pre-partition cancellation (`outcome = "error"`), recycled completion
/// (`outcome = "ok"`), and dense `probe_ops` attribution with diagnostics enabled.
fn assert_owner_lifecycle_and_dense_diag(pool: &Arc<dyn MemoryPool>, raw: &InMemoryPartitionInput) {
    // Pre-partition cancellation emits outcome = "error", never "dropped".
    let ((), cancel_ev) = capture_work_diag(|| {
        let p = super::tests::make_ordinary_plan(3, 8);
        let reg = OwnerRegion::try_open(TrackedReservation::new("pre", pool), 256 << 10, &p)
            .expect("open");
        let tok = CancellationToken::new();
        tok.cancel();
        let mut f = OwnerFold::try_open(p, reg, CancellationToken::new()).expect("fold");
        f.exec.cancel = CancelFlag::new(tok);
        assert!(matches!(
            f.fold_partition(0, raw),
            Err(DataFusionError::Execution(_))
        ));
    });
    assert_eq!(
        (
            cancel_ev.len(),
            cancel_ev[0].1["outcome"].as_str(),
            cancel_ev[0].1["failure"].as_str()
        ),
        (1, "error", "none")
    );

    // Recycled completion (finish_recycling) emits outcome = "ok" with exact input_words.
    let ((), recyc_ev) = capture_work_diag(|| {
        let mut p = super::tests::make_ordinary_plan(3, 16);
        p.result = ResultForm::CountTopK {
            k: 4,
            count_slot: 0,
        };
        let reg = OwnerRegion::try_open(TrackedReservation::new("rcy", pool), 256 << 10, &p)
            .expect("open");
        let mut f = OwnerFold::try_open(p, reg, CancellationToken::new()).expect("fold");
        f.fold_partition(0, raw).expect("fold");
        let (_out, _kept) = f.finish_recycling("rcy", pool).expect("recycle");
    });
    assert_eq!(
        (
            recyc_ev.len(),
            recyc_ev[0].1["outcome"].as_str(),
            recyc_ev[0].2["input_words"]
        ),
        (1, "ok", 32)
    );

    // Dense fold records exact probe_ops (collisions + unique inserts).
    let ((), dense_ev) = capture_work_diag(|| {
        let mut p = super::tests::make_distinct_sum_plan(3, 16, ResultForm::Runs);
        p.rows = Some(100);
        p.dense = Some(DensePlan {
            lo: 10,
            span: 4,
            rider_entries: 1,
        });
        let reg =
            OwnerRegion::try_open(TrackedReservation::new("dn", pool), 4 << 20, &p).expect("open");
        let mut din = InMemoryPartitionInput::new(4);
        din.push_block(0, vec![10, 1, 5, 1, 10, 1, 5, 1, 12, 9, 3, 1, 10, 1, 5, 1]);
        let sched = [PartitionEntry {
            partition: 0,
            input: &din,
        }];
        let mut f = OwnerFold::try_open_two_round(p, reg, &sched, None, CancellationToken::new())
            .expect("open");
        f.fold_partition(0, &din).expect("dense fold");
        let _ = f.finish().expect("finish");
    });
    assert_eq!(dense_ev.len(), 1);
    assert_eq!(
        (
            dense_ev[0].1["outcome"].as_str(),
            dense_ev[0].2["input_words"],
            dense_ev[0].2["dense_domain_replays"],
            dense_ev[0].2["probe_ops"]
        ),
        ("ok", 24, 0, 6)
    );
}

/// Verifies multi-block 2-key 4-word compact `CountRep` folding summarizes
/// dispatch counts once on `owner_work_summary` with zero per-block
/// `compact_kernel_dispatch` log spam, and emits zero events when diagnostics
/// are off.
///
/// # Panics
///
/// Panics if per-block events are emitted, summary totals diverge from exact
/// folded blocks/records, mode isolation fails, or pool reservation leaks.
#[test]
fn compact_kernel_dispatch_summarized_without_per_block_spam() {
    const BLOCKS: usize = 256;
    const RECS_PER_BLOCK: usize = 64;
    let desc = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
        .expect("2x4 CountRep desc");
    assert_eq!(desc.words(), 4);

    let mut input = InMemoryPartitionInput::new(4);
    for b in 0..BLOCKS {
        let mut words = Vec::with_capacity(RECS_PER_BLOCK * 4);
        for r in 0..RECS_PER_BLOCK {
            let k0 = u64::try_from((b * RECS_PER_BLOCK + r) % 32).expect("k0");
            let k1 = 1_u64;
            let count = 1_u64;
            let rep = u64::try_from(r + 1).expect("rep");
            words.extend_from_slice(&[k0, k1, count, rep]);
        }
        input.push_block(0, words);
    }

    let run = |pool: &Arc<dyn MemoryPool>| {
        let plan = OwnerPlan {
            fold: FoldDesc::ordinary(desc.clone()),
            group_key: GroupKeyKind::Bytes,
            groups: 64,
            rows: Some(u64::try_from(BLOCKS * RECS_PER_BLOCK).expect("rows")),
            pbits: 0,
            result: ResultForm::Runs,
            dense: None,
            owners: 1,
            table_cap_override: None,
            key_cmp: None,
        };
        let reg = OwnerRegion::try_open(TrackedReservation::new("c2x4", pool), 2 << 20, &plan)
            .expect("open region");
        let mut fold = OwnerFold::try_open(plan, reg, CancellationToken::new()).expect("open fold");
        fold.fold_partition(0, &input).expect("fold");
        let out = fold.finish().expect("finish");
        assert_eq!(decode_runs_u64(out.words(), 4).len(), 32);
    };

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let off = crate::diagnostics::lock_work_diagnostics_off_for_test();
    let ((), off_ev) = capture_work_diag(|| run(&pool));
    assert!(off_ev.is_empty(), "diagnostics off must emit zero events");
    drop(off);

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("rt");
    let _on = rt.block_on(crate::diagnostics::enable_work_diagnostics_for_test());
    let ((), on_ev) = capture_work_diag(|| run(&pool));
    assert!(
        !on_ev.iter().any(|(n, _, _)| n == "compact_kernel_dispatch"),
        "per-block compact_kernel_dispatch must never emit"
    );
    assert_eq!(on_ev.len(), 1, "expected exactly one owner_work_summary");
    assert_eq!(on_ev[0].0, "owner_work_summary");
    assert_eq!(on_ev[0].1["outcome"], "ok");
    assert_eq!(
        on_ev[0].2["compact_kernel_2x4_blocks"],
        u64::try_from(BLOCKS).expect("blocks")
    );
    assert_eq!(
        on_ev[0].2["compact_kernel_2x4_records"],
        u64::try_from(BLOCKS * RECS_PER_BLOCK).expect("records")
    );
    assert_eq!(pool.reserved(), 0);
}
