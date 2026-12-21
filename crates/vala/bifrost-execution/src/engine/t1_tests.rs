use std::collections::BTreeMap;
use std::sync::Arc;

use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::engine::block_store::BlockStore;
use crate::engine::owner::{OwnerFold, PartitionInput};
use crate::engine::region::{GroupKeyKind, OwnerPlan, OwnerRegion, ResultForm};
use crate::engine::t1_batch::tests::{CancelOnFlush, FlakySink, unique_args};
use crate::engine::{FoldDesc, SlotKind};
use crate::fused::test_support::count_thread_allocations;
use crate::resources::memory::TrackedReservation;

pub(in crate::engine) struct VecSink {
    pub(in crate::engine) parts: BTreeMap<u32, Vec<Vec<u64>>>,
    rw: usize,
    pub(in crate::engine) total_records: usize,
    pub(in crate::engine) flushed_blocks: usize,
}

impl VecSink {
    pub(in crate::engine) fn new(rw: usize) -> Self {
        Self {
            parts: BTreeMap::new(),
            rw,
            total_records: 0,
            flushed_blocks: 0,
        }
    }

    fn sum_by_key(&self) -> BTreeMap<u64, i64> {
        let mut out = BTreeMap::new();
        for blocks in self.parts.values() {
            for block in blocks {
                for rec in block.chunks_exact(self.rw) {
                    let cnt = i64::from_ne_bytes(rec[1].to_ne_bytes());
                    *out.entry(rec[0]).or_insert(0) += cnt;
                }
            }
        }
        out
    }
}

impl BlockSink for VecSink {
    fn flush_block(&mut self, part: u32, records: &[u64], count: usize) -> DataFusionResult<()> {
        assert_eq!(records.len(), count * self.rw);
        self.parts.entry(part).or_default().push(records.to_vec());
        self.total_records += count;
        self.flushed_blocks += 1;
        Ok(())
    }
}

fn count_desc() -> RecordDesc {
    RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc")
}

#[test]
fn machine_estimate_and_grant_sizing() {
    let ref_m = MachineFacts::reference();
    let undetected = MachineFacts::with_l2(None);
    let c6a = MachineFacts::with_l2(Some(512 << 10));
    let tiny = MachineFacts::with_l2(Some(32 << 10));
    assert_eq!(t1_default_bytes(&ref_m), 512 << 10);
    assert_eq!(t1_default_bytes(&undetected), 512 << 10);
    assert_eq!(t1_default_bytes(&c6a), 128 << 10);
    assert_eq!(t1_default_bytes(&tiny), 16 << 10);

    assert_eq!(t1_open_bytes(0, 32, &c6a), 128 << 10);
    assert_eq!(t1_open_bytes(3_000, 32, &c6a), 256 << 10);
    assert_eq!(t1_open_bytes(10_000, 32, &c6a), 128 << 10);
    assert_eq!(t1_open_bytes((128 << 10) / 32, 32, &c6a), 128 << 10);
    assert_eq!(t1_request_bytes(64, 32, &c6a), 32 << 10);

    let desc = count_desc();
    let mut small_grant = vec![0_u64; (384 << 10) / 8];
    let plan_g = T1Plan {
        machine: c6a,
        groups: 3_000,
        width: 1,
        ..T1Plan::default()
    };
    let t_g = T1::try_open(&mut small_grant, &desc, plan_g).expect("open grant");
    assert_eq!(t_g.cap(), 8192);
    assert_eq!(t_g.geometry().pbits, 3);

    let mut large_grant = vec![0_u64; (2 << 20) / 8];
    let t_l = T1::try_open(&mut large_grant, &desc, plan_g).expect("open large");
    assert_eq!(t_l.geometry().pbits, 5);

    // Pinned Round-2 partition bits resist grant recutting (200k * 32B in 128 KiB => 4 bits).
    let mut r2_grant = vec![0_u64; (128 << 10) / 8];
    let r2_plan = T1Plan {
        groups: 200_000,
        width: 1,
        table_request_override: Some(32 << 10),
        disable_run_carry: true,
        pinned_partition_bits: Some(4),
        ..T1Plan::default()
    };
    let t_r2 = T1::try_open(&mut r2_grant, &desc, r2_plan).expect("r2");
    assert_eq!(t_r2.geometry().pbits, 4);
    assert_eq!(t_r2.geometry().parts, 16);
}

#[test]
fn evicts_home_not_neighbor() {
    let desc = count_desc();
    let mut storage = vec![0_u64; (2 << 20) / 8];
    let plan = T1Plan {
        partition_bits: Some(3),
        ..T1Plan::default()
    };
    let (cap, cap_bits, pbits) = {
        let t1_open = T1::try_open(&mut storage, &desc, plan).expect("open");
        (
            t1_open.cap(),
            t1_open.cap().trailing_zeros(),
            t1_open.geometry().pbits,
        )
    };

    let shift = 64 - u64::from(cap_bits);
    let home_bits = u64::try_from(cap - 1).expect("cap fits") << shift;
    let k0 = KeyHash::word_preimage(home_bits);
    let k1 = KeyHash::word_preimage(home_bits | 1);
    let k2 = KeyHash::word_preimage(home_bits | 2);
    let expected_part = KeyHash::word(k0).partition(u32::from(pbits));

    let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("open");
    let mut sink = VecSink::new(2);
    for k in [k0, k1, k2] {
        t1.push(&[k, 1], &mut sink).expect("push");
    }
    assert_eq!(t1.evictions(), 1);
    assert_eq!(t1.len(), 2);

    // Flush pool BEFORE draining table: only the home victim `k0` was evicted.
    t1.flush_pool_only(&mut sink).expect("flush pool only");
    assert_eq!(sink.total_records, 1);
    assert_eq!(sink.sum_by_key(), BTreeMap::from([(k0, 1)]));
    assert!(sink.parts.contains_key(&expected_part));

    t1.finish(&mut sink).expect("finish");
    assert_eq!(
        sink.sum_by_key(),
        BTreeMap::from([(k0, 1), (k1, 1), (k2, 1)])
    );
}

fn verify_est_threshold(width: u16, groups: u64, expect_bypass: bool) {
    let desc = RecordDesc::try_new(
        1,
        1,
        &[SlotKind::Count, SlotKind::SumI64, SlotKind::SumI64],
        Some(0),
        false,
    )
    .expect("32B");
    let mut storage = vec![0_u64; (4 << 20) / 8];
    let shift = 64 - 14_u32;
    let mk_key = |i: u64| KeyHash::word_preimage((5_u64 << shift) | i);
    let plan = T1Plan {
        groups,
        width,
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("open");
    assert_eq!(t1.is_est(), expect_bypass);
    let mut sink = VecSink::new(4);
    t1.push(&[mk_key(0), 1, 0, 0], &mut sink).expect("h0");
    t1.push(&[mk_key(1), 1, 0, 0], &mut sink).expect("h1");
    for i in 100..8290_u64 {
        t1.push(
            &[KeyHash::word_preimage((i << shift) ^ 0x200), 1, 0, 0],
            &mut sink,
        )
        .expect("fill");
    }
    assert_eq!(t1.len(), 8192);
    for i in 2..66_u64 {
        t1.push(&[mk_key(i), 1, 0, 0], &mut sink).expect("evict");
        assert!(!t1.is_bypass());
    }
    assert_eq!(t1.evictions(), 64);
    let trigger = mk_key(999_999);
    t1.push(&[trigger, 1, 0, 0], &mut sink).expect("confirm");
    assert_eq!(t1.is_bypass(), expect_bypass);
    t1.finish(&mut sink).expect("finish");
    assert_eq!(sink.sum_by_key().get(&trigger), Some(&1));
}

#[test]
fn estimated_bypass_requires_confirmation() {
    let desc = RecordDesc::try_new(
        1,
        1,
        &[SlotKind::Count, SlotKind::SumI64, SlotKind::SumI64],
        Some(0),
        false,
    )
    .expect("32B");
    let mut storage = vec![0_u64; (4 << 20) / 8];
    let shift = 64 - 14_u32;
    let mk_key = |i: u64| KeyHash::word_preimage((5_u64 << shift) | i);
    let p8 = T1Plan {
        groups: 16_385,
        width: 8,
        ..T1Plan::default()
    };
    let mut half_t1 = T1::try_open(&mut storage, &desc, p8).expect("half");
    let mut sink = VecSink::new(4);
    for i in 0..8191_u64 {
        half_t1
            .push(
                &[KeyHash::word_preimage((i << shift) ^ 0x100), 1, 0, 0],
                &mut sink,
            )
            .expect("fill");
    }
    for i in 0..67_u64 {
        half_t1
            .push(&[mk_key(i), 1, 0, 0], &mut sink)
            .expect("evict");
    }
    assert_eq!(half_t1.len(), 8191);
    assert_eq!(half_t1.evictions(), 67);
    assert!(!half_t1.is_bypass());

    // Width 8 boundary (cap = 16,384) and Width 7 boundary (8 * cap = 131,072).
    verify_est_threshold(8, 16_384, false);
    verify_est_threshold(8, 16_385, true);
    verify_est_threshold(7, 8 * 16_384, false);
    verify_est_threshold(7, 8 * 16_384 + 1, true);
}

#[test]
fn observed_bypass_is_strict_after_four_turns() {
    let desc = count_desc();
    let mut storage = vec![0_u64; (2 << 20) / 8];
    let plan = T1Plan {
        partition_bits: Some(3),
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("open");
    let cap = t1.cap();
    let win = 4 * cap.max(1024);
    let shift = 64 - cap.trailing_zeros();
    let mut sink = VecSink::new(2);

    let max_no_bypass = (win * 19) / 20;
    let non_evict = win - max_no_bypass;
    t1.push(&[KeyHash::word_preimage(0), 1], &mut sink)
        .expect("h0");
    t1.push(&[KeyHash::word_preimage(1), 1], &mut sink)
        .expect("h1");
    for s in 2..(non_evict as u64) {
        t1.push(&[KeyHash::word_preimage(s << shift), 1], &mut sink)
            .expect("non");
    }
    for i in 0..max_no_bypass {
        t1.push(&[KeyHash::word_preimage(100 + (i as u64)), 1], &mut sink)
            .expect("ev");
    }
    assert_eq!(t1.evictions(), u64::try_from(max_no_bypass).expect("fits"));
    assert!(!t1.is_bypass());

    // First qualifying boundary: max_no_bypass + 1 triggers on exact win-th insert.
    let mut t2 = T1::try_open(&mut storage, &desc, plan).expect("open2");
    let mut sink2 = VecSink::new(2);
    t2.push(&[KeyHash::word_preimage(0), 1], &mut sink2)
        .expect("h0");
    t2.push(&[KeyHash::word_preimage(1), 1], &mut sink2)
        .expect("h1");
    for s in 2..((non_evict - 1) as u64) {
        t2.push(&[KeyHash::word_preimage(s << shift), 1], &mut sink2)
            .expect("non");
    }
    for i in 0..max_no_bypass {
        t2.push(&[KeyHash::word_preimage(100 + (i as u64)), 1], &mut sink2)
            .expect("ev");
        assert!(!t2.is_bypass());
    }
    let trigger = KeyHash::word_preimage(999_999);
    t2.push(&[trigger, 1], &mut sink2).expect("trigger");
    assert!(t2.is_bypass());
    t2.finish(&mut sink2).expect("finish");
    assert_eq!(sink2.sum_by_key().get(&trigger), Some(&1));
}

#[test]
fn run_carry_closes_at_window_boundary() {
    let desc = count_desc();
    let mut storage = vec![0_u64; (2 << 20) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, T1Plan::default()).expect("open");
    let mut sink = VecSink::new(2);
    let rows: Vec<u64> = (0..12_u64).flat_map(|i| [i / 4, 1]).collect();

    for runs in [Some(0), None, Some(1)] {
        t1.push_window(
            RecordWindow {
                records: &rows,
                selection: None,
                runs,
                const_key: false,
            },
            &mut sink,
        )
        .expect("win");
    }
    let const_rows: Vec<u64> = (0..5_u64).flat_map(|_| [99_u64, 1]).collect();
    t1.push_window(
        RecordWindow {
            records: &const_rows,
            selection: None,
            runs: Some(1),
            const_key: true,
        },
        &mut sink,
    )
    .expect("const");
    assert_eq!(t1.run_counters(), (22, 7, 12));
    t1.finish(&mut sink).expect("finish");
    assert_eq!(
        sink.sum_by_key(),
        BTreeMap::from([(0, 12), (1, 12), (2, 12), (99, 5)])
    );
}

#[test]
fn block_geometry_and_flush_preserve_every_record() {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count, SlotKind::SumI64], Some(0), false)
        .expect("desc");
    let mut small = vec![0_u64; (600 << 10) / 8];
    let t_small = T1::try_open(
        &mut small,
        &desc,
        T1Plan {
            groups: 16,
            ..T1Plan::default()
        },
    )
    .expect("small");
    assert_eq!(t_small.geometry().block_bytes, 9_120);

    let mut large = vec![0_u64; (4 << 20) / 8];
    let mut t1 = T1::try_open(
        &mut large,
        &desc,
        T1Plan {
            policy: T1BypassPolicy {
                declared_bypass: true,
                ..T1BypassPolicy::default()
            },
            ..T1Plan::default()
        },
    )
    .expect("large");
    assert_eq!(t1.geometry().block_bytes, 32_704 / 24 * 24);

    let mut sink = VecSink::new(3);
    let mut expected = BTreeMap::new();
    for i in 0..200_000_u64 {
        let k = i % 50_000;
        let v = i64::try_from((i % 17) + 1).expect("small");
        t1.push(&[k, 1, u64::from_ne_bytes(v.to_ne_bytes())], &mut sink)
            .expect("push");
        let cur = expected.entry(k).or_insert((0_i64, 0_i64));
        cur.0 += 1;
        cur.1 += v;
    }
    assert!(t1.flushes() > 0);
    t1.finish(&mut sink).expect("finish");
    let mut got = BTreeMap::new();
    for block in sink.parts.values().flatten() {
        for rec in block.as_chunks::<3>().0 {
            let e = got.entry(rec[0]).or_insert((0_i64, 0_i64));
            e.0 += i64::from_ne_bytes(rec[1].to_ne_bytes());
            e.1 += i64::from_ne_bytes(rec[2].to_ne_bytes());
        }
    }
    assert_eq!(got, expected);
}

