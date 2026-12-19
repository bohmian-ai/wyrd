use std::cell::Cell;

use arrow::datatypes::{DataType, Field, Schema};
use datafusion::execution::memory_pool::GreedyMemoryPool;
use tokio_util::sync::CancellationToken;

use crate::resources::memory::reservation_counters::count_reservation_work;

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use super::*;
use crate::oracle::engine::distinct::InMemoryPartitionInput;
use crate::oracle::engine::owner::{
    DENSE_SPAN_MAX, OwnerFold, PartitionInput, fold_one_round_with_recovery,
    fold_one_round_with_recovery_reusing,
};
use crate::oracle::engine::topk::unpack_u32_pair;
use crate::oracle::engine::{DistinctDesc, RecordDesc, SlotKind};

/// Single-key distinct fold whose pair carries one `rider` slot and whose
/// accumulator holds two counts plus that rider, with `validity` words when set.
///
/// # Panics
///
/// Panics if the descriptors or the distinct fold are rejected.
fn distinct_fold(rider: SlotKind, validity: bool) -> FoldDesc {
    let pair = RecordDesc::try_new(2, 1, &[rider], None, validity).expect("pair");
    let acc_slots = [SlotKind::Count, SlotKind::Count, rider];
    let acc = RecordDesc::try_new(1, 1, &acc_slots, Some(0), validity).expect("acc");
    let distinct = DistinctDesc {
        group_words: 1,
        argument_words: 1,
        tags: 1,
        flags_word: None,
        null_argument_bit: None,
        count_slots: Arc::from([1]),
    };
    FoldDesc::try_distinct(pair, acc, distinct).expect("fold")
}

/// Single-key `SUM(i64)` distinct [`OwnerPlan`] over `groups` with optional `dense` admission.
fn distinct_plan(dense: Option<DensePlan>, groups: usize) -> OwnerPlan {
    let fold = distinct_fold(SlotKind::SumI64, false);
    OwnerPlan {
        fold,
        group_key: GroupKeyKind::SignedInt,
        groups,
        rows: Some(100_000),
        pbits: 4,
        result: ResultForm::Runs,
        dense,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    }
}

