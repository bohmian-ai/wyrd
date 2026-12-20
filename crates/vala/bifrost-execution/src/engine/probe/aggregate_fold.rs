//! Fused, software-pipelined probe loops whose hit update is a kernel
//! monomorphized per admitted record layout and key width: compact
//! count/representative records (`2x4`, `3x5`, `4x6`, `5x7`), `COUNT` / `SUM` / `AVG`
//! records (`1x6`, `2x7`), `AVG` / `COUNT` records with an implicit count
//! sentinel (`1x6`, `2x7`), and single-representative `COUNT(DISTINCT)`
//! pair records (Q11's identity `4x6` and nullable `5x8`).
//!
//! The layout is bound once per block, before the record loop; a hit then
//! runs the kernel's straight-line loads, adds, and stores at constant
//! offsets, with no per-hit slot iteration, enum match, or indirect call.
//! Every loop folds `block` word-for-word as the scalar loops do, in strict
//! input order, with the same insertion, saturation, collision, candidate,
//! and cancellation behavior.

use std::ops::ControlFlow;

use datafusion::error::Result as DataFusionResult;
use datafusion::physical_expr_common::binary_view_map::prefetch_slice_element;

use super::{
    CANCEL_POLL_INTERVAL, CancelFlag, KeyHash, MOVING_BIT, PROBE_RING_LEN, PROBE_RING_MASK,
    ProbeLoopParams, RecordDesc, SlotKind, TableProbe, ValidFold, fold_count_min, hash_fixed,
    is_count_rep_layout, keys_equal,
};

/// Monomorphized fused kernel instance: layout, key words, record words.
#[cfg(any(test, feature = "test-support"))]
pub(in crate::engine) type KernelId = (HitLayout, usize, usize);

/// Fused kernel instances with each descriptor that selected one and the
/// blocks it folded, so tests prove which monomorphized kernel a query's
/// descriptor ran.
#[cfg(any(test, feature = "test-support"))]
pub(in crate::engine) static FUSED_KERNELS: std::sync::Mutex<Vec<(KernelId, RecordDesc, usize)>> =
    std::sync::Mutex::new(Vec::new());

/// Returns how many blocks Q11's `COUNT(DISTINCT)` pair kernel has folded so
/// far in this process for its exact descriptor: the proven non-null
/// `PairRep` `4x6` identity `[g, fp lo, fp hi, arg][MinCode][Count]` when
/// `nullable` is `false`, and the `PairRepVal` `5x8` image with its validity
/// word at offset `7` when `true`.
///
/// Read-only evidence of which monomorphized kernel a query's descriptor
/// ran, for callers that plan through a production provider.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn q11_pair_kernel_blocks(nullable: bool) -> usize {
    let (layout, kw, validity) = if nullable {
        (HitLayout::PairRepVal, 5, Some(7))
    } else {
        (HitLayout::PairRep, 4, None)
    };
    let rw = kw + 2 + usize::from(validity.is_some());
    let slots = [(SlotKind::MinCode, kw), (SlotKind::Count, kw + 1)];
    let seen = FUSED_KERNELS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    seen.iter()
        .filter(|(id, desc, _)| {
            *id == (layout, kw, rw)
                && desc.key_words == kw
                && desc.words() == rw
                && desc.sentinel == kw + 1
                && desc.validity == validity
                && desc.implicit_count
                && desc.slots.iter().map(|s| (s.kind, s.offset)).eq(slots)
        })
        .map(|(_, _, blocks)| blocks)
        .sum()
}

/// Returns how many blocks the fused kernel `(layout, kw, rw)` has folded so
/// far in this process, reusing the recorded kernel identity without
/// re-classifying `RecordDesc`.
#[cfg(test)]
pub(crate) fn fused_kernel_blocks(layout: HitLayout, kw: usize, rw: usize) -> usize {
    let seen = FUSED_KERNELS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    seen.iter()
        .filter(|(id, _, _)| *id == (layout, kw, rw))
        .map(|(_, _, blocks)| blocks)
        .sum()
}

