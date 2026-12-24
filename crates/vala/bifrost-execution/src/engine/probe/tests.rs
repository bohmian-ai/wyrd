use std::collections::{BTreeMap, BTreeSet};

use tokio_util::sync::CancellationToken;

use super::aggregate_fold::{
    AvgCountHit, CountSumAvgHit, FUSED_KERNELS, HitKernel, HitLayout, KernelId, PairRepHit,
    PairRepValHit,
};
use super::*;
use crate::engine::{MINCODE_NONE, SlotKind};
use crate::test_fixtures::q11_columns;

fn make_q18_test_desc(kw: usize) -> RecordDesc {
    RecordDesc::try_new(
        kw,
        kw,
        &[SlotKind::Count, SlotKind::MinCode],
        Some(0),
        false,
    )
    .expect("record desc")
}

fn make_block_records(kw: usize, rw: usize, rows: &[(Vec<u64>, u64, u64)]) -> Vec<u64> {
    let mut out = Vec::with_capacity(rows.len() * rw);
    for (keys, count, min_code) in rows {
        assert_eq!(keys.len(), kw);
        out.extend_from_slice(keys);
        out.push(*count);
        out.push(*min_code);
    }
    out
}

fn collect_table_map(table: &[u64], desc: &RecordDesc) -> BTreeMap<Vec<u64>, (u64, u64)> {
    let rw = desc.words();
    let kw = desc.key_words;
    let sentinel = desc.sentinel();
    let mut map = BTreeMap::new();
    for slot in table.chunks_exact(rw) {
        if slot[sentinel] != 0 {
            let second = slot.get(sentinel + 1).copied().unwrap_or(0);
            let prev = map.insert(slot[..kw].to_vec(), (slot[sentinel], second));
            assert!(prev.is_none(), "duplicate key in table");
        }
    }
    map
}

/// Folds `block` into fresh `cap`-slot tables through `visit_block`, the
/// const-shaped scalar loop, and the generic loop under the same
/// `(pbits, depth, sub, used_bits)` route, asserting identical control
/// flow, counters, and table contents.
///
/// # Panics
///
/// Panics when any loop errors, when `desc` is not a 2x4, 4x6, 4x7, 5x6,
/// 5x7, or 5x8 shape, or when the loops disagree.
fn assert_pipelined_matches_scalar(
    desc: &RecordDesc,
    cap: usize,
    full_at: usize,
    route: (u8, u8, u64, u32),
    block: &[u64],
) {
    assert_pipelined_matches_scalar_mode(desc, cap, full_at, route, block, false);
}

/// Mode-parameterized differential probe check reusing the single table harness
/// for both non-dedup shapes and `pure_dedup` `(1,2)..=(4,5)` shapes; returns
/// the pipelined output table so callers can inspect sentinel folding.
///
/// # Panics
///
/// Panics when any loop errors, `desc` is unsupported, or loops disagree.
fn assert_pipelined_matches_scalar_mode(
    desc: &RecordDesc,
    cap: usize,
    full_at: usize,
    route: (u8, u8, u64, u32),
    block: &[u64],
    pure_dedup: bool,
) -> Vec<u64> {
    let (pbits, depth, sub, used_bits) = route;
    let rw = desc.words();
    let cancel = CancelFlag::new(CancellationToken::new());
    let mut t_pipe = vec![0_u64; cap * rw];
    let mut p_pipe = TableProbe {
        table: &mut t_pipe,
        desc,
        cancel: &cancel,
        cap,
        full_at,
        used_bits,
        pbits,
        depth,
        sub,
        pure_dedup,
        table_len: 0,
        observed_n: 0,
        filled: false,
        processed: 0,
        ops: 0,
        compact_2x4_blocks: 0,
        compact_2x4_records: 0,
        cand: CountCandidates::none(),
    };
    let cf_pipe = p_pipe.visit_block(block).expect("pipelined probe");

    let mut t_scal = vec![0_u64; cap * rw];
    let mut p_scal = TableProbe {
        table: &mut t_scal,
        desc,
        cancel: &cancel,
        cap,
        full_at,
        used_bits,
        pbits,
        depth,
        sub,
        pure_dedup,
        table_len: 0,
        observed_n: 0,
        filled: false,
        processed: 0,
        ops: 0,
        compact_2x4_blocks: 0,
        compact_2x4_records: 0,
        cand: CountCandidates::none(),
    };
    let cf_scal = match (pure_dedup, desc.key_words, rw) {
        (true, 1, 2) => p_scal.visit_block_spec::<1, 2, true>(block),
        (true, 2, 3) => p_scal.visit_block_spec::<2, 3, true>(block),
        (true, 3, 4) => p_scal.visit_block_spec::<3, 4, true>(block),
        (true, 4, 5) => p_scal.visit_block_spec::<4, 5, true>(block),
        (false, 2, 4) | (false, 4, 6) | (false, 5, 7) => {
            fold_count_rep_with(&mut p_scal, block, true)
        }
        (false, 4, 7) => p_scal.visit_block_spec::<4, 7, false>(block),
        (false, 5, 6) => p_scal.visit_block_spec::<5, 6, false>(block),
        (false, 5, 8) => p_scal.visit_block_spec::<5, 8, false>(block),
        _ => unreachable!("unexpected test shape"),
    }
    .expect("scalar probe");

    assert_eq!(cf_pipe.is_break(), cf_scal.is_break());
    assert_eq!(p_pipe.filled, p_scal.filled);
    assert_eq!(p_pipe.table_len, p_scal.table_len);
    assert_eq!(p_pipe.observed_n, p_scal.observed_n);
    assert_eq!(p_pipe.ops, p_scal.ops);
    assert_eq!(
        collect_table_map(&t_pipe, desc),
        collect_table_map(&t_scal, desc)
    );
    assert_eq!(t_pipe, t_scal);

    let mut t_gen = vec![0_u64; cap * rw];
    let mut p_gen = TableProbe {
        table: &mut t_gen,
        desc,
        cancel: &cancel,
        cap,
        full_at,
        used_bits,
        pbits,
        depth,
        sub,
        pure_dedup,
        table_len: 0,
        observed_n: 0,
        filled: false,
        processed: 0,
        ops: 0,
        compact_2x4_blocks: 0,
        compact_2x4_records: 0,
        cand: CountCandidates::none(),
    };
    let cf_gen = p_gen.visit_block_generic(block).expect("generic probe");
    assert_eq!(cf_pipe.is_break(), cf_gen.is_break());
    assert_eq!(t_pipe, t_gen);
    t_pipe
}

#[test]
fn pipelined_probe_matches_scalar_with_collisions_and_folding() {
    for kw in [4_usize, 5] {
        let desc = make_q18_test_desc(kw);
        let rw = desc.words();
        let mut rows = Vec::new();
        for i in 0_u64..80 {
            let k = i % 24;
            let mut key = vec![k, k.wrapping_mul(3), k.wrapping_add(7), k ^ 0x55];
            if kw == 5 {
                key.push(k & 1);
            }
            rows.push((key, (i % 3) + 1, 500 - i));
        }
        let block = make_block_records(kw, rw, &rows);
        assert_pipelined_matches_scalar(&desc, 32, fill_threshold(32), (2, 0, 0, 2), &block);
    }
}

#[test]
fn pipelined_probe_matches_scalar_across_subdivision_and_ring_boundaries() {
    for kw in [4_usize, 5] {
        let desc = make_q18_test_desc(kw);
        let rw = desc.words();
        let mut rows = Vec::new();
        for i in 0_u64..64 {
            let mut key = vec![i % 20, i * 11, i + 3, 9];
            if kw == 5 {
                key.push(i % 2);
            }
            rows.push((key, 1, 1_000 - i));
        }
        let block = make_block_records(kw, rw, &rows);
        for len in [0_usize, 1, 15, 16, 17, 33, 64] {
            let slice = &block[..len * rw];
            for sub in [0_u64, 1, 5] {
                assert_pipelined_matches_scalar(
                    &desc,
                    32,
                    fill_threshold(32),
                    (2, 1, sub, 5),
                    slice,
                );
            }
        }
    }
}

#[test]
fn pipelined_probe_matches_scalar_on_forced_table_exhaustion() {
    for kw in [4_usize, 5] {
        let desc = make_q18_test_desc(kw);
        let rw = desc.words();
        let mut rows = Vec::new();
        for i in 0_u64..48 {
            let mut key = vec![i + 100, i * 17, i ^ 0xAA, 1];
            if kw == 5 {
                key.push(0);
            }
            rows.push((key, 1, i + 10));
        }
        let block = make_block_records(kw, rw, &rows);
        assert_pipelined_matches_scalar(&desc, 16, 12, (2, 0, 0, 2), &block);
        assert_pipelined_matches_scalar(&desc, 32, 20, (2, 0, 0, 2), &block);
    }
}

#[test]
fn pipelined_probe_matches_scalar_for_5_8_and_5_6() {
    let desc_5_8 = RecordDesc::try_new(5, 5, &[SlotKind::Count, SlotKind::MinCode], Some(0), true)
        .expect("5x8");
    assert_eq!(desc_5_8.words(), 8);
    let mut block_8 = Vec::with_capacity(64 * 8);
    for i in 0_u64..64 {
        let k = i % 22;
        block_8.extend_from_slice(&[k, k * 5, k ^ 0x33, k + 1, k & 3]);
        block_8.push((i % 3) + 1);
        block_8.push(if i % 4 == 0 { 0 } else { 900 - i });
        let valid = if i % 4 == 0 { 0x0101 } else { 0x0003 };
        block_8.push(valid);
    }
    assert_pipelined_matches_scalar(&desc_5_8, 32, fill_threshold(32), (2, 0, 0, 2), &block_8);
    assert_pipelined_matches_scalar(&desc_5_8, 32, fill_threshold(32), (2, 1, 3, 5), &block_8);
    assert_pipelined_matches_scalar(&desc_5_8, 16, 12, (2, 0, 0, 2), &block_8);

    let desc_5_6 = RecordDesc::try_new(5, 5, &[SlotKind::Count], Some(0), false).expect("5x6");
    assert_eq!(desc_5_6.words(), 6);
    let mut block_6 = Vec::with_capacity(48 * 6);
    for i in 0_u64..48 {
        let k = i % 19;
        block_6.extend_from_slice(&[k, k + 7, k ^ 0x1F, i & 1, k * 9, (i % 2) + 1]);
    }
    assert_pipelined_matches_scalar(&desc_5_6, 32, fill_threshold(32), (2, 0, 0, 2), &block_6);
}

/// Builds a depth-zero probe over `table` with `cap` slots, fill limit
/// `full_at`, `used_bits` already consumed by partitioning, and `cand`.
fn fresh_probe<'a>(
    table: &'a mut [u64],
    desc: &'a RecordDesc,
    cancel: &'a CancelFlag,
    (cap, full_at, used_bits): (usize, usize, u32),
    cand: CountCandidates<'a>,
) -> TableProbe<'a> {
    TableProbe {
        table,
        desc,
        cancel,
        cap,
        full_at,
        used_bits,
        pbits: 0,
        depth: 0,
        sub: 0,
        pure_dedup: false,
        table_len: 0,
        observed_n: 0,
        filled: false,
        processed: 0,
        ops: 0,
        compact_2x4_blocks: 0,
        compact_2x4_records: 0,
        cand,
    }
}

/// Returns a compact `[key; kw][Count][MinCode]` descriptor routing on
/// the leading `route` key words.
///
/// # Panics
///
/// Panics when the descriptor is invalid or not a count/representative
/// layout.
fn count_rep_desc(kw: usize, route: usize) -> RecordDesc {
    let slots = [SlotKind::Count, SlotKind::MinCode];
    let desc = RecordDesc::try_new(kw, route, &slots, Some(0), false).expect("count rep");
    assert!(is_count_rep_layout(&desc) && desc.words() == kw + 2);
    desc
}

/// Encodes `(key seed, count, code)` rows as compact count/representative
/// records whose `kw` key words derive from the seed; a `MINCODE_NONE`
/// code is an absent representative.
///
/// # Panics
///
/// Panics when `kw` exceeds five.
fn count_rep_rows(kw: usize, rows: impl Iterator<Item = (u64, u64, u64)>) -> Vec<u64> {
    let mut out = Vec::new();
    for (k, count, code) in rows {
        out.extend_from_slice(&[k, k * 5, k ^ 0x33, k + 1, k & 3][..kw]);
        out.extend_from_slice(&[count, code]);
    }
    out
}

