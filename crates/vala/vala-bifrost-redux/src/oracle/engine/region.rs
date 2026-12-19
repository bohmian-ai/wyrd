//! Single-admission owner region geometry and retained output handoff.
//!
//! [`OwnerRegion`] owns two lazily initialized [`Vec<u64>`] allocations, the
//! `result` storage and one contiguous body holding `marker`, `dense`,
//! `table`, and `round2`, both governed by one pre-admitted
//! [`TrackedReservation`]. It exposes five disjoint slices, splitting the body
//! with consecutive safe `split_at_mut` calls. A governed region borrows both
//! allocations from the query's [`RegionDepot`] and parks them back once the
//! final borrower, the region or its transferred [`OwnedOutput`], releases them.

use std::sync::Arc;

#[cfg(test)]
use arrow::array::{ArrayRef, Int64Array, RecordBatch, UInt64Array};
#[cfg(test)]
use arrow::buffer::{BooleanBuffer, NullBuffer, ScalarBuffer};
#[cfg(test)]
use arrow::datatypes::{DataType, SchemaRef};
#[cfg(test)]
use arrow_buffer::Buffer;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
#[cfg(test)]
use datafusion::execution::memory_pool::MemoryPool;

#[cfg(test)]
use crate::resources::memory::RetainedBatches;
use crate::resources::memory::{RegionDepot, TrackedReservation};

use super::owner::{DENSE_SPAN_MAX, dense_pays, owner_share};
use super::topk::{KeyTieCmp, KeyWordOrder};
use super::{FoldDesc, RecordDesc, SlotKind};

/// Minimum encodable dense lower bound (`-2^39`, signed 40-bit integer).
pub(crate) const DENSE_LO_MIN: i64 = -(1_i64 << 39);

/// Maximum encodable dense lower bound (`2^39 - 1`, signed 40-bit integer).
pub(crate) const DENSE_LO_MAX: i64 = (1_i64 << 39) - 1;

/// Byte size of the owner header (`OwnerTop`).
pub(crate) const OWNER_HDR_BYTES: usize = 72;

/// Byte size of the open-addressed hash-table header.
pub(crate) const TABLE_HDR_BYTES: usize = 56;

/// Maximum partition runs recorded in the owner run directory.
pub(crate) const MAX_RUNS: usize = 2048;

/// Byte offset of the `(offset, count)` run directory immediately after the
/// owner header.
pub(crate) const RUN_DIR_OFF: usize = OWNER_HDR_BYTES;

/// Byte offset where run records begin (`72 + 8 * 2048`).
pub(crate) const RUN_OFF: usize = OWNER_HDR_BYTES + 8 * MAX_RUNS;

/// Byte size of the dense round-1 header (`27 * 8` bytes covering metadata,
/// stream position, and fill positions across all 22 depths).
pub(crate) const DENSE_HDR_BYTES: usize = 216;

/// Byte size of the dense marker word pair immediately before the table slice.
pub(crate) const DENSE_MARKER_BYTES: usize = 8;

/// Minimum remaining table bytes (`1 MiB`) required for dense round-1 layout.
pub(crate) const DENSE_TABLE_FLOOR: usize = 1 << 20;

/// Widest record, in words, whose dirty table prefix is zeroed contiguously:
/// up to two 64-byte cache lines per record a sentinel walk skips too few
/// lines to beat a bulk store that never reads them.
const CONTIGUOUS_CLEAR_MAX_WORDS: usize = 16;

/// Minimum round-2 region size (`4 KiB`).
pub(crate) const ROUND2_MIN_BYTES: usize = 4096;

/// Lower clamp (`256 KiB`) for the ordinary round-2 hot table request.
pub(crate) const ROUND2_T1_MIN_BYTES: usize = 256 << 10;

/// Upper clamp (`8 MiB`) for the ordinary round-2 hot table request.
pub(crate) const ROUND2_T1_MAX_BYTES: usize = 8 << 20;

/// Ceiling (`16 MiB`) on the runs component in `distinct_floor`.
pub(crate) const RUNS_FLOOR_MAX: usize = 16 << 20;

/// Default cap (`64 MiB`) on the 1-round runs table space.
pub(crate) const OWNER_TABLE_CAP_DEFAULT: usize = 64 << 20;

/// Least admission floor (`64 MiB`) used when checking `dense_floor`.
pub(crate) const GRANT_FLOOR_BYTES: u64 = 64 << 20;

/// Rounds `x` down to an 8-byte word boundary.
#[inline]
#[must_use]
pub(crate) const fn down8(x: usize) -> usize {
    x & !7
}

/// Rounds `x` up to an 8-byte word boundary, returning `None` on overflow.
#[inline]
#[must_use]
pub(crate) const fn checked_up8(x: usize) -> Option<usize> {
    match x.checked_add(7) {
        Some(v) => Some(v & !7),
        None => None,
    }
}

/// Rounds `x` up to a 4,096-byte page boundary, returning `None` on overflow.
#[inline]
#[must_use]
pub(crate) const fn checked_up4096(x: usize) -> Option<usize> {
    match x.checked_add(4095) {
        Some(v) => Some(v & !4095),
        None => None,
    }
}

/// Computes the byte offset of the dense accumulator array from the start of
/// the dense area: `up8(216 + 4 * rider_entries + 4 * span)`.
#[inline]
#[must_use]
pub(crate) fn dense_idx_bytes(span: u32, rider_entries: usize) -> Option<usize> {
    let entries_bytes = rider_entries.checked_mul(4)?;
    let span_bytes = usize::try_from(span).ok()?.checked_mul(4)?;
    let hdr_plus_idx = DENSE_HDR_BYTES
        .checked_add(entries_bytes)?
        .checked_add(span_bytes)?;
    checked_up8(hdr_plus_idx)
}

/// Computes the exact byte offset of the packed `u32` slot index inside the
/// dense area (`dense_idx_bytes - 4 * span`), ensuring zero overlap with the
/// first accumulator.
#[inline]
#[must_use]
pub(crate) fn dense_slot_byte_offset(span: u32, rider_entries: usize) -> Option<usize> {
    let idx_bytes = dense_idx_bytes(span, rider_entries)?;
    let span_bytes = usize::try_from(span).ok()?.checked_mul(4)?;
    idx_bytes.checked_sub(span_bytes)
}

/// Computes total dense area bytes for `plan`'s slot span (including any
/// trailing null-group slot when `flags_word` carries group nullity).
#[inline]
#[must_use]
pub(crate) fn dense_slot_span(plan: &OwnerPlan, dp: DensePlan) -> Option<u32> {
    let has_null_group =
        plan.fold.distinct.as_ref().is_some_and(|d| {
            d.flags_word.is_some() && plan.fold.accumulator.key_words > d.group_words
        });
    dp.span.checked_add(u32::from(has_null_group))
}

/// Computes total dense area bytes: `dense_idx_bytes + span * acc_bytes`.
#[inline]
#[must_use]
pub(crate) fn dense_area_bytes(span: u32, rider_entries: usize, acc_bytes: usize) -> Option<usize> {
    let idx = dense_idx_bytes(span, rider_entries)?;
    let recs = usize::try_from(span).ok()?.checked_mul(acc_bytes)?;
    idx.checked_add(recs)
}

/// Computes the round-2 hot table byte request:
/// - Ordinary: `next_pow2(clamp(2 * max(groups, 1) * acc_bytes, 256 KiB, 8 MiB))`
/// - Dense: `4096`
///
/// Both capped at `round2_bytes / 4`.
#[inline]
#[must_use]
pub(crate) fn round2_hot_table_bytes(
    groups: usize,
    acc_bytes: usize,
    round2_bytes: usize,
    is_dense: bool,
) -> usize {
    let request = if is_dense {
        ROUND2_MIN_BYTES
    } else {
        let doubled = 2_usize
            .saturating_mul(groups.max(1))
            .saturating_mul(acc_bytes);
        doubled
            .clamp(ROUND2_T1_MIN_BYTES, ROUND2_T1_MAX_BYTES)
            .next_power_of_two()
    };
    request.min(round2_bytes / 4)
}

/// Logical group-key representation governing dense direct-index eligibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum GroupKeyKind {
    /// One-word signed integer key eligible for dense direct indexing.
    #[default]
    SignedInt,
    /// Unsigned integer key (ineligible for signed dense domain indexing).
    UnsignedInt,
    /// Floating-point key (ineligible for dense direct indexing).
    Float,
    /// Variable-length or fingerprinted byte key (ineligible for dense indexing).
    Bytes,
    /// Multi-word or composite key (ineligible for dense direct indexing).
    Composite,
}

/// Output structure produced by an [`OwnerRegion`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResultForm {
    /// Unordered or key-ordered run directory and contiguous run records.
    Runs,
    /// Count-ordered Top-K keeping `k` accumulator/record slots ordered by
    /// `count_slot`.
    CountTopK {
        /// Number of retained Top-K records.
        k: usize,
        /// Output slot index (`SlotKind::Count`) used for descending order.
        count_slot: usize,
    },
    /// Key-ordered Top-K keeping `k` records plus a `4 * k`-byte index heap.
    #[cfg(test)]
    KeyTopK {
        /// Number of retained Top-K records.
        k: usize,
    },
}

/// Optional dense round-1 integer domain `[lo, lo + span)` specification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DensePlan {
    /// Inclusive lower bound of the dense integer key domain.
    pub(crate) lo: i64,
    /// Number of distinct values in `[lo, lo + span)`.
    pub(crate) span: u32,
    /// Number of riding fold-entry `u32` slots stored in the dense header.
    pub(crate) rider_entries: usize,
}

/// Validated planner inputs determining an [`OwnerRegion`]'s geometry and
/// minimum byte floor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnerPlan {
    /// Record and accumulator descriptor (plus optional distinct metadata).
    pub(crate) fold: FoldDesc,
    /// Logical group-key representation for dense eligibility checks.
    pub(crate) group_key: GroupKeyKind,
    /// Estimated distinct group count (`0` when unknown).
    pub(crate) groups: usize,
    /// Optional estimated input row count for dense-area payoff checks.
    pub(crate) rows: Option<u64>,
    /// Partition fanout exponent (`1 << pbits` partitions).
    pub(crate) pbits: u8,
    /// Output form (`Runs`, `CountTopK`, or `KeyTopK`).
    pub(crate) result: ResultForm,
    /// Optional dense round-1 domain (distinct two-round plans only).
    pub(crate) dense: Option<DensePlan>,
    /// Number of parallel owners sharing the phase (`>= 1`).
    pub(crate) owners: usize,
    /// Optional override for the 1-round runs table cap (defaults to `64 MiB`).
    pub(crate) table_cap_override: Option<usize>,
    /// Optional explicit per-key comparison and nullable-flag metadata
    /// independent of distinct reduction.
    pub(crate) key_cmp: Option<KeyTieCmp>,
}

impl OwnerPlan {
    /// Returns `true` when this plan executes a two-round distinct reduction.
    #[inline]
    #[must_use]
    pub(crate) const fn is_two_round(&self) -> bool {
        self.fold.distinct.is_some()
    }