/// Record layout a fused hit kernel folds with compile-time offsets.
///
/// Each validity-tracked layout is the physical order [`RecordDesc::try_new`]
/// builds: `[key; KW][slots][implicit Count?][validity]`, one validity word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HitLayout {
    /// `[key; KW][Count sentinel][MinCode]` without validity
    /// ([`is_count_rep_layout`]): `COUNT(*)` with a representative.
    CountRep,
    /// `[key; KW][Count sentinel][SumI64][AvgF64 sum, count][validity]`:
    /// `COUNT(*), SUM(int), AVG(x)`.
    CountSumAvg,
    /// `[key; KW][AvgF64 sum, count][Count][implicit Count sentinel]
    /// [validity]`: `AVG(x), COUNT(*)`.
    AvgCount,
    /// `[key; KW][MinCode][implicit Count sentinel]` without validity: a
    /// proven non-null `COUNT(DISTINCT)` pair carrying one dictionary group
    /// representative (Q11's `[g, fp lo, fp hi, arg]` identity).
    PairRep,
    /// `[key; KW][MinCode][implicit Count sentinel][validity]`: the nullable
    /// single-representative `COUNT(DISTINCT)` pair (Q11's
    /// `[g, fp lo, fp hi, arg, flags]` image).
    PairRepVal,
}

impl HitLayout {
    /// Classifies `desc` into the layout whose kernel matches
    /// [`fold_record`](super::fold_record) word-for-word, or `None` for any
    /// other layout (group sentinels, other slot kinds, orders, or offsets).
    #[must_use]
    pub(crate) fn of(desc: &RecordDesc) -> Option<Self> {
        use SlotKind::{AvgF64, Count, MinCode, SumI64};
        if is_count_rep_layout(desc) {
            Some(Self::CountRep)
        } else if Self::matches(desc, &[Count, SumI64, AvgF64], Some(0), true) {
            Some(Self::CountSumAvg)
        } else if Self::matches(desc, &[AvgF64, Count], None, true) {
            Some(Self::AvgCount)
        } else if Self::matches(desc, &[MinCode], None, false) {
            Some(Self::PairRep)
        } else if Self::matches(desc, &[MinCode], None, true) {
            Some(Self::PairRepVal)
        } else {
            None
        }
    }

    /// Returns whether `desc` is exactly the layout [`RecordDesc::try_new`]
    /// builds from `kinds`, `sentinel_slot` (`None` appends an implicit
    /// `Count` sentinel), and `validity`: same slot kinds and offsets,
    /// sentinel, single trailing validity word when `validity` (none
    /// otherwise), and stride, and no group sentinel.
    ///
    /// # Panics
    ///
    /// Panics if `sentinel_slot` is `Some(i)` with `i >= kinds.len()`.
    fn matches(
        desc: &RecordDesc,
        kinds: &[SlotKind],
        sentinel_slot: Option<usize>,
        validity: bool,
    ) -> bool {
        let implicit = sentinel_slot.is_none();
        let want = kinds.iter().chain(implicit.then_some(&SlotKind::Count));
        if desc.group_sentinel
            || desc.implicit_count != implicit
            || desc.slots.len() != kinds.len() + usize::from(implicit)
        {
            return false;
        }
        let mut off = desc.key_words;
        for (slot, &kind) in desc.slots.iter().zip(want) {
            if slot.kind != kind || slot.offset != off {
                return false;
            }
            off += kind.words();
        }
        let sentinel = sentinel_slot.map_or(off - 1, |i| desc.slots[i].offset);
        desc.sentinel == sentinel
            && desc.validity == validity.then_some(off)
            && desc.words() == off + usize::from(validity)
    }
}

/// Hit update of one [`HitLayout`], monomorphized per key width `KW` and
/// record width `RW` so every slot, validity, and sentinel offset is a
/// compile-time constant: a hit runs straight-line fixed-offset loads, adds,
/// and stores with no slot loop, enum match, or indirect call.
///
/// Implementors are type-level kernel selectors for
/// [`TableProbe::fold_fixed_block`]; they carry no state.
pub(super) trait HitKernel {
    /// Layout this kernel folds, recorded as test evidence of the instance
    /// a descriptor ran.
    #[cfg(any(test, feature = "test-support"))]
    const LAYOUT: HitLayout;

    /// Folds key-equal `src` into `dst` word-for-word as
    /// [`fold_record`](super::fold_record) does for [`Self::LAYOUT`] at `KW`
    /// key words.
    ///
    /// # Panics
    ///
    /// Panics if `RW` is narrower than [`Self::LAYOUT`] at `KW` key words;
    /// every instance [`TableProbe::fold_admitted`] dispatches fits.
    fn fold<const KW: usize, const RW: usize>(dst: &mut [u64; RW], src: &[u64; RW]);
}

