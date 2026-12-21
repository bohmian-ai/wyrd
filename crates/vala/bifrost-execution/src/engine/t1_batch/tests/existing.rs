//! Direct [`T1Writer`] bypass refusal/retry, direct-slot emission, and
//! parity tests across `T1`'s held-to-bypass transition.

use super::super::*;
use crate::engine::RecordDesc;
use crate::engine::t1::tests::{
    VecSink, bypass_plan_8_parts, fixed_width_recs, mid_drain_4w_plans, one_partition_recs, push_4,
};
use crate::engine::t1::{T1_HDR_BYTES, T1BypassPolicy, T1CancelRegistration, T1Plan};
use tokio_util::sync::CancellationToken;

/// Builds `n` deterministic hashed `u64` arguments for `push_args3` tests.
pub(in crate::engine) fn unique_args(n: u64) -> Vec<u64> {
    (0..n)
        .map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15))
        .collect()
}

/// Sink that cancels its token on the first delivered block and counts calls.
pub(in crate::engine) struct CancelOnFlush<'a>(
    pub(in crate::engine) &'a CancellationToken,
    pub(in crate::engine) usize,
);

impl BlockSink for CancelOnFlush<'_> {
    fn flush_block(&mut self, _: u32, _: &[u64], _: usize) -> DataFusionResult<()> {
        self.1 += 1;
        if self.1 == 1 {
            self.0.cancel();
        }
        Ok(())
    }
}

/// Sink refusing its `fail_at`-th block (`0`-based) while `armed`.
pub(in crate::engine) struct FlakySink {
    /// Sink receiving every accepted block.
    pub(in crate::engine) inner: VecSink,
    /// `0`-based index of the block refused while `armed`.
    pub(in crate::engine) fail_at: usize,
    /// Whether the refusal at `fail_at` is active.
    pub(in crate::engine) armed: bool,
}

impl BlockSink for FlakySink {
    /// Forwards the block to [`Self::inner`] unless the armed refusal
    /// matches the next block index, leaving the refused block undelivered.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] for the `fail_at`-th
    /// block while `armed`.
    fn flush_block(&mut self, part: u32, records: &[u64], count: usize) -> DataFusionResult<()> {
        if self.armed && self.inner.flushed_blocks == self.fail_at {
            return Err(DataFusionError::ResourcesExhausted("refused".to_owned()));
        }
        self.inner.flush_block(part, records, count)
    }
}

/// Sink keeping every accepted record word in delivery order and refusing
/// every block while `refuse`.
struct ToggleSink {
    /// Accepted record words, in delivery order.
    words: Vec<u64>,
    /// Whether every block is refused.
    refuse: bool,
}

impl BlockSink for ToggleSink {
    /// Appends `records` unless refusing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] while `refuse`.
    fn flush_block(&mut self, _: u32, records: &[u64], _: usize) -> DataFusionResult<()> {
        if self.refuse {
            return Err(DataFusionError::ResourcesExhausted("refused".to_owned()));
        }
        self.words.extend_from_slice(records);
        Ok(())
    }
}

