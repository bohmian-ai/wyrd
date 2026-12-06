//! Cross-segment L1 dictionary pre-aggregation and compressed-dictionary
//! reconciliation for string-keyed ingest workers.

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::Result as DataFusionResult;

use super::super::agg_state::{AggKind, PreResolvedDictAgg, TypedScatterCol};
use super::super::german_str::{
    BorrowedDict, GermanStr, HashedGermanStr, StrArena, StrOutputDecoder, StrStore, hash_opt_bytes,
    varbinview_bytes_at,
};
use super::super::key_layout::GroupKey;
use super::super::partitions::{NUM_PARTITIONS, PartitionScatter};
use super::super::vector::{
    DecodedSegment, DictCodes, VortexColumn, WorkerScratch, visit_dict_codes,
};
use super::worker::WorkerKeyState;

/// Maximum dictionary length eligible for L1 cross-segment code-count pre-aggregation.
const MAX_PREAGG_DICT_LEN: usize = 262_144;

/// Target dictionary set for cross-segment L1 same-dict pre-aggregation.
///
/// While consecutive segments share the exact same `(key_values, agg_values...)`
/// dictionaries (by [`vortex::array::ArrayRef::ptr_eq`]), `dict_counts` and
/// `active_codes` accumulate across segments and flush into
/// `WorkerKeyState<HashedGermanStr>` **once per dictionary** instead of once
/// per segment.
struct PendingDictTarget {
    /// Group-key dictionary values array.
    key_values: vortex::array::ArrayRef,
    /// Per-aggregate dictionary values (`Some(values)` for Dict-backed aggs,
    /// `None` for `CountStar` / `CountDistinct`).
    agg_values: Vec<Option<vortex::array::ArrayRef>>,
    /// Whether all aggregates are `CountStar`.
    is_count_star_only: bool,
    /// Cumulative null-code row count across consecutive segments of this dict.
    null_count: u64,
}

impl PendingDictTarget {
    /// Returns `true` when `seg`'s key and aggregate dictionary values are
    /// pointer-identical to this pending target.
    fn matches(
        &self,
        key_values: &vortex::array::ArrayRef,
        is_count_star_only: bool,
        aggs: &[AggKind],
        seg: &DecodedSegment,
    ) -> bool {
        if self.is_count_star_only != is_count_star_only
            || !vortex::array::ArrayRef::ptr_eq(&self.key_values, key_values)
        {
            return false;
        }
        if is_count_star_only {
            return true;
        }
        for (agg, expected) in aggs.iter().zip(self.agg_values.iter()) {
            let Some(proj_col) = agg.proj_col() else {
                continue;
            };
            let Some(exp_vals) = expected else {
                return false;
            };
            let VortexColumn::Dict { values, .. } = &seg.columns[proj_col] else {
                return false;
            };
            if !vortex::array::ArrayRef::ptr_eq(exp_vals, values) {
                return false;
            }
        }
        true
    }

    /// Captures the dictionary value handles for a new pending target.
    fn from_segment(
        key_values: &vortex::array::ArrayRef,
        is_count_star_only: bool,
        aggs: &[AggKind],
        seg: &DecodedSegment,
    ) -> Self {
        let agg_values = if is_count_star_only {
            Vec::new()
        } else {
            aggs.iter()
                .map(|agg| {
                    agg.proj_col().and_then(|proj_col| {
                        if let VortexColumn::Dict { values, .. } = &seg.columns[proj_col] {
                            Some(values.clone())
                        } else {
                            None
                        }
                    })
                })
                .collect()
        };
        Self {
            key_values: key_values.clone(),
            agg_values,
            is_count_star_only,
            null_count: 0,
        }
    }
}

/// String-worker-owned cross-segment L1 dictionary pre-aggregation state.
///
/// Only `WorkerState::GermanStr` owns a [`PendingDictPreAgg`], making it
/// structurally impossible for a non-string worker to hold pending dictionary
/// runs.
#[derive(Default)]
pub(crate) struct PendingDictPreAgg {
    /// Active cross-segment dictionary target, flushed on dict switch or end-of-worker.
    target: Option<PendingDictTarget>,
    /// Per-dictionary-code accumulated row counts.
    dict_counts: Vec<u64>,
    /// Active dictionary codes touched in the current pending dictionary run.
    active_codes: Vec<u32>,
    /// Reusable resolved same-dict runs `(key, active_idx_opt, count)` for flushing.
    resolved_runs: Vec<(HashedGermanStr, Option<usize>, u64)>,
    /// Reusable pre-resolved per-aggregate dictionary values for co-pre-agg.
    pre_resolved_aggs: Vec<PreResolvedDictAgg>,
}

