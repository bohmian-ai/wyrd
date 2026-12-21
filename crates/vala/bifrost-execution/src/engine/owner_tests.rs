use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;

use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

use super::recovery_tests::FixedEst;
use super::*;
use crate::engine::block_store::BlockStore;
use crate::engine::distinct::{DistinctArg, RiderInput, emit_distinct_pairs};
use crate::engine::region::{
    DensePlan, GroupKeyKind, ROUND2_MIN_BYTES, RUN_DIR_OFF, dense_idx_bytes,
};
use crate::engine::t1::{BlockSink, T1, T1Plan};
use crate::engine::topk::{
    CancelPoll, CountTopConfig, KeyComponent, KeyTieCmp, KeyWordOrder, offer_count_topk,
    unpack_u32_pair,
};
use crate::engine::{DistinctDesc, FoldDesc, RecordDesc, SlotKind};
use crate::fused::test_support::count_thread_allocations;
use crate::resources::memory::TrackedReservation;
use crate::storage::dictionary::key::KeyHash;

/// Heap allocations for one [`OwnerRegion::try_open`] (`2`) and one
/// spill-backed [`OwnerFold`] `T1CancelRegistration` (`2`).
const REGION_ALLOCS: usize = 2;
const CANCEL_REG_ALLOCS: usize = 2;