    /// Resolves the effective [`KeyTieCmp`] tie-breaking semantics for this
    /// plan, preferring explicit [`Self::key_cmp`] metadata when provided and
    /// otherwise deriving a uniform comparator from [`Self::group_key`],
    /// output key width, and optional distinct flags word.
    #[must_use]
    pub(crate) fn resolved_key_cmp(&self) -> KeyTieCmp {
        if let Some(cmp) = &self.key_cmp {
            return cmp.clone();
        }
        let out_kw = if self.is_two_round() {
            self.fold.accumulator.key_words
        } else {
            self.fold.record.key_words
        };
        let flags_word = self.fold.distinct.as_ref().and_then(|d| {
            if d.flags_word.is_some() && self.fold.accumulator.key_words > d.group_words {
                Some(d.group_words)
            } else {
                None
            }
        });
        let image_words = flags_word.unwrap_or(out_kw);
        let word_order = match self.group_key {
            GroupKeyKind::SignedInt | GroupKeyKind::Composite => KeyWordOrder::SignedI64,
            GroupKeyKind::UnsignedInt => KeyWordOrder::UnsignedU64,
            GroupKeyKind::Bytes => {
                if image_words >= 2 {
                    KeyWordOrder::Fingerprint128
                } else {
                    KeyWordOrder::UnsignedU64
                }
            }
            GroupKeyKind::Float => KeyWordOrder::Float64,
        };
        KeyTieCmp::uniform(word_order, flags_word)
    }

    /// Validates the effective (explicit or derived) [`KeyTieCmp`] bounds
    /// against `out_key_words`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] when `flags_word` does not sit
    /// immediately after the key image words, component widths do not cover
    /// the key image words exactly, uniform component width does not divide
    /// `image_words` (or `image_words == 0`), nullable component count exceeds
    /// the 64-bit `flags_word` bitmap capacity, or a component sets `null_bit`
    /// without `flags_word` or with bit index `>= 64`.
    fn validate_key_cmp(&self, out_key_words: usize) -> DataFusionResult<()> {
        if self.key_cmp.is_none() && out_key_words == 0 && matches!(self.result, ResultForm::Runs) {
            return Ok(());
        }
        let cmp = self.resolved_key_cmp();
        let image_words = match cmp.flags_word() {
            Some(fw) => {
                if fw >= out_key_words {
                    return Err(DataFusionError::Plan(format!(
                        "key_cmp flags_word ({fw}) must be < out key_words ({out_key_words})"
                    )));
                }
                if fw + 1 != out_key_words {
                    return Err(DataFusionError::Plan(format!(
                        "key_cmp flags_word ({fw}) must sit immediately after image words (out key_words={out_key_words})"
                    )));
                }
                fw
            }
            None => out_key_words,
        };
        if image_words == 0 {
            return Err(DataFusionError::Plan(
                "key_cmp requires at least one key image word".to_owned(),
            ));
        }
        let comps = cmp.components();
        if comps.is_empty() {
            let comp_w = cmp.default_order().word_count();
            if !image_words.is_multiple_of(comp_w) {
                return Err(DataFusionError::Plan(format!(
                    "uniform key_cmp image_words ({image_words}) must be divisible by component width ({comp_w})"
                )));
            }
            let comp_count = image_words / comp_w;
            if cmp.flags_word().is_some() && comp_count > 64 {
                return Err(DataFusionError::Plan(format!(
                    "nullable uniform key_cmp component count ({comp_count}) exceeds 64-bit flags_word capacity"
                )));
            }
            return Ok(());
        }
        let mut used_words = 0_usize;
        for comp in comps {
            used_words = used_words
                .checked_add(comp.order.word_count())
                .ok_or_else(|| {
                    DataFusionError::Plan("key_cmp component word sum overflow".to_owned())
                })?;
            if let Some(bit) = comp.null_bit {
                if cmp.flags_word().is_none() {
                    return Err(DataFusionError::Plan(
                        "key_cmp component null_bit requires flags_word".to_owned(),
                    ));
                }
                if usize::from(bit) >= 64 {
                    return Err(DataFusionError::Plan(format!(
                        "key_cmp null_bit {bit} exceeds 64-bit flags_word capacity"
                    )));
                }
            }
        }
        if used_words != image_words {
            return Err(DataFusionError::Plan(format!(
                "key_cmp component words ({used_words}) must equal image words ({image_words})"
            )));
        }
        if cmp.flags_word().is_some() && comps.len() > 64 {
            return Err(DataFusionError::Plan(format!(
                "nullable composite key_cmp component count ({}) exceeds 64-bit flags_word capacity",
                comps.len()
            )));
        }
        Ok(())
    }

    /// Validates Top-K ordering slot, key-width, and key-comparison metadata
    /// requirements against `self.fold`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `CountTopK::count_slot` is out of
    /// bounds or not [`SlotKind::Count`], if `KeyTopK` is requested on a
    /// two-round plan or zero-key record, or if `key_cmp` bounds are invalid.
    pub(crate) fn validate(&self) -> DataFusionResult<()> {
        let out_desc = if self.is_two_round() {
            &self.fold.accumulator
        } else {
            &self.fold.record
        };
        self.validate_key_cmp(out_desc.key_words)?;
        match self.result {
            ResultForm::Runs => Ok(()),
            ResultForm::CountTopK { count_slot, .. } => {
                let slot = out_desc.slots.get(count_slot).ok_or_else(|| {
                    DataFusionError::Plan(format!(
                        "CountTopK count_slot {count_slot} out of range for {} slots",
                        out_desc.slots.len()
                    ))
                })?;
                if slot.kind != SlotKind::Count {
                    return Err(DataFusionError::Plan(format!(
                        "CountTopK count_slot {count_slot} must be Count, got {:?}",
                        slot.kind
                    )));
                }
                Ok(())
            }
            #[cfg(test)]
            ResultForm::KeyTopK { .. } => {
                if self.is_two_round() {
                    return Err(DataFusionError::Plan(
                        "key-ordered top-k is unsupported for two-round distinct".to_owned(),
                    ));
                }
                if self.fold.record.key_words == 0 {
                    return Err(DataFusionError::Plan(
                        "key-ordered top-k requires at least one key word".to_owned(),
                    ));
                }
                Ok(())
            }
        }
    }

    /// Computes the minimum region byte size required for `self` across
    /// `self.owners` active owners.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] on invalid result descriptors, or
    /// [`DataFusionError::ResourcesExhausted`] if size calculations overflow
    /// `usize`.
    pub(crate) fn min_bytes(&self) -> DataFusionResult<usize> {
        self.validate()?;
        if self.is_two_round() {
            let one = self.distinct_floor(self.groups)?;
            if self.owners <= 1 {
                return Ok(one);
            }
            let owners_u32 = u32::try_from(self.owners).unwrap_or(u32::MAX);
            let shared_groups =
                usize::try_from(owner_share(self.groups as u64, owners_u32)).unwrap_or(usize::MAX);
            let shared = self.distinct_floor(shared_groups)?;
            return Ok(shared.min(one));
        }
        self.ordinary_min_bytes()
    }

    /// Computes the execution region byte budget from measured `held_bytes`
    /// and largest-partition `max_part_bytes`, funding both output storage and
    /// largest-partition hash scratch with skew allowance when shared across
    /// multiple owners.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] on invalid result descriptors, or
    /// [`DataFusionError::ResourcesExhausted`] if size calculations overflow
    /// `usize`.
    pub(crate) fn execution_bytes(
        &self,
        held_bytes: usize,
        max_part_bytes: usize,
    ) -> DataFusionResult<usize> {
        let min_bytes = self.min_bytes()?;
        let rec_bytes = if self.is_two_round() {
            self.fold.accumulator.bytes()
        } else {
            self.fold.record.bytes()
        }
        .max(1);
        let pair_bytes = self.fold.record.bytes().max(1);
        let min_table_space = TABLE_HDR_BYTES
            .checked_add(64_usize.checked_mul(pair_bytes).ok_or_else(overflow_err)?)
            .ok_or_else(overflow_err)?;
        let largest_part_table = TABLE_HDR_BYTES
            .checked_add(
                max_part_bytes
                    .checked_mul(4)
                    .ok_or_else(overflow_err)?
                    .max(64_usize.checked_mul(pair_bytes).ok_or_else(overflow_err)?),
            )
            .ok_or_else(overflow_err)?;
        let skew_held = if self.owners > 1 {
            held_bytes
                .checked_add(held_bytes / 4)
                .ok_or_else(overflow_err)?
        } else {
            held_bytes
        };

        if self.is_two_round() {
            return self.two_round_execution_bytes(
                held_bytes,
                min_bytes,
                min_table_space,
                skew_held,
                largest_part_table,
            );
        }

        match self.result {
            ResultForm::Runs => {
                let cap = self.table_cap_override.unwrap_or(OWNER_TABLE_CAP_DEFAULT);
                let scratch_need = largest_part_table.max(min_table_space).min(cap);
                let out_need = skew_held.max(min_table_space);
                let aligned_out = checked_up8(out_need).ok_or_else(overflow_err)?;
                let aligned_half =
                    checked_up8(out_need.max(scratch_need)).ok_or_else(overflow_err)?;
                let total = if aligned_half <= cap {
                    RUN_OFF.checked_add(aligned_half.checked_mul(2).ok_or_else(overflow_err)?)
                } else {
                    RUN_OFF
                        .checked_add(aligned_out)
                        .and_then(|v| v.checked_add(cap))
                }
                .ok_or_else(overflow_err)?;
                Ok(total.max(min_bytes))
            }
            ResultForm::CountTopK { k, .. } => {
                let res_end = checked_up8(
                    OWNER_HDR_BYTES
                        .checked_add(k.checked_mul(rec_bytes).ok_or_else(overflow_err)?)
                        .ok_or_else(overflow_err)?,
                )
                .ok_or_else(overflow_err)?;
                let cap = self.table_cap_override.unwrap_or(OWNER_TABLE_CAP_DEFAULT);
                let shift = u32::from(self.pbits.min(11));
                let fallback_part = TABLE_HDR_BYTES
                    .checked_add(
                        (held_bytes.saturating_mul(4) >> shift)
                            .max(64_usize.checked_mul(pair_bytes).ok_or_else(overflow_err)?),
                    )
                    .ok_or_else(overflow_err)?;
                let raw_table = if max_part_bytes > 0 {
                    largest_part_table
                } else {
                    fallback_part
                };
                let scratch_need = raw_table.max(min_table_space).min(cap);
                let aligned_scratch = checked_up8(scratch_need).ok_or_else(overflow_err)?;
                let total = res_end
                    .checked_add(aligned_scratch)
                    .ok_or_else(overflow_err)?;
                Ok(total.max(min_bytes))
            }
            #[cfg(test)]
            ResultForm::KeyTopK { .. } => Ok(min_bytes),
        }
    }