/// Kernel for [`HitLayout::CountRep`]: count add at `KW`, lower
/// representative at `KW + 1`.
pub(super) struct CountRepHit;

impl HitKernel for CountRepHit {
    #[cfg(any(test, feature = "test-support"))]
    const LAYOUT: HitLayout = HitLayout::CountRep;

    #[inline]
    fn fold<const KW: usize, const RW: usize>(dst: &mut [u64; RW], src: &[u64; RW]) {
        fold_count_min(dst, src, KW, KW + 1);
    }
}

/// Kernel for [`HitLayout::CountSumAvg`]: `Count` at `KW` (bit 0), `SumI64`
/// at `KW + 1` (bit 1), `AvgF64` at `KW + 2..=KW + 3` (bit 2), validity at
/// `KW + 4`.
///
/// The average keeps Wyrd's generic `AvgF64` state (`f64` sum, `u64` count
/// one word later) through [`ValidFold`], the same arithmetic the generic
/// fold's validity path runs, so results never diverge.
pub(super) struct CountSumAvgHit;

impl HitKernel for CountSumAvgHit {
    #[cfg(any(test, feature = "test-support"))]
    const LAYOUT: HitLayout = HitLayout::CountSumAvg;

    #[inline]
    fn fold<const KW: usize, const RW: usize>(dst: &mut [u64; RW], src: &[u64; RW]) {
        let mut fold = ValidFold::open(dst, src, KW + 4);
        fold.count(0, KW);
        fold.sum(1, KW + 1);
        fold.avg(2, KW + 2);
        fold.close();
    }
}

/// Kernel for [`HitLayout::AvgCount`]: `AvgF64` at `KW..=KW + 1` (bit 0),
/// `Count` at `KW + 2` (bit 1), implicit `Count` sentinel at `KW + 3`
/// (bit 2), validity at `KW + 4`.
///
/// The average keeps Wyrd's generic `AvgF64` state (`f64` sum, `u64` count
/// one word later) through [`ValidFold`], so results never diverge from the
/// generic fold.
pub(super) struct AvgCountHit;

impl HitKernel for AvgCountHit {
    #[cfg(any(test, feature = "test-support"))]
    const LAYOUT: HitLayout = HitLayout::AvgCount;

    #[inline]
    fn fold<const KW: usize, const RW: usize>(dst: &mut [u64; RW], src: &[u64; RW]) {
        let mut fold = ValidFold::open(dst, src, KW + 4);
        fold.avg(0, KW);
        fold.count(1, KW + 2);
        fold.implicit(2, KW + 3);
        fold.close();
    }
}

/// Kernel for [`HitLayout::PairRep`]: lower representative at `KW`, implicit
/// `Count` sentinel at `KW + 1`.
///
/// Matches [`fold_record`](super::fold_record) without a validity word: the
/// representative keeps the plain minimum (an absent one is
/// [`MINCODE_NONE`](super::super::MINCODE_NONE), the largest word, and never
/// wins), and the sentinel adds the source count less its opening `1`.
///
/// # Panics
///
/// [`HitKernel::fold`] panics if `RW < KW + 2`.
pub(super) struct PairRepHit;

impl HitKernel for PairRepHit {
    #[cfg(any(test, feature = "test-support"))]
    const LAYOUT: HitLayout = HitLayout::PairRep;

    #[inline]
    fn fold<const KW: usize, const RW: usize>(dst: &mut [u64; RW], src: &[u64; RW]) {
        dst[KW] = dst[KW].min(src[KW]);
        dst[KW + 1] = dst[KW + 1].wrapping_add((src[KW + 1] & !MOVING_BIT).saturating_sub(1));
    }
}

/// Kernel for [`HitLayout::PairRepVal`]: `MinCode` representative at `KW`
/// (bit 0), implicit `Count` sentinel at `KW + 1` (bit 1), validity at
/// `KW + 2`.
///
/// Matches [`fold_record`](super::fold_record): a valid source
/// representative replaces an invalid destination one or a higher one, and
/// [`ValidFold`] merges the sentinel, validity bits, and `null_seen`.
///
/// # Panics
///
/// [`HitKernel::fold`] panics if `RW < KW + 3`.
pub(super) struct PairRepValHit;