/// Builds a default one-round signed-int `COUNT` owner plan for tests.
pub(super) fn make_ordinary_plan(pbits: u8, groups: usize) -> OwnerPlan {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    OwnerPlan {
        fold: FoldDesc::ordinary(desc),
        group_key: GroupKeyKind::SignedInt,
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

/// Builds `count` distinct 1024-word count records for owner replay tests.
pub(super) fn wide_count_block(count: u64) -> Vec<u64> {
    let mut block = Vec::with_capacity(usize::try_from(count).expect("count") * 1024);
    for k in 0..count {
        block.push(k);
        block.extend(std::iter::repeat_n(0_u64, 1022));
        block.push(1);
    }
    block
}

/// Runs the 250-group growing-reread fixture, returning partition visit count.
///
/// # Panics
///
/// Panics if region opening, folding, finishing, or output count fails.
pub(super) fn run_growing_reread_check(pool: &Arc<dyn MemoryPool>) -> usize {
    let desc = RecordDesc::try_new(1023, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    let mut plan = make_ordinary_plan(4, 250);
    plan.fold = FoldDesc::ordinary(desc);
    plan.table_cap_override = Some(TABLE_HDR_BYTES + 1024 * 8192);
    let region = OwnerRegion::try_open(TrackedReservation::new("reread", pool), 12 << 20, &plan)
        .expect("open");
    let mut fold = OwnerFold::try_open(plan, region, CancellationToken::new()).expect("fold");
    let mut raw = InMemoryPartitionInput::new(1024);
    raw.push_block(0, wide_count_block(250));
    let visits = Cell::new(0);
    let input = FixedEst {
        inner: &raw,
        est: None,
        visits: Some(&visits),
    };
    fold.fold_partition(0, &input).expect("fold");
    assert_eq!(
        unpack_u32_pair(fold.finish().expect("finish").words()[0]).0,
        250
    );
    visits.get()
}

#[test]
fn fill_threshold_and_single_reread() {
    assert_eq!(
        (fill_threshold(2), fill_threshold(8), fill_threshold(64)),
        (1, 7, 56)
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    assert_eq!(run_growing_reread_check(&pool), 2);
}

/// Folds `block` in a 64-slot grant-clamped owner and returns observed subdivisions.
/// # Panics
/// Panics if region opening, folding, or mutex locking fails.
pub(super) fn run_sub_branch_check(
    pool: &Arc<dyn MemoryPool>,
    est_override: Option<usize>,
    block: Vec<u64>,
) -> Vec<(usize, usize, u8, u8)> {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut plan = make_ordinary_plan(4, 250);
    plan.fold = FoldDesc::ordinary(
        RecordDesc::try_new(1023, 1, &[SlotKind::Count], Some(0), false).expect("8K"),
    );
    plan.table_cap_override = Some(TABLE_HDR_BYTES + 64 * 8192);
    let reg = OwnerRegion::try_open(TrackedReservation::new("b", pool), 2 << 20, &plan).expect("r");
    let mut fold = OwnerFold::try_open(plan, reg, CancellationToken::new()).expect("f");
    let seen_c = Arc::clone(&seen);
    fold.set_sub_observer(move |est, g, d, rr| seen_c.lock().expect("l").push((est, g, d, rr)));
    let mut raw = InMemoryPartitionInput::new(1024);
    raw.push_block(0, block);
    let input = FixedEst {
        inner: &raw,
        est: est_override,
        visits: None,
    };
    fold.fold_partition(0, &input).expect("fold");
    seen.lock().expect("l").clone()
}

#[test]
fn child_estimate_and_route_depth_are_exact() {
    assert_eq!(table_groups(100_000, 4, 16), 65_536);
    assert_eq!(table_groups(100_000, 11, 16), 100_000);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let mk_rec = |k: u64| {
        std::iter::once(k)
            .chain(std::iter::repeat_n(0, 1022))
            .chain([1])
    };
    let obs1 = run_sub_branch_check(&pool, None, (0..120_u64).flat_map(mk_rec).collect());
    assert!(obs1.iter().any(|&(e, g, d, _)| d == 1 && e == 16 && g == 8));

    let blk2: Vec<u64> = std::iter::repeat_n(0_u64, 65)
        .chain(1..=56_u64)
        .flat_map(mk_rec)
        .collect();
    let obs2 = run_sub_branch_check(&pool, Some(16), blk2);
    assert!(
        obs2.iter()
            .any(|&(e, g, d, _)| d == 1 && e == 16 && g == 16)
    );

    // Legal final depth (pbits=11, depth=17 => used_bits=62) vs >63 exhaustion.
    let mut plan_d = make_ordinary_plan(11, 4);
    plan_d.table_cap_override = Some(TABLE_HDR_BYTES + 4 * 16);
    let reg_ok = OwnerRegion::try_open(TrackedReservation::new("dok", &pool), 256 << 10, &plan_d)
        .expect("r");
    let mut fold_ok =
        OwnerFold::try_open(plan_d.clone(), reg_ok, CancellationToken::new()).expect("fok");
    let depths = Arc::new(std::sync::Mutex::new(Vec::new()));
    let d_c = Arc::clone(&depths);
    fold_ok.set_sub_observer(move |_, _, d, _| d_c.lock().expect("l").push(d));
    let mut in_ok = InMemoryPartitionInput::new(2);
    in_ok.push_block(
        0,
        [0_u64, 1, 2, 4]
            .into_iter()
            .flat_map(|v| [KeyHash::word_preimage(v), 1])
            .collect(),
    );
    fold_ok.fold_partition(0, &in_ok).expect("bit 62 ok");
    assert!(depths.lock().expect("l").contains(&17));
    assert_eq!(
        unpack_u32_pair(fold_ok.finish().expect("fin").words()[0]).0,
        4
    );

    let reg_ex = OwnerRegion::try_open(TrackedReservation::new("dex", &pool), 256 << 10, &plan_d)
        .expect("r");
    let mut fold_ex = OwnerFold::try_open(plan_d, reg_ex, CancellationToken::new()).expect("fex");
    let mut in_ex = InMemoryPartitionInput::new(2);
    in_ex.push_block(
        0,
        (0..5_u64)
            .flat_map(|v| [KeyHash::word_preimage(v), 1])
            .collect(),
    );
    assert!(matches!(
        fold_ex.fold_partition(0, &in_ex),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
}

#[test]
fn dense_boundary_and_observed_initialization() {
    assert!(dense_pays(64 * 1000, 32, 1000, 64 << 20));
    assert!(!dense_pays(64 * 1000 + 1, 32, 1000, 64 << 20));
    assert!(!dense_pays(1000, 32, 1000, 1000 * 36 - 1));

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let pair = RecordDesc::try_new(2, 1, &[SlotKind::SumI64], None, false).expect("pair");
    let acc = RecordDesc::try_new(
        1,
        1,
        &[SlotKind::Count, SlotKind::Count, SlotKind::SumI64],
        Some(0),
        false,
    )
    .expect("acc");
    let fold_desc = FoldDesc::try_distinct(
        pair,
        acc,
        DistinctDesc {
            group_words: 1,
            argument_words: 1,
            tags: 1,
            flags_word: None,
            null_argument_bit: None,
            count_slots: Arc::from([1]),
        },
    )
    .expect("fold");
    // Odd rider_entries=1 and odd span=3: packed index must not overlap acc[0].
    let plan = OwnerPlan {
        fold: fold_desc,
        group_key: GroupKeyKind::SignedInt,
        groups: 3,
        rows: Some(1000),
        pbits: 3,
        result: ResultForm::Runs,
        dense: Some(DensePlan {
            lo: 10,
            span: 3,
            rider_entries: 1,
        }),
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let mut region = OwnerRegion::try_open(TrackedReservation::new("dense", &pool), 4 << 20, &plan)
        .expect("open");
    assert!(region.layout().dense_active());
    let idx_words = dense_idx_bytes(3, 1).expect("idx") / 8;
    // Poison untouched 3rd accumulator (index 2 * 4 words = +8..+12) before folding 2 groups.
    region.split().dense[idx_words + 8] = 0xdead_beef;
    let mut input = InMemoryPartitionInput::new(4);
    input.push_block(0, vec![10, 1, 5, 1, 10, 2, 7, 1, 12, 9, 3, 1]);
    let schedule = [PartitionEntry {
        partition: 0,
        input: &input,
    }];
    let mut fold =
        OwnerFold::try_open_two_round(plan, region, &schedule, None, CancellationToken::new())
            .expect("fold");
    fold.fold_partition(0, &input).expect("fold p0");
    assert_eq!(fold.region_mut().split().dense[idx_words + 8], 0xdead_beef);
    let out = fold.finish().expect("finish");
    let recs = decode_runs_u64(out.words(), 4);
    let by_g: BTreeMap<u64, (u64, u64, u64)> =
        recs.iter().map(|r| (r[0], (r[1], r[2], r[3]))).collect();
    assert_eq!(by_g.get(&10), Some(&(1, 2, 12)));
    assert_eq!(by_g.get(&12), Some(&(1, 1, 3)));
}

fn build_dense_replay_fixture() -> (InMemoryPartitionInput, BTreeMap<u64, (u64, i64, u64)>) {
    let mut input = InMemoryPartitionInput::new(5);
    let (mut b0, mut b1) = (Vec::new(), Vec::new());
    let (mut branch0, mut arg) = (0_u64, 0_u64);
    let mut expected = BTreeMap::<u64, (u64, i64, u64)>::new();
    while branch0 < 24_000 {
        let g = branch0 % 8;
        if KeyHash::of(&[g, arg]).sub(3, 1) == 0 {
            b0.extend_from_slice(&[g, arg, 10, 100 + (arg % 50), 1]);
            b1.extend_from_slice(&[g, arg, 5, 20 + (arg % 50), 1]);
            let e = expected.entry(g).or_insert((0, 0, u64::MAX));
            e.0 += 1;
            e.1 += 15;
            e.2 = e.2.min(20 + (arg % 50));
            branch0 += 1;
        }
        arg += 1;
    }
    for i in 0..52_000_u64 {
        let g = i % 8;
        b0.extend_from_slice(&[g, 1_000_000 + i, 3, 500, 1]);
        let e = expected.entry(g).or_insert((0, 0, u64::MAX));
        e.0 += 1;
        e.1 += 3;
        e.2 = e.2.min(500);
    }
    input.push_block(0, b0);
    input.push_block(0, b1);
    (input, expected)
}

/// Builds a dense two-round replay [`OwnerPlan`] for `dense_replay_never_double_counts`.
fn build_dense_replay_plan() -> OwnerPlan {
    let pair =
        RecordDesc::try_new(2, 2, &[SlotKind::SumI64, SlotKind::MinCode], None, false).expect("p");
    let acc = RecordDesc::try_new(
        1,
        1,
        &[
            SlotKind::Count,
            SlotKind::Count,
            SlotKind::SumI64,
            SlotKind::MinCode,
        ],
        Some(0),
        false,
    )
    .expect("acc");
    let fold_desc = FoldDesc::try_distinct(
        pair,
        acc,
        DistinctDesc {
            group_words: 1,
            argument_words: 1,
            tags: 1,
            flags_word: None,
            null_argument_bit: None,
            count_slots: Arc::from([1]),
        },
    )
    .expect("fold");
    OwnerPlan {
        fold: fold_desc,
        group_key: GroupKeyKind::SignedInt,
        groups: 20,
        rows: Some(100_000),
        pbits: 3,
        result: ResultForm::Runs,
        dense: Some(DensePlan {
            lo: 0,
            span: 16,
            rider_entries: 2,
        }),
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    }
}

#[test]
fn dense_replay_never_double_counts() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let plan = build_dense_replay_plan();
    let region =
        OwnerRegion::try_open(TrackedReservation::new("replay", &pool), 3 << 20, &plan).expect("o");
    assert!(region.layout().dense_active());
    let (input, expected) = build_dense_replay_fixture();
    let schedule = [PartitionEntry {
        partition: 0,
        input: &input,
    }];
    let mut fold =
        OwnerFold::try_open_two_round(plan, region, &schedule, None, CancellationToken::new())
            .expect("fold");
    assert!(fold.dense_meta().is_some_and(|d| d.identity_eligible));
    let obs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let obs_c = Arc::clone(&obs);
    fold.set_sub_observer(move |_, _, d, rr| obs_c.lock().expect("l").push((d, rr)));
    fold.fold_partition(0, &input).expect("fold");
    let sub_log = obs.lock().expect("l");
    assert!(sub_log.contains(&(0, 1)) && sub_log.iter().any(|&(d, _)| d >= 2));
    drop(sub_log);
    let recs = decode_runs_u64(fold.finish().expect("finish").words(), 5);
    assert_eq!(recs.len(), 8);
    for r in recs {
        assert_eq!(r[1], 1);
        assert_eq!(
            (r[2], i64::from_ne_bytes(r[3].to_ne_bytes()), r[4]),
            expected[&r[0]]
        );
    }
}

fn tagged_fold_desc() -> FoldDesc {
    let pair =
        RecordDesc::try_new(4, 4, &[SlotKind::SumI64, SlotKind::Count], None, true).expect("pair");
    let acc = RecordDesc::try_new(
        2,
        2,
        &[
            SlotKind::Count,
            SlotKind::Count,
            SlotKind::SumI64,
            SlotKind::Count,
            SlotKind::Count,
        ],
        Some(0),
        true,
    )
    .expect("acc");
    FoldDesc::try_distinct(
        pair,
        acc,
        DistinctDesc {
            group_words: 1,
            argument_words: 1,
            tags: 2,
            flags_word: Some(3),
            null_argument_bit: Some(1),
            count_slots: Arc::from([1, 4]),
        },
    )
    .expect("fold")
}

#[test]
fn tagged_pairs_preserve_riders_and_null_only_groups() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let fold_desc = tagged_fold_desc();
    let pair_words = fold_desc.record.words();
    let mut t1_buf = vec![0_u64; (256 << 10) / 8];
    let mut t1 = T1::try_open(&mut t1_buf, &fold_desc.record, T1Plan::default()).expect("t1");
    let (parts, pbits) = (t1.geometry().parts, t1.geometry().pbits);
    let mut store =
        BlockStore::new(parts, pair_words, TrackedReservation::new("bs", &pool)).expect("bs");
    let mut scratch = vec![0_u64; pair_words];
    let rows = [
        (10_u64, true, 999_u64, true, 0_u64, 5_u64),
        (10_u64, true, 888_u64, true, 0_u64, 7_u64),
        (20_u64, false, 100_u64, false, 200_u64, 3_u64),
        (20_u64, false, 100_u64, true, 0_u64, 4_u64),
    ];
    for (g, n0, a0, n1, a1, s) in rows {
        let args = [
            DistinctArg {
                words: &[a0],
                is_null: n0,
            },
            DistinctArg {
                words: &[a1],
                is_null: n1,
            },
        ];
        let riders = RiderInput {
            words: &[s, 1],
            valid_words: &[0b11],
            null_seen: false,
        };
        emit_distinct_pairs(&fold_desc, &[g], 0, &args, &riders, &mut scratch, |rec| {
            t1.push(rec, &mut store)
        })
        .expect("emit");
    }
    t1.finish(&mut store).expect("t1 finish");

    let plan = OwnerPlan {
        fold: fold_desc,
        group_key: GroupKeyKind::SignedInt,
        groups: 16,
        rows: None,
        pbits,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let region = OwnerRegion::try_open(TrackedReservation::new("tagged", &pool), 512 << 10, &plan)
        .expect("open");
    let schedule: Vec<PartitionEntry<'_>> = (0..u32::try_from(parts).expect("u32"))
        .filter(|&p| store.estimated_records(p) > 0)
        .map(|p| PartitionEntry {
            partition: p,
            input: &store,
        })
        .collect();
    let mut fold =
        OwnerFold::try_open_two_round(plan, region, &schedule, None, CancellationToken::new())
            .expect("fold");
    fold.fold_scheduled().expect("fold scheduled");
    let got: BTreeMap<u64, (u64, u64, u64, u64)> =
        decode_runs_u64(fold.finish().expect("fin").words(), 8)
            .into_iter()
            .map(|r| (r[0], (r[3], r[6], r[4], r[5])))
            .collect();
    assert_eq!(got.get(&10), Some(&(0, 0, 12, 2)));
    assert_eq!(got.get(&20), Some(&(1, 1, 7, 2)));
}

#[test]
fn distinct_descriptors_reject_malformed_layouts() {
    let pair = RecordDesc::try_new(4, 4, &[SlotKind::SumI64], None, true).expect("pair");
    let bad_acc_kw = RecordDesc::try_new(
        3,
        3,
        &[
            SlotKind::Count,
            SlotKind::Count,
            SlotKind::SumI64,
            SlotKind::Count,
        ],
        Some(0),
        true,
    )
    .expect("acc");
    let mk_desc = |slots: &[usize]| DistinctDesc {
        group_words: 1,
        argument_words: 1,
        tags: 2,
        flags_word: Some(3),
        null_argument_bit: Some(1),
        count_slots: Arc::from(slots),
    };
    assert!(FoldDesc::try_distinct(pair.clone(), bad_acc_kw, mk_desc(&[1, 3])).is_err());

    let acc_ok = RecordDesc::try_new(
        2,
        2,
        &[
            SlotKind::Count,
            SlotKind::Count,
            SlotKind::SumI64,
            SlotKind::Count,
        ],
        Some(0),
        true,
    )
    .expect("acc_ok");
    assert!(FoldDesc::try_distinct(pair.clone(), acc_ok.clone(), mk_desc(&[1, 1])).is_err());
    assert!(FoldDesc::try_distinct(pair.clone(), acc_ok, mk_desc(&[1, 2])).is_err());
    assert!(
        crate::engine::distinct::extract_pair_tag_and_flag(&[1, 2, 0, 0], &mk_desc(&[1, 3]))
            .is_err()
    );
}

#[test]
fn single_arg_emission_pads_and_masks_nulls() {
    let s_pair = RecordDesc::try_new(4, 1, &[], None, false).expect("sp");
    let s_acc =
        RecordDesc::try_new(1, 1, &[SlotKind::Count, SlotKind::Count], Some(0), false).expect("sa");
    let s_fold = FoldDesc::try_distinct(
        s_pair,
        s_acc,
        DistinctDesc {
            group_words: 1,
            argument_words: 2,
            tags: 1,
            flags_word: Some(3),
            null_argument_bit: Some(0),
            count_slots: Arc::from([1]),
        },
    )
    .expect("s_fold");
    let mut scratch = vec![0_u64; 5];
    let mut emitted = Vec::new();
    let mut push = |words: &[u64], is_null: bool| {
        emit_distinct_pairs(
            &s_fold,
            &[7],
            0,
            &[DistinctArg { words, is_null }],
            &RiderInput::empty(),
            &mut scratch,
            |r| {
                emitted.push(r.to_vec());
                Ok(())
            },
        )
        .expect("emit");
    };
    push(&[42], false);
    push(&[99, 88], true);
    assert_eq!(emitted[0], vec![7, 42, 0, 0, 1]);
    assert_eq!(emitted[1], vec![7, 0, 0, 1, 1]);
}

#[test]
fn cancel_and_exhaustion_release_every_charge() {
    struct MidCancelInput<'a>(&'a InMemoryPartitionInput, CancellationToken);
    impl PartitionInput for MidCancelInput<'_> {
        fn estimated_records(&self, partition: u32) -> usize {
            self.0.estimated_records(partition)
        }
        fn visit_partition(
            &self,
            partition: u32,
            visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
        ) -> DataFusionResult<()> {
            let mut n = 0;
            self.0.visit_partition(partition, &mut |b| {
                n += 1;
                if n == 2 {
                    self.1.cancel();
                }
                visitor(b)
            })
        }
    }

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let plan = make_ordinary_plan(4, 16);
    let cancel = CancellationToken::new();
    let region = OwnerRegion::try_open(TrackedReservation::new("cancel", &pool), 256 << 10, &plan)
        .expect("open");
    let mut fold = OwnerFold::try_open(plan, region, cancel.clone()).expect("fold");
    let mut raw = InMemoryPartitionInput::new(2);
    raw.push_block(0, (0..200_u64).flat_map(|i| [i, 1]).collect());
    raw.push_block(0, (200..2500_u64).flat_map(|i| [i, 1]).collect());
    let mid = MidCancelInput(&raw, cancel);
    let err = fold.fold_partition(0, &mid).expect_err("mid-work cancel");
    assert!(matches!(err, DataFusionError::Execution(_)));
    drop(fold);
    assert_eq!(pool.reserved(), 0);

    // Post-admission exhaustion: region opens inside 300 KiB pool, then fails during runs output/spill.
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(300 << 10));
    let p_ex = make_ordinary_plan(3, 8);
    let reg_ex = OwnerRegion::try_open(
        TrackedReservation::new("post", &tight_pool),
        256 << 10,
        &p_ex,
    )
    .expect("open");
    let mut fold_ex = OwnerFold::try_open(p_ex, reg_ex, CancellationToken::new()).expect("fold");
    let mut big_in = InMemoryPartitionInput::new(2);
    big_in.push_block(0, (0..10_000_u64).flat_map(|i| [i, 1]).collect());
    let ex_err = fold_ex
        .fold_partition(0, &big_in)
        .expect_err("post-admit exhaust");
    assert!(matches!(ex_err, DataFusionError::ResourcesExhausted(_)));
    drop(fold_ex);
    assert_eq!(tight_pool.reserved(), 0);
}

#[test]
fn dense_invalid_domain_replays_all_partitions_from_both_paths() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let mut dense_plan = make_distinct_sum_plan(3, 16, ResultForm::Runs);
    dense_plan.rows = Some(1000);
    dense_plan.dense = Some(DensePlan {
        lo: 0,
        span: 10,
        rider_entries: 1,
    });
    let ord_plan = OwnerPlan {
        dense: None,
        ..dense_plan.clone()
    };
    let mut input = InMemoryPartitionInput::new(4);
    input.push_block(0, vec![1, 10, 5, 1, 2, 20, 6, 1]);
    input.push_block(1, vec![3, 30, 7, 1, 4, 40, 8, 1, 99, 50, 9, 1]);
    input.push_block(2, vec![5, 60, 11, 1]);
    let schedule = [
        PartitionEntry {
            partition: 0,
            input: &input,
        },
        PartitionEntry {
            partition: 1,
            input: &input,
        },
        PartitionEntry {
            partition: 2,
            input: &input,
        },
    ];
    let run = |p: OwnerPlan| {
        let r = OwnerRegion::try_open(TrackedReservation::new("p", &pool), 2 << 20, &p).expect("r");
        let mut f = OwnerFold::try_open_two_round(p, r, &schedule, None, CancellationToken::new())
            .expect("f");
        f.fold_scheduled().expect("fold");
        decode_runs_u64(f.finish().expect("fin").words(), 4)
            .into_iter()
            .map(|rec| (rec[0], (rec[1], rec[2], rec[3])))
            .collect::<BTreeMap<_, _>>()
    };
    assert_eq!(run(dense_plan), run(ord_plan));
}

#[test]
fn nonidentity_dense_invalid_domain_replays_all_partitions() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let pair = RecordDesc::try_new(3, 1, &[SlotKind::SumI64], None, false).expect("pair2");
    let acc = RecordDesc::try_new(
        1,
        1,
        &[SlotKind::Count, SlotKind::Count, SlotKind::SumI64],
        Some(0),
        false,
    )
    .expect("acc2");
    let fold_desc = FoldDesc::try_distinct(
        pair,
        acc,
        DistinctDesc {
            group_words: 1,
            argument_words: 2,
            tags: 1,
            flags_word: None,
            null_argument_bit: None,
            count_slots: Arc::from([1]),
        },
    )
    .expect("fold2");
    let p_ni = OwnerPlan {
        fold: fold_desc,
        group_key: GroupKeyKind::SignedInt,
        groups: 8,
        rows: Some(1000),
        pbits: 3,
        result: ResultForm::Runs,
        dense: Some(DensePlan {
            lo: 0,
            span: 10,
            rider_entries: 1,
        }),
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let mut in2 = InMemoryPartitionInput::new(5);
    in2.push_block(0, vec![1, 10, 0, 5, 1]);
    in2.push_block(1, vec![2, 20, 0, 6, 1, 99, 30, 0, 7, 1]);
    let r_ni =
        OwnerRegion::try_open(TrackedReservation::new("ni", &pool), 2 << 20, &p_ni).expect("ni");
    let schedule = [
        PartitionEntry {
            partition: 0,
            input: &in2,
        },
        PartitionEntry {
            partition: 1,
            input: &in2,
        },
    ];
    let mut f_ni =
        OwnerFold::try_open_two_round(p_ni, r_ni, &schedule, None, CancellationToken::new())
            .expect("f_ni");
    f_ni.fold_partition(0, &in2).expect("p0");
    f_ni.fold_partition(1, &in2).expect("p1");
    let got_ni: BTreeMap<u64, u64> = decode_runs_u64(f_ni.finish().expect("fin").words(), 4)
        .into_iter()
        .map(|rec| (rec[0], rec[2]))
        .collect();
    assert_eq!(got_ni, BTreeMap::from([(1, 1), (2, 1), (99, 1)]));
}

fn assert_short_topk_scan_cancels() {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("d");
    let mut res = vec![0_u64; OWNER_HDR_BYTES / 8 + 16 * 2];
    let mut hdr = OwnerHeader {
        len: 0,
        n: 16,
        table_off: 0,
        worst: 0,
        round2_off: 0,
        resume: 0,
        total_bytes: 0,
        groups: 0,
        records: 0,
        thr: 0,
        key_lo: i64::MAX,
        key_hi: i64::MIN,
    };
    let c_short = CancellationToken::new();
    let mut poll = CancelPoll::new(&c_short);
    poll.set_trip_after_polls(Some(2));
    let key_cmp = KeyTieCmp::default();
    let cfg = CountTopConfig {
        desc: &desc,
        count_slot: 0,
        key_cmp: &key_cmp,
    };
    let mut hit_err = None;
    for i in 0..500_u64 {
        if let Err(e) = offer_count_topk(&mut res, &mut hdr, 16, cfg, &[i, i + 1], &mut poll) {
            hit_err = Some(e);
            break;
        }
    }
    assert!(matches!(hit_err, Some(DataFusionError::Execution(_))));
    assert_eq!(poll.polls(), 2);
}

fn assert_round2_replay_cancels(pool: &Arc<dyn MemoryPool>) {
    struct CancelOnSpill {
        store: BlockStore,
        cancel: CancellationToken,
        flushes: usize,
        trip_flush: usize,
    }
    impl BlockSink for CancelOnSpill {
        fn flush_block(
            &mut self,
            part: u32,
            records: &[u64],
            count: usize,
        ) -> DataFusionResult<()> {
            self.flushes += 1;
            if self.flushes >= self.trip_flush {
                self.cancel.cancel();
            }
            self.store.flush_block(part, records, count)
        }
    }
    impl PartitionInput for CancelOnSpill {
        fn estimated_records(&self, partition: u32) -> usize {
            self.store.estimated_records(partition)
        }
        fn visit_partition(
            &self,
            partition: u32,
            visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
        ) -> DataFusionResult<()> {
            self.store.visit_partition(partition, visitor)
        }
    }

    let r2_plan = make_distinct_sum_plan(
        3,
        500,
        ResultForm::CountTopK {
            k: 16,
            count_slot: 1,
        },
    );
    let mut raw2 = InMemoryPartitionInput::new(4);
    for p in 0..4_u32 {
        let blk = (0..64_u64)
            .flat_map(|j| {
                let g = u64::from(p) * 64 + j;
                [g, g, 1, 1]
            })
            .collect();
        raw2.push_block(p, blk);
    }
    let r2_reg =
        OwnerRegion::try_open(TrackedReservation::new("r2c", pool), 8_776, &r2_plan).expect("o");
    let c_r2 = CancellationToken::new();
    let mut spill = CancelOnSpill {
        store: BlockStore::new(16, 4, TrackedReservation::new("r2sp", pool)).expect("bs"),
        cancel: c_r2.clone(),
        flushes: 0,
        trip_flush: 2,
    };
    let schedule = [
        PartitionEntry {
            partition: 0,
            input: &raw2,
        },
        PartitionEntry {
            partition: 1,
            input: &raw2,
        },
        PartitionEntry {
            partition: 2,
            input: &raw2,
        },
        PartitionEntry {
            partition: 3,
            input: &raw2,
        },
    ];
    let mut r2_fold =
        OwnerFold::try_open_two_round(r2_plan, r2_reg, &schedule, Some(&mut spill), c_r2)
            .expect("f");
    assert!(matches!(
        r2_fold.fold_scheduled(),
        Err(DataFusionError::Execution(_))
    ));
    drop(r2_fold);
    drop(spill);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn topk_sort_and_round2_cancel_poll_within_1024_comparisons() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let mut plan = make_ordinary_plan(3, 256);
    plan.result = ResultForm::CountTopK {
        k: 256,
        count_slot: 0,
    };
    let cancel = CancellationToken::new();
    let region = OwnerRegion::try_open(TrackedReservation::new("topk_c", &pool), 512 << 10, &plan)
        .expect("o");
    let mut fold = OwnerFold::try_open(plan, region, cancel).expect("fold");
    let mut input = InMemoryPartitionInput::new(2);
    input.push_block(0, (0..256_u64).flat_map(|i| [i, i + 1]).collect());
    fold.fold_partition(0, &input).expect("fold");
    fold.set_sort_trip_after_polls(Some(2));
    assert!(matches!(fold.finish(), Err(DataFusionError::Execution(_))));
    assert_eq!(pool.reserved(), 0);
    assert_short_topk_scan_cancels();
    assert_round2_replay_cancels(&pool);
}

/// Builds a two-round distinct `SUM` [`OwnerPlan`] over `[group, arg, sum,
/// flags]` pair records with `pbits` partition bits, `groups` estimated
/// groups, and the requested `result` form.
///
/// # Panics
///
/// Panics if a record or fold descriptor is rejected.
pub(super) fn make_distinct_sum_plan(pbits: u8, groups: usize, result: ResultForm) -> OwnerPlan {
    let pair = RecordDesc::try_new(2, 1, &[SlotKind::SumI64], None, false).expect("pair");
    let acc = RecordDesc::try_new(
        1,
        1,
        &[SlotKind::Count, SlotKind::Count, SlotKind::SumI64],
        Some(0),
        false,
    )
    .expect("acc");
    OwnerPlan {
        fold: FoldDesc::try_distinct(
            pair,
            acc,
            DistinctDesc {
                group_words: 1,
                argument_words: 1,
                tags: 1,
                flags_word: None,
                null_argument_bit: None,
                count_slots: Arc::from([1]),
            },
        )
        .expect("fold"),
        group_key: GroupKeyKind::SignedInt,
        groups,
        rows: Some(10_000),
        pbits,
        result,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    }
}

/// Replayable [`PartitionInput`] wrapper counting `visit_partition` calls per
/// source partition (`0..8`).
struct VisitCounted<'a>(&'a InMemoryPartitionInput, Cell<[usize; 8]>);
impl PartitionInput for VisitCounted<'_> {
    /// Returns the estimated record count for partition `p`.
    fn estimated_records(&self, p: u32) -> usize {
        self.0.estimated_records(p)
    }

    /// Increments the visit counter for `p` and delegates block iteration to
    /// the wrapped [`InMemoryPartitionInput`].
    ///
    /// # Errors
    ///
    /// Propagates any read, decode, or cancellation error from the wrapped
    /// input.
    fn visit_partition(
        &self,
        p: u32,
        v: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        let mut c = self.1.get();
        c[p as usize] += 1;
        self.1.set(c);
        self.0.visit_partition(p, v)
    }
}