    /// Computes two-round average/owner-share execution bytes bounded for skewed
    /// partitions and small `CountTopK` results.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on arithmetic overflow.
    fn two_round_execution_bytes(
        &self,
        held_bytes: usize,
        min_bytes: usize,
        min_table_space: usize,
        skew_held: usize,
        largest_part_table: usize,
    ) -> DataFusionResult<usize> {
        let pair_bytes = self.fold.record.bytes();
        let rec_bytes = self.fold.accumulator.bytes();
        let cap = self.table_cap_override.unwrap_or(16 << 20);
        let shift = u32::from(self.pbits.min(16));
        let avg_part_table = TABLE_HDR_BYTES
            .checked_add(
                (held_bytes
                    .saturating_mul(self.owners.max(1))
                    .saturating_mul(4)
                    >> shift)
                    .max(64_usize.checked_mul(pair_bytes).ok_or_else(overflow_err)?),
            )
            .ok_or_else(overflow_err)?;
        let part_table = avg_part_table.max(largest_part_table.min(4 << 20)).min(cap);
        let res_need = match self.result {
            ResultForm::Runs => {
                let group_bytes = if self.groups > 0 {
                    self.groups.saturating_mul(rec_bytes)
                } else {
                    skew_held
                };
                RUN_OFF
                    .checked_add(
                        checked_up8(group_bytes.min(skew_held).max(min_table_space))
                            .ok_or_else(overflow_err)?
                            .checked_mul(4)
                            .ok_or_else(overflow_err)?
                            .min(64 << 20),
                    )
                    .ok_or_else(overflow_err)?
            }
            ResultForm::CountTopK { k, .. } => checked_up8(
                OWNER_HDR_BYTES
                    .checked_add(k.checked_mul(rec_bytes).ok_or_else(overflow_err)?)
                    .ok_or_else(overflow_err)?,
            )
            .ok_or_else(overflow_err)?,
            #[cfg(test)]
            ResultForm::KeyTopK { .. } => min_bytes,
        };
        let scaled = checked_up8(res_need.saturating_add(part_table.saturating_mul(2)))
            .ok_or_else(overflow_err)?;
        self.dense_floor(min_bytes.max(scaled))
    }

    /// Returns `true` when `self.dense` satisfies every domain, grant,
    /// row-density, group-shape, validity, and rider-compatibility predicate
    /// under `grant_bytes`.
    #[must_use]
    pub(crate) fn dense_eligible(&self, grant_bytes: usize) -> bool {
        let Some(dense) = self.dense else {
            return false;
        };
        let Some(distinct) = &self.fold.distinct else {
            return false;
        };
        if self.group_key != GroupKeyKind::SignedInt {
            return false;
        }
        if let Some(cmp) = &self.key_cmp
            && (cmp.default_order() != KeyWordOrder::SignedI64
                || (!cmp.components().is_empty()
                    && (cmp.components().len() != 1
                        || cmp.components()[0].order != KeyWordOrder::SignedI64
                        || matches!(cmp.components()[0].null_bit, Some(b) if b != 0))))
        {
            return false;
        }
        if dense.lo < DENSE_LO_MIN || dense.lo > DENSE_LO_MAX {
            return false;
        }
        if dense.span == 0 || u64::from(dense.span) > DENSE_SPAN_MAX {
            return false;
        }
        if dense.lo.checked_add(i64::from(dense.span - 1)).is_none() {
            return false;
        }
        let has_null_group =
            distinct.flags_word.is_some() && self.fold.accumulator.key_words > distinct.group_words;
        let expected_acc_kw = if has_null_group { 2 } else { 1 };
        let riders = self.fold.record.riding_slots();
        if distinct.group_words != 1
            || self.fold.accumulator.key_words != expected_acc_kw
            || self.fold.record.key_words < 2
            || dense.rider_entries < riders
        {
            return false;
        }
        let Some(slot_span) = dense_slot_span(self, dense) else {
            return false;
        };
        if !self
            .fold
            .record
            .slots
            .iter()
            .take(riders)
            .all(|s| s.kind.is_dense_rider_compatible())
        {
            return false;
        }
        let rows = self.rows.unwrap_or(u64::MAX);
        let Ok(acc_bytes) = u64::try_from(self.fold.accumulator.bytes()) else {
            return false;
        };
        let Ok(grant_u64) = u64::try_from(grant_bytes) else {
            return false;
        };
        dense_pays(u64::from(slot_span), acc_bytes, rows, grant_u64)
    }

    /// Computes the minimum bytes required by a one-round ordinary owner.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if size calculations
    /// overflow `usize`.
    fn ordinary_min_bytes(&self) -> DataFusionResult<usize> {
        let rec_bytes = self.fold.record.bytes();
        let table_floor = TABLE_HDR_BYTES
            .checked_add(64_usize.checked_mul(rec_bytes).ok_or_else(overflow_err)?)
            .ok_or_else(overflow_err)?;
        match self.result {
            ResultForm::CountTopK { k, .. } => {
                let res_end = checked_up8(
                    OWNER_HDR_BYTES
                        .checked_add(k.checked_mul(rec_bytes).ok_or_else(overflow_err)?)
                        .ok_or_else(overflow_err)?,
                )
                .ok_or_else(overflow_err)?;
                res_end.checked_add(table_floor).ok_or_else(overflow_err)
            }
            #[cfg(test)]
            ResultForm::KeyTopK { k } => {
                let recs = k.checked_mul(rec_bytes).ok_or_else(overflow_err)?;
                let heap = k.checked_mul(4).ok_or_else(overflow_err)?;
                let res_end = checked_up8(
                    OWNER_HDR_BYTES
                        .checked_add(recs)
                        .and_then(|v| v.checked_add(heap))
                        .ok_or_else(overflow_err)?,
                )
                .ok_or_else(overflow_err)?;
                res_end.checked_add(table_floor).ok_or_else(overflow_err)
            }
            ResultForm::Runs => {
                let raw_runs = if self.groups > 0 {
                    self.groups
                        .checked_mul(rec_bytes)
                        .ok_or_else(overflow_err)?
                } else {
                    (1_usize << self.pbits.min(11))
                        .checked_mul(512 << 10)
                        .ok_or_else(overflow_err)?
                };
                let runs_floor = checked_up4096(raw_runs).ok_or_else(overflow_err)?;
                let double_table = table_floor.checked_mul(2).ok_or_else(overflow_err)?;
                RUN_OFF
                    .checked_add(runs_floor.max(double_table))
                    .ok_or_else(overflow_err)
            }
        }
    }

    /// Computes `distinct_floor` for `groups` groups, including `dense_floor`
    /// when a dense domain pays under [`GRANT_FLOOR_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if size calculations
    /// overflow `usize`.
    fn distinct_floor(&self, groups: usize) -> DataFusionResult<usize> {
        let rec_bytes = self.fold.record.bytes();
        let acc_bytes = self.fold.accumulator.bytes();
        let runs_payload = groups
            .max(64)
            .checked_mul(acc_bytes)
            .ok_or_else(overflow_err)?
            .min(RUNS_FLOOR_MAX);
        let runs = RUN_OFF
            .checked_add(runs_payload.checked_mul(4).ok_or_else(overflow_err)?)
            .ok_or_else(overflow_err)?;
        let res = match self.result {
            ResultForm::CountTopK { k, .. } => checked_up8(
                OWNER_HDR_BYTES
                    .checked_add(k.checked_mul(acc_bytes).ok_or_else(overflow_err)?)
                    .ok_or_else(overflow_err)?,
            )
            .ok_or_else(overflow_err)?,
            ResultForm::Runs => runs,
            #[cfg(test)]
            ResultForm::KeyTopK { .. } => runs,
        };
        let table_floor = TABLE_HDR_BYTES
            .checked_add(64_usize.checked_mul(rec_bytes).ok_or_else(overflow_err)?)
            .ok_or_else(overflow_err)?;
        let floor = res
            .checked_add(2 * ROUND2_MIN_BYTES)
            .and_then(|v| v.checked_add(table_floor))
            .ok_or_else(overflow_err)?;
        Ok(floor)
    }

    /// Raises `floor` to fit a dense area when the dense domain is eligible and
    /// pays at [`GRANT_FLOOR_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if size calculations
    /// overflow `usize`.
    fn dense_floor(&self, floor: usize) -> DataFusionResult<usize> {
        let Ok(grant_floor) = usize::try_from(GRANT_FLOOR_BYTES) else {
            return Ok(floor);
        };
        if !self.dense_eligible(grant_floor) {
            return Ok(floor);
        }
        let Some(dense) = self.dense else {
            return Ok(floor);
        };
        let Some(slot_span) = dense_slot_span(self, dense) else {
            return Ok(floor);
        };
        let acc_bytes = self.fold.accumulator.bytes();
        let Some(area) = dense_area_bytes(slot_span, dense.rider_entries, acc_bytes) else {
            return Ok(floor);
        };
        let min_with_area = area
            .checked_add(DENSE_MARKER_BYTES)
            .and_then(|v| v.checked_add(DENSE_TABLE_FLOOR))
            .ok_or_else(overflow_err)?;
        let mut candidate = floor.max(min_with_area);
        for _ in 0..64 {
            if let Ok(layout) = RegionLayout::try_new(candidate, self)
                && layout.dense_active()
            {
                return checked_up8(candidate).ok_or_else(overflow_err);
            }
            let step = (candidate / 8).max(64 << 10);
            candidate = candidate.checked_add(step).ok_or_else(overflow_err)?;
        }
        Ok(floor)
    }
}

/// Checked word offsets describing the five disjoint partitions of an
/// [`OwnerRegion`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RegionLayout {
    /// Word count of the `result` prefix slice.
    result_words: usize,
    /// Word count of the `round2` slice (`0` for one-round owners).
    round2_words: usize,
    /// Word count of the `dense` area slice (`0` when ordinary/pair mode).
    dense_words: usize,
    /// Word count of the `marker` slice (`1` when `dense` was proposed in
    /// two-round mode, `0` otherwise).
    marker_words: usize,
    /// Word count of the fold `table` slice.
    table_words: usize,
    /// Total region size in `u64` words.
    total_words: usize,
    /// Byte size requested for the round-2 hot table (`0` for one-round).
    round2_hot_bytes: usize,
}

impl RegionLayout {
    /// Computes and validates the complete region layout for `bytes` under `plan`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] on invalid result descriptors, or
    /// [`DataFusionError::ResourcesExhausted`] if offsets overflow or
    /// `bytes` cannot hold the minimum required geometry.
    pub(crate) fn try_new(bytes: usize, plan: &OwnerPlan) -> DataFusionResult<Self> {
        plan.validate()?;
        let aligned_bytes = down8(bytes);
        if aligned_bytes < OWNER_HDR_BYTES {
            return Err(insufficient_err("owner region smaller than owner header"));
        }
        if plan.is_two_round() {
            Self::compute_two_round(aligned_bytes, plan)
        } else {
            Self::compute_one_round(aligned_bytes, plan)
        }
    }