impl PendingDictPreAgg {
    /// Estimates heap bytes currently retained by this pre-aggregation state.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let pre_resolved_bytes: usize = self
            .pre_resolved_aggs
            .capacity()
            .saturating_mul(size_of::<PreResolvedDictAgg>())
            .saturating_add(
                self.pre_resolved_aggs
                    .iter()
                    .map(PreResolvedDictAgg::allocated_bytes)
                    .sum::<usize>(),
            );
        (self.dict_counts.capacity() * size_of::<u64>())
            .saturating_add(self.active_codes.capacity() * size_of::<u32>())
            .saturating_add(
                self.resolved_runs.capacity() * size_of::<(HashedGermanStr, Option<usize>, u64)>(),
            )
            .saturating_add(pre_resolved_bytes)
    }

    /// Attempts to absorb `seg` into cross-segment L1 dictionary code-count
    /// pre-aggregation for `key_proj_col`.
    ///
    /// Returns `Ok(true)` if the segment was fully absorbed, or `Ok(false)` if
    /// the caller should fall back to row-wise ingestion (after flushing any
    /// prior pending dictionary).
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if flushing a previous
    /// dictionary or unpacking FastLanes dictionary codes fails.
    pub(crate) fn try_ingest_segment(
        &mut self,
        state: &mut WorkerKeyState<HashedGermanStr>,
        key_proj_col: usize,
        seg: &DecodedSegment,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<bool> {
        if !state.has_no_distinct_streams() {
            return Ok(false);
        }
        let VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } = &seg.columns[key_proj_col]
        else {
            return Ok(false);
        };
        let is_count_star_only = aggs.iter().all(|a| matches!(a, AggKind::CountStar));
        let all_same_dict =
            !is_count_star_only && aggs_share_same_dict(aggs, seg, codes, *offset, codes_validity);
        if !(is_count_star_only || all_same_dict) {
            return Ok(false);
        }
        let dict_len = values.len();
        if dict_len > MAX_PREAGG_DICT_LEN {
            return Ok(false);
        }

        let same_target = self
            .target
            .as_ref()
            .is_some_and(|t| t.matches(values, is_count_star_only, aggs, seg));
        if !same_target {
            self.flush_into(state, aggs, scratch)?;
            self.target = Some(PendingDictTarget::from_segment(
                values,
                is_count_star_only,
                aggs,
                seg,
            ));
        }
        if self.dict_counts.len() < dict_len {
            self.dict_counts.resize(dict_len, 0);
        }
        let off = *offset;
        let mut seg_nulls = 0u64;
        if codes_validity.all_true() {
            visit_dict_codes(codes, off, seg.len, scratch.ctx, |_, code| {
                if self.dict_counts[code] == 0 {
                    self.active_codes
                        .push(u32::try_from(code).expect("dict code fits in u32"));
                }
                self.dict_counts[code] += 1;
            })?;
        } else {
            visit_dict_codes(codes, off, seg.len, scratch.ctx, |r, code| {
                if codes_validity.value(off + r) {
                    if self.dict_counts[code] == 0 {
                        self.active_codes
                            .push(u32::try_from(code).expect("dict code fits in u32"));
                    }
                    self.dict_counts[code] += 1;
                } else {
                    seg_nulls += 1;
                }
            })?;
        }
        if let Some(t) = self.target.as_mut() {
            t.null_count = t.null_count.saturating_add(seg_nulls);
        }
        Ok(true)
    }

    /// Flushes any accumulated cross-segment dictionary code counts into `state`,
    /// resolving each active dictionary code and aggregate value **once per
    /// dictionary** instead of once per segment.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if dictionary decoding
    /// or memory reservation fails.
    pub(crate) fn flush_into(
        &mut self,
        state: &mut WorkerKeyState<HashedGermanStr>,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let Some(target) = self.target.take() else {
            return Ok(());
        };
        if self.active_codes.is_empty() && target.null_count == 0 {
            return Ok(());
        }
        let dict_len = target.key_values.len();
        let is_dense = self.active_codes.len().saturating_mul(4) >= dict_len;
        let (dict_slot, dict, validity) = scratch.resolve_str_dict_direct(&target.key_values)?;
        let hasher = scratch.hasher;
        let null_hash = hash_opt_bytes(hasher, None);
        let all_valid = validity.all_true();

        self.resolved_runs.clear();
        self.resolved_runs.reserve(self.active_codes.len() + 1);

        if is_dense {
            self.active_codes.clear();
            match &dict {
                BorrowedDict::Decoded(vbv) => {
                    for c in 0..dict_len {
                        let cnt = self.dict_counts[c];
                        if cnt == 0 {
                            continue;
                        }
                        self.dict_counts[c] = 0;
                        let c32 = u32::try_from(c).expect("dict code fits in u32");
                        let aidx = self.active_codes.len();
                        self.active_codes.push(c32);
                        let (gs, h) = if all_valid || validity.value(c) {
                            let bytes = varbinview_bytes_at(vbv, c);
                            (
                                GermanStr::from_dict_entry(bytes, dict_slot, c32),
                                hash_opt_bytes(hasher, Some(bytes)),
                            )
                        } else {
                            (GermanStr::NULL, null_hash)
                        };
                        self.resolved_runs
                            .push((HashedGermanStr::new(gs, h), Some(aidx), cnt));
                    }
                }
                BorrowedDict::Compressed(comp) => {
                    for c in 0..dict_len {
                        let cnt = self.dict_counts[c];
                        if cnt == 0 {
                            continue;
                        }
                        self.dict_counts[c] = 0;
                        let c32 = u32::try_from(c).expect("dict code fits in u32");
                        let aidx = self.active_codes.len();
                        self.active_codes.push(c32);
                        let (gs, h) = if all_valid || validity.value(c) {
                            let tok = comp.token_bytes_at(c);
                            (
                                GermanStr::from_compressed_dict_entry(tok, dict_slot, c32),
                                hash_opt_bytes(hasher, Some(tok)),
                            )
                        } else {
                            (GermanStr::NULL, null_hash)
                        };
                        self.resolved_runs
                            .push((HashedGermanStr::new(gs, h), Some(aidx), cnt));
                    }
                }
            }
        } else {
            match &dict {
                BorrowedDict::Decoded(vbv) => {
                    for (aidx, &c32) in self.active_codes.iter().enumerate() {
                        let c = c32 as usize;
                        let cnt = self.dict_counts[c];
                        self.dict_counts[c] = 0;
                        let (gs, h) = if all_valid || validity.value(c) {
                            let bytes = varbinview_bytes_at(vbv, c);
                            (
                                GermanStr::from_dict_entry(bytes, dict_slot, c32),
                                hash_opt_bytes(hasher, Some(bytes)),
                            )
                        } else {
                            (GermanStr::NULL, null_hash)
                        };
                        self.resolved_runs
                            .push((HashedGermanStr::new(gs, h), Some(aidx), cnt));
                    }
                }
                BorrowedDict::Compressed(comp) => {
                    for (aidx, &c32) in self.active_codes.iter().enumerate() {
                        let c = c32 as usize;
                        let cnt = self.dict_counts[c];
                        self.dict_counts[c] = 0;
                        let (gs, h) = if all_valid || validity.value(c) {
                            let tok = comp.token_bytes_at(c);
                            (
                                GermanStr::from_compressed_dict_entry(tok, dict_slot, c32),
                                hash_opt_bytes(hasher, Some(tok)),
                            )
                        } else {
                            (GermanStr::NULL, null_hash)
                        };
                        self.resolved_runs
                            .push((HashedGermanStr::new(gs, h), Some(aidx), cnt));
                    }
                }
            }
        }
        if target.null_count > 0 {
            self.resolved_runs.push((
                HashedGermanStr::new(GermanStr::NULL, null_hash),
                None,
                target.null_count,
            ));
        }
        if target.is_count_star_only {
            for &(hk, _, cnt) in &self.resolved_runs {
                state.ingest_count_run(hk, hk.hash, cnt, aggs, scratch.local_dicts, scratch.arena);
            }
        } else {
            if self.pre_resolved_aggs.len() != aggs.len() {
                self.pre_resolved_aggs =
                    aggs.iter().map(PreResolvedDictAgg::new_for_kind).collect();
            }
            for ((pre, kind), vals_opt) in self
                .pre_resolved_aggs
                .iter_mut()
                .zip(aggs.iter())
                .zip(target.agg_values.iter())
            {
                pre.refill_for_values(kind, vals_opt.as_ref(), &self.active_codes, scratch)?;
            }
            for &(hk, aidx_opt, cnt) in &self.resolved_runs {
                state.ingest_pre_resolved_dict_run(
                    (hk, hk.hash),
                    (aidx_opt, cnt),
                    aggs,
                    &self.pre_resolved_aggs,
                    scratch.local_dicts,
                    scratch.arena,
                );
            }
        }
        self.active_codes.clear();
        Ok(())
    }
}

