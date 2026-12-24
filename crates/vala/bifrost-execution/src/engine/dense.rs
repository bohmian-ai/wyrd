//! Observed-only dense round-1 direct index and multi-depth replay suppression.

use std::ops::ControlFlow;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_expr_common::binary_view_map::prefetch_slice_element;

use super::distinct::{copy_accumulator_key_words, extract_pair_tag_and_flag};
use super::owner::PartitionInput;
use super::probe::hash_fixed;
use super::region::{DENSE_HDR_BYTES, OwnerPlan, dense_idx_bytes, dense_slot_byte_offset};
use super::t1::T1;
use super::topk::{CANCEL_POLL_INTERVAL, CancelFlag};
use super::{
    FoldDesc, MINCODE_NONE, SlotKind, fold_slot_between, record_null_seen, record_valid,
    set_record_null_seen, set_record_valid,
};
use crate::storage::dictionary::key::{KeyHash, MAX_ROUTE_BITS};

/// Lookahead ring depth (in input records) for dense-identity probing.
pub(crate) const DENSE_IDENT_RING_LEN: usize = 16;

/// Stack-resident full-key hash ring (`128` bytes) used by [`DenseIdentProbe`].
pub(crate) type DenseIdentRing = [KeyHash; DENSE_IDENT_RING_LEN];

/// Bitmask for indexing into the power-of-two [`DENSE_IDENT_RING_LEN`] ring.
const DENSE_IDENT_RING_MASK: usize = DENSE_IDENT_RING_LEN - 1;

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
        Self::open_from_desc(dense, dp.lo, dp.span, dp.rider_entries, &plan.fold).map(Some)
    }

    /// Initializes header and packed `u32` slot index inside `dense` from an
    /// explicit `(lo, span, rider_entries, fold)` contract (leaving trailing
    /// accumulators untouched for observed-only initialization).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `fold` lacks a distinct descriptor
    /// or [`DataFusionError::ResourcesExhausted`] if dense byte offsets
    /// overflow or exceed `dense.len()`.
    pub(crate) fn open_from_desc(
        dense: &mut [u64],
        lo: i64,
        span: u32,
        rider_entries: usize,
        fold: &FoldDesc,
    ) -> DataFusionResult<Self> {
        let distinct = fold.distinct.as_ref().ok_or_else(|| {
            DataFusionError::Plan("dense area requires distinct descriptor".to_owned())
        })?;
        let acc_desc = &fold.accumulator;
        let pair_desc = &fold.record;
        let has_null_group =
            distinct.flags_word.is_some() && acc_desc.key_words > distinct.group_words;
        let slot_span = span.checked_add(u32::from(has_null_group)).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("dense slot span overflow".to_owned())
        })?;
        let idx_bytes = dense_idx_bytes(slot_span, rider_entries).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("dense index byte overflow".to_owned())
        })?;
        let slot_bytes = dense_slot_byte_offset(slot_span, rider_entries).ok_or_else(|| {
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
            u32::try_from(rider_entries).unwrap_or(0),
            u32::from(identity_eligible),
        );
        dense[DENSE_W_LO] = u64::from_ne_bytes(lo.to_ne_bytes());

        Ok(Self {
            lo,
            span,
            idx_words,
            slot_u32_base: slot_bytes / 4,
            identity_eligible,
            flags_word: distinct.flags_word,
            null_argument_bit: distinct.null_argument_bit,
            has_null_group,
        })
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

/// Parameters for one shared dense-identity sub-partition probe.
pub(crate) struct DenseIdentSubRequest<'a> {
    /// Distinct/rider fold descriptor (must pass [`is_dense_identity_eligible`]).
    pub(crate) fold: &'a FoldDesc,
    /// Root partition bit width.
    pub(crate) pbits: u8,
    /// Partition index within `0..(1 << pbits)`.
    pub(crate) partition: u32,
    /// Current subdivision depth (`0` for root).
    pub(crate) depth: u8,
    /// Same-depth reread flag (`0` initial, `1` reread).
    pub(crate) reread: u8,
    /// Current subdivision path bits below `pbits`.
    pub(crate) sub: u64,
    /// Power-of-two slot capacity of the 2-word identity table (`table.len() >= cap * 2`).
    pub(crate) cap: usize,
    /// Fill threshold triggering reread/split.
    pub(crate) full_at: usize,
    /// Query cancellation flag polled at bounded intervals.
    pub(crate) cancel: &'a CancelFlag,
}