/// One pool admission backs both allocations: the body slices (`marker`,
/// `dense`, `table`, `round2`) stay contiguous in layout order, and the
/// separately allocated `result` slice never overlaps them.
#[test]
fn single_admission_and_disjoint_geometry() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let plan = distinct_plan(
        Some(DensePlan {
            lo: 0,
            span: 1024,
            rider_entries: 1,
        }),
        64,
    );
    let bytes = 2 << 20;
    let res = TrackedReservation::new("test_owner", &pool);
    let (mut region, counts) =
        count_reservation_work(|| OwnerRegion::try_open(res, bytes, &plan).expect("open region"));
    assert_eq!(counts.pool_growth_calls, 1);
    assert_eq!(pool.reserved(), bytes);

    let layout = *region.layout();
    assert!(layout.dense_active());
    assert_eq!(layout.marker_bytes(), 8);
    assert_eq!(
        layout.result_bytes(),
        RUN_OFF + down8((bytes - RUN_OFF) / 4)
    );
    let slices = region.split();
    let result = slices.result.as_ptr_range();
    let ranges = [
        slices.marker.as_ptr_range(),
        slices.dense.as_ptr_range(),
        slices.table.as_ptr_range(),
        slices.round2.as_ptr_range(),
    ];
    for pair in ranges.windows(2) {
        assert_eq!(pair[0].end, pair[1].start);
    }
    assert!(result.end <= ranges[0].start || ranges[3].end <= result.start);
    drop(region);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn round_two_hot_table_boundaries() {
    assert_eq!(round2_hot_table_bytes(1, 16, 4 << 20, false), 256 << 10);
    assert_eq!(
        round2_hot_table_bytes(1_000_000, 64, 64 << 20, false),
        8 << 20
    );
    assert_eq!(
        round2_hot_table_bytes(5_000, 48, 64 << 20, false),
        512 << 10
    );
    assert_eq!(
        round2_hot_table_bytes(10_000, 32, 128 << 10, false),
        32 << 10
    );
    assert_eq!(round2_hot_table_bytes(10_000, 32, 1 << 20, true), 4096);
    assert_eq!(round2_hot_table_bytes(10_000, 32, 8192, true), 2048);

    // Exercise actual OwnerFold opening at minimum legal 4 KiB round-2 grant (K=16 => 8,776 B).
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let mut plan = distinct_plan(None, 32);
    plan.result = ResultForm::CountTopK {
        k: 16,
        count_slot: 1,
    };
    let min_r2_total = OWNER_HDR_BYTES + 16 * 32 + 2 * ROUND2_MIN_BYTES;
    assert_eq!(min_r2_total, 8_776);
    let region = OwnerRegion::try_open(
        TrackedReservation::new("min_r2", &pool),
        min_r2_total,
        &plan,
    )
    .expect("open min round2");
    assert_eq!(region.layout().round2_bytes(), ROUND2_MIN_BYTES);
    let fold = OwnerFold::try_open(plan.clone(), region, CancellationToken::new())
        .expect("open shared T1 in 4 KiB round2");
    drop(fold);
    assert_eq!(pool.reserved(), 0);

    // Just below minimum round-2 region size is rejected; invalid count_slot is rejected.
    let denied = OwnerRegion::try_open(
        TrackedReservation::new("too_small", &pool),
        min_r2_total - 16,
        &plan,
    );
    assert!(matches!(
        denied,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    let mut bad_slot = plan;
    bad_slot.result = ResultForm::CountTopK {
        k: 4,
        count_slot: 2,
    };
    assert!(matches!(
        OwnerRegion::try_open(
            TrackedReservation::new("bad_slot", &pool),
            64 << 10,
            &bad_slot
        ),
        Err(DataFusionError::Plan(_))
    ));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies admission refusal and continuous reservation charging across
/// [`OwnedOutput::into_arrow_buffer`] and [`OwnedOutput::into_retained_batches`]
/// clones until final drop.
#[test]
fn oom_and_handoff_preserve_continuous_charge() {
    let plan = distinct_plan(None, 32);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(600 << 10));
    let mut region =
        OwnerRegion::try_open(TrackedReservation::new("handoff", &pool), 512 << 10, &plan)
            .expect("open");
    region.split().result[0] = 42;
    let out = region.into_output(16).expect("into_output");
    assert_eq!(out.reserved_bytes(), 512 << 10);

    let built = Cell::new(false);
    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::UInt64, false)]));
    let layout =
        PreparedOutputLayout::try_new(schema, &[CopiedColumnKind::UInt64 { nullable: false }])
            .expect("layout");
    let denied = out.into_retained_batches(Some(&pool), &layout, 32 << 10, |_, _| {
        built.set(true);
        Ok(())
    });
    assert!(matches!(
        denied,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert!(!built.get());
    assert_eq!(pool.reserved(), 0);

    let r_under = OwnerRegion::try_open(TrackedReservation::new("under", &pool), 512 << 10, &plan)
        .expect("under");
    let under_err = r_under.into_output(8).expect("out").into_retained_batches(
        None,
        &layout,
        16 << 10,
        |_, _| {
            built.set(true);
            Ok(())
        },
    );
    assert!(matches!(
        under_err,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert!(!built.get());
    assert_eq!(pool.reserved(), 0);

    // Arrow buffer exposes ONLY `used_words * 8` bytes and stays charged across clones.
    let mut r2 = OwnerRegion::try_open(TrackedReservation::new("arrow", &pool), 512 << 10, &plan)
        .expect("open2");
    r2.split().result[0] = 99;
    let buf = r2.into_output(16).expect("out2").into_arrow_buffer();
    assert_eq!(buf.len(), 16 * 8);
    let clone = buf.clone();
    drop(buf);
    assert_eq!(pool.reserved(), 512 << 10);
    drop(clone);
    assert_eq!(pool.reserved(), 0);

    // Copied batch clone survives RetainedBatches::pop_next() EOF and drop.
    let r3 = OwnerRegion::try_open(TrackedReservation::new("retained", &pool), 512 << 10, &plan)
        .expect("open3");
    let mut retained = r3
        .into_output(8)
        .expect("out3")
        .into_retained_batches(None, &layout, 8, |w, b| {
            b.write_u64_column(0, |dst| dst.copy_from_slice(w))
        })
        .expect("retained");
    let b0 = retained.pop_next().expect("first batch");
    let kept = b0.clone();
    drop(b0);
    assert!(retained.pop_next().is_none());
    drop(retained);
    assert_eq!(pool.reserved(), 64);
    drop(kept);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies [`PreparedOutputLayout::try_new`] schema validation, overflow
/// rejection, and unpopulated column guards.
#[test]
fn prepared_output_layout_rejects_mismatches_and_unpopulated_columns() {
    let schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, true)]));
    assert!(PreparedOutputLayout::try_new(schema.clone(), &[]).is_err());
    assert!(
        PreparedOutputLayout::try_new(
            schema.clone(),
            &[CopiedColumnKind::UInt64 { nullable: true }],
        )
        .is_err()
    );
    assert!(
        PreparedOutputLayout::try_new(
            schema.clone(),
            &[CopiedColumnKind::Int64 { nullable: false }],
        )
        .is_err()
    );
    let layout =
        PreparedOutputLayout::try_new(schema, &[CopiedColumnKind::Int64 { nullable: true }])
            .expect("layout");
    assert!(layout.checked_batch_bytes(usize::MAX).is_err());

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let plan = distinct_plan(None, 32);
    let r_unfilled =
        OwnerRegion::try_open(TrackedReservation::new("u", &pool), 512 << 10, &plan).expect("open");
    assert!(
        r_unfilled
            .into_output(4)
            .expect("out")
            .into_retained_batches(None, &layout, 4, |_, _| Ok(()))
            .is_err()
    );
    assert_eq!(pool.reserved(), 0);

    let r_wrong =
        OwnerRegion::try_open(TrackedReservation::new("w", &pool), 512 << 10, &plan).expect("open");
    assert!(
        r_wrong
            .into_output(4)
            .expect("out")
            .into_retained_batches(None, &layout, 4, |_, b| {
                b.write_u64_column(0, |dst| dst.fill(1))
            })
            .is_err()
    );
    assert_eq!(pool.reserved(), 0);

    let r_ok = OwnerRegion::try_open(TrackedReservation::new("ok", &pool), 512 << 10, &plan)
        .expect("open");
    let mut retained = r_ok
        .into_output(4)
        .expect("out")
        .into_retained_batches(None, &layout, 4, |_, b| {
            b.write_i64_column(0, |dst| dst.copy_from_slice(&[-2, -1, 0, 1]))?;
            b.write_null_bitmap(0, |m| m[0] = 0b1101)
        })
        .expect("retained");
    let batch = retained.pop_next().expect("batch");
    assert_eq!(batch.num_rows(), 4);
    assert!(batch.column(0).is_null(1));
    assert!(!batch.column(0).is_null(0));
    assert!(retained.pop_next().is_none());
    drop(retained);
    assert!(pool.reserved() >= 32);
    drop(batch);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies dense admission rejects every span, `lo`, key-kind, rider, and
/// memory boundary violation and accepts the in-bound edges.
#[test]
fn dense_eligibility_enforces_every_boundary() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let open = |plan: &OwnerPlan| {
        OwnerRegion::try_open(TrackedReservation::new("elig", &pool), 4 << 20, plan)
            .expect("open")
            .layout()
            .dense_active()
    };
    let mk_dense = |lo: i64, span: u32| {
        Some(DensePlan {
            lo,
            span,
            rider_entries: 1,
        })
    };
    let mut plan = distinct_plan(mk_dense(0, 64), 32);
    plan.rows = Some(1);
    assert!(open(&plan));
    plan.dense = mk_dense(0, 65);
    assert!(!open(&plan));
    plan.dense = mk_dense(0, 0);
    assert!(!open(&plan));

    plan.rows = Some(1_000_000);
    for (lo, expect) in [
        (DENSE_LO_MIN, true),
        (DENSE_LO_MIN - 1, false),
        (DENSE_LO_MAX, true),
        (DENSE_LO_MAX + 1, false),
    ] {
        plan.dense = mk_dense(lo, 10);
        assert_eq!(open(&plan), expect);
    }

    plan.dense = mk_dense(0, 10);
    plan.group_key = GroupKeyKind::UnsignedInt;
    assert!(!open(&plan));
    plan.group_key = GroupKeyKind::SignedInt;

    let mut v_plan = plan.clone();
    v_plan.fold = distinct_fold(SlotKind::AvgF64, true);
    assert!(open(&v_plan));

    let mut f_plan = plan.clone();
    f_plan.fold = distinct_fold(SlotKind::SumF64, false);
    assert!(!open(&f_plan));

    plan.dense = mk_dense(0, u32::try_from(DENSE_SPAN_MAX + 1).expect("fits"));
    assert!(!open(&plan));
    assert!(!distinct_plan(mk_dense(0, 1000), 32).dense_eligible(1000 * 36 - 1));
}