#[test]
fn bypass_policies_normalize_bits_and_permit_held() {
    let desc = count_desc();
    let mut storage = vec![0_u64; (2 << 20) / 8];
    let mut open_bypass = |pbits: Option<u8>, policy: T1BypassPolicy| {
        let t = T1::try_open(
            &mut storage,
            &desc,
            T1Plan {
                groups: 0,
                partition_bits: pbits,
                policy,
                ..T1Plan::default()
            },
        )
        .expect("open");
        (t.is_bypass(), t.is_held())
    };
    assert!(open_bypass(None, T1BypassPolicy::default()).0);
    assert!(open_bypass(Some(0), T1BypassPolicy::default()).0);
    assert!(open_bypass(Some(4), T1BypassPolicy::default()).0);
    assert!(!open_bypass(Some(3), T1BypassPolicy::default()).0);

    // Held table defers initial bypass, then transitions via observed bypass.
    let mut held_t1 = T1::try_open(
        &mut storage,
        &desc,
        T1Plan {
            policy: T1BypassPolicy {
                held: true,
                ..T1BypassPolicy::default()
            },
            ..T1Plan::default()
        },
    )
    .expect("held");
    assert!(held_t1.is_held() && !held_t1.is_bypass());
    let win = 4 * held_t1.cap().max(1024);
    let mut sink = VecSink::new(2);
    for i in 0..win {
        held_t1
            .push(&[KeyHash::word_preimage(i as u64), 1], &mut sink)
            .expect("p");
    }
    assert!(held_t1.is_bypass());
}

#[test]
fn observed_bypass_respects_hosted_and_256_byte_width() {
    let mut storage = vec![0_u64; (4 << 20) / 8];
    let mut sink = VecSink::new(2);
    let desc = count_desc();
    let mut hosted_t1 = T1::try_open(
        &mut storage,
        &desc,
        T1Plan {
            policy: T1BypassPolicy {
                hosted: true,
                ..T1BypassPolicy::default()
            },
            ..T1Plan::default()
        },
    )
    .expect("hosted");
    let win_h = 4 * hosted_t1.cap().max(1024);
    for i in 0..win_h {
        hosted_t1
            .push(&[KeyHash::word_preimage(i as u64), 1], &mut sink)
            .expect("h");
    }
    assert!(!hosted_t1.is_bypass());

    let mut s256 = vec![SlotKind::Count];
    s256.extend(std::iter::repeat_n(SlotKind::SumI64, 30));
    let mut s264 = s256.clone();
    s264.push(SlotKind::SumI64);
    let d256 = RecordDesc::try_new(1, 1, &s256, Some(0), false).expect("256B");
    let d264 = RecordDesc::try_new(1, 1, &s264, Some(0), false).expect("264B");
    let obs_plan = T1Plan {
        partition_bits: Some(3),
        ..T1Plan::default()
    };
    for (d, expect_bypass) in [(d256, true), (d264, false)] {
        let mut t = T1::try_open(&mut storage, &d, obs_plan).expect("open");
        let win = 4 * t.cap().max(1024);
        let mut rec = vec![0_u64; d.words()];
        rec[d.sentinel()] = 1;
        let mut s = VecSink::new(d.words());
        for i in 0..win {
            rec[0] = KeyHash::word_preimage(i as u64);
            t.push(&rec, &mut s).expect("push");
        }
        assert_eq!(t.is_bypass(), expect_bypass);
    }
}

fn run_wide_t1_zero_alloc() {
    struct CountSink(usize);
    impl BlockSink for CountSink {
        fn flush_block(&mut self, _: u32, _: &[u64], cnt: usize) -> DataFusionResult<()> {
            self.0 += cnt;
            Ok(())
        }
    }

    let wide = RecordDesc::try_new(39, 1, &[SlotKind::Count], Some(0), false).expect("320B");
    let mut storage = vec![0_u64; (2 << 20) / 8];
    let mut t1 = T1::try_open(
        &mut storage,
        &wide,
        T1Plan {
            partition_bits: Some(3),
            ..T1Plan::default()
        },
    )
    .expect("open");
    assert!(!t1.is_bypass());
    let cap_bits = t1.cap().trailing_zeros();
    let mut rows = Vec::with_capacity(40 * 12);
    let mut probe = vec![0_u64; 39];
    let mut found = 0_usize;
    let mut v = 0_u64;
    while found < 12 {
        probe[0] = v;
        if KeyHash::of(&probe).home(cap_bits, 0) == 7 {
            rows.extend_from_slice(&probe);
            rows.push(1);
            found += 1;
        }
        v += 1;
    }
    let mut wide_sink = CountSink(0);
    let ((), allocs) = count_thread_allocations(|| {
        t1.push_window(
            RecordWindow {
                records: &rows,
                selection: None,
                runs: Some(1),
                const_key: false,
            },
            &mut wide_sink,
        )
        .expect("wide window");
        assert!(t1.evictions() > 0);
        t1.finish(&mut wide_sink).expect("wide finish");
    });
    assert_eq!(allocs, 0);
    assert_eq!(wide_sink.0, 12);
}

fn decode_owner_runs_map(words: &[u64]) -> BTreeMap<u64, u64> {
    let (_, nruns) = crate::engine::topk::unpack_u32_pair(words[1]);
    let mut got = BTreeMap::new();
    for r in 0..nruns as usize {
        let (off_b, cnt) =
            crate::engine::topk::unpack_u32_pair(words[crate::engine::region::RUN_DIR_OFF / 8 + r]);
        let base = off_b as usize / 8;
        for j in 0..cnt as usize {
            got.insert(words[base + j * 2], words[base + j * 2 + 1]);
        }
    }
    got
}

#[test]
fn wide_t1_and_block_store_retry_exact_once() {
    struct FailSecondSink<'a>(&'a mut BlockStore, usize, bool);
    impl BlockSink for FailSecondSink<'_> {
        fn flush_block(&mut self, part: u32, rec: &[u64], cnt: usize) -> DataFusionResult<()> {
            self.1 += 1;
            if self.1 == 2 && !self.2 {
                self.2 = true;
                return Err(DataFusionError::ResourcesExhausted("injected".to_owned()));
            }
            self.0.flush_block(part, rec, cnt)
        }
    }

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    run_wide_t1_zero_alloc();

    let desc = count_desc();
    let mut small = vec![0_u64; (96 << 10) / 8];
    let t_plan = T1Plan {
        groups: 64,
        partition_bits: Some(3),
        ..T1Plan::default()
    };
    let mut t_retry = T1::try_open(&mut small, &desc, t_plan).expect("small");
    assert!(!t_retry.is_bypass());
    let parts = t_retry.geometry().parts;
    let pbits = t_retry.geometry().pbits;
    let mut store = BlockStore::new(parts, 2, TrackedReservation::new("bs", &pool)).expect("bs");
    let r_shift = 64 - t_retry.cap().trailing_zeros();
    let mut expected = BTreeMap::new();
    for i in 0..800_u64 {
        let k = KeyHash::word_preimage(((i % 64) << r_shift) | i);
        let cnt = (i % 3) + 1;
        for _ in 0..cnt {
            t_retry.push(&[k, 1], &mut store).expect("push");
        }
        *expected.entry(k).or_insert(0_u64) += cnt;
    }
    assert!(t_retry.evictions() > 0);
    let mut fail_sink = FailSecondSink(&mut store, 0, false);
    assert!(t_retry.flush_and_drain(&mut fail_sink).is_err());
    t_retry.flush_and_drain(&mut store).expect("retry");
    let plan = OwnerPlan {
        fold: FoldDesc::ordinary(count_desc()),
        group_key: GroupKeyKind::SignedInt,
        groups: 800,
        rows: None,
        pbits,
        result: ResultForm::Runs,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let region =
        OwnerRegion::try_open(TrackedReservation::new("own", &pool), 256 << 10, &plan).expect("r");
    let mut fold = OwnerFold::try_open(plan, region, CancellationToken::new()).expect("fold");
    for p in 0..u32::try_from(parts).expect("u32") {
        if store.estimated_records(p) > 0 {
            fold.fold_partition(p, &store).expect("replay");
        }
    }
    assert_eq!(
        decode_owner_runs_map(fold.finish().expect("fin").words()),
        expected
    );
}

#[test]
fn t1_view_drain_and_flush_poll_cancellation() {
    let desc = count_desc();
    let mut storage = vec![0_u64; (512 << 10) / 8];
    let mut t1 = T1::try_open(
        &mut storage,
        &desc,
        T1Plan {
            partition_bits: Some(3),
            ..T1Plan::default()
        },
    )
    .expect("t1");
    let mut sink = VecSink::new(2);
    for i in 0..1200_u64 {
        t1.push(&[KeyHash::word_preimage(i << 40), 1], &mut sink)
            .expect("push");
    }
    let state = t1.suspend();
    let cancel_v = CancellationToken::new();
    let view = T1View::from_state(&storage, &desc, &state).expect("view");
    let (mut seen, mut poll) = (0_usize, CancelPoll::new(&cancel_v));
    let err_v = view.visit_partition(0, &mut poll, &mut |_| {
        seen += 1;
        cancel_v.cancel();
        Ok(ControlFlow::Continue(()))
    });
    assert!(matches!(err_v, Err(DataFusionError::Execution(_))));
    assert!(seen <= 1);
    assert!(matches!(
        view.partition_record_count(0, &mut poll),
        Err(DataFusionError::Execution(_))
    ));

    let cancel_f = CancellationToken::new();
    let reg_f = T1CancelRegistration::new(cancel_f.clone());
    let mut t1_r = T1::resume(&mut storage, &desc, state).expect("resume");
    let mut csink = CancelOnFlush(&cancel_f, 0);
    let err_d = t1_r.flush_and_drain_with_cancel(&mut csink, Some(reg_f.flag()));
    assert!(matches!(err_d, Err(DataFusionError::Execution(_))));
    assert_eq!(
        csink.1, 1,
        "no second block delivered after callback cancel"
    );
}