/// Folds a 2x4, 4x6, or 5x7 count/representative `block` through `visit_block`
/// (the fused loop at depth zero) or the scalar reference loop.
///
/// # Errors
///
/// Returns the probe's error, such as query cancellation.
///
/// # Panics
///
/// Panics if `scalar` is `true` and `probe.desc.key_words` is not `2`, `4`, or `5`.
fn fold_count_rep_with(
    probe: &mut TableProbe<'_>,
    block: &[u64],
    scalar: bool,
) -> DataFusionResult<ControlFlow<()>> {
    match (scalar, probe.desc.key_words) {
        (false, _) => probe.visit_block(block),
        (true, 2) => probe.visit_block_spec::<2, 4, false>(block),
        (true, 4) => probe.visit_block_spec::<4, 6, false>(block),
        (true, 5) => probe.visit_block_spec::<5, 7, false>(block),
        (true, kw) => panic!("unsupported count/rep test key width {kw}"),
    }
}

/// Folds `block` into a fresh count/representative `cap`-slot table with a
/// count Top-K candidate list at `thr`, via `visit_block` or the scalar
/// loop, returning `(table, break, filled, ops, observed, candidate ids)`.
///
/// # Panics
///
/// Panics if the probe returns an error.
fn probe_count_rep(
    desc: &RecordDesc,
    (cap, full_at, thr): (usize, usize, u64),
    used_bits: u32,
    block: &[u64],
    scalar: bool,
) -> (Vec<u64>, bool, bool, usize, usize, Option<Vec<u64>>) {
    let cancel = CancelFlag::new(CancellationToken::new());
    let form = ResultForm::CountTopK {
        k: 1,
        count_slot: 0,
    };
    let rw = desc.words();
    let mut words = vec![0_u64; cap * (rw + 1)];
    let (table, ids) = words.split_at_mut(cap * rw);
    let cand = CountCandidates::open(form, desc, &topk_header(1, thr), ids);
    let mut probe = fresh_probe(table, desc, &cancel, (cap, full_at, used_bits), cand);
    let flow = fold_count_rep_with(&mut probe, block, scalar);
    let (brk, filled) = (flow.expect("probe").is_break(), probe.filled);
    let (ops, observed) = (probe.ops, probe.observed_n);
    let cands = probe.cand.finish(probe.table_len);
    let ids = cands.map(|c| words[cap * rw..][..c.ids].to_vec());
    (words[..cap * rw].to_vec(), brk, filled, ops, observed, ids)
}

/// The specialized 5x7 count/representative probe must match the scalar
/// loop word-for-word across collisions, count ties at each candidate
/// threshold, absent representatives, and a table that fills mid-block;
/// validity-tracked and summing layouts keep the general loops.
#[test]
fn count_rep_probe_matches_scalar_on_collisions_ties_and_table_full() {
    let desc = count_rep_desc(5, 5);
    let (sum, rep) = (
        [SlotKind::Count, SlotKind::SumI64],
        [SlotKind::Count, SlotKind::MinCode],
    );
    let sum_desc = RecordDesc::try_new(5, 5, &sum, Some(0), false).expect("sum");
    let valid_desc = RecordDesc::try_new(5, 5, &rep, Some(0), true).expect("5x8");
    assert!(!is_count_rep_layout(&sum_desc) && !is_count_rep_layout(&valid_desc));
    // 30 keys over 96 records: moving-bit counts, rows without a
    // representative, and equal counts that tie at each threshold.
    let block = count_rep_rows(
        5,
        (0_u64..96).map(|i| {
            let count = ((i % 3) + 1) | if i % 7 == 0 { MOVING_BIT } else { 0 };
            (
                i % 30,
                count,
                if i % 4 == 0 { MINCODE_NONE } else { 900 - i },
            )
        }),
    );
    let full = fill_threshold(32);
    for geometry in [
        (64, fill_threshold(64), 0),
        (64, 56, 4),
        (64, 56, 6),
        (32, full, 4),
    ] {
        let spec = probe_count_rep(&desc, geometry, 0, &block, false);
        assert_eq!(
            spec,
            probe_count_rep(&desc, geometry, 0, &block, true),
            "{geometry:?}"
        );
        assert_eq!(spec.1, geometry.0 == 32, "only the 32-slot table fills");
    }
}

/// The compact hit fold matches [`fold_record`] word-for-word across
/// absent representatives on either side, equal representatives, moving
/// bits, and a wrapping count sum.
#[test]
fn compact_count_rep_fold_matches_generic_fold() {
    let desc = count_rep_desc(4, 4);
    let kind = FastFoldKind::from_desc(&desc);
    assert!(matches!(
        kind,
        FastFoldKind::CountMinCode { c_off: 4, m_off: 5 }
    ));
    let counts = [1, u64::MAX >> 1, MOVING_BIT | 3];
    for dst_code in [MINCODE_NONE, 1, 2] {
        for src_code in [MINCODE_NONE, 1, 2] {
            for (&dc, &sc) in counts.iter().zip(counts.iter().rev()) {
                let mut fast = vec![7, 7, 7, 7, dc, dst_code];
                let src = [7, 7, 7, 7, sc, src_code];
                let mut generic = fast.clone();
                fold_probe_record(&desc, kind, &mut fast, &src).expect("fast");
                fold_record(&desc, &mut generic, &src).expect("generic");
                assert_eq!(fast, generic, "dst {dst_code:#x} src {src_code:#x}");
                assert_eq!(fast[5], dst_code.min(src_code));
            }
        }
    }
}

/// The fused loop must match the scalar loop word-for-word one record
/// short of, at, and past the ring length, with duplicate keys, and when
/// every key shares home slot zero (`used_bits == 64`).
#[test]
fn fused_count_rep_matches_scalar_across_ring_lengths_and_collisions() {
    for kw in [2_usize, 4, 5] {
        let desc = count_rep_desc(kw, kw);
        for n in [
            0,
            1,
            PROBE_RING_LEN - 1,
            PROBE_RING_LEN,
            PROBE_RING_LEN + 1,
            31,
            32,
            33,
            49,
            1_025,
        ] {
            let cap = if n > 49 { 2_048 } else { 64 };
            let dups = (0..n as u64).map(|i| (i % 7, 1 + i % 3, 2_000 - i));
            let distinct = (0..n as u64).map(|i| (i, 1, 2_000 - i));
            let mut blocks = vec![count_rep_rows(kw, dups), count_rep_rows(kw, distinct)];
            if kw == 2 && n > 0 {
                blocks.push(
                    (0..n as u64)
                        .flat_map(|i| [7, i % 11, 1 + i % 3, 2_000 - i])
                        .collect(),
                );
            }
            for block in blocks {
                for used_bits in [0, 64] {
                    let geometry = (cap, fill_threshold(cap), 2);
                    let fused = probe_count_rep(&desc, geometry, used_bits, &block, false);
                    let scalar = probe_count_rep(&desc, geometry, used_bits, &block, true);
                    assert_eq!(fused, scalar, "kw={kw} n={n} used_bits={used_bits}");
                }
            }
        }
    }
}

/// Absent (`MINCODE_NONE`) representatives first and last, equal
/// representatives, and wrapping count sums fold identically, at every
/// candidate threshold; an all-absent group keeps no representative.
#[test]
fn fused_count_rep_matches_scalar_on_null_reps_ties_and_count_overflow() {
    let codes = [MINCODE_NONE, 2, 2, 1, MINCODE_NONE];
    for kw in [2_usize, 4, 5] {
        let desc = count_rep_desc(kw, kw);
        let rows = (0_u64..60).map(|i| {
            let count = if i % 5 == 0 { (u64::MAX >> 1) - i } else { 1 };
            let moving = if i.is_multiple_of(7) { MOVING_BIT } else { 0 };
            let code = if i % 6 == 5 {
                MINCODE_NONE
            } else {
                codes[(i % 5) as usize]
            };
            (i % 6, count | moving, code)
        });
        let block = count_rep_rows(kw, rows);
        for thr in [0, 2, u64::MAX >> 2] {
            let geometry = (32, fill_threshold(32), thr);
            let fused = probe_count_rep(&desc, geometry, 0, &block, false);
            assert!(fused.5.is_some(), "candidate list stays complete");
            let mut groups = fused.0.chunks_exact(kw + 2).filter(|r| r[kw] != 0);
            let absent = groups.find(|r| r[0] == 5).expect("all-absent group");
            assert_eq!(absent[kw + 1], MINCODE_NONE);
            assert_eq!(fused, probe_count_rep(&desc, geometry, 0, &block, true));
        }
    }
}

/// A table that fills while the ring is still being primed and refilled,
/// or only once lookahead hashing has stopped and the ring drains, breaks
/// at the same record with the same state as the scalar loop.
#[test]
fn fused_count_rep_saturates_before_and_during_ring_drain() {
    let n = 40_usize;
    let drain_start = n - PROBE_RING_LEN;
    for kw in [2_usize, 4, 5] {
        let desc = count_rep_desc(kw, kw);
        let block = count_rep_rows(kw, (0..n as u64).map(|i| (i, 1, i)));
        for (full_at, brk) in [(5, true), (drain_start + 6, true), (n, false)] {
            for used_bits in [0, 64] {
                let geometry = (64, full_at, 1);
                let fused = probe_count_rep(&desc, geometry, used_bits, &block, false);
                assert_eq!((fused.1, fused.2), (brk, brk), "full_at={full_at}");
                assert_eq!(fused.4, full_at, "observed records stop at the fill");
                let scalar = probe_count_rep(&desc, geometry, used_bits, &block, true);
                assert_eq!(fused, scalar, "kw={kw} full_at={full_at}");
            }
        }
    }
}

/// Cancellation observed mid-way through a long collision chain stops the
/// fused loop at the same probe step and table state as the scalar loop.
#[test]
fn fused_count_rep_cancels_inside_long_collision_chain() {
    let token = CancellationToken::new();
    token.cancel();
    let cancel = CancelFlag::new(token);
    for kw in [2_usize, 4, 5] {
        let desc = count_rep_desc(kw, kw);
        let block = count_rep_rows(kw, (0..60).map(|i| (i, 1, i)));
        let run = |start: usize, scalar: bool| {
            let mut table = vec![0_u64; 256 * desc.words()];
            let geometry = (256, fill_threshold(256), 64);
            let mut probe = fresh_probe(
                &mut table,
                &desc,
                &cancel,
                geometry,
                CountCandidates::none(),
            );
            (probe.processed, probe.ops) = (start, start);
            let err = fold_count_rep_with(&mut probe, &block, scalar).expect_err("cancelled");
            assert!(err.to_string().contains("query cancelled"), "{err}");
            let state = (probe.ops, probe.table_len, probe.observed_n);
            (state, table)
        };
        let hashing = run(0, false);
        assert_eq!(hashing.0, (0, 0, 0), "stops during hash_counted");
        assert_eq!(hashing, run(0, true));
        // Skip the first-record poll so only the chain-step poll at
        // `ops == CANCEL_POLL_INTERVAL` observes the cancellation.
        let fused = run(1, false);
        assert_eq!(fused.0.0, CANCEL_POLL_INTERVAL);
        assert!(
            fused.0.1 > 0 && fused.0.1 < 60,
            "stops inside the chain walk"
        );
        assert_eq!(fused, run(1, true));
    }
}

/// Subdivided count/representative folds through `visit_block` match the
/// scalar loop word-for-word for both key widths, narrow and full routing
/// prefixes, and depths zero through two.
///
/// # Panics
///
/// Panics if a probe fails or the loops disagree.
#[test]
fn count_rep_subdivision_with_narrow_route_matches_scalar() {
    for (kw, route_words) in [(2_usize, 1), (2, 2), (4, 2), (4, 4), (5, 2), (5, 5)] {
        let desc = count_rep_desc(kw, route_words);
        let rows = (0_u64..70).map(|i| (i % 23, 1 + i % 2, 700 - i));
        let block = count_rep_rows(kw, rows);
        let full = fill_threshold(32);
        assert_pipelined_matches_scalar(&desc, 32, full, (2, 0, 0, 2), &block);
        for (depth, sub) in [(1, 0), (1, 3), (2, 7), (2, 41)] {
            let route = (2, depth, sub, 2 + 3 * u32::from(depth));
            assert_pipelined_matches_scalar(&desc, 32, full, route, &block);
        }
    }
}