#[test]
fn two_round_lazy_init_and_topk_sizing_skip_unused_tail() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut plan = distinct_plan(None, 32);
    plan.result = ResultForm::CountTopK {
        k: 10,
        count_slot: 1,
    };
    let min_b = plan.min_bytes().expect("min");
    assert!(min_b < (256 << 10));
    let exec_b = plan
        .execution_bytes(32 << 20, 16 << 20)
        .expect("two-round exec bytes");
    assert!(exec_b <= (20 << 20));

    let mut region =
        OwnerRegion::try_open(TrackedReservation::new("lazy", &pool), exec_b, &plan).expect("open");
    assert_eq!(region.initialized_words(), OWNER_HDR_BYTES / 8);
    let _ = region.split_active_round1(1024);
    assert_eq!(region.initialized_result_words(), OWNER_HDR_BYTES / 8);
    assert!(region.initialized_words() < region.layout().total_words());
    drop(region);
    assert_eq!(pool.reserved(), 0);
}

#[test]
fn count_topk_execution_bytes_scales_above_4mib_when_partition_requires() {
    let desc = RecordDesc::try_new(3, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), true)
        .expect("desc");
    let plan = OwnerPlan {
        fold: FoldDesc::ordinary(desc),
        group_key: GroupKeyKind::Bytes,
        groups: 50_000,
        rows: None,
        pbits: 9,
        result: ResultForm::CountTopK {
            k: 10,
            count_slot: 0,
        },
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: Some(KeyTieCmp::uniform(KeyWordOrder::Fingerprint128, Some(2))),
    };
    let exec_b = plan
        .execution_bytes(64 << 20, 4 << 20)
        .expect("topk exec bytes");
    let layout = RegionLayout::try_new(exec_b, &plan).expect("layout");
    assert!(
        layout.table_bytes() >= (16 << 20),
        "expected uncapped table >= 16 MiB, got {}",
        layout.table_bytes()
    );
}