    /// Computes ordinary one-round layout (`result` + `table`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `bytes` is too small
    /// or offsets overflow.
    fn compute_one_round(bytes: usize, plan: &OwnerPlan) -> DataFusionResult<Self> {
        let rec_bytes = plan.fold.record.bytes();
        let min_table = TABLE_HDR_BYTES
            .checked_add(2_usize.checked_mul(rec_bytes).ok_or_else(overflow_err)?)
            .ok_or_else(overflow_err)?;
        let table_off = match plan.result {
            ResultForm::CountTopK { k, .. } => checked_up8(
                OWNER_HDR_BYTES
                    .checked_add(k.checked_mul(rec_bytes).ok_or_else(overflow_err)?)
                    .ok_or_else(overflow_err)?,
            )
            .ok_or_else(overflow_err)?,
            #[cfg(test)]
            ResultForm::KeyTopK { k } => {
                let recs = k.checked_mul(rec_bytes).ok_or_else(overflow_err)?;
                let heap = k.checked_mul(4).ok_or_else(overflow_err)?;
                checked_up8(
                    OWNER_HDR_BYTES
                        .checked_add(recs)
                        .and_then(|v| v.checked_add(heap))
                        .ok_or_else(overflow_err)?,
                )
                .ok_or_else(overflow_err)?
            }
            ResultForm::Runs => {
                if bytes < RUN_OFF {
                    return Err(insufficient_err("owner region smaller than run directory"));
                }
                let cap = plan.table_cap_override.unwrap_or(OWNER_TABLE_CAP_DEFAULT);
                let half = down8(bytes.saturating_sub(RUN_OFF) / 2);
                bytes - half.min(cap)
            }
        };
        if table_off
            .checked_add(min_table)
            .is_none_or(|end| end > bytes)
        {
            return Err(insufficient_err(
                "owner region too small for result and minimum table",
            ));
        }
        let total_words = bytes / 8;
        let result_words = table_off / 8;
        let table_words = total_words - result_words;
        Ok(Self {
            result_words,
            round2_words: 0,
            dense_words: 0,
            marker_words: 0,
            table_words,
            total_words,
            round2_hot_bytes: 0,
        })
    }

    /// Computes two-round distinct layout (`result`, `round2`, optional `dense`,
    /// optional `marker`, `table`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] for unsupported `KeyTopK`, or
    /// [`DataFusionError::ResourcesExhausted`] if `bytes` cannot accommodate the
    /// required slices.
    fn compute_two_round(bytes: usize, plan: &OwnerPlan) -> DataFusionResult<Self> {
        let rec_bytes = plan.fold.record.bytes();
        let acc_bytes = plan.fold.accumulator.bytes();
        let res_end = match plan.result {
            ResultForm::CountTopK { k, .. } => checked_up8(
                OWNER_HDR_BYTES
                    .checked_add(k.checked_mul(acc_bytes).ok_or_else(overflow_err)?)
                    .ok_or_else(overflow_err)?,
            )
            .ok_or_else(overflow_err)?,
            ResultForm::Runs => {
                if bytes < RUN_OFF {
                    return Err(insufficient_err(
                        "distinct owner region smaller than run directory",
                    ));
                }
                RUN_OFF
                    .checked_add(down8((bytes - RUN_OFF) / 4))
                    .ok_or_else(overflow_err)?
            }
            #[cfg(test)]
            ResultForm::KeyTopK { .. } => {
                return Err(DataFusionError::Plan(
                    "key-ordered top-k is unsupported for two-round distinct".to_owned(),
                ));
            }
        };
        let r2_off = checked_up8(res_end).ok_or_else(overflow_err)?;
        if r2_off >= bytes {
            return Err(insufficient_err(
                "distinct owner region exhausted by results",
            ));
        }
        let residual = bytes - r2_off;

        if let Some(layout) = Self::try_two_round_dense(bytes, r2_off, plan) {
            return Ok(layout);
        }

        let marker_bytes = if plan.dense.is_some() {
            DENSE_MARKER_BYTES
        } else {
            0
        };
        let r2_half = down8(residual / 2);
        let table_off = r2_off + r2_half;
        let min_table = TABLE_HDR_BYTES
            .checked_add(2_usize.checked_mul(rec_bytes).ok_or_else(overflow_err)?)
            .ok_or_else(overflow_err)?;
        if r2_half < ROUND2_MIN_BYTES + marker_bytes
            || table_off
                .checked_add(min_table)
                .is_none_or(|end| end > bytes)
        {
            return Err(insufficient_err(
                "distinct owner region too small for round-2 and ordinary table",
            ));
        }
        let r2_bytes = r2_half - marker_bytes;
        let total_words = bytes / 8;
        let result_words = r2_off / 8;
        let round2_words = r2_bytes / 8;
        let marker_words = marker_bytes / 8;
        let table_words = total_words - result_words - round2_words - marker_words;
        Ok(Self {
            result_words,
            round2_words,
            dense_words: 0,
            marker_words,
            table_words,
            total_words,
            round2_hot_bytes: round2_hot_table_bytes(plan.groups, acc_bytes, r2_bytes, false),
        })
    }

    /// Attempts the dense two-round layout (`1/4` residual for round2 + dense
    /// area + marker + >= 1 MiB table), returning `None` if eligibility or
    /// capacity predicates fail.
    fn try_two_round_dense(bytes: usize, r2_off: usize, plan: &OwnerPlan) -> Option<Self> {
        if !plan.dense_eligible(bytes) {
            return None;
        }
        let dense = plan.dense?;
        let slot_span = dense_slot_span(plan, dense)?;
        let acc_bytes = plan.fold.accumulator.bytes();
        let dense_sz = dense_area_bytes(slot_span, dense.rider_entries, acc_bytes)?;
        let r2_bytes = down8(bytes.checked_sub(r2_off)? / 4);
        let dense_off = r2_off + r2_bytes;
        let table_off = dense_off
            .checked_add(dense_sz)
            .and_then(|v| v.checked_add(DENSE_MARKER_BYTES))?;
        if r2_bytes < ROUND2_MIN_BYTES || table_off.checked_add(DENSE_TABLE_FLOOR)? > bytes {
            return None;
        }
        let total_words = bytes / 8;
        let result_words = r2_off / 8;
        let round2_words = r2_bytes / 8;
        let dense_words = dense_sz / 8;
        let marker_words = DENSE_MARKER_BYTES / 8;
        let table_words = total_words - result_words - round2_words - dense_words - marker_words;
        Some(Self {
            result_words,
            round2_words,
            dense_words,
            marker_words,
            table_words,
            total_words,
            round2_hot_bytes: round2_hot_table_bytes(plan.groups, acc_bytes, r2_bytes, true),
        })
    }

    /// Returns whether dense round-1 storage is active in this layout.
    #[inline]
    #[must_use]
    pub(crate) const fn dense_active(&self) -> bool {
        self.dense_words > 0
    }

    /// Returns total allocated region words.
    #[inline]
    #[must_use]
    pub(crate) const fn total_words(&self) -> usize {
        self.total_words
    }

    /// Returns word count of the body allocation (`marker`, `dense`, `table`,
    /// and `round2`) that follows `result`.
    #[inline]
    #[must_use]
    const fn body_words(&self) -> usize {
        self.total_words - self.result_words
    }

    /// Returns word offset of the `table` slice within the body allocation.
    #[inline]
    #[must_use]
    const fn table_body_offset(&self) -> usize {
        self.marker_words + self.dense_words
    }

    /// Returns byte offset of the `round2` slice (`0` when absent).
    #[inline]
    #[must_use]
    pub(crate) const fn round2_byte_offset(&self) -> usize {
        if self.round2_words == 0 {
            0
        } else {
            (self.result_words + self.marker_words + self.dense_words + self.table_words) * 8
        }
    }

    /// Returns byte offset of the `table` slice.
    #[inline]
    #[must_use]
    pub(crate) const fn table_byte_offset(&self) -> usize {
        (self.result_words + self.marker_words + self.dense_words) * 8
    }

    /// Returns byte distance from `table` back to `dense` (`0` when inactive).
    #[inline]
    #[must_use]
    pub(crate) const fn dense_back_bytes(&self) -> usize {
        if self.dense_words == 0 {
            0
        } else {
            self.dense_words * 8
        }
    }

    /// Returns the clamped round-2 hot-table request in bytes.
    #[inline]
    #[must_use]
    pub(crate) const fn round2_hot_bytes(&self) -> usize {
        self.round2_hot_bytes
    }

    /// Returns byte length of the `result` slice.
    #[inline]
    #[must_use]
    pub(crate) const fn result_bytes(&self) -> usize {
        self.result_words * 8
    }

    /// Returns byte length of the `round2` slice.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn round2_bytes(&self) -> usize {
        self.round2_words * 8
    }

    /// Returns byte length of the `marker` slice.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn marker_bytes(&self) -> usize {
        self.marker_words * 8
    }

    /// Returns byte length of the `table` slice.
    #[inline]
    #[must_use]
    pub(crate) const fn table_bytes(&self) -> usize {
        self.table_words * 8
    }
}

/// Disjoint mutable `u64` slices carved from an [`OwnerRegion`].
pub(crate) struct OwnerSlices<'a> {
    /// Result header, run directory/records, or Top-K slots.
    pub(crate) result: &'a mut [u64],
    /// Round-2 phase-1 table and block pool (empty for one-round owners).
    pub(crate) round2: &'a mut [u64],
    /// Dense round-1 index and accumulator area (empty unless dense is active).
    pub(crate) dense: &'a mut [u64],
    /// Dense marker word (`8` bytes when dense was proposed, empty otherwise).
    pub(crate) marker: &'a mut [u64],
    /// Working open-addressed hash table space.
    pub(crate) table: &'a mut [u64],
}

/// Single pre-admitted `u64` backing region for one bounded owner.
///
/// Storage is split in two so the table is reachable without materializing
/// result capacity: [`Self::result`] holds the `result` slice and
/// [`Self::words`] holds `marker`, `dense`, `table`, and `round2` contiguously
/// in that order. Both are lazily zero-initialized, so every exposed word is
/// initialized safe storage, yet result capacity no reduction has needed and
/// unused trailing phases are never zeroed.
pub(crate) struct OwnerRegion {
    /// `result` storage reserved for [`RegionLayout::result_words`] and
    /// initialized only as far as emitted results require.
    result: Vec<u64>,
    /// `marker`, `dense`, `table`, and `round2` storage, lazily grown up to
    /// [`RegionLayout::body_words`].
    words: Vec<u64>,
    /// Single query-pool reservation governing both allocations until handoff.
    reservation: TrackedReservation,
    /// Depot lending both allocations and receiving them back from their final
    /// borrower; `None` frees them instead.
    depot: Option<Arc<RegionDepot>>,
    /// Checked slice offsets for both allocations.
    layout: RegionLayout,
    /// Count of leading `table` words already present in [`Self::words`] from a
    /// reused region that require explicit clearing before probing.
    table_dirty_words: usize,
    /// Whether `result` holds a run directory and runs, initialized as runs
    /// are emitted; Top-K heaps are initialized whole before their first offer.
    runs_result: bool,
    /// Initialization and reopen events, observable only in tests.
    #[cfg(test)]
    init_counts: RegionInitCounts,
}

/// Test-only tally of the storage work an [`OwnerRegion`] performs, so tests
/// prove lazy initialization and reuse instead of inferring them from output.
///
/// Each field counts events (calls that did the work), not words.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RegionInitCounts {
    /// Lazy zero-initializations of fresh `result` words past the header
    /// written at open and reopen.
    pub(crate) result_inits: usize,
    /// Zero-initializations of fresh body words (`marker`, `dense`, `table`,
    /// `round2`) other than count Top-K candidate scratch.
    pub(crate) table_inits: usize,
    /// Clears of a dirty `table` prefix left by an earlier table.
    pub(crate) dirty_clears: usize,
    /// Zero-initializations of fresh count Top-K candidate scratch words
    /// after a table.
    pub(crate) scratch_inits: usize,
    /// Reopens that replaced at least one allocation too small to fit.
    pub(crate) reopen_grows: usize,
    /// Reopens that reused both allocations and their initialized prefixes.
    pub(crate) reopen_reuses: usize,
}