/// Caller-owned preallocated Round-2 spill store performing zero heap
/// allocations during `flush_block` and `visit_partition` while recording live
/// [`MemoryPool`] reservations observed inside callbacks.
struct PreallocatedSpill {
    parts: Vec<Vec<u64>>,
    rec_words: usize,
    total_records: usize,
    flush_calls: usize,
    visit_calls: Cell<usize>,
    min_flush_reserved: usize,
    min_visit_reserved: Cell<usize>,
    report_zero_estimates: bool,
    pool: Arc<dyn MemoryPool>,
    reservation: TrackedReservation,
}

impl PreallocatedSpill {
    /// Allocates and pre-admits `num_parts` fixed-capacity spill buffers
    /// holding `cap_records_per_part` records of `rec_words` words each.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` refuses the
    /// upfront spill reservation.
    fn try_new(
        num_parts: usize,
        rec_words: usize,
        cap_records_per_part: usize,
        pool: &Arc<dyn MemoryPool>,
        label: &'static str,
    ) -> DataFusionResult<Self> {
        let mut reservation = TrackedReservation::new(label, pool);
        let words_per_part = cap_records_per_part * rec_words;
        let bytes = num_parts * (words_per_part * 8 + size_of::<Vec<u64>>());
        reservation.try_grow(bytes)?;
        let parts = (0..num_parts)
            .map(|_| Vec::with_capacity(words_per_part))
            .collect();
        Ok(Self {
            parts,
            rec_words,
            total_records: 0,
            flush_calls: 0,
            visit_calls: Cell::new(0),
            min_flush_reserved: usize::MAX,
            min_visit_reserved: Cell::new(usize::MAX),
            report_zero_estimates: false,
            pool: Arc::clone(pool),
            reservation,
        })
    }

