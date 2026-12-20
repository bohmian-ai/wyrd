//! Width-specialized Round-1 / Round-2 table probing and direct distinct
//! pair-to-accumulator folding helpers.

use std::ops::ControlFlow;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_expr_common::binary_view_map::prefetch_slice_element;

use super::distinct::{
    acc_home_used_bits, acc_key_eq, acc_key_hashes, fold_pair_into_distinct_accumulator,
    init_distinct_accumulator_in_place,
};
use super::owner::OwnerFailureKind;
use super::region::{MAX_RUNS, OwnerPlan, RUN_DIR_OFF, RUN_OFF, ResultForm};
use super::topk::{
    CancelFlag, CancelPoll, CountTopConfig, KeyTieCmp, OwnerHeader, offer_count_topk, pack_u32_pair,
};
#[cfg(test)]
use super::topk::{KeyTopConfig, offer_key_topk};
use super::{DistinctDesc, FoldDesc, MOVING_BIT, RecordDesc, SlotKind, copy_words, fold_record};
use crate::storage::dictionary::key::{KeyHash, KeyHashStream};

mod aggregate_fold;
pub(crate) use aggregate_fold::HitLayout;
#[cfg(test)]
pub(crate) use aggregate_fold::fused_kernel_blocks;
use aggregate_fold::hash_counted;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use aggregate_fold::q11_pair_kernel_blocks;
#[cfg(test)]
pub(super) use aggregate_fold::{FUSED_KERNELS, KernelId};

/// Cancellation check cadence inside table probing loops.
const CANCEL_POLL_INTERVAL: usize = 1024;

/// Lookahead ring depth (in input records) for software-pipelined table probing.
const PROBE_RING_LEN: usize = 16;

/// Bitmask for indexing into the power-of-two [`PROBE_RING_LEN`] ring buffer.
const PROBE_RING_MASK: usize = PROBE_RING_LEN - 1;

/// Fixed-size pipelined `pure_dedup` block counters indexed by `KW - 1`
/// (index `4` catches any unexpected shape).
#[cfg(any(test, feature = "test-support"))]
static PIPELINED_PURE_DEDUP: [std::sync::atomic::AtomicUsize; 5] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; 5];

/// Maximum entries per open-addressed hash table fill (~87.5%, matching `owner.rs`).
#[inline]
#[must_use]
const fn fill_threshold(cap: usize) -> usize {
    let slack = cap / 8;
    cap - if slack > 1 { slack } else { 1 }
}

/// Compares `KW` fixed key words without calling dynamic slice `memcmp`.
///
/// # Panics
///
/// Panics if `a.len() < KW` or `b.len() < KW`.
#[inline]
#[must_use]
pub(crate) fn keys_equal<const KW: usize>(a: &[u64], b: &[u64]) -> bool {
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
pub(crate) fn hash_fixed<const KW: usize>(words: &[u64]) -> KeyHash {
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    let mut fold = ValidFold::open(dst, src, v_off);
    for (j, op) in (0_u32..).zip(ops) {
        match *op {
            SlotAdd::Count(off) => fold.count(j, usize::from(off)),
            SlotAdd::Sum(off) => fold.sum(j, usize::from(off)),
            SlotAdd::Avg(off) => fold.avg(j, usize::from(off)),
        }
    }
    fold.close();
}

/// One validity-tracked record fold in progress: the single owner of the
/// `Count`, integer sum, `AvgF64`, and implicit-sentinel hit arithmetic that
/// both [`fold_valid_adds`] and the fixed-offset fused kernels run.
///
/// Every update matches [`fold_record`] word-for-word: slot `j` folds only
/// when bit `1 << j` of the source validity word is set and then turns valid
/// in the destination, the `null_seen` byte (`0xff00`) merges, and
/// [`Self::close`] stores the validity word only when it changed. `AvgF64`
/// keeps Wyrd's generic average state, an `f64` sum at the slot offset and a
/// `u64` count in the word after it, so a fused kernel and the generic fold
/// produce identical records.
struct ValidFold<'a> {
    /// Destination record.
    dst: &'a mut [u64],
    /// Source record folded into `dst`.
    src: &'a [u64],
    /// Word offset of the validity word.
    v_off: usize,
    /// Source validity word.
    sv: u64,
    /// Destination validity word before this fold.
    prev: u64,
    /// Destination validity word after the slots folded so far.
    dv: u64,
}

impl<'a> ValidFold<'a> {
    /// Opens a fold of `src` into `dst` under the validity word at `v_off`,
    /// merging the source `null_seen` byte.
    ///
    /// # Panics
    ///
    /// Panics if `v_off` falls outside `dst` or `src`.
    #[inline]
    fn open(dst: &'a mut [u64], src: &'a [u64], v_off: usize) -> Self {
        let (sv, prev) = (src[v_off], dst[v_off]);
        let dv = prev | (u64::from((sv & 0xff00) != 0) << 8);
        Self {
            dst,
            src,
            v_off,
            sv,
            prev,
            dv,
        }
    }