impl HitKernel for PairRepValHit {
    #[cfg(any(test, feature = "test-support"))]
    const LAYOUT: HitLayout = HitLayout::PairRepVal;

    #[inline]
    fn fold<const KW: usize, const RW: usize>(dst: &mut [u64; RW], src: &[u64; RW]) {
        let mut fold = ValidFold::open(dst, src, KW + 2);
        if fold.take(0) && ((fold.prev & 1) == 0 || src[KW] < fold.dst[KW]) {
            fold.dst[KW] = src[KW];
        }
        fold.implicit(1, KW + 1);
        fold.close();
    }
}

/// Polls cancellation on the [`CANCEL_POLL_INTERVAL`] cadence of
/// `processed`, counts `rec` as processed, and returns its `KW`-word key hash.
///
/// # Errors
///
/// Returns [`datafusion::error::DataFusionError`] when the cadence check
/// observes cancellation, before `rec` is counted.
///
/// # Panics
///
/// Panics if `rec` is shorter than `KW` words.
#[inline]
pub(super) fn hash_counted<const KW: usize>(
    cancel: &CancelFlag,
    processed: &mut usize,
    rec: &[u64],
) -> DataFusionResult<KeyHash> {
    if processed.is_multiple_of(CANCEL_POLL_INTERVAL) {
        cancel.check_hot(*processed)?;
    }
    *processed += 1;
    Ok(hash_fixed::<KW>(rec))
}

