//! Retirement cost-contract and owner-reduction tests for [`super::OwnerFold`].

use std::collections::BTreeMap;
use std::sync::Arc;

use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::engine::region::{GroupKeyKind, RUN_DIR_OFF};
use crate::engine::{FoldDesc, RecordDesc, SlotKind};

/// Verifies that folding source partition runs through [`fold_one_round_with_recovery`]
/// produces exact grouped aggregates directly from source blocks without
/// materializing intermediate destination slabs, and settles all pool memory
/// to zero upon drop.
#[test]
fn partition_merge_folds_source_runs_without_destination_slabs() {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count, SlotKind::SumI64], Some(0), false)
        .expect("desc");
    let rw = desc.words();
    let plan = OwnerPlan {
        fold: FoldDesc::ordinary(desc),
        group_key: GroupKeyKind::SignedInt,
        groups: 512,
        rows: Some(4_096),
        pbits: 2,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };

    let mut input = InMemoryPartitionInput::new(rw);
    let mut expected: BTreeMap<u64, (u64, i64)> = BTreeMap::new();
    for worker in 0..4u64 {
        let mut blk = Vec::with_capacity(512 * rw);
        for g in 0..512u64 {
            let delta = (worker.cast_signed() + 1) * 10 + g.cast_signed();
            blk.extend_from_slice(&[g, 1, delta.cast_unsigned()]);
            let e = expected.entry(g).or_insert((0, 0));
            e.0 += 1;
            e.1 += delta;
        }
        input.push_block(0, blk);
    }

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let mut got: BTreeMap<u64, (u64, i64)> = BTreeMap::new();
    fold_one_round_with_recovery(
        "cost_contract_source_fold",
        &plan,
        &input,
        &[0],
        &pool,
        &CancellationToken::new(),
        |out| {
            let words = out.words();
            let (_, nruns) = unpack_u32_pair(words[1]);
            for r in 0..nruns as usize {
                let (off_b, cnt) = unpack_u32_pair(words[RUN_DIR_OFF / 8 + r]);
                let base = off_b as usize / 8;
                for j in 0..cnt as usize {
                    let rec = &words[base + j * rw..base + (j + 1) * rw];
                    let prev = got.insert(rec[0], (rec[1], rec[2].cast_signed()));
                    assert!(prev.is_none(), "duplicate group key {}", rec[0]);
                }
            }
            Ok(())
        },
    )
    .expect("source fold succeeds");

    assert_eq!(got, expected);
    assert_eq!(pool.reserved(), 0);
}

/// Folds partition 0 of `input` with a deliberately low group estimate and
/// returns every emitted record.
///
/// # Errors
///
/// Returns the fold's error.
fn fold_undersized(
    input: &InMemoryPartitionInput,
    desc: &RecordDesc,
    result: ResultForm,
    groups: usize,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<Vec<Vec<u64>>> {
    let plan = OwnerPlan {
        fold: FoldDesc::ordinary(desc.clone()),
        group_key: GroupKeyKind::UnsignedInt,
        groups,
        rows: None,
        pbits: 2,
        result,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let cancel = CancellationToken::new();
    let mut out_recs = Vec::new();
    fold_one_round_with_recovery("undersized", &plan, input, &[0], pool, &cancel, |out| {
        crate::fused::distinct_exec::output::visit_owned_output_records(
            &out,
            result,
            desc.words(),
            &cancel,
            |rec| {
                out_recs.push(rec.to_vec());
                Ok(())
            },
        )
    })?;
    Ok(out_recs)
}

/// Splits `rows` two-word-key records with count and sum riders into four
/// source runs, returning them with the reference groups.
fn wide_key_runs(seed: u64, rows: u64) -> (InMemoryPartitionInput, BTreeMap<[u64; 2], (u64, i64)>) {
    let mut input = InMemoryPartitionInput::new(4);
    let mut expected: BTreeMap<[u64; 2], (u64, i64)> = BTreeMap::new();
    for run in 0..4 {
        let mut block = Vec::new();
        for i in (0..rows).filter(|i| i % 4 == run) {
            let group = (i * 31 + seed) % 1_511;
            let key = [group.wrapping_mul(0x9e37_79b9_7f4a_7c15), group % 7];
            let value = i.cast_signed() - 1_500;
            block.extend_from_slice(&[key[0], key[1], 1, value.cast_unsigned()]);
            let slot = expected.entry(key).or_default();
            *slot = (slot.0 + 1, slot.1 + value);
        }
        input.push_block(0, block);
    }
    (input, expected)
}

/// Indexes emitted wide-key records.
///
/// # Panics
///
/// Panics if a key is emitted twice.
fn wide_groups(records: Vec<Vec<u64>>) -> BTreeMap<[u64; 2], (u64, i64)> {
    let mut got = BTreeMap::new();
    for rec in records {
        let prior = got.insert([rec[0], rec[1]], (rec[2], rec[3].cast_signed()));
        assert!(prior.is_none(), "one record per key");
    }
    got
}

/// Wide-key partitions of changing size match the reference under forced
/// subdivision, the bounded count selection returns the same leading counts,
/// and a refused fold leaves no charge.
#[test]
fn source_fold_u128_reuse_aggregate_and_topk_parity() {
    let desc = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::SumI64], Some(0), false)
        .expect("desc");
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    for (seed, rows) in [(0, 4_096), (1, 3_072), (2, 2_048)] {
        let (input, expected) = wide_key_runs(seed, rows);
        let runs = fold_undersized(&input, &desc, ResultForm::Runs, 16, &pool).expect("runs");
        assert_eq!(wide_groups(runs), expected, "seed {seed}");

        assert_eq!(expected.len(), 1_511);
        // The larger selection folds in one round, so one heap holds it all.
        for (k, estimate) in [(10, 16), (1_100, 4_096)] {
            let form = ResultForm::CountTopK { k, count_slot: 0 };
            let top = fold_undersized(&input, &desc, form, estimate, &pool).expect("top");
            let top = wide_groups(top);
            assert!(estimate == 16 || top.len() == k, "{} winners", top.len());
            assert!(
                top.iter().all(|(key, group)| expected[key] == *group),
                "exact winners"
            );
            let leading = |groups: &BTreeMap<[u64; 2], (u64, i64)>| {
                let mut counts: Vec<u64> = groups.values().map(|g| g.0).collect();
                counts.sort_unstable_by(|a, b| b.cmp(a));
                counts.truncate(k);
                counts
            };
            assert_eq!(
                leading(&top),
                leading(&expected),
                "seed {seed}, {k} winners"
            );
            assert_eq!(pool.reserved(), 0);
        }
    }
    let tiny: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
    let (input, _) = wide_key_runs(0, 4_096);
    let err = fold_undersized(&input, &desc, ResultForm::Runs, 16, &tiny).expect_err("refused");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "{err}"
    );
    assert_eq!(tiny.reserved(), 0);
}