    /// Returns bytes currently held by this spill store's reservation.
    #[must_use]
    const fn reserved_bytes(&self) -> usize {
        self.reservation.reserved()
    }
}

impl BlockSink for PreallocatedSpill {
    /// Appends `records` into preallocated partition storage without allocating
    /// and records the live pool reservation during the flush callback.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if preallocated capacity
    /// for `part` is exceeded or [`DataFusionError::Plan`] on bad length.
    fn flush_block(&mut self, part: u32, records: &[u64], count: usize) -> DataFusionResult<()> {
        if records.len() != count * self.rec_words {
            return Err(DataFusionError::Plan("invalid spill block len".to_owned()));
        }
        let buf = &mut self.parts[part as usize];
        if buf.len() + records.len() > buf.capacity() {
            return Err(DataFusionError::ResourcesExhausted(
                "preallocated spill partition exceeded".to_owned(),
            ));
        }
        buf.extend_from_slice(records);
        self.total_records += count;
        self.flush_calls += 1;
        self.min_flush_reserved = self.min_flush_reserved.min(self.pool.reserved());
        Ok(())
    }
}

impl PartitionInput for PreallocatedSpill {
    /// Returns `0` when `report_zero_estimates` is enabled, otherwise exact
    /// buffered record count for `partition`.
    fn estimated_records(&self, partition: u32) -> usize {
        if self.report_zero_estimates {
            0
        } else {
            self.parts[partition as usize].len() / self.rec_words
        }
    }

    /// Yields preallocated partition blocks without allocating and records the
    /// live pool reservation during replay callbacks.
    ///
    /// # Errors
    ///
    /// Propagates any visitor error.
    fn visit_partition(
        &self,
        partition: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        self.visit_calls.set(self.visit_calls.get() + 1);
        self.min_visit_reserved
            .set(self.min_visit_reserved.get().min(self.pool.reserved()));
        let buf = &self.parts[partition as usize];
        if !buf.is_empty() {
            let _ = visitor(buf)?;
        }
        Ok(())
    }
}

/// Verifies Round-2 shared `T1` spill overflow under an exact `8,776`-byte
/// grant with preallocated spill, only the owner region's allocations,
/// live callback reservation continuity, and exact multiplicity across all 80
/// groups.
#[test]
fn round2_shared_t1_handles_min_grant_and_spill() {
    let plan = make_distinct_sum_plan(
        4,
        500,
        ResultForm::CountTopK {
            k: 16,
            count_slot: 1,
        },
    );
    let min_bytes = OWNER_HDR_BYTES + 16 * 32 + 2 * ROUND2_MIN_BYTES;
    assert_eq!(min_bytes, 8_776);
    let exact_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut input = InMemoryPartitionInput::new(4);
    for p in 0..8_u32 {
        let mut blk: Vec<u64> = (0..80_u64).flat_map(|g| [g, u64::from(p), 2, 1]).collect();
        if p == 0 {
            for g in 0..16_u64 {
                blk.extend((0..(16 - g)).flat_map(|a| [g, 100 + a, 2, 1]));
            }
        }
        input.push_block(p, blk);
    }
    let counted = VisitCounted(&input, Cell::new([0; 8]));
    let mut r2_store =
        PreallocatedSpill::try_new(16, 4, 256, &exact_pool, "r2s").expect("prealloc");
    let spill_bytes = r2_store.reserved_bytes();
    let schedule: Vec<PartitionEntry<'_>> = (0..8_u32)
        .map(|p| PartitionEntry {
            partition: p,
            input: &counted,
        })
        .collect();
    let res = TrackedReservation::new("r2min", &exact_pool);
    let cancel = CancellationToken::new();
    let ((out, flushed, flushes), allocs) = count_thread_allocations(|| {
        let region = OwnerRegion::try_open(res, min_bytes, &plan).expect("open 8776");
        let mut fold =
            OwnerFold::try_open_two_round(plan, region, &schedule, Some(&mut r2_store), cancel)
                .expect("fold");
        fold.fold_scheduled().expect("fold scheduled");
        let flushed = fold.round2_flushed();
        let flushes = fold.round2_flushes();
        (fold.finish().expect("finish"), flushed, flushes)
    });
    assert_eq!(allocs, REGION_ALLOCS + CANCEL_REG_ALLOCS);
    assert!(flushed && flushes >= 2);
    assert!(counted.1.get().iter().all(|&c| (1..=9).contains(&c)));
    assert!(r2_store.flush_calls >= 2 && r2_store.visit_calls.get() >= 1);
    assert!(r2_store.min_flush_reserved >= min_bytes + spill_bytes);
    assert!(r2_store.min_visit_reserved.get() >= min_bytes + spill_bytes);
    let base = OWNER_HDR_BYTES / 8;
    for i in 0..16_usize {
        let cnt = 24 - u64::try_from(i).expect("i fits");
        assert_eq!(
            &out.words()[base + i * 4..base + (i + 1) * 4],
            &[u64::try_from(i).expect("i fits"), 1, cnt, cnt * 2]
        );
    }
    drop(out);
    drop(r2_store);
    assert_eq!(exact_pool.reserved(), 0);
    verify_min_spill_all_80_groups(&input, &exact_pool);
}

/// Verifies exact complete multiplicity across all 80 groups under forced
/// Round-2 spill overflow via `ResultForm::Runs`.
fn verify_min_spill_all_80_groups(input: &InMemoryPartitionInput, pool: &Arc<dyn MemoryPool>) {
    let plan = make_distinct_sum_plan(4, 500, ResultForm::Runs);
    let min_bytes = plan.min_bytes().expect("min");
    let mut spill = PreallocatedSpill::try_new(16, 4, 256, pool, "r2runs").expect("spill");
    let spill_bytes = spill.reserved_bytes();
    let schedule: Vec<PartitionEntry<'_>> = (0..8_u32)
        .map(|p| PartitionEntry {
            partition: p,
            input,
        })
        .collect();
    let res = TrackedReservation::new("r2runs_own", pool);
    let cancel = CancellationToken::new();
    let (out, allocs) = count_thread_allocations(|| {
        let reg = OwnerRegion::try_open(res, min_bytes, &plan).expect("open");
        let mut fold =
            OwnerFold::try_open_two_round(plan, reg, &schedule, Some(&mut spill), cancel)
                .expect("fold");
        fold.fold_scheduled().expect("r1");
        fold.finish().expect("fin")
    });
    assert_eq!(allocs, REGION_ALLOCS + CANCEL_REG_ALLOCS);
    assert!(spill.min_flush_reserved >= min_bytes + spill_bytes);
    assert!(spill.min_visit_reserved.get() >= min_bytes + spill_bytes);
    let decoded = decode_runs_u64(out.words(), 4);
    assert_eq!(decoded.len(), 80);
    let by_key: BTreeMap<u64, (u64, u64, u64)> = decoded
        .into_iter()
        .map(|r| (r[0], (r[1], r[2], r[3])))
        .collect();
    assert_eq!(by_key.len(), 80);
    for g in 0..80_u64 {
        let cnt = if g < 16 { 24 - g } else { 8 };
        assert_eq!(by_key.get(&g), Some(&(1, cnt, cnt * 2)));
    }
    drop(out);
    drop(spill);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn multi_store_domain_miss_replays_prior_stores() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let mut dense_plan = make_distinct_sum_plan(3, 16, ResultForm::Runs);
    dense_plan.rows = Some(1000);
    dense_plan.dense = Some(DensePlan {
        lo: 0,
        span: 10,
        rider_entries: 1,
    });
    let ord_plan = OwnerPlan {
        dense: None,
        ..dense_plan.clone()
    };
    let mut store_a = InMemoryPartitionInput::new(4);
    store_a.push_block(0, vec![1, 10, 5, 1, 2, 20, 6, 1]);
    let mut store_b = InMemoryPartitionInput::new(4);
    store_b.push_block(1, vec![3, 30, 7, 1, 99, 50, 9, 1]);
    let schedule = [
        PartitionEntry {
            partition: 0,
            input: &store_a,
        },
        PartitionEntry {
            partition: 1,
            input: &store_b,
        },
    ];
    let run = |p: OwnerPlan| {
        let r =
            OwnerRegion::try_open(TrackedReservation::new("ms", &pool), 2 << 20, &p).expect("r");
        let mut f = OwnerFold::try_open_two_round(p, r, &schedule, None, CancellationToken::new())
            .expect("f");
        f.fold_partition(0, &store_a).expect("p0");
        f.fold_partition(1, &store_b).expect("p1");
        decode_runs_u64(f.finish().expect("fin").words(), 4)
            .into_iter()
            .map(|rec| (rec[0], (rec[1], rec[2], rec[3])))
            .collect::<BTreeMap<_, _>>()
    };
    let got = run(dense_plan);
    assert_eq!(got, run(ord_plan));
    assert_eq!(got.len(), 4);
    assert_eq!(got.get(&1), Some(&(1, 1, 5)));
    assert_eq!(got.get(&99), Some(&(1, 1, 9)));
}