/// Ordinary single-key `COUNT(*)` count Top-`k` plan.
fn count_topk_plan(k: usize) -> OwnerPlan {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    OwnerPlan {
        fold: FoldDesc::ordinary(desc),
        group_key: GroupKeyKind::SignedInt,
        groups: 64,
        rows: None,
        pbits: 3,
        result: ResultForm::CountTopK { k, count_slot: 0 },
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    }
}

/// Returns `(groups, [key, count] records)` from count Top-K output words.
fn topk_output(words: &[u64]) -> (u64, Vec<[u64; 2]>) {
    let len = unpack_u32_pair(words[0]).0 as usize;
    let base = OWNER_HDR_BYTES / 8;
    let top = (0..len).map(|i| [words[base + 2 * i], words[base + 2 * i + 1]]);
    (words[4], top.collect())
}

/// Returns the `k` best `[key, count]` pairs by count descending, key ascending.
fn brute_topk(pairs: impl IntoIterator<Item = [u64; 2]>, k: usize) -> Vec<[u64; 2]> {
    let mut all: Vec<_> = pairs.into_iter().collect();
    all.sort_by_key(|&[key, count]| (std::cmp::Reverse(count), key));
    all.truncate(k);
    all
}

/// Pushes `rows` as partition `p` of `input` and adds them to `counts`.
fn push_rows(
    input: &mut InMemoryPartitionInput,
    counts: &mut BTreeMap<u64, u64>,
    p: u32,
    rows: impl IntoIterator<Item = (u64, u64)>,
) {
    let mut block = Vec::new();
    for (key, count) in rows {
        block.extend([key, count]);
        *counts.entry(key).or_default() += count;
    }
    input.push_block(p, block);
}

