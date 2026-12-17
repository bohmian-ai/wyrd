use std::collections::BTreeMap;
use std::sync::Arc;

use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::oracle::engine::block_store::BlockStore;
use crate::oracle::engine::owner::{OwnerFold, PartitionInput};
use crate::oracle::engine::region::{GroupKeyKind, OwnerPlan, OwnerRegion, ResultForm};
use crate::oracle::engine::{FoldDesc, SlotKind};
use crate::oracle::fused::test_support::count_thread_allocations;
use crate::oracle::memory::TrackedReservation;

struct VecSink {
    parts: BTreeMap<u32, Vec<Vec<u64>>>,
    rw: usize,
    total_records: usize,
    flushed_blocks: usize,
}

impl VecSink {
    fn new(rw: usize) -> Self {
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
    let (_, nruns) = crate::oracle::engine::topk::unpack_u32_pair(words[1]);
    let mut got = BTreeMap::new();
    for r in 0..nruns as usize {
        let (off_b, cnt) = crate::oracle::engine::topk::unpack_u32_pair(
            words[crate::oracle::engine::region::RUN_DIR_OFF / 8 + r],
        );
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
    struct CancelOnFlush<'a>(&'a CancellationToken, usize);
    impl BlockSink for CancelOnFlush<'_> {
        fn flush_block(&mut self, _: u32, _: &[u64], _: usize) -> DataFusionResult<()> {
            self.1 += 1;
            if self.1 == 1 {
                self.0.cancel();
            }
            Ok(())
        }
    }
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
    let mut seen = 0_usize;
    let err_v = view.visit_partition(0, &cancel_v, &mut |_| {
        seen += 1;
        cancel_v.cancel();
        Ok(ControlFlow::Continue(()))
    });
    assert!(matches!(err_v, Err(DataFusionError::Execution(_))));
    assert!(seen <= 1);
    assert!(matches!(
        view.partition_record_count(0, &cancel_v),
        Err(DataFusionError::Execution(_))
    ));

    let cancel_f = CancellationToken::new();
    let mut t1_r = T1::resume(&mut storage, &desc, state).expect("resume");
    let mut csink = CancelOnFlush(&cancel_f, 0);
    let err_d = t1_r.flush_and_drain_with_cancel(&mut csink, &cancel_f);
    assert!(matches!(err_d, Err(DataFusionError::Execution(_))));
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
    let mut view = T1View::from_state(&storage, &desc, &state).expect("view");
    let cancel = CancellationToken::new();
    view.set_trip_after_polls(Some(3));
    let err = view.partition_record_count(0, &cancel);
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

/// Verifies [`T1::open_bypass_4w_or_general`] rejects non-bypass and non-4w shapes,
/// routes identical partitions, and flushes/retries cleanly when the pool fills.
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
    assert!(
        T1::try_open(&mut small, &desc_4w, held_plan)
            .expect("held")
            .open_bypass_4w_or_general()
            .is_err()
    );
    let bypass_plan = T1Plan {
        pinned_partition_bits: Some(3),
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    };
    assert!(
        T1::try_open(&mut small, &desc_val, bypass_plan)
            .expect("val")
            .open_bypass_4w_or_general()
            .is_err()
    );