    /// Returns whether slot `j` is valid in the source, marking it valid in
    /// the destination when it is.
    #[inline]
    fn take(&mut self, j: u32) -> bool {
        let bit = 1_u64 << j;
        let valid = (self.sv & bit) != 0;
        self.dv |= if valid { bit } else { 0 };
        valid
    }

    /// Folds `Count` slot `j` at word `o`: adds the source count without its
    /// moving bit.
    ///
    /// # Panics
    ///
    /// Panics if `o` falls outside `dst` or `src`.
    #[inline]
    fn count(&mut self, j: u32, o: usize) {
        if self.take(j) {
            self.dst[o] = self.dst[o].wrapping_add(self.src[o] & !MOVING_BIT);
        }
    }

    /// Folds integer sum slot `j` at word `o` with a wrapping two's-complement
    /// add.
    ///
    /// # Panics
    ///
    /// Panics if `o` falls outside `dst` or `src`.
    #[inline]
    fn sum(&mut self, j: u32, o: usize) {
        if self.take(j) {
            self.dst[o] = self.dst[o].wrapping_add(self.src[o]);
        }
    }

    /// Folds `AvgF64` slot `j` at words `o` (`f64` sum, taken as-is when the
    /// destination slot was invalid) and `o + 1` (`u64` count, wrapping add).
    ///
    /// # Panics
    ///
    /// Panics if `o + 1` falls outside `dst` or `src`.
    #[inline]
    fn avg(&mut self, j: u32, o: usize) {
        if self.take(j) {
            let sum = f64::from_bits(self.src[o]);
            let folded = if (self.prev & (1_u64 << j)) == 0 {
                sum
            } else {
                f64::from_bits(self.dst[o]) + sum
            };
            self.dst[o] = folded.to_bits();
            self.dst[o + 1] = self.dst[o + 1].wrapping_add(self.src[o + 1]);
        }
    }

    /// Folds implicit `Count` sentinel slot `j` at word `o`: adds the source
    /// count less its opening `1` (without its moving bit, never below zero).
    ///
    /// # Panics
    ///
    /// Panics if `o` falls outside `dst` or `src`.
    #[inline]
    fn implicit(&mut self, j: u32, o: usize) {
        if self.take(j) {
            self.dst[o] = self.dst[o].wrapping_add((self.src[o] & !MOVING_BIT).saturating_sub(1));
        }
    }