/// Result of probing one sub-partition through [`probe_dense_ident_sub`].
pub(crate) struct DenseIdentSubResult {
    /// Whether the identity table reached `full_at` and requires reread/split.
    pub(crate) filled: bool,
    /// Number of matching records inserted, folded, or skipped as quiet.
    pub(crate) observed_n: usize,
    /// Total probe loop steps executed.
    pub(crate) probe_ops: usize,
    /// Total input words visited from the partition source.
    pub(crate) input_words: usize,
    /// Actual active byte length of the 2-word identity slice (`table.len() * 8`).
    pub(crate) active_ident_bytes: usize,
    /// Whether every visited record stayed inside the dense domain.
    pub(crate) outcome: DenseOutcome,
}

/// Outcome of probing a single dense-identity pair `[ri + 1, arg]` into
/// [`DenseIdentProbe`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum DenseProbeStep {
    /// Pair was inserted into the identity table or folded into an existing slot.
    InsertedOrFolded,
    /// Identity table reached its fill threshold and requires reread/split.
    TableFull,
    /// Group key fell outside `[lo, lo + span)`, requiring full ordinary replay.
    InvalidDomain,
}

/// Identity-mode Round-1 probe deduplicating 2-word `[ri + 1, arg]` identities
/// in `table` and forwarding unsuppressed pairs to [`DenseAreaMeta`].
struct DenseIdentProbe<'a> {
    /// Active 2-word identity table backing slice (`cap * 2` words).
    table: &'a mut [u64],
    /// Persistent dense area holding the 216-byte header, slot index, and accumulators.
    dense: &'a mut [u64],
    /// Decoded metadata describing the dense domain, flags, and layout offsets.
    dense_meta: &'a DenseAreaMeta,
    /// Distinct and rider fold descriptor for newly opened and duplicate pairs.
    fold: &'a FoldDesc,
    /// Query cancellation flag polled at bounded intervals.
    cancel: &'a CancelFlag,
    /// Power-of-two slot capacity of the 2-word identity table.
    cap: usize,
    /// Fill threshold triggering reread or 8-way subdivision.
    full_at: usize,
    /// Total route bits consumed by root partition and current subdivision depth.
    used_bits: u32,
    /// Count of distinct non-null identities inserted into `table` so far.
    table_len: usize,
    /// Count of matching records inserted, folded, or skipped as quiet.
    observed_n: usize,
    /// Total linear probe loop steps executed.
    ops: usize,
    /// Cumulative unsuppressed record counter owned by the caller.
    records: &'a mut u64,
}

