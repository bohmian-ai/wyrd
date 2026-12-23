//! Observed-only dense round-1 direct index and multi-depth replay suppression.

use datafusion::error::{DataFusionError, Result as DataFusionResult};

use super::distinct::{copy_accumulator_key_words, extract_pair_tag_and_flag};
use super::region::{DENSE_HDR_BYTES, OwnerPlan, dense_idx_bytes, dense_slot_byte_offset};
use super::t1::T1;
use super::{
    FoldDesc, MINCODE_NONE, SlotKind, fold_slot_between, record_null_seen, record_valid,
    set_record_null_seen, set_record_valid,
};
use crate::storage::dictionary::key::MAX_ROUTE_BITS;

/// Maximum number of split depths tracked by dense replay suppression (`22`).
pub(crate) const FILL_DEPTHS: usize =
    (MAX_ROUTE_BITS / crate::storage::dictionary::key::SUB_SPLIT_BITS) as usize + 1;

/// Dense header word indices (`27` words = `216` bytes).
const DENSE_W_GROUPS: usize = 0; // u32 low: groups, u32 high: appended
const DENSE_W_SHAPE: usize = 1; // u32 low: rider_entries, u32 high: shape
const DENSE_W_BAD: usize = 2; // u32 low: bad, u32 high: ident
const DENSE_W_LO: usize = 3; // i64: domain lower bound
pub(crate) const DENSE_W_POS: usize = 4; // u64: stream pos
const DENSE_W_FILL_BASE: usize = 5; // 22 u64 words: 5..27

/// Typed outcome for dense round-1 indexing attempts so out-of-domain keys
/// trigger full ordinary replay without string-matched errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DenseOutcome {
    /// Every visited key fell inside `[lo, lo + span)`.
    Ok,
    /// At least one key fell outside `[lo, lo + span)`.
    InvalidDomain,
}

/// Packs two `u32` words into one `u64` word.
#[inline]
#[must_use]
const fn pack_u32(lo: u32, hi: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// Unpacks two `u32` words from one `u64` word.
#[inline]
#[must_use]
const fn unpack_u32(w: u64) -> (u32, u32) {
    let bs = w.to_le_bytes();
    (
        u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]]),
        u32::from_le_bytes([bs[4], bs[5], bs[6], bs[7]]),
    )
}

/// Returns `true` when `pair_desc`, `acc_desc`, and `distinct` support compact
/// 2-word `[ri + 1, arg]` identity probing with dense rider folding.
#[must_use]
pub(crate) fn is_dense_identity_eligible(
    pair_desc: &super::RecordDesc,
    acc_desc: &super::RecordDesc,
    distinct: &super::DistinctDesc,
) -> bool {
    let compatible_riders = pair_desc
        .slots
        .iter()
        .take(pair_desc.riding_slots())
        .all(|s| s.kind.is_dense_rider_compatible());
    let plain_identity =
        distinct.flags_word.is_none() && pair_desc.key_words == 2 && acc_desc.key_words == 1;
    let nullable_identity = distinct.flags_word == Some(2)
        && pair_desc.key_words == 3
        && acc_desc.key_words == 2
        && distinct.group_words == 1
        && distinct.argument_words == 1;
    distinct.tags == 1 && (plain_identity || nullable_identity) && compatible_riders
}

/// Safe-Rust view of the dense round-1 area inside `slices.dense`.
pub(crate) struct DenseAreaMeta {
    pub(crate) lo: i64,
    pub(crate) span: u32,
    pub(crate) idx_words: usize,
    slot_u32_base: usize,
    pub(crate) identity_eligible: bool,
    pub(crate) flags_word: Option<usize>,
    pub(crate) null_argument_bit: Option<u32>,
    pub(crate) has_null_group: bool,
}