/// Count, sum, and average riders of wide keys are identical whichever group
/// estimate the fold starts from.
#[test]
fn source_fold_u128_riders_parity_and_pool_release() {
    let kinds = [SlotKind::Count, SlotKind::SumI64, SlotKind::AvgF64];
    let desc = RecordDesc::try_new(2, 2, &kinds, Some(0), false).expect("desc");
    let words = desc.words();
    let mut input = InMemoryPartitionInput::new(words);
    let mut expected: BTreeMap<[u64; 2], (u64, i64, f64, u64)> = BTreeMap::new();
    for run in 0..5_u64 {
        let mut block = Vec::new();
        for i in 0..600_u64 {
            let key = [(i * 7 + run) % 811, i % 3];
            let value = (i + run).cast_signed() - 300;
            let mut rec = vec![0_u64; words];
            rec[..2].copy_from_slice(&key);
            rec[desc.slots[0].offset] = 1;
            rec[desc.slots[1].offset] = value.cast_unsigned();
            rec[desc.slots[2].offset] = (value as f64).to_bits();
            rec[desc.slots[2].offset + 1] = 1;
            block.extend_from_slice(&rec);
            let slot = expected.entry(key).or_default();
            *slot = (
                slot.0 + 1,
                slot.1 + value,
                slot.2 + value as f64,
                slot.3 + 1,
            );
        }
        input.push_block(0, block);
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    for groups in [16, 256, 8_192] {
        let mut got = BTreeMap::new();
        for rec in fold_undersized(&input, &desc, ResultForm::Runs, groups, &pool).expect("runs") {
            let avg = desc.slots[2].offset;
            let row = (
                rec[desc.slots[0].offset],
                rec[desc.slots[1].offset].cast_signed(),
                f64::from_bits(rec[avg]),
                rec[avg + 1],
            );
            assert!(
                got.insert([rec[0], rec[1]], row).is_none(),
                "one record per key"
            );
        }
        assert_eq!(got, expected, "estimate {groups}");
        assert_eq!(pool.reserved(), 0);
    }
}

/// A string key is folded by the fingerprint its record carries: two parts that
/// number the same strings differently meet in one group, keys sharing the
/// routing word stay apart, and the fold reads no string to decide either.
#[test]
fn test_wave_r2_compact_fixed64_carried_hash_zero_rehash_budget() {
    use crate::storage::dictionary::key::fp128_bytes;

    let desc = RecordDesc::try_new(4, 4, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
        .expect("desc");
    let words = desc.words();
    assert_eq!(
        words,
        4 + 2,
        "no hash word beside the key image and its slots"
    );
    let mut input = InMemoryPartitionInput::new(words);
    let mut expected: BTreeMap<Vec<u64>, u64> = BTreeMap::new();
    for part in 0..2_u64 {
        let mut block = Vec::new();
        for i in 0..4_096_u64 {
            let text = (i * (part + 1)) % 256;
            let fp = fp128_bytes(format!("carried-search-phrase-{text:04}").as_bytes());
            let key = [i % 5, fp[0], fp[1], 0];
            block.extend_from_slice(&[key[0], key[1], key[2], key[3], 1, (part << 32) | i]);
            *expected.entry(key.to_vec()).or_default() += 1;
        }
        for forced in 0..64_u64 {
            let key = [9, 0xfeed, forced, 0];
            block.extend_from_slice(&[key[0], key[1], key[2], key[3], 1, (part << 32) | forced]);
            *expected.entry(key.to_vec()).or_default() += 1;
        }
        input.push_block(0, block);
    }
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let mut got = BTreeMap::new();
    for rec in fold_undersized(&input, &desc, ResultForm::Runs, 16, &pool).expect("runs") {
        assert!(
            got.insert(rec[..4].to_vec(), rec[4]).is_none(),
            "one record per key"
        );
    }
    assert_eq!(got, expected);
    assert_eq!(pool.reserved(), 0);
}