impl DenseIdentProbe<'_> {
    /// Probes one identity-eligible pair record into `self.table` and updates
    /// the dense accumulator area when `unsuppressed` is true.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, out-of-bounds tag, or
    /// float overflow.
    fn probe_record(
        &mut self,
        rec: &[u64],
        full_hash: KeyHash,
        unsuppressed: bool,
    ) -> DataFusionResult<DenseProbeStep> {
        let Some(ri) = self.dense_meta.resolve_slot_index(rec) else {
            DenseAreaMeta::set_bad(self.dense);
            return Ok(DenseProbeStep::InvalidDomain);
        };
        let flagged = match (
            self.dense_meta.flags_word,
            self.dense_meta.null_argument_bit,
        ) {
            (Some(fw), Some(bit)) => ((rec[fw] >> bit) & 1) != 0,
            _ => false,
        };
        if flagged {
            self.observed_n += 1;
            if unsuppressed {
                *self.records += 1;
                if self
                    .dense_meta
                    .note_pair(self.dense, rec, self.fold, false)?
                    == DenseOutcome::InvalidDomain
                {
                    return Ok(DenseProbeStep::InvalidDomain);
                }
            }
            return Ok(DenseProbeStep::InsertedOrFolded);
        }
        let id = (ri as u64) + 1;
        let cap_bits = self.cap.trailing_zeros();
        let mask = self.cap - 1;
        let mut slot = full_hash.home(cap_bits, self.used_bits);
        for step in 0..self.cap {
            if step > 0 && step.is_multiple_of(CANCEL_POLL_INTERVAL) {
                self.cancel.check_hot(step)?;
            }
            self.ops = self.ops.saturating_add(1);
            let off = slot * 2;
            if self.table[off] == 0 {
                if self.table_len >= self.full_at {
                    return Ok(DenseProbeStep::TableFull);
                }
                self.table[off] = id;
                self.table[off + 1] = rec[1];
                self.table_len += 1;
                self.observed_n += 1;
                if unsuppressed {
                    *self.records += 1;
                    if self
                        .dense_meta
                        .note_pair(self.dense, rec, self.fold, true)?
                        == DenseOutcome::InvalidDomain
                    {
                        return Ok(DenseProbeStep::InvalidDomain);
                    }
                }
                return Ok(DenseProbeStep::InsertedOrFolded);
            }
            if self.table[off] == id && self.table[off + 1] == rec[1] {
                self.observed_n += 1;
                if unsuppressed {
                    *self.records += 1;
                    if self
                        .dense_meta
                        .note_pair(self.dense, rec, self.fold, false)?
                        == DenseOutcome::InvalidDomain
                    {
                        return Ok(DenseProbeStep::InvalidDomain);
                    }
                }
                return Ok(DenseProbeStep::InsertedOrFolded);
            }
            slot = (slot + 1) & mask;
        }
        Ok(DenseProbeStep::InsertedOrFolded)
    }

    /// Visits one block using a 16-entry full-key hash ring (128 B stack),
    /// prefetching identity homes at 2-word stride, filtering subdivisions by
    /// declared route prefix, and tracking physical stream indices for quiet
    /// replay suppression.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, out-of-bounds tag, or
    /// float overflow.
    fn visit_block_spec<const KW: usize>(
        &mut self,
        req: &DenseIdentSubRequest<'_>,
        block: &[u64],
        processed: &mut usize,
    ) -> DataFusionResult<(bool, bool)> {
        let pair_rw = req.fold.record.words();
        let pair_kw = req.fold.record.key_words;
        let route_words = req.fold.record.route_words;
        let pbits = u32::from(req.pbits);
        let cap_bits = self.cap.trailing_zeros();
        let nrecs = block.len() / pair_rw;
        let quiet = DenseAreaMeta::quiet_records(self.dense, req.depth, req.reread);
        let rec_at = |idx: usize| &block[idx * pair_rw..(idx + 1) * pair_rw];
        let hash_at = |idx: usize| {
            let r = rec_at(idx);
            if KW == 0 {
                KeyHash::of(&r[..pair_kw])
            } else {
                hash_fixed::<KW>(r)
            }
        };

        let mut ring: DenseIdentRing = [KeyHash::word(0); DENSE_IDENT_RING_LEN];
        for (i, slot) in ring.iter_mut().enumerate().take(nrecs) {
            let h = hash_at(i);
            *slot = h;
            prefetch_slice_element(self.table, h.home(cap_bits, self.used_bits) * 2);
        }

        for i in 0..nrecs {
            if (*processed).is_multiple_of(CANCEL_POLL_INTERVAL) {
                self.cancel.check_hot(*processed)?;
            }
            *processed += 1;
            let full_hash = ring[i & DENSE_IDENT_RING_MASK];
            let ahead = i + DENSE_IDENT_RING_LEN;
            if ahead < nrecs {
                let next = hash_at(ahead);
                ring[i & DENSE_IDENT_RING_MASK] = next;
                prefetch_slice_element(self.table, next.home(cap_bits, self.used_bits) * 2);
            }
            let rec = rec_at(i);
            if req.depth > 0 {
                let route_hash = if route_words >= pair_kw {
                    full_hash
                } else {
                    KeyHash::of(&rec[..route_words])
                };
                if route_hash.sub(pbits, u32::from(req.depth)) != req.sub {
                    continue;
                }
            }
            match self.probe_record(rec, full_hash, i >= quiet)? {
                DenseProbeStep::InsertedOrFolded => {}
                DenseProbeStep::TableFull => {
                    DenseAreaMeta::advance_stream(self.dense, req.depth, nrecs, Some(i));
                    return Ok((true, false));
                }
                DenseProbeStep::InvalidDomain => {
                    return Ok((false, true));
                }
            }
        }
        DenseAreaMeta::advance_stream(self.dense, req.depth, nrecs, None);
        Ok((false, false))
    }
}