#[test]
fn count_topk_candidates_match_brute_force_and_scrub_recycled_storage() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    // Room for exactly an 8192-slot table plus its header: the largest leaf
    // has almost no spare words, so its candidates overflow and it scans.
    let bytes = (OWNER_HDR_BYTES + 3 * 16).next_multiple_of(8) + TABLE_HDR_BYTES + 8192 * 16;
    let region = OwnerRegion::try_open(
        TrackedReservation::new("cand", &pool),
        bytes,
        &count_topk_plan(3),
    )
    .expect("open");
    let mut fold =
        OwnerFold::try_open(count_topk_plan(3), region, CancellationToken::new()).expect("fold");
    let (mut input, mut counts) = (InMemoryPartitionInput::new(2), BTreeMap::new());
    // Partition 0 fills the heap. Partition 1 is a small leaf whose candidate
    // ids land in the words after its table; partition 2's larger table covers
    // those words, falls back to the full scan, and must not read the ids back
    // as records.
    push_rows(&mut input, &mut counts, 0, (0..8).map(|k| (k, k + 1)));
    push_rows(&mut input, &mut counts, 1, (100..104).map(|k| (k, 7)));
    push_rows(
        &mut input,
        &mut counts,
        2,
        (1000..4000).map(|k| (k, k % 7 + 1)),
    );
    for p in 0..3 {
        fold.fold_partition(p, &input).expect("fold");
    }
    let out = fold.finish().expect("finish");
    let (groups, top) = topk_output(out.words());
    assert_eq!(groups, counts.len() as u64);
    assert_eq!(top, brute_topk(counts.iter().map(|(&k, &c)| [k, c]), 3));
    assert_eq!(top, [[7, 8], [6, 7], [100, 7]]);
    drop(out);
    assert_eq!(pool.reserved(), 0);
}

/// Partition input whose eight-record estimate undersizes every table, forcing
/// table-full subdivision recovery.
struct UnderEst(InMemoryPartitionInput);

/// Reports a fixed undersized estimate and delegates visits to the wrapped input.
impl PartitionInput for UnderEst {
    /// Returns eight records regardless of partition, undersizing the table.
    fn estimated_records(&self, _: u32) -> usize {
        8
    }
    /// Visits the wrapped in-memory partition unchanged.
    ///
    /// # Errors
    ///
    /// Returns the wrapped input's visitor or cancellation error.
    fn visit_partition(
        &self,
        p: u32,
        v: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        self.0.visit_partition(p, v)
    }
}