/// Acquires empty `result` and body storage holding at least `words` each
/// (`0` leaves that allocation unallocated) and admits `kept_bytes` plus their
/// combined actual capacity into `reservation` with one exact sync: through
/// `depot` when governed, otherwise as exact fresh allocations. Allocator
/// slack beyond the request is admitted before returning.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on arithmetic overflow,
/// reservation refusal, or fallible allocation failure.
fn take_region_storage(
    depot: Option<&RegionDepot>,
    words: [usize; 2],
    kept_bytes: usize,
    reservation: &mut TrackedReservation,
) -> DataFusionResult<[Vec<u64>; 2]> {
    if let Some(depot) = depot {
        return depot.try_take_u64_vecs_admitting(words, kept_bytes, reservation);
    }
    let bytes = words
        .iter()
        .try_fold(kept_bytes, |acc, w| acc.checked_add(w.checked_mul(8)?))
        .ok_or_else(overflow_err)?;
    reservation.sync_exact(bytes)?;
    let mut storage = [Vec::new(), Vec::new()];
    for (vec, w) in storage.iter_mut().zip(words) {
        vec.try_reserve_exact(w).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("owner region allocation failed: {e}"))
        })?;
    }
    let actual_words = storage[0].capacity() + storage[1].capacity();
    reservation.sync_exact(kept_bytes.saturating_add(actual_words.saturating_mul(8)))?;
    Ok(storage)
}

/// Settles `reservation` to zero, then parks `storage` in `depot` (which
/// charges what it retains) or frees it when ungoverned or refused.
fn park_region_storage(
    depot: Option<Arc<RegionDepot>>,
    reservation: &mut TrackedReservation,
    storage: [Vec<u64>; 2],
) {
    if let Some(depot) = depot {
        reservation.shrink_up_to(usize::MAX);
        depot.put_vecs(storage);
    }
}

impl Drop for OwnerRegion {
    /// Returns both allocations to the depot: the region is their final borrower.
    fn drop(&mut self) {
        let storage = [
            core::mem::take(&mut self.result),
            core::mem::take(&mut self.words),
        ];
        park_region_storage(self.depot.take(), &mut self.reservation, storage);
    }
}

impl OwnerRegion {
    /// [`Self::try_open_governed`] without a depot: exact fresh storage that
    /// is freed on release.
    ///
    /// # Errors
    ///
    /// As [`Self::try_open_governed`].
    pub(crate) fn try_open(
        reservation: TrackedReservation,
        bytes: usize,
        plan: &OwnerPlan,
    ) -> DataFusionResult<Self> {
        Self::try_open_governed(reservation, bytes, plan, None)
    }

    /// Validates `plan` for `bytes`, borrows storage from `depot` (fresh on a
    /// miss), admits its actual capacity once through `reservation`, and
    /// initializes only the leading header words.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `bytes` fails layout
    /// bounds, admission is refused even at exact capacity, or fallible
    /// allocation fails.
    pub(crate) fn try_open_governed(
        mut reservation: TrackedReservation,
        bytes: usize,
        plan: &OwnerPlan,
        depot: Option<Arc<RegionDepot>>,
    ) -> DataFusionResult<Self> {
        let layout = RegionLayout::try_new(bytes, plan)?;
        let [mut result, words] = take_region_storage(
            depot.as_deref(),
            [layout.result_words, layout.body_words()],
            0,
            &mut reservation,
        )?;
        result.resize((OWNER_HDR_BYTES / 8).min(layout.result_words), 0);
        Ok(Self {
            result,
            words,
            reservation,
            depot,
            layout,
            table_dirty_words: 0,
            runs_result: matches!(plan.result, ResultForm::Runs),
            #[cfg(test)]
            init_counts: RegionInitCounts::default(),
        })
    }

    /// Returns the checked [`RegionLayout`] for this region.
    #[inline]
    #[must_use]
    pub(crate) const fn layout(&self) -> &RegionLayout {
        &self.layout
    }

    /// Returns currently admitted pool bytes backing this region.
    #[inline]
    #[must_use]
    pub(crate) const fn reserved_bytes(&self) -> usize {
        self.reservation.reserved()
    }

    /// Returns the initialized output prefix of `result` up to `used_words`.
    #[inline]
    #[must_use]
    pub(crate) fn active_words(&self, used_words: usize) -> &[u64] {
        &self.result[..used_words.min(self.result.len())]
    }

    /// Returns the count of words currently zero-initialized across both
    /// allocations.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn initialized_words(&self) -> usize {
        self.result.len() + self.words.len()
    }

    /// Returns the count of `result` words currently initialized.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn initialized_result_words(&self) -> usize {
        self.result.len()
    }

    /// Returns the storage initialization and reopen events so far.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn init_counts(&self) -> RegionInitCounts {
        self.init_counts
    }

    /// Clears the dirty prefix `table[..dirty_words]` an earlier table left so
    /// every `desc`-sized slot inside it reads vacant.
    ///
    /// Records of at most [`CONTIGUOUS_CLEAR_MAX_WORDS`] words put a sentinel
    /// on every cache line or every other one, so a strided sentinel walk would
    /// read and write nearly every line anyway; those prefixes are zeroed
    /// contiguously, which a bulk store does without reading the lines. Wider
    /// records clear only each slot's sentinel word, leaving whole cache lines
    /// untouched. That is sound only for tables whose inserts overwrite the
    /// whole record and whose readers skip vacant slots by sentinel alone; the
    /// stale non-sentinel words left behind stay inside the caller's dirty
    /// high-water mark, so a later layout that requires zeroed slots still
    /// clears them in full. Dirty words are always initialized, so this never
    /// initializes storage.
    pub(crate) fn clear_dirty_table(&mut self, desc: &RecordDesc, dirty_words: usize) {
        if dirty_words == 0 {
            return;
        }
        #[cfg(test)]
        {
            self.init_counts.dirty_clears += 1;
        }
        let off = self.layout.table_body_offset();
        let end = (off + dirty_words.min(self.layout.table_words)).min(self.words.len());
        let Some(dirty) = self.words.get_mut(off..end) else {
            return;
        };
        let stride = desc.words().max(1);
        if stride <= CONTIGUOUS_CLEAR_MAX_WORDS {
            dirty.fill(0);
        } else if let Some(tail) = dirty.get_mut(desc.sentinel()..) {
            tail.iter_mut().step_by(stride).for_each(|w| *w = 0);
        }
    }

    /// Consumes and clears the count of leading `table` words already present
    /// in backing storage after a region reopen that require clearing before
    /// probing.
    #[inline]
    pub(crate) fn take_table_dirty_words(&mut self) -> usize {
        core::mem::take(&mut self.table_dirty_words)
    }

    /// Returns the count of `table` words currently present in initialized
    /// backing storage.
    #[inline]
    #[must_use]
    pub(crate) fn initialized_table_words(&self) -> usize {
        self.words
            .len()
            .saturating_sub(self.layout.table_body_offset())
    }

    /// Ensures the leading [`OWNER_HDR_BYTES`] result header words exist and
    /// returns a mutable slice to them without zeroing trailing `result` slack.
    #[inline]
    pub(crate) fn header_slice_mut(&mut self) -> &mut [u64] {
        let hdr_words = (OWNER_HDR_BYTES / 8).min(self.layout.result_words);
        self.ensure_result_words(hdr_words);
        &mut self.result[..hdr_words]
    }

    /// Initializes the `result` words a reduction emitting at most
    /// `emit_words` record words may write: for runs, the run directory plus
    /// `emit_words` past the `run_bytes` already emitted; for Top-K, the whole
    /// bounded heap. Run capacity beyond that stays uninitialized, and the
    /// exposed slice never ends before the true capacity a run reduction
    /// could reach, so result exhaustion is detected exactly as before.
    #[inline]
    pub(crate) fn ensure_result_room(&mut self, run_bytes: u64, emit_words: usize) {
        let target = if self.runs_result {
            let run_words = usize::try_from(run_bytes).unwrap_or(usize::MAX) / 8;
            (RUN_OFF / 8)
                .saturating_add(run_words)
                .saturating_add(emit_words)
        } else {
            self.layout.result_words
        };
        self.ensure_result_words(target);
    }

    /// Ensures `self.result` is initialized with zeros up to `target_words`
    /// (clamped to [`RegionLayout::result_words`]).
    #[inline]
    fn ensure_result_words(&mut self, target_words: usize) {
        let clamped = target_words.min(self.layout.result_words);
        if self.result.len() < clamped {
            #[cfg(test)]
            {
                self.init_counts.result_inits += 1;
            }
            self.result.resize(clamped, 0);
        }
    }

    /// Ensures `self.words` is initialized with zeros up to `target_words`
    /// (clamped to [`RegionLayout::body_words`]).
    #[inline]
    fn ensure_body_words(&mut self, target_words: usize) {
        let clamped = target_words.min(self.layout.body_words());
        if self.words.len() < clamped {
            #[cfg(test)]
            {
                self.init_counts.table_inits += 1;
            }
            self.words.resize(clamped, 0);
        }
    }

    /// Ensures the active Round-1 body prefix (`marker`, `dense`, and
    /// `table_prefix_words` of `table`) is initialized and returns disjoint
    /// slices without zero-initializing unused `table` slack or `round2`.
    ///
    /// `result` is only its initialized prefix (at least the header): callers
    /// emitting results first call [`Self::ensure_result_room`].
    #[inline]
    pub(crate) fn split_active_round1(&mut self, table_prefix_words: usize) -> OwnerSlices<'_> {
        let table_len = table_prefix_words.min(self.layout.table_words);
        self.ensure_body_words(self.layout.table_body_offset() + table_len);
        let (marker, rest) = self.words.split_at_mut(self.layout.marker_words);
        let (dense, rest) = rest.split_at_mut(self.layout.dense_words);
        OwnerSlices {
            result: &mut self.result,
            round2: &mut [],
            dense,
            marker,
            table: &mut rest[..table_len],
        }
    }

    /// [`Self::split_active_round1`] for a `table_words` table followed by
    /// `scratch_words` of count Top-K candidate scratch, both initialized and
    /// exposed as one `table` slice of `table_words + scratch_words` words.
    #[inline]
    pub(crate) fn split_round1_with_scratch(
        &mut self,
        table_words: usize,
        scratch_words: usize,
    ) -> OwnerSlices<'_> {
        let off = self.layout.table_body_offset();
        self.ensure_body_words(off + table_words);
        #[cfg(test)]
        {
            let end = off + (table_words + scratch_words).min(self.layout.table_words);
            if self.words.len() < end {
                self.init_counts.scratch_inits += 1;
                self.words.resize(end, 0);
            }
        }
        self.split_active_round1(table_words + scratch_words)
    }

    /// Ensures `round2` is initialized and returns a mutable slice to it.
    #[inline]
    pub(crate) fn round2_mut(&mut self) -> &mut [u64] {
        self.ensure_body_words(self.layout.body_words());
        let r2_off = self.layout.table_body_offset() + self.layout.table_words;
        &mut self.words[r2_off..r2_off + self.layout.round2_words]
    }

    /// Ensures the full region is zero-initialized and splits it into five
    /// disjoint slices (`result`, `marker`, `dense`, `table`, `round2`).
    #[inline]
    pub(crate) fn split(&mut self) -> OwnerSlices<'_> {
        self.ensure_result_words(self.layout.result_words);
        self.ensure_body_words(self.layout.body_words());
        let (marker, rest) = self.words.split_at_mut(self.layout.marker_words);
        let (dense, rest) = rest.split_at_mut(self.layout.dense_words);
        let (table, rest) = rest.split_at_mut(self.layout.table_words);
        OwnerSlices {
            result: &mut self.result,
            round2: &mut rest[..self.layout.round2_words],
            dense,
            marker,
            table,
        }
    }

    /// Reopens an existing [`OwnerRegion`] at `bytes` for `plan`, reusing each
    /// allocation and its initialized prefix when its capacity fits, and
    /// replacing only an allocation that must grow without copying stale data.
    /// After a replacement the reservation is synced once to the combined
    /// actual capacity of both allocations.
    ///
    /// Zeroes only the result header and dense marker; every initialized
    /// `table` word is reported dirty through [`Self::take_table_dirty_words`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `bytes` fails layout
    /// bounds, growth admission is refused even at exact capacity, or
    /// allocation fails.
    pub(crate) fn try_reopen_reusing(
        mut self,
        bytes: usize,
        plan: &OwnerPlan,
    ) -> DataFusionResult<Self> {
        let new_layout = RegionLayout::try_new(bytes, plan)?;
        let grow_result = new_layout.result_words > self.result.capacity();
        let grow_body = new_layout.body_words() > self.words.capacity();
        if grow_result || grow_body {
            // Release storage that must grow before acquiring its replacement
            // so allocation never copies discarded words via `realloc`.
            if grow_result {
                self.result = Vec::new();
            }
            if grow_body {
                self.words = Vec::new();
            }
            let kept_bytes = (self.result.capacity() + self.words.capacity()) * 8;
            let want = [
                if grow_result {
                    new_layout.result_words
                } else {
                    0
                },
                if grow_body {
                    new_layout.body_words()
                } else {
                    0
                },
            ];
            let depot = self.depot.as_deref();
            let [result, words] =
                take_region_storage(depot, want, kept_bytes, &mut self.reservation)?;
            if grow_result {
                self.result = result;
            }
            if grow_body {
                self.words = words;
            }
            #[cfg(test)]
            {
                self.init_counts.reopen_grows += 1;
            }
        } else {
            #[cfg(test)]
            {
                self.init_counts.reopen_reuses += 1;
            }
        }
        self.result.truncate(new_layout.result_words);
        self.words.truncate(new_layout.body_words());
        let hdr_words = (OWNER_HDR_BYTES / 8).min(new_layout.result_words);
        if self.result.len() < hdr_words {
            self.result.resize(hdr_words, 0);
        }
        self.result[..hdr_words].fill(0);
        if let Some(marker) = self.words.get_mut(..new_layout.marker_words) {
            marker.fill(0);
        }
        self.table_dirty_words = self
            .words
            .len()
            .saturating_sub(new_layout.table_body_offset());
        self.layout = new_layout;
        self.runs_result = matches!(plan.result, ResultForm::Runs);
        Ok(self)
    }

    /// Copies the active `used_words` result prefix into a compact
    /// [`OwnedOutput`] governed by `out_reservation`, returning the large
    /// [`OwnerRegion`] intact for subsequent partition batches.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `used_words` exceeds result capacity,
    /// `out_reservation` refuses growth, or allocation fails.
    pub(crate) fn clone_compact_output_and_keep(
        &mut self,
        used_words: usize,
        mut out_reservation: TrackedReservation,
    ) -> DataFusionResult<OwnedOutput> {
        self.check_used_words(used_words)?;
        self.ensure_result_words(used_words);
        let out_bytes = used_words.checked_mul(8).ok_or_else(overflow_err)?;
        out_reservation.try_grow_to(out_bytes)?;
        let mut words = Vec::new();
        words.try_reserve_exact(used_words).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("compact owner output alloc failed: {e}"))
        })?;
        let actual_cap_bytes = words.capacity().checked_mul(8).ok_or_else(overflow_err)?;
        if actual_cap_bytes > out_reservation.reserved() {
            return Err(DataFusionError::ResourcesExhausted(format!(
                "compact owner output capacity {actual_cap_bytes} exceeds admitted {}",
                out_reservation.reserved()
            )));
        }
        words.extend_from_slice(&self.result[..used_words]);
        Ok(OwnedOutput {
            words,
            used_words,
            reservation: out_reservation,
            body: Vec::new(),
            depot: None,
        })
    }

    /// Transfers ownership of the `result` allocation, the body allocation,
    /// the region's unshrunk [`TrackedReservation`], and its depot into an
    /// [`OwnedOutput`] covering `used_words`. The output retains the body
    /// alongside the result, so both stay charged until the output, now their
    /// final borrower, drops and returns them to the depot or frees them.
    ///
    /// Never shrinks accounting while either allocation stays live.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `used_words` exceeds result capacity.
    pub(crate) fn into_output(mut self, used_words: usize) -> DataFusionResult<OwnedOutput> {
        self.check_used_words(used_words)?;
        self.ensure_result_words(used_words);
        let empty = self.reservation.new_empty();
        Ok(OwnedOutput {
            words: core::mem::take(&mut self.result),
            used_words,
            reservation: core::mem::replace(&mut self.reservation, empty),
            body: core::mem::take(&mut self.words),
            depot: self.depot.take(),
        })
    }

    /// Rejects an output prefix longer than the `result` capacity.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `used_words` exceeds
    /// [`RegionLayout::result_words`].
    fn check_used_words(&self, used_words: usize) -> DataFusionResult<()> {
        if used_words > self.layout.result_words {
            return Err(DataFusionError::Plan(format!(
                "used_words ({used_words}) exceeds result capacity ({})",
                self.layout.result_words
            )));
        }
        Ok(())
    }
}