impl DenseAreaMeta {
    /// Initializes header and packed `u32` slot index inside `dense` (leaving
    /// trailing accumulators untouched for observed-only initialization).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `plan` lacks a distinct descriptor
    /// or [`DataFusionError::ResourcesExhausted`] if dense byte offsets
    /// overflow or exceed `dense.len()`.
    pub(crate) fn open(dense: &mut [u64], plan: &OwnerPlan) -> DataFusionResult<Option<Self>> {
        let Some(dp) = plan.dense else {
            return Ok(None);
        };
        if dense.is_empty() {
            return Ok(None);
        }
        let distinct = plan.fold.distinct.as_ref().ok_or_else(|| {
            DataFusionError::Plan("dense area requires distinct descriptor".to_owned())
        })?;
        let acc_desc = &plan.fold.accumulator;
        let pair_desc = &plan.fold.record;
        let has_null_group =
            distinct.flags_word.is_some() && acc_desc.key_words > distinct.group_words;
        let slot_span = dp
            .span
            .checked_add(u32::from(has_null_group))
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted("dense slot span overflow".to_owned())
            })?;
        let idx_bytes = dense_idx_bytes(slot_span, dp.rider_entries).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("dense index byte overflow".to_owned())
        })?;
        let slot_bytes = dense_slot_byte_offset(slot_span, dp.rider_entries).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("dense slot offset underflow".to_owned())
        })?;
        let idx_words = idx_bytes / 8;
        if idx_words > dense.len() || slot_bytes < DENSE_HDR_BYTES {
            return Err(DataFusionError::ResourcesExhausted(
                "dense slice smaller than header and slot index".to_owned(),
            ));
        }

        // Zero ONLY the header, rider-entry region, and slot index so
        // accumulators use observed-only initialization.
        dense[..idx_words].fill(0);

        let identity_eligible = is_dense_identity_eligible(pair_desc, acc_desc, distinct);

        dense[DENSE_W_SHAPE] = pack_u32(
            u32::try_from(dp.rider_entries).unwrap_or(0),
            u32::from(identity_eligible),
        );
        dense[DENSE_W_LO] = u64::from_ne_bytes(dp.lo.to_ne_bytes());

        Ok(Some(Self {
            lo: dp.lo,
            span: dp.span,
            idx_words,
            slot_u32_base: slot_bytes / 4,
            identity_eligible,
            flags_word: distinct.flags_word,
            null_argument_bit: distinct.null_argument_bit,
            has_null_group,
        }))
    }

    /// Resolves `pair` to its dense slot index (`0..self.span` for keys inside
    /// `[lo, lo + span)`, or `self.span` for a SQL `NULL` group key when
    /// `has_null_group` is active), returning `None` on domain miss.
    #[inline]
    #[must_use]
    pub(crate) fn resolve_slot_index(&self, pair: &[u64]) -> Option<usize> {
        if self.has_null_group
            && let Some(fw) = self.flags_word
            && (pair[fw] & 1) != 0
        {
            return usize::try_from(self.span).ok();
        }
        let key_i64 = i64::from_ne_bytes(pair[0].to_ne_bytes());
        let ri_u64 = key_i64.wrapping_sub(self.lo).cast_unsigned();
        if ri_u64 >= u64::from(self.span) {
            return None;
        }
        usize::try_from(ri_u64).ok()
    }

    /// Returns the count of distinct groups currently opened in `dense`.
    #[inline]
    #[must_use]
    pub(crate) fn groups(dense: &[u64]) -> u32 {
        unpack_u32(dense[DENSE_W_GROUPS]).0
    }

    /// Updates the count of distinct groups opened in `dense`.
    #[inline]
    fn set_groups(dense: &mut [u64], g: u32) {
        let (_, app) = unpack_u32(dense[DENSE_W_GROUPS]);
        dense[DENSE_W_GROUPS] = pack_u32(g, app);
    }

    /// Returns the dense accumulator index already appended to Round-2 buffers.
    #[inline]
    #[must_use]
    pub(crate) fn appended(dense: &[u64]) -> u32 {
        unpack_u32(dense[DENSE_W_GROUPS]).1
    }

    /// Persists the dense accumulator index appended to Round-2 buffers so far.
    #[inline]
    pub(crate) fn set_appended(dense: &mut [u64], app: u32) {
        let (g, _) = unpack_u32(dense[DENSE_W_GROUPS]);
        dense[DENSE_W_GROUPS] = pack_u32(g, app);
    }

    /// Marks `DENSE_W_BAD` to signal an out-of-domain key was observed.
    #[inline]
    pub(crate) fn set_bad(dense: &mut [u64]) {
        let (_, ident) = unpack_u32(dense[DENSE_W_BAD]);
        dense[DENSE_W_BAD] = pack_u32(1, ident);
    }

    /// Sets or clears the active identity-fold flag in `DENSE_W_BAD`.
    #[inline]
    pub(crate) fn set_ident(dense: &mut [u64], on: bool) {
        let (bad, _) = unpack_u32(dense[DENSE_W_BAD]);
        dense[DENSE_W_BAD] = pack_u32(bad, u32::from(on));
    }

    /// Reads the 1-based dense accumulator slot for relative key index `ri`.
    #[inline]
    fn read_slot(&self, dense: &[u64], ri: usize) -> u32 {
        T1::read_u32(dense, 0, self.slot_u32_base + ri)
    }

    /// Writes the 1-based dense accumulator slot for relative key index `ri`.
    #[inline]
    fn write_slot(&self, dense: &mut [u64], ri: usize, val: u32) {
        T1::write_u32(dense, 0, self.slot_u32_base + ri, val);
    }

    /// Computes leading quiet records already noted by coarser depths (or same
    /// depth before reread).
    #[inline]
    #[must_use]
    pub(crate) fn quiet_records(dense: &[u64], depth: u8, reread: u8) -> usize {
        let limit = (usize::from(depth) + usize::from(reread)).min(FILL_DEPTHS);
        let mut thr = 0_u64;
        for d in 0..limit {
            thr = thr.max(dense[DENSE_W_FILL_BASE + d]);
        }
        usize::try_from(thr.saturating_sub(dense[DENSE_W_POS])).unwrap_or(usize::MAX)
    }

    /// Advances stream position after a block, or records fill index on full table.
    #[inline]
    pub(crate) fn advance_stream(
        dense: &mut [u64],
        depth: u8,
        nrecs: usize,
        filled_at: Option<usize>,
    ) {
        if let Some(fill_idx) = filled_at {
            let d = usize::from(depth).min(FILL_DEPTHS - 1);
            dense[DENSE_W_FILL_BASE + d] = dense[DENSE_W_POS] + (fill_idx as u64);
            dense[DENSE_W_POS] = 0;
        } else {
            dense[DENSE_W_POS] += nrecs as u64;
        }
    }

    /// Resets stream and fill tracking after a partition finishes.
    #[inline]
    pub(crate) fn reset_partition_fills(dense: &mut [u64]) {
        dense[DENSE_W_POS] = 0;
        dense[DENSE_W_FILL_BASE..DENSE_W_FILL_BASE + FILL_DEPTHS].fill(0);
    }

    /// Notes one unsuppressed pair record into the observed-only dense
    /// accumulator array.
    ///
    /// Initializes newly opened accumulators via [`open_record_keys`], gates
    /// distinct count increments strictly on `is_new_pair && !flagged`, and
    /// folds tag-0 ordinary riders on every unsuppressed occurrence.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `fold` lacks a distinct descriptor,
    /// or [`DataFusionError::Execution`] if a multi-argument pair carries an
    /// out-of-bounds tag or a floating-point rider overflows.
    pub(crate) fn note_pair(
        &self,
        dense: &mut [u64],
        pair: &[u64],
        fold: &FoldDesc,
        is_new_pair: bool,
    ) -> DataFusionResult<DenseOutcome> {
        let distinct = fold.distinct.as_ref().ok_or_else(|| {
            DataFusionError::Plan("dense note_pair requires distinct descriptor".to_owned())
        })?;
        let acc_desc = &fold.accumulator;
        let pair_desc = &fold.record;
        let Some(ri) = self.resolve_slot_index(pair) else {
            Self::set_bad(dense);
            return Ok(DenseOutcome::InvalidDomain);
        };
        let acc_words = acc_desc.words();
        let mut slot_1based = self.read_slot(dense, ri);
        if slot_1based == 0 {
            let next_g = Self::groups(dense) + 1;
            Self::set_groups(dense, next_g);
            self.write_slot(dense, ri, next_g);
            slot_1based = next_g;
            let acc_off = self.idx_words + ((slot_1based as usize - 1) * acc_words);
            let acc_dst = &mut dense[acc_off..acc_off + acc_words];
            acc_dst.fill(0);
            copy_accumulator_key_words(
                pair,
                acc_desc,
                distinct,
                &mut acc_dst[..acc_desc.key_words],
            );
            if acc_desc.validity.is_none() {
                for slot in &*acc_desc.slots {
                    if slot.kind == SlotKind::MinCode {
                        acc_dst[slot.offset] = MINCODE_NONE;
                    }
                }
            }
            acc_dst[acc_desc.sentinel()] = 1;
            set_record_valid(acc_desc, acc_dst, 0);
        }

        let acc_off = self.idx_words + ((slot_1based as usize - 1) * acc_words);
        let (tag, flagged) = extract_pair_tag_and_flag(pair, distinct)?;
        if is_new_pair && !flagged {
            let count_slot = distinct.count_slots[tag];
            let c_off = acc_desc.slots[count_slot].offset;
            dense[acc_off + c_off] = dense[acc_off + c_off].wrapping_add(1);
            set_record_valid(
                acc_desc,
                &mut dense[acc_off..acc_off + acc_words],
                count_slot,
            );
        }
        if tag == 0 {
            if record_null_seen(pair_desc, pair) {
                set_record_null_seen(acc_desc, &mut dense[acc_off..acc_off + acc_words]);
            }
            let has_validity = pair_desc.validity.is_some();
            for j in 0..pair_desc.riding_slots() {
                if has_validity && !record_valid(pair_desc, pair, j) {
                    continue;
                }
                fold_slot_between(
                    acc_desc,
                    &mut dense[acc_off..acc_off + acc_words],
                    2 + j,
                    pair_desc,
                    pair,
                    j,
                )?;
            }
        }
        Ok(DenseOutcome::Ok)
    }
}