/// Count Top-K candidate memory must be released when a fold is cancelled,
/// and table-full subdivision recovery must still produce the exact Top-K.
#[test]
fn count_topk_candidates_release_on_cancel_and_subdivision_recovery() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let (mut input, mut counts) = (InMemoryPartitionInput::new(2), BTreeMap::new());
    push_rows(&mut input, &mut counts, 0, (0..8).map(|k| (k, 2)));
    push_rows(
        &mut input,
        &mut counts,
        1,
        (8..3000).map(|k| (k, k % 5 + 1)),
    );
    push_rows(
        &mut input,
        &mut counts,
        1,
        (8..3000).step_by(3).map(|k| (k, 1)),
    );

    let cancel = CancellationToken::new();
    let region = OwnerRegion::try_open(
        TrackedReservation::new("cancel", &pool),
        1 << 20,
        &count_topk_plan(4),
    )
    .expect("open");
    let mut fold = OwnerFold::try_open(count_topk_plan(4), region, cancel.clone()).expect("fold");
    fold.fold_partition(0, &input).expect("warm heap");
    cancel.cancel();
    assert!(fold.fold_partition(1, &input).is_err());
    drop(fold);
    assert_eq!(pool.reserved(), 0);

    let (mut groups, mut tops) = (0, Vec::new());
    let token = CancellationToken::new();
    let under = UnderEst(input);
    fold_one_round_with_recovery(
        "cand",
        &count_topk_plan(4),
        &under,
        &[0, 1],
        &pool,
        &token,
        |out| {
            let (g, top) = topk_output(out.words());
            groups += g;
            tops.extend(top);
            Ok(())
        },
    )
    .expect("recovery");
    assert_eq!(groups, counts.len() as u64);
    assert_eq!(
        brute_topk(tops, 4),
        brute_topk(counts.iter().map(|(&k, &c)| [k, c]), 4)
    );
    assert_eq!(pool.reserved(), 0);
}

/// A composite 5x8 count/representative Top-K fold that overflows its table
/// must recover through subdivision with exact counts and minimum codes.
#[test]
fn count_rep_5x8_topk_recovers_from_table_full_subdivision() {
    let slots = [SlotKind::Count, SlotKind::MinCode];
    let desc = RecordDesc::try_new(5, 5, &slots, Some(0), true).expect("5x8");
    let plan = OwnerPlan {
        fold: FoldDesc::ordinary(desc),
        group_key: GroupKeyKind::Composite,
        ..count_topk_plan(4)
    };
    let (mut input, mut want) = (InMemoryPartitionInput::new(8), BTreeMap::new());
    for (p, step) in [(0_u32, 1_usize), (1, 1), (1, 3)] {
        let mut block = Vec::new();
        for k in (0_u64..2500).step_by(step) {
            // Keys 0..4 lead with distinct counts; codes fold to the minimum.
            let count = if k < 4 {
                400 + 10 * k + u64::from(p)
            } else {
                k % 5 + 1
            };
            let code = (k * 7 + step as u64 * 13 + u64::from(p)) % 1000;
            block.extend([k, k >> 3, !k, k ^ 0x55, u64::from(p), count, code, 3]);
            let e = want.entry([k, k >> 3, !k, k ^ 0x55, u64::from(p)]);
            let (c, m) = e.or_insert((0, u64::MAX));
            (*c, *m) = (*c + count, (*m).min(code));
        }
        input.push_block(p, block);
    }
    let (pool, token) = (
        Arc::new(GreedyMemoryPool::new(16 << 20)) as Arc<dyn MemoryPool>,
        CancellationToken::new(),
    );
    let (mut groups, mut tops) = (0, Vec::<[u64; 8]>::new());
    let under = UnderEst(input);
    fold_one_round_with_recovery("rep", &plan, &under, &[0, 1], &pool, &token, |out| {
        let words = out.words();
        let len = unpack_u32_pair(words[0]).0 as usize;
        tops.extend(words[OWNER_HDR_BYTES / 8..][..len * 8].as_chunks::<8>().0);
        groups += words[4];
        Ok(())
    })
    .expect("recovery");
    tops.sort_by_key(|r| std::cmp::Reverse(r[5]));
    tops.truncate(4);
    let mut best: Vec<_> = want
        .iter()
        .map(|(&[a, b, c, d, e], &(n, m))| [a, b, c, d, e, n, m, 3])
        .collect();
    best.sort_by_key(|r| std::cmp::Reverse(r[5]));
    best.truncate(4);
    assert_eq!((groups, tops), (want.len() as u64, best));
    assert_eq!(pool.reserved(), 0);
}

