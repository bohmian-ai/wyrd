//! Width-specialized Round-1 / Round-2 table probing and direct distinct
//! pair-to-accumulator folding helpers.

use std::ops::ControlFlow;

use datafusion::error::{DataFusionError, Result as DataFusionResult};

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
use super::{DistinctDesc, FoldDesc, RecordDesc, copy_words, fold_record};

/// Cancellation check cadence inside table probing loops.
const CANCEL_POLL_INTERVAL: usize = 1024;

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
        _ => KeyHash::of(&words[..KW]),
    }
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
            (4, 6) => self.visit_block_spec::<4, 6, false>(block),
            (5, 6) => self.visit_block_spec::<5, 6, false>(block),
            (5, 7) => self.visit_block_spec::<5, 7, false>(block),
            (5, 8) => self.visit_block_spec::<5, 8, false>(block),
            (1, _) => self.visit_block_spec::<1, 0, false>(block),
            (2, _) => self.visit_block_spec::<2, 0, false>(block),
            (3, _) => self.visit_block_spec::<3, 0, false>(block),
            (4, _) => self.visit_block_spec::<4, 0, false>(block),
            (5, _) => self.visit_block_spec::<5, 0, false>(block),
            _ => self.visit_block_generic(block),
        }
    }

    /// Width-specialized probe loop for `KW in 1..=4` and optional constant
    /// record width `RW` (`0` uses runtime `self.desc.words()`).
    fn visit_block_spec<const KW: usize, const RW: usize, const PURE_DEDUP: bool>(
        &mut self,
        block: &[u64],
    ) -> DataFusionResult<ControlFlow<()>> {
        let rw = if RW > 0 { RW } else { self.desc.words() };
        let cap = self.cap;
        let cap_bits = cap.trailing_zeros();
        let mask = cap - 1;
        let sentinel = self.desc.sentinel();
        let route_words = self.desc.route_words;
        let pbits = u32::from(self.pbits);
        let depth = u32::from(self.depth);
        let sub = self.sub;
        let used_bits = self.used_bits;
        let full_at = self.full_at;

        for rec in block.chunks_exact(rw) {
            if self.processed.is_multiple_of(CANCEL_POLL_INTERVAL) {
                self.cancel.check_hot(self.processed)?;
            }
            self.processed += 1;

            let full_hash = if depth == 0 {
                hash_fixed::<KW>(rec)
            } else if route_words >= KW {
                let h = hash_fixed::<KW>(rec);
                if h.sub(pbits, depth) != sub {
                    continue;
                }
                h
            } else {
                let rh = KeyHash::of(&rec[..route_words]);
                if rh.sub(pbits, depth) != sub {
                    continue;
                }
                hash_fixed::<KW>(rec)
            };

            let mut slot = full_hash.home(cap_bits, used_bits);
            for _ in 0..cap {
                if self.ops.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    self.cancel.check_hot(self.ops)?;
                }
                self.ops += 1;
                let off = slot * rw;
                if self.table[off + sentinel] == 0 {
                    if self.table_len >= full_at {
                        self.filled = true;
                        return Ok(ControlFlow::Break(()));
                    }
                    copy_words(&mut self.table[off..off + rw], rec);
                    self.table_len += 1;
                    self.observed_n += 1;
                    break;
                }
                if keys_equal::<KW>(&self.table[off..off + KW], rec) {
                    if !PURE_DEDUP || rec[sentinel] != 1 {
                        fold_record(self.desc, &mut self.table[off..off + rw], rec)?;
                    }
                    self.observed_n += 1;
                    break;
                }
                slot = (slot + 1) & mask;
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
                if self.table[off + sentinel] == 0 {
                    if self.table_len >= self.full_at {
                        self.filled = true;
                        return Ok(ControlFlow::Break(()));
                    }
                    copy_words(&mut self.table[off..off + rw], rec);
                    self.table_len += 1;
                    self.observed_n += 1;
                    break;
                }
                if self.table[off..off + kw] == rec[..kw] {
                    if !self.pure_dedup || rec[sentinel] != 1 {
                        fold_record(self.desc, &mut self.table[off..off + rw], rec)?;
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
    let res_bytes = sink.result.len() * 8;

    match plan.result {
        ResultForm::Runs => {
            let run_idx = sink.header.worst as usize;
            let off_bytes =
                RUN_OFF + usize::try_from(sink.header.total_bytes).unwrap_or(usize::MAX);
            if run_idx >= MAX_RUNS {
                *sink.last_failure = Some(OwnerFailureKind::DirectoryExhausted);
                return Err(DataFusionError::ResourcesExhausted(
                    "owner run directory full".to_owned(),
                ));
            }
            let mut dst_word = off_bytes / 8;
            let mut count = 0_usize;
            for (i, rec) in src.chunks_exact(rw).enumerate() {
                if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    cancel.check_hot(i)?;
                }
                if rec[sentinel] == 0 {
                    continue;
                }
                if (dst_word + rw) * 8 > res_bytes {
                    *sink.last_failure = Some(OwnerFailureKind::ResultExhausted);
                    return Err(DataFusionError::ResourcesExhausted(
                        "owner runs result slice full".to_owned(),
                    ));
                }
                copy_words(&mut sink.result[dst_word..dst_word + rw], rec);
                dst_word += rw;
                count += 1;
                sink.header.groups += 1;
            }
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
        }
        ResultForm::CountTopK { k, count_slot } => {
            let cfg = CountTopConfig {
                desc,
                count_slot,
                key_cmp,
            };
            for (i, rec) in src.chunks_exact(rw).enumerate() {
                if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    cancel.check_hot(i)?;
                }
                if rec[sentinel] == 0 {
                    continue;
                }
                sink.header.groups += 1;
                offer_count_topk(sink.result, sink.header, k, cfg, rec, &mut poll)?;
            }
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