#[test]
fn non_spilling_distinct_three_key_collision_no_duplicate() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let mut plan = make_distinct_sum_plan(3, 16, ResultForm::Runs);
    plan.rows = Some(100);
    let region =
        OwnerRegion::try_open(TrackedReservation::new("tvc", &pool), 256 << 10, &plan).expect("r");
    let dummy_in = InMemoryPartitionInput::new(4);
    let dummy_sched = [PartitionEntry {
        partition: 0,
        input: &dummy_in,
    }];
    let fold = OwnerFold::try_open_two_round(
        plan.clone(),
        region,
        &dummy_sched,
        None,
        CancellationToken::new(),
    )
    .expect("f");
    let r2_cap = fold.exec.round2_t1.expect("r2").geo.cap;
    assert!(r2_cap >= 32);
    let shift = 64 - r2_cap.trailing_zeros();
    let (g0, g1, g2) = (
        KeyHash::word_preimage(5_u64 << shift),
        KeyHash::word_preimage((5_u64 << shift) | 1),
        KeyHash::word_preimage((5_u64 << shift) | 2),
    );
    drop(fold);
    let mut input = InMemoryPartitionInput::new(4);
    input.push_block(0, vec![g0, 10, 7, 1, g1, 20, 11, 1, g2, 30, 13, 1]);
    let schedule = [PartitionEntry {
        partition: 0,
        input: &input,
    }];
    let region2 = OwnerRegion::try_open(TrackedReservation::new("tvc2", &pool), 256 << 10, &plan)
        .expect("r2");
    let mut fold2 =
        OwnerFold::try_open_two_round(plan, region2, &schedule, None, CancellationToken::new())
            .expect("f2");
    fold2.fold_partition(0, &input).expect("fold");
    assert!(!fold2.round2_flushed());
    let by_g: BTreeMap<u64, (u64, u64, u64)> =
        decode_runs_u64(fold2.finish().expect("fin").words(), 4)
            .into_iter()
            .map(|r| (r[0], (r[1], r[2], r[3])))
            .collect();
    assert_eq!(by_g.get(&g0), Some(&(1, 1, 7)));
    assert_eq!(by_g.get(&g1), Some(&(1, 1, 11)));
    assert_eq!(by_g.get(&g2), Some(&(1, 1, 13)));
}

