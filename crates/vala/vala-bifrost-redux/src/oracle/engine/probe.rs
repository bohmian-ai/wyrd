//! Width-specialized Round-1 / Round-2 table probing and direct distinct
//! pair-to-accumulator folding helpers.

use std::ops::ControlFlow;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_expr_common::binary_view_map::prefetch_slice_element;

use super::distinct::{
    acc_key_eq, acc_key_hashes, fold_pair_into_distinct_accumulator,
    init_distinct_accumulator_in_place,
};
use super::key::{KeyHash, KeyHashStream};
use super::owner::OwnerFailureKind;
use super::region::{MAX_RUNS, OwnerPlan, RUN_DIR_OFF, RUN_OFF, ResultForm};
use super::topk::{
    CancelFlag, CancelPoll, CountTopConfig, KeyTieCmp, OwnerHeader, offer_count_topk, pack_u32_pair,
};
#[cfg(test)]
use super::topk::{KeyTopConfig, offer_key_topk};
use super::{DistinctDesc, FoldDesc, MOVING_BIT, RecordDesc, SlotKind, copy_words, fold_record};

/// Cancellation check cadence inside table probing loops.
const CANCEL_POLL_INTERVAL: usize = 1024;

/// Lookahead ring depth (in eligible records) for software-pipelined table probing.
const PROBE_RING_LEN: usize = 16;

/// Bitmask for indexing into the power-of-two [`PROBE_RING_LEN`] ring buffer.
const PROBE_RING_MASK: usize = PROBE_RING_LEN - 1;

/// Maximum entries per open-addressed hash table fill (~87.5%, matching `owner.rs`).
#[inline]
#[must_use]
const fn fill_threshold(cap: usize) -> usize {
    let slack = cap / 8;
    cap - if slack > 1 { slack } else { 1 }
}

/// Compares `KW` fixed key words without calling dynamic slice `memcmp`.
#[inline]
#[must_use]
fn keys_equal<const KW: usize>(a: &[u64], b: &[u64]) -> bool {
    match KW {
        1 => a[0] == b[0],
        2 => a[0] == b[0] && a[1] == b[1],
        3 => a[0] == b[0] && a[1] == b[1] && a[2] == b[2],
        4 => a[0] == b[0] && a[1] == b[1] && a[2] == b[2] && a[3] == b[3],
        5 => a[0] == b[0] && a[1] == b[1] && a[2] == b[2] && a[3] == b[3] && a[4] == b[4],
        _ => a[..KW] == b[..KW],
    }
}

/// Computes `KeyHash` over `KW` leading words without dynamic slice loop bounds.
#[inline]
#[must_use]
fn hash_fixed<const KW: usize>(words: &[u64]) -> KeyHash {
    match KW {
        1 => KeyHash::word(words[0]),
        2 => {
            let mut s = KeyHashStream::new(2);
            s.push(words[0]);
            s.push(words[1]);
            s.finish()
        }
        3 => {
            let mut s = KeyHashStream::new(3);
            s.push(words[0]);
            s.push(words[1]);
            s.push(words[2]);
            s.finish()
        }
        4 => {
            let mut s = KeyHashStream::new(4);
            s.push(words[0]);
            s.push(words[1]);
            s.push(words[2]);
            s.push(words[3]);
            s.finish()
        }
        5 => {
            let mut s = KeyHashStream::new(5);
            s.push(words[0]);
            s.push(words[1]);
            s.push(words[2]);
            s.push(words[3]);
            s.push(words[4]);
            s.finish()
        }
        _ => KeyHash::of(&words[..KW]),
    }
}

