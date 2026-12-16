use std::collections::BTreeMap;

use datafusion::execution::memory_pool::GreedyMemoryPool;

use super::*;
use crate::oracle::engine::region::{DensePlan, GroupKeyKind, RUN_DIR_OFF};
use crate::oracle::engine::{DistinctDesc, FoldDesc, KeyHash, SlotKind};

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

struct UnderestimatedInput {
    inner: InMemoryPartitionInput,
    reported_est: usize,
}

impl PartitionInput for UnderestimatedInput {
    fn estimated_records(&self, _partition: u32) -> usize {
        self.reported_est
    }

    fn visit_partition(
        &self,
        partition: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        self.inner.visit_partition(partition, visitor)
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
    let input = UnderestimatedInput {
        inner: raw,
        reported_est: 64,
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

#[test]
fn skips_useless_same_depth_reread_when_cap_cannot_grow() {
    struct FixedEst<'a>(&'a InMemoryPartitionInput, usize);
    impl PartitionInput for FixedEst<'_> {
        fn estimated_records(&self, _: u32) -> usize {
            self.1
        }
        fn visit_partition(
            &self,
            p: u32,
            v: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
        ) -> DataFusionResult<()> {
            self.0.visit_partition(p, v)
        }
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    let mut plan = OwnerPlan {
        fold: FoldDesc::ordinary(desc),
        group_key: GroupKeyKind::SignedInt,
        groups: 100_000,
        rows: None,
        pbits: 6,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: Some(TABLE_HDR_BYTES + 64 * 16),
        key_cmp: None,
    };
    let region = OwnerRegion::try_open(TrackedReservation::new("skip_rr", &pool), 256 << 10, &plan)
        .expect("open");
    plan.table_cap_override = Some(TABLE_HDR_BYTES + 64 * 16);
    let mut fold = OwnerFold::try_open(plan, region, CancellationToken::new()).expect("fold");
    let obs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let obs_c = Arc::clone(&obs);
    fold.set_sub_observer(move |_, _, d, rr| obs_c.lock().expect("l").push((d, rr)));
    let mut raw = InMemoryPartitionInput::new(2);
    raw.push_block(0, (0..80_u64).flat_map(|k| [k, 1]).collect());
    let fixed = FixedEst(&raw, 100_000);
    fold.fold_partition(0, &fixed).expect("fold");
    let log = obs.lock().expect("l");
    assert!(!log.contains(&(0, 1)), "must skip useless reread: {log:?}");
    assert!(log.iter().any(|&(d, _)| d == 1));
    drop(log);
    assert_eq!(
        decode_runs_u64(fold.finish().expect("fin").words(), 2).len(),
        80
    );
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn fold_one_round_with_recovery_reusing_avoids_reinit_and_grows() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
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
    let mut input = InMemoryPartitionInput::new(2);
    input.push_block(0, (0..20_u64).flat_map(|k| [k, 1]).collect());
    input.push_block(1, (100..600_u64).flat_map(|k| [k, 2]).collect());
    input.push_block(2, (1_000..1_050_u64).flat_map(|k| [k, 3]).collect());
    let mut reusable = None;
    let mut collected = Vec::new();
    for p in 0..3_u32 {
        fold_one_round_with_recovery_reusing(
            "reuse_runs",
            &plan,
            &input,
            &[p],
            (&pool, &CancellationToken::new()),
            &mut reusable,
            |words| {
                collected.extend(decode_runs_u64(words, 2));
                Ok(())
            },
        )
        .expect("reuse fold");
    }
    let cap_after_p1 = reusable.as_ref().expect("reusable").reserved_bytes();
    assert!(cap_after_p1 > 0 && collected.len() == 570);
    drop(reusable);
    assert_eq!(pool.reserved(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_flag_aborts_owner_probe_in_tokio_runtime() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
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
