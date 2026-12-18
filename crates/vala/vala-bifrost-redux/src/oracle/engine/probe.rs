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

/// Most slots a [`FastFoldKind::ValidAdds`] record carries: every validity
/// bit and the `null_seen` byte then share the first validity word.
const MAX_VALID_ADDS: usize = 8;

/// One preclassified [`FastFoldKind::ValidAdds`] slot fold at its record word
/// offset.
#[derive(Clone, Copy)]
enum SlotAdd {
    /// `Count`: adds the source count without its moving bit.
    Count(u8),
    /// `SumI64` / `SumU64`: wrapping two's-complement add.
    Sum(u8),
    /// `AvgF64`: adds the `f64` sum (taking it on an invalid destination) and
    /// the count word after it.
    Avg(u8),
}

impl SlotAdd {
    /// Classifies `kind` at word offset `off`, or `None` for other kinds or an
    /// offset past `u8`.
    fn of(kind: SlotKind, off: usize) -> Option<Self> {
        let off = u8::try_from(off).ok()?;
        match kind {
            SlotKind::Count => Some(Self::Count(off)),
            SlotKind::SumI64 | SlotKind::SumU64 => Some(Self::Sum(off)),
            SlotKind::AvgF64 => Some(Self::Avg(off)),
            _ => None,
        }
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
    /// Up to [`MAX_VALID_ADDS`] `Count`, integer sum, and `AvgF64` slots under
    /// the validity word at `v_off`, folded in slot order as `ops[..n]`.
    ValidAdds {
        /// Word offset of the validity word whose bit `j` marks slot `j`
        /// valid and whose `0xff00` byte is `null_seen`.
        v_off: usize,
        /// Count of live entries in `ops`, equal to the record's slot count.
        n: usize,
        /// Slot folds in slot order; entries at `n..` are unused padding.
        ops: [SlotAdd; MAX_VALID_ADDS],
    },
    /// Any layout no specialization represents, folded by [`fold_record`].
    Generic,
}

impl FastFoldKind {
    /// Classifies `desc` once per table into the narrowest specialization
    /// whose fold matches [`fold_record`] word-for-word, falling back to
    /// [`Self::Generic`] for distinct sentinels, implicit counts, more than
    /// [`MAX_VALID_ADDS`] validity-tracked slots, or any slot kind or offset
    /// a specialization cannot represent.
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
            (slots, Some(v_off)) if slots.len() <= MAX_VALID_ADDS => {
                let mut ops = [SlotAdd::Count(0); MAX_VALID_ADDS];
                for (op, slot) in ops.iter_mut().zip(slots) {
                    let Some(add) = SlotAdd::of(slot.kind, slot.offset) else {
                        return Self::Generic;
                    };
                    *op = add;
                }
                Self::ValidAdds {
                    v_off,
                    n: slots.len(),
                    ops,
                }
            }
            _ => Self::Generic,
        }
    }
}

/// Folds `src` into `dst` using the pre-decoded [`FastFoldKind`] fast path,
/// falling back to [`fold_record`] for general slot layouts.
///
/// `kind` must come from [`FastFoldKind::from_desc`] on `desc`, and `dst` and
/// `src` must each hold at least `desc.words()` words, so every slot and
/// validity offset `kind` carries indexes inside both records.
///
/// # Errors
///
/// Propagates floating-point overflow errors from [`fold_record`].
///
/// # Panics
///
/// Panics if either record is shorter than an offset `kind` carries.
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
            fold_count_min(dst, src, c_off, m_off);
            Ok(())
        }
        FastFoldKind::CountMinCodeVal {
            c_off,
            m_off,
            v_off,
        } => {
            fold_count_rep(dst, src, (c_off, m_off, v_off));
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
        FastFoldKind::ValidAdds { v_off, n, ops } => {
            fold_valid_adds(dst, src, v_off, &ops[..n]);
            Ok(())
        }
        FastFoldKind::Generic => fold_record(desc, dst, src),
    }
}