/// Owned region result paired with its live [`TrackedReservation`] so
/// accounting remains continuous until the last consumer releases it.
pub(crate) struct OwnedOutput {
    /// Backing allocation owned until dropped or transferred into Arrow buffers.
    words: Vec<u64>,
    /// Number of valid result words starting at offset `0`.
    used_words: usize,
    /// Unshrunk reservation matching [`Self::words`] and [`Self::body`] capacity.
    reservation: TrackedReservation,
    /// Region body storage kept with its charge until this output releases it.
    body: Vec<u64>,
    /// Depot receiving [`Self::words`] and [`Self::body`] on drop; `None` frees.
    depot: Option<Arc<RegionDepot>>,
}

impl Drop for OwnedOutput {
    /// Returns region storage to its depot: the output is its final borrower.
    fn drop(&mut self) {
        let storage = [
            core::mem::take(&mut self.words),
            core::mem::take(&mut self.body),
        ];
        park_region_storage(self.depot.take(), &mut self.reservation, storage);
    }
}

/// Zero-copy owner pairing a sliced Arrow [`Buffer`] with its unshrunk
/// [`TrackedReservation`] so accounting stays attached through the last clone.
#[cfg(test)]
struct ChargedOutputBuffer {
    buffer: Buffer,
    _reservation: TrackedReservation,
}

#[cfg(test)]
impl AsRef<[u8]> for ChargedOutputBuffer {
    fn as_ref(&self) -> &[u8] {
        self.buffer.as_slice()
    }
}

/// Column representation governed by [`PreparedOutputLayout`].
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopiedColumnKind {
    /// 64-bit unsigned integer column (`DataType::UInt64`).
    UInt64 {
        /// Whether this column carries a per-row null validity bitmap.
        nullable: bool,
    },
    /// 64-bit signed integer column (`DataType::Int64`).
    Int64 {
        /// Whether this column carries a per-row null validity bitmap.
        nullable: bool,
    },
}

#[cfg(test)]
impl CopiedColumnKind {
    /// Returns the per-row element byte width of this column.
    #[inline]
    #[must_use]
    const fn elem_bytes(self) -> usize {
        match self {
            Self::UInt64 { .. } | Self::Int64 { .. } => 8,
        }
    }

    /// Returns whether this column reserves a per-row null validity bitmap.
    #[inline]
    #[must_use]
    const fn nullable(self) -> bool {
        match self {
            Self::UInt64 { nullable } | Self::Int64 { nullable } => nullable,
        }
    }

    /// Returns whether `dt` matches this column's Arrow physical type.
    #[inline]
    #[must_use]
    fn matches_data_type(self, dt: &DataType) -> bool {
        matches!(
            (self, dt),
            (Self::UInt64 { .. }, DataType::UInt64) | (Self::Int64 { .. }, DataType::Int64)
        )
    }
}

/// Validated copied-output schema and column descriptors used to compute
/// checked output admission bytes before constructing any Arrow columns.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreparedOutputLayout {
    schema: SchemaRef,
    columns: Box<[CopiedColumnKind]>,
}

#[cfg(test)]
impl PreparedOutputLayout {
    /// Validates `columns` against `schema` fields and constructs a
    /// [`PreparedOutputLayout`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if column counts, Arrow [`DataType`]s,
    /// or nullability flags disagree with `schema`.
    pub(crate) fn try_new(
        schema: SchemaRef,
        columns: &[CopiedColumnKind],
    ) -> DataFusionResult<Self> {
        if columns.len() != schema.fields().len() {
            return Err(DataFusionError::Plan(format!(
                "prepared output column count ({}) does not match schema fields ({})",
                columns.len(),
                schema.fields().len()
            )));
        }
        for (idx, (&col, field)) in columns.iter().zip(schema.fields()).enumerate() {
            if !col.matches_data_type(field.data_type()) {
                return Err(DataFusionError::Plan(format!(
                    "prepared output column {idx} ({col:?}) does not match schema type {:?}",
                    field.data_type()
                )));
            }
            if col.nullable() != field.is_nullable() {
                return Err(DataFusionError::Plan(format!(
                    "prepared output column {idx} nullability ({}) does not match schema ({})",
                    col.nullable(),
                    field.is_nullable()
                )));
            }
        }
        Ok(Self {
            schema,
            columns: Box::from(columns),
        })
    }

    /// Returns the validated Arrow schema.
    #[inline]
    #[must_use]
    pub(crate) const fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    /// Computes total checked buffer bytes required to materialize `num_rows`
    /// across all columns and nullable validity bitmaps.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if byte arithmetic
    /// overflows `usize`.
    pub(crate) fn checked_batch_bytes(&self, num_rows: usize) -> DataFusionResult<usize> {
        if num_rows == 0 {
            return Ok(0);
        }
        let null_bytes = num_rows.div_ceil(8);
        let mut total = 0_usize;
        for &col in &self.columns {
            let val_bytes = num_rows
                .checked_mul(col.elem_bytes())
                .ok_or_else(overflow_err)?;
            total = total.checked_add(val_bytes).ok_or_else(overflow_err)?;
            if col.nullable() {
                total = total.checked_add(null_bytes).ok_or_else(overflow_err)?;
            }
        }
        Ok(total)
    }
}