impl TableProbe<'_> {
    /// Folds `block` through the fused kernel [`HitLayout::of`] binds for the
    /// descriptor at a supported key width, else returns `None` so the caller
    /// keeps its general loops.
    ///
    /// # Errors
    ///
    /// The returned result carries [`Self::fold_fixed_block`]'s errors.
    pub(super) fn fold_admitted(
        &mut self,
        block: &[u64],
    ) -> Option<DataFusionResult<ControlFlow<()>>> {
        Some(match (HitLayout::of(self.desc)?, self.desc.key_words) {
            (HitLayout::CountRep, 2) if self.desc.words() == 4 => {
                if crate::diagnostics::work_diagnostics_enabled() && block.len() >= 4 {
                    tracing::info!(
                        target: "bifrost_execution::work_diag",
                        event = "compact_kernel_dispatch",
                        record_words = 4_u64,
                        records = u64::try_from(block.len() / 4).unwrap_or(u64::MAX),
                    );
                }
                self.fold_fixed_block::<CountRepHit, 2, 4>(block)
            }
            (HitLayout::CountRep, 3) if self.desc.words() == 5 => {
                self.fold_fixed_block::<CountRepHit, 3, 5>(block)
            }
            (HitLayout::CountRep, 4) => self.fold_fixed_block::<CountRepHit, 4, 6>(block),
            (HitLayout::CountRep, 5) => self.fold_fixed_block::<CountRepHit, 5, 7>(block),
            (HitLayout::CountSumAvg, 1) => self.fold_fixed_block::<CountSumAvgHit, 1, 6>(block),
            (HitLayout::CountSumAvg, 2) => self.fold_fixed_block::<CountSumAvgHit, 2, 7>(block),
            (HitLayout::AvgCount, 1) => self.fold_fixed_block::<AvgCountHit, 1, 6>(block),
            (HitLayout::AvgCount, 2) => self.fold_fixed_block::<AvgCountHit, 2, 7>(block),
            (HitLayout::PairRep, 4) => self.fold_fixed_block::<PairRepHit, 4, 6>(block),
            (HitLayout::PairRepVal, 5) => self.fold_fixed_block::<PairRepValHit, 5, 8>(block),
            _ => return None,
        })
    }

    /// Records that kernel `K` at `(KW, RW)` folded a block for this
    /// descriptor.
    #[cfg(any(test, feature = "test-support"))]
    fn note_kernel<K: HitKernel, const KW: usize, const RW: usize>(&self) {
        let id = (K::LAYOUT, KW, RW);
        let mut seen = FUSED_KERNELS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match seen.iter_mut().find(|(i, d, _)| *i == id && d == self.desc) {
            Some((_, _, blocks)) => *blocks += 1,
            None => seen.push((id, self.desc.clone(), 1)),
        }
    }

    /// Dispatches `block` through [`Self::fold_fixed_block_inner`], specializing
    /// `ROOT` so root blocks retain prefetched home slots and skip subdivision
    /// route checks.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] on cancellation.
    ///
    /// # Panics
    ///
    /// Panics if `K`'s layout at `KW` or the descriptor's sentinel lies past
    /// `RW` words, or if a non-root route prefix reads past `rec`.
    fn fold_fixed_block<K: HitKernel, const KW: usize, const RW: usize>(
        &mut self,
        block: &[u64],
    ) -> DataFusionResult<ControlFlow<()>> {
        #[cfg(any(test, feature = "test-support"))]
        self.note_kernel::<K, KW, RW>();
        if self.depth == 0 {
            self.fold_fixed_block_inner::<K, KW, RW, true>(block)
        } else {
            self.fold_fixed_block_inner::<K, KW, RW, false>(block)
        }
    }

    /// Hashes `rec` with cancellation polling, computes and prefetches its home
    /// slot, and encodes either the home slot index (`ROOT`) or full 64-bit
    /// hash word for the probe ring.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] on cancellation.
    ///
    /// # Panics
    ///
    /// Panics if `rec` is shorter than `KW` words or a home slot index does not
    /// fit in `u64`.
    #[inline]
    fn prepare_ring_entry<const KW: usize, const RW: usize, const ROOT: bool>(
        cancel: &CancelFlag,
        processed: &mut usize,
        params: &ProbeLoopParams,
        table: &[[u64; RW]],
        rec: &[u64; RW],
    ) -> DataFusionResult<u64> {
        let h = hash_counted::<KW>(cancel, processed, rec)?;
        let home = params.home(h);
        prefetch_slice_element(table, home);
        Ok(if ROOT {
            u64::try_from(home).expect("home slot fits in u64")
        } else {
            h.bits()
        })
    }

    /// Fused probe loop over `[u64; RW]` records with `KW` key words whose
    /// hits fold through kernel `K`.
    ///
    /// The ring is seeded with the first [`PROBE_RING_LEN`] records, each home
    /// slot prefetched. When `ROOT` is `true`, the ring stores prefetched home
    /// slot indices directly so root blocks hash and compute `home` once and
    /// skip subdivision route checks; when `ROOT` is `false`, it stores full
    /// 64-bit key hashes so subdivisions preserve `params.keeps` semantics for
    /// narrower route prefixes.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError`] on cancellation.
    ///
    /// # Panics
    ///
    /// Panics if `K`'s layout at `KW` or the descriptor's sentinel lies past
    /// `RW` words, if a home slot index does not fit in the ring word, or if a
    /// non-root route prefix reads past `rec`.
    fn fold_fixed_block_inner<K: HitKernel, const KW: usize, const RW: usize, const ROOT: bool>(
        &mut self,
        block: &[u64],
    ) -> DataFusionResult<ControlFlow<()>> {
        let params = self.loop_params::<RW>();
        let recs = block.as_chunks::<RW>().0;
        let table = self.table.as_chunks_mut::<RW>().0;
        let (cancel, processed) = (self.cancel, &mut self.processed);
        let mut ring = [0_u64; PROBE_RING_LEN];
        for (entry, rec) in ring.iter_mut().zip(recs) {
            *entry =
                Self::prepare_ring_entry::<KW, RW, ROOT>(cancel, processed, &params, table, rec)?;
        }
        for (i, rec) in recs.iter().enumerate() {
            let entry = ring[i & PROBE_RING_MASK];
            if let Some(ahead) = recs.get(i + PROBE_RING_LEN) {
                ring[i & PROBE_RING_MASK] = Self::prepare_ring_entry::<KW, RW, ROOT>(
                    cancel, processed, &params, table, ahead,
                )?;
            }
            let mut slot = if ROOT {
                usize::try_from(entry).expect("home slot fits in usize")
            } else {
                let h = KeyHash::from_bits(entry);
                if !params.keeps::<KW>(h, rec) {
                    continue;
                }
                params.home(h)
            };
            for _ in 0..params.cap {
                if self.ops.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    cancel.check_hot(self.ops)?;
                }
                self.ops += 1;
                let dst = &mut table[slot];
                if dst[params.sentinel] == 0 {
                    if self.table_len >= params.full_at {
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
                    K::fold::<KW, RW>(dst, rec);
                    self.observed_n += 1;
                    self.cand.note(slot, was_below, dst);
                    break;
                }
                slot = (slot + 1) & params.mask;
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}