/// Folds `src` into `dst` through preclassified `ops` under the validity word
/// at `v_off`, matching [`fold_record`]: slots invalid in `src` are skipped,
/// folded slots turn valid, and the `null_seen` byte merges.
///
/// Op `j` is slot `j`, so its validity bit is `1 << j` (`ops.len()` is at
/// most [`MAX_VALID_ADDS`]); `v_off` and every op offset (plus one word for
/// `Avg`'s count) must index inside both records.
///
/// # Panics
///
/// Panics if `v_off` or an op offset falls outside `dst` or `src`.
#[inline]
fn fold_valid_adds(dst: &mut [u64], src: &[u64], v_off: usize, ops: &[SlotAdd]) {
    let sv = src[v_off];
    let prev_dv = dst[v_off];
    let mut dv = prev_dv | (u64::from((sv & 0xff00) != 0) << 8);
    for (j, op) in ops.iter().enumerate() {
        let bit = 1_u64 << j;
        if (sv & bit) == 0 {
            continue;
        }
        match *op {
            SlotAdd::Count(off) => {
                let o = usize::from(off);
                dst[o] = dst[o].wrapping_add(src[o] & !MOVING_BIT);
            }
            SlotAdd::Sum(off) => {
                let o = usize::from(off);
                dst[o] = dst[o].wrapping_add(src[o]);
            }
            SlotAdd::Avg(off) => {
                let o = usize::from(off);
                let sum = f64::from_bits(src[o]);
                let folded = if (prev_dv & bit) == 0 {
                    sum
                } else {
                    f64::from_bits(dst[o]) + sum
                };
                dst[o] = folded.to_bits();
                dst[o + 1] = dst[o + 1].wrapping_add(src[o + 1]);
            }
        }
        dv |= bit;
    }
    if dv != prev_dv {
        dst[v_off] = dv;
    }
}

/// Folds a `Count` + `MinCode` record with a validity word at
/// `(c_off, m_off, v_off)`: adds the valid count without its moving bit, keeps
/// the lower valid representative, and merges validity and `null_seen` bits,
/// storing the validity word only when it changes.
#[inline]
fn fold_count_rep(dst: &mut [u64], src: &[u64], (c_off, m_off, v_off): (usize, usize, usize)) {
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
}

/// Folds a validity-free `Count` + `MinCode` record at `(c_off, m_off)`: adds
/// the count without its moving bit and keeps the lower representative.
///
/// Sentinel-safe without a validity word: every record opens its
/// representative at [`MINCODE_NONE`](super::MINCODE_NONE), the largest
/// word, so an absent representative never wins the plain comparison.
///
/// # Panics
///
/// Panics if `c_off` or `m_off` falls outside `dst` or `src`.
#[inline]
fn fold_count_min(dst: &mut [u64], src: &[u64], c_off: usize, m_off: usize) {
    dst[c_off] = dst[c_off].wrapping_add(src[c_off] & !MOVING_BIT);
    if src[m_off] < dst[m_off] {
        dst[m_off] = src[m_off];
    }
}

/// Returns whether `desc` records are the compact `[key][Count sentinel]
/// [MinCode]` layout with the count right after the key words and no
/// validity word, the layout [`TableProbe::fold_count_rep_block`] folds with
/// compile-time offsets.
fn is_count_rep_layout(desc: &RecordDesc) -> bool {
    let kw = desc.key_words;
    desc.sentinel() == kw
        && matches!(
            FastFoldKind::from_desc(desc),
            FastFoldKind::CountMinCode { c_off, m_off } if (c_off, m_off) == (kw, kw + 1)
        )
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

impl ProbeLoopParams {
    /// Returns `rec`'s home slot, or `None` when subdivision routing at
    /// `depth > 0` sends it to another sub-partition.
    ///
    /// `rec` must hold at least `KW` key words and `KW` must equal the
    /// descriptor's key width; routing hashes the first `route_words` key
    /// words when that prefix is narrower than the key, else the full key.
    ///
    /// # Panics
    ///
    /// Panics if `rec` is shorter than `KW` words (or `route_words` when that
    /// is narrower).
    #[inline]
    fn home_of<const KW: usize>(&self, rec: &[u64]) -> Option<usize> {
        let full_hash = if self.depth == 0 {
            hash_fixed::<KW>(rec)
        } else if self.route_words >= KW {
            let h = hash_fixed::<KW>(rec);
            if h.sub(self.pbits, self.depth) != self.sub {
                return None;
            }
            h
        } else {
            let rh = KeyHash::of(&rec[..self.route_words]);
            if rh.sub(self.pbits, self.depth) != self.sub {
                return None;
            }
            hash_fixed::<KW>(rec)
        };
        Some(full_hash.home(self.cap_bits, self.used_bits))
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
    /// Count Top-K candidate list recorded while folding this table.
    pub(super) cand: CountCandidates<'a>,
}

/// Live-group count and candidate-list length of one count Top-K leaf whose
/// candidate list stayed complete through its fill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LeafCandidates {
    /// Exact live groups inserted into the leaf table.
    pub(super) groups: usize,
    /// Candidate slot ids stored in the spare words after the table.
    pub(super) ids: usize,
}

/// Bounded list of table slot ids whose count Top-K count reached the owner's
/// threshold snapshot while one leaf table folded.
///
/// The ids live in spare admitted table words past the active table prefix, so
/// recording allocates nothing. Count slots only grow while a leaf folds, so a
/// slot crosses the snapshot threshold at most once and is recorded once. The
/// snapshot never exceeds the threshold at reduction time, so every record the
/// full-table scan would offer is on the list. Running out of room, or a probe
/// loop that does not record, deactivates the list and the leaf falls back to
/// the full-table scan.
pub(super) struct CountCandidates<'a> {
    /// Spare table words holding one slot id each.
    ids: &'a mut [u64],
    /// Slot ids recorded so far.
    len: usize,
    /// Word offset of the Top-K count slot.
    count_off: usize,
    /// Heap threshold count when the leaf fill started.
    thr: u64,
    /// Whether the list is still complete.
    active: bool,
}