/// Reaching the table never zeroes run-result capacity: `result` grows only to
/// the run directory plus what emission needs, clamped to capacity, while a
/// Top-K heap initializes whole and outputs reject prefixes beyond `result`.
#[test]
fn run_results_initialize_only_the_extent_emission_requires() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let plan = distinct_plan(None, 32);
    let one_round = OwnerPlan {
        fold: FoldDesc::ordinary(plan.fold.record.clone()),
        ..plan
    };
    let mut region = OwnerRegion::try_open(
        TrackedReservation::new("lazy_runs", &pool),
        4 << 20,
        &one_round,
    )
    .expect("open");
    let result_words = region.layout().result_bytes() / 8;
    let _ = region.split_active_round1(1 << 16);
    assert_eq!(region.initialized_result_words(), OWNER_HDR_BYTES / 8);
    let counts = |r: &OwnerRegion| (r.init_counts().result_inits, r.init_counts().table_inits);
    assert_eq!(counts(&region), (0, 1));
    region.ensure_result_room(64, 10);
    assert_eq!(region.initialized_result_words(), RUN_OFF / 8 + 8 + 10);
    region.ensure_result_room(64, 10);
    assert_eq!(counts(&region), (1, 1));
    region.ensure_result_room(u64::MAX, usize::MAX);
    assert_eq!(region.initialized_result_words(), result_words);
    assert_eq!(counts(&region), (2, 1));
    assert!(matches!(
        region.into_output(result_words + 1),
        Err(DataFusionError::Plan(_))
    ));

    let mut topk = OwnerRegion::try_open(
        TrackedReservation::new("lazy_topk", &pool),
        256 << 10,
        &count_topk_plan(4),
    )
    .expect("topk");
    topk.ensure_result_room(0, 0);
    topk.ensure_result_room(0, 0);
    assert_eq!(
        topk.initialized_result_words(),
        topk.layout().result_bytes() / 8
    );
    assert_eq!(counts(&topk), (1, 0));
    drop(topk);
    assert_eq!(pool.reserved(), 0);
}