/// Pre-decoded record fold specialization for non-distinct, non-implicit-sentinel
/// tables so hot probe hits avoid repeated `RecordDesc` slot traversal.
#[derive(Clone, Copy)]
enum FastFoldKind {
    CountOnly {
        c_off: usize,
    },
    CountMinCode {
        c_off: usize,
        m_off: usize,
    },
    CountMinCodeVal {
        c_off: usize,
        m_off: usize,
        v_off: usize,
    },
    CountSumI64 {
        c_off: usize,
        s_off: usize,
    },
    CountSumI64Val {
        c_off: usize,
        s_off: usize,
        v_off: usize,
    },
    Generic,
}

impl FastFoldKind {
    #[inline]
    fn from_desc(desc: &RecordDesc) -> Self {
        if desc.group_sentinel || desc.implicit_count {
            return Self::Generic;
        }
        match (desc.slots.as_ref(), desc.validity) {
            ([s0], None) if s0.kind == SlotKind::Count => Self::CountOnly { c_off: s0.offset },
            ([s0, s1], None) if s0.kind == SlotKind::Count && s1.kind == SlotKind::MinCode => {
                Self::CountMinCode {
                    c_off: s0.offset,
                    m_off: s1.offset,
                }
            }
            ([s0, s1], Some(v_off))
                if s0.kind == SlotKind::Count && s1.kind == SlotKind::MinCode =>
            {
                Self::CountMinCodeVal {
                    c_off: s0.offset,
                    m_off: s1.offset,
                    v_off,
                }
            }
            ([s0, s1], None) if s0.kind == SlotKind::Count && s1.kind == SlotKind::SumI64 => {
                Self::CountSumI64 {
                    c_off: s0.offset,
                    s_off: s1.offset,
                }
            }
            ([s0, s1], Some(v_off))
                if s0.kind == SlotKind::Count && s1.kind == SlotKind::SumI64 =>
            {
                Self::CountSumI64Val {
                    c_off: s0.offset,
                    s_off: s1.offset,
                    v_off,
                }
            }
            _ => Self::Generic,
        }
    }
}

/// Folds `src` into `dst` using the pre-decoded [`FastFoldKind`] fast path,
/// falling back to [`fold_record`] for general slot layouts.
///
/// # Errors
///
/// Propagates floating-point overflow errors from [`fold_record`].
#[inline]
fn fold_probe_record(
    desc: &RecordDesc,
    kind: FastFoldKind,
    dst: &mut [u64],
    src: &[u64],
) -> DataFusionResult<()> {
    match kind {
        FastFoldKind::CountOnly { c_off } => {
            dst[c_off] = dst[c_off].wrapping_add(src[c_off] & !MOVING_BIT);
            Ok(())
        }
        FastFoldKind::CountMinCode { c_off, m_off } => {
            dst[c_off] = dst[c_off].wrapping_add(src[c_off] & !MOVING_BIT);
            if src[m_off] < dst[m_off] {
                dst[m_off] = src[m_off];
            }
            Ok(())
        }
        FastFoldKind::CountMinCodeVal {
            c_off,
            m_off,
            v_off,
        } => {
            let sv = src[v_off];
            let prev_dv = dst[v_off];
            let mut dv = prev_dv | (u64::from((sv & 0xff00) != 0) << 8);
            if (sv & 1) != 0 {
                dst[c_off] = dst[c_off].wrapping_add(src[c_off] & !MOVING_BIT);
                dv |= 1;
            }
            if (sv & 2) != 0 {
                if (prev_dv & 2) == 0 || src[m_off] < dst[m_off] {
                    dst[m_off] = src[m_off];
                }
                dv |= 2;
            }
            if dv != prev_dv {
                dst[v_off] = dv;
            }
            Ok(())
        }
        FastFoldKind::CountSumI64 { c_off, s_off } => {
            dst[c_off] = dst[c_off].wrapping_add(src[c_off] & !MOVING_BIT);
            dst[s_off] = dst[s_off].wrapping_add(src[s_off]);
            Ok(())
        }
        FastFoldKind::CountSumI64Val {
            c_off,
            s_off,
            v_off,
        } => {
            let sv = src[v_off];
            let prev_dv = dst[v_off];
            let mut dv = prev_dv | (u64::from((sv & 0xff00) != 0) << 8);
            if (sv & 1) != 0 {
                dst[c_off] = dst[c_off].wrapping_add(src[c_off] & !MOVING_BIT);
                dv |= 1;
            }
            if (sv & 2) != 0 {
                dst[s_off] = dst[s_off].wrapping_add(src[s_off]);
                dv |= 2;
            }
            if dv != prev_dv {
                dst[v_off] = dv;
            }
            Ok(())
        }
        FastFoldKind::Generic => fold_record(desc, dst, src),
    }
}