    /// Stores the merged validity word when it changed.
    #[inline]
    fn close(self) {
        if self.dv != self.prev {
            self.dst[self.v_off] = self.dv;
        }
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
/// validity word, the layout [`aggregate_fold::HitLayout::CountRep`] folds
/// with compile-time offsets.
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
    /// descriptor's key width; routing follows [`Self::keeps`].
    ///
    /// # Panics
    ///
    /// Panics if `rec` is shorter than `KW` words (or `route_words` when that
    /// is narrower).
    #[inline]
    fn home_of<const KW: usize>(&self, rec: &[u64]) -> Option<usize> {
        let h = hash_fixed::<KW>(rec);
        self.keeps::<KW>(h, rec).then(|| self.home(h))
    }

    /// Returns whether subdivision routing keeps `rec`, whose `KW`-word key
    /// hashes to `h`: always at depth zero, else when the route hash (`h`
    /// when `route_words` covers the key, else the hash of the leading
    /// `route_words` key words) selects this sub-partition.
    ///
    /// # Panics
    ///
    /// Panics if a narrower route reads past the end of `rec`.
    #[inline]
    fn keeps<const KW: usize>(&self, h: KeyHash, rec: &[u64]) -> bool {
        if self.depth == 0 {
            return true;
        }
        let route = if self.route_words >= KW {
            h
        } else {
            KeyHash::of(&rec[..self.route_words])
        };
        route.sub(self.pbits, self.depth) == self.sub
    }

    /// Returns the home slot of full key hash `h` in this table.
    #[inline]
    const fn home(&self, h: KeyHash) -> usize {
        h.home(self.cap_bits, self.used_bits)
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
    /// Count of 2-key 4-word compact `CountRep` blocks folded by this probe.
    pub(super) compact_2x4_blocks: u64,
    /// Count of 2-key 4-word compact `CountRep` records folded by this probe.
    pub(super) compact_2x4_records: u64,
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
    /// dispatching once per block on `(key_words, record_words, pure_dedup)`;
    /// layouts [`aggregate_fold::HitLayout`] admits take its fused kernels.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation or floating-point overflow.
    pub(super) fn visit_block(&mut self, block: &[u64]) -> DataFusionResult<ControlFlow<()>> {
        let kw = self.desc.key_words;
        let rw = self.desc.words();
        if self.pure_dedup {
            return match (kw, rw) {
                (1, 2) => self.visit_block_spec_pipelined::<1, 2, true>(block),
                (2, 3) => self.visit_block_spec_pipelined::<2, 3, true>(block),
                (3, 4) => self.visit_block_spec_pipelined::<3, 4, true>(block),
                (4, 5) => self.visit_block_spec_pipelined::<4, 5, true>(block),
                (1, _) => self.visit_block_spec::<1, 0, true>(block),
                (2, _) => self.visit_block_spec::<2, 0, true>(block),
                (3, _) => self.visit_block_spec::<3, 0, true>(block),
                (4, _) => self.visit_block_spec::<4, 0, true>(block),
                _ => self.visit_block_generic(block),
            };
        }
        if let Some(flow) = self.fold_admitted(block) {
            return flow;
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
    /// [`PROBE_RING_LEN`]-entry key-hash ring, advanced per input record as
    /// the fused kernels advance theirs: record `i` takes its hash from ring
    /// position `i`, refills it with record `i + PROBE_RING_LEN`'s hash
    /// (prefetching its home slot), and only then is routed, so records sent
    /// to another sub-partition still advance the ring. Kept records fold
    /// through [`Self::probe_one_slot`] in strict input order; records are
    /// counted as processed, and cancellation polled, as they are hashed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation or a failed record fold.
    fn visit_block_spec_pipelined<const KW: usize, const RW: usize, const PURE_DEDUP: bool>(
        &mut self,
        block: &[u64],
    ) -> DataFusionResult<ControlFlow<()>> {
        #[cfg(any(test, feature = "test-support"))]
        if PURE_DEDUP {
            let idx = if (1..=4).contains(&KW) && RW == KW + 1 {
                KW - 1
            } else {
                4
            };
            PIPELINED_PURE_DEDUP[idx].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let params = self.loop_params::<RW>();
        let rw = params.rw;
        let n_recs = block.len() / rw;
        let rec_at = |i: usize| &block[i * rw..(i + 1) * rw];
        let mut ring = [KeyHash::word(0); PROBE_RING_LEN];
        for (i, h) in ring.iter_mut().enumerate().take(n_recs) {
            *h = hash_counted::<KW>(self.cancel, &mut self.processed, rec_at(i))?;
            prefetch_slice_element(self.table, params.home(*h) * rw);
        }
        for i in 0..n_recs {
            let h = ring[i & PROBE_RING_MASK];
            let ahead = i + PROBE_RING_LEN;
            if ahead < n_recs {
                let next = hash_counted::<KW>(self.cancel, &mut self.processed, rec_at(ahead))?;
                prefetch_slice_element(self.table, params.home(next) * rw);
                ring[i & PROBE_RING_MASK] = next;
            }
            let rec = rec_at(i);
            if params.keeps::<KW>(h, rec)
                && self
                    .probe_one_slot::<KW, RW, PURE_DEDUP>(rec, params.home(h), params)?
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
/// directly into the open-addressed accumulator table `acc_table`, whose
/// `acc_table.len() / acc_rw` slots must be a power of two, when group keys
/// are already colocated on the current owner.
///
/// `used_bits` are the route-hash bits that partitioning and subdivision
/// consumed to reach this leaf; homing skips them whenever the accumulator
/// hash is that route hash (see [`acc_home_used_bits`]). When fewer than
/// `log2(acc_cap)` unconsumed bits would remain, it instead homes on the
/// [`KeyHash::word`] remix of the whole hash so every home bit carries
/// entropy and the leaf never piles into a few low slots.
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
    used_bits: u32,
    cancel: &CancelFlag,
) -> DataFusionResult<bool> {
    let pair_desc = &fold.record;
    let acc_desc = &fold.accumulator;
    let pair_rw = pair_desc.words();
    let pair_sentinel = pair_desc.sentinel();
    let acc_rw = acc_desc.words();
    let acc_sentinel = acc_desc.sentinel();
    let acc_cap = acc_table.len() / acc_rw.max(1);
    if acc_cap == 0 || !acc_cap.is_power_of_two() {
        return Ok(false);
    }
    let full_at = fill_threshold(acc_cap);
    let cap_bits = acc_cap.trailing_zeros();
    let skip_bits = acc_home_used_bits(pair_desc, acc_desc, distinct, used_bits);
    let remix = skip_bits.saturating_add(cap_bits) > 64;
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
        let mut slot = if remix {
            KeyHash::word(full_h.bits()).home(cap_bits, 0)
        } else {
            full_h.home(cap_bits, skip_bits)
        };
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
mod tests;