#[test]
fn round2_partition_bits_preserve_unknown_and_constrained() {
    let pair = RecordDesc::try_new(2, 1, &[SlotKind::SumI64], None, false).expect("pair");
    let acc = RecordDesc::try_new(
        1,
        1,
        &[SlotKind::Count, SlotKind::Count, SlotKind::SumI64],
        Some(0),
        false,
    )
    .expect("acc");
    let fold_desc = FoldDesc::try_distinct(
        pair,
        acc,
        DistinctDesc {
            group_words: 1,
            argument_words: 1,
            tags: 1,
            flags_word: None,
            null_argument_bit: None,
            count_slots: Arc::from([1]),
        },
    )
    .expect("fold");
    let mut r2_buf = vec![0_u64; (128 << 10) / 8];
    let unknown_plan = OwnerPlan {
        fold: fold_desc,
        group_key: GroupKeyKind::SignedInt,
        groups: 0,
        rows: None,
        pbits: 4,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let s_unk = open_round2_t1(&mut r2_buf, &unknown_plan, 32 << 10).expect("unk");
    assert_eq!(s_unk.geo.pbits, 3);
    assert_eq!(s_unk.geo.parts, 8);

    let constrained_plan = OwnerPlan {
        groups: 200_000,
        ..unknown_plan
    };
    let s_con = open_round2_t1(&mut r2_buf, &constrained_plan, 32 << 10).expect("con");
    assert_eq!(s_con.geo.pbits, 4);
    assert_eq!(s_con.geo.parts, 16);
}

#[test]
fn prepared_descriptors_zero_alloc_across_reduce_subdivide_and_round2() {
    let (_, pos_ctrl) = count_thread_allocations(|| std::hint::black_box(vec![1_u64, 2, 3, 4]));
    assert!(pos_ctrl > 0);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let mut plan_sub = make_ordinary_plan(3, 16);
    plan_sub.table_cap_override = Some(TABLE_HDR_BYTES + 64 * 16);
    let reg_sub =
        OwnerRegion::try_open(TrackedReservation::new("sub", &pool), 256 << 10, &plan_sub)
            .expect("r");
    let mut f_sub = OwnerFold::try_open(plan_sub, reg_sub, CancellationToken::new()).expect("f");
    let mut in_sub = InMemoryPartitionInput::new(2);
    in_sub.push_block(0, (0..120_u64).flat_map(|i| [i, 1]).collect());
    let ((), allocs_1r) = count_thread_allocations(|| {
        f_sub.fold_partition(0, &in_sub).expect("sub");
        let _ = f_sub.finish().expect("fin");
    });
    assert_eq!(allocs_1r, 0);

    let pair = RecordDesc::try_new(2, 1, &[SlotKind::SumI64], None, false).expect("pair");
    let acc = RecordDesc::try_new(
        1,
        1,
        &[SlotKind::Count, SlotKind::Count, SlotKind::SumI64],
        Some(0),
        false,
    )
    .expect("acc");
    let d_plan = OwnerPlan {
        fold: FoldDesc::try_distinct(
            pair,
            acc,
            DistinctDesc {
                group_words: 1,
                argument_words: 1,
                tags: 1,
                flags_word: None,
                null_argument_bit: None,
                count_slots: Arc::from([1]),
            },
        )
        .expect("f"),
        group_key: GroupKeyKind::SignedInt,
        groups: 32,
        rows: Some(100),
        pbits: 3,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let d_reg = OwnerRegion::try_open(TrackedReservation::new("d0", &pool), 512 << 10, &d_plan)
        .expect("dr");
    let mut d_in = InMemoryPartitionInput::new(4);
    d_in.push_block(0, vec![1, 10, 5, 1, 1, 20, 7, 1, 2, 10, 3, 1]);
    let schedule = [PartitionEntry {
        partition: 0,
        input: &d_in,
    }];
    let cancel_2r = CancellationToken::new();
    let ((), allocs_2r) = count_thread_allocations(|| {
        let mut d_fold =
            OwnerFold::try_open_two_round(d_plan, d_reg, &schedule, None, cancel_2r).expect("df");
        d_fold.fold_partition(0, &d_in).expect("d0");
        let _ = d_fold.finish().expect("dfin");
    });
    assert_eq!(allocs_2r, 0);
}

fn make_extrema_distinct_plan() -> OwnerPlan {
    let pair =
        RecordDesc::try_new(2, 1, &[SlotKind::MinI64, SlotKind::MaxI64], None, true).expect("p");
    let acc = RecordDesc::try_new(
        1,
        1,
        &[
            SlotKind::Count,
            SlotKind::Count,
            SlotKind::MinI64,
            SlotKind::MaxI64,
        ],
        Some(0),
        true,
    )
    .expect("a");
    OwnerPlan {
        fold: FoldDesc::try_distinct(
            pair,
            acc,
            DistinctDesc {
                group_words: 1,
                argument_words: 1,
                tags: 1,
                flags_word: None,
                null_argument_bit: None,
                count_slots: Arc::from([1]),
            },
        )
        .expect("f"),
        group_key: GroupKeyKind::SignedInt,
        groups: 8,
        rows: Some(100),
        pbits: 3,
        result: ResultForm::CountTopK {
            k: 1,
            count_slot: 1,
        },
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    }
}

#[test]
fn extrema_validity_and_distinct_topk_parity() {
    for kind in [
        SlotKind::MinI64,
        SlotKind::MaxI64,
        SlotKind::MinU64,
        SlotKind::MaxU64,
        SlotKind::MinF64,
        SlotKind::MaxF64,
        SlotKind::MaxCode,
        SlotKind::BitAnd,
    ] {
        assert!(RecordDesc::try_new(1, 1, &[kind], None, false).is_err());
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let plan = make_extrema_distinct_plan();
    let mut input = InMemoryPartitionInput::new(6);
    let (neg5, neg2) = ((-5_i64).cast_unsigned(), (-2_i64).cast_unsigned());
    input.push_block(
        0,
        vec![
            1, 10, 5, neg5, 1, 0b11, 2, 10, 8, neg2, 1, 0b11, 2, 20, 0, 0, 1, 0x0100, 2, 30, 9,
            neg5, 1, 0b11, 3, 10, 4, neg2, 1, 0b11, 3, 20, 6, neg5, 1, 0b11,
        ],
    );
    let reg =
        OwnerRegion::try_open(TrackedReservation::new("tk", &pool), 256 << 10, &plan).expect("r");
    let schedule = [PartitionEntry {
        partition: 0,
        input: &input,
    }];
    let mut f = OwnerFold::try_open_two_round(plan, reg, &schedule, None, CancellationToken::new())
        .expect("f");
    f.fold_partition(0, &input).expect("p0");
    let out = f.finish().expect("fin");
    let b = OWNER_HDR_BYTES / 8;
    assert_eq!(out.words()[b..b + 4], [2, 1, 3, 8]);
    assert_eq!(out.words()[b + 4].cast_signed(), -2);
}

/// Builds a dense multi-tag `CountTopK(k=1)` [`OwnerPlan`] for agreement testing.
fn build_k1_multitag_plan() -> OwnerPlan {
    let pair = RecordDesc::try_new(3, 1, &[SlotKind::SumI64], None, false).expect("p");
    let acc = RecordDesc::try_new(
        1,
        1,
        &[
            SlotKind::Count,
            SlotKind::Count,
            SlotKind::SumI64,
            SlotKind::Count,
        ],
        Some(0),
        false,
    )
    .expect("a");
    let fold_desc = FoldDesc::try_distinct(
        pair,
        acc,
        DistinctDesc {
            group_words: 1,
            argument_words: 1,
            tags: 2,
            flags_word: None,
            null_argument_bit: None,
            count_slots: Arc::from([1, 3]),
        },
    )
    .expect("f");
    OwnerPlan {
        fold: fold_desc,
        group_key: GroupKeyKind::SignedInt,
        groups: 8,
        rows: Some(1000),
        pbits: 3,
        result: ResultForm::CountTopK {
            k: 1,
            count_slot: 3,
        },
        dense: Some(DensePlan {
            lo: 0,
            span: 10,
            rider_entries: 1,
        }),
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    }
}

#[test]
fn dense_and_ordinary_k1_and_multitag_agree() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let dense_plan = build_k1_multitag_plan();
    let ord_plan = OwnerPlan {
        dense: None,
        ..dense_plan.clone()
    };
    let mut input = InMemoryPartitionInput::new(5);
    input.push_block(
        0,
        vec![
            1, 0, 10, 5, 1, 1, 1, 20, 0, 1, 2, 0, 10, 3, 1, 2, 1, 20, 0, 1, 2, 1, 21, 0, 1, 3, 0,
            10, 9, 1, 3, 1, 20, 0, 1, 2, 1, 22, 0, 1,
        ],
    );
    let schedule = [PartitionEntry {
        partition: 0,
        input: &input,
    }];
    let run = |p: OwnerPlan| {
        let r =
            OwnerRegion::try_open(TrackedReservation::new("k1", &pool), 2 << 20, &p).expect("r");
        let mut f = OwnerFold::try_open_two_round(p, r, &schedule, None, CancellationToken::new())
            .expect("f");
        f.fold_partition(0, &input).expect("p0");
        f.finish().expect("fin").words()[OWNER_HDR_BYTES / 8..OWNER_HDR_BYTES / 8 + 5].to_vec()
    };
    let got_d = run(dense_plan);
    assert_eq!(got_d, run(ord_plan));
    assert_eq!(got_d, vec![2, 1, 1, 3, 3]);
}

/// Verifies 65+ partition dense-to-ordinary domain-miss recovery performs only
/// the owner region's allocations under an exact 2 MiB grant and produces
/// exact complete multiplicity across all 65 groups.
#[test]
fn two_round_65_plus_parts_and_recovery_zero_alloc_under_exact_grant() {
    let mut plan = make_distinct_sum_plan(7, 16, ResultForm::Runs);
    plan.dense = Some(DensePlan {
        lo: 0,
        span: 64,
        rider_entries: 1,
    });
    let mut input = InMemoryPartitionInput::new(4);
    for p in 0..70_u32 {
        let key = if p == 66 { 999_u64 } else { u64::from(p % 64) };
        input.push_block(p, vec![key, u64::from(p) + 10, 3, 1]);
    }
    let schedule: Vec<PartitionEntry<'_>> = (0..70_u32)
        .map(|p| PartitionEntry {
            partition: p,
            input: &input,
        })
        .collect();
    let exact_bytes = 2 << 20;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(exact_bytes));
    let res = TrackedReservation::new("z65", &pool);
    let cancel = CancellationToken::new();
    let (out, allocs) = count_thread_allocations(|| {
        let region = OwnerRegion::try_open(res, exact_bytes, &plan).expect("exact open");
        let mut fold =
            OwnerFold::try_open_two_round(plan, region, &schedule, None, cancel).expect("open");
        fold.fold_scheduled().expect("70 parts + recovery");
        fold.finish().expect("finish")
    });
    assert_eq!(allocs, REGION_ALLOCS);
    let decoded = decode_runs_u64(out.words(), 4);
    assert_eq!(decoded.len(), 65);
    let by_key: BTreeMap<u64, (u64, u64, u64)> = decoded
        .into_iter()
        .map(|r| (r[0], (r[1], r[2], r[3])))
        .collect();
    assert_eq!(by_key.len(), 65);
    for g in 0..64_u64 {
        let expected_cnt = if g < 6 && g != 2 { 2 } else { 1 };
        assert_eq!(by_key.get(&g), Some(&(1, expected_cnt, 3 * expected_cnt)));
    }
    assert_eq!(by_key.get(&999), Some(&(1, 1, 3)));
    drop(out);
    assert_eq!(pool.reserved(), 0);
}

/// Spill sink that delegates the first flush and rejects the second flush.
struct FailSecondFlush(BlockStore, usize);

impl BlockSink for FailSecondFlush {
    /// Flushes `records` to the underlying [`BlockStore`], returning an
    /// injected error starting on the second flush call.
    fn flush_block(&mut self, part: u32, records: &[u64], count: usize) -> DataFusionResult<()> {
        self.1 += 1;
        if self.1 >= 2 {
            return Err(DataFusionError::Execution(
                "injected spill failure".to_owned(),
            ));
        }
        self.0.flush_block(part, records, count)
    }
}

impl PartitionInput for FailSecondFlush {
    /// Returns the estimated record count from the underlying [`BlockStore`].
    fn estimated_records(&self, p: u32) -> usize {
        self.0.estimated_records(p)
    }

    /// Visits all blocks in partition `p` from the underlying [`BlockStore`].
    fn visit_partition(
        &self,
        p: u32,
        v: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        self.0.visit_partition(p, v)
    }
}

/// Verifies Round-2 spill flush failures propagate immediately without losing
/// `resume` progress and settle all pool reservations back to zero.
#[test]
fn round2_spill_flush_failure_propagates_and_settles_zero() {
    let plan = make_distinct_sum_plan(
        4,
        500,
        ResultForm::CountTopK {
            k: 16,
            count_slot: 1,
        },
    );
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut input = InMemoryPartitionInput::new(4);
    input.push_block(0, (0..200_u64).flat_map(|g| [g, 1, 2, 1]).collect());
    let region =
        OwnerRegion::try_open(TrackedReservation::new("fail", &pool), 8_776, &plan).expect("open");
    let mut spill = FailSecondFlush(
        BlockStore::new(16, 4, TrackedReservation::new("fsp", &pool)).expect("bs"),
        0,
    );
    let schedule = [PartitionEntry {
        partition: 0,
        input: &input,
    }];
    let mut fold = OwnerFold::try_open_two_round(
        plan,
        region,
        &schedule,
        Some(&mut spill),
        CancellationToken::new(),
    )
    .expect("fold");
    let err = fold.fold_scheduled().expect_err("flush err");
    assert!(matches!(err, DataFusionError::Execution(_)));
    assert!(fold.exec.header.resume > 0);
    drop(fold);
    drop(spill);
    assert_eq!(pool.reserved(), 0);
}

/// Builds a dense two-round distinct [`OwnerPlan`] carrying three `SumI128`
/// riders over `[0, span)` and the requested output `result` form.
fn dense_sum3_i128_plan(span: u32, result: ResultForm) -> OwnerPlan {
    let riders = [SlotKind::SumI128, SlotKind::SumI128, SlotKind::SumI128];
    let pair = RecordDesc::try_new(2, 1, &riders, None, false).expect("p");
    let acc_slots = [
        SlotKind::Count,
        SlotKind::Count,
        SlotKind::SumI128,
        SlotKind::SumI128,
        SlotKind::SumI128,
    ];
    let acc = RecordDesc::try_new(1, 1, &acc_slots, Some(0), false).expect("a");
    let distinct = DistinctDesc {
        group_words: 1,
        argument_words: 1,
        tags: 1,
        flags_word: None,
        null_argument_bit: None,
        count_slots: Arc::from([1]),
    };
    OwnerPlan {
        fold: FoldDesc::try_distinct(pair, acc, distinct).expect("f"),
        group_key: GroupKeyKind::SignedInt,
        groups: span as usize,
        rows: Some(1_000_000),
        pbits: 3,
        result,
        dense: Some(DensePlan {
            lo: 0,
            span,
            rider_entries: 3,
        }),
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    }
}

/// Builds the 14,000-group dense Round-2 overflow input block (groups `0..8`
/// receive `11 - g` distinct arguments; groups `8..14_000` receive 1).
fn build_dense_14k_input() -> InMemoryPartitionInput {
    let mut input = InMemoryPartitionInput::new(9);
    let mut blk = Vec::with_capacity(14_100 * 9);
    for g in 0..14_000_u64 {
        blk.extend_from_slice(&[g, 1, 3, 0, 0, 0, 0, 0, 1]);
    }
    for g in 0..8_u64 {
        for a in 0..(10 - g) {
            blk.extend_from_slice(&[g, 100 + a, 3, 0, 0, 0, 0, 0, 1]);
        }
    }
    input.push_block(0, blk);
    input
}

/// Executes one 14,000-group dense Round-2 overflow run under preallocated
/// spill, asserting only the owner region's allocations, exact `14,000`
/// spilled records, and live callback reservation continuity.
fn run_dense_14k_overflow(
    pool: &Arc<dyn MemoryPool>,
    schedule: &[PartitionEntry<'_>],
    region_bytes: usize,
    result: ResultForm,
    tag: &'static str,
) -> (OwnedOutput, PreallocatedSpill) {
    let plan = dense_sum3_i128_plan(14_000, result);
    let mut r2_spill = PreallocatedSpill::try_new(16, 9, 2_048, pool, tag).expect("prealloc");
    let spill_bytes = r2_spill.reserved_bytes();
    let res = TrackedReservation::new(tag, pool);
    let cancel = CancellationToken::new();
    let (out, allocs) = count_thread_allocations(|| {
        let region = OwnerRegion::try_open(res, region_bytes, &plan).expect("open");
        assert!(region.layout().dense_active());
        let mut fold =
            OwnerFold::try_open_two_round(plan, region, schedule, Some(&mut r2_spill), cancel)
                .expect("fold");
        fold.fold_scheduled().expect("r1");
        fold.finish().expect("r2 finish")
    });
    assert_eq!(allocs, REGION_ALLOCS + CANCEL_REG_ALLOCS);
    assert_eq!(r2_spill.total_records, 14_000);
    assert!(r2_spill.flush_calls >= 1);
    assert!(r2_spill.min_flush_reserved >= region_bytes + spill_bytes);
    assert!(r2_spill.min_visit_reserved.get() >= region_bytes + spill_bytes);
    (out, r2_spill)
}

/// Verifies dense Round-2 overflow under preallocated spill with only the owner
/// region's allocations, live callback reservation continuity, exact
/// `14_000` spilled records, and exact complete multiplicity across all 14,000
/// groups.
#[test]
fn dense_round2_overflow_flushes_and_folds_through_round2() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let input = build_dense_14k_input();
    let schedule = [PartitionEntry {
        partition: 0,
        input: &input,
    }];

    let (out_topk, r2_topk) = run_dense_14k_overflow(
        &pool,
        &schedule,
        3_200_000,
        ResultForm::CountTopK {
            k: 8,
            count_slot: 1,
        },
        "r2d_topk",
    );
    let base = OWNER_HDR_BYTES / 8;
    for i in 0..8_usize {
        let cnt = 11 - u64::try_from(i).expect("i");
        let off = base + i * 9;
        assert_eq!(out_topk.words()[off..off + 4], [i as u64, 1, cnt, cnt * 3]);
    }
    drop(out_topk);
    drop(r2_topk);

    let (out_runs, r2_runs) =
        run_dense_14k_overflow(&pool, &schedule, 4_200_000, ResultForm::Runs, "r2d_runs");
    let decoded = decode_runs_u64(out_runs.words(), 9);
    assert_eq!(decoded.len(), 14_000);
    let mut seen = vec![0_u8; 14_000];
    for rec in decoded {
        let g = usize::try_from(rec[0]).expect("g");
        seen[g] += 1;
        let cnt = if g < 8 { 11 - g as u64 } else { 1 };
        assert_eq!(&rec[1..4], &[1, cnt, cnt * 3]);
    }
    assert!(seen.iter().all(|&c| c == 1));
    drop(out_runs);
    drop(r2_runs);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn count_topk_signed_ties_and_heap_k1_and_larger_k() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let mut plan = make_ordinary_plan(3, 32);
    let (neg1, neg10) = ((-1_i64).cast_unsigned(), (-10_i64).cast_unsigned());
    let run_order = |k: usize, keys: &[u64]| -> Vec<(i64, u64)> {
        let mut p = plan.clone();
        p.result = ResultForm::CountTopK { k, count_slot: 0 };
        let r =
            OwnerRegion::try_open(TrackedReservation::new("s", &pool), 256 << 10, &p).expect("r");
        let mut f = OwnerFold::try_open(p, r, CancellationToken::new()).expect("f");
        let mut inp = InMemoryPartitionInput::new(2);
        inp.push_block(0, keys.iter().flat_map(|&key| [key, 5]).collect());
        f.fold_partition(0, &inp).expect("fold");
        let out = f.finish().expect("fin");
        let len = unpack_u32_pair(out.words()[0]).0 as usize;
        let b = OWNER_HDR_BYTES / 8;
        (0..len)
            .map(|i| {
                (
                    out.words()[b + i * 2].cast_signed(),
                    out.words()[b + i * 2 + 1],
                )
            })
            .collect()
    };
    assert_eq!(run_order(1, &[0, neg1]), vec![(-1, 5)]);
    assert_eq!(run_order(1, &[neg1, 0]), vec![(-1, 5)]);
    assert_eq!(
        run_order(4, &[5, neg1, 0, neg10, 3, (-2_i64).cast_unsigned()]),
        vec![(-10, 5), (-2, 5), (-1, 5), (0, 5)]
    );
    plan.group_key = GroupKeyKind::UnsignedInt;
    plan.result = ResultForm::CountTopK {
        k: 1,
        count_slot: 0,
    };
    let r =
        OwnerRegion::try_open(TrackedReservation::new("u", &pool), 256 << 10, &plan).expect("r");
    let mut f = OwnerFold::try_open(plan, r, CancellationToken::new()).expect("f");
    let mut inp = InMemoryPartitionInput::new(2);
    inp.push_block(0, vec![neg1, 5, 0, 5]);
    f.fold_partition(0, &inp).expect("fold");
    assert_eq!(f.finish().expect("fin").words()[OWNER_HDR_BYTES / 8], 0);
}

#[test]
fn count_topk_signed_ties_dense_and_ordinary_agree() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let mut dense_plan = make_distinct_sum_plan(
        3,
        16,
        ResultForm::CountTopK {
            k: 1,
            count_slot: 1,
        },
    );
    dense_plan.rows = Some(1_000);
    dense_plan.dense = Some(DensePlan {
        lo: -10,
        span: 32,
        rider_entries: 1,
    });
    let (neg5, neg1) = ((-5_i64).cast_unsigned(), (-1_i64).cast_unsigned());
    for (k, rows) in [
        (1_usize, vec![0, 1, 2, 1, neg1, 1, 2, 1]),
        (
            3_usize,
            vec![2, 1, 1, 1, 0, 1, 1, 1, neg1, 1, 1, 1, neg5, 1, 1, 1],
        ),
    ] {
        dense_plan.result = ResultForm::CountTopK { k, count_slot: 1 };
        let ord_plan = OwnerPlan {
            dense: None,
            ..dense_plan.clone()
        };
        let mut inp = InMemoryPartitionInput::new(4);
        inp.push_block(0, rows);
        let schedule = [PartitionEntry {
            partition: 0,
            input: &inp,
        }];
        let run = |p: OwnerPlan| {
            let r = OwnerRegion::try_open(TrackedReservation::new("eq", &pool), 2 << 20, &p)
                .expect("r");
            let mut f =
                OwnerFold::try_open_two_round(p, r, &schedule, None, CancellationToken::new())
                    .expect("f");
            f.fold_scheduled().expect("fold");
            let out = f.finish().expect("fin");
            let b = OWNER_HDR_BYTES / 8;
            (0..k)
                .map(|i| out.words()[b + i * 4].cast_signed())
                .collect::<Vec<_>>()
        };
        let got_d = run(dense_plan.clone());
        assert_eq!(got_d, run(ord_plan));
        if k == 1 {
            assert_eq!(got_d, vec![-1]);
        } else {
            assert_eq!(got_d, vec![-5, -1, 0]);
        }
    }
}