/// Returns `true` when every non-`CountStar` aggregate in `aggs` reads from a
/// [`VortexColumn::Dict`] sharing the exact same `codes` buffer, `offset`, and
/// `codes_validity` as the group key's dictionary column.
fn aggs_share_same_dict(
    aggs: &[AggKind],
    seg: &DecodedSegment,
    key_codes: &DictCodes,
    key_offset: usize,
    key_validity: &vortex::mask::Mask,
) -> bool {
    for agg in aggs {
        let proj_col = match agg {
            AggKind::CountStar => continue,
            AggKind::CountDistinct { .. } => return false,
            AggKind::Count { proj_col, .. }
            | AggKind::Sum { proj_col, .. }
            | AggKind::Avg { proj_col, .. }
            | AggKind::Min { proj_col, .. }
            | AggKind::Max { proj_col, .. }
            | AggKind::MinBytes { proj_col, .. }
            | AggKind::MaxBytes { proj_col, .. } => *proj_col,
        };
        let VortexColumn::Dict {
            codes,
            codes_validity,
            offset,
            ..
        } = &seg.columns[proj_col]
        else {
            return false;
        };
        if !codes.same_source(key_codes) || *offset != key_offset || codes_validity != key_validity
        {
            return false;
        }
    }
    true
}

/// Borrowed reconciliation lifetime context for decoding mixed compressed
/// `OnPair` [`GermanStr`] entries back into canonical UTF-8 in a worker's arena.
pub(crate) struct RedecodeCtx<'a, 'b> {
    /// Frozen shared dictionary store and arenas.
    pub(crate) store: &'b StrStore<'a>,
    /// Reusable `OnPair` single-entry output decoder.
    pub(crate) decoder: &'b mut StrOutputDecoder<'a>,
    /// Destination worker string arena receiving decoded UTF-8 bytes.
    pub(crate) arena: &'b mut StrArena,
    /// Arena identifier tagged onto decoded [`GermanStr`] values.
    pub(crate) arena_id: u16,
    /// Shared byte hasher for recomputing canonical UTF-8 hashes.
    pub(crate) hasher: &'b LocalByteHasher,
}