/// Probes one sub-partition's 2-word identities `[ri + 1, arg]` through the
/// shared 16-entry full-key hash ring, prefetching identity homes at 2-word
/// stride, suppressing accumulator notes for `i < quiet`, and updating `dense`
/// in place through [`DenseAreaMeta`].
///
/// The caller must zero the active `table[..cap * 2]` prefix before calling
/// and call [`DenseAreaMeta::reset_partition_fills`] once the root partition
/// finishes without [`DenseOutcome::InvalidDomain`].
///
/// Always returns partial `input_words`, `probe_ops`, and `observed_n` alongside
/// the visit [`DataFusionResult`] so callers retain diagnostic accounting when
/// a partition read, cancellation check, or fold fails mid-stream.
///
/// # Errors
///
/// The returned `DataFusionResult<()>` fails with [`DataFusionError`] on
/// cancellation, partition read failure, out-of-bounds multi-arg tag, missing
/// distinct descriptor, or floating-point rider overflow.
pub(crate) fn probe_dense_ident_sub(
    req: &DenseIdentSubRequest<'_>,
    table: &mut [u64],
    dense: &mut [u64],
    dense_meta: &DenseAreaMeta,
    records: &mut u64,
    track_input_words: bool,
    input: &dyn PartitionInput,
) -> (DenseIdentSubResult, DataFusionResult<()>) {
    let active_ident_bytes = table.len().saturating_mul(size_of::<u64>());
    let used_bits = u32::from(req.pbits)
        + u32::from(req.depth) * crate::storage::dictionary::key::SUB_SPLIT_BITS;
    let kw = req.fold.record.key_words;
    let mut ctx = DenseIdentProbe {
        table,
        dense,
        dense_meta,
        fold: req.fold,
        cancel: req.cancel,
        cap: req.cap,
        full_at: req.full_at,
        used_bits,
        table_len: 0,
        observed_n: 0,
        ops: 0,
        records,
    };
    let mut filled = false;
    let mut domain_miss = false;
    let mut processed = 0_usize;
    let mut input_words = 0_usize;

    let visit_res = input.visit_partition(req.partition, &mut |block| {
        if track_input_words {
            input_words = input_words.saturating_add(block.len());
        }
        let (blk_filled, blk_miss) = match kw {
            2 => ctx.visit_block_spec::<2>(req, block, &mut processed)?,
            3 => ctx.visit_block_spec::<3>(req, block, &mut processed)?,
            _ => ctx.visit_block_spec::<0>(req, block, &mut processed)?,
        };
        if blk_filled {
            filled = true;
            return Ok(ControlFlow::Break(()));
        }
        if blk_miss {
            domain_miss = true;
            return Ok(ControlFlow::Break(()));
        }
        Ok(ControlFlow::Continue(()))
    });

    let (observed_n, probe_ops) = (ctx.observed_n, ctx.ops);
    if domain_miss {
        return (
            DenseIdentSubResult {
                filled: false,
                observed_n,
                probe_ops,
                input_words,
                active_ident_bytes,
                outcome: DenseOutcome::InvalidDomain,
            },
            visit_res,
        );
    }
    if visit_res.is_ok() && !filled {
        dense[DENSE_W_POS] = 0;
    }
    (
        DenseIdentSubResult {
            filled,
            observed_n,
            probe_ops,
            input_words,
            active_ident_bytes,
            outcome: DenseOutcome::Ok,
        },
        visit_res,
    )
}