/// Runs an ordinary one-round [`OwnerFold`] over `rows` (each of `rw` words)
/// and returns all output records decoded from `OwnedOutput`.
fn run_ordinary_topk_rows(
    plan: OwnerPlan,
    rw: usize,
    rows: Vec<u64>,
    pool: &Arc<dyn MemoryPool>,
) -> Vec<Vec<u64>> {
    let reg = OwnerRegion::try_open(TrackedReservation::new("otk", pool), 256 << 10, &plan)
        .expect("open");
    let mut fold = OwnerFold::try_open(plan, reg, CancellationToken::new()).expect("fold");
    let mut inp = InMemoryPartitionInput::new(rw);
    inp.push_block(0, rows);
    fold.fold_partition(0, &inp).expect("fold_partition");
    let out = fold.finish().expect("finish");
    let len = unpack_u32_pair(out.words()[0]).0 as usize;
    let base = OWNER_HDR_BYTES / 8;
    (0..len)
        .map(|i| out.words()[base + i * rw..base + (i + 1) * rw].to_vec())
        .collect()
}

/// Verifies Round-2 spill replay visits flushed partitions even when
/// `PartitionInput::estimated_records` returns `0` (unknown estimate).
#[test]
fn round2_spill_replay_ignores_zero_estimated_records() {
    let plan = make_distinct_sum_plan(
        4,
        500,
        ResultForm::CountTopK {
            k: 8,
            count_slot: 1,
        },
    );
    let region_bytes = OWNER_HDR_BYTES + 8 * 32 + 2 * ROUND2_MIN_BYTES;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut input = InMemoryPartitionInput::new(4);
    let mut blk: Vec<u64> = (0..200_u64).flat_map(|g| [g, 1, 2, 1]).collect();
    for g in 0..8_u64 {
        blk.extend((0..(10 - g)).flat_map(|a| [g, 100 + a, 2, 1]));
    }
    input.push_block(0, blk);

    let mut spill = PreallocatedSpill::try_new(16, 4, 256, &pool, "zero_est").expect("spill");
    spill.report_zero_estimates = true;
    let schedule = [PartitionEntry {
        partition: 0,
        input: &input,
    }];
    let reg = OwnerRegion::try_open(
        TrackedReservation::new("zest_own", &pool),
        region_bytes,
        &plan,
    )
    .expect("open");
    let mut fold = OwnerFold::try_open_two_round(
        plan,
        reg,
        &schedule,
        Some(&mut spill),
        CancellationToken::new(),
    )
    .expect("fold");
    fold.fold_scheduled().expect("r1");
    assert!(fold.round2_flushed());
    let out = fold.finish().expect("finish");
    assert!(spill.visit_calls.get() > 0);
    assert_eq!(unpack_u32_pair(out.words()[0]).0, 8);
    let base = OWNER_HDR_BYTES / 8;
    for i in 0..8_usize {
        let cnt = 11 - u64::try_from(i).expect("i");
        assert_eq!(
            &out.words()[base + i * 4..base + (i + 1) * 4],
            &[i as u64, 1, cnt, cnt * 2]
        );
    }
    drop(out);
    drop(spill);
    assert_eq!(pool.reserved(), 0);
}

/// Builds an ordinary `CountTopK` [`OwnerPlan`] with `key_words`,
/// `group_key`, and explicit `key_cmp`.
fn build_ordinary_topk_plan(
    key_words: usize,
    group_key: GroupKeyKind,
    result: ResultForm,
    key_cmp: KeyTieCmp,
) -> OwnerPlan {
    let desc = RecordDesc::try_new(key_words, key_words, &[SlotKind::Count], Some(0), false)
        .expect("desc");
    OwnerPlan {
        fold: FoldDesc::ordinary(desc),
        group_key,
        groups: 16,
        rows: None,
        pbits: 3,
        result,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: Some(key_cmp),
    }
}

/// Verifies ordinary nullable `CountTopK` orders `NULL` last (`[1, 0]` beats
/// `[0, 1]` at `K=1`) and composite `NULL` pairs skip zeroed/garbage image
/// words when both keys are `NULL`.
#[test]
fn count_topk_nullable_vs_positive_and_two_nulls_composite() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let ord_cmp = KeyTieCmp::uniform(KeyWordOrder::SignedI64, Some(1));
    let mk_ord = |k| {
        build_ordinary_topk_plan(
            2,
            GroupKeyKind::SignedInt,
            ResultForm::CountTopK { k, count_slot: 0 },
            ord_cmp.clone(),
        )
    };
    assert_eq!(
        run_ordinary_topk_rows(mk_ord(1), 3, vec![0, 1, 5, 1, 0, 5], &pool),
        vec![vec![1, 0, 5]]
    );
    assert_eq!(
        run_ordinary_topk_rows(mk_ord(1), 3, vec![1, 0, 5, 0, 1, 5], &pool),
        vec![vec![1, 0, 5]]
    );

    let comp_cmp = KeyTieCmp::try_composite(
        &[
            KeyComponent {
                order: KeyWordOrder::SignedI64,
                null_bit: Some(0),
            },
            KeyComponent {
                order: KeyWordOrder::Float64,
                null_bit: Some(1),
            },
        ],
        Some(2),
    )
    .expect("cmp");
    let comp_plan = |k| {
        build_ordinary_topk_plan(
            3,
            GroupKeyKind::Composite,
            ResultForm::CountTopK { k, count_slot: 0 },
            comp_cmp.clone(),
        )
    };
    let rows = vec![
        999,
        1.5_f64.to_bits(),
        0b01,
        5,
        0,
        (-2.0_f64).to_bits(),
        0b01,
        5,
        42,
        0,
        0b11,
        5,
        7,
        10.0_f64.to_bits(),
        0b00,
        5,
    ];
    assert_eq!(
        run_ordinary_topk_rows(comp_plan(1), 4, rows.clone(), &pool),
        vec![vec![7, 10.0_f64.to_bits(), 0b00, 5]]
    );
    assert_eq!(
        run_ordinary_topk_rows(comp_plan(3), 4, rows, &pool),
        vec![
            vec![7, 10.0_f64.to_bits(), 0b00, 5],
            vec![0, (-2.0_f64).to_bits(), 0b01, 5],
            vec![999, 1.5_f64.to_bits(), 0b01, 5],
        ]
    );
}

/// Verifies `Float64` count-tie ordering (`-0.0`, `+0.0`, finite, and `NaN`)
/// across admission, heap replacement, and final sorting.
#[test]
fn count_topk_float64_ties_including_neg_zero_and_finite() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("d");
    let mk_plan = |k: usize| OwnerPlan {
        fold: FoldDesc::ordinary(desc.clone()),
        group_key: GroupKeyKind::Float,
        groups: 16,
        rows: None,
        pbits: 3,
        result: ResultForm::CountTopK { k, count_slot: 0 },
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let rows = vec![
        1.5_f64.to_bits(),
        4,
        0.0_f64.to_bits(),
        4,
        f64::NAN.to_bits(),
        4,
        (-0.0_f64).to_bits(),
        4,
        (-2.5_f64).to_bits(),
        4,
    ];
    assert_eq!(
        run_ordinary_topk_rows(mk_plan(1), 2, rows.clone(), &pool),
        vec![vec![(-2.5_f64).to_bits(), 4]]
    );
    assert_eq!(
        run_ordinary_topk_rows(mk_plan(3), 2, rows.clone(), &pool),
        vec![
            vec![(-2.5_f64).to_bits(), 4],
            vec![(-0.0_f64).to_bits(), 4],
            vec![0.0_f64.to_bits(), 4],
        ]
    );
    let all = run_ordinary_topk_rows(mk_plan(5), 2, rows, &pool);
    assert_eq!(
        all.into_iter().map(|r| r[0]).collect::<Vec<_>>(),
        vec![
            (-2.5_f64).to_bits(),
            (-0.0_f64).to_bits(),
            0.0_f64.to_bits(),
            1.5_f64.to_bits(),
            f64::NAN.to_bits(),
        ]
    );
}