/// Typed backing storage allocated from the admitted output reservation.
#[cfg(test)]
enum AdmittedValues {
    UInt64(Vec<u64>),
    Int64(Vec<i64>),
}

/// One pre-admitted column buffer pair inside [`AdmittedBatchBuilder`].
#[cfg(test)]
struct AdmittedColumnSlot {
    values: AdmittedValues,
    values_res: TrackedReservation,
    nulls: Option<(Vec<u8>, TrackedReservation)>,
    written: bool,
}

/// Opaque pre-admitted copied-output builder governing Arrow column buffers
/// inside [`OwnedOutput::into_retained_batches`].
#[cfg(test)]
pub(crate) struct AdmittedBatchBuilder<'a> {
    num_rows: usize,
    slots: Vec<AdmittedColumnSlot>,
    _phantom: std::marker::PhantomData<&'a mut ()>,
}

#[cfg(test)]
impl AdmittedBatchBuilder<'_> {
    /// Allocates and reserves exact backing buffers for `num_rows` across
    /// `layout` from `res`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if allocation or
    /// capacity-slack admission fails.
    fn try_open(
        res: &mut TrackedReservation,
        layout: &PreparedOutputLayout,
        num_rows: usize,
    ) -> DataFusionResult<Self> {
        let mut slots = Vec::new();
        slots.try_reserve_exact(layout.columns.len()).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("output builder slot alloc failed: {e}"))
        })?;
        let null_bytes = num_rows.div_ceil(8);
        for &col in &layout.columns {
            let (values, values_res) = match col {
                CopiedColumnKind::UInt64 { .. } => {
                    let (v, r) = alloc_admitted_vec::<u64>(res, num_rows, 0)?;
                    (AdmittedValues::UInt64(v), r)
                }
                CopiedColumnKind::Int64 { .. } => {
                    let (v, r) = alloc_admitted_vec::<i64>(res, num_rows, 0)?;
                    (AdmittedValues::Int64(v), r)
                }
            };
            let nulls = if col.nullable() {
                Some(alloc_admitted_vec::<u8>(res, null_bytes, 0xff)?)
            } else {
                None
            };
            slots.push(AdmittedColumnSlot {
                values,
                values_res,
                nulls,
                written: false,
            });
        }
        Ok(Self {
            num_rows,
            slots,
            _phantom: std::marker::PhantomData,
        })
    }

    /// Populates `UInt64` column `col_idx` in place.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `col_idx` is out of range or not a
    /// `UInt64` column.
    pub(crate) fn write_u64_column(
        &mut self,
        col_idx: usize,
        fill: impl FnOnce(&mut [u64]),
    ) -> DataFusionResult<()> {
        let slot = self.slot_mut(col_idx)?;
        let AdmittedValues::UInt64(vec) = &mut slot.values else {
            return Err(DataFusionError::Plan(format!(
                "column {col_idx} is not UInt64"
            )));
        };
        fill(vec);
        slot.written = true;
        Ok(())
    }

    /// Populates `Int64` column `col_idx` in place.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `col_idx` is out of range or not an
    /// `Int64` column.
    pub(crate) fn write_i64_column(
        &mut self,
        col_idx: usize,
        fill: impl FnOnce(&mut [i64]),
    ) -> DataFusionResult<()> {
        let slot = self.slot_mut(col_idx)?;
        let AdmittedValues::Int64(vec) = &mut slot.values else {
            return Err(DataFusionError::Plan(format!(
                "column {col_idx} is not Int64"
            )));
        };
        fill(vec);
        slot.written = true;
        Ok(())
    }

    /// Updates the packed little-endian validity bitmap (`1` = valid, `0` =
    /// null) for nullable column `col_idx`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `col_idx` is out of range or
    /// non-nullable.
    pub(crate) fn write_null_bitmap(
        &mut self,
        col_idx: usize,
        fill: impl FnOnce(&mut [u8]),
    ) -> DataFusionResult<()> {
        let slot = self.slot_mut(col_idx)?;
        let Some((mask, _)) = &mut slot.nulls else {
            return Err(DataFusionError::Plan(format!(
                "column {col_idx} is not nullable"
            )));
        };
        fill(mask);
        Ok(())
    }

    /// Returns a mutable slot reference for `col_idx`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if `col_idx >= self.slots.len()`.
    fn slot_mut(&mut self, col_idx: usize) -> DataFusionResult<&mut AdmittedColumnSlot> {
        let len = self.slots.len();
        self.slots.get_mut(col_idx).ok_or_else(|| {
            DataFusionError::Plan(format!(
                "column index {col_idx} out of range for {len} columns"
            ))
        })
    }

    /// Verifies every column was populated and materializes the Arrow
    /// [`RecordBatch`] directly from admitted buffers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if any column was left unpopulated or
    /// Arrow batch construction fails.
    fn finish_batch(self, schema: SchemaRef) -> DataFusionResult<RecordBatch> {
        for (idx, slot) in self.slots.iter().enumerate() {
            if !slot.written {
                return Err(DataFusionError::Plan(format!(
                    "copied output column {idx} was not populated"
                )));
            }
        }
        let num_rows = self.num_rows;
        let mut arrays: Vec<ArrayRef> = Vec::with_capacity(self.slots.len());
        for slot in self.slots {
            let nulls = slot.nulls.map(|(buf, res)| {
                let b = wrap_charged_vec(buf, res);
                NullBuffer::new(BooleanBuffer::new(b, 0, num_rows))
            });
            let arr: ArrayRef = match slot.values {
                AdmittedValues::UInt64(v) => {
                    let b = wrap_charged_vec(v, slot.values_res);
                    Arc::new(UInt64Array::new(ScalarBuffer::new(b, 0, num_rows), nulls))
                }
                AdmittedValues::Int64(v) => {
                    let b = wrap_charged_vec(v, slot.values_res);
                    Arc::new(Int64Array::new(ScalarBuffer::new(b, 0, num_rows), nulls))
                }
            };
            arrays.push(arr);
        }
        RecordBatch::try_new(schema, arrays).map_err(DataFusionError::from)
    }
}

/// Fallibly reserves and initializes an exact `Vec<T>`, admitting any allocator
/// capacity slack against `res`, and splits out the exact capacity reservation.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if arithmetic overflows,
/// allocation fails, or `res` refuses capacity admission.
#[cfg(test)]
fn alloc_admitted_vec<T: arrow_buffer::ArrowNativeType + Copy>(
    res: &mut TrackedReservation,
    len: usize,
    init: T,
) -> DataFusionResult<(Vec<T>, TrackedReservation)> {
    let req_bytes = len.checked_mul(size_of::<T>()).ok_or_else(overflow_err)?;
    if req_bytes > res.reserved() {
        return Err(insufficient_err(
            "copied output buffer request exceeds admitted capacity",
        ));
    }
    let mut vec = Vec::new();
    vec.try_reserve_exact(len).map_err(|e| {
        DataFusionError::ResourcesExhausted(format!("copied output alloc failed: {e}"))
    })?;
    let cap_bytes = vec
        .capacity()
        .checked_mul(size_of::<T>())
        .ok_or_else(overflow_err)?;
    if cap_bytes > res.reserved() {
        res.try_grow(cap_bytes - res.reserved())?;
    }
    vec.resize(len, init);
    let buf_res = res.split(cap_bytes);
    Ok((vec, buf_res))
}

/// Transfers a `Vec<T>` zero-copy into an Arrow [`Buffer`] bound to `res`.
#[cfg(test)]
fn wrap_charged_vec<T: arrow_buffer::ArrowNativeType>(
    vec: Vec<T>,
    reservation: TrackedReservation,
) -> Buffer {
    let len_bytes = vec.len() * size_of::<T>();
    let sliced = Buffer::from_vec(vec).slice_with_length(0, len_bytes);
    let owner = ChargedOutputBuffer {
        buffer: sliced,
        _reservation: reservation,
    };
    Buffer::from(bytes::Bytes::from_owner(owner))
}

impl OwnedOutput {
    /// Borrows the valid result slice `&words[..used_words]`.
    #[inline]
    #[must_use]
    pub(crate) fn words(&self) -> &[u64] {
        &self.words[..self.used_words]
    }

    /// Returns the currently reserved bytes on the backing [`TrackedReservation`].
    #[inline]
    #[must_use]
    pub(crate) const fn reserved_bytes(&self) -> usize {
        self.reservation.reserved()
    }

    /// Transfers [`Self::words`] zero-copy into an Arrow [`Buffer`] exposing
    /// only `used_words * 8` bytes while keeping the unshrunk
    /// [`TrackedReservation`] attached to the backing allocation until its last
    /// consumer drops.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn into_arrow_buffer(mut self) -> Buffer {
        let used_bytes = self.used_words * 8;
        self.depot = None;
        let words = core::mem::take(&mut self.words);
        let sliced = Buffer::from_vec(words).slice_with_length(0, used_bytes);
        let empty = self.reservation.new_empty();
        let owner = ChargedOutputBuffer {
            buffer: sliced,
            _reservation: core::mem::replace(&mut self.reservation, empty),
        };
        Buffer::from(bytes::Bytes::from_owner(owner))
    }

    /// Computes checked byte demand from `layout` and `num_rows`, admits it
    /// before constructing any column storage, populates columns through an
    /// opaque [`AdmittedBatchBuilder`], constructs Arrow columns internally from
    /// [`ChargedOutputBuffer`]-backed allocations, drops the working region, and
    /// returns [`RetainedBatches`].
    #[cfg(test)]
    pub(crate) fn into_retained_batches(
        self,
        pool: Option<&Arc<dyn MemoryPool>>,
        layout: &PreparedOutputLayout,
        num_rows: usize,
        fill: impl FnOnce(&[u64], &mut AdmittedBatchBuilder<'_>) -> DataFusionResult<()>,
    ) -> DataFusionResult<RetainedBatches> {
        let admit_bytes = layout.checked_batch_bytes(num_rows)?;
        if num_rows == 0 {
            let schema = Arc::clone(layout.schema());
            drop(self);
            return Ok(RetainedBatches::empty(schema));
        }
        let mut out_res = match pool {
            Some(p) => TrackedReservation::new("owner_retained_output", p),
            None => self.reservation.new_empty(),
        };
        out_res.try_grow_to(admit_bytes)?;
        let mut builder = AdmittedBatchBuilder::try_open(&mut out_res, layout, num_rows)?;
        fill(self.words(), &mut builder)?;
        let batch = builder.finish_batch(Arc::clone(layout.schema()))?;
        drop(out_res);
        drop(self);
        Ok(RetainedBatches::from_parts(vec![batch], Vec::new()))
    }
}

/// Returns a [`DataFusionError::ResourcesExhausted`] overflow error.
#[inline]
fn overflow_err() -> DataFusionError {
    DataFusionError::ResourcesExhausted("owner region byte arithmetic overflow".to_owned())
}