impl<'a> CountCandidates<'a> {
    /// Returns an inactive list for tables reduced by the full-table scan.
    #[must_use]
    pub(super) fn none() -> Self {
        Self {
            ids: &mut [],
            len: 0,
            count_off: 0,
            thr: 0,
            active: false,
        }
    }

    /// Returns how many spare table words a `cap`-slot leaf reduced into `form`
    /// reserves for candidate ids: none unless `form` is count Top-K with a full
    /// heap (before that every group qualifies and the scan is cheaper), else
    /// one word per slot clamped to `spare_words`.
    #[must_use]
    pub(super) fn room(
        form: ResultForm,
        header: &OwnerHeader,
        cap: usize,
        spare_words: usize,
    ) -> usize {
        match form {
            ResultForm::CountTopK { k, .. } if k > 0 && header.len as usize >= k => {
                cap.min(spare_words)
            }
            _ => 0,
        }
    }

    /// Opens a list over `ids` for a leaf reduced into `form` with `desc`,
    /// snapshotting `header.thr`; an empty `ids` (no room was reserved) or a
    /// non-count form yields an inactive list without reading `desc`.
    #[must_use]
    pub(super) fn open(
        form: ResultForm,
        desc: &RecordDesc,
        header: &OwnerHeader,
        ids: &'a mut [u64],
    ) -> Self {
        let ResultForm::CountTopK { count_slot, .. } = form else {
            return Self::none();
        };
        if ids.is_empty() {
            return Self::none();
        }
        Self {
            active: true,
            ids,
            len: 0,
            count_off: desc.slots[count_slot].offset,
            thr: header.thr,
        }
    }

    /// Returns whether the active list would record `rec` on crossing, i.e.
    /// its count is still below the snapshot threshold.
    #[inline]
    fn below(&self, rec: &[u64]) -> bool {
        self.active && (rec[self.count_off] & !MOVING_BIT) < self.thr
    }

    /// Records `slot` when `rec` was below the threshold before this fold (or
    /// was just inserted) and now reaches it, deactivating on overflow.
    #[inline]
    fn note(&mut self, slot: usize, was_below: bool, rec: &[u64]) {
        if !was_below || !self.active || (rec[self.count_off] & !MOVING_BIT) < self.thr {
            return;
        }
        if self.len == self.ids.len() {
            self.active = false;
            return;
        }
        self.ids[self.len] = slot as u64;
        self.len += 1;
    }