/// Subdivided count/representative blocks dispatch to the fused loop,
/// whose ring advances by record position: cancellation observed while
/// routing record `CANCEL_POLL_INTERVAL - 1` leaves exactly the rows
/// [`PROBE_RING_LEN`] positions behind it folded. The pipelined fallback
/// loop, whose ring also advances per record before routing, stops on the
/// same state; the scalar loop (no lookahead) does not. Covered for both key widths, narrow and full
/// routes, and depths one and two over alternating accepted and skipped
/// rows.
///
/// # Panics
///
/// Panics if an uncancelled probe fails or an assertion does not hold.
#[test]
fn count_rep_subdivision_dispatches_fused_loop() {
    let token = CancellationToken::new();
    token.cancel();
    let cancelled = CancelFlag::new(token);
    let open = CancelFlag::new(CancellationToken::new());
    let folded = CANCEL_POLL_INTERVAL - 1 - PROBE_RING_LEN;
    let cap = 4_096;
    for (kw, route_words, depth, sub) in [2_usize, 4, 5]
        .into_iter()
        .flat_map(|kw| [(kw, kw / 2), (kw, kw)])
        .flat_map(|(kw, r)| [(kw, r, 1_u8, 3_u64), (kw, r, 2, 41)])
    {
        let desc = count_rep_desc(kw, route_words);
        let used_bits = 2 + 3 * u32::from(depth);
        let accepted = |r: &[u64]| KeyHash::of(&r[..route_words]).sub(2, u32::from(depth)) == sub;
        let (mut acc, mut skip) = (Vec::new(), Vec::new());
        for k in 0_u64.. {
            let row = count_rep_rows(kw, std::iter::once((k, 1, k)));
            let list = if accepted(&row) { &mut acc } else { &mut skip };
            list.push(row);
            if acc.len() >= 600 && skip.len() >= 600 {
                break;
            }
        }
        let block: Vec<u64> = acc
            .iter()
            .zip(&skip)
            .flat_map(|(a, s)| [a, s])
            .flatten()
            .copied()
            .collect();
        let run = |cancel: &CancelFlag, block: &[u64], loop_kind: u8| {
            let mut table = vec![0_u64; cap * desc.words()];
            let geometry = (cap, fill_threshold(cap), used_bits);
            let mut probe =
                fresh_probe(&mut table, &desc, cancel, geometry, CountCandidates::none());
            (probe.pbits, probe.depth, probe.sub) = (2, depth, sub);
            (probe.processed, probe.ops) = (1, 1);
            let flow = match (loop_kind, kw) {
                (0 | 1, _) => fold_count_rep_with(&mut probe, block, loop_kind == 1),
                (_, 2) => probe.visit_block_spec_pipelined::<2, 4, false>(block),
                (_, 4) => probe.visit_block_spec_pipelined::<4, 6, false>(block),
                (_, 5) => probe.visit_block_spec_pipelined::<5, 7, false>(block),
                (_, kw) => panic!("unsupported count/rep test key width {kw}"),
            };
            (flow.is_err(), probe.observed_n, table)
        };
        let fused = run(&cancelled, &block, 0);
        let prefix = run(&open, &block[..folded * desc.words()], 1);
        assert!(
            fused.0 && !prefix.0,
            "kw={kw} route={route_words} depth={depth}"
        );
        assert_eq!(
            (fused.1, &fused.2),
            (prefix.1, &prefix.2),
            "kw={kw} depth={depth}"
        );
        let scalar = run(&cancelled, &block, 1);
        assert!(
            scalar.0 && scalar.1 != fused.1,
            "scalar kw={kw} depth={depth}"
        );
        let pipelined = run(&cancelled, &block, 2);
        assert_eq!(
            (pipelined.0, pipelined.1, &pipelined.2),
            (true, fused.1, &fused.2),
            "pipelined kw={kw} depth={depth}"
        );
    }
}

/// Preclassified validity-tracked `Count` / sum / `AvgF64` folds must match
/// [`fold_record`] word-for-word across invalid slots, `null_seen`, invalid
/// destinations, moving-bit counts, and wrapping sums; other kinds keep
/// the generic fold.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn valid_adds_fold_matches_generic_fold() {
    let slots = [
        SlotKind::Count,
        SlotKind::SumI64,
        SlotKind::AvgF64,
        SlotKind::SumU64,
    ];
    let desc = RecordDesc::try_new(2, 2, &slots, Some(0), true).expect("q30 shape");
    let kind = FastFoldKind::from_desc(&desc);
    assert!(matches!(kind, FastFoldKind::ValidAdds { n: 4, .. }));
    let float = [SlotKind::Count, SlotKind::SumI64, SlotKind::SumF64];
    let float_desc = RecordDesc::try_new(1, 1, &float, Some(0), true).expect("float");
    assert!(matches!(
        FastFoldKind::from_desc(&float_desc),
        FastFoldKind::Generic
    ));
    let v_off = desc.validity.expect("validity");
    let sums = [-0.0_f64, 0.0, 2.5, -1e300, 1e300, 7.0, -3.25];
    let rec = |i: usize, valid: u64| {
        let mut r = vec![0_u64; desc.words()];
        r[..2].copy_from_slice(&[7, 9]);
        let offs: Vec<usize> = desc.slots.iter().map(|s| s.offset).collect();
        let i64w = u64::try_from(i).expect("small");
        r[offs[0]] = (i64w + 1) | if i.is_multiple_of(2) { MOVING_BIT } else { 0 };
        r[offs[1]] = u64::MAX - i64w;
        r[offs[2]] = sums[i % sums.len()].to_bits();
        r[offs[2] + 1] = i64w + 1;
        r[offs[3]] = u64::MAX / 2 + i64w;
        r[v_off] = valid;
        r
    };
    let masks = [0x0000, 0x0001, 0x0004, 0x0105, 0x000F, 0x010A, 0x000C];
    for (d, &dv) in masks.iter().enumerate() {
        for (s, &sv) in masks.iter().enumerate() {
            let src = rec(s, sv);
            let mut fast = rec(d + 3, dv);
            let mut generic = fast.clone();
            fold_probe_record(&desc, kind, &mut fast, &src).expect("fast");
            fold_record(&desc, &mut generic, &src).expect("generic");
            assert_eq!(fast, generic, "dst {dv:#x} src {sv:#x}");
        }
    }
    let avg = desc.slots[2].offset;
    let src = rec(7, 0x0004);
    let mut dst = rec(1, 0x0001);
    assert_eq!(src[avg], (-0.0_f64).to_bits());
    fold_probe_record(&desc, kind, &mut dst, &src).expect("signed zero");
    assert_eq!(dst[avg], (-0.0_f64).to_bits(), "invalid dst takes -0.0");
    assert_eq!(dst[v_off] & 0x0004, 0x0004);
}