/// Refused opens, compact outputs, and reopen growth under a tight pool leave
/// every other reservation charged exactly and release the refused region.
#[test]
fn tight_pool_refusals_restore_exact_reservations() {
    let region_bytes = 256 << 10;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(region_bytes + 64));
    let plan = count_topk_plan(4);
    let mut region =
        OwnerRegion::try_open(TrackedReservation::new("held", &pool), region_bytes, &plan)
            .expect("open");
    assert_eq!(pool.reserved(), region_bytes);
    let denied = OwnerRegion::try_open(TrackedReservation::new("denied", &pool), 4096, &plan);
    assert!(matches!(
        denied,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(pool.reserved(), region_bytes);

    region.split().result[OWNER_HDR_BYTES / 8] = 7;
    let compact = region.clone_compact_output_and_keep(
        OWNER_HDR_BYTES / 8 + 8,
        TrackedReservation::new("compact", &pool),
    );
    assert!(matches!(
        compact,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(pool.reserved(), region_bytes);
    assert_eq!(
        region.active_words(OWNER_HDR_BYTES / 8 + 1)[OWNER_HDR_BYTES / 8],
        7
    );

    let grown = region.try_reopen_reusing(2 * region_bytes, &plan);
    assert!(matches!(grown, Err(DataFusionError::ResourcesExhausted(_))));
    assert_eq!(pool.reserved(), 0);
}

/// Repeatedly reusing a poisoned region for a small, a large, and a small
/// count Top-K partition (so candidate ids land where later tables lie) must
/// emit the identical Top-K exactly once, in rank order, every round.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn reused_poisoned_region_emits_identical_ordered_topk() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 << 20));
    let plan = count_topk_plan(5);
    let (mut input, mut counts) = (InMemoryPartitionInput::new(2), BTreeMap::new());
    push_rows(&mut input, &mut counts, 0, (0..8).map(|k| (k, k + 1)));
    push_rows(
        &mut input,
        &mut counts,
        1,
        (1_000..9_000).map(|k| (k, k % 9 + 1)),
    );
    push_rows(&mut input, &mut counts, 2, (100..104).map(|k| (k, 9)));
    let want = [[100, 9], [101, 9], [102, 9], [103, 9], [1_007, 9]];
    let (mut reusable, mut prev) = (None::<OwnerRegion>, RegionInitCounts::default());
    for round in 0..4 {
        if let Some(region) = reusable.as_mut() {
            let s = region.split();
            for words in [s.result, s.table] {
                words.fill(0x5A5A_5A5A_5A5A_5A5A);
            }
        }
        let mut emitted = Vec::new();
        fold_one_round_with_recovery_reusing(
            "reuse_topk",
            &plan,
            &input,
            &[0, 1, 2],
            (&pool, &CancellationToken::new()),
            &mut reusable,
            |words| {
                emitted.push(topk_output(words).1);
                Ok(())
            },
        )
        .expect("fold");
        assert_eq!(emitted, [want], "round {round}");
        // The fresh first round zeroes candidate scratch, proving candidates
        // ran; reused rounds never reallocate or zero scratch again, and clear
        // the sentinels earlier tables dirtied instead.
        let c = reusable.as_ref().expect("reused").init_counts();
        assert!(c.scratch_inits > 0 && c.reopen_grows == 0, "round {round}");
        if round > 0 {
            assert_eq!(c.scratch_inits, prev.scratch_inits, "round {round}");
            assert!(c.dirty_clears > prev.dirty_clears, "round {round}");
        }
        prev = c;
    }
    drop(reusable);
    assert_eq!(pool.reserved(), 0);
}

/// Clearing a dirtied table prefix zeroes every prefix word for records of at
/// most 16 words, clears only each slot's sentinel for wider records (keeping
/// their payload words), honors a prefix ending mid-record, leaves words past
/// the prefix untouched, and reuses one workspace across record widths.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn dirty_table_clear_vacates_prefix_across_record_widths() {
    /// Nonzero fill for every table word before clearing, so any word the
    /// clear zeroes or leaves untouched is distinguishable from a live one.
    const POISON: u64 = 0x5A5A_5A5A_5A5A_5A5A;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let plan = count_topk_plan(4);
    let mut region =
        OwnerRegion::try_open(TrackedReservation::new("clear", &pool), 64 << 10, &plan)
            .expect("open");
    for kw in [1, 7, 15, 16, 23] {
        let desc = RecordDesc::try_new(kw, kw, &[SlotKind::Count], Some(0), false).expect("desc");
        let (rw, sentinel) = (desc.words(), desc.sentinel());
        for dirty in [6 * rw, 6 * rw + rw / 2] {
            region.split_active_round1(dirty + rw).table[..dirty + rw].fill(POISON);
            region.clear_dirty_table(&desc, dirty);
            let table = &region.split_active_round1(dirty + rw).table[..dirty + rw];
            for (i, &w) in table.iter().enumerate() {
                let cleared = i < dirty && (rw <= 16 || i % rw == sentinel);
                let want = if cleared { 0 } else { POISON };
                assert_eq!(w, want, "rw={rw} dirty={dirty} word {i}");
            }
        }
    }
    drop(region);
    assert_eq!(pool.reserved(), 0);
}