impl RedecodeCtx<'_, '_> {
    /// Re-decodes compressed `OnPair` keys inside one [`PartitionScatter`] block
    /// belonging to partition `p`, appending any moved rows into `moved_scattered`
    /// and adding their heap bytes to `moved_scattered_bytes`.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if `OnPair` decompression fails.
    pub(crate) fn redecode_scatter_block<K: GroupKey>(
        &mut self,
        p: usize,
        sp: &mut PartitionScatter<K>,
        moved_scattered: &mut [Vec<PartitionScatter<K>>; NUM_PARTITIONS],
        moved_scattered_bytes: &mut usize,
    ) -> DataFusionResult<()> {
        if sp.keys.is_empty() {
            return Ok(());
        }
        let mut by_part: [PartitionScatter<K>; NUM_PARTITIONS] =
            std::array::from_fn(|_| PartitionScatter {
                keys: Vec::new(),
                run_lens: Vec::new(),
                cols: sp
                    .cols
                    .iter()
                    .map(TypedScatterCol::new_empty_like)
                    .collect(),
            });
        let mut any_moved = false;
        let mut kept_keys = Vec::new();
        let mut kept_run_lens = Vec::new();
        let mut kept_cols: Vec<TypedScatterCol> = Vec::new();
        let has_rle = !sp.run_lens.is_empty();
        for i in 0..sp.keys.len() {
            let k = sp.keys[i];
            let (new_k, new_h, changed) = k.redecode_compressed(
                self.store,
                self.decoder,
                self.arena,
                self.arena_id,
                self.hasher,
            )?;
            let dst_p = if changed {
                usize::try_from(new_h & ((NUM_PARTITIONS - 1) as u64))
                    .expect("partition index fits in usize")
            } else {
                p
            };
            if dst_p != p {
                if !any_moved {
                    kept_keys.extend_from_slice(&sp.keys[..i]);
                    if has_rle {
                        kept_run_lens.extend_from_slice(&sp.run_lens[..i]);
                    }
                    kept_cols = sp
                        .cols
                        .iter()
                        .map(TypedScatterCol::new_empty_like)
                        .collect();
                    for r in 0..i {
                        for (ci, col) in kept_cols.iter_mut().enumerate() {
                            col.push_row_from(&sp.cols[ci], r);
                        }
                    }
                    any_moved = true;
                }
                by_part[dst_p].keys.push(new_k);
                if has_rle {
                    by_part[dst_p].run_lens.push(sp.run_lens[i]);
                }
                for (ci, col) in by_part[dst_p].cols.iter_mut().enumerate() {
                    col.push_row_from(&sp.cols[ci], i);
                }
            } else if any_moved {
                kept_keys.push(new_k);
                if has_rle {
                    kept_run_lens.push(sp.run_lens[i]);
                }
                for (ci, col) in kept_cols.iter_mut().enumerate() {
                    col.push_row_from(&sp.cols[ci], i);
                }
            } else if changed {
                sp.keys[i] = new_k;
            }
        }
        if any_moved {
            sp.keys = kept_keys;
            sp.run_lens = kept_run_lens;
            sp.cols = kept_cols;
            for (dst_p, msp) in by_part.into_iter().enumerate() {
                if !msp.keys.is_empty() {
                    *moved_scattered_bytes =
                        moved_scattered_bytes.saturating_add(msp.allocated_bytes());
                    moved_scattered[dst_p].push(msp);
                }
            }
        }
        Ok(())
    }
}