/// Returns a [`DataFusionError::ResourcesExhausted`] insufficient-grant error.
#[inline]
fn insufficient_err(msg: &str) -> DataFusionError {
    DataFusionError::ResourcesExhausted(msg.to_owned())
}

#[cfg(test)]
#[path = "region_tests.rs"]
mod tests;

#[cfg(test)]
mod execution_sizing_tests {
    use std::sync::Arc;

    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use tokio_util::sync::CancellationToken;

    use super::super::distinct::InMemoryPartitionInput;
    use super::super::owner::{fold_one_round_with_recovery_reusing, owned_result_records};
    use super::*;
    use crate::oracle::engine::{FoldDesc, RecordDesc, SlotKind};

    fn test_topk_plan(groups: usize) -> OwnerPlan {
        let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
        OwnerPlan {
            fold: FoldDesc::ordinary(desc),
            group_key: GroupKeyKind::SignedInt,
            groups,
            rows: None,
            pbits: 3,
            result: ResultForm::CountTopK {
                k: 16,
                count_slot: 0,
            },
            dense: None,
            owners: 1,
            table_cap_override: None,
            key_cmp: None,
        }
    }

    #[test]
    fn execution_bytes_funds_both_output_and_largest_partition_table() {
        let desc = RecordDesc::try_new(3, 3, &[SlotKind::Count, SlotKind::MinCode], Some(0), true)
            .expect("desc");
        let rec_bytes = desc.bytes();
        let plan = OwnerPlan {
            fold: FoldDesc::ordinary(desc),
            group_key: GroupKeyKind::Bytes,
            groups: 10_000,
            rows: None,
            pbits: 6,
            result: ResultForm::Runs,
            dense: None,
            owners: 1,
            table_cap_override: None,
            key_cmp: Some(KeyTieCmp::uniform(KeyWordOrder::Fingerprint128, Some(2))),
        };
        let held = 10_000 * rec_bytes;
        let exec_bytes = plan.execution_bytes(held, held).expect("exec bytes");
        let layout = RegionLayout::try_new(exec_bytes, &plan).expect("layout");
        assert!(layout.result_bytes() >= RUN_OFF + held);
        assert!(layout.table_bytes() >= TABLE_HDR_BYTES + 4 * held);

        let topk_plan = OwnerPlan {
            result: ResultForm::CountTopK {
                k: 1010,
                count_slot: 0,
            },
            ..plan
        };
        let topk_bytes = topk_plan
            .execution_bytes(held, 2_000 * rec_bytes)
            .expect("topk bytes");
        let topk_layout = RegionLayout::try_new(topk_bytes, &topk_plan).expect("topk layout");
        assert!(topk_layout.result_bytes() >= OWNER_HDR_BYTES + 1010 * rec_bytes);
        assert!(topk_layout.table_bytes() >= TABLE_HDR_BYTES + 4 * 2_000 * rec_bytes);
    }

    #[test]
    fn execution_bytes_adds_skew_allowance_for_multi_owner_runs() {
        let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
        let held = 10_000 * desc.bytes();
        let max_part = 500 * desc.bytes();
        let single = OwnerPlan {
            fold: FoldDesc::ordinary(desc),
            group_key: GroupKeyKind::SignedInt,
            groups: 64,
            rows: None,
            pbits: 6,
            result: ResultForm::Runs,
            dense: None,
            owners: 1,
            table_cap_override: None,
            key_cmp: None,
        };
        let multi = OwnerPlan {
            owners: 4,
            ..single.clone()
        };
        let s_bytes = single.execution_bytes(held, max_part).expect("single");
        let m_bytes = multi.execution_bytes(held, max_part).expect("multi");
        assert!(m_bytes > s_bytes);
        let _ = Arc::new(0_u8);
    }

    #[test]
    fn reopen_reusing_and_compact_output_preserve_bounds_and_state() {
        use datafusion::execution::memory_pool::GreedyMemoryPool;

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
        let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count], Some(0), false).expect("desc");
        let plan = OwnerPlan {
            fold: FoldDesc::ordinary(desc),
            group_key: GroupKeyKind::SignedInt,
            groups: 64,
            rows: None,
            pbits: 6,
            result: ResultForm::CountTopK {
                k: 8,
                count_slot: 0,
            },
            dense: None,
            owners: 1,
            table_cap_override: None,
            key_cmp: None,
        };
        let mut region =
            OwnerRegion::try_open(TrackedReservation::new("reuse", &pool), 256 << 10, &plan)
                .expect("open");
        let reserved_before = region.reservation.reserved();
        {
            let slices = region.split();
            slices.result[0] = 42;
            slices.result[OWNER_HDR_BYTES / 8] = 999;
            slices.table[0] = 12345;
        }
        let compact = region
            .clone_compact_output_and_keep(
                OWNER_HDR_BYTES / 8 + 2,
                TrackedReservation::new("compact", &pool),
            )
            .expect("compact");
        assert_eq!(compact.words()[OWNER_HDR_BYTES / 8], 999);
        assert!(compact.reserved_bytes() < reserved_before);
        let mut reopened = region.try_reopen_reusing(128 << 10, &plan).expect("reopen");
        assert_eq!(reopened.reservation.reserved(), reserved_before);
        assert_eq!(reopened.split().result[0], 0);
        drop((compact, reopened));
        assert_eq!(pool.reserved(), 0);
    }

    /// A reopened region keeps its initialized words and marks exactly the 1,024
    /// written table words dirty; folding a 40-key and then a 20,000-key partition
    /// through it returns only each partition's keys with exact counts (no stale
    /// keys), grows its capacity and charge, and releases the pool.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or an assertion does not hold.
    #[test]
    fn reused_region_clears_exact_dirty_prefix_and_grows_without_stale_keys() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
        let plan = test_topk_plan(64);
        let mut reg =
            OwnerRegion::try_open(TrackedReservation::new("dirty", &pool), 32 << 10, &plan)
                .expect("open");
        let init_words = {
            reg.split_active_round1(1024)
                .table
                .fill(0xDEAD_BEEF_CAFE_0001);
            reg.initialized_words()
        };
        let reopened = reg.try_reopen_reusing(32 << 10, &plan).expect("reopen");
        assert_eq!(reopened.initialized_words(), init_words);
        assert_eq!(reopened.table_dirty_words, 1024);
        let cap_before = reopened.words.capacity() * 8;

        let mut input = InMemoryPartitionInput::new(2);
        input.push_block(0, (1..=40_u64).flat_map(|k| [k, 1]).collect());
        input.push_block(1, (1_000..=20_999_u64).flat_map(|k| [k, 2]).collect());
        let mut reusable = Some(reopened);
        let mut run = |p: u32, p_plan: &OwnerPlan, expected_cnt: u64, lo: u64, hi: u64| {
            let mut out = Vec::new();
            fold_one_round_with_recovery_reusing(
                "dirty_reuse",
                p_plan,
                &input,
                &[p],
                (&pool, &CancellationToken::new()),
                &mut reusable,
                |words| {
                    out.extend_from_slice(owned_result_records(words, p_plan.result, 2).0);
                    Ok(())
                },
            )
            .expect("fold reuse");
            assert!(
                out.as_chunks::<2>()
                    .0
                    .iter()
                    .all(|r| r[1] == expected_cnt && (lo..=hi).contains(&r[0]))
            );
            out.len()
        };
        assert_eq!(run(0, &plan, 1, 1, 40), 32);
        assert_eq!(run(1, &test_topk_plan(20_000), 2, 1_000, 20_999), 32);
        let grown = reusable.as_ref().expect("reused");
        assert!(grown.words.capacity() * 8 > cap_before && grown.reserved_bytes() > 32 << 10);
        let c = grown.init_counts();
        assert!(c.dirty_clears > 0 && c.reopen_grows > 0, "{c:?}");
        drop(reusable);
        assert_eq!(pool.reserved(), 0);
    }

    /// Reopening when only one allocation is too small replaces just that
    /// one, keeps the fitting allocation, and admits the combined actual
    /// capacity with one pool call.
    #[test]
    fn reopen_replaces_only_the_allocation_that_must_grow() {
        use crate::resources::memory::reservation_counters::count_reservation_work;

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
        let plan = test_topk_plan(64);
        let mut wide = test_topk_plan(4096);
        wide.result = ResultForm::CountTopK {
            k: 2048,
            count_slot: 0,
        };
        let exact = |r: &OwnerRegion| (r.result.capacity() + r.words.capacity()) * 8;
        let region = OwnerRegion::try_open(TrackedReservation::new("one", &pool), 256 << 10, &plan)
            .expect("open");
        let result_ptr = region.result.as_ptr();
        let (region, work) =
            count_reservation_work(|| region.try_reopen_reusing(1 << 20, &plan).expect("body"));
        assert_eq!(region.result.as_ptr(), result_ptr, "fitting result kept");
        assert!(region.words.capacity() >= region.layout.body_words());
        assert_eq!(region.reserved_bytes(), exact(&region));
        assert_eq!(work.pool_growth_calls, 1);

        let body_ptr = region.words.as_ptr();
        let (region, work) =
            count_reservation_work(|| region.try_reopen_reusing(1 << 20, &wide).expect("result"));
        assert_eq!(region.words.as_ptr(), body_ptr, "fitting body kept");
        assert!(region.result.capacity() >= region.layout.result_words);
        assert_eq!(region.reserved_bytes(), exact(&region));
        assert_eq!(work.pool_growth_calls, 1);
        assert_eq!(region.init_counts().reopen_grows, 2);
        drop(region);
        assert_eq!(pool.reserved(), 0);
    }

    /// Same-shape governed opens borrow parked storage after one warm-up
    /// round: no fresh depot allocation, no heap allocation across checkout
    /// and either paired return, every exposed word zero despite the previous
    /// borrower's writes, and storage parked only after the final borrower
    /// (region or transferred output) releases it.
    #[test]
    fn governed_regions_reach_zero_fresh_allocations_after_warm_up() {
        use crate::oracle::fused::test_support::count_thread_allocations;

        let (depot, pool) = RegionDepot::for_pool(Arc::new(GreedyMemoryPool::new(64 << 20)));
        let mut plan = test_topk_plan(64);
        plan.result = ResultForm::Runs;
        for round in 0..4 {
            let res = TrackedReservation::new("warm", &pool);
            let ((), allocs) = count_thread_allocations(|| {
                let mut region =
                    OwnerRegion::try_open_governed(res, 256 << 10, &plan, Some(Arc::clone(&depot)))
                        .expect("open");
                let slices = region.split();
                assert!(slices.result.iter().chain(&*slices.table).all(|&w| w == 0));
                slices.result.fill(u64::MAX);
                slices.table.fill(u64::MAX);
                if round % 2 == 0 {
                    drop(region);
                } else {
                    let out = region.into_output(1).expect("output");
                    assert_eq!(depot.entries(), 0, "storage stays with the output");
                    drop(out);
                }
            });
            assert!(
                round == 0 || allocs == 0,
                "round {round}: {allocs} allocations"
            );
            assert_eq!(depot.entries(), 2, "round {round}");
            assert_eq!(pool.reserved(), depot.parked_bytes());
        }
        assert_eq!((depot.allocs(), depot.takes()), (2, 6));
        depot.trim();
        assert_eq!(pool.reserved(), 0);
    }
}