/// Reduces `block` folded by the fused loop through its candidate list,
/// or by the scalar loop through the full-table scan, into a warm count
/// Top-2 heap, returning `(groups, threshold, sorted result words)`.
///
/// # Panics
///
/// Panics when probing or reducing fails, or when the fused candidate
/// list overflows.
fn count_rep_top_k(desc: &RecordDesc, block: &[u64], scalar: bool) -> (u64, u64, Vec<u64>) {
    let form = ResultForm::CountTopK {
        k: 2,
        count_slot: 0,
    };
    let plan = OwnerPlan {
        fold: FoldDesc::ordinary(desc.clone()),
        group_key: super::super::region::GroupKeyKind::Composite,
        groups: 64,
        rows: None,
        pbits: 1,
        result: form,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let (cancel, key_cmp) = (
        CancelFlag::new(CancellationToken::new()),
        plan.resolved_key_cmp(),
    );
    let (mut header, mut result) = (topk_header(0, 0), vec![0_u64; 64]);
    let (mut last_failure, mut cancel_ops) = (None, 0);
    let warm = count_rep_rows(desc.key_words, [(500, 3, 1), (501, 3, 2)].into_iter());
    let mut sink = ResultSink {
        header: &mut header,
        last_failure: &mut last_failure,
        cancel_ops: &mut cancel_ops,
        result: &mut result,
    };
    reduce_src_into_result(&plan, desc, &cancel, &key_cmp, &mut sink, &warm).expect("warm");
    let (cap, rw) = (64, desc.words());
    let mut words = vec![0_u64; cap * (rw + 1)];
    let (table, ids) = words.split_at_mut(cap * rw);
    let cand = CountCandidates::open(form, desc, sink.header, ids);
    let mut probe = fresh_probe(table, desc, &cancel, (cap, fill_threshold(cap), 0), cand);
    let flow = fold_count_rep_with(&mut probe, block, scalar);
    let cands = flow.map(|_| probe.cand.finish(probe.table_len));
    match (scalar, cands.expect("probe")) {
        (true, _) => {
            let src = &words[..cap * rw];
            reduce_src_into_result(&plan, desc, &cancel, &key_cmp, &mut sink, src)
        }
        (false, Some(c)) => {
            let table = &mut words[..cap * rw + c.ids];
            reduce_count_candidates(&plan, desc, &cancel, &key_cmp, &mut sink, table, c)
        }
        (false, None) => panic!("fused candidate list must stay complete"),
    }
    .expect("reduce");
    let cfg = CountTopConfig {
        desc,
        count_slot: 0,
        key_cmp: &key_cmp,
    };
    let mut poll = CancelPoll::with_flag(&cancel, 0);
    let len = header.len as usize;
    super::super::topk::sort_count_topk(&mut result, len, cfg, &mut poll).expect("sort");
    (header.groups, header.thr, result)
}

/// Candidate ids recorded by the fused loop reduce to the same final count
/// Top-K, threshold, and group total as scanning the scalar loop's table.
#[test]
fn fused_count_rep_candidates_match_scan_top_k() {
    for kw in [2_usize, 4, 5] {
        let desc = count_rep_desc(kw, kw);
        let rows = (0_u64..90).map(|i| (i % 17, 1 + i % 2, 300 - i));
        let block = count_rep_rows(kw, rows);
        let fused = count_rep_top_k(&desc, &block, false);
        assert_eq!(fused.0, 19, "two warm groups plus 17 folded groups");
        assert!(fused.1 > 3, "folded counts raise the warm threshold");
        assert_eq!(fused, count_rep_top_k(&desc, &block, true));
    }
}

#[test]
fn reduce_count_topk_thr_prunes_while_preserving_ties() {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    let plan = OwnerPlan {
        fold: FoldDesc::ordinary(desc.clone()),
        group_key: super::super::region::GroupKeyKind::UnsignedInt,
        groups: 16,
        rows: None,
        pbits: 1,
        result: ResultForm::CountTopK {
            k: 3,
            count_slot: 0,
        },
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    let cancel = CancelFlag::new(CancellationToken::new());
    let key_cmp = plan.resolved_key_cmp();
    let mut header = OwnerHeader {
        len: 0,
        n: 3,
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
    let mut last_failure = None;
    let mut cancel_ops = 0;
    let mut result = vec![0_u64; 32];
    let src = [
        10_u64, 5, // count 5
        20, 5, // tie count 5
        30, 1, // below thr
        0, 0, // vacant
        5, 5, // tie count 5, smaller key wins tie-break
        40, 2, // below thr
        50, 9, // beats count 5
    ];
    let mut sink = ResultSink {
        header: &mut header,
        last_failure: &mut last_failure,
        cancel_ops: &mut cancel_ops,
        result: &mut result,
    };
    reduce_src_into_result(&plan, &desc, &cancel, &key_cmp, &mut sink, &src).expect("reduce");
    assert_eq!(header.groups, 6);
    assert_eq!(header.len, 3);
    let mut poll = CancelPoll::with_flag(&cancel, 0);
    super::super::topk::sort_count_topk(
        &mut result,
        header.len as usize,
        CountTopConfig {
            desc: &desc,
            count_slot: 0,
            key_cmp: &key_cmp,
        },
        &mut poll,
    )
    .expect("sort");
    let base = super::super::region::OWNER_HDR_BYTES / 8;
    assert_eq!(
        &result[base..base + 6],
        &[50, 9, 5, 5, 10, 5],
        "top-k must keep 50(9), 5(5), 10(5) and drop 20(5) on ascending key tie-break"
    );
}

/// Builds a count Top-K owner header holding `len` records at threshold `thr`.
fn topk_header(len: u32, thr: u64) -> OwnerHeader {
    OwnerHeader {
        len,
        n: len,
        table_off: 0,
        worst: 0,
        round2_off: 0,
        resume: 0,
        total_bytes: 0,
        groups: 0,
        records: 0,
        thr,
        key_lo: i64::MAX,
        key_hi: i64::MIN,
    }
}

/// Folds `block` into a fresh `cap`-slot table followed by `room` candidate
/// words at threshold `thr`, returning the words and the finished list.
fn probe_candidates(
    desc: &RecordDesc,
    cap: usize,
    room: usize,
    thr: u64,
    block: &[u64],
) -> (Vec<u64>, Option<LeafCandidates>) {
    let cancel = CancelFlag::new(CancellationToken::new());
    let form = ResultForm::CountTopK {
        k: 1,
        count_slot: 0,
    };
    let mut words = vec![0_u64; cap * desc.words() + room];
    let (table, ids) = words.split_at_mut(cap * desc.words());
    let mut probe = TableProbe {
        table,
        desc,
        cancel: &cancel,
        cap,
        full_at: fill_threshold(cap),
        used_bits: 0,
        pbits: 0,
        depth: 0,
        sub: 0,
        pure_dedup: false,
        table_len: 0,
        observed_n: 0,
        filled: false,
        processed: 0,
        ops: 0,
        compact_2x4_blocks: 0,
        compact_2x4_records: 0,
        cand: CountCandidates::open(form, desc, &topk_header(1, thr), ids),
    };
    assert!(probe.visit_block(block).expect("probe").is_continue());
    let cands = probe.cand.finish(probe.table_len);
    (words, cands)
}

#[test]
fn candidates_record_each_threshold_crossing_once() {
    let desc = make_q18_test_desc(4);
    let rows: Vec<_> = [(7, 1), (7, 1), (7, 1), (7, 1), (9, 5), (9, 1), (11, 1)]
        .into_iter()
        .map(|(k, c)| (vec![k, 0, 0, 0], c, 0))
        .collect();
    let block = make_block_records(4, desc.words(), &rows);
    let cap = 64;
    let (words, cands) = probe_candidates(&desc, cap, cap, 3, &block);
    let cands = cands.expect("complete list");
    assert_eq!(cands, LeafCandidates { groups: 3, ids: 2 });
    let ids = &words[cap * desc.words()..][..cands.ids];
    let keys: BTreeSet<_> = ids
        .iter()
        .map(|&id| words[usize::try_from(id).expect("slot id") * desc.words()])
        .collect();
    assert_eq!(
        keys,
        BTreeSet::from([7, 9]),
        "each crossing key once; 11 stays below"
    );
}

#[test]
fn candidate_overflow_and_generic_layouts_fall_back_to_scan() {
    let desc = make_q18_test_desc(4);
    let rows = [(vec![1, 0, 0, 0], 5, 0), (vec![2, 0, 0, 0], 5, 0)];
    let block = make_block_records(4, desc.words(), &rows);
    assert_eq!(probe_candidates(&desc, 64, 1, 3, &block).1, None);
    assert!(probe_candidates(&desc, 64, 2, 3, &block).1.is_some());

    let wide = make_q18_test_desc(6);
    let rows = [(vec![1; 6], 5, 0)];
    let block = make_block_records(6, wide.words(), &rows);
    assert_eq!(probe_candidates(&wide, 64, 64, 3, &block).1, None);
}

#[test]
fn candidate_reduction_matches_scan_for_equal_ties_across_threshold_rises() {
    let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
    let plan = OwnerPlan {
        fold: FoldDesc::ordinary(desc.clone()),
        group_key: super::super::region::GroupKeyKind::UnsignedInt,
        groups: 16,
        rows: None,
        pbits: 1,
        result: ResultForm::CountTopK {
            k: 1,
            count_slot: 0,
        },
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: None,
    };
    // Deterministic key-0 tie-break: equal counts keep the smaller key regardless of visit order.
    let key_cmp = KeyTieCmp::uniform(super::super::topk::KeyWordOrder::SignedI64, Some(1));
    let cancel = CancelFlag::new(CancellationToken::new());
    let warm = [1_u64, 5];
    let leaf = [30_u64, 6, 0, 0, 31, 4, 32, 6];
    let run = |cands: Option<Vec<u64>>| {
        let (mut header, mut result) = (topk_header(0, 0), vec![0_u64; 64]);
        let (mut last_failure, mut cancel_ops) = (None, 0);
        let mut sink = ResultSink {
            header: &mut header,
            last_failure: &mut last_failure,
            cancel_ops: &mut cancel_ops,
            result: &mut result,
        };
        reduce_src_into_result(&plan, &desc, &cancel, &key_cmp, &mut sink, &warm).expect("warm");
        match cands {
            None => reduce_src_into_result(&plan, &desc, &cancel, &key_cmp, &mut sink, &leaf),
            Some(ids) => {
                let n = ids.len();
                let mut table = [&leaf[..], &ids].concat();
                let c = LeafCandidates { groups: 3, ids: n };
                reduce_count_candidates(&plan, &desc, &cancel, &key_cmp, &mut sink, &mut table, c)
            }
        }
        .expect("reduce");
        (header.groups, header.thr, result)
    };
    // 32 crossed before 30; the scan offers 30 first, so 30 must win the tie.
    let scan = run(None);
    assert_eq!(run(Some(vec![3, 0])), scan);
    let base = super::super::region::OWNER_HDR_BYTES / 8;
    assert_eq!(
        (scan.0, scan.1, &scan.2[base..base + 2]),
        (4, 6, &[30, 6][..])
    );
}

/// Returns a validity-tracked aggregate descriptor with `kw` key words
/// routing on the leading `route`: the Q30 shape `[Count sentinel][SumI64]
/// [AvgF64]`, or with `implicit` the Q27 shape `[AvgF64][Count]` plus an
/// implicit `Count` sentinel.
///
/// # Errors
///
/// Returns the descriptor validation error.
fn agg_desc(kw: usize, route: usize, implicit: bool) -> DataFusionResult<RecordDesc> {
    use SlotKind::{AvgF64, Count, SumI64};
    if implicit {
        RecordDesc::try_new(kw, route, &[AvgF64, Count], None, true)
    } else {
        RecordDesc::try_new(kw, route, &[Count, SumI64, AvgF64], Some(0), true)
    }
}

/// Returns a single-representative `COUNT(DISTINCT)` pair descriptor,
/// `[key; kw][MinCode][implicit Count]`, routing on its full key, with or
/// without a validity word (Q11's `4x6` identity and `5x8` nullable shapes).
///
/// # Errors
///
/// Returns the descriptor validation error.
fn pair_desc(kw: usize, validity: bool) -> DataFusionResult<RecordDesc> {
    RecordDesc::try_new(kw, kw, &[SlotKind::MinCode], None, validity)
}

/// Returns the Q30 and Q27 aggregate descriptors at one and two key words
/// and the Q11 distinct pair descriptors, each routing on its full key: the
/// shapes the `CountSumAvg`, `AvgCount`, `PairRep`, and `PairRepVal`
/// kernels admit. Count/representative layouts are covered by the
/// `count_rep` tests.
///
/// # Errors
///
/// Returns the descriptor validation error.
fn agg_descs() -> DataFusionResult<Vec<RecordDesc>> {
    let mut out = Vec::new();
    for kw in [1, 2] {
        for implicit in [false, true] {
            out.push(agg_desc(kw, kw, implicit)?);
        }
    }
    out.extend([pair_desc(4, false)?, pair_desc(5, true)?]);
    Ok(out)
}

/// Physical descriptor shape apart from routing: key words, record words,
/// `(kind, offset)` per slot, sentinel offset, validity offset, and whether
/// the sentinel is an implicit count.
type Shape = (
    usize,
    usize,
    Vec<(SlotKind, usize)>,
    usize,
    Option<usize>,
    bool,
);

/// Returns `desc`'s [`Shape`].
fn shape(desc: &RecordDesc) -> Shape {
    let slots = desc.slots.iter().map(|s| (s.kind, s.offset)).collect();
    let words = desc.words();
    let (sentinel, validity) = (desc.sentinel, desc.validity);
    (
        desc.key_words,
        words,
        slots,
        sentinel,
        validity,
        desc.implicit_count,
    )
}

/// Returns how many blocks kernel instance `id` folded, so far in this
/// process, for descriptors of shape `want` (or all shapes when `None`).
fn kernel_blocks(id: KernelId, want: Option<&Shape>) -> usize {
    let seen = FUSED_KERNELS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    seen.iter()
        .filter(|(i, d, _)| *i == id && want.is_none_or(|w| shape(d) == *w))
        .map(|(_, _, blocks)| blocks)
        .sum()
}

/// Returns every kernel instance and descriptor shape recorded so far.
fn kernels_seen() -> Vec<(KernelId, Shape)> {
    let seen = FUSED_KERNELS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    seen.iter().map(|(id, d, _)| (*id, shape(d))).collect()
}

/// Returns the kernel instance [`TableProbe::fold_admitted`] binds for
/// `desc`.
///
/// # Panics
///
/// Panics if no layout admits `desc`.
fn kernel_id(desc: &RecordDesc) -> KernelId {
    let Some(layout) = HitLayout::of(desc) else {
        panic!("no kernel admits {:?}", desc.slots);
    };
    (layout, desc.key_words, desc.words())
}

/// Folds `src` into `dst` through the aggregate kernel instance `desc`
/// selects, returning its layout, or `None` (leaving `dst` untouched) when
/// no `CountSumAvg` / `AvgCount` / `PairRep` / `PairRepVal` instance admits
/// `desc` or a record is not `desc.words()` long.
fn kernel_fold(desc: &RecordDesc, dst: &mut [u64], src: &[u64]) -> Option<HitLayout> {
    fn run<K: HitKernel, const KW: usize, const RW: usize>(
        dst: &mut [u64],
        src: &[u64],
    ) -> Option<HitLayout> {
        K::fold::<KW, RW>(dst.try_into().ok()?, src.try_into().ok()?);
        Some(K::LAYOUT)
    }
    match (HitLayout::of(desc)?, desc.key_words) {
        (HitLayout::CountSumAvg, 1) => run::<CountSumAvgHit, 1, 6>(dst, src),
        (HitLayout::CountSumAvg, 2) => run::<CountSumAvgHit, 2, 7>(dst, src),
        (HitLayout::AvgCount, 1) => run::<AvgCountHit, 1, 6>(dst, src),
        (HitLayout::AvgCount, 2) => run::<AvgCountHit, 2, 7>(dst, src),
        (HitLayout::PairRep, 4) => run::<PairRepHit, 4, 6>(dst, src),
        (HitLayout::PairRepVal, 5) => run::<PairRepValHit, 5, 8>(dst, src),
        _ => None,
    }
}

/// Encodes row `i` of key seed `k` under `desc`: sentinel counts of one to
/// three (moving bit on every seventh row), explicit counts that may be zero,
/// sums near `u64::MAX` that wrap, signed-zero and extreme `f64` average sums,
/// representatives that tie, differ in part or code, or are absent
/// (`MINCODE_NONE`), and, under a validity word, slots dropped on a rotating
/// pattern (NULL inputs) and `null_seen` on every fifth row.
///
/// # Panics
///
/// Panics if `desc` has more than five key words.
fn agg_row(desc: &RecordDesc, k: u64, i: u64) -> Vec<u64> {
    let mut r = vec![0_u64; desc.words()];
    let keys = [k, k ^ 0x5A, k.wrapping_mul(3), k + 7, k & 1];
    r[..desc.key_words].copy_from_slice(&keys[..desc.key_words]);
    let moving = if i.is_multiple_of(7) { MOVING_BIT } else { 0 };
    let sums = [-0.0_f64, 2.5, 1e308, -7.25];
    let v_off = desc.validity;
    for (j, slot) in desc.slots.iter().enumerate() {
        let o = slot.offset;
        match slot.kind {
            SlotKind::AvgF64 => {
                r[o] = sums[(i % 4) as usize].to_bits();
                r[o + 1] = i + 1;
            }
            SlotKind::Count if o == desc.sentinel => r[o] = (i % 3 + 1) | moving,
            SlotKind::Count => r[o] = (i % 4) | moving,
            SlotKind::MinCode if i.is_multiple_of(6) => r[o] = MINCODE_NONE,
            SlotKind::MinCode => r[o] = ((i % 4) << 32) | (i % 9),
            _ => r[o] = u64::MAX - i,
        }
        if let Some(v) = v_off.filter(|_| !(i + j as u64).is_multiple_of(4)) {
            r[v] |= 1 << j;
        }
    }
    if let Some(v) = v_off.filter(|_| i.is_multiple_of(5)) {
        r[v] |= 0x100;
    }
    r
}

/// Concatenates [`agg_row`] records for `(key seed, row)` pairs.
fn agg_block(desc: &RecordDesc, rows: impl Iterator<Item = (u64, u64)>) -> Vec<u64> {
    rows.flat_map(|(k, i)| agg_row(desc, k, i)).collect()
}

/// Observable state of one probe loop run.
#[derive(Debug, PartialEq)]
struct LoopRun {
    /// Whether the loop returned an error.
    err: bool,
    /// Whether the loop broke on a full table.
    brk: bool,
    /// The probe's `filled` flag.
    filled: bool,
    /// Live groups in the table.
    len: usize,
    /// Records inserted or folded.
    observed: usize,
    /// Probe steps taken.
    ops: usize,
    /// Count Top-K candidate ids, when the list stayed complete.
    ids: Option<Vec<u64>>,
    /// Final table words.
    table: Vec<u64>,
}

/// Folds `block` into a fresh `cap`-slot table with a count Top-K candidate
/// list at threshold `thr`, under route `(pbits, depth, sub)` and counters
/// starting at `start`, through `visit_block` (`kind == 0`), the scalar
/// loop (`1`, runtime width at one or two key words, fixed `4x6` / `5x8`
/// otherwise), or the generic loop (`2`).
///
/// # Panics
///
/// Panics if `desc` has three or more than five key words when `kind == 1`.
fn run_agg_loop(
    desc: &RecordDesc,
    cancel: &CancelFlag,
    (cap, full_at, used_bits, thr): (usize, usize, u32, u64),
    (pbits, depth, sub): (u8, u8, u64),
    start: usize,
    block: &[u64],
    kind: u8,
) -> LoopRun {
    let count_slot = usize::from(desc.implicit_count);
    let form = ResultForm::CountTopK { k: 1, count_slot };
    let rw = desc.words();
    let mut words = vec![0_u64; cap * (rw + 1)];
    let (table, ids) = words.split_at_mut(cap * rw);
    let cand = CountCandidates::open(form, desc, &topk_header(1, thr), ids);
    let mut probe = fresh_probe(table, desc, cancel, (cap, full_at, used_bits), cand);
    (probe.pbits, probe.depth, probe.sub) = (pbits, depth, sub);
    (probe.processed, probe.ops) = (start, start);
    let flow = match (kind, desc.key_words) {
        (0, _) => probe.visit_block(block),
        (1, 1) => probe.visit_block_spec::<1, 0, false>(block),
        (1, 2) => probe.visit_block_spec::<2, 0, false>(block),
        (1, 4) => probe.visit_block_spec::<4, 6, false>(block),
        (1, 5) => probe.visit_block_spec::<5, 8, false>(block),
        (1, _) => panic!("scalar reference covers 1, 2, 4, or 5 key words"),
        _ => probe.visit_block_generic(block),
    };
    let (len, observed, ops, filled) = (probe.table_len, probe.observed_n, probe.ops, probe.filled);
    let n_ids = probe.cand.finish(len).map(|c| c.ids);
    LoopRun {
        err: flow.is_err(),
        brk: matches!(flow, Ok(ControlFlow::Break(()))),
        filled,
        len,
        observed,
        ops,
        ids: n_ids.map(|n| words[cap * rw..][..n].to_vec()),
        table: words[..cap * rw].to_vec(),
    }
}

/// Runs `block` through the fused, scalar, and generic loops with
/// [`run_agg_loop`], asserting the fused run equals the scalar run and,
/// candidate list aside (the generic loop keeps none), the generic run.
/// Returns the fused run.
///
/// # Panics
///
/// Panics if the loops disagree.
fn assert_agg_loops_agree(
    desc: &RecordDesc,
    cancel: &CancelFlag,
    geometry: (usize, usize, u32, u64),
    route: (u8, u8, u64),
    start: usize,
    block: &[u64],
) -> LoopRun {
    let [fused, scalar, mut generic] =
        [0, 1, 2].map(|kind| run_agg_loop(desc, cancel, geometry, route, start, block, kind));
    assert_eq!(fused, scalar, "fused vs scalar {geometry:?} {route:?}");
    generic.ids.clone_from(&fused.ids);
    assert_eq!(fused, generic, "fused vs generic {geometry:?} {route:?}");
    fused
}

/// [`HitLayout::of`] admits exactly the Q30, Q27, and Q11 pair layouts
/// `try_new` builds (at any key width) and the count/representative layout,
/// and refuses group sentinels, other slot kinds or orders, an explicit Q27
/// or pair sentinel, a moved validity word or stride, and validity-free
/// sums.
///
/// # Errors
///
/// Returns a descriptor validation error.
///
/// # Panics
///
/// Panics if an admission decision differs.
#[test]
fn hit_layout_admits_exact_shapes_and_refuses_others() -> DataFusionResult<()> {
    use SlotKind::{AvgF64, Count, MaxCode, MinCode, MinI64, SumF64, SumI64, SumU64};
    for kw in [1, 2, 3] {
        let q30 = HitLayout::of(&agg_desc(kw, 1, false)?);
        assert_eq!(q30, Some(HitLayout::CountSumAvg), "kw={kw}");
        let q27 = HitLayout::of(&agg_desc(kw, 1, true)?);
        assert_eq!(q27, Some(HitLayout::AvgCount), "kw={kw}");
        let pair = HitLayout::of(&pair_desc(kw, false)?);
        assert_eq!(pair, Some(HitLayout::PairRep), "kw={kw}");
        let nullable = HitLayout::of(&pair_desc(kw, true)?);
        assert_eq!(nullable, Some(HitLayout::PairRepVal), "kw={kw}");
    }
    let rep = HitLayout::of(&count_rep_desc(5, 5));
    assert_eq!(rep, Some(HitLayout::CountRep));
    let mut grouped = agg_desc(1, 1, false)?;
    grouped.group_sentinel = true;
    let mut moved = agg_desc(1, 1, true)?;
    moved.validity = Some(4);
    let mut wide = agg_desc(2, 2, false)?;
    wide.words += 1;
    let mut wide_pair = pair_desc(4, false)?;
    wide_pair.words += 1;
    let try_new = |kinds: &[SlotKind], sentinel| RecordDesc::try_new(1, 1, kinds, sentinel, true);
    let refused = [
        grouped,
        moved,
        wide,
        wide_pair,
        try_new(&[MinCode, Count], Some(1))?,
        try_new(&[MaxCode], None)?,
        try_new(&[MinCode, MinCode], None)?,
        try_new(&[Count, SumI64, AvgF64, SumU64], Some(0))?,
        try_new(&[Count, SumU64, AvgF64], Some(0))?,
        try_new(&[Count, AvgF64, SumI64], Some(0))?,
        try_new(&[AvgF64, Count], Some(1))?,
        try_new(&[Count, SumF64], Some(0))?,
        try_new(&[Count, MinI64], Some(0))?,
        RecordDesc::try_new(1, 1, &[Count, SumI64], Some(0), false)?,
    ];
    for desc in &refused {
        assert_eq!(HitLayout::of(desc), None, "{:?}", shape(desc));
    }
    Ok(())
}

/// Each fixed-offset aggregate kernel matches [`fold_record`] word-for-word
/// for its admitted Q30, Q27, and Q11 pair descriptors across NULL (invalid)
/// source and destination slots, `null_seen`, moving-bit, zero, and
/// implicit-sentinel counts, wrapping sums, tied, lower, higher, and absent
/// representatives, and `AvgF64` states (`f64` sum plus `u64` count) that
/// open on `-0.0` or `1e308` and overflow to infinity.
///
/// # Errors
///
/// Returns a descriptor validation or generic fold error.
///
/// # Panics
///
/// Panics if a kernel is not selected or the folds differ.
#[test]
fn fused_kernels_match_generic_fold() -> DataFusionResult<()> {
    for desc in agg_descs()? {
        let layout = Some(kernel_id(&desc).0);
        for d in 0_u64..12 {
            for s in 0_u64..12 {
                let src = agg_row(&desc, 9, s);
                let mut fused = agg_row(&desc, 9, d + 2);
                let mut generic = fused.clone();
                assert_eq!(kernel_fold(&desc, &mut fused, &src), layout);
                fold_record(&desc, &mut generic, &src)?;
                assert_eq!(fused, generic, "{:?} dst {d} src {s}", shape(&desc));
            }
        }
    }
    let q27 = agg_desc(1, 1, true)?;
    let (mut fused, mut src) = (agg_row(&q27, 3, 1), agg_row(&q27, 3, 2));
    (fused[4], src[4], src[5]) = (5, MOVING_BIT | 4, 0b100);
    let mut generic = fused.clone();
    assert_eq!(
        kernel_fold(&q27, &mut fused, &src),
        Some(HitLayout::AvgCount)
    );
    fold_record(&q27, &mut generic, &src)?;
    assert_eq!(
        (fused[4], generic[4]),
        (8, 8),
        "sentinel adds its count less one"
    );
    Ok(())
}

/// The fused loop matches the scalar and generic loops word-for-word for
/// every admitted aggregate descriptor one record short of, at, and past
/// the ring length, with duplicate and distinct keys, when every key shares
/// home slot zero (`used_bits == 64`), and with an empty block, each run
/// through the descriptor's own kernel instance.
///
/// # Errors
///
/// Returns a descriptor validation error.
///
/// # Panics
///
/// Panics if the loops disagree or the kernel is not taken.
#[test]
fn fused_adds_probe_matches_scalar_across_ring_lengths_and_collisions() -> DataFusionResult<()> {
    let cancel = CancelFlag::new(CancellationToken::new());
    for desc in agg_descs()? {
        let (id, want) = (kernel_id(&desc), shape(&desc));
        for n in [
            0,
            1,
            PROBE_RING_LEN - 1,
            PROBE_RING_LEN,
            PROBE_RING_LEN + 1,
            31,
            32,
            33,
            49,
        ] {
            let n = n as u64;
            let dups = agg_block(&desc, (0..n).map(|i| (i % 7, i)));
            let distinct = agg_block(&desc, (0..n).map(|i| (i, i)));
            for block in [dups, distinct] {
                for used_bits in [0, 64] {
                    let geometry = (64, fill_threshold(64), used_bits, 3);
                    let before = kernel_blocks(id, Some(&want));
                    let run =
                        assert_agg_loops_agree(&desc, &cancel, geometry, (0, 0, 0), 0, &block);
                    assert!(!run.err && !run.brk && run.ids.is_some());
                    assert!(kernel_blocks(id, Some(&want)) > before, "{id:?} not taken");
                }
            }
        }
    }
    Ok(())
}

/// Tables that fill while the ring is seeded, mid-block, and on the last
/// record break at the same record and state as the scalar and generic
/// loops, and subdivided blocks at depths one and two over narrow and full
/// routing prefixes fold identically.
///
/// # Errors
///
/// Returns a descriptor validation error.
///
/// # Panics
///
/// Panics if the loops disagree.
#[test]
fn fused_adds_probe_matches_scalar_on_full_tables_and_splits() -> DataFusionResult<()> {
    let cancel = CancelFlag::new(CancellationToken::new());
    for desc in agg_descs()? {
        let block = agg_block(&desc, (0_u64..40).map(|i| (i, i)));
        for (full_at, brk) in [(5, true), (30, true), (40, false)] {
            for used_bits in [0, 64] {
                let geometry = (64, full_at, used_bits, 2);
                let run = assert_agg_loops_agree(&desc, &cancel, geometry, (0, 0, 0), 0, &block);
                assert_eq!((run.brk, run.filled, run.len), (brk, brk, full_at));
            }
        }
    }
    for (kw, route_words) in [(1, 1), (2, 1), (2, 2)] {
        for implicit in [false, true] {
            let desc = agg_desc(kw, route_words, implicit)?;
            let block = agg_block(&desc, (0_u64..70).map(|i| (i % 23, i)));
            for (depth, sub) in [(1_u8, 0), (1, 3), (2, 7), (2, 41)] {
                let geometry = (32, fill_threshold(32), 2 + 3 * u32::from(depth), 2);
                let route = (2, depth, sub);
                let run = assert_agg_loops_agree(&desc, &cancel, geometry, route, 0, &block);
                assert!(run.len < 23, "routing drops other sub-partitions");
            }
        }
    }
    Ok(())
}

/// Cancellation observed while seeding the ring, or mid-way through a long
/// collision chain, stops the fused loop with the same error, probe steps,
/// and table state as the scalar and generic loops.
///
/// # Errors
///
/// Returns a descriptor validation error.
///
/// # Panics
///
/// Panics if a loop does not fail or the loops disagree.
#[test]
fn fused_adds_cancellation_matches_scalar_loop() -> DataFusionResult<()> {
    let token = CancellationToken::new();
    token.cancel();
    let cancel = CancelFlag::new(token);
    for desc in agg_descs()? {
        let block = agg_block(&desc, (0_u64..60).map(|i| (i, i)));
        let geometry = (256, fill_threshold(256), 64, 2);
        let seeded = assert_agg_loops_agree(&desc, &cancel, geometry, (0, 0, 0), 0, &block);
        assert!(
            seeded.err && seeded.len == 0,
            "first poll cancels before any fold"
        );
        let chain = assert_agg_loops_agree(&desc, &cancel, geometry, (0, 0, 0), 1, &block);
        assert!(chain.err && chain.ops == CANCEL_POLL_INTERVAL);
        assert!(
            chain.len > 0 && chain.len < 60,
            "stops inside the chain walk"
        );
    }
    Ok(())
}

/// A Q30, Q27, or Q11 pair layout whose 64-slot owner table saturates
/// (`TableFull`) recovers through the real owner boundary: the fold
/// subdivides, a sub-partition saturates and subdivides again, every level
/// replays the partition through the fused kernel, and the emitted runs hold
/// each of the 2,000 keys once, equal word-for-word to the generic fold of
/// its records in input order.
///
/// # Errors
///
/// Returns a descriptor, region, fold, or generic fold error.
///
/// # Panics
///
/// Panics if recovery is not recursive, skips the kernel, or diverges.
#[test]
fn saturated_fused_aggregate_owner_recovers_exact_groups() -> DataFusionResult<()> {
    use std::sync::{Arc, Mutex, PoisonError};

    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use crate::engine::distinct::InMemoryPartitionInput;
    use crate::engine::owner::{OwnerFold, owned_result_records};
    use crate::engine::region::{GroupKeyKind, OwnerRegion, TABLE_HDR_BYTES};
    use crate::resources::memory::TrackedReservation;

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
    let descs = [agg_desc(1, 1, false)?, agg_desc(1, 1, true)?];
    for desc in descs
        .into_iter()
        .chain([pair_desc(4, false)?, pair_desc(5, true)?])
    {
        let (rw, id, want_shape) = (desc.words(), kernel_id(&desc), shape(&desc));
        let block = agg_block(&desc, (0_u64..6_000).map(|i| (i % 2_000, i)));
        let mut want: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        for rec in block.chunks_exact(rw) {
            match want.get_mut(&rec[0]) {
                Some(dst) => fold_record(&desc, dst, rec)?,
                None => drop(want.insert(rec[0], rec.to_vec())),
            }
        }
        let plan = OwnerPlan {
            fold: FoldDesc::ordinary(desc.clone()),
            group_key: GroupKeyKind::SignedInt,
            groups: 2_000,
            rows: None,
            pbits: 6,
            result: ResultForm::Runs,
            dense: None,
            owners: 1,
            table_cap_override: Some(TABLE_HDR_BYTES + 64 * rw * 8),
            key_cmp: None,
        };
        let reservation = TrackedReservation::new("probe_split", &pool);
        let region = OwnerRegion::try_open(reservation, 1 << 20, &plan)?;
        let mut input = InMemoryPartitionInput::new(rw);
        input.push_block(0, block);
        let mut fold = OwnerFold::try_open(plan, region, CancellationToken::new())?;
        let depths = Arc::new(Mutex::new(BTreeSet::new()));
        let log = Arc::clone(&depths);
        fold.set_sub_observer(move |_, _, depth, _| {
            log.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(depth);
        });
        let before = kernel_blocks(id, Some(&want_shape));
        fold.fold_partition(0, &input)?;
        let out = fold.finish()?;
        let (words, _) = owned_result_records(out.words(), ResultForm::Runs, rw);
        let got: BTreeMap<u64, Vec<u64>> =
            words.chunks_exact(rw).map(|r| (r[0], r.to_vec())).collect();
        assert_eq!(got.len() * rw, words.len(), "a key was emitted twice");
        assert_eq!(got, want, "{id:?} recovered groups diverge");
        let depths = depths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(depths.len() >= 2, "{id:?} split only at depths {depths:?}");
        assert!(
            kernel_blocks(id, Some(&want_shape)) > before,
            "{id:?} not taken"
        );
    }
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Writes each batch of `files` as one Vortex file in an in-memory store and
/// registers them as table `t` of a two-partition session.
///
/// # Errors
///
/// Returns a Vortex conversion or write, object store, or table registration
/// error.
///
/// # Panics
///
/// Panics if `files` is empty: the table schema is `files[0]`'s.
async fn vortex_table(
    files: &[arrow::record_batch::RecordBatch],
) -> DataFusionResult<datafusion::prelude::SessionContext> {
    use std::sync::Arc;

    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use object_store::{ObjectStore, ObjectStoreExt as _};
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;

    let ext = |e: vortex::error::VortexError| DataFusionError::External(Box::new(e));
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    for (idx, batch) in files.iter().enumerate() {
        let array = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .map_err(ext)?;
        let mut buf = Vec::new();
        let stream = array.to_array_stream();
        session
            .write_options()
            .write(&mut buf, stream)
            .await
            .map_err(ext)?;
        let path = object_store::path::Path::from(format!("probe/part-{idx}.vortex"));
        store.put(&path, bytes::Bytes::from(buf).into()).await?;
    }
    let runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new().build_arc()?;
    let url =
        url::Url::parse("memory://probe/").map_err(|e| DataFusionError::External(e.into()))?;
    runtime.register_object_store(&url, store);
    let config = datafusion::prelude::SessionConfig::new().with_target_partitions(2);
    let ctx = datafusion::prelude::SessionContext::new_with_config_rt(config, runtime);
    let format = Arc::new(vortex_datafusion::VortexFormat::new(session));
    let options = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = ListingTableUrl::parse("memory://probe/probe/")?;
    let config = ListingTableConfig::new(table_url)
        .with_listing_options(options)
        .with_schema(files[0].schema());
    ctx.register_table("t", Arc::new(ListingTable::try_new(config)?))?;
    Ok(ctx)
}

/// Runs `sql` through the fused plan and DataFusion's reference plan,
/// asserting equal rows (order-insensitive) and that kernel instance `id`
/// folded at least one block of shape `want` (when `Some`), or zero blocks
/// across all descriptor shapes (when `None`). Returns the result row count.
///
/// # Errors
///
/// Returns a planning, execution, or formatting error.
///
/// # Panics
///
/// Panics if the rows differ or kernel activation disagrees with `want`.
async fn assert_fused_sql(
    ctx: &datafusion::prelude::SessionContext,
    sql: &str,
    id: KernelId,
    want: Option<&Shape>,
) -> DataFusionResult<usize> {
    use datafusion::physical_plan::collect;

    let lines = |batches: &[arrow::record_batch::RecordBatch]| -> DataFusionResult<Vec<String>> {
        let text = arrow::util::pretty::pretty_format_batches(batches)?.to_string();
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        lines.sort();
        Ok(lines)
    };
    let plan = ctx.sql(sql).await?.create_physical_plan().await?;
    let before = kernel_blocks(id, want);
    let got = collect(crate::fused::fuse_vortex_plans(plan), ctx.task_ctx()).await?;
    let folded = kernel_blocks(id, want) - before;
    let reference = ctx.sql(sql).await?.create_physical_plan().await?;
    let want_rows = collect(reference, ctx.task_ctx()).await?;
    assert_eq!(lines(&got)?, lines(&want_rows)?, "{sql}");
    match want {
        Some(w) => assert!(
            folded > 0,
            "{sql}: {id:?} never folded {w:?}; ran {:?}",
            kernels_seen()
        ),
        None => assert_eq!(
            folded,
            0,
            "{sql}: {id:?} unexpectedly folded; ran {:?}",
            kernels_seen()
        ),
    }
    Ok(got
        .iter()
        .map(arrow::record_batch::RecordBatch::num_rows)
        .sum())
}

/// Builds a hits-shaped file: group `g < 30` holds `g + 1` rows with a
/// non-empty phrase (so counts never tie), plus three empty-phrase rows;
/// `event_time` is a Unix second whose minute varies by group, and
/// `is_refresh` and `resolution_width` carry NULLs.
///
/// # Errors
///
/// Returns the batch construction error.
fn hits_file() -> DataFusionResult<arrow::record_batch::RecordBatch> {
    use std::sync::Arc;

    use arrow::array::{Int16Array, Int32Array, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};

    let rows: Vec<(i64, i64)> = (0..30)
        .flat_map(|g| (0..=g).map(move |r| (g, r)))
        .chain((0..3).map(|r| (-1, r)))
        .collect();
    let col = |f: fn(i64, i64) -> i64| rows.iter().map(move |&(g, r)| f(g, r));
    let small = |v: i64| i16::try_from(v).unwrap_or(i16::MAX);
    let int = |v: i64| i32::try_from(v).unwrap_or(i32::MAX);
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("event_time", DataType::Int32, false),
        Field::new("search_engine_id", DataType::Int16, false),
        Field::new("client_ip", DataType::Int32, false),
        Field::new("is_refresh", DataType::Int16, true),
        Field::new("resolution_width", DataType::Int16, true),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    let columns: Vec<arrow::array::ArrayRef> = vec![
        Arc::new(Int64Array::from_iter_values(col(|g, _| g * 1_000_000_007))),
        Arc::new(Int32Array::from_iter_values(
            col(|g, r| 1_700_000_000 + g * 420 + r % 2).map(int),
        )),
        Arc::new(Int16Array::from_iter_values(col(|g, _| g % 4).map(small))),
        Arc::new(Int32Array::from_iter_values(
            col(|g, _| g * 7_919 - 70_000).map(int),
        )),
        Arc::new(Int16Array::from_iter(
            col(|_, r| r).map(|r| (r % 5 != 4).then(|| small(r % 3))),
        )),
        Arc::new(Int16Array::from_iter(
            col(|g, r| g * 40 + r).map(|v| (v % 7 != 3).then(|| small(v))),
        )),
        Arc::new(StringArray::from_iter_values(col(|g, _| g).map(|g| {
            if g < 0 {
                String::new()
            } else {
                format!("q{}", g % 3)
            }
        }))),
    ];
    Ok(arrow::record_batch::RecordBatch::try_new(schema, columns)?)
}

/// Q30 (`1x6`) and Q31 (`2x7`) select `CountSumAvg`; packed narrow (`3x5`),
/// exact 64-bit Q16 (`4x6`), and packed Q18 (`4x6`) select `CountRep`,
/// matching DataFusion's rows.
///
/// # Errors
///
/// Returns a fixture, planning, or execution error.
///
/// # Panics
///
/// Panics if rows differ or a query does not run its exact kernel.
#[tokio::test]
async fn hits_shapes_select_exact_fused_kernels_and_match_datafusion() -> DataFusionResult<()> {
    use HitLayout::{CountRep, CountSumAvg};
    use SlotKind::{AvgF64, Count, MinCode, SumI64};

    let ctx = vortex_table(&[hits_file()?, hits_file()?]).await?;
    let q30 = |keys: &str| {
        format!(
            "SELECT {keys}, COUNT(*) AS c, SUM(is_refresh), AVG(resolution_width) FROM t \
             WHERE search_phrase <> '' GROUP BY {keys} ORDER BY c DESC LIMIT 10"
        )
    };
    let q_narrow = "SELECT search_engine_id, search_phrase, COUNT(*) FROM t \
                    GROUP BY search_engine_id, search_phrase ORDER BY COUNT(*) DESC LIMIT 10";
    let q16 = "SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase \
               ORDER BY COUNT(*) DESC LIMIT 10";
    let q18 = "SELECT user_id, extract(minute FROM to_timestamp_seconds(event_time)) AS m, \
               search_phrase, COUNT(*) FROM t GROUP BY user_id, m, search_phrase \
               ORDER BY COUNT(*) DESC LIMIT 10";
    let q30_slots = |kw| vec![(Count, kw), (SumI64, kw + 1), (AvgF64, kw + 2)];
    let cases: [(String, KernelId, Shape); 5] = [
        (
            q30("search_engine_id, client_ip"),
            (CountSumAvg, 1, 6),
            (1, 6, q30_slots(1), 1, Some(5), false),
        ),
        (
            q30("user_id, client_ip"),
            (CountSumAvg, 2, 7),
            (2, 7, q30_slots(2), 2, Some(6), false),
        ),
        (
            q_narrow.to_owned(),
            (CountRep, 3, 5),
            (3, 5, vec![(Count, 3), (MinCode, 4)], 3, None, false),
        ),
        (
            q16.to_owned(),
            (CountRep, 4, 6),
            (4, 6, vec![(Count, 4), (MinCode, 5)], 4, None, false),
        ),
        (
            q18.to_owned(),
            (CountRep, 4, 6),
            (4, 6, vec![(Count, 4), (MinCode, 5)], 4, None, false),
        ),
    ];
    let compact_before = kernel_blocks((CountRep, 2, 4), None);
    for (sql, id, want) in &cases {
        assert!(
            assert_fused_sql(&ctx, sql, *id, Some(want)).await? > 0,
            "{sql}"
        );
    }
    assert_eq!(kernel_blocks((CountRep, 2, 4), None), compact_before);
    Ok(())
}

/// Dictionary-backed `url` grouping (`SELECT url, COUNT(*)` and constant
/// `SELECT 1, url, COUNT(*)`) runs `(CountRep, 2, 4)` with DataFusion parity;
/// `COUNT(url)` and non-`2x4` or pure-dedup shapes never select it.
///
/// # Errors
///
/// Returns a fixture, descriptor, planning, or execution error.
///
/// # Panics
///
/// Panics if rows differ, `2x4` is missed, or a negative control hits `2x4`.
#[tokio::test]
async fn compact_url_count_selects_2x4_kernel_and_matches_datafusion() -> DataFusionResult<()> {
    use HitLayout::CountRep;
    use SlotKind::{Count, MinCode, SumI64};
    use arrow::array::{RecordBatch, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};

    let urls: Vec<Option<String>> = (0..18)
        .flat_map(|g| (0..=(g * 2)).map(move |_| Some(format!("https://ex.test/p{g}"))))
        .chain((0..4).map(|_| Some(String::new())))
        .chain((0..2).map(|_| None))
        .collect();
    let schema = std::sync::Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let batch = RecordBatch::try_new(schema, vec![std::sync::Arc::new(StringArray::from(urls))])?;
    let ctx = vortex_table(&[batch.clone(), batch]).await?;
    let (id, want) = (
        (CountRep, 2, 4),
        (2, 4, vec![(Count, 2), (MinCode, 3)], 2, None, false),
    );
    for sql in [
        "SELECT url, COUNT(*) AS c FROM t GROUP BY url ORDER BY c DESC LIMIT 10",
        "SELECT 1, url, COUNT(*) AS c FROM t GROUP BY 1, url ORDER BY c DESC LIMIT 10",
    ] {
        assert_eq!(
            assert_fused_sql(&ctx, sql, id, Some(&want)).await?,
            10,
            "{sql}"
        );
    }
    let nn = "SELECT url, COUNT(url) AS c FROM t GROUP BY url ORDER BY c DESC LIMIT 10";
    assert_eq!(assert_fused_sql(&ctx, nn, id, None).await?, 10, "{nn}");
    let before = kernel_blocks(id, None);
    let mut wide_2x5 = count_rep_desc(2, 2);
    wide_2x5.words += 1;
    let mk = |s: &[SlotKind], sen, v| RecordDesc::try_new(2, 2, s, sen, v);
    let refused = [
        (false, mk(&[Count, MinCode], Some(0), true)?),
        (false, mk(&[Count, SumI64], Some(0), false)?),
        (false, pair_desc(2, false)?),
        (false, wide_2x5),
        (false, count_rep_desc(4, 4)),
        (false, count_rep_desc(5, 5)),
        (false, pair_desc(4, false)?),
        (false, pair_desc(5, true)?),
        (true, count_rep_desc(2, 2)),
    ];
    let cancel = CancelFlag::new(CancellationToken::new());
    for (pure_dedup, desc) in &refused {
        let mut table = vec![0_u64; 16 * desc.words()];
        let mut probe = fresh_probe(
            &mut table,
            desc,
            &cancel,
            (16, 12, 0),
            CountCandidates::none(),
        );
        probe.pure_dedup = *pure_dedup;
        assert!(probe.visit_block(&vec![0_u64; desc.words()])?.is_continue());
    }
    assert_eq!(kernel_blocks(id, None), before, "negative control hit 2x4");
    Ok(())
}

/// Q27 as written (`AVG(octet_length(url))`, `COUNT(*)`, `HAVING COUNT(*) >
/// 100000`), filtered and unfiltered over empty and NULL URLs, selects the
/// `AvgCount` kernel for its implicit-sentinel `1x6` shape and returns
/// DataFusion's rows: two counters clear the threshold, one with 90,000
/// rows and eight small ones do not.
///
/// # Errors
///
/// Returns a fixture, planning, or execution error.
///
/// # Panics
///
/// Panics if rows differ or the query does not run its exact kernel.
#[tokio::test]
async fn q27_selects_implicit_count_kernel_and_matches_datafusion() -> DataFusionResult<()> {
    use std::sync::Arc;

    use SlotKind::{AvgF64, Count};
    use arrow::array::{Int32Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};

    let urls = [
        "https://a.example/",
        "http://bb/",
        "https://ccc.example/path?q=1",
    ];
    let rows = 0..338_000_usize;
    let url = |i: usize| match i {
        _ if i.is_multiple_of(89) => None,
        _ if i.is_multiple_of(97) => Some(String::new()),
        _ => Some(urls[(i / 5) % urls.len()].to_owned()),
    };
    let counter = |i: usize| match i {
        _ if i < 240_000 => i % 2,
        _ if i < 330_000 => 2,
        _ => 3 + i % 8,
    };
    let counter = |i: usize| i32::try_from(counter(i)).unwrap_or(i32::MAX);
    let schema = Arc::new(Schema::new(vec![
        Field::new("counter_id", DataType::Int32, false),
        Field::new("url", DataType::Utf8, true),
    ]));
    let columns: Vec<arrow::array::ArrayRef> = vec![
        Arc::new(Int32Array::from_iter_values(rows.clone().map(counter))),
        Arc::new(StringArray::from_iter(rows.map(url))),
    ];
    let file = arrow::record_batch::RecordBatch::try_new(schema, columns)?;
    let ctx = vortex_table(&[file]).await?;
    let slots = vec![(AvgF64, 1), (Count, 3), (Count, 4)];
    let want: Shape = (1, 6, slots, 4, Some(5), true);
    for filter in ["WHERE url <> ''", ""] {
        let sql = format!(
            "SELECT counter_id, AVG(octet_length(url)) AS l, COUNT(*) AS c FROM t {filter} \
             GROUP BY counter_id HAVING COUNT(*) > 100000 ORDER BY l DESC LIMIT 25"
        );
        let rows = assert_fused_sql(&ctx, &sql, (HitLayout::AvgCount, 1, 6), Some(&want)).await?;
        assert_eq!(rows, 2, "{sql}");
    }
    Ok(())
}

/// ClickBench Q11 on its real schema (nullable `Int32` `MobilePhone`, `Utf8`
/// `MobilePhoneModel`, `Int64` `UserID`) over two skewed files, filtered by
/// `MobilePhoneModel <> ''` and unfiltered, selects the `PairRep` kernel on
/// the `4x6` identity image when per-file statistics prove zero NULLs
/// (declared non-nullable, or nullable holding none) and the `PairRepVal`
/// kernel on the `5x8` image when NULL phones, models, and users exist, and
/// returns DataFusion's rows.
///
/// # Errors
///
/// Returns a fixture, planning, or execution error.
///
/// # Panics
///
/// Panics if rows differ or a query does not run its exact kernel.
#[tokio::test]
async fn q11_distinct_pairs_select_pair_kernels_and_match_datafusion() -> DataFusionResult<()> {
    use std::sync::Arc;

    use arrow::datatypes::{DataType, Field, Schema};

    let file = |nullable: bool, nulls: bool, rows: std::ops::Range<i64>| {
        let schema = Arc::new(Schema::new(vec![
            Field::new("MobilePhone", DataType::Int32, nullable),
            Field::new("MobilePhoneModel", DataType::Utf8, nullable),
            Field::new("UserID", DataType::Int64, nullable),
        ]));
        arrow::record_batch::RecordBatch::try_new(schema, q11_columns(nulls, rows))
    };
    let (identity, nullable) = q11_pair_kernels();
    let cases = [
        ((false, false), identity.clone()),
        ((true, false), identity),
        ((true, true), nullable),
    ];
    let compact_before = kernel_blocks((HitLayout::CountRep, 2, 4), None);
    for ((schema_nullable, nulls), (id, want)) in cases {
        let part = |rows| file(schema_nullable, nulls, rows);
        let ctx = vortex_table(&[part(0..9_000)?, part(9_000..9_400)?]).await?;
        for filter in [r#"WHERE "MobilePhoneModel" <> ''"#, ""] {
            let sql = format!(
                r#"SELECT "MobilePhone", "MobilePhoneModel", COUNT(DISTINCT "UserID") AS u
                   FROM t {filter} GROUP BY "MobilePhone", "MobilePhoneModel"
                   ORDER BY u DESC, "MobilePhone", "MobilePhoneModel" LIMIT 10"#
            );
            assert_eq!(
                assert_fused_sql(&ctx, &sql, id, Some(&want)).await?,
                10,
                "{sql}"
            );
        }
    }
    assert_eq!(
        kernel_blocks((HitLayout::CountRep, 2, 4), None),
        compact_before
    );
    Ok(())
}

/// Q11's two `COUNT(DISTINCT)` pair kernels with their descriptor shapes:
/// the proven non-null `PairRep` `4x6` identity and the nullable
/// `PairRepVal` `5x8` image.
fn q11_pair_kernels() -> ((KernelId, Shape), (KernelId, Shape)) {
    use SlotKind::{Count, MinCode};

    let pair = |kw: usize, validity: Option<usize>| -> Shape {
        let words = kw + 2 + usize::from(validity.is_some());
        (
            kw,
            words,
            vec![(MinCode, kw), (Count, kw + 1)],
            kw + 1,
            validity,
            true,
        )
    };
    (
        ((HitLayout::PairRep, 4, 6), pair(4, None)),
        ((HitLayout::PairRepVal, 5, 8), pair(5, Some(7))),
    )
}

/// Returns `n` `gw`-word group keys whose route hash lands in partition `1`
/// and sub-path `sub` at `depth` below `pbits`: the keys one routed leaf
/// holds, all sharing their `pbits + 3 * depth` leading route-hash bits.
fn routed_leaf_groups(gw: usize, n: usize, (pbits, depth, sub): (u32, u32, u64)) -> Vec<Vec<u64>> {
    let mut x = 0_u64;
    let mut next = move || {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let z = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z ^ (z >> 31)
    };
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let g: Vec<u64> = (0..gw).map(|_| next()).collect();
        let h = KeyHash::of(&g);
        if h.partition(pbits) == 1 && h.sub(pbits, depth) == sub {
            out.push(g);
        }
    }
    out
}

/// Folds `pairs` through [`fold_pairs_direct_to_acc`] into a fresh
/// `acc_cap`-slot accumulator table for a leaf whose routing consumed
/// `used_bits`, returning each live `key -> tag-0 distinct count` and the
/// longest circular run of occupied slots (the worst linear-probe chain,
/// joining the trailing run to the leading one so wrapped clusters count).
///
/// # Errors
///
/// Returns a plan error when `fold` is not a distinct fold, or a fold error.
///
/// # Panics
///
/// Panics if the fold reports the table full.
fn direct_fold_counts(
    fold: &FoldDesc,
    pairs: &[u64],
    acc_cap: usize,
    used_bits: u32,
) -> DataFusionResult<(BTreeMap<Vec<u64>, u64>, usize)> {
    let distinct = fold
        .distinct
        .as_ref()
        .ok_or_else(|| DataFusionError::Plan("no distinct".to_owned()))?;
    let acc = &fold.accumulator;
    let mut table = vec![0; acc_cap * acc.words()];
    let cap = pairs.len() / fold.record.words();
    let cancel = CancelFlag::new(CancellationToken::new());
    assert!(fold_pairs_direct_to_acc(
        fold, distinct, pairs, cap, &mut table, used_bits, &cancel
    )?);
    let live = |i: usize| table[i * acc.words() + acc.sentinel()] != 0;
    let start = (0..acc_cap).find(|&i| !live(i)).unwrap_or(0);
    let (mut run, mut longest) = (0, 0);
    for i in 0..acc_cap {
        run = if live((start + i) % acc_cap) {
            run + 1
        } else {
            0
        };
        longest = longest.max(run);
    }
    let counts = table
        .chunks_exact(acc.words())
        .filter(|slot| slot[acc.sentinel()] != 0)
        .map(|slot| (slot[..acc.key_words].to_vec(), slot[acc.key_words + 1]))
        .collect();
    Ok((counts, longest))
}

/// Builds the two-round distinct fold of `gw` group words and one argument
/// word, with a pair flags word (NULL argument bit `1`) when `nullable`,
/// keying the accumulator on its first `acc_kw` projected words.
///
/// # Errors
///
/// Returns a descriptor error for an invalid layout.
fn direct_fold_desc(gw: usize, nullable: bool, acc_kw: usize) -> DataFusionResult<FoldDesc> {
    let flags = usize::from(nullable);
    let pair = RecordDesc::try_new(gw + 1 + flags, gw, &[], None, false)?;
    let slots = [SlotKind::Count, SlotKind::Count];
    let acc = RecordDesc::try_new(acc_kw, acc_kw, &slots, Some(0), false)?;
    let distinct = DistinctDesc {
        group_words: gw,
        argument_words: 1,
        tags: 1,
        flags_word: nullable.then_some(gw + 1),
        null_argument_bit: nullable.then_some(1),
        count_slots: std::sync::Arc::from([1]),
    };
    FoldDesc::try_distinct(pair, acc, distinct)
}

/// Pair records for `groups`, each carrying two distinct arguments and one
/// NULL argument (flags NULL bit `1`), in the nullable [`direct_fold_desc`]
/// layout.
fn null_flag_pairs(groups: &[Vec<u64>]) -> Vec<u64> {
    groups
        .iter()
        .flat_map(|g| {
            [(5, 0), (6, 0), (0, 0b10)]
                .into_iter()
                .flat_map(move |(a, f)| g.iter().copied().chain([a, f, 1]))
        })
        .collect()
}

/// Identity layouts (proven non-null integer or Q13 string-fingerprint
/// groups) hash the accumulator key to the very route hash that partitioning
/// and nested subdivision consumed, so direct reduction homes below those
/// bits: a leaf whose keys share them still spreads across the table instead
/// of piling into one linear-probe cluster, and counts stay exact at every
/// depth. At the exhausted 63- and 64-bit route boundaries homing remixes
/// the whole hash, so probe runs stay bounded there too.
///
/// # Errors
///
/// Returns a descriptor or fold error.
///
/// # Panics
///
/// Panics if homing ignores the consumed bits, a probe run exceeds the
/// bound, or a count differs from the reference.
#[test]
fn direct_acc_identity_homes_skip_consumed_route_bits() -> DataFusionResult<()> {
    for gw in [1_usize, 2] {
        let fold = direct_fold_desc(gw, false, gw)?;
        let distinct = fold
            .distinct
            .as_ref()
            .ok_or_else(|| DataFusionError::Plan("d".to_owned()))?;
        for route @ (pbits, depth, _) in [(6, 0, 0), (3, 2, 0b101_011)] {
            let used = pbits + 3 * depth;
            assert_eq!(
                acc_home_used_bits(&fold.record, &fold.accumulator, distinct, used),
                used
            );
            let groups = routed_leaf_groups(gw, 400, route);
            let pairs: Vec<u64> = groups
                .iter()
                .flat_map(|g| (0..2).flat_map(move |a| g.iter().copied().chain([a, 1])))
                .collect();
            let want: BTreeMap<Vec<u64>, u64> = groups.into_iter().map(|g| (g, 2)).collect();
            let (counts, longest) = direct_fold_counts(&fold, &pairs, 1024, used)?;
            assert!(
                longest < 48,
                "gw={gw} used={used} longest probe run {longest}"
            );
            assert_eq!(counts, want, "gw={gw} used={used}");
            for exhausted in [63, 64] {
                let (counts, longest) = direct_fold_counts(&fold, &pairs, 1024, exhausted)?;
                assert!(
                    longest < 48,
                    "gw={gw} used={exhausted} longest run {longest}"
                );
                assert_eq!(counts, want, "gw={gw} used={exhausted}");
            }
        }
    }
    let partial = RecordDesc::try_new(3, 1, &[], None, false)?;
    let fold = direct_fold_desc(2, false, 2)?;
    let distinct = fold
        .distinct
        .as_ref()
        .ok_or_else(|| DataFusionError::Plan("d".to_owned()))?;
    assert_eq!(
        acc_home_used_bits(&partial, &fold.accumulator, distinct, 9),
        0
    );
    Ok(())
}

/// Nullable layouts key the accumulator on the group words plus the carried
/// flags word, an image independent of the group-word route hash, so direct
/// reduction skips no bits and a routed leaf still spreads; NULL arguments
/// open their group without counting.
///
/// # Errors
///
/// Returns a descriptor or fold error.
///
/// # Panics
///
/// Panics if homing skips bits, a probe run exceeds the bound, or a count
/// differs from the reference.
#[test]
fn direct_acc_nullable_homes_on_independent_hash() -> DataFusionResult<()> {
    for gw in [1_usize, 2] {
        let fold = direct_fold_desc(gw, true, gw + 1)?;
        let distinct = fold
            .distinct
            .as_ref()
            .ok_or_else(|| DataFusionError::Plan("d".to_owned()))?;
        assert_eq!(
            acc_home_used_bits(&fold.record, &fold.accumulator, distinct, 9),
            0
        );
        let groups = routed_leaf_groups(gw, 400, (3, 2, 0b101_011));
        let pairs = null_flag_pairs(&groups);
        let want: BTreeMap<Vec<u64>, u64> = groups
            .into_iter()
            .map(|g| ([g, vec![0]].concat(), 2))
            .collect();
        let (counts, longest) = direct_fold_counts(&fold, &pairs, 1024, 9)?;
        assert!(longest < 48, "gw={gw} longest probe run {longest}");
        assert_eq!(counts, want, "gw={gw}");
    }
    Ok(())
}

/// Argument-null flags with a group-only accumulator key: the accumulator
/// hashes exactly the pair route prefix, so direct reduction skips the
/// consumed route bits and a routed leaf still spreads; NULL arguments open
/// their group without counting.
///
/// # Errors
///
/// Returns a descriptor or fold error.
///
/// # Panics
///
/// Panics if homing ignores the consumed bits, a probe run exceeds the
/// bound, or a count differs from the reference.
#[test]
fn direct_acc_null_flag_group_only_key_skips_route_bits() -> DataFusionResult<()> {
    for gw in [1_usize, 2] {
        let fold = direct_fold_desc(gw, true, gw)?;
        let distinct = fold
            .distinct
            .as_ref()
            .ok_or_else(|| DataFusionError::Plan("d".to_owned()))?;
        assert_eq!(
            acc_home_used_bits(&fold.record, &fold.accumulator, distinct, 9),
            9
        );
        let groups = routed_leaf_groups(gw, 400, (3, 2, 0b101_011));
        let pairs = null_flag_pairs(&groups);
        let want: BTreeMap<Vec<u64>, u64> = groups.into_iter().map(|g| (g, 2)).collect();
        let (counts, longest) = direct_fold_counts(&fold, &pairs, 1024, 9)?;
        assert!(longest < 48, "gw={gw} longest probe run {longest}");
        assert_eq!(counts, want, "gw={gw}");
    }
    Ok(())
}

/// Differential `pure_dedup` check reusing [`assert_pipelined_matches_scalar_mode`]
/// across `(1,2)..=(4,5)` and counts `0,1,R-1,R,R+1,2R-1,2R,2R+1`, covering
/// collisions, duplicates, zero keys, unit/non-unit sentinels, early saturation,
/// subdivision depths `0..=2`, dispatch deltas + negative controls, and
/// mid-collision cancellation.
///
/// # Panics
///
/// Panics if probing diverges, non-unit sentinels drop, dispatch controls
/// misfire, or mid-collision cancellation fails.
#[test]
fn pure_dedup_pipelined_differential_dispatch_and_cancel() {
    use std::sync::atomic::Ordering;

    static DEDUP_OBS_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _obs = DEDUP_OBS_GUARD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (r, counts) = (PROBE_RING_LEN, [0, 1, 15, 16, 17, 31, 32, 33]);
    assert_eq!(r, 16);
    for kw in 1_usize..=4 {
        let rw = kw + 1;
        let desc = RecordDesc::try_new(kw, kw, &[SlotKind::Count], Some(0), false).expect("desc");
        let before = PIPELINED_PURE_DEDUP[kw - 1].load(Ordering::Relaxed);
        for &n in &counts {
            let mut block = Vec::with_capacity(n * rw);
            for i in 0..n as u64 {
                let k = if i % 5 == 0 { 0 } else { i % 7 };
                block.extend((0..kw as u64).map(|w| if k == 0 { 0 } else { k + w * 13 }));
                block.push(if i % 4 == 0 { 3 } else { 1 });
            }
            let want_zero: u64 = block
                .chunks_exact(rw)
                .filter(|s| s[..kw].iter().all(|&w| w == 0) && s[kw] > 1)
                .map(|s| s[kw])
                .sum();
            for geom in [
                (64, fill_threshold(64), 0),
                (64, fill_threshold(64), 64),
                (16, 6, 64),
            ] {
                let rt = (0, 0, 0, geom.2);
                let t =
                    assert_pipelined_matches_scalar_mode(&desc, geom.0, geom.1, rt, &block, true);
                if want_zero > 3 && geom.1 >= 7 {
                    let z = t
                        .chunks_exact(rw)
                        .find(|s| s[kw] != 0 && s[..kw].iter().all(|&w| w == 0));
                    assert_eq!(
                        z.expect("zero key")[kw],
                        want_zero,
                        "non-unit sentinel kw={kw}"
                    );
                }
            }
        }
        assert!(
            PIPELINED_PURE_DEDUP[kw - 1].load(Ordering::Relaxed) - before >= counts.len() * 3,
            "kw={kw} must dispatch pipelined"
        );
        let mut sub_block = Vec::with_capacity((2 * r + 1) * rw);
        for i in 0..(2 * r + 1) as u64 {
            sub_block.extend((0..kw as u64).map(|w| (i % 19).wrapping_add(w * 7)));
            sub_block.push(if i % 6 == 0 { 2 } else { 1 });
        }
        for (depth, sub) in [(0_u8, 0_u64), (1, 1), (2, 7)] {
            let rt = (2, depth, sub, 2 + 3 * u32::from(depth));
            let _ = assert_pipelined_matches_scalar_mode(
                &desc,
                64,
                fill_threshold(64),
                rt,
                &sub_block,
                true,
            );
        }
    }
    let cancel = CancelFlag::new(CancellationToken::new());
    let wide = pair_desc(1, false).expect("wide");
    let nd = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("nd");
    let (bw, bn) = (
        PIPELINED_PURE_DEDUP[4].load(Ordering::Relaxed),
        PIPELINED_PURE_DEDUP[0].load(Ordering::Relaxed),
    );
    let (mut tw, mut tn) = (vec![0_u64; 16 * wide.words()], vec![0_u64; 32]);
    let mut pw = fresh_probe(
        &mut tw,
        &wide,
        &cancel,
        (16, 12, 0),
        CountCandidates::none(),
    );
    pw.pure_dedup = true;
    let _ = pw.visit_block(&[1, 10, 1, 2, 20, 1]).expect("wide");
    let mut pn = fresh_probe(&mut tn, &nd, &cancel, (16, 12, 0), CountCandidates::none());
    let _ = pn.visit_block(&[1, 1, 2, 1]).expect("non-dedup");
    assert_eq!(
        (
            PIPELINED_PURE_DEDUP[4].load(Ordering::Relaxed),
            PIPELINED_PURE_DEDUP[0].load(Ordering::Relaxed)
        ),
        (bw, bn)
    );
}

/// Traverses occupied collision slots in `pure_dedup` mode until `ops` hits
/// [`CANCEL_POLL_INTERVAL`] and verifies typed cancellation mid-chain.
///
/// # Panics
///
/// Panics if cancellation misses the chain poll or finishes without error.
#[test]
fn pure_dedup_cancels_mid_collision_chain() {
    let nd = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("nd");
    let tok = CancellationToken::new();
    tok.cancel();
    let cf = CancelFlag::new(tok);
    let collide: Vec<u64> = (0_u64..60).flat_map(|i| [i + 1, 1]).collect();
    let mut tc = vec![0_u64; 256 * 2];
    let mut pc = fresh_probe(
        &mut tc,
        &nd,
        &cf,
        (256, fill_threshold(256), 64),
        CountCandidates::none(),
    );
    (pc.pure_dedup, pc.processed, pc.ops) = (true, 1, 1);
    let err = pc.visit_block(&collide).expect_err("cancelled");
    assert_eq!(pc.ops, CANCEL_POLL_INTERVAL);
    assert!(pc.table_len > 1 && pc.table_len < 60, "stops mid-chain");
    assert!(err.to_string().contains("query cancelled"), "{err}");
}