/// Immutable per-block probing geometry hoisted out of [`TableProbe`] loops.
#[derive(Clone, Copy)]
struct ProbeLoopParams {
    rw: usize,
    cap: usize,
    cap_bits: u32,
    mask: usize,
    sentinel: usize,
    route_words: usize,
    pbits: u32,
    depth: u32,
    sub: u64,
    used_bits: u32,
    full_at: usize,
    fold_kind: FastFoldKind,
}

/// Reusable linear-probing table visitor folding blocks from [`super::owner::PartitionInput`]
/// or [`super::t1::T1View`] into `slices.table` with block-dispatched width
/// specialization and bounded-interval cancellation checks.
pub(super) struct TableProbe<'a> {
    pub(super) table: &'a mut [u64],
    pub(super) desc: &'a RecordDesc,
    pub(super) cancel: &'a CancelFlag,
    pub(super) cap: usize,
    pub(super) full_at: usize,
    pub(super) used_bits: u32,
    pub(super) pbits: u8,
    pub(super) depth: u8,
    pub(super) sub: u64,
    pub(super) pure_dedup: bool,
    pub(super) table_len: usize,
    pub(super) observed_n: usize,
    pub(super) filled: bool,
    pub(super) processed: usize,
    pub(super) ops: usize,
}

impl TableProbe<'_> {
    /// Probes and folds all matching records in `block` into `self.table`,
    /// dispatching once per block on `(key_words, record_words, pure_dedup)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation or floating-point overflow.
    pub(super) fn visit_block(&mut self, block: &[u64]) -> DataFusionResult<ControlFlow<()>> {
        let kw = self.desc.key_words;
        let rw = self.desc.words();
        if self.pure_dedup {
            return match (kw, rw) {
                (1, 2) => self.visit_block_spec::<1, 2, true>(block),
                (2, 3) => self.visit_block_spec::<2, 3, true>(block),
                (3, 4) => self.visit_block_spec::<3, 4, true>(block),
                (4, 5) => self.visit_block_spec::<4, 5, true>(block),
                (1, _) => self.visit_block_spec::<1, 0, true>(block),
                (2, _) => self.visit_block_spec::<2, 0, true>(block),
                (3, _) => self.visit_block_spec::<3, 0, true>(block),
                (4, _) => self.visit_block_spec::<4, 0, true>(block),
                _ => self.visit_block_generic(block),
            };
        }
        match (kw, rw) {
            (1, 2) => self.visit_block_spec::<1, 2, false>(block),
            (1, 3) => self.visit_block_spec::<1, 3, false>(block),
            (2, 3) => self.visit_block_spec::<2, 3, false>(block),
            (2, 4) => self.visit_block_spec::<2, 4, false>(block),
            (3, 4) => self.visit_block_spec::<3, 4, false>(block),
            (3, 5) => self.visit_block_spec::<3, 5, false>(block),
            (3, 6) => self.visit_block_spec::<3, 6, false>(block),
            (4, 5) => self.visit_block_spec::<4, 5, false>(block),
            (4, 6) => self.visit_block_spec_pipelined::<4, 6, false>(block),
            (5, 6) => self.visit_block_spec_pipelined::<5, 6, false>(block),
            (5, 7) => self.visit_block_spec_pipelined::<5, 7, false>(block),
            (5, 8) => self.visit_block_spec_pipelined::<5, 8, false>(block),
            (1, _) => self.visit_block_spec::<1, 0, false>(block),
            (2, _) => self.visit_block_spec::<2, 0, false>(block),
            (3, _) => self.visit_block_spec::<3, 0, false>(block),
            (4, _) => self.visit_block_spec::<4, 0, false>(block),
            (5, _) => self.visit_block_spec::<5, 0, false>(block),
            _ => self.visit_block_generic(block),
        }
    }

    /// Captures immutable table geometry for one block pass.
    #[inline]
    fn loop_params<const RW: usize>(&self) -> ProbeLoopParams {
        ProbeLoopParams {
            rw: if RW > 0 { RW } else { self.desc.words() },
            cap: self.cap,
            cap_bits: self.cap.trailing_zeros(),
            mask: self.cap - 1,
            sentinel: self.desc.sentinel(),
            route_words: self.desc.route_words,
            pbits: u32::from(self.pbits),
            depth: u32::from(self.depth),
            sub: self.sub,
            used_bits: self.used_bits,
            full_at: self.full_at,
            fold_kind: FastFoldKind::from_desc(self.desc),
        }
    }

    /// Checks cancellation cadence, filters `rec` by subdivision when
    /// `params.depth > 0`, and returns its home slot on match.
    #[inline]
    fn prepare_slot<const KW: usize>(
        &mut self,
        rec: &[u64],
        params: ProbeLoopParams,
    ) -> DataFusionResult<Option<usize>> {
        if self.processed.is_multiple_of(CANCEL_POLL_INTERVAL) {
            self.cancel.check_hot(self.processed)?;
        }
        self.processed += 1;

        let full_hash = if params.depth == 0 {
            hash_fixed::<KW>(rec)
        } else if params.route_words >= KW {
            let h = hash_fixed::<KW>(rec);
            if h.sub(params.pbits, params.depth) != params.sub {
                return Ok(None);
            }
            h
        } else {
            let rh = KeyHash::of(&rec[..params.route_words]);
            if rh.sub(params.pbits, params.depth) != params.sub {
                return Ok(None);
            }
            hash_fixed::<KW>(rec)
        };
        Ok(Some(full_hash.home(params.cap_bits, params.used_bits)))
    }

    /// Probes `self.table` starting at `home_slot` and inserts or folds `rec`,
    /// returning `ControlFlow::Break(())` on reaching `params.full_at`.
    #[inline]
    fn probe_one_slot<const KW: usize, const RW: usize, const PURE_DEDUP: bool>(
        &mut self,
        rec: &[u64],
        home_slot: usize,
        params: ProbeLoopParams,
    ) -> DataFusionResult<ControlFlow<()>> {
        let rw = if RW > 0 { RW } else { params.rw };
        let mut slot = home_slot;
        for _ in 0..params.cap {
            if self.ops.is_multiple_of(CANCEL_POLL_INTERVAL) {
                self.cancel.check_hot(self.ops)?;
            }
            self.ops += 1;
            let off = slot * rw;
            let dst = &mut self.table[off..off + rw];
            if dst[params.sentinel] == 0 {
                if self.table_len >= params.full_at {
                    self.filled = true;
                    return Ok(ControlFlow::Break(()));
                }
                copy_words(dst, &rec[..rw]);
                self.table_len += 1;
                self.observed_n += 1;
                break;
            }
            if keys_equal::<KW>(&dst[..KW], &rec[..KW]) {
                if !PURE_DEDUP || rec[params.sentinel] != 1 {
                    fold_probe_record(self.desc, params.fold_kind, dst, &rec[..rw])?;
                }
                self.observed_n += 1;
                break;
            }
            slot = (slot + 1) & params.mask;
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Software-pipelined fixed-width probe loop using a stack-resident
    /// 16-entry `(rec_off, home_slot)` prefetch ring in strict input order.
    fn visit_block_spec_pipelined<const KW: usize, const RW: usize, const PURE_DEDUP: bool>(
        &mut self,
        block: &[u64],
    ) -> DataFusionResult<ControlFlow<()>> {
        let params = self.loop_params::<RW>();
        let rw = params.rw;
        let n_recs = block.len() / rw;
        let mut ring = [(0_usize, 0_usize); PROBE_RING_LEN];
        let mut head = 0_usize;
        let mut tail = 0_usize;
        let mut next_idx = 0_usize;

        while (tail - head) < PROBE_RING_LEN && next_idx < n_recs {
            let rec_off = next_idx * rw;
            next_idx += 1;
            if let Some(home_slot) =
                self.prepare_slot::<KW>(&block[rec_off..rec_off + rw], params)?
            {
                prefetch_slice_element(self.table, home_slot * rw);
                ring[tail & PROBE_RING_MASK] = (rec_off, home_slot);
                tail += 1;
            }
        }

        while next_idx < n_recs {
            let mut next_entry = None;
            while next_idx < n_recs {
                let rec_off = next_idx * rw;
                next_idx += 1;
                if let Some(home_slot) =
                    self.prepare_slot::<KW>(&block[rec_off..rec_off + rw], params)?
                {
                    prefetch_slice_element(self.table, home_slot * rw);
                    next_entry = Some((rec_off, home_slot));
                    break;
                }
            }
            let Some(entry) = next_entry else {
                break;
            };
            if head < tail {
                let (old_off, old_slot) = ring[head & PROBE_RING_MASK];
                head += 1;
                if self
                    .probe_one_slot::<KW, RW, PURE_DEDUP>(
                        &block[old_off..old_off + rw],
                        old_slot,
                        params,
                    )?
                    .is_break()
                {
                    return Ok(ControlFlow::Break(()));
                }
            }
            ring[tail & PROBE_RING_MASK] = entry;
            tail += 1;
        }

        while head < tail {
            let (old_off, old_slot) = ring[head & PROBE_RING_MASK];
            head += 1;
            if self
                .probe_one_slot::<KW, RW, PURE_DEDUP>(
                    &block[old_off..old_off + rw],
                    old_slot,
                    params,
                )?
                .is_break()
            {
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Width-specialized probe loop for `KW in 1..=5` and optional constant
    /// record width `RW` (`0` uses runtime `self.desc.words()`).
    fn visit_block_spec<const KW: usize, const RW: usize, const PURE_DEDUP: bool>(
        &mut self,
        block: &[u64],
    ) -> DataFusionResult<ControlFlow<()>> {
        let params = self.loop_params::<RW>();
        let rw = params.rw;
        for rec in block.chunks_exact(rw) {
            let Some(slot) = self.prepare_slot::<KW>(rec, params)? else {
                continue;
            };
            if self
                .probe_one_slot::<KW, RW, PURE_DEDUP>(rec, slot, params)?
                .is_break()
            {
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Fallback probe loop for `key_words == 0` or `key_words > 4`.
    fn visit_block_generic(&mut self, block: &[u64]) -> DataFusionResult<ControlFlow<()>> {
        let rw = self.desc.words();
        let kw = self.desc.key_words;
        let cap_bits = self.cap.trailing_zeros();
        let mask = self.cap - 1;
        let sentinel = self.desc.sentinel();
        let pbits = u32::from(self.pbits);
        let depth = u32::from(self.depth);

        for rec in block.chunks_exact(rw) {
            if self.processed.is_multiple_of(CANCEL_POLL_INTERVAL) {
                self.cancel.check_hot(self.processed)?;
            }
            self.processed += 1;

            let full_hash = if depth == 0 {
                KeyHash::of(&rec[..kw])
            } else if self.desc.route_words >= kw {
                let h = KeyHash::of(&rec[..kw]);
                if h.sub(pbits, depth) != self.sub {
                    continue;
                }
                h
            } else {
                let rh = KeyHash::of(&rec[..self.desc.route_words]);
                if rh.sub(pbits, depth) != self.sub {
                    continue;
                }
                KeyHash::of(&rec[..kw])
            };

            let mut slot = full_hash.home(cap_bits, self.used_bits);
            for _ in 0..self.cap {
                if self.ops.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    self.cancel.check_hot(self.ops)?;
                }
                self.ops += 1;
                let off = slot * rw;
                let dst = &mut self.table[off..off + rw];
                if dst[sentinel] == 0 {
                    if self.table_len >= self.full_at {
                        self.filled = true;
                        return Ok(ControlFlow::Break(()));
                    }
                    copy_words(dst, rec);
                    self.table_len += 1;
                    self.observed_n += 1;
                    break;
                }
                if dst[..kw] == rec[..kw] {
                    if !self.pure_dedup || rec[sentinel] != 1 {
                        fold_record(self.desc, dst, rec)?;
                    }
                    self.observed_n += 1;
                    break;
                }
                slot = (slot + 1) & mask;
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

/// Folds deduplicated Round-1 distinct pair records in `src_table[..cap * pair_rw]`
/// directly into an open-addressed accumulator table `acc_table[..acc_cap * acc_rw]`
/// when group keys are already colocated on the current owner.
///
/// Returns `Ok(true)` if every pair folded into `acc_table`, or `Ok(false)` if
/// `acc_table` hit its fill threshold and the caller should spill via Round-2 `T1`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on missing distinct descriptor, cancellation,
/// out-of-bounds tag, or floating-point overflow.
pub(super) fn fold_pairs_direct_to_acc(
    fold: &FoldDesc,
    distinct: &DistinctDesc,
    src_table: &[u64],
    cap: usize,
    acc_table: &mut [u64],
    acc_cap: usize,
    cancel: &CancelFlag,
) -> DataFusionResult<bool> {
    let pair_desc = &fold.record;
    let acc_desc = &fold.accumulator;
    let pair_rw = pair_desc.words();
    let pair_sentinel = pair_desc.sentinel();
    let acc_rw = acc_desc.words();
    let acc_sentinel = acc_desc.sentinel();
    if acc_cap == 0 || !acc_cap.is_power_of_two() || acc_table.len() < acc_cap * acc_rw {
        return Ok(false);
    }
    let full_at = fill_threshold(acc_cap);
    let cap_bits = acc_cap.trailing_zeros();
    let mask = acc_cap - 1;
    let mut acc_len = 0_usize;

    for (idx, pair) in src_table[..cap * pair_rw].chunks_exact(pair_rw).enumerate() {
        if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
            cancel.check_hot(idx)?;
        }
        if pair[pair_sentinel] == 0 {
            continue;
        }
        let (_, full_h) = acc_key_hashes(pair, acc_desc, distinct);
        let mut slot = full_h.home(cap_bits, 0);
        let mut inserted = false;
        for step in 0..acc_cap {
            if step > 0 && step.is_multiple_of(CANCEL_POLL_INTERVAL) {
                cancel.check_hot(step)?;
            }
            let off = slot * acc_rw;
            if acc_table[off + acc_sentinel] == 0 {
                if acc_len >= full_at {
                    return Ok(false);
                }
                init_distinct_accumulator_in_place(
                    pair,
                    pair_desc,
                    acc_desc,
                    distinct,
                    &mut acc_table[off..off + acc_rw],
                )?;
                acc_len += 1;
                inserted = true;
                break;
            }
            if acc_key_eq(
                &acc_table[off..off + acc_desc.key_words],
                pair,
                acc_desc,
                distinct,
            ) {
                fold_pair_into_distinct_accumulator(
                    pair,
                    pair_desc,
                    acc_desc,
                    distinct,
                    &mut acc_table[off..off + acc_rw],
                )?;
                inserted = true;
                break;
            }
            slot = (slot + 1) & mask;
        }
        if !inserted {
            return Err(DataFusionError::ResourcesExhausted(
                "direct distinct accumulator table probed full".to_owned(),
            ));
        }
    }
    Ok(true)
}

/// Borrowed destination slice and counters for emitting reduced records into
/// `slices.result`.
pub(super) struct ResultSink<'a> {
    pub(super) header: &'a mut OwnerHeader,
    pub(super) last_failure: &'a mut Option<OwnerFailureKind>,
    pub(super) cancel_ops: &'a mut usize,
    pub(super) result: &'a mut [u64],
}

/// Width-specialized run emission loop copying live records from `src` into
/// `sink.result` and recording the run directory entry.
fn reduce_runs_spec<const RW: usize>(
    runtime_rw: usize,
    sentinel: usize,
    cancel: &CancelFlag,
    sink: &mut ResultSink<'_>,
    src: &[u64],
) -> DataFusionResult<()> {
    let rw = if RW > 0 { RW } else { runtime_rw };
    let run_idx = sink.header.worst as usize;
    let off_bytes = RUN_OFF + usize::try_from(sink.header.total_bytes).unwrap_or(usize::MAX);
    if run_idx >= MAX_RUNS {
        *sink.last_failure = Some(OwnerFailureKind::DirectoryExhausted);
        return Err(DataFusionError::ResourcesExhausted(
            "owner run directory full".to_owned(),
        ));
    }
    let res_words = sink.result.len();
    let mut dst_word = off_bytes / 8;
    let mut count = 0_usize;
    for (i, rec) in src.chunks_exact(rw).enumerate() {
        if i.is_multiple_of(CANCEL_POLL_INTERVAL)
            && let Err(e) = cancel.check_hot(i)
        {
            sink.header.groups += count as u64;
            return Err(e);
        }
        if rec[sentinel] == 0 {
            continue;
        }
        if dst_word + rw > res_words {
            sink.header.groups += count as u64;
            *sink.last_failure = Some(OwnerFailureKind::ResultExhausted);
            return Err(DataFusionError::ResourcesExhausted(
                "owner runs result slice full".to_owned(),
            ));
        }
        copy_words(&mut sink.result[dst_word..dst_word + rw], &rec[..rw]);
        dst_word += rw;
        count += 1;
    }
    sink.header.groups += count as u64;
    if count > 0 {
        let dir_word = RUN_DIR_OFF / 8 + run_idx;
        sink.result[dir_word] = pack_u32_pair(
            u32::try_from(off_bytes).unwrap_or(u32::MAX),
            u32::try_from(count).unwrap_or(u32::MAX),
        );
        sink.header.worst += 1;
        sink.header.total_bytes += (count * rw * 8) as u64;
        sink.header.len += u32::try_from(count).unwrap_or(u32::MAX);
    }
    Ok(())
}

/// Writes live records from `src` (`chunks_exact(desc.words())`) into
/// `sink.result`, updating `header`, `last_failure`, and `cancel_ops`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or run-directory/result
/// capacity exhaustion.
pub(super) fn reduce_src_into_result(
    plan: &OwnerPlan,
    desc: &RecordDesc,
    cancel: &CancelFlag,
    key_cmp: &KeyTieCmp,
    sink: &mut ResultSink<'_>,
    src: &[u64],
) -> DataFusionResult<()> {
    let rw = desc.words();
    let sentinel = desc.sentinel();
    let mut poll = CancelPoll::with_flag(cancel, *sink.cancel_ops);

    match plan.result {
        ResultForm::Runs => match rw {
            1 => reduce_runs_spec::<1>(rw, sentinel, cancel, sink, src)?,
            2 => reduce_runs_spec::<2>(rw, sentinel, cancel, sink, src)?,
            3 => reduce_runs_spec::<3>(rw, sentinel, cancel, sink, src)?,
            4 => reduce_runs_spec::<4>(rw, sentinel, cancel, sink, src)?,
            5 => reduce_runs_spec::<5>(rw, sentinel, cancel, sink, src)?,
            6 => reduce_runs_spec::<6>(rw, sentinel, cancel, sink, src)?,
            7 => reduce_runs_spec::<7>(rw, sentinel, cancel, sink, src)?,
            8 => reduce_runs_spec::<8>(rw, sentinel, cancel, sink, src)?,
            _ => reduce_runs_spec::<0>(rw, sentinel, cancel, sink, src)?,
        },
        ResultForm::CountTopK { k, count_slot } => {
            let cfg = CountTopConfig {
                desc,
                count_slot,
                key_cmp,
            };
            let count_off = desc.slots[count_slot].offset;
            let mut groups = 0_u64;
            for (i, rec) in src.chunks_exact(rw).enumerate() {
                if i.is_multiple_of(CANCEL_POLL_INTERVAL)
                    && let Err(e) = cancel.check_hot(i)
                {
                    sink.header.groups += groups;
                    return Err(e);
                }
                if rec[sentinel] == 0 {
                    continue;
                }
                groups += 1;
                if k == 0 {
                    continue;
                }
                if (sink.header.len as usize) >= k {
                    let rec_cnt =
                        i64::from_ne_bytes((rec[count_off] & !super::MOVING_BIT).to_ne_bytes());
                    let thr_cnt = i64::from_ne_bytes(sink.header.thr.to_ne_bytes());
                    if rec_cnt < thr_cnt {
                        continue;
                    }
                }
                if let Err(e) = offer_count_topk(sink.result, sink.header, k, cfg, rec, &mut poll) {
                    sink.header.groups += groups;
                    return Err(e);
                }
            }
            sink.header.groups += groups;
        }
        #[cfg(test)]
        ResultForm::KeyTopK { k } => {
            let cfg = KeyTopConfig { desc, key_cmp };
            for (i, rec) in src.chunks_exact(rw).enumerate() {
                if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    cancel.check_hot(i)?;
                }
                if rec[sentinel] == 0 {
                    continue;
                }
                sink.header.groups += 1;
                offer_key_topk(sink.result, sink.header, k, cfg, rec, &mut poll)?;
            }
        }
    }
    sink.header.write_to(sink.result);
    *sink.cancel_ops = poll.ops();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::oracle::engine::SlotKind;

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

    fn assert_pipelined_matches_scalar(
        desc: &RecordDesc,
        cap: usize,
        full_at: usize,
        route: (u8, u8, u64, u32),
        block: &[u64],
    ) {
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
            pure_dedup: false,
            table_len: 0,
            observed_n: 0,
            filled: false,
            processed: 0,
            ops: 0,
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
            pure_dedup: false,
            table_len: 0,
            observed_n: 0,
            filled: false,
            processed: 0,
            ops: 0,
        };
        let cf_scal = match (desc.key_words, rw) {
            (4, 6) => p_scal
                .visit_block_spec::<4, 6, false>(block)
                .expect("scalar 4x6"),
            (5, 6) => p_scal
                .visit_block_spec::<5, 6, false>(block)
                .expect("scalar 5x6"),
            (5, 7) => p_scal
                .visit_block_spec::<5, 7, false>(block)
                .expect("scalar 5x7"),
            (5, 8) => p_scal
                .visit_block_spec::<5, 8, false>(block)
                .expect("scalar 5x8"),
            _ => unreachable!("unexpected test shape"),
        };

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
            pure_dedup: false,
            table_len: 0,
            observed_n: 0,
            filled: false,
            processed: 0,
            ops: 0,
        };
        let cf_gen = p_gen.visit_block_generic(block).expect("generic probe");
        assert_eq!(cf_pipe.is_break(), cf_gen.is_break());
        assert_eq!(t_pipe, t_gen);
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
        let desc_5_8 =
            RecordDesc::try_new(5, 5, &[SlotKind::Count, SlotKind::MinCode], Some(0), true)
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
}
