use std::cell::Cell;

use arrow::datatypes::{DataType, Field, Schema};
use datafusion::execution::memory_pool::GreedyMemoryPool;
use tokio_util::sync::CancellationToken;

use crate::oracle::memory::reservation_counters::count_reservation_work;

use super::*;
use crate::oracle::engine::owner::{DENSE_SPAN_MAX, OwnerFold};
use crate::oracle::engine::{DistinctDesc, RecordDesc, SlotKind};

fn distinct_plan(dense: Option<DensePlan>, groups: usize) -> OwnerPlan {
    let pair = RecordDesc::try_new(2, 1, &[SlotKind::SumI64], None, false).expect("pair");
    let acc = RecordDesc::try_new(
        1,
        1,
        &[SlotKind::Count, SlotKind::Count, SlotKind::SumI64],
        Some(0),
        false,
    )
    .expect("acc");
    let fold = FoldDesc::try_distinct(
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
    let ranges = [
        slices.result.as_ptr_range(),
        slices.marker.as_ptr_range(),
        slices.dense.as_ptr_range(),
        slices.table.as_ptr_range(),
        slices.round2.as_ptr_range(),
    ];
    for pair in ranges.windows(2) {
        assert_eq!(pair[0].end, pair[1].start);
    }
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

    let v_pair = RecordDesc::try_new(2, 1, &[SlotKind::AvgF64], None, true).expect("vp");
    let v_acc = RecordDesc::try_new(
        1,
        1,
        &[SlotKind::Count, SlotKind::Count, SlotKind::AvgF64],
        Some(0),
        true,
    )
    .expect("va");
    let mut v_plan = plan.clone();
    v_plan.fold = FoldDesc::try_distinct(
        v_pair,
        v_acc,
        DistinctDesc {
            group_words: 1,
            argument_words: 1,
            tags: 1,
            flags_word: None,
            null_argument_bit: None,
            count_slots: Arc::from([1]),
        },
    )
    .expect("vf");
    assert!(open(&v_plan));

    let f_pair = RecordDesc::try_new(2, 1, &[SlotKind::SumF64], None, false).expect("fp");
    let f_acc = RecordDesc::try_new(
        1,
        1,
        &[SlotKind::Count, SlotKind::Count, SlotKind::SumF64],
        Some(0),
        false,
    )
    .expect("fa");
    let mut f_plan = plan.clone();
    f_plan.fold = FoldDesc::try_distinct(
        f_pair,
        f_acc,
        DistinctDesc {
            group_words: 1,
            argument_words: 1,
            tags: 1,
            flags_word: None,
            null_argument_bit: None,
            count_slots: Arc::from([1]),
        },
    )
    .expect("ff");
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