/// Six- and seven-word batches over an exhausted bypass pool write each
/// record straight into its pool slot with nothing staged: a refused
/// flush and a cancelled block rollover each leave the refused record
/// unwritten with exact `T1` accounting, and retrying from it delivers
/// the input exactly once, in order.
///
/// # Panics
///
/// Panics if a `check` assertion fails.
#[test]
fn t1_batch_bypass_writes_direct_and_refused_records_retry_once() {
    /// Runs the scenario at record width `W`.
    ///
    /// # Panics
    ///
    /// Panics if setup fails, a refusal or cancellation is not reported,
    /// a record is staged, `T1` accounting drifts, or delivery differs
    /// from the input.
    fn check<const W: usize>() {
        let desc = RecordDesc::try_new(W - 1, 1, &[], None, false).expect("desc");
        let policy = T1BypassPolicy {
            declared_bypass: true,
            ..T1BypassPolicy::default()
        };
        let plan = T1Plan {
            pinned_partition_bits: Some(3),
            policy,
            ..T1Plan::default()
        };
        let mut storage = vec![0_u64; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("open");
        let geo = t1.geometry();
        let recs: Vec<[u64; W]> = (0..(geo.nblocks * geo.block_recs) as u64 + 40)
            .map(|i| {
                let mut rec = [0; W];
                (rec[0], rec[1], rec[W - 1]) = (7, i, 1);
                rec
            })
            .collect();
        let mut sink = ToggleSink {
            words: Vec::new(),
            refuse: true,
        };
        let err = {
            let mut w = t1.writer(None);
            recs.iter()
                .position(|&r| w.push_fixed(r, &mut sink).is_err())
                .expect("refusal")
        };
        assert_eq!(t1.buffered, err as u64, "W={W}");
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let cancel_reg = T1CancelRegistration::new(cancelled);
        sink.refuse = false;
        let res = t1
            .writer(Some(cancel_reg.flag()))
            .push_fixed(recs[err], &mut sink);
        assert!(matches!(res, Err(DataFusionError::Execution(_))), "{res:?}");
        assert_eq!(t1.buffered, err as u64, "W={W}");
        assert!(sink.words.is_empty());
        {
            let mut w = t1.writer(None);
            for &rec in &recs[err..] {
                w.push_fixed(rec, &mut sink).expect("healed push");
            }
        }
        t1.flush_and_drain(&mut sink).expect("drain");
        assert_eq!(t1.buffered, 0);
        assert_eq!(t1.fixed_push_calls(), recs.len(), "W={W}");
        assert_eq!(sink.words, recs.concat(), "W={W}");
    }
    check::<6>();
    check::<7>();
}

/// Pushes `recs` directly through [`T1Writer::push`] (`mode == 0`),
/// [`T1Writer::push_fixed`] (`mode == 1`), or [`T1Writer::push_lifted`]
/// (`mode == 2`) over a fresh table-mode `T1`, returning the index of the
/// record that turned `T1` to bypass, the `(is_bypass, flushes, buffered)`
/// state, `fixed_push_calls`, and delivered words.
///
/// # Panics
///
/// Panics if `T1` fails to open or a push or drain fails.
fn run_table_to_bypass(
    recs: &[[u64; 4]],
    mode: u8,
) -> (Option<usize>, (bool, u64, u64), usize, Vec<u64>) {
    let desc = RecordDesc::try_new(3, 1, &[], None, false).expect("desc");
    let plan = T1Plan {
        pinned_partition_bits: Some(3),
        groups: 512,
        ..T1Plan::default()
    };
    let mut storage = vec![0_u64; (256 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("open");
    let mut sink = ToggleSink {
        words: Vec::new(),
        refuse: false,
    };
    let mut turned = None;
    {
        let mut w = t1.writer(None);
        for (i, &rec) in recs.iter().enumerate() {
            match mode {
                0 => w.push(&rec, &mut sink),
                1 => w.push_fixed(rec, &mut sink),
                _ => w.push_lifted::<4>(&rec, &mut sink),
            }
            .expect("push");
            turned = turned.or(w.is_bypass().then_some(i));
        }
    }
    let state = (t1.is_bypass(), t1.flushes(), t1.buffered);
    let fixed_calls = t1.fixed_push_calls();
    t1.flush_and_drain(&mut sink).expect("drain");
    (turned, state, fixed_calls, sink.words)
}

/// Direct [`T1Writer`] appends (`push`, `push_fixed`, and `push_lifted`)
/// deliver identical words, bypass mode, flushes, and buffered counts
/// across table-mode `i64::MAX` count overflow and the adaptive bypass
/// transition with trailing bypass records.
///
/// # Panics
///
/// Panics if no transition or count wrap occurs, push counters drift, or
/// any direct writer path disagrees with `T1Writer::push`.
#[test]
fn direct_writer_only_parity_without_fixed_batch() {
    let max = i64::MAX.cast_unsigned();
    let hot = (0..64_u64).map(|i| [i % 4, 1, 2, max]);
    let flood = (0..20_000_u64).map(|i| {
        let k = i.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        [k, k.rotate_left(7), k.rotate_left(14), max - i % 3]
    });
    let recs: Vec<[u64; 4]> = hot.chain(flood).collect();
    let (turned, scalar, scalar_fixed, words) = run_table_to_bypass(&recs, 0);
    let turned = turned.expect("the unique flood turns T1 to bypass");
    assert!(turned + 16 < recs.len(), "records trail it");
    assert!(scalar.0, "T1 ends in bypass");
    assert_eq!(scalar_fixed, 0, "general push does not count fixed pushes");
    assert!(
        words
            .as_chunks::<4>()
            .0
            .iter()
            .any(|r| r[1..3] == [1, 2] && r[3] >> 63 == 1),
        "a hot count wraps past i64::MAX"
    );
    let (fixed_turned, fixed, fixed_calls, fixed_words) = run_table_to_bypass(&recs, 1);
    assert_eq!(fixed_turned, Some(turned));
    assert_eq!(fixed, scalar);
    assert_eq!(fixed_calls, recs.len());
    assert_eq!(fixed_words, words);
    let (lifted_turned, lifted, lifted_fixed, lifted_words) = run_table_to_bypass(&recs, 2);
    assert_eq!(lifted_turned, Some(turned));
    assert_eq!(lifted, scalar);
    assert_eq!(lifted_fixed, recs.len());
    assert_eq!(lifted_words, words);
}

/// Builds a deterministic `W`-word record with `W - 1` key words (non-routing
/// words strongly derived from `k`) and trailing count `1`.
///
/// # Panics
///
/// Panics if `W < 3` or a shift count exceeds `u32::MAX`.
#[inline]
fn make_stream_rec<const W: usize>(k: u64) -> [u64; W] {
    let mut rec = [1_u64; W];
    rec[0] = k;
    rec[1] = k.rotate_left(13) ^ 0x517c_c1b7_2722_0a95;
    for (j, word) in rec[2..W - 1].iter_mut().enumerate() {
        *word = k.rotate_left(7 * u32::try_from(j + 1).expect("j")) ^ ((j as u64) + 1);
    }
    rec
}

/// Streams `start..total` records of width `W` through real `BlockStore`
/// checkpoints, proving exact 1-to-1 delivery via a bounded bitmap
/// inverting `r[0]` with `0xf1de_83e1_9937_733d` (rejecting out-of-range,
/// duplicate, and missing indices) plus full-word and routing checks.
///
/// # Panics
///
/// Panics if any index is out of range, duplicated, missing, misrouted,
/// word-corrupted, or if memory leaks after dropping `BlockStore`.
fn stream_width_checkpoints<const W: usize>(
    t1: &mut T1<'_>,
    pool: &std::sync::Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    route_words: usize,
    start: u64,
    total: u64,
) {
    use crate::engine::block_store::BlockStore;
    use crate::engine::owner::PartitionInput as _;
    use crate::resources::memory::TrackedReservation;
    use std::ops::ControlFlow;

    const CHUNK: u64 = 1_000_000;
    const INV_PHI: u64 = 0xf1de_83e1_9937_733d;
    let geo = t1.geometry();
    let pbits = u32::from(geo.pbits);
    let mut seen = vec![0_u64; usize::try_from(CHUNK.div_ceil(64)).expect("bitmap")];
    let mut i = start;
    while i < total {
        let end = total.min(i + CHUNK);
        let span = end - i;
        let words = usize::try_from(span.div_ceil(64)).expect("words");
        seen[..words].fill(0);
        let res = TrackedReservation::new("stream", pool);
        let mut store = BlockStore::new(geo.parts, W, res).expect("store");
        {
            let mut w = t1.writer(None);
            for idx in i..end {
                let k = idx.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                w.push_fixed(make_stream_rec::<W>(k), &mut store)
                    .expect("stream push");
            }
        }
        t1.flush_and_drain(&mut store).expect("checkpoint drain");
        for p in 0..u32::try_from(geo.parts).expect("parts") {
            let mut visit = |slice: &[u64]| {
                for r in slice.as_chunks::<W>().0 {
                    assert_eq!(KeyHash::of(&r[..route_words]).partition(pbits), p);
                    assert_eq!(*r, make_stream_rec::<W>(r[0]), "W={W} word corruption");
                    assert_eq!(r[W - 1], 1, "W={W} count word");
                    let idx = r[0].wrapping_mul(INV_PHI);
                    assert!(idx >= i && idx < end, "W={W} out-of-range idx={idx}");
                    let rel = usize::try_from(idx - i).expect("rel");
                    let bit = 1_u64 << (rel % 64);
                    assert_eq!(seen[rel / 64] & bit, 0, "W={W} duplicate idx={idx}");
                    seen[rel / 64] |= bit;
                }
                Ok(ControlFlow::Continue(()))
            };
            store.visit_partition(p, &mut visit).expect("visit");
        }
        let full_words = usize::try_from(span / 64).expect("full");
        assert!(
            seen[..full_words].iter().all(|&w| w == u64::MAX),
            "W={W} missing index in {i}..{end}"
        );
        let rem = span % 64;
        if rem > 0 {
            assert_eq!(
                seen[full_words],
                (1_u64 << rem) - 1,
                "W={W} missing tail index in {i}..{end}"
            );
        }
        drop(store);
        assert_eq!(pool.reserved(), 0, "W={W} checkpoint leaked");
        i = end;
    }
}

/// Drives one width `W` through an exact-record `BlockStore` parity phase
/// (with duplicate hot keys, held-to-bypass transition, zero-alloc bypass
/// check, and metadata-word check) followed by `total` records streamed in
/// bounded `BlockStore` checkpoints verifying every word of every record.
///
/// # Panics
///
/// Panics if any routing, record-word, allocation, metadata, or leak check fails.
fn run_stream_width<const W: usize>(total: u64, route_words: usize) {
    use crate::engine::SlotKind;
    use crate::engine::block_store::BlockStore;
    use crate::engine::owner::PartitionInput as _;
    use crate::fused::test_support::count_thread_allocations;
    use crate::resources::memory::TrackedReservation;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use std::collections::BTreeMap;
    use std::ops::ControlFlow;
    use std::sync::Arc;

    let desc =
        RecordDesc::try_new(W - 1, route_words, &[SlotKind::Count], Some(0), false).expect("desc");
    let plan = T1Plan {
        pinned_partition_bits: Some(3),
        groups: 256,
        ..T1Plan::default()
    };
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 << 20));
    let mut storage = vec![0_u64; (64 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("open");
    let geo = t1.geometry();
    // Exactly one u64 packed head word per partition (zero extra metadata words).
    assert_eq!(
        geo.table_off,
        (T1_HDR_BYTES + 12 * geo.parts + 4 * geo.reserved_blocks + 7) & !7
    );
    let pbits = u32::from(geo.pbits);

    let mut model: BTreeMap<[u64; W], u64> = BTreeMap::new();
    let res = TrackedReservation::new("parity", &pool);
    let mut store = BlockStore::new(geo.parts, W, res).expect("store");
    {
        let mut w = t1.writer(None);
        for i in 0..16_384_u64 {
            let k = if i < 4_096 {
                i % 32
            } else {
                i.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            };
            let rec = make_stream_rec::<W>(k);
            let mut key = rec;
            key[W - 1] = 0;
            *model.entry(key).or_insert(0) += 1;
            w.push_fixed(rec, &mut store).expect("phase A push");
        }
    }
    assert!(t1.is_bypass(), "W={W} transitions to bypass");
    assert!(t1.flushes() > 0, "W={W} exhausts pool");
    t1.flush_and_drain(&mut store).expect("drain phase A");
    let mut got: BTreeMap<[u64; W], u64> = BTreeMap::new();
    for p in 0..u32::try_from(geo.parts).expect("parts") {
        let mut visit = |slice: &[u64]| {
            for r in slice.as_chunks::<W>().0 {
                assert_eq!(KeyHash::of(&r[..route_words]).partition(pbits), p);
                let mut key = *r;
                key[W - 1] = 0;
                *got.entry(key).or_insert(0) += r[W - 1];
            }
            Ok(ControlFlow::Continue(()))
        };
        store.visit_partition(p, &mut visit).expect("visit");
    }
    assert_eq!(got, model, "W={W} exact full-record parity");
    drop(store);
    assert_eq!(pool.reserved(), 0, "W={W} phase A leaked");

    let res = TrackedReservation::new("alloc", &pool);
    let mut store = BlockStore::new(geo.parts, W, res).expect("store");
    let (pushed, allocs) = count_thread_allocations(|| {
        let mut w = t1.writer(None);
        for i in 0..64_u64 {
            w.push_fixed(make_stream_rec::<W>(i.wrapping_add(1 << 40)), &mut store)?;
        }
        Ok::<(), DataFusionError>(())
    });
    pushed.expect("alloc push");
    assert_eq!(allocs, 0, "W={W} steady bypass must not allocate");
    t1.flush_and_drain(&mut store).expect("drain phase B");
    drop(store);
    assert_eq!(pool.reserved(), 0, "W={W} phase B leaked");

    stream_width_checkpoints::<W>(&mut t1, &pool, route_words, 16_384, total);
}

/// Verifies exact full/partial block decoding, failed-init non-publication,
/// and oversized pool-offset rejection on the packed write head.
///
/// # Panics
///
/// Panics if any head-decode, visit, flush, or error assertion fails.
fn verify_block_boundaries_and_failed_init() {
    use crate::engine::t1::T1View;
    use crate::engine::t1::tests::bypass_plan_8_parts;
    use std::ops::ControlFlow;

    let desc = RecordDesc::try_new(2, 1, &[], None, false).expect("desc");
    let plan = bypass_plan_8_parts();
    let mut storage = vec![0_u64; (64 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("open");
    let brecs = t1.geometry().block_recs;
    let part = KeyHash::of(&[7]).partition(3);
    let cancel = CancellationToken::new();
    for want_recs in [1, brecs - 1, brecs, brecs + 1, 2 * brecs] {
        let mut st = vec![0_u64; (64 << 10) / 8];
        let mut t = T1::try_open(&mut st, &desc, plan).expect("open");
        let mut sink = ToggleSink {
            words: Vec::new(),
            refuse: false,
        };
        {
            let mut w = t.writer(None);
            for i in 0..want_recs as u64 {
                w.push_fixed([7, i, 1], &mut sink).expect("push");
            }
        }
        let head = t.meta_words[T1_HDR_BYTES / 8 + part as usize];
        let want_block = u32::try_from((want_recs - 1) / brecs).expect("block");
        let want_used = (want_recs - 1) % brecs + 1;
        assert_eq!(
            T1::decode_head(head, t.geometry().block_words, 3),
            (want_block, want_used),
            "decode_head want_recs={want_recs}"
        );
        let state = t.suspend();
        let view = T1View::from_state(&st, &desc, &state).expect("view");
        let mut poll = crate::engine::topk::CancelPoll::new(&cancel);
        assert_eq!(
            view.chain_records(part, &mut poll).expect("chain"),
            want_recs,
            "want_recs={want_recs}"
        );
        let mut seen = Vec::new();
        let _ = view
            .visit_chain(part, &mut || Ok(()), &mut |slice| {
                seen.extend_from_slice(slice);
                Ok(ControlFlow::Continue(()))
            })
            .expect("visit");
        assert_eq!(seen.len(), want_recs * 3, "visit len want_recs={want_recs}");
        let mut t = T1::resume(&mut st, &desc, state).expect("resume");
        t.flush_and_drain(&mut sink).expect("drain");
        assert_eq!(sink.words, seen, "flush matches visit for {want_recs}");
        assert_eq!(sink.words.len(), want_recs * 3);
    }

    let mut pool = t1.pool_ref();
    let err = pool.try_append_with(3, part, |slot| {
        slot.copy_from_slice(&[7, 99, 1]);
        Err(DataFusionError::Execution("init boom".to_owned()))
    });
    assert!(err.is_err());
    assert_eq!(t1.buffered, 0);
    let mut sink = ToggleSink {
        words: Vec::new(),
        refuse: false,
    };
    t1.flush_and_drain(&mut sink)
        .expect("drain after failed init");
    assert!(sink.words.is_empty(), "failed init must not publish slot");

    // Must specifically hit packed-offset validation (not backing-slice length).
    let mut bad_state = t1.suspend();
    bad_state.geo.nblocks = usize::from(u16::MAX) + 1;
    bad_state.geo.block_words = usize::from(u16::MAX) + 1;
    let Err(err) = T1::resume(&mut storage, &desc, bad_state) else {
        panic!("oversized pool must fail");
    };
    assert!(
        err.to_string().contains("32-bit packed head offset"),
        "unexpected error: {err}"
    );
}

/// Streams 100,000,000 records across mixed widths `3..=8` through real
/// `BlockStore` + `TrackedReservation`, verifying full-record parity,
/// route-prefix partitioning, zero steady-state allocations, bypass
/// transitions, full/partial block decoding, failed-init non-publication,
/// and 32-bit pool offset rejection.
///
/// # Panics
///
/// Panics if any invariant, boundary, or parity assertion fails.
#[test]
fn radix_direct_append_100m_mixed_widths() {
    verify_block_boundaries_and_failed_init();
    let base = 100_000_000_u64 / 6;
    let rem = 100_000_000_u64 % 6;
    run_stream_width::<3>(base + rem, 1);
    run_stream_width::<4>(base, 1);
    run_stream_width::<5>(base, 2);
    run_stream_width::<6>(base, 2);
    run_stream_width::<7>(base, 3);
    run_stream_width::<8>(base, 3);
}

/// Appender keeps header cursor and buffered count unchanged across a
/// spare-block rollover until `finish()`, settles once on repeated
/// `finish()` and `Drop`, and drains exact records.
///
/// # Panics
///
/// Panics if any counter, cursor, or record parity assertion fails.
#[test]
fn appender_commits_only_at_segment_boundaries() {
    let desc = RecordDesc::try_new(3, 1, &[], None, false).expect("desc");
    let mut storage = vec![0x0000_0001_0000_0001_u64; (64 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
    let geo = t1.geometry();
    let part = KeyHash::of(&[7]).partition(u32::from(geo.pbits));
    let recs = one_partition_recs(geo.block_recs as u64 + 1);
    let mut sink = VecSink::new(4);
    {
        let mut app = t1.appender(None);
        for rec in &recs {
            app.append_fixed(part, rec, &mut sink).expect("append");
        }
        assert_eq!((*app.pool.next_block, *app.pool.buffered), (0, 0));
        assert_eq!((app.next_block, app.appended), (2, recs.len() as u64));
        app.finish();
        assert_eq!(
            (*app.pool.next_block, *app.pool.buffered, app.appended),
            (2, recs.len() as u64, 0)
        );
        app.finish();
        assert_eq!(
            (*app.pool.next_block, *app.pool.buffered),
            (2, recs.len() as u64)
        );
    }
    assert_eq!((t1.next_block, t1.buffered), (2, recs.len() as u64));
    t1.flush_and_drain(&mut sink).expect("drain");
    assert_eq!(t1.buffered, 0);
    assert_eq!(sink.parts[&part].concat(), recs.concat());
}

/// Error propagation via `?` out of a retained writer settles the accepted
/// prefix cleanly, preserves exact conservation after a mid-flush refusal,
/// retries from the refused record, and leaves zero reservations on teardown.
///
/// # Panics
///
/// Panics if prefix conservation, retry output, or memory teardown fails.
#[test]
fn appender_error_exit_settles_accepted_prefix() {
    use crate::engine::resident::T1StorageGuard;
    use crate::resources::memory::{RegionDepot, TrackedReservation};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use std::sync::Arc;

    /// Pushes `recs` through one retained writer until `sink` refuses,
    /// exercising `?` error propagation out of the writer scope.
    ///
    /// # Errors
    ///
    /// Propagates the first `sink` refusal or pool exhaustion error.
    fn push_until_err(
        t1: &mut T1<'_>,
        recs: &[[u64; 4]],
        sink: &mut FlakySink,
    ) -> DataFusionResult<()> {
        let mut w = t1.writer(None);
        for &rec in recs {
            push_4(&mut w, rec, true, sink)?;
        }
        Ok(())
    }

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let region = RegionDepot::governing(&pool);
    let bytes = 64 << 10;
    let max_bytes = RegionDepot::region_bytes(bytes);
    let mut res = TrackedReservation::new("err_exit_t1", &pool);
    res.sync_exact(max_bytes).expect("admit");
    let mut buf = region
        .try_take_initialized_u64_bounded(bytes / 8, max_bytes)
        .expect("region");
    buf.truncate(bytes / 8);
    let mut guard = T1StorageGuard { buf, res, region };
    assert!(pool.reserved() >= bytes, "production storage charge active");

    let desc = RecordDesc::try_new(3, 1, &[], None, false).expect("desc");
    let mut t1 = T1::try_open(&mut guard.buf, &desc, bypass_plan_8_parts()).expect("open");
    let geo = t1.geometry();
    let full = geo.nblocks * geo.block_recs;
    let recs = one_partition_recs(full as u64 + 17);
    let mut sink = FlakySink {
        inner: VecSink::new(4),
        fail_at: geo.nblocks / 2,
        armed: true,
    };
    let err = push_until_err(&mut t1, &recs, &mut sink);
    assert!(matches!(err, Err(DataFusionError::ResourcesExhausted(_))));
    assert_eq!(sink.inner.total_records as u64 + t1.buffered, full as u64);
    assert_eq!(t1.next_block as usize, geo.nblocks);

    sink.armed = false;
    push_until_err(&mut t1, &recs[full..], &mut sink).expect("retry");
    t1.flush_and_drain(&mut sink).expect("drain");
    assert_eq!(t1.buffered, 0);
    let part = KeyHash::of(&[7]).partition(u32::from(geo.pbits));
    assert_eq!(sink.inner.parts[&part].concat(), recs.concat());
    let _ = t1.suspend();
    drop(guard);
    assert_eq!(pool.reserved(), 0);
}

/// Worker-local [`T1CancelRegistration`] publishes synchronously without
/// yielding or sleeping across pre-cancelled, live, current-thread Tokio,
/// callback-triggered, 16-worker rollover checkpoints, and
/// dropped-before-cancel cases.
///
/// # Panics
///
/// Panics if any registration fails to publish synchronously or links an
/// extra block after cancellation.
#[test]
fn appender_cancel_registration_is_synchronous() {
    use std::sync::atomic::Ordering as AtomicOrdering;

    // 1. Already-cancelled source at construction.
    let pre = CancellationToken::new();
    pre.cancel();
    let pre_reg = T1CancelRegistration::new(pre);
    assert!(pre_reg.flag().load(AtomicOrdering::Acquire));

    // 2. Live source followed by immediate cancellation (no sleep/yield).
    let live = CancellationToken::new();
    let live_reg = T1CancelRegistration::new(live.clone());
    assert!(!live_reg.flag().load(AtomicOrdering::Acquire));
    live.cancel();
    assert!(live_reg.flag().load(AtomicOrdering::Acquire));

    // 3. Current-thread Tokio runtime without yielding.
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("rt");
    rt.block_on(async {
        let tok = CancellationToken::new();
        let reg = T1CancelRegistration::new(tok.clone());
        assert!(!reg.flag().load(AtomicOrdering::Acquire));
        tok.cancel();
        assert!(reg.flag().load(AtomicOrdering::Acquire));
    });

    // 4. Cancellation initiated by the first successful block sink callback
    // and verified against T1 rollover/flush checkpoints (reusing CancelOnFlush).
    let desc = RecordDesc::try_new(3, 1, &[], None, false).expect("desc");
    let mut storage = vec![0_u64; (64 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, &desc, bypass_plan_8_parts()).expect("open");
    let geo = t1.geometry();
    let full = geo.nblocks * geo.block_recs;
    let recs = one_partition_recs(full as u64 + 1);
    let tok = CancellationToken::new();
    let reg = T1CancelRegistration::new(tok.clone());
    let mut cb_sink = CancelOnFlush(&tok, 0);
    let err = {
        let mut w = t1.writer(Some(reg.flag()));
        recs.iter().try_for_each(|&r| w.push_fixed(r, &mut cb_sink))
    };
    assert!(matches!(err, Err(DataFusionError::Execution(_))));
    assert_eq!(cb_sink.1, 1, "no second block after callback cancel");
    assert_eq!(t1.next_block as usize, geo.nblocks, "no extra block linked");

    // 5. Sixteen simultaneously registered workers sharing one query source,
    // each filled to a block boundary and verified at a real spare-block rollover.
    let shared = CancellationToken::new();
    let regs: Vec<_> = (0..16)
        .map(|_| T1CancelRegistration::new(shared.clone()))
        .collect();
    let mut storages: Vec<Vec<u64>> = (0..16).map(|_| vec![0_u64; (64 << 10) / 8]).collect();
    let mut workers: Vec<(T1<'_>, VecSink)> = storages
        .iter_mut()
        .map(|buf| {
            let t = T1::try_open(buf, &desc, bypass_plan_8_parts()).expect("worker open");
            (t, VecSink::new(4))
        })
        .collect();
    for ((worker_t1, sink), worker_reg) in workers.iter_mut().zip(&regs) {
        let mut w = worker_t1.writer(Some(worker_reg.flag()));
        for &rec in &recs[..geo.block_recs] {
            w.push_fixed(rec, sink).expect("fill block 0");
        }
    }
    shared.cancel();
    let rollover = recs[geo.block_recs];
    for (idx, ((worker_t1, sink), worker_reg)) in workers.iter_mut().zip(&regs).enumerate() {
        let err = worker_t1
            .writer(Some(worker_reg.flag()))
            .push_fixed(rollover, sink);
        assert!(
            matches!(err, Err(DataFusionError::Execution(_))),
            "worker {idx} must cancel at rollover"
        );
        assert_eq!(
            (worker_t1.next_block, worker_t1.buffered),
            (1, geo.block_recs as u64),
            "worker {idx} linked extra block after cancel"
        );
    }

    // 6. Worker teardown before source cancellation.
    let early = CancellationToken::new();
    let dropped_reg = T1CancelRegistration::new(early.clone());
    let live_peer = T1CancelRegistration::new(early.clone());
    drop(dropped_reg);
    early.cancel();
    assert!(live_peer.flag().load(AtomicOrdering::Acquire));
}

/// Verifies exactly one [`T1::appender`] opening per uninterrupted bypass
/// segment across fixed bypass, dynamic bypass, three-word `push_args3`,
/// compact four-word records, and held-to-bypass transitions with trailing
/// inputs.
///
/// # Panics
///
/// Panics if any bypass segment opens more than one appender.
#[test]
fn appender_reuses_pool_borrow_across_bypass_suffix() {
    let mut storage = vec![0_u64; (256 << 10) / 8];

    // 1 & 2. Already-bypassing fixed and dynamic records.
    let desc4 = RecordDesc::try_new(3, 1, &[], None, false).expect("d4");
    for fixed in [true, false] {
        let mut t1 = T1::try_open(&mut storage, &desc4, bypass_plan_8_parts()).expect("open");
        let mut sink = VecSink::new(4);
        let recs = fixed_width_recs::<4>(2_000, true);
        {
            let mut w = t1.writer(None);
            for &rec in &recs {
                push_4(&mut w, rec, fixed, &mut sink).expect("push");
            }
        }
        assert_eq!(t1.appender_opens(), 1, "fixed={fixed}");
    }

    // 3. Three-word integer arguments (`push_args3`, both bypass and held->bypass).
    let desc3 = RecordDesc::try_new(2, 2, &[], None, false).expect("d3");
    let args = unique_args(50_000);
    for plan in [
        bypass_plan_8_parts(),
        T1Plan {
            pinned_partition_bits: Some(3),
            groups: 512,
            ..T1Plan::default()
        },
    ] {
        let mut t1 = T1::try_open(&mut storage, &desc3, plan).expect("open3");
        let mut sink = VecSink::new(3);
        {
            let mut w = t1.writer(None);
            for chunk in args.chunks(64) {
                w.push_args3(chunk, &mut sink).expect("args3");
            }
        }
        assert!(t1.is_bypass());
        assert_eq!(t1.appender_opens(), 1);
    }

    // 4. Compact four-word writer & 5. Held-to-bypass with >= 16 trailing inputs.
    let (desc_c, plan_mid, _) = mid_drain_4w_plans();
    let mut t1 = T1::try_open(&mut storage, &desc_c, plan_mid).expect("mid");
    let mut sink = VecSink::new(4);
    let mut trailing = 0_usize;
    {
        let mut w = CompactCountWriter::open(&mut t1, None);
        for i in 0..10_000_u64 {
            let fp = [i.wrapping_mul(0x9e37_79b9_7f4a_7c15), i ^ 0x5555];
            let was_bypass = w.is_bypass();
            w.push(fp, 1, i, &mut sink).expect("compact");
            if was_bypass {
                trailing += 1;
            }
        }
    }
    assert!(trailing >= 16, "trailing={trailing}");
    assert_eq!(t1.appender_opens(), 1);
    assert_eq!(t1.direct_slot_bypass_calls(), trailing);
    assert_eq!(t1.fixed_push_calls(), 0);
}

/// Verifies [`FixedLayoutEmitter`] pre-loop validation and partial-flush
/// refusal + single retry at the writer boundary.
fn verify_fixed_emitter_partial_flush_retry(desc: &RecordDesc) {
    let mut storage = vec![0xA5A5_u64; (64 << 10) / 8];
    let mut t1 = T1::try_open(&mut storage, desc, bypass_plan_8_parts()).expect("open");
    {
        let mut w = t1.writer(None);
        assert!(w.open_fixed_emitter::<5, 4, 2>().is_err(), "wrong RW");
        assert!(w.open_fixed_emitter::<6, 3, 2>().is_err(), "wrong KW");
        assert!(w.open_fixed_emitter::<6, 4, 4>().is_err(), "wrong ROUTE");
    }
    assert_eq!(
        (t1.next_block, t1.buffered, t1.direct_slot_bypass_calls()),
        (0, 0, 0)
    );
    let geo = t1.geometry();
    let full = geo.nblocks * geo.block_recs;
    let total = full + 20;
    let mut flaky = FlakySink {
        inner: VecSink::new(6),
        fail_at: 1,
        armed: true,
    };
    let part = KeyHash::of(&[7, 11]).partition(u32::from(geo.pbits));
    let err_idx = {
        let mut w = t1.writer(None);
        let mut e = w.open_fixed_emitter::<6, 4, 2>().expect("emitter");
        (0..total as u64)
            .position(|i| {
                e.emit_counted([7, 11, i, 0], i + 1, i * 2, &mut flaky)
                    .is_err()
            })
            .expect("refusal at pool full")
    };
    assert_eq!(err_idx, full);
    assert_eq!(flaky.inner.total_records as u64 + t1.buffered, full as u64);
    flaky.armed = false;
    {
        let mut w = t1.writer(None);
        let mut e = w.open_fixed_emitter::<6, 4, 2>().expect("emitter");
        for i in err_idx as u64..total as u64 {
            e.emit_counted([7, 11, i, 0], i + 1, i * 2, &mut flaky)
                .expect("retry");
        }
    }
    assert_eq!(t1.direct_slot_bypass_calls(), total);
    t1.flush_and_drain(&mut flaky).expect("drain");
    let want: Vec<u64> = (0..total as u64)
        .flat_map(|i| [7, 11, i, 0, i + 1, i * 2])
        .collect();
    assert_eq!(flaky.inner.parts[&part].concat(), want);
}

/// Verifies observation-driven and EST-confirmation held-to-bypass transitions
/// through [`FixedLayoutEmitter::emit_counted`] match `T1Writer::push`.
fn verify_fixed_emitter_held_transitions(desc: &RecordDesc, recs: &[[u64; 6]]) {
    for (label, groups, expect_est) in [("observation", 256_u64, false), ("est", 100_000_u64, true)]
    {
        let plan = T1Plan {
            pinned_partition_bits: Some(3),
            groups,
            ..T1Plan::default()
        };
        let (mut st_e, mut st_p) = (
            vec![0xDEAD_u64; (128 << 10) / 8],
            vec![0_u64; (128 << 10) / 8],
        );
        let mut t_e = T1::try_open(&mut st_e, desc, plan).expect("open e");
        let mut t_p = T1::try_open(&mut st_p, desc, plan).expect("open p");
        assert_eq!(t_e.is_est(), expect_est, "{label}");
        assert!(!t_e.is_bypass(), "{label} starts held");
        let (mut s_e, mut s_p) = (VecSink::new(6), VecSink::new(6));
        let mut trailing = 0_usize;
        {
            let (mut we, mut wp) = (t_e.writer(None), t_p.writer(None));
            let mut ee = we.open_fixed_emitter::<6, 4, 2>().expect("emitter");
            for r in recs {
                let was_bypass = ee.is_bypass();
                ee.emit_counted([r[0], r[1], r[2], r[3]], r[4], r[5], &mut s_e)
                    .expect("emit");
                wp.push(r, &mut s_p).expect("push");
                if was_bypass {
                    trailing += 1;
                }
            }
        }
        assert!(
            t_e.is_bypass() && trailing >= 16,
            "{label} trailing={trailing}"
        );
        assert_eq!(t_e.appender_opens(), 1, "{label}");
        assert_eq!(t_e.direct_slot_bypass_calls(), trailing, "{label}");
        assert_eq!(t_e.fixed_push_calls(), 0, "{label}");
        t_e.flush_and_drain(&mut s_e).expect("drain e");
        t_p.flush_and_drain(&mut s_p).expect("drain p");
        assert_eq!(s_e.parts, s_p.parts, "{label} parity");
    }
}

/// Verifies sink refusal on the exact triggering append during held->bypass
/// transition: emitter is held immediately before `trigger`, returns
/// `ResourcesExhausted` on `trigger`, is already in bypass immediately after,
/// and retrying from `trigger` matches `T1Writer::push` partition-by-partition.
fn verify_fixed_emitter_transition_refusal_retry() {
    use crate::engine::SlotKind;

    let desc = RecordDesc::try_new(4, 1, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
        .expect("desc");
    let plan = T1Plan {
        pinned_partition_bits: Some(3),
        groups: 256,
        ..T1Plan::default()
    };
    let super::FlushingTransitionFixture {
        storage_words,
        prefix,
        trigger,
        trailing,
        flushes_at_transition,
    } = super::build_flushing_transition_fixture(&desc, plan);
    let mut st_ref = vec![0_u64; storage_words];
    let mut t_ref = T1::try_open(&mut st_ref, &desc, plan).expect("open ref");
    let mut s_ref = VecSink::new(6);
    {
        let mut wp = t_ref.writer(None);
        for r in prefix
            .iter()
            .chain(std::iter::once(&trigger))
            .chain(&trailing)
        {
            wp.push(r, &mut s_ref).expect("ref");
        }
    }
    t_ref.flush_and_drain(&mut s_ref).expect("drain ref");

    let mut st_f = vec![0xBEEF_u64; storage_words];
    let mut t_f = T1::try_open(&mut st_f, &desc, plan).expect("open f");
    let mut s_flaky = FlakySink {
        inner: VecSink::new(6),
        fail_at: flushes_at_transition - 1,
        armed: true,
    };
    {
        let mut w = t_f.writer(None);
        let mut e = w.open_fixed_emitter::<6, 4, 1>().expect("emitter");
        for r in &prefix {
            e.emit_counted([r[0], r[1], r[2], r[3]], r[4], r[5], &mut s_flaky)
                .expect("prefix before trigger");
        }
        assert!(!e.is_bypass(), "must be held right before trigger");
        let err = e.emit_counted(
            [trigger[0], trigger[1], trigger[2], trigger[3]],
            trigger[4],
            trigger[5],
            &mut s_flaky,
        );
        assert!(
            matches!(err, Err(DataFusionError::ResourcesExhausted(_))),
            "expected refusal on exact triggering record: {err:?}"
        );
        assert!(e.is_bypass(), "must be bypass right after trigger");
    }
    assert!(t_f.is_bypass());
    s_flaky.armed = false;
    {
        let mut w = t_f.writer(None);
        let mut e = w.open_fixed_emitter::<6, 4, 1>().expect("retry emitter");
        assert!(e.is_bypass(), "retry opens in bypass");
        for r in std::iter::once(&trigger).chain(&trailing) {
            e.emit_counted([r[0], r[1], r[2], r[3]], r[4], r[5], &mut s_flaky)
                .expect("healed retry");
        }
    }
    t_f.flush_and_drain(&mut s_flaky).expect("drain f");
    assert_eq!(s_flaky.inner.parts, s_ref.parts, "transition retry parity");
}

/// Validates [`FixedLayoutEmitter`] pre-loop width/route checks, partial-flush
/// refusal and single retry, EST confirmation and observation-driven
/// held-to-bypass transitions, and refusal on the transition append.
///
/// # Panics
///
/// Panics if width validation, transition parity, retry conservation, or
/// appender open counts diverge.
#[test]
fn mixed_count_fixed_emitter_retry_and_transitions() {
    use crate::engine::SlotKind;

    let desc = RecordDesc::try_new(4, 2, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
        .expect("desc");
    verify_fixed_emitter_partial_flush_retry(&desc);
    let recs: Vec<[u64; 6]> = (0..12_000_u64)
        .map(|i| {
            let k = if i < 1_000 {
                i % 32
            } else {
                i.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            };
            [k, k ^ 0x55, k.rotate_left(7), 0, (i % 5) + 1, 50_000 - i]
        })
        .collect();
    verify_fixed_emitter_held_transitions(&desc, &recs);
    verify_fixed_emitter_transition_refusal_retry();
}

/// Checks one matching illegal `(RW, KW)` descriptor is rejected before any
/// reservation or state mutation in both held and bypass mode.
fn assert_rejects_matching_illegal_width<const RW: usize, const KW: usize>(
    slots: &[crate::engine::SlotKind],
    validity: bool,
) {
    let desc = RecordDesc::try_new(KW, 1, slots, Some(0), validity).expect("matching desc");
    assert_eq!(
        (desc.words(), desc.key_words, desc.route_words),
        (RW, KW, 1)
    );
    let plans = [
        (
            "held",
            T1Plan {
                pinned_partition_bits: Some(3),
                groups: 256,
                ..T1Plan::default()
            },
        ),
        ("bypass", bypass_plan_8_parts()),
    ];
    let poison = 0xCAFE_BABE_DEAD_BEEF_u64;
    for (mode, plan) in plans {
        let mut storage = vec![poison; (64 << 10) / 8];
        let mut t1 = T1::try_open(&mut storage, &desc, plan).expect("open");
        let geo = t1.geometry();
        let heads_before = t1.meta_words[T1_HDR_BYTES / 8..T1_HDR_BYTES / 8 + geo.parts].to_vec();
        let table_before = t1.table_words.to_vec();
        let pool_before = t1.pool_words.to_vec();
        let state_before = (
            t1.is_bypass(),
            t1.next_block,
            t1.buffered,
            t1.direct_slot_bypass_calls(),
            t1.fixed_push_calls(),
            t1.appender_records(),
        );
        {
            let mut w = t1.writer(None);
            let res = w.open_fixed_emitter::<RW, KW, 1>();
            assert!(
                matches!(res, Err(DataFusionError::Internal(_))),
                "{mode} ({RW},{KW}) must reject matching illegal width"
            );
        }
        assert_eq!(
            &t1.meta_words[T1_HDR_BYTES / 8..T1_HDR_BYTES / 8 + geo.parts],
            heads_before.as_slice(),
            "{mode} ({RW},{KW}) heads mutated"
        );
        assert_eq!(
            t1.table_words,
            table_before.as_slice(),
            "{mode} ({RW},{KW}) table mutated"
        );
        assert_eq!(
            t1.pool_words,
            pool_before.as_slice(),
            "{mode} ({RW},{KW}) pool mutated"
        );
        assert!(t1.pool_words.iter().all(|&w| w == poison));
        assert_eq!(
            (
                t1.is_bypass(),
                t1.next_block,
                t1.buffered,
                t1.direct_slot_bypass_calls(),
                t1.fixed_push_calls(),
                t1.appender_records(),
            ),
            state_before,
            "{mode} ({RW},{KW}) counters mutated"
        );
    }
}

/// Checks one legal `(RW, KW)` counted emitter opens and emits identically to
/// `T1Writer::push` in both held and bypass mode.
fn assert_legal_counted_emitter_works<const RW: usize, const KW: usize>() {
    use crate::engine::SlotKind;
    let desc = RecordDesc::try_new(KW, 1, &[SlotKind::Count, SlotKind::MinCode], Some(0), false)
        .expect("legal desc");
    assert_eq!((desc.words(), desc.key_words), (RW, KW));
    for plan in [
        T1Plan {
            pinned_partition_bits: Some(3),
            groups: 256,
            ..T1Plan::default()
        },
        bypass_plan_8_parts(),
    ] {
        let (mut st_e, mut st_p) = (
            vec![0xA5A5_u64; (64 << 10) / 8],
            vec![0_u64; (64 << 10) / 8],
        );
        let mut t_e = T1::try_open(&mut st_e, &desc, plan).expect("open e");
        let mut t_p = T1::try_open(&mut st_p, &desc, plan).expect("open p");
        let (mut s_e, mut s_p) = (VecSink::new(RW), VecSink::new(RW));
        {
            let (mut we, mut wp) = (t_e.writer(None), t_p.writer(None));
            let mut ee = we.open_fixed_emitter::<RW, KW, 1>().expect("legal emitter");
            for i in 0..16_u64 {
                let mut key = [0_u64; KW];
                key[0] = i.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                key[1] = i ^ 0x55;
                let (cnt, rep) = ((i % 3) + 1, 100 - i);
                ee.emit_counted(key, cnt, rep, &mut s_e).expect("emit");
                let mut rec = [0_u64; RW];
                rec[..KW].copy_from_slice(&key);
                rec[KW] = cnt;
                rec[KW + 1] = rep;
                wp.push(&rec, &mut s_p).expect("push");
            }
        }
        t_e.flush_and_drain(&mut s_e).expect("drain e");
        t_p.flush_and_drain(&mut s_p).expect("drain p");
        assert_eq!(s_e.parts, s_p.parts, "legal ({RW},{KW}) parity");
    }
}

/// Verifies [`T1Writer::open_fixed_emitter`] rejects matching descriptors with
/// illegal `(RW, KW)` widths `(4, 2)`, `(5, 4)`, `(6, 3)`, `(8, 6)` before any
/// state mutation in both held and bypass mode, while all three legal pairs
/// `(5, 3)`, `(6, 4)`, `(7, 5)` open and emit cleanly.
///
/// # Panics
///
/// Panics if an illegal width opens, mutates `T1` state, or a legal width fails.
#[test]
fn mixed_count_fixed_emitter_rejects_matching_illegal_widths() {
    use crate::engine::SlotKind;

    assert_rejects_matching_illegal_width::<4, 2>(&[SlotKind::Count, SlotKind::MinCode], false);
    assert_rejects_matching_illegal_width::<5, 4>(&[SlotKind::Count], false);
    assert_rejects_matching_illegal_width::<6, 3>(&[SlotKind::Count, SlotKind::MinCode], true);
    assert_rejects_matching_illegal_width::<8, 6>(&[SlotKind::Count, SlotKind::MinCode], false);

    assert_legal_counted_emitter_works::<5, 3>();
    assert_legal_counted_emitter_works::<6, 4>();
    assert_legal_counted_emitter_works::<7, 5>();
}