/// Verifies mixed composite keys (`SignedI64` nullable, `UnsignedU64` non-null,
/// `Float64` nullable, `Fingerprint128` nullable) across `CountTopK`, `KeyTopK`,
/// and `OwnerPlan::validate` negative bounds.
#[test]
fn count_and_key_topk_mixed_composite_keys_through_heap_and_sort() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let desc = RecordDesc::try_new(6, 6, &[SlotKind::Count], Some(0), false).expect("d");
    let comps = [
        KeyComponent {
            order: KeyWordOrder::SignedI64,
            null_bit: Some(0),
        },
        KeyComponent {
            order: KeyWordOrder::UnsignedU64,
            null_bit: None,
        },
        KeyComponent {
            order: KeyWordOrder::Float64,
            null_bit: Some(1),
        },
        KeyComponent {
            order: KeyWordOrder::Fingerprint128,
            null_bit: Some(2),
        },
    ];
    let cmp = KeyTieCmp::try_composite(&comps, Some(5)).expect("cmp");
    let mk_plan = |result: ResultForm, key_cmp: KeyTieCmp| OwnerPlan {
        fold: FoldDesc::ordinary(desc.clone()),
        group_key: GroupKeyKind::Composite,
        groups: 16,
        rows: None,
        pbits: 3,
        result,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: Some(key_cmp),
    };
    let rec = |a: i64, b: u64, c: f64, fp: [u64; 2], flags: u64, cnt: u64| -> [u64; 7] {
        [a.cast_unsigned(), b, c.to_bits(), fp[0], fp[1], flags, cnt]
    };
    let r_neg = rec(-5, u64::MAX, 1.0, [2, 1], 0, 3);
    let r_u1 = rec(1, 10, -0.0, [9, 9], 0, 3);
    let r_fp_lo = rec(1, u64::MAX, 0.0, [1, 5], 0, 3);
    let r_fp_hi = rec(1, u64::MAX, 0.0, [1, 8], 0, 3);
    let r_null_fp = rec(1, u64::MAX, 0.0, [0, 0], 0b100, 3);
    let r_hi_cnt = rec(99, u64::MAX, 9.0, [9, 9], 0b111, 8);
    let mut rows = Vec::new();
    for r in [r_fp_hi, r_null_fp, r_u1, r_fp_lo, r_neg, r_hi_cnt] {
        rows.extend_from_slice(&r);
    }
    let got_count = run_ordinary_topk_rows(
        mk_plan(
            ResultForm::CountTopK {
                k: 4,
                count_slot: 0,
            },
            cmp.clone(),
        ),
        7,
        rows.clone(),
        &pool,
    );
    assert_eq!(got_count, vec![r_hi_cnt, r_neg, r_u1, r_fp_lo]);

    let got_key =
        run_ordinary_topk_rows(mk_plan(ResultForm::KeyTopK { k: 3 }, cmp), 7, rows, &pool);
    assert_eq!(got_key, vec![r_neg, r_u1, r_fp_lo]);

    assert!(KeyTieCmp::try_composite(&comps, None).is_err());
    let bad_fw = mk_plan(
        ResultForm::KeyTopK { k: 1 },
        KeyTieCmp::try_composite(&comps, Some(6)).expect("cmp"),
    );
    assert!(bad_fw.validate().is_err());
}

/// Verifies `OwnerPlan::validate` and `OwnerRegion::try_open` reject
/// under-covering composite descriptors, odd-width `Fingerprint128` uniform
/// descriptors, non-trailing `flags_word`, zero image words, and `> 64`-component
/// nullable uniform descriptors before opening the owner.
#[test]
fn validate_key_cmp_rejects_malformed_descriptors_before_open() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let under = KeyTieCmp::try_composite(
        &[KeyComponent {
            order: KeyWordOrder::SignedI64,
            null_bit: None,
        }],
        None,
    )
    .expect("cmp");
    let cases = [
        (
            "under_covering_composite",
            2,
            GroupKeyKind::Composite,
            under,
        ),
        (
            "odd_width_fingerprint",
            3,
            GroupKeyKind::Bytes,
            KeyTieCmp::uniform(KeyWordOrder::Fingerprint128, None),
        ),
        (
            "zero_image_words_with_flags",
            1,
            GroupKeyKind::SignedInt,
            KeyTieCmp::uniform(KeyWordOrder::SignedI64, Some(0)),
        ),
        (
            "non_trailing_flags_word",
            3,
            GroupKeyKind::SignedInt,
            KeyTieCmp::uniform(KeyWordOrder::SignedI64, Some(1)),
        ),
        (
            "over_64_nullable_uniform",
            66,
            GroupKeyKind::Composite,
            KeyTieCmp::uniform(KeyWordOrder::SignedI64, Some(65)),
        ),
    ];
    for (label, kw, gk, cmp) in cases {
        let plan = build_ordinary_topk_plan(kw, gk, ResultForm::KeyTopK { k: 1 }, cmp);
        assert!(
            matches!(plan.validate(), Err(DataFusionError::Plan(_))),
            "{label}"
        );
        let res = TrackedReservation::new(label, &pool);
        assert!(
            matches!(
                OwnerRegion::try_open(res, 256 << 10, &plan),
                Err(DataFusionError::Plan(_))
            ),
            "{label}: try_open must reject"
        );
    }
    let exact_64 = build_ordinary_topk_plan(
        65,
        GroupKeyKind::Composite,
        ResultForm::KeyTopK { k: 1 },
        KeyTieCmp::uniform(KeyWordOrder::SignedI64, Some(64)),
    );
    assert!(exact_64.validate().is_ok());
    assert_eq!(pool.reserved(), 0);
}

/// Regression: when leading composite key components tie (`[7, 9]` vs `[7, 1]`
/// at `K=1`), only the final component determines the winner (`[7, 1]`).
#[test]
fn composite_topk_final_component_determines_winner() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let cmp = KeyTieCmp::try_composite(
        &[
            KeyComponent {
                order: KeyWordOrder::SignedI64,
                null_bit: None,
            },
            KeyComponent {
                order: KeyWordOrder::SignedI64,
                null_bit: None,
            },
        ],
        None,
    )
    .expect("cmp");
    for form in [
        ResultForm::CountTopK {
            k: 1,
            count_slot: 0,
        },
        ResultForm::KeyTopK { k: 1 },
    ] {
        let plan = build_ordinary_topk_plan(2, GroupKeyKind::Composite, form, cmp.clone());
        assert_eq!(
            run_ordinary_topk_rows(plan.clone(), 3, vec![7, 9, 5, 7, 1, 5], &pool),
            vec![vec![7, 1, 5]]
        );
        assert_eq!(
            run_ordinary_topk_rows(plan, 3, vec![7, 1, 5, 7, 9, 5], &pool),
            vec![vec![7, 1, 5]]
        );
    }
    assert_eq!(pool.reserved(), 0);
}

/// Regression: an omitted (`key_cmp: None`) comparator derives `Fingerprint128`
/// for `GroupKeyKind::Bytes` with `>= 2` words and must reject odd-width
/// payloads (`3` image words) before opening the owner.
#[test]
fn validate_key_cmp_rejects_omitted_odd_width_fingerprint() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    for form in [
        ResultForm::KeyTopK { k: 1 },
        ResultForm::CountTopK {
            k: 1,
            count_slot: 0,
        },
        ResultForm::Runs,
    ] {
        let mut plan = build_ordinary_topk_plan(
            3,
            GroupKeyKind::Bytes,
            form,
            KeyTieCmp::uniform(KeyWordOrder::UnsignedU64, None),
        );
        plan.key_cmp = None;
        assert!(matches!(plan.validate(), Err(DataFusionError::Plan(_))));
        let res = TrackedReservation::new("omitted_odd_fp", &pool);
        assert!(matches!(
            OwnerRegion::try_open(res, 256 << 10, &plan),
            Err(DataFusionError::Plan(_))
        ));
    }
    assert_eq!(pool.reserved(), 0);
}

/// A dense domain miss on a reused region whose table is poisoned must replay
/// both partitions through ordinary Round 1 and spilled Round 2 exactly once.
#[test]
fn poisoned_region_dense_domain_miss_replays_through_round2_spill() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let mut input = build_dense_14k_input();
    input.push_block(1, vec![20_000, 1, 3, 0, 0, 0, 0, 0, 1]);
    let schedule = [0, 1].map(|partition| PartitionEntry {
        partition,
        input: &input,
    });
    let plan = dense_sum3_i128_plan(14_000, ResultForm::Runs);
    let mut region =
        OwnerRegion::try_open(TrackedReservation::new("pd", &pool), 4_200_000, &plan).expect("o");
    region.split().table.fill(u64::MAX);
    let region = region.try_reopen_reusing(4_200_000, &plan).expect("reopen");
    let mut spill = PreallocatedSpill::try_new(16, 9, 2_048, &pool, "pds").expect("spill");
    let mut fold = OwnerFold::try_open_two_round(
        plan,
        region,
        &schedule,
        Some(&mut spill),
        CancellationToken::new(),
    )
    .expect("fold");
    fold.fold_scheduled().expect("replay");
    assert!(fold.dense_meta().is_none() && fold.round2_flushed());
    let decoded = decode_runs_u64(fold.finish().expect("finish").words(), 9);
    assert_eq!(decoded.len(), 14_001);
    let mut seen = std::collections::BTreeSet::new();
    for rec in decoded {
        let cnt = if rec[0] < 8 { 11 - rec[0] } else { 1 };
        assert_eq!(&rec[1..4], &[1, cnt, cnt * 3]);
        assert!(seen.insert(rec[0]));
    }
    assert!(seen.contains(&20_000));
    drop(spill);
    assert_eq!(pool.reserved(), 0);
}

/// Promotes a clipped one-round root when the region fits `est` (0 rereads)
/// and keeps clipping when `est` exceeds the fit ceiling.
/// # Panics
/// Panics if root sizing, reread behavior, or output counts diverge.
#[test]
fn initial_root_groups_promotes_within_fit_and_keeps_clip_when_tight() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let mut raw = InMemoryPartitionInput::new(2);
    raw.push_block(0, (0_u64..120_000).flat_map(|k| [k, 1]).collect());
    for (est, want_visits, want) in [
        (120_000, 1, vec![(120_000, 120_000, 0, 0)]),
        (
            240_000,
            2,
            vec![(240_000, 65_536, 0, 0), (240_000, 240_000, 0, 1)],
        ),
    ] {
        let plan = make_ordinary_plan(4, 120_000);
        let reg = OwnerRegion::try_open(TrackedReservation::new("ir", &pool), 12 << 20, &plan)
            .expect("open");
        let mut fold = OwnerFold::try_open(plan, reg, CancellationToken::new()).expect("fold");
        let admitted = fold.region_mut().reserved_bytes();
        let visits = Cell::new(0);
        let input = FixedEst {
            inner: &raw,
            est: Some(est),
            visits: Some(&visits),
        };
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sc = Arc::clone(&seen);
        fold.set_sub_observer(move |e, g, d, r| sc.lock().expect("lock").push((e, g, d, r)));
        fold.fold_partition(0, &input).expect("fold");
        assert_eq!(
            (fold.region_mut().reserved_bytes(), visits.get()),
            (admitted, want_visits)
        );
        assert_eq!(*seen.lock().expect("lock"), want);
        let mut recs = decode_runs_u64(fold.finish().expect("fin").words(), 2);
        recs.sort_unstable_by_key(|r| r[0]);
        assert!(
            recs.len() == 120_000
                && recs
                    .iter()
                    .enumerate()
                    .all(|(k, r)| r[0] == k as u64 && r[1] == 1)
        );
    }
}