/// Verifies [`T1View::partition_record_count`] polls cancellation beyond
/// `1,024` inspected slots and settles all pool reservations to zero.
#[test]
fn counting_cancel_poll_beyond_1024_slots_settles_zero() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 << 20));
    let mut res = TrackedReservation::new("t1_count_cancel", &pool);
    let bytes = 1 << 20;
    res.try_grow_to(bytes).expect("admit");
    let mut storage = vec![0_u64; bytes / 8];
    let desc = RecordDesc::try_new(
        1,
        1,
        &[SlotKind::Count, SlotKind::SumI64, SlotKind::SumI64],
        Some(0),
        false,
    )
    .expect("desc");
    let plan = T1Plan {
        groups: 300,
        pinned_partition_bits: Some(3),
        table_request_override: Some(64 << 10),
        policy: T1BypassPolicy {
            held: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("t1");
    let mut sink = VecSink::new(4);
    for i in 0..300_u64 {
        t1.push(&[KeyHash::word_preimage(i << 53), 1, 0, 0], &mut sink)
            .expect("push");
    }
    let state = t1.suspend();
    assert_eq!(state.opened, OPENED_OVER);
    let view = T1View::from_state(&storage, &desc, &state).expect("view");
    let cancel = CancellationToken::new();
    let mut poll = CancelPoll::new(&cancel);
    poll.set_trip_after_polls(Some(3));
    let err = view.partition_record_count(0, &mut poll);
    assert!(matches!(err, Err(DataFusionError::Execution(_))));
    drop(storage);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies [`T1::try_push_no_flush`] observed-bypass drain polls cancellation
/// beyond `1,024` inspected slots without flushing and settles to zero.
#[test]
fn observed_bypass_no_flush_drain_cancels_beyond_1024_slots() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 << 20));
    let mut res = TrackedReservation::new("t1_drain_cancel", &pool);
    let bytes = 1 << 20;
    res.try_grow_to(bytes).expect("admit");
    let mut storage = vec![0_u64; bytes / 8];
    let desc = RecordDesc::try_new(
        1,
        1,
        &[SlotKind::Count, SlotKind::SumI64, SlotKind::SumI64],
        Some(0),
        false,
    )
    .expect("desc");
    let plan = T1Plan {
        pinned_partition_bits: Some(3),
        table_request_override: Some(64 << 10),
        policy: T1BypassPolicy {
            held: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("t1");
    assert_eq!(t1.cap(), 2048);
    let cancel = CancellationToken::new();
    for slot in 2..260_u64 {
        let k = KeyHash::word_preimage(slot << (64 - 11));
        assert_eq!(
            t1.try_push_no_flush(&[k, 1, 0, 0], &cancel).expect("seed"),
            T1PushOutcome::Ok
        );
    }
    t1.set_drain_trip_after_polls(Some(2));
    let mut hit = None;
    for seq in 0..7_934_u64 {
        let home0 = KeyHash::word_preimage(seq & 0x001f_ffff_ffff_ffff);
        match t1.try_push_no_flush(&[home0, 1, 0, 0], &cancel) {
            Ok(T1PushOutcome::Ok) => {}
            Ok(T1PushOutcome::PoolFull) => panic!("unexpected pool full"),
            Err(e) => {
                hit = Some(e);
                break;
            }
        }
    }
    assert!(matches!(hit, Some(DataFusionError::Execution(_))));
    let _ = t1.suspend();
    drop(storage);
    drop(res);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies [`T1::writer`] stays held on held tables, rejects wrong fixed widths
/// without reserving, routes identical partitions in bypass, and flushes/retries
/// cleanly when the pool fills.
#[test]
fn bypass_4w_writer_rejects_ineligible_and_flushes_on_pool_full() {
    let desc_4w = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
        .expect("4w");
    let desc_val = RecordDesc::try_new(1, 1, &[SlotKind::Count, SlotKind::MinCode], Some(0), true)
        .expect("val");
    let mut small = vec![0_u64; (256 << 10) / 8];
    let held_plan = T1Plan {
        pinned_partition_bits: Some(3),
        policy: T1BypassPolicy {
            held: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    let mut t1_held = T1::try_open(&mut small, &desc_4w, held_plan).expect("held");
    assert!(!t1_held.writer(None).is_bypass());
    assert_eq!(t1_held.appender_opens(), 0);
    let bypass_plan = bypass_plan_8_parts();
    let mut t1_val = T1::try_open(&mut small, &desc_val, bypass_plan).expect("val");
    let mut val_sink = VecSink::new(desc_val.words());
    assert!(matches!(
        t1_val.writer(None).push_fixed([1, 2, 3], &mut val_sink),
        Err(DataFusionError::Plan(_))
    ));
    assert_eq!((t1_val.buffered, t1_val.next_block), (0, 0));

    let mut ref_storage = vec![0_u64; (256 << 10) / 8];
    let mut t1_fast = T1::try_open(&mut small, &desc_4w, bypass_plan).expect("fast");
    let mut t1_ref = T1::try_open(&mut ref_storage, &desc_4w, bypass_plan).expect("ref");
    let (mut sink_fast, mut sink_ref) = (VecSink::new(4), VecSink::new(4));
    let mut writer = t1_fast.writer(None);
    assert!(writer.is_bypass());
    for i in 0..8_500_u64 {
        let rec = [
            i.wrapping_mul(0x9e37_79b9_7f4a_7c15),
            i ^ 0x5555,
            i + 1,
            i | (1 << 32),
        ];
        writer.push_fixed(rec, &mut sink_fast).expect("fast append");
        t1_ref.push(&rec, &mut sink_ref).expect("ref push");
    }
    drop(writer);
    assert!(t1_fast.flushes() > 0, "expected forced T1 pool flushes");
    t1_fast.finish(&mut sink_fast).expect("finish fast");
    t1_ref.finish(&mut sink_ref).expect("finish ref");
    assert_eq!(sink_fast.total_records, 8_500);
    assert_eq!(sink_fast.parts, sink_ref.parts);
}

fn sorted_4w_part_recs(sink: &VecSink, part: u32) -> Vec<[u64; 4]> {
    let mut recs: Vec<[u64; 4]> = sink
        .parts
        .get(&part)
        .into_iter()
        .flatten()
        .flat_map(|b| b.as_chunks::<4>().0)
        .copied()
        .collect();
    recs.sort_unstable();
    recs
}

pub(in crate::engine) fn mid_drain_4w_plans() -> (RecordDesc, T1Plan, T1Plan) {
    let desc = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
        .expect("4w");
    let plan = T1Plan {
        groups: 16_385,
        width: 8,
        pinned_partition_bits: Some(3),
        ..T1Plan::default()
    };
    let hosted = T1BypassPolicy {
        hosted: true,
        ..T1BypassPolicy::default()
    };
    (
        desc,
        plan,
        T1Plan {
            policy: hosted,
            ..plan
        },
    )
}

/// Verifies general-mode 4-word `T1` transitions mid-drain through one retained
/// [`T1Writer`] route, preserving the triggering record and all trailing
/// records identically and settling pool reservations to zero.
#[test]
fn bypass_4w_mid_drain_transition_preserves_records_and_settles_zero() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let mut res = TrackedReservation::new("t1_bypass_mid_drain", &pool);
    let bytes = 256 << 10;
    res.try_grow_to(bytes * 2).expect("admit");
    let (desc, plan, ref_plan) = mid_drain_4w_plans();
    let (mut s_fast, mut s_ref) = (vec![0_u64; bytes / 8], vec![0_u64; bytes / 8]);
    let mut t1_fast = T1::try_open(&mut s_fast, &desc, plan).expect("fast");
    let mut t1_ref = T1::try_open(&mut s_ref, &desc, ref_plan).expect("ref");
    assert!(!t1_fast.is_bypass());
    let (mut sink_fast, mut sink_ref) = (VecSink::new(4), VecSink::new(4));
    let mut writer = t1_fast.writer(None);
    let (mut transition_at, mut trigger_rec) = (None, None);
    for i in 0..10_000_u64 {
        let rec = [
            i.wrapping_mul(0x9e37_79b9_7f4a_7c15),
            i ^ 0x5555_aaaa,
            (i % 7) + 1,
            i | (1 << 32),
        ];
        let was_bypass = writer.is_bypass();
        writer.push_fixed(rec, &mut sink_fast).expect("push");
        if !was_bypass && writer.is_bypass() {
            assert!(transition_at.is_none(), "route transitions once");
            transition_at = Some(i);
            trigger_rec = Some(rec);
        }
        t1_ref.push(&rec, &mut sink_ref).expect("ref push");
    }
    drop(writer);
    assert!(matches!(transition_at, Some(idx) if idx > 0 && idx < 9_500) && !t1_ref.is_bypass());
    assert_eq!(t1_fast.appender_opens(), 1, "one retained route transition");
    t1_fast.finish(&mut sink_fast).expect("finish fast");
    t1_ref.finish(&mut sink_ref).expect("finish ref");
    assert_eq!(sink_fast.total_records, 10_000);
    let trigger = trigger_rec.expect("trigger");
    let trigger_part = KeyHash::of(&[trigger[0], trigger[1]]).partition(3);
    assert_eq!(
        sorted_4w_part_recs(&sink_fast, trigger_part)
            .iter()
            .filter(|&&r| r == trigger)
            .count(),
        1
    );
    for p in 0..8_u32 {
        assert_eq!(
            sorted_4w_part_recs(&sink_fast, p),
            sorted_4w_part_recs(&sink_ref, p)
        );
    }
    drop((s_fast, s_ref, res));
    assert_eq!(pool.reserved(), 0);
}

/// Bypass plan pinning eight partitions for direct pool-append tests.
pub(in crate::engine) fn bypass_plan_8_parts() -> T1Plan {
    T1Plan {
        pinned_partition_bits: Some(3),
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    }
}

/// Packed-head appends of every record width (`2..=10` words) cross block boundaries over
/// dirty storage whose stale chain links look valid, and flush skips empty
/// buckets while delivering full and partial buckets exactly once in order.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn packed_head_appends_cross_blocks_and_flush_empty_and_partial_buckets() {
    for rw in 2..=10_usize {
        let desc =
            RecordDesc::try_new(rw - 1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
        let mut storage = vec![0x0000_0001_0000_0001_u64; (256 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
        let brecs = t1.geometry().block_recs;
        assert!(t1.geometry().nblocks >= 4, "rw={rw}");
        let mut expect: BTreeMap<u32, Vec<u64>> = BTreeMap::new();
        let mut sink = VecSink::new(rw);
        let mut app = t1.appender(None);
        for (part, n) in [(0_u32, 2 * brecs + brecs / 2), (5, 1)] {
            for i in 0..n as u64 {
                let rec: Vec<u64> = (0..rw as u64)
                    .map(|w| (u64::from(part) << 48) | (i << 8) | w)
                    .collect();
                app.append(part, &rec, &mut sink).expect("app");
                expect.entry(part).or_default().extend_from_slice(&rec);
            }
        }
        assert_eq!(
            (*app.pool.next_block, *app.pool.buffered),
            (0, 0),
            "rw={rw}"
        );
        app.finish();
        assert_eq!(*app.pool.next_block, 4, "rw={rw}");
        drop(app);
        assert_eq!(t1.buffered, (2 * brecs + brecs / 2 + 1) as u64);
        assert_eq!(t1.next_block, 4);
        t1.flush_pool(&mut sink, None).expect("flush");
        assert_eq!(sink.parts.keys().copied().collect::<Vec<_>>(), [0, 5]);
        assert_eq!(
            sink.flushed_blocks, 4,
            "rw={rw}: 2 full + 1 partial + 1 single"
        );
        for (part, words) in &expect {
            assert_eq!(&sink.parts[part].concat(), words, "rw={rw} part={part}");
        }
        assert_eq!(t1.buffered, 0);
        assert!(
            t1.try_append_record(5, &expect[&5]),
            "drained heads reopen blocks"
        );
        let mut again = VecSink::new(rw);
        t1.flush_pool(&mut again, None).expect("reflush");
        assert_eq!(again.parts[&5].concat(), expect[&5]);
    }
}

/// Table-mode `T1` opened over dirty side and pool storage aggregates exactly
/// like one opened over zeroed storage.
#[test]
fn table_mode_over_dirty_storage_matches_zeroed_storage() {
    let desc = count_desc();
    let plan = T1Plan {
        pinned_partition_bits: Some(3),
        groups: 512,
        ..T1Plan::default()
    };
    let mut dirty = vec![0x0000_0001_0000_0001_u64; (256 << 10) / 8];
    let mut zeroed = vec![0_u64; (256 << 10) / 8];
    let (mut dirty_sink, mut zero_sink) = (VecSink::new(2), VecSink::new(2));
    for (storage, sink) in [(&mut dirty, &mut dirty_sink), (&mut zeroed, &mut zero_sink)] {
        let mut t1 = T1::try_open(storage, &desc, plan).expect("open");
        assert!(!t1.is_bypass());
        for i in 0..20_000_u64 {
            t1.push(&[i % 1_500, 1], sink).expect("push");
        }
        t1.finish(sink).expect("finish");
    }
    let sums = zero_sink.sum_by_key();
    assert_eq!(sums.len(), 1_500);
    assert_eq!(dirty_sink.sum_by_key(), sums);
}

/// A retained 4-word writer flushing into a refusing `BlockStore` surfaces
/// `ResourcesExhausted` from a refused pool flush, keeps every accepted record
/// exactly once (stored or still buffered), and settles to zero.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn retained_4w_writer_refusal_during_transition_settles_zero() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(160 << 10));
    let desc = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
        .expect("4w");
    let mut storage = vec![0_u64; (64 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
    let depot = crate::engine::block_store::SlabDepot::new(&pool);
    let res = TrackedReservation::new("refusing_store", &pool);
    let mut store = BlockStore::with_depot(8, 4, res, Some(depot)).expect("store");
    let mut writer = t1.writer(None);
    let (mut accepted, mut failure) = (Vec::new(), None);
    for i in 0..40_000_u64 {
        let rec = [i.wrapping_mul(0x9e37_79b9_7f4a_7c15), i ^ 0x55, 1, i];
        if let Err(err) = writer.push_fixed(rec, &mut store) {
            failure = Some(err);
            break;
        }
        accepted.push(rec);
    }
    drop(writer);
    assert!(matches!(
        failure,
        Some(DataFusionError::ResourcesExhausted(_))
    ));
    assert!(t1.flushes() > 0 && !accepted.is_empty());
    assert_eq!(
        store.total_records() as u64 + t1.buffered,
        accepted.len() as u64
    );
    let mut seen: Vec<u64> = Vec::new();
    for part in 0..8 {
        store
            .visit_partition(part, &mut |s| {
                seen.extend_from_slice(s);
                Ok(std::ops::ControlFlow::Continue(()))
            })
            .expect("visit");
    }
    let mut leftover = VecSink::new(4);
    t1.flush_pool(&mut leftover, None).expect("drain T1");
    for blocks in leftover.parts.values() {
        seen.extend(blocks.iter().flatten());
    }
    let mut seen: Vec<[u64; 4]> = seen.as_chunks::<4>().0.to_vec();
    seen.sort_unstable();
    accepted.sort_unstable();
    assert_eq!(seen, accepted, "every accepted record exactly once");
    drop(store);
    assert_eq!(pool.reserved(), 0);
}

/// A failed slot initialization that would open a fresh block (empty head or
/// full block) leaves the chain untouched: flush delivers only published
/// records, and the unclaimed block is reused by the next append.
#[test]
fn failed_init_at_block_boundary_exposes_no_dirty_records() {
    let rw = 3_usize;
    let desc = RecordDesc::try_new(rw - 1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    let mut storage = vec![0x0000_0001_0000_0001_u64; (256 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
    let brecs = t1.geometry().block_recs;
    let full: Vec<u64> = (0..(brecs * rw) as u64).collect();
    for rec in full.chunks_exact(rw) {
        assert!(t1.try_append_record(0, rec));
    }
    let snap = (t1.next_block, t1.buffered, t1.meta_words.to_vec());
    for part in [0_u32, 1] {
        let err = t1.pool_ref().try_append_with(rw, part, |dst| {
            dst.fill(0xdead);
            Err(DataFusionError::Execution("init failed".to_owned()))
        });
        assert!(err.is_err(), "part={part}");
    }
    assert_eq!((t1.next_block, t1.buffered, t1.meta_words.to_vec()), snap);
    let mut sink = VecSink::new(rw);
    t1.flush_pool(&mut sink, None).expect("flush");
    assert_eq!(sink.parts.keys().copied().collect::<Vec<_>>(), [0]);
    assert_eq!(sink.parts[&0].concat(), full);

    let (a, b) = ([7_u64, 8, 9], [4_u64, 5, 6]);
    assert!(t1.try_append_record(0, &full[..rw]));
    assert!(t1.try_append_record(0, &a));
    assert!(t1.try_append_record(1, &b));
    let mut again = VecSink::new(rw);
    t1.flush_pool(&mut again, None).expect("reflush");
    assert_eq!(again.parts[&0].concat(), [&full[..rw], &a[..]].concat());
    assert_eq!(again.parts[&1].concat(), b);
}

/// Collects every 4-word record `store` holds across its eight partitions,
/// sorted for multiset comparison.
pub(in crate::engine) fn sorted_store_recs_4w(store: &BlockStore) -> Vec<[u64; 4]> {
    let mut words: Vec<u64> = Vec::new();
    for part in 0..8 {
        store
            .visit_partition(part, &mut |s| {
                words.extend_from_slice(s);
                Ok(std::ops::ControlFlow::Continue(()))
            })
            .expect("visit");
    }
    let mut recs = words.as_chunks::<4>().0.to_vec();
    recs.sort_unstable();
    recs
}

/// Differential drain: a retained 4-word writer over dirty, repeatedly
/// exhausted pool storage routes a partition-skewed stream into a
/// `BlockStore` that refuses admission mid-flush; a cancelled flush and a
/// retry of the refused record then deliver exactly the input multiset once,
/// with no reservation left behind.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn retained_4w_drain_differential_skew_refusal_cancel_retry() {
    let cap = 4 << 20;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(cap));
    let desc = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
        .expect("4w");
    let mut input: Vec<[u64; 4]> = (0..60_000_u64)
        .map(|i| {
            [
                i.wrapping_mul(0x9e37_79b9_7f4a_7c15),
                i ^ 0x55,
                i % 5 + 1,
                i,
            ]
        })
        .filter(|r| r[3] % 8 == 0 || KeyHash::of(&[r[0], r[1]]).partition(3) == 0)
        .collect();
    let mut storage = vec![0x0000_0001_0000_0001_u64; (64 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
    let depot = crate::engine::block_store::SlabDepot::new(&pool);
    let res = TrackedReservation::new("diff_store", &pool);
    let mut store = BlockStore::with_depot(8, 4, res, Some(depot)).expect("store");
    let mut hog = TrackedReservation::new("diff_hog", &pool);
    let (mut next, mut refused) = (0, None);
    let mut writer = t1.writer(None);
    while next < input.len() {
        if next == input.len() / 2 {
            hog.sync_exact(cap - pool.reserved()).expect("hog");
        }
        match writer.push_fixed(input[next], &mut store) {
            Ok(()) => next += 1,
            Err(err) => {
                refused = Some(err);
                break;
            }
        }
    }
    drop(writer);
    assert!(matches!(
        refused,
        Some(DataFusionError::ResourcesExhausted(_))
    ));
    assert!(t1.flushes() > 1 && next > input.len() / 2 && next < input.len());
    assert_eq!(store.total_records() as u64 + t1.buffered, next as u64);
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let cancel_reg = T1CancelRegistration::new(cancelled);
    assert!(
        t1.flush_pool_only_with_cancel(&mut store, Some(cancel_reg.flag()))
            .is_err()
    );
    assert_eq!(store.total_records() as u64 + t1.buffered, next as u64);
    hog.sync_exact(0).expect("release hog");
    let mut writer = t1.writer(None);
    for rec in &input[next..] {
        writer.push_fixed(*rec, &mut store).expect("retry append");
    }
    drop(writer);
    t1.finish(&mut store).expect("finish");
    assert!(
        store.estimated_records(0) * 2 > input.len(),
        "partition 0 holds the skew"
    );
    input.sort_unstable();
    assert_eq!(
        sorted_store_recs_4w(&store),
        input,
        "exact emitted multiset"
    );
    drop((store, hog));
    assert_eq!(pool.reserved(), 0, "no leaked reservation");
}

/// Pushes `recs` through one [`T1Writer`] span polling `cancel` and through
/// generic [`T1::push`] over identical storage and `plan`, asserting
/// identical flushed partition contents (records and block order) with
/// nothing left buffered; returns `(opened_bypass, ended_bypass)` for the
/// writer's table. Runs of 3-word `[arg, 0, 1]` records go through
/// [`T1Writer::push_args3`] in batches of up to 64, every other record
/// through [`T1Writer::push`].
///
/// # Panics
///
/// Panics if either table fails to open or push, or if the two tables'
/// bypass state, flush counts, buffered records, or flushed contents differ.
fn assert_writer_matches_push(
    desc: &RecordDesc,
    plan: T1Plan,
    recs: &[Vec<u64>],
    cancel: Option<&AtomicBool>,
) -> (bool, bool) {
    let (mut s_w, mut s_r) = (vec![0_u64; (256 << 10) / 8], vec![0_u64; (256 << 10) / 8]);
    let mut t_w = T1::try_open(&mut s_w, desc, plan).expect("writer t1");
    let mut t_r = T1::try_open(&mut s_r, desc, plan).expect("ref t1");
    let opened = t_w.is_bypass();
    let (mut sink_w, mut sink_r) = (VecSink::new(desc.words()), VecSink::new(desc.words()));
    let mut w = t_w.writer(cancel);
    let mut args = Vec::with_capacity(64);
    for rec in recs {
        t_r.push(rec, &mut sink_r).expect("ref push");
        if desc.words() == 3 && rec[1..] == [0, 1] && args.len() < 64 {
            args.push(rec[0]);
            continue;
        }
        w.push_args3(&args, &mut sink_w).expect("writer args3");
        args.clear();
        if desc.words() == 3 && rec[1..] == [0, 1] {
            args.push(rec[0]);
        } else {
            w.push(rec, &mut sink_w).expect("writer push");
        }
    }
    w.push_args3(&args, &mut sink_w).expect("writer args3 tail");
    drop(w);
    let ended = t_w.is_bypass();
    assert_eq!((ended, t_w.flushes()), (t_r.is_bypass(), t_r.flushes()));
    t_w.flush_and_drain(&mut sink_w).expect("finish writer");
    t_r.flush_and_drain(&mut sink_r).expect("finish ref");
    assert_eq!((t_w.buffered, t_w.len(), t_r.buffered), (0, 0, 0));
    assert_eq!(sink_w.parts, sink_r.parts);
    assert!(sink_w.total_records > 0);
    (opened, ended)
}

/// Global `[arg, 0, 1]`/`[0, 1, 1]`, grouped `[group, distinct, flags, 1]`,
/// and rider-carrying (sum + count + validity) distinct records match the
/// generic push for duplicate-heavy streams with null groups and args and for
/// genuinely unique (null-free) signed and unsigned streams, in table mode,
/// across a mid-stream adaptive bypass transition, and in declared bypass,
/// with and without a live cancellation token (batched global records take
/// the hoisted probe either way).
#[test]
fn writer_matches_generic_push_across_distinct_shapes() {
    let global = RecordDesc::try_new(2, 2, &[], None, false).expect("global");
    let grouped = RecordDesc::try_new(3, 1, &[], None, false).expect("grouped");
    let riders =
        RecordDesc::try_new(3, 1, &[SlotKind::SumI64, SlotKind::Count], Some(1), true).expect("r");
    assert_eq!((global.words(), grouped.words(), riders.words()), (3, 4, 6));
    let table = T1Plan {
        pinned_partition_bits: Some(3),
        groups: 512,
        ..T1Plan::default()
    };
    let phi = 0x9e37_79b9_7f4a_7c15_u64;
    let key = |i: u64, unique: bool| {
        let (g, d) = if unique {
            (i.wrapping_mul(phi), i ^ 0x55)
        } else {
            (i % 37, i % 53)
        };
        let flags = u64::from(!unique)
            * (u64::from(g.is_multiple_of(11)) | (u64::from(d.is_multiple_of(13)) << 1));
        let signed = |v: u64| v.wrapping_sub(20);
        (
            signed(g * u64::from(flags & 1 == 0)),
            signed(d * u64::from(flags < 2)),
            flags,
        )
    };
    for unique in [false, true] {
        let (mut g3, mut g4, mut g6) = (Vec::new(), Vec::new(), Vec::new());
        for i in 0..50_000_u64 {
            let (g, d, flags) = key(i, unique);
            g3.push(if flags & 2 == 0 {
                vec![d, 0, 1]
            } else {
                vec![0, 1, 1]
            });
            g4.push(vec![g, d, flags, 1]);
            g6.push(vec![
                g,
                d,
                flags,
                (i % 9).wrapping_sub(4),
                1,
                u64::from(i % 5 != 0),
            ]);
        }
        let live = T1CancelRegistration::new(CancellationToken::new());
        for (desc, recs) in [(&global, &g3), (&grouped, &g4), (&riders, &g6)] {
            for cancel in [None, Some(live.flag())] {
                let (opened, ended) = assert_writer_matches_push(desc, table, recs, cancel);
                let rw = desc.words();
                assert!(!opened && ended == unique, "unique={unique} rw={rw}");
                let bypass = assert_writer_matches_push(desc, bypass_plan_8_parts(), recs, cancel);
                assert_eq!(bypass, (true, true));
            }
        }
    }
}

/// A cancelled registration stops [`T1Writer::push_args3`] in table mode and
/// across a table-to-bypass transition without reopening a pool view per arg.
#[test]
fn push_args3_table_mode_observes_cancellation() {
    let desc = RecordDesc::try_new(2, 2, &[], None, false).expect("global");
    let plan = T1Plan {
        pinned_partition_bits: Some(3),
        groups: 512,
        ..T1Plan::default()
    };
    let args = unique_args(50_000);
    let mut storage = vec![0_u64; (256 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("t1");
    assert!(!t1.is_bypass());
    let mut sink = VecSink::new(desc.words());
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let reg = T1CancelRegistration::new(cancelled);
    let mut w = t1.writer(Some(reg.flag()));
    let err = args.chunks(64).try_for_each(|c| w.push_args3(c, &mut sink));
    drop(w);
    assert!(matches!(err, Err(DataFusionError::Execution(_))), "{err:?}");

    let mut t2 = T1::try_open(&mut storage, &desc, plan).expect("t2");
    let (live, mut sink2, mut tripped) =
        (CancellationToken::new(), VecSink::new(desc.words()), false);
    let live_reg = T1CancelRegistration::new(live.clone());
    let mut w = t2.writer(Some(live_reg.flag()));
    let err2 = args.chunks(64).try_for_each(|chunk| {
        let res = w.push_args3(chunk, &mut sink2);
        if !tripped && w.is_bypass() {
            live.cancel();
            tripped = true;
        }
        res
    });
    drop(w);
    assert!(tripped && matches!(err2, Err(DataFusionError::Execution(_))));
    assert_eq!(t2.appender_opens(), 1);
}

/// Grouped 4-word records of one group, so every record routes to one
/// partition and the pool exhausts after exactly `nblocks * block_recs`.
pub(in crate::engine) fn one_partition_recs(n: u64) -> Vec<[u64; 4]> {
    (0..n)
        .map(|d| [7, d.wrapping_mul(0x9e37_79b9_7f4a_7c15), 0, 1])
        .collect()
}

/// Pushes `rec` through [`T1Writer::push_fixed`] when `fixed`, otherwise
/// through the runtime-width [`T1Writer::push`].
///
/// # Errors
///
/// Returns the error the chosen push returns.
pub(in crate::engine) fn push_4(
    w: &mut T1Writer<'_, '_>,
    rec: [u64; 4],
    fixed: bool,
    sink: &mut impl BlockSink,
) -> DataFusionResult<()> {
    if fixed {
        w.push_fixed(rec, sink)
    } else {
        w.push(&rec, sink)
    }
}

/// Pushes `recs` through one [`T1Writer`] span over `t1` ([`push_4`] with
/// `fixed`) and returns `(pre_settlement, (flushes, buffered))` across the
/// segment settlement boundary.
///
/// # Panics
///
/// Panics if any push fails.
pub(in crate::engine) fn push_span(
    t1: &mut T1<'_>,
    recs: &[[u64; 4]],
    fixed: bool,
    sink: &mut VecSink,
) -> ((u32, u64), (u64, u64)) {
    let mut w = t1.writer(None);
    for &rec in recs {
        push_4(&mut w, rec, fixed, sink).expect("span push");
    }
    let pre = w.committed_counters();
    drop(w);
    (pre, (t1.flushes(), t1.buffered))
}

/// A bypassed writer span whose last record finds the pool full flushes
/// every block once and buffers only that record; a span that exactly
/// refills the pool flushes nothing; the next span's first record then
/// exhausts the pool and flushes again, so after finish the partition holds
/// the whole input in order, through both the runtime-width and the
/// fixed-width push.
#[test]
fn writer_pool_exhaustion_on_first_and_last_record_flushes_exactly() {
    let desc = RecordDesc::try_new(3, 1, &[], None, false).expect("grouped");
    for fixed in [false, true] {
        let mut storage = vec![0x0000_0001_0000_0001_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
        let geo = t1.geometry();
        let full = geo.nblocks * geo.block_recs;
        let recs = one_partition_recs(2 * full as u64 + 1);
        let mut sink = VecSink::new(4);
        assert_eq!(
            push_span(&mut t1, &recs[..=full], fixed, &mut sink),
            ((0, 0), (1, 1))
        );
        assert_eq!(t1.next_block, 1);
        assert_eq!(
            (sink.total_records, sink.flushed_blocks),
            (full, geo.nblocks)
        );
        let refill = &recs[full + 1..2 * full];
        assert_eq!(
            push_span(&mut t1, refill, fixed, &mut sink),
            ((1, 1), (1, full as u64))
        );
        assert_eq!(t1.next_block as usize, geo.nblocks);
        assert_eq!(
            push_span(&mut t1, &recs[2 * full..], fixed, &mut sink),
            ((0, 0), (2, 1))
        );
        assert_eq!(t1.next_block, 1);
        assert_eq!(sink.total_records, 2 * full);
        t1.finish(&mut sink).expect("finish");
        let part = KeyHash::of(&[7]).partition(u32::from(geo.pbits));
        assert_eq!(sink.parts.keys().copied().collect::<Vec<_>>(), [part]);
        assert_eq!(sink.parts[&part].concat(), recs.concat(), "fixed={fixed}");
    }
}

/// A sink refusal mid-flush and a cancelled retry each leave the refused
/// record unwritten with every accepted record either delivered or still
/// buffered; a healed retry then delivers the input exactly once, in order,
/// through both the runtime-width and the fixed-width push.
#[test]
fn writer_sink_refusal_and_cancelled_retry_deliver_exactly_once() {
    for fixed in [false, true] {
        assert_refusal_and_cancelled_retry_exactly_once(fixed);
    }
}

/// Body of [`writer_sink_refusal_and_cancelled_retry_deliver_exactly_once`]
/// for one push flavor ([`push_4`] with `fixed`).
///
/// # Panics
///
/// Panics if delivery is not exactly once and in order.
fn assert_refusal_and_cancelled_retry_exactly_once(fixed: bool) {
    let desc = RecordDesc::try_new(3, 1, &[], None, false).expect("grouped");
    let mut storage = vec![0_u64; (64 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
    let geo = t1.geometry();
    let full = geo.nblocks * geo.block_recs;
    let recs = one_partition_recs(2 * full as u64 + 3);
    let fail_at = geo.nblocks / 2;
    let mut sink = FlakySink {
        inner: VecSink::new(4),
        fail_at,
        armed: true,
    };
    let mut w = t1.writer(None);
    let err = recs
        .iter()
        .position(|&r| push_4(&mut w, r, fixed, &mut sink).is_err())
        .expect("refusal");
    drop(w);
    assert_eq!((err, t1.next_block as usize), (full, geo.nblocks));
    let delivered = (sink.inner.total_records as u64, sink.inner.flushed_blocks);
    assert_eq!(delivered, ((fail_at * geo.block_recs) as u64, fail_at));
    assert_eq!(delivered.0 + t1.buffered, full as u64);
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let cancel_reg = T1CancelRegistration::new(cancelled);
    let res = push_4(
        &mut t1.writer(Some(cancel_reg.flag())),
        recs[err],
        fixed,
        &mut sink,
    );
    assert!(matches!(res, Err(DataFusionError::Execution(_))));
    assert_eq!(sink.inner.total_records as u64 + t1.buffered, full as u64);
    sink.armed = false;
    let mut w = t1.writer(None);
    for &rec in &recs[err..] {
        push_4(&mut w, rec, fixed, &mut sink).expect("healed retry");
    }
    drop(w);
    t1.flush_and_drain(&mut sink).expect("finish");
    assert_eq!(t1.buffered, 0);
    let part = KeyHash::of(&[7]).partition(u32::from(geo.pbits));
    assert_eq!(sink.inner.parts[&part].concat(), recs.concat());
}

/// `n` records of `W` words (`W - 1` key words, implicit count last) whose
/// keys are duplicate-heavy (`unique == false`) or distinct, spread over
/// every partition.
pub(in crate::engine) fn fixed_width_recs<const W: usize>(n: u64, unique: bool) -> Vec<[u64; W]> {
    (0..n)
        .map(|i| {
            let k = if unique {
                i.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            } else {
                i % 97
            };
            let mut rec = [1; W];
            for (j, word) in (0_u32..).zip(&mut rec[..W - 1]) {
                *word = k.rotate_left(7 * j) ^ u64::from(j);
            }
            rec
        })
        .collect()
}

/// Pushes `recs` through [`T1Writer::push_fixed`], [`T1Writer::push_lifted`],
/// and the runtime-width [`T1Writer::push`] over identical `words`-word
/// storage and `plan`, asserting identical bypass state, flushes, buffered
/// records, and delivered partition blocks; returns the flush count.
///
/// # Panics
///
/// Panics if any table fails to open or push, or if the paths disagree.
fn assert_fixed_matches_push<const W: usize>(plan: T1Plan, words: usize, recs: &[[u64; W]]) -> u64 {
    let desc = RecordDesc::try_new(W - 1, 1, &[], None, false).expect("desc");
    assert_eq!(desc.words(), W);
    let runs = [0, 1, 2].map(|path| {
        let mut storage = vec![0_u64; words];
        let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("open");
        let mut sink = VecSink::new(W);
        let mut w = t1.writer(None);
        for rec in recs {
            match path {
                0 => w.push(rec, &mut sink),
                1 => w.push_fixed(*rec, &mut sink),
                _ => w.push_lifted::<W>(rec, &mut sink),
            }
            .expect("push");
        }
        drop(w);
        let state = (t1.is_bypass(), t1.flushes(), t1.buffered);
        t1.flush_and_drain(&mut sink).expect("finish");
        assert_eq!((t1.buffered, t1.len()), (0, 0));
        (state, sink.parts)
    });
    let general = runs[0].clone();
    assert!(runs.iter().all(|run| *run == general), "W={W}");
    if plan.policy.declared_bypass {
        let mut got: Vec<[u64; W]> = general
            .1
            .values()
            .flatten()
            .flat_map(|b| b.as_chunks::<W>().0)
            .copied()
            .collect();
        let mut want = recs.to_vec();
        got.sort_unstable();
        want.sort_unstable();
        assert_eq!(got, want, "W={W} bypass output matches input");
    }
    general.0.1
}

/// Fixed-width and lifted pushes of widths `2..=8` match the
/// runtime-width push exactly for duplicate-heavy and unique streams in table mode (with
/// its adaptive bypass transition) and in declared bypass over a pool small
/// enough to exhaust repeatedly across partition and block boundaries.
///
/// # Panics
///
/// Panics if any push path disagrees or the bypass pool does not exhaust more
/// than once.
#[test]
fn push_fixed_matches_push_for_widths_2_through_8() {
    fn check<const W: usize>() {
        let table = T1Plan {
            pinned_partition_bits: Some(3),
            groups: 512,
            ..T1Plan::default()
        };
        for unique in [false, true] {
            let recs = fixed_width_recs::<W>(20_000, unique);
            assert_fixed_matches_push(table, (256 << 10) / 8, &recs);
            let flushes = assert_fixed_matches_push(bypass_plan_8_parts(), (64 << 10) / 8, &recs);
            assert!(flushes > 1, "W={W} unique={unique} exhausts the pool");
        }
    }
    check::<2>();
    check::<3>();
    check::<4>();
    check::<5>();
    check::<6>();
    check::<7>();
    check::<8>();
}

/// A fixed-width push of the wrong width is refused exactly as the
/// runtime-width push refuses it, leaving nothing written; a lifted push of a
/// non-matching or [`UNLIFTED`] width takes the runtime-width path.
#[test]
fn push_fixed_wrong_width_falls_back_to_push() {
    use crate::engine::t1_batch::UNLIFTED;

    let desc = RecordDesc::try_new(3, 1, &[], None, false).expect("grouped");
    let mut storage = vec![0_u64; (64 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
    let mut sink = VecSink::new(4);
    let mut w = t1.writer(None);
    let (fixed, general) = (
        w.push_fixed([1, 2, 1], &mut sink),
        w.push(&[1, 2, 1], &mut sink),
    );
    drop(w);
    assert!(matches!(fixed, Err(DataFusionError::Plan(_))), "{fixed:?}");
    assert_eq!(format!("{fixed:?}"), format!("{general:?}"));
    assert_eq!((t1.buffered, t1.next_block), (0, 0));
    let mut w = t1.writer(None);
    w.push_lifted::<3>(&[1, 2, 3, 1], &mut sink)
        .expect("lifted mismatch");
    w.push_lifted::<UNLIFTED>(&[4, 5, 6, 1], &mut sink)
        .expect("unlifted");
    drop(w);
    assert_eq!(t1.buffered, 2);
    t1.flush_and_drain(&mut sink).expect("finish");
    let mut got = sink
        .parts
        .values()
        .flatten()
        .flatten()
        .copied()
        .collect::<Vec<_>>();
    got.sort_unstable();
    assert_eq!(got, [1, 1, 1, 2, 3, 4, 5, 6]);
}

/// Borrowed input window of contiguous `u64` records with optional selection,
/// run-collapse evidence, and constant-key proof.
#[derive(Clone, Copy, Debug)]
struct RecordWindow<'a> {
    /// Row-major record buffer (`rows * desc.words()` words).
    records: &'a [u64],
    /// Optional row indices selecting a subset of rows from `records`.
    selection: Option<&'a [u32]>,
    /// Optional runs word (`Some(0)` = straight path, `None` or `Some(>0)` = run carry).
    runs: Option<u64>,
    /// Exact zone/segment proof that all selected rows in this window share one key.
    const_key: bool,
}

impl T1<'_> {
    /// Consumes a window of records using run carry (`runs` absent or `> 0`),
    /// constant-key proof (`const_key`), or the straight per-row path (`runs == Some(0)`).
    ///
    /// Reuses admitted `carry_words` inside `storage` with zero heap
    /// allocation. Every open run is closed into the table at window end.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if row dimensions are invalid, run carry
    /// scratch was disabled, float merging overflows, or flushing fails.
    fn push_window(
        &mut self,
        window: RecordWindow<'_>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let rw = self.desc.words();
        if !window.records.len().is_multiple_of(rw) {
            return Err(DataFusionError::Plan(format!(
                "window record slice {} is not a multiple of record words {rw}",
                window.records.len()
            )));
        }
        let total_rows = window.records.len() / rw;
        if window.runs == Some(0) {
            return self.push_window_straight(&window, total_rows, rw, sink);
        }
        if self.carry_words.len() != rw {
            return Err(DataFusionError::Plan(
                "T1 opened without run-carry scratch cannot execute push_window".to_owned(),
            ));
        }

        let kw = self.desc.key_words;
        let mut open = false;
        let mut carried_hash: Option<KeyHash> = None;

        let count = window.selection.map_or(total_rows, <[u32]>::len);
        for pos in 0..count {
            let row_idx = window.selection.map_or(pos, |s| s[pos] as usize);
            if row_idx >= total_rows {
                return Err(DataFusionError::Plan(format!(
                    "window selection index {row_idx} out of range ({total_rows})"
                )));
            }
            let row = &window.records[row_idx * rw..(row_idx + 1) * rw];
            if !open {
                self.carry_words.copy_from_slice(row);
                open = true;
                if kw > 1 {
                    carried_hash = Some(KeyHash::of(&row[..kw]));
                }
                continue;
            }
            let same = if window.const_key {
                true
            } else {
                self.run_key_comparisons += 1;
                self.carry_words[..kw] == row[..kw]
            };
            if same {
                fold_record(self.desc, self.carry_words, row)?;
            } else {
                self.close_carried_run(carried_hash, sink)?;
                self.carry_words.copy_from_slice(row);
                if kw > 1 {
                    carried_hash = Some(KeyHash::of(&row[..kw]));
                }
            }
        }
        if open {
            self.close_carried_run(carried_hash, sink)?;
        }
        Ok(())
    }

    /// Straight path for windows whose `runs` word is `0`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if a selection index is out of bounds or
    /// pushing a row fails.
    fn push_window_straight(
        &mut self,
        window: &RecordWindow<'_>,
        total_rows: usize,
        rw: usize,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let count = window.selection.map_or(total_rows, <[u32]>::len);
        for pos in 0..count {
            let row_idx = window.selection.map_or(pos, |s| s[pos] as usize);
            if row_idx >= total_rows {
                return Err(DataFusionError::Plan(format!(
                    "window selection index {row_idx} out of range ({total_rows})"
                )));
            }
            let row = &window.records[row_idx * rw..(row_idx + 1) * rw];
            self.straight_pushes += 1;
            self.push(row, sink)?;
        }
        Ok(())
    }

    /// Flushes `self.carry_words` into the table without allocating or copying
    /// out to an intermediate buffer.
    ///
    /// # Errors
    ///
    /// Propagates any error from [`Self::push_with_hashes`].
    fn close_carried_run(
        &mut self,
        carried_hash: Option<KeyHash>,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        self.run_closes += 1;
        let kw = self.desc.key_words;
        let rw = self.desc.words();
        let full_hash = carried_hash.unwrap_or_else(|| KeyHash::of(&self.carry_words[..kw]));
        let route_hash = if self.desc.route_words >= kw {
            full_hash
        } else {
            KeyHash::of(&self.carry_words[..self.desc.route_words])
        };
        let part = route_hash.partition(u32::from(self.geo.pbits));
        if self.is_bypass() {
            return self.append_carry_with_flush(rw, part, sink);
        }
        // Carry lives inside caller storage disjoint from table/pool/meta; copy
        // into table slot or pool using field-disjoint access without allocating.
        let cap = self.geo.cap;
        let cap_bits = cap.trailing_zeros();
        let mask = cap - 1;
        let home = full_hash.home(cap_bits, 0);
        let next = (home + 1) & mask;
        let sentinel = self.desc.sentinel();
        for slot in [home, next] {
            let off = slot * rw;
            if self.table_words[off + sentinel] == 0 {
                self.table_words[off..off + rw].copy_from_slice(self.carry_words);
                self.set_part_of_slot(slot, part);
                self.note_open(slot);
                self.len += 1;
                self.inserts += 1;
                return Ok(());
            }
            if self.table_words[off..off + kw] == self.carry_words[..kw] {
                return fold_record(
                    self.desc,
                    &mut self.table_words[off..off + rw],
                    self.carry_words,
                );
            }
        }
        if self.is_est() && self.evictions >= EST_CONFIRM_EVICTIONS && 2 * self.len >= cap {
            self.drain_all(sink, None)?;
            self.geo.flags = (self.geo.flags & !T1_FLAG_EST) | T1_FLAG_BYPASS;
            return self.append_carry_with_flush(rw, part, sink);
        }
        let home_off = home * rw;
        let home_part = self.part_of_slot(home);
        self.evict_slot(home_off, home_part, sink, None)?;
        let can_observe =
            self.desc.bytes() <= OBSERVE_MAX_RECORD_BYTES && !self.is_est() && !self.hosted;
        self.inserts += 1;
        if can_observe && self.observe_window() {
            self.drain_all(sink, None)?;
            self.geo.flags |= T1_FLAG_BYPASS;
            return self.append_carry_with_flush(rw, part, sink);
        }
        self.table_words[home_off..home_off + rw].copy_from_slice(self.carry_words);
        self.set_part_of_slot(home, part);
        self.len += 1;
        Ok(())
    }

    /// Appends `self.carry_words` into `part`'s block chain, flushing on pool full.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `sink` fails or the pool cannot accept
    /// the record after flushing.
    fn append_carry_with_flush(
        &mut self,
        rw: usize,
        part: u32,
        sink: &mut impl BlockSink,
    ) -> DataFusionResult<()> {
        let carry = std::mem::take(&mut self.carry_words);
        let res = self.append_with_flush(part, &carry[..rw], sink, None);
        self.carry_words = carry;
        res
    }

    /// Returns `(run_key_comparisons, run_closes, straight_pushes)` diagnostic counters.
    #[must_use]
    const fn run_counters(&self) -> (u64, u64, u64) {
        (
            self.run_key_comparisons,
            self.run_closes,
            self.straight_pushes,
        )
    }
}

/// A 64-byte record: seven key words plus a count.
///
/// # Panics
///
/// Panics if the fixed seven-key-word descriptor is rejected.
fn wide64_desc() -> RecordDesc {
    RecordDesc::try_new(7, 7, &[SlotKind::Count], Some(0), false).expect("64B")
}

/// Phase storage stays row-derived and capped instead of growing with
/// fanout: 100M 64-byte rows over 16 workers plan 32 MiB at 11 bits under a
/// 1 GiB grant (cut by grant share, not the 32 MiB storage cap), a 16 MiB
/// grant caps storage at its 8 MiB share, and small inputs keep row-sized
/// storage even under an unlimited grant.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn plan_phase_storage_is_row_derived_and_grant_capped() {
    let (desc, facts) = (wide64_desc(), MachineFacts::reference());
    assert_eq!(desc.bytes(), 64);
    let wide =
        T1Plan::plan_phase(&desc, 100_000_000, 25_000_000, 16, 1 << 30, facts).expect("wide");
    assert_eq!(
        (wide.common_pbits, wide.worker_storage_bytes),
        (11, 32 << 20)
    );
    let mut storage = vec![0_u64; wide.worker_storage_bytes / 8];
    let geo = T1::try_open(&mut storage, &desc, wide.t1_plan)
        .expect("open")
        .geometry();
    assert_eq!(geo.parts, 1 << 11);
    assert!(geo.block_recs >= T1_MIN_BLOCK_RECS, "{geo:?}");

    let tight =
        T1Plan::plan_phase(&desc, 100_000_000, 25_000_000, 16, 1 << 24, facts).expect("tight");
    assert_eq!(tight.worker_storage_bytes, 8 << 20);

    let small = T1Plan::plan_phase(&desc, 10_000, 2_500, 16, 1 << 30, facts).expect("small");
    assert_eq!(small.common_pbits, PARTITION_WIDE_MIN_BITS);
    assert!(small.worker_storage_bytes < 1 << 20, "{small:?}");

    let narrow = RecordDesc::try_new(4, 4, &[SlotKind::Count], Some(0), false).expect("40B");
    let fits = T1Plan::plan_phase(&narrow, 8_192, 2_048, 4, usize::MAX, facts).expect("fits");
    assert_eq!(fits.common_pbits, PARTITION_DEFAULT_BITS);
    assert!(fits.worker_storage_bytes < 1 << 20, "{fits:?}");
}

/// A non-page-aligned 66 KiB per-worker grant plans 32 KiB of storage (its
/// 33 KiB half aligned down to whole pages) with multi-record blocks at the
/// common bits, and eight simultaneous leases charge the same bytes from a
/// cold depot and from one holding an oversized warm buffer, all within
/// `8 x 33 KiB`.
///
/// # Panics
///
/// Panics if planning or a lease fails, or an assertion does not hold.
#[test]
fn plan_phase_page_aligns_half_grant_for_warm_and_cold_leases() {
    use crate::resources::memory::{PooledInitializedU64, RegionDepot};
    let region = Arc::new(RegionDepot::with_max_bytes(4 << 20));
    let (desc, facts) = (wide64_desc(), MachineFacts::reference());
    let (grant, workers) = (66 << 10, 8_usize);
    let phase = T1Plan::plan_phase(&desc, 100_000_000, 25_000_000, 16, grant, facts).expect("plan");
    assert_eq!(phase.worker_storage_bytes, 32 << 10);
    let geo =
        compute_t1_geometry(phase.worker_storage_bytes, &desc, &phase.t1_plan).expect("geometry");
    assert!(geo.block_recs >= T1_MIN_BLOCK_RECS, "{geo:?}");
    let words = phase.worker_storage_bytes / 8;
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(workers * grant));
    let open_all = || {
        let leases: Vec<_> = (0..workers)
            .map(|w| {
                PooledInitializedU64::try_take(
                    Arc::clone(&region),
                    words,
                    format!("t1[{w}]"),
                    &pool,
                )
            })
            .collect::<DataFusionResult<_>>()
            .expect("every planned lease is admitted");
        let reserved = pool.reserved();
        drop(leases);
        reserved
    };
    let cold = open_all();
    region.put_initialized_u64_vec(vec![7_u64; 2 * words + 512]);
    let warm = open_all();
    assert_eq!(warm, cold, "oversized warm buffer changes no admission");
    assert!(cold <= workers * (33 << 10), "{cold}");
    assert_eq!(pool.reserved(), 0);
}

/// A small worker opening keeps the most partition bits whose chain blocks
/// still hold [`T1_MIN_BLOCK_RECS`] records: each halving of a 512 KiB
/// opening drops one bit, one more bit would leave one-record blocks, a
/// 1.5 MiB opening holds 10 bits, and a 4 MiB opening keeps all 11 planned
/// bits.
///
/// # Panics
///
/// Panics if planning fails or an assertion does not hold.
#[test]
fn fit_open_bytes_drops_bits_only_to_avoid_one_record_blocks() {
    let (desc, facts) = (wide64_desc(), MachineFacts::reference());
    let phase =
        T1Plan::plan_phase(&desc, 100_000_000, 25_000_000, 16, 1 << 30, facts).expect("plan");
    for (open, bits) in [
        (32 << 10, 5),
        (128 << 10, 7),
        (512 << 10, 9),
        (1536 << 10, 10),
        (4 << 20, 11),
    ] {
        let mut fitted = phase;
        fitted.fit_open_bytes(&desc, open);
        assert_eq!(fitted.common_pbits, bits, "{open}");
        let geo = compute_t1_geometry(open, &desc, &fitted.t1_plan).expect("geometry");
        assert!(geo.block_recs >= T1_MIN_BLOCK_RECS, "{open}: {geo:?}");
        if bits < phase.common_pbits {
            let mut wider = fitted.t1_plan;
            wider.pinned_partition_bits = Some(bits + 1);
            let geo = compute_t1_geometry(open, &desc, &wider).map(|g| g.block_recs);
            assert!(!matches!(geo, Ok(r) if r >= T1_MIN_BLOCK_RECS), "{open}");
        }
    }
}

/// A 512-byte record whose 32 KiB opening still gives one-record blocks at
/// [`PARTITION_MIN_BITS`] raises the fitted opening within worker storage
/// until blocks hold [`T1_MIN_BLOCK_RECS`] records, and a phase whose worker
/// storage admits no such opening refuses every admission candidate.
///
/// # Panics
///
/// Panics if planning fails or an assertion does not hold.
#[test]
fn fit_open_bytes_raises_wide_record_floor_or_refuses_admission() {
    let (desc, facts) = (
        RecordDesc::try_new(63, 63, &[SlotKind::Count], Some(0), false).expect("512B"),
        MachineFacts::reference(),
    );
    assert_eq!(desc.bytes(), 512);
    let mut phase = T1Plan::plan_phase(&desc, 100_000_000, 1, 16, 1 << 30, facts).expect("plan");
    phase.fit_open_bytes(&desc, 32 << 10);
    assert_eq!(phase.common_pbits, PARTITION_MIN_BITS);
    assert!(phase.min_open_bytes > 32 << 10, "{phase:?}");
    let open = phase.admit_open_bytes(&desc, 32 << 10).expect("admitted");
    let geo = compute_t1_geometry(open, &desc, &phase.t1_plan).expect("geometry");
    assert!(geo.block_recs >= T1_MIN_BLOCK_RECS, "{geo:?}");

    let mut tight = T1Plan::plan_phase(&desc, 100_000_000, 1, 16, 64 << 10, facts).expect("plan");
    tight.fit_open_bytes(&desc, 32 << 10);
    assert_eq!(tight.admit_open_bytes(&desc, 32 << 10), None, "{tight:?}");
}

/// A 504-byte record at [`PARTITION_MIN_BITS`] under a 64 KiB storage
/// ceiling gives one-record blocks at 32 and 64 KiB but two-record blocks
/// just below the 64-slot table step: the fitted floor is the smallest
/// multi-record opening, admission opens the largest, and a worker opened
/// there drains with every reservation released.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn fit_open_bytes_finds_multi_record_opening_below_table_step() {
    let (desc, facts) = (
        RecordDesc::try_new(62, 62, &[SlotKind::Count], Some(0), false).expect("504B"),
        MachineFacts::reference(),
    );
    assert_eq!(desc.bytes(), 504);
    let mut phase = T1Plan::plan_phase(&desc, 100_000_000, 1, 16, 128 << 10, facts).expect("plan");
    assert_eq!(phase.worker_storage_bytes, 64 << 10);
    phase.fit_open_bytes(&desc, 32 << 10);
    assert_eq!(phase.common_pbits, PARTITION_MIN_BITS);
    let recs = |bytes: usize| {
        compute_t1_geometry(bytes, &desc, &phase.t1_plan).map_or(0, |geo| geo.block_recs)
    };
    assert_eq!((recs(32 << 10), recs(60 << 10), recs(64 << 10)), (1, 2, 1));
    let fitting: Vec<usize> = ((32 << 10)..=(64 << 10))
        .step_by(8)
        .filter(|&bytes| recs(bytes) >= T1_MIN_BLOCK_RECS)
        .collect();
    assert_eq!(Some(&phase.min_open_bytes), fitting.first(), "{phase:?}");
    let open = phase.admit_open_bytes(&desc, 64 << 10).expect("admitted");
    assert_eq!(Some(&open), fitting.last());
    assert_eq!(
        phase.admit_open_bytes(&desc, 32 << 10),
        fitting.first().copied()
    );

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let mut storage = vec![0_u64; open / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, phase.t1_plan).expect("open");
    assert!(t1.geometry().block_recs >= T1_MIN_BLOCK_RECS);
    let res = TrackedReservation::new("wide504", &pool);
    let mut store = BlockStore::new(1 << phase.common_pbits, desc.words(), res).expect("store");
    let mut rec = [0_u64; 63];
    rec[62] = 1;
    for k in 0..2_000_u64 {
        rec[0] = k;
        t1.push(&rec, &mut store).expect("push");
    }
    t1.finish(&mut store).expect("finish");
    drop(store);
    assert_eq!(pool.reserved(), 0);
}

/// A 6,144-byte record at [`PARTITION_MIN_BITS`] under a 728 KiB storage
/// ceiling gives two-record blocks at 640 KiB but one-record blocks at the
/// same table capacity once the pool crosses the eight-blocks-per-partition
/// threshold: the fitted floor and the admitted opening are the smallest
/// and largest multi-record openings, and a worker opened there drains with
/// every reservation released.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn fit_open_bytes_splits_runs_at_block_halving_threshold() {
    let (desc, facts) = (
        RecordDesc::try_new(767, 767, &[SlotKind::Count], Some(0), false).expect("6144B"),
        MachineFacts::reference(),
    );
    assert_eq!(desc.bytes(), 6_144);
    let mut phase =
        T1Plan::plan_phase(&desc, 100_000_000, 1, 16, 1_456 << 10, facts).expect("plan");
    assert_eq!(phase.worker_storage_bytes, 728 << 10);
    phase.fit_open_bytes(&desc, 32 << 10);
    assert_eq!(phase.common_pbits, PARTITION_MIN_BITS);
    let recs = |bytes: usize| {
        compute_t1_geometry(bytes, &desc, &phase.t1_plan).map_or(0, |geo| geo.block_recs)
    };
    assert_eq!(
        (recs(32 << 10), recs(640 << 10), recs(728 << 10)),
        (1, 2, 1)
    );
    let fitting: Vec<usize> = ((32 << 10)..=(728 << 10))
        .step_by(8)
        .filter(|&bytes| recs(bytes) >= T1_MIN_BLOCK_RECS)
        .collect();
    assert_eq!(
        (fitting.first(), fitting.last()),
        (Some(&596_392), Some(&727_456))
    );
    assert_eq!(phase.min_open_bytes, 596_392, "{phase:?}");
    let open = phase.admit_open_bytes(&desc, 728 << 10).expect("admitted");
    assert_eq!(open, 727_456);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let mut storage = vec![0_u64; open / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, phase.t1_plan).expect("open");
    assert!(t1.geometry().block_recs >= T1_MIN_BLOCK_RECS);
    let res = TrackedReservation::new("wide6144", &pool);
    let mut store = BlockStore::new(1 << phase.common_pbits, desc.words(), res).expect("store");
    let mut rec = vec![0_u64; desc.words()];
    rec[767] = 1;
    for k in 0..2_000_u64 {
        rec[0] = k;
        t1.push(&rec, &mut store).expect("push");
    }
    t1.finish(&mut store).expect("finish");
    drop(store);
    assert_eq!(pool.reserved(), 0);
}

/// Workers opened at a small fitted size from one phase plan route every key
/// to the partition its route hash names, and their drains reach per-worker
/// block stores exactly once with every reservation released.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn fitted_phase_workers_route_identically_and_drain_exactly_once() {
    let desc = wide64_desc();
    let facts = MachineFacts::reference();
    let mut phase =
        T1Plan::plan_phase(&desc, 6_000_000, 1_500_000, 4, 1 << 28, facts).expect("plan");
    phase.fit_open_bytes(&desc, 128 << 10);
    assert_eq!(phase.common_pbits, 7);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let parts = 1_usize << phase.common_pbits;
    let mut stores = Vec::new();
    for worker in 0..2_u64 {
        let mut storage = vec![0_u64; (128 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, phase.t1_plan).expect("open");
        assert_eq!(t1.geometry().pbits, phase.common_pbits);
        let res = TrackedReservation::new("lifted", &pool);
        let mut store = BlockStore::new(parts, 8, res).expect("store");
        for k in 0..20_000_u64 {
            let rec = [k + worker * 10_000, 3, 5, 7, 11, 13, 17, 1];
            t1.push(&rec, &mut store).expect("push");
        }
        t1.finish(&mut store).expect("finish");
        stores.push(store);
    }
    let mut counts = BTreeMap::new();
    for store in &stores {
        for p in 0..u32::try_from(parts).expect("u32") {
            let mut visit = |words: &[u64]| {
                for rec in words.as_chunks::<8>().0 {
                    let routed = KeyHash::of(&rec[..7]).partition(u32::from(phase.common_pbits));
                    assert_eq!(routed, p, "key {} routed off its partition", rec[0]);
                    *counts.entry(rec[0]).or_insert(0_u64) += rec[7];
                }
                Ok(ControlFlow::Continue(()))
            };
            store.visit_partition(p, &mut visit).expect("visit");
        }
    }
    let expected: BTreeMap<u64, u64> = (0..30_000_u64)
        .map(|k| (k, if (10_000..20_000).contains(&k) { 2 } else { 1 }))
        .collect();
    assert_eq!(counts, expected);
    drop(stores);
    assert_eq!(pool.reserved(), 0);
}

/// Every record width, fixed (`2..=8` words) and runtime (`9`, `10`), crosses
/// partial blocks and pool exhaustion over dirty bypass storage and reaches a
/// block store exactly once, releasing every reservation.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn every_record_width_flushes_exactly_once_into_block_store() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    for words in 2..=10_usize {
        let desc =
            RecordDesc::try_new(words - 1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
        assert_eq!(desc.words(), words);
        let mut storage = vec![u64::MAX; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
        let geo = t1.geometry();
        let n = (2 * geo.nblocks * geo.block_recs + geo.block_recs / 2 + 1) as u64;
        let res = TrackedReservation::new("widths", &pool);
        let mut store = BlockStore::new(geo.parts, words, res).expect("store");
        let mut rec = vec![1_u64; words];
        for i in 0..n {
            rec[..words - 1].fill(i);
            t1.push(&rec, &mut store).expect("push");
        }
        assert!(t1.flushes() >= 2, "{words}-word pool never exhausted");
        t1.finish(&mut store).expect("finish");
        let mut seen = Vec::new();
        for p in 0..u32::try_from(geo.parts).expect("u32") {
            let mut visit = |w: &[u64]| {
                seen.extend(w.chunks_exact(words).map(|r| (r[0], r[words - 1])));
                Ok(ControlFlow::Continue(()))
            };
            store.visit_partition(p, &mut visit).expect("visit");
        }
        seen.sort_unstable();
        assert_eq!(seen, (0..n).map(|i| (i, 1)).collect::<Vec<_>>(), "{words}");
        drop(store);
        assert_eq!(pool.reserved(), 0, "{words}-word store leaked");
    }
}

/// Both bypass writers poll cancellation at a block rollover before taking
/// a spare block: once partition 0's open block is full, a cancelled record
/// is refused while spare blocks remain, taking no block and flushing
/// nothing, and its retry without a token lands it exactly once.
///
/// # Panics
///
/// Panics if the cancelled append succeeds, takes a block, buffers or
/// flushes, or the retry does not land every record exactly once.
///
/// # Errors
///
/// Propagates a setup, append, or finish failure.
#[test]
fn bypass_writers_cancel_before_spare_block_rollover() -> DataFusionResult<()> {
    let desc = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)?;
    for fixed in [false, true] {
        let mut storage = vec![0_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts())?;
        let geo = t1.geometry();
        let mut recs: Vec<[u64; 4]> = (0_u64..)
            .map(|i| [i.wrapping_mul(0x9e37_79b9_7f4a_7c15), i ^ 0x55, 1, i])
            .filter(|r| KeyHash::of(&[r[0], r[1]]).partition(u32::from(geo.pbits)) == 0)
            .take(geo.block_recs + 1)
            .collect();
        let mut sink = VecSink::new(4);
        let live = CancellationToken::new();
        let reg = T1CancelRegistration::new(live.clone());
        let rollover = recs[geo.block_recs];
        let refused = {
            let mut w = t1.writer(Some(reg.flag()));
            for &rec in &recs[..geo.block_recs] {
                push_4(&mut w, rec, fixed, &mut sink)?;
            }
            live.cancel();
            push_4(&mut w, rollover, fixed, &mut sink)
        };
        assert!(
            matches!(refused, Err(DataFusionError::Execution(_)))
                && (t1.next_block as usize) < geo.nblocks,
            "fixed={fixed}"
        );
        let (taken, buffered) = (t1.next_block, t1.buffered);
        assert_eq!(
            (taken, buffered, t1.flushes()),
            (1, geo.block_recs as u64, 0)
        );
        push_4(&mut t1.writer(None), rollover, fixed, &mut sink)?;
        assert_eq!(t1.next_block, taken + 1, "fixed={fixed}");
        t1.finish(&mut sink)?;
        let mut emitted: Vec<[u64; 4]> = sink
            .parts
            .values()
            .flatten()
            .flat_map(|b| b.as_chunks::<4>().0)
            .copied()
            .collect();
        emitted.sort_unstable();
        recs.sort_unstable();
        assert_eq!(emitted, recs, "fixed={fixed}");
    }
    Ok(())
}

/// Phase fanout follows group cardinality capped at rows on a host with a
/// 128 KiB partition slice and 32 workers: 100M rows of 25M high-cardinality
/// 56-byte groups keep the 11-bit ceiling, a 65,536-group key domain over
/// 15M rows plans only the wide-worker floor instead of 11 bits, unknown
/// groups fall back to rows, and groups beyond the rows never widen fanout.
///
/// # Errors
///
/// Propagates a planning or descriptor failure.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn plan_phase_partitions_by_groups_capped_at_rows() -> DataFusionResult<()> {
    let facts = MachineFacts::with_l2(Some(512 << 10));
    assert_eq!(facts.partition_slice_bytes, 128 << 10);
    let bits = |desc: &RecordDesc, rows: u64, groups: u64| {
        T1Plan::plan_phase(desc, rows, groups, 32, 1 << 30, facts).map(|p| p.common_pbits)
    };
    let wide = RecordDesc::try_new(6, 6, &[SlotKind::Count], Some(0), false)?;
    assert_eq!(bits(&wide, 100_000_000, 25_000_000)?, PARTITION_MAX_BITS);

    let narrow = count_desc();
    assert_eq!(bits(&narrow, 15_000_000, 15_000_000)?, PARTITION_MAX_BITS);
    assert_eq!(bits(&narrow, 15_000_000, 0)?, PARTITION_MAX_BITS);
    assert_eq!(bits(&narrow, 15_000_000, 65_536)?, PARTITION_WIDE_MIN_BITS);
    assert_eq!(
        bits(&narrow, 1_000_000, 1 << 40)?,
        bits(&narrow, 1_000_000, 1_000_000)?
    );
    let unknown = T1Plan::plan_phase(&narrow, 0, 65_536, 32, 1 << 30, facts)?;
    assert_eq!(unknown.t1_plan.partition_bits, None);
    Ok(())
}

/// A suspended `T1` holding evicted chain records and live table slots is
/// read exactly in place: per partition, [`T1View::chain_records`] counts
/// only the chain, the view visits every chain record plus each live slot
/// once (totals equal `buffered + len`, no relisted slot), after the
/// table drains into its chains both counts agree, and a cancelled chain
/// count fails.
///
/// # Errors
///
/// Propagates an opening, pushing, draining, view, or unexpected
/// chain-count failure.
///
/// # Panics
///
/// Panics if an assertion does not hold.
#[test]
fn view_counts_chains_and_live_slots_once_in_place() -> DataFusionResult<()> {
    let desc = count_desc();
    let mut storage = vec![0_u64; (256 << 10) / 8];
    let plan = T1Plan {
        partition_bits: Some(4),
        groups: 1,
        table_request_override: Some(1_024 * desc.bytes()),
        ..T1Plan::default()
    };
    let mut t1 = T1::try_open(&mut storage, &desc, plan)?;
    let mut sink = VecSink::new(2);
    for i in 0..9_000_u64 {
        let k = (i / 3).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        t1.push(&[k, 1], &mut sink)?;
    }
    let cancel = CancellationToken::new();
    let (parts, mut poll) = (0..16_u32, CancelPoll::new(&cancel));
    let state = t1.suspend();
    assert!(state.buffered > 0 && state.len > 0, "chains and live slots");
    let view = T1View::from_state(&storage, &desc, &state)?;
    let (mut chains, mut all) = (0_usize, 0_usize);
    for p in parts.clone() {
        let total = view.partition_record_count(p, &mut poll)?;
        assert!(view.chain_records(p, &mut poll)? <= total);
        chains += view.chain_records(p, &mut poll)?;
        all += total;
    }
    assert_eq!(view.chain_records(16, &mut poll)?, 0);
    assert_eq!(chains as u64, state.buffered);
    assert_eq!(all, state.len + chains);

    let mut t1 = T1::resume(&mut storage, &desc, state)?;
    t1.drain_all(&mut sink, None)?;
    let drained = t1.suspend();
    assert_eq!(drained.len, 0);
    let view = T1View::from_state(&storage, &desc, &drained)?;
    for p in parts {
        let total = view.partition_record_count(p, &mut poll)?;
        assert_eq!(view.chain_records(p, &mut poll)?, total, "partition {p}");
    }
    cancel.cancel();
    assert!(
        view.chain_records(0, &mut poll).is_err(),
        "link walk polls cancel"
    );
    Ok(())
}

/// Fixed-width bypass pushes of widths `3..=8` and `10` match the
/// runtime-width push for every route width `0..W`, including routes past
/// eight words, deliver each record to exactly the partition its route
/// prefix hashes to, and allocate nothing between flushes.
///
/// # Panics
///
/// Panics if a width's fixed and runtime pushes diverge, misroute a record,
/// allocate, or skip the flush.
///
/// # Errors
///
/// Propagates a setup, push, or flush failure.
#[test]
fn push_fixed_routes_every_route_width_exactly() -> DataFusionResult<()> {
    /// Checks every route width `0..W` of `W`-word records: fixed and
    /// runtime-width bypass pushes deliver identical partition blocks, each
    /// record in its route prefix's partition, with no allocation across 64
    /// steady pushes.
    ///
    /// # Panics
    ///
    /// Panics if any routing, allocation, flush, or parity assertion fails.
    ///
    /// # Errors
    ///
    /// Propagates a setup, push, or flush failure.
    fn check<const W: usize>() -> DataFusionResult<()> {
        let recs = fixed_width_recs::<W>(3_000, true);
        for route in 0..W {
            let desc = RecordDesc::try_new(W - 1, route, &[], None, false)?;
            let run = |fixed: bool| -> DataFusionResult<_> {
                let mut storage = vec![0_u64; (64 << 10) / 8];
                let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts())?;
                let pbits = u32::from(t1.geometry().pbits);
                let mut sink = VecSink::new(W);
                let mut w = t1.writer(None);
                let mut push = |rec: &[u64; W], sink: &mut VecSink| {
                    if fixed {
                        w.push_fixed(*rec, sink)
                    } else {
                        w.push(rec, sink)
                    }
                };
                let (pushed, allocs) = count_thread_allocations(|| {
                    recs[..64].iter().try_for_each(|rec| push(rec, &mut sink))
                });
                pushed?;
                assert_eq!(allocs, 0, "W={W} route={route} fixed={fixed}");
                for rec in &recs[64..] {
                    push(rec, &mut sink)?;
                }
                drop(w);
                assert!(t1.flushes() > 0, "W={W} exhausts the pool");
                t1.flush_and_drain(&mut sink)?;
                let mut expected: BTreeMap<u32, Vec<[u64; W]>> = BTreeMap::new();
                for &rec in &recs {
                    expected
                        .entry(KeyHash::of(&rec[..route]).partition(pbits))
                        .or_default()
                        .push(rec);
                }
                let got: BTreeMap<u32, Vec<[u64; W]>> = sink
                    .parts
                    .iter()
                    .map(|(&p, blocks)| (p, blocks.concat().as_chunks::<W>().0.to_vec()))
                    .collect();
                assert_eq!(got, expected, "W={W} route={route} fixed={fixed}");
                assert_eq!(sink.total_records, recs.len());
                Ok(sink.parts)
            };
            assert_eq!(run(false)?, run(true)?, "W={W} route={route}");
        }
        Ok(())
    }
    check::<3>()?;
    check::<4>()?;
    check::<5>()?;
    check::<6>()?;
    check::<7>()?;
    check::<8>()?;
    check::<10>()
}