    let mut ref_storage = vec![0_u64; (256 << 10) / 8];
    let mut t1_fast = T1::try_open(&mut small, &desc_4w, bypass_plan).expect("fast");
    let mut t1_ref = T1::try_open(&mut ref_storage, &desc_4w, bypass_plan).expect("ref");
    let (mut sink_fast, mut sink_ref) = (VecSink::new(4), VecSink::new(4));
    {
        let mut writer = t1_fast.open_bypass_4w_or_general().ok().expect("eligible");
        for i in 0..8_500_u64 {
            let (fp0, fp1, cnt, rep) = (
                i.wrapping_mul(0x9e37_79b9_7f4a_7c15),
                i ^ 0x5555,
                i + 1,
                i | (1 << 32),
            );
            writer
                .append([fp0, fp1, cnt, rep], &mut sink_fast)
                .expect("fast append");
            t1_ref
                .push(&[fp0, fp1, cnt, rep], &mut sink_ref)
                .expect("ref push");
        }
    }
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

fn mid_drain_4w_plans() -> (RecordDesc, T1Plan, T1Plan) {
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

/// Verifies general-mode 4-word `T1` transitions mid-drain into `T1Bypass4Writer`,
/// preserving all records identically and settling pool reservations to zero.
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
    assert!(!t1_fast.is_bypass() && !t1_fast.is_bypass_4w_eligible());
    let (mut sink_fast, mut sink_ref) = (VecSink::new(4), VecSink::new(4));
    let mut target = Some(t1_fast.open_bypass_4w_or_general());
    let mut transition_at = None;
    for i in 0..10_000_u64 {
        let (fp0, fp1) = (i.wrapping_mul(0x9e37_79b9_7f4a_7c15), i ^ 0x5555_aaaa);
        let (cnt, rep) = ((i % 7) + 1, i | (1 << 32));
        assert_eq!(
            crate::oracle::engine::t1_batch::hash_fp2(fp0, fp1),
            KeyHash::of(&[fp0, fp1])
        );
        match target.as_mut() {
            Some(Ok(w)) => w.append([fp0, fp1, cnt, rep], &mut sink_fast).expect("ap"),
            Some(Err(t1)) => {
                t1.push(&[fp0, fp1, cnt, rep], &mut sink_fast)
                    .expect("g push");
                if t1.is_bypass_4w_eligible()
                    && let Some(Err(t1_owned)) = target.take()
                {
                    transition_at = Some(i);
                    target = Some(t1_owned.open_bypass_4w_or_general());
                }
            }
            None => panic!("missing target"),
        }
        t1_ref
            .push(&[fp0, fp1, cnt, rep], &mut sink_ref)
            .expect("ref push");
    }
    drop(target);
    assert!(matches!(transition_at, Some(idx) if idx > 0 && idx < 9_500) && !t1_ref.is_bypass());
    t1_fast.finish(&mut sink_fast).expect("finish fast");
    t1_ref.finish(&mut sink_ref).expect("finish ref");
    assert_eq!(sink_fast.total_records, 10_000);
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
fn bypass_plan_8_parts() -> T1Plan {
    T1Plan {
        pinned_partition_bits: Some(3),
        policy: T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        },
        ..T1Plan::default()
    }
}

/// Packed-head appends of 3/4/7/8-word records cross block boundaries over
/// dirty storage whose stale chain links look valid, and flush skips empty
/// buckets while delivering full and partial buckets exactly once in order.
#[test]
fn packed_head_appends_cross_blocks_and_flush_empty_and_partial_buckets() {
    for rw in [3_usize, 4, 7, 8] {
        let desc =
            RecordDesc::try_new(rw - 1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
        let mut storage = vec![0x0000_0001_0000_0001_u64; (256 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
        let brecs = t1.geometry().block_recs;
        assert!(t1.geometry().nblocks >= 4, "rw={rw}");
        let mut expect: BTreeMap<u32, Vec<u64>> = BTreeMap::new();
        for (part, n) in [(0_u32, 2 * brecs + brecs / 2), (5, 1)] {
            for i in 0..n as u64 {
                let rec: Vec<u64> = (0..rw as u64)
                    .map(|w| (u64::from(part) << 48) | (i << 8) | w)
                    .collect();
                assert!(
                    t1.try_append_record(part, &rec),
                    "rw={rw} part={part} i={i}"
                );
                expect.entry(part).or_default().extend_from_slice(&rec);
            }
        }
        assert_eq!(t1.buffered, (2 * brecs + brecs / 2 + 1) as u64);
        let mut sink = VecSink::new(rw);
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
#[test]
fn retained_4w_writer_refusal_during_transition_settles_zero() {
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(160 << 10));
    let desc = RecordDesc::try_new(2, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
        .expect("4w");
    let mut storage = vec![0_u64; (64 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
    let depot = crate::oracle::engine::block_store::SlabDepot::new();
    let res = TrackedReservation::new("refusing_store", &pool);
    let mut store = BlockStore::with_depot(8, 4, res, Some(depot)).expect("store");
    let mut writer = t1.open_bypass_4w_or_general().ok().expect("eligible");
    let (mut accepted, mut failure) = (Vec::new(), None);
    for i in 0..40_000_u64 {
        let rec = [i.wrapping_mul(0x9e37_79b9_7f4a_7c15), i ^ 0x55, 1, i];
        if let Err(err) = writer.append(rec, &mut store) {
            failure = Some(err);
            break;
        }
        accepted.push(rec);
    }
    writer.finish();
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
    for part in [0_u32, 1] {
        let err = t1.pool_ref().try_append_with(rw, part, |dst| {
            dst.fill(0xdead);
            Err(DataFusionError::Execution("init failed".to_owned()))
        });
        assert!(err.is_err(), "part={part}");
    }
    assert_eq!(t1.buffered, brecs as u64);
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
fn sorted_store_recs_4w(store: &BlockStore) -> Vec<[u64; 4]> {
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
        .filter(|r| r[3] % 8 == 0 || super::super::t1_batch::hash_fp2(r[0], r[1]).partition(3) == 0)
        .collect();
    let mut storage = vec![0x0000_0001_0000_0001_u64; (64 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
    let depot = crate::oracle::engine::block_store::SlabDepot::new();
    let res = TrackedReservation::new("diff_store", &pool);
    let mut store = BlockStore::with_depot(8, 4, res, Some(depot)).expect("store");
    let mut hog = TrackedReservation::new("diff_hog", &pool);
    let (mut next, mut refused) = (0, None);
    let mut writer = t1.open_bypass_4w_or_general().ok().expect("eligible");
    while next < input.len() {
        if next == input.len() / 2 {
            hog.sync_exact(cap - pool.reserved()).expect("hog");
        }
        match writer.append(input[next], &mut store) {
            Ok(()) => next += 1,
            Err(err) => {
                refused = Some(err);
                break;
            }
        }
    }
    writer.finish();
    assert!(matches!(
        refused,
        Some(DataFusionError::ResourcesExhausted(_))
    ));
    assert!(t1.flushes() > 1 && next > input.len() / 2 && next < input.len());
    assert_eq!(store.total_records() as u64 + t1.buffered, next as u64);
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        t1.flush_pool_only_with_cancel(&mut store, &cancelled)
            .is_err()
    );
    assert_eq!(store.total_records() as u64 + t1.buffered, next as u64);
    hog.sync_exact(0).expect("release hog");
    let mut writer = t1.open_bypass_4w_or_general().ok().expect("eligible");
    for rec in &input[next..] {
        writer.append(*rec, &mut store).expect("retry append");
    }
    writer.finish();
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