    /// Returns the leaf's candidates for `groups` live groups, or `None` when
    /// the list overflowed, never opened, or was abandoned by its probe loop.
    #[must_use]
    pub(super) const fn finish(&self, groups: usize) -> Option<LeafCandidates> {
        if self.active {
            Some(LeafCandidates {
                groups,
                ids: self.len,
            })
        } else {
            None
        }
    }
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
            (4, 6) if is_count_rep_layout(self.desc) => self.fold_count_rep_block::<4, 6>(block),
            (5, 7) if is_count_rep_layout(self.desc) => self.fold_count_rep_block::<5, 7>(block),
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
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] when the cadence check observes
    /// cancellation, before `rec` is counted as processed or routed.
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
        Ok(params.home_of::<KW>(rec))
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
                self.cand.note(slot, true, dst);
                break;
            }
            if keys_equal::<KW>(&dst[..KW], &rec[..KW]) {
                let was_below = self.cand.below(dst);
                if !PURE_DEDUP || rec[params.sentinel] != 1 {
                    fold_probe_record(self.desc, params.fold_kind, dst, &rec[..rw])?;
                }
                self.observed_n += 1;
                self.cand.note(slot, was_below, dst);
                break;
            }
            slot = (slot + 1) & params.mask;
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Software-pipelined fixed-width probe loop using a stack-resident
    /// 16-entry `(rec_off, home_slot)` prefetch ring, folding each record that
    /// passes subdivision routing through [`Self::probe_one_slot`] in strict
    /// input order.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation or a failed record fold.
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
                let rec = &block[old_off..old_off + rw];
                if self
                    .probe_one_slot::<KW, RW, PURE_DEDUP>(rec, old_slot, params)?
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
            let rec = &block[old_off..old_off + rw];
            if self
                .probe_one_slot::<KW, RW, PURE_DEDUP>(rec, old_slot, params)?
                .is_break()
            {
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Fused probe loop for compact `[key; KW][Count][MinCode]` records that
    /// [`is_count_rep_layout`] validated, so `RW == KW + 2` and every offset
    /// is a compile-time constant.
    ///
    /// Each iteration routes and hashes the record [`PROBE_RING_LEN`]
    /// positions ahead, prefetches its home slot, and parks that slot in a
    /// ring indexed by record position, then probes the record whose home slot
    /// it displaced: sentinel check, key comparison, count and representative
    /// fold, and candidate notification all run inline. A record that
    /// subdivision routing sends to another sub-partition parks `None` and is
    /// skipped. Cancellation cadence, saturation, collision handling, and
    /// counters match [`Self::visit_block_spec_pipelined`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation.
    fn fold_count_rep_block<const KW: usize, const RW: usize>(
        &mut self,
        block: &[u64],
    ) -> DataFusionResult<ControlFlow<()>> {
        let params = self.loop_params::<RW>();
        let mask = params.mask;
        let recs = block.as_chunks::<RW>().0;
        let table = self.table.as_chunks_mut::<RW>().0;
        let mut ring = [None::<usize>; PROBE_RING_LEN];
        for i in 0..recs.len() + PROBE_RING_LEN {
            let ring_slot = &mut ring[i & PROBE_RING_MASK];
            let home = *ring_slot;
            if let Some(ahead) = recs.get(i) {
                if self.processed.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    self.cancel.check_hot(self.processed)?;
                }
                self.processed += 1;
                *ring_slot = params.home_of::<KW>(ahead);
                if let Some(slot) = *ring_slot {
                    prefetch_slice_element(table, slot);
                }
            }
            let (Some(j), Some(home)) = (i.checked_sub(PROBE_RING_LEN), home) else {
                continue;
            };
            let rec = &recs[j];
            let mut slot = home;
            for _ in 0..self.cap {
                if self.ops.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    self.cancel.check_hot(self.ops)?;
                }
                self.ops += 1;
                let dst = &mut table[slot];
                if dst[KW] == 0 {
                    if self.table_len >= self.full_at {
                        self.filled = true;
                        return Ok(ControlFlow::Break(()));
                    }
                    *dst = *rec;
                    self.table_len += 1;
                    self.observed_n += 1;
                    self.cand.note(slot, true, dst);
                    break;
                }
                if keys_equal::<KW>(dst, rec) {
                    let was_below = self.cand.below(dst);
                    fold_count_min(dst, rec, KW, KW + 1);
                    self.observed_n += 1;
                    self.cand.note(slot, was_below, dst);
                    break;
                }
                slot = (slot + 1) & mask;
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

    /// Fallback probe loop for `key_words == 0` or `key_words > 5`; it records
    /// no count Top-K candidates, so the leaf reduces by full-table scan.
    fn visit_block_generic(&mut self, block: &[u64]) -> DataFusionResult<ControlFlow<()>> {
        self.cand.active = false;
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

/// Offers `rec` to the count Top-K heap unless the heap is full and `rec`'s
/// count is below its current threshold (equal counts still compete on keys).
///
/// # Errors
///
/// Returns [`DataFusionError`] if `poll` triggers cancellation.
#[inline]
fn offer_above_thr(
    sink: &mut ResultSink<'_>,
    k: usize,
    cfg: CountTopConfig<'_>,
    count_off: usize,
    rec: &[u64],
    poll: &mut CancelPoll<'_>,
) -> DataFusionResult<()> {
    if k == 0 || (sink.header.len as usize >= k && (rec[count_off] & !MOVING_BIT) < sink.header.thr)
    {
        return Ok(());
    }
    offer_count_topk(sink.result, sink.header, k, cfg, rec, poll)
}

/// Reduces a count Top-K leaf from its candidate list instead of scanning
/// every slot. `table` is the leaf table followed by exactly `cands.ids`
/// candidate slot ids. Adds the leaf's exact `cands.groups`, then rechecks
/// each candidate against the current threshold in ascending slot order, which
/// is the order the full-table scan offers them, so equal-count ties resolve
/// exactly as the scan would.
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] if `plan.result` is not count Top-K,
/// [`DataFusionError::Internal`] if a candidate id falls outside the table, or
/// [`DataFusionError`] on cancellation.
pub(super) fn reduce_count_candidates(
    plan: &OwnerPlan,
    desc: &RecordDesc,
    cancel: &CancelFlag,
    key_cmp: &KeyTieCmp,
    sink: &mut ResultSink<'_>,
    table: &mut [u64],
    cands: LeafCandidates,
) -> DataFusionResult<()> {
    let ResultForm::CountTopK { k, count_slot } = plan.result else {
        return Err(DataFusionError::Plan(
            "owner candidates require a count Top-K result".to_owned(),
        ));
    };
    let cfg = CountTopConfig {
        desc,
        count_slot,
        key_cmp,
    };
    let (rw, count_off) = (desc.words(), desc.slots[count_slot].offset);
    let (src, ids) = table.split_at_mut(table.len().saturating_sub(cands.ids));
    let mut poll = CancelPoll::with_flag(cancel, *sink.cancel_ops);
    sink.header.groups += cands.groups as u64;
    for (i, &id) in ids.iter().enumerate() {
        if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
            cancel.check_hot(i)?;
        }
        let off = usize::try_from(id).unwrap_or(usize::MAX).saturating_mul(rw);
        let rec = src.get(off..off.saturating_add(rw)).ok_or_else(|| {
            DataFusionError::Internal("owner candidate slot outside its table".to_owned())
        })?;
        offer_above_thr(sink, k, cfg, count_off, rec, &mut poll)?;
    }
    sink.header.write_to(sink.result);
    *sink.cancel_ops = poll.ops();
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
                if let Err(e) = offer_above_thr(sink, k, cfg, count_off, rec, &mut poll) {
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
    use std::collections::{BTreeMap, BTreeSet};

    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::oracle::engine::{MINCODE_NONE, SlotKind};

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
    /// Panics when any loop errors, when `desc` is not a 4x6, 4x7, 5x6, 5x7,
    /// or 5x8 shape, or when the loops disagree.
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
            pure_dedup: false,
            table_len: 0,
            observed_n: 0,
            filled: false,
            processed: 0,
            ops: 0,
            cand: CountCandidates::none(),
        };
        let cf_scal = match (desc.key_words, rw) {
            (4, 6) => p_scal
                .visit_block_spec::<4, 6, false>(block)
                .expect("scalar 4x6"),
            (4, 7) => p_scal
                .visit_block_spec::<4, 7, false>(block)
                .expect("scalar 4x7"),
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
            cand: CountCandidates::none(),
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

    /// Folds a 4x6 or 5x7 count/representative `block` through `visit_block`
    /// (the fused loop at depth zero) or the scalar reference loop.
    ///
    /// # Errors
    ///
    /// Returns the probe's error, such as query cancellation.
    fn fold_count_rep_with(
        probe: &mut TableProbe<'_>,
        block: &[u64],
        scalar: bool,
    ) -> DataFusionResult<ControlFlow<()>> {
        match (scalar, probe.desc.key_words) {
            (false, _) => probe.visit_block(block),
            (true, 4) => probe.visit_block_spec::<4, 6, false>(block),
            (true, _) => probe.visit_block_spec::<5, 7, false>(block),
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
        for kw in [4_usize, 5] {
            let desc = count_rep_desc(kw, kw);
            for n in [
                0,
                1,
                PROBE_RING_LEN - 1,
                PROBE_RING_LEN,
                PROBE_RING_LEN + 1,
                49,
            ] {
                let dups = (0..n as u64).map(|i| (i % 7, 1 + i % 3, 900 - i));
                let distinct = (0..n as u64).map(|i| (i, 1, i));
                for block in [count_rep_rows(kw, dups), count_rep_rows(kw, distinct)] {
                    for used_bits in [0, 64] {
                        let geometry = (64, fill_threshold(64), 2);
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
        for kw in [4_usize, 5] {
            let desc = count_rep_desc(kw, kw);
            let rows = (0_u64..60).map(|i| {
                let count = if i % 5 == 0 { (u64::MAX >> 1) - i } else { 1 };
                let moving = if i % 7 == 0 { MOVING_BIT } else { 0 };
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
        for kw in [4_usize, 5] {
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
        for kw in [4_usize, 5] {
            let desc = count_rep_desc(kw, kw);
            let block = count_rep_rows(kw, (0..60).map(|i| (i, 1, i)));
            let run = |scalar: bool| {
                let mut table = vec![0_u64; 256 * desc.words()];
                let geometry = (256, fill_threshold(256), 64);
                let mut probe = fresh_probe(
                    &mut table,
                    &desc,
                    &cancel,
                    geometry,
                    CountCandidates::none(),
                );
                // Skip the first-record poll so only the chain-step poll at
                // `ops == CANCEL_POLL_INTERVAL` observes the cancellation.
                (probe.processed, probe.ops) = (1, 1);
                let err = fold_count_rep_with(&mut probe, &block, scalar).expect_err("cancelled");
                assert!(err.to_string().contains("query cancelled"), "{err}");
                let state = (probe.ops, probe.table_len, probe.observed_n);
                (state, table)
            };
            let fused = run(false);
            assert_eq!(fused.0.0, CANCEL_POLL_INTERVAL);
            assert!(
                fused.0.1 > 0 && fused.0.1 < 60,
                "stops inside the chain walk"
            );
            assert_eq!(fused, run(true));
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
        for (kw, route_words) in [(4_usize, 2), (4, 4), (5, 2), (5, 5)] {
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
    /// [`PROBE_RING_LEN`] positions behind it folded. Neither the scalar loop
    /// (no lookahead) nor the pipelined loop (lookahead over accepted rows
    /// only) stops there. Covered for both key widths, narrow and full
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
        for (kw, route_words, depth, sub) in [4_usize, 5]
            .into_iter()
            .flat_map(|kw| [(kw, 2), (kw, kw)])
            .flat_map(|(kw, r)| [(kw, r, 1_u8, 3_u64), (kw, r, 2, 41)])
        {
            let desc = count_rep_desc(kw, route_words);
            let used_bits = 2 + 3 * u32::from(depth);
            let accepted =
                |r: &[u64]| KeyHash::of(&r[..route_words]).sub(2, u32::from(depth)) == sub;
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
                    (0, _) => probe.visit_block(block),
                    (1, 4) => probe.visit_block_spec::<4, 6, false>(block),
                    (1, _) => probe.visit_block_spec::<5, 7, false>(block),
                    (_, 4) => probe.visit_block_spec_pipelined::<4, 6, false>(block),
                    (_, _) => probe.visit_block_spec_pipelined::<5, 7, false>(block),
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
            for other in [1, 2] {
                let state = run(&cancelled, &block, other);
                assert!(
                    state.0 && state.1 != fused.1,
                    "loop {other} kw={kw} depth={depth}"
                );
            }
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
        for kw in [4_usize, 5] {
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
            reduce_src_into_result(&plan, &desc, &cancel, &key_cmp, &mut sink, &warm)
                .expect("warm");
            match cands {
                None => reduce_src_into_result(&plan, &desc, &cancel, &key_cmp, &mut sink, &leaf),
                Some(ids) => {
                    let n = ids.len();
                    let mut table = [&leaf[..], &ids].concat();
                    let c = LeafCandidates { groups: 3, ids: n };
                    reduce_count_candidates(
                        &plan, &desc, &cancel, &key_cmp, &mut sink, &mut table, c,
                    )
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
}
