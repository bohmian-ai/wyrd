//! Cross-segment L1 dictionary pre-aggregation and compressed-dictionary
//! reconciliation for string-keyed ingest workers.

use std::cmp::Ordering;
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::Result as DataFusionResult;
use vortex::dtype::PType;
use vortex_onpair::OnPair;

use super::super::agg_state::{AccSlot, AggKind, PreResolvedDictAgg, TypedScatterCol};
use super::super::dict_eval::{COMPACT_NULL_ID, CompactedDict};
use super::super::german_str::{
    BorrowedDict, CompressedOnPairDict, GermanStr, HashedGermanStr, INLINE_STR_MAX, StrArena,
    StrOutputDecoder, StrStore, hash_opt_bytes,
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
    /// Optional compacted deduplication `(remap, unique_values)` for low-cardinality
    /// GROUP BY key expressions (`unique_len * 2 <= raw_dict_len`).
    key_compacted: Option<CompactedDict>,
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
        key_compacted: Option<&CompactedDict>,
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
            key_compacted: key_compacted.cloned(),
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
    /// Per-dictionary-code (or per-compacted-id for `CountStar`) accumulated row counts.
    dict_counts: Vec<u64>,
    /// Active dictionary codes (or compacted IDs for `CountStar`) touched in the current run.
    active_codes: Vec<u32>,
    /// Reusable resolved same-dict runs `(key, active_idx_opt, count)` for flushing.
    resolved_runs: Vec<(HashedGermanStr, Option<usize>, u64)>,
    /// Reusable pre-resolved per-aggregate dictionary values for co-pre-agg.
    pre_resolved_aggs: Vec<PreResolvedDictAgg>,
    /// Reusable dense map `compacted_id -> slot` (`u32::MAX` = unseen) for compacted folding.
    cid_to_slot: Vec<u32>,
    /// Reusable list of active compacted IDs in slot order for compacted folding.
    active_cids: Vec<u32>,
    /// Reusable `(raw_code, count, compacted_slot_or_null)` tuples for compacted folding.
    raw_entries: Vec<(u32, u64, u32)>,
    /// Reusable per-compacted-group folded [`AccSlot`] matrix (`active_cids.len() * aggs.len()`).
    compacted_accs: Vec<AccSlot>,
    /// Reusable per-compacted-group winning raw dictionary code for lazy `OnPair` `MIN`/`MAX`.
    best_codes: Vec<u32>,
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
            .saturating_add(self.cid_to_slot.capacity() * size_of::<u32>())
            .saturating_add(self.active_cids.capacity() * size_of::<u32>())
            .saturating_add(self.raw_entries.capacity() * size_of::<(u32, u64, u32)>())
            .saturating_add(self.compacted_accs.capacity() * size_of::<AccSlot>())
            .saturating_add(self.best_codes.capacity() * size_of::<u32>())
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
        let VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted,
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
        let dict_len = compacted.as_ref().map_or(values.len(), |c| c.remap.len());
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
                compacted.as_ref(),
                is_count_star_only,
                aggs,
                seg,
            ));
        }
        let off = *offset;
        let mut seg_nulls = 0u64;
        if is_count_star_only && let Some(comp) = compacted {
            let unique_len = comp.unique_values.len();
            if self.dict_counts.len() < unique_len {
                self.dict_counts.resize(unique_len, 0);
            }
            let remap = comp.remap.as_slice();
            if codes_validity.all_true() {
                visit_dict_codes(codes, off, seg.len, scratch.ctx, |_, code| {
                    let cid = remap[code];
                    if cid == COMPACT_NULL_ID {
                        seg_nulls += 1;
                    } else {
                        let cu = cid as usize;
                        if self.dict_counts[cu] == 0 {
                            self.active_codes.push(cid);
                        }
                        self.dict_counts[cu] += 1;
                    }
                })?;
            } else {
                visit_dict_codes(codes, off, seg.len, scratch.ctx, |r, code| {
                    if codes_validity.value(off + r) {
                        let cid = remap[code];
                        if cid == COMPACT_NULL_ID {
                            seg_nulls += 1;
                        } else {
                            let cu = cid as usize;
                            if self.dict_counts[cu] == 0 {
                                self.active_codes.push(cid);
                            }
                            self.dict_counts[cu] += 1;
                        }
                    } else {
                        seg_nulls += 1;
                    }
                })?;
            }
        } else {
            if self.dict_counts.len() < dict_len {
                self.dict_counts.resize(dict_len, 0);
            }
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
    /// When the GROUP BY key dictionary carries a [`CompactedDict`], folds
    /// co-located aggregates (and lazy prefix-first `OnPair` `MIN`/`MAX`) by
    /// `compacted_id` before hashing or probing L2.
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
        if !target.is_count_star_only
            && let Some(compacted) = target.key_compacted.as_ref()
        {
            return self.flush_compacted_into(state, &target, compacted, aggs, scratch);
        }
        let key_vals_ref = match &target.key_compacted {
            Some(comp) if target.is_count_star_only => &comp.unique_values,
            _ => &target.key_values,
        };
        let dict_len = key_vals_ref.len();
        let is_dense = self.active_codes.len().saturating_mul(4) >= dict_len;
        let (dict_slot, dict, validity) = scratch.resolve_str_dict_direct(key_vals_ref)?;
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
                            let bytes = vbv.bytes_at(c);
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
                            let bytes = vbv.bytes_at(c);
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

    /// Folds raw dictionary code counts and co-located aggregates by
    /// `compacted_id = compacted.remap[raw_code]`, using zero-allocation lazy
    /// `OnPairCompressedView::cmp_rows_lazy` for `OnPair`-backed `MIN`/`MAX`
    /// byte aggregates and decoding only the single winning string per
    /// compacted group before probing L2.
    fn flush_compacted_into(
        &mut self,
        state: &mut WorkerKeyState<HashedGermanStr>,
        target: &PendingDictTarget,
        compacted: &CompactedDict,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let num_aggs = aggs.len();
        let unique_len = compacted.unique_values.len();
        let remap = compacted.remap.as_slice();
        if self.cid_to_slot.len() < unique_len {
            self.cid_to_slot.resize(unique_len, u32::MAX);
        }
        self.active_cids.clear();
        self.raw_entries.clear();
        self.raw_entries.reserve(self.active_codes.len());

        let mut has_null_key = target.null_count > 0;
        for &raw_c32 in &self.active_codes {
            let raw_c = raw_c32 as usize;
            let cnt = self.dict_counts[raw_c];
            self.dict_counts[raw_c] = 0;
            let cid = remap[raw_c];
            if cid == COMPACT_NULL_ID {
                has_null_key = true;
                self.raw_entries.push((raw_c32, cnt, COMPACT_NULL_ID));
            } else {
                let cu = cid as usize;
                let slot = if self.cid_to_slot[cu] == u32::MAX {
                    let s = u32::try_from(self.active_cids.len())
                        .expect("compacted group count fits in u32");
                    self.cid_to_slot[cu] = s;
                    self.active_cids.push(cid);
                    s
                } else {
                    self.cid_to_slot[cu]
                };
                self.raw_entries.push((raw_c32, cnt, slot));
            }
        }
        for &cid in &self.active_cids {
            self.cid_to_slot[cid as usize] = u32::MAX;
        }

        let num_groups = self.active_cids.len();
        self.compacted_accs.clear();
        self.compacted_accs.reserve(num_groups * num_aggs);
        for _ in 0..num_groups {
            for kind in aggs {
                self.compacted_accs.push(AccSlot::init(kind));
            }
        }
        let mut null_key_accs: Vec<AccSlot> = if has_null_key {
            let mut accs: Vec<AccSlot> = aggs.iter().map(AccSlot::init).collect();
            if target.null_count > 0 {
                for (ai, kind) in aggs.iter().enumerate() {
                    if matches!(kind, AggKind::CountStar) {
                        accs[ai].add_count(target.null_count);
                    }
                }
            }
            accs
        } else {
            Vec::new()
        };

        if self.pre_resolved_aggs.len() != num_aggs {
            self.pre_resolved_aggs = aggs.iter().map(PreResolvedDictAgg::new_for_kind).collect();
        }
        for (ai, ((pre, kind), vals_opt)) in self
            .pre_resolved_aggs
            .iter_mut()
            .zip(aggs.iter())
            .zip(target.agg_values.iter())
            .enumerate()
        {
            if matches!(kind, AggKind::CountStar) {
                for &(_, cnt, slot) in &self.raw_entries {
                    if slot == COMPACT_NULL_ID {
                        null_key_accs[ai].add_count(cnt);
                    } else {
                        self.compacted_accs[(slot as usize) * num_aggs + ai].add_count(cnt);
                    }
                }
                continue;
            }
            if matches!(kind, AggKind::MinBytes { .. } | AggKind::MaxBytes { .. })
                && let Some(vals) = vals_opt.as_ref()
                && let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict(vals)
            {
                let flat = retained.flat();
                let is_min = matches!(kind, AggKind::MinBytes { .. });
                self.best_codes.clear();
                self.best_codes.resize(num_groups, u32::MAX);
                let mut null_best_code = u32::MAX;
                if flat.is_sorted {
                    // Sorted FlatDict: lexicographical order equals code order,
                    // so min/max per compacted group requires zero byte reads.
                    if is_min {
                        for &(raw_c32, _, slot) in &self.raw_entries {
                            let cur_best = if slot == COMPACT_NULL_ID {
                                &mut null_best_code
                            } else {
                                &mut self.best_codes[slot as usize]
                            };
                            if raw_c32 < *cur_best {
                                *cur_best = raw_c32;
                            }
                        }
                    } else {
                        for &(raw_c32, _, slot) in &self.raw_entries {
                            let cur_best = if slot == COMPACT_NULL_ID {
                                &mut null_best_code
                            } else {
                                &mut self.best_codes[slot as usize]
                            };
                            if *cur_best == u32::MAX || raw_c32 > *cur_best {
                                *cur_best = raw_c32;
                            }
                        }
                    }
                } else {
                    for &(raw_c32, _, slot) in &self.raw_entries {
                        let cur_best = if slot == COMPACT_NULL_ID {
                            &mut null_best_code
                        } else {
                            &mut self.best_codes[slot as usize]
                        };
                        if *cur_best == u32::MAX {
                            *cur_best = raw_c32;
                        } else if let (Some(cand), Some(best)) =
                            (flat.get_bytes(raw_c32), flat.get_bytes(*cur_best))
                        {
                            let better = if is_min { cand < best } else { cand > best };
                            if better {
                                *cur_best = raw_c32;
                            }
                        }
                    }
                }
                let any_winner =
                    null_best_code != u32::MAX || self.best_codes.iter().any(|&w| w != u32::MAX);
                if any_winner {
                    let (dict_slot, _, _) = scratch.resolve_str_dict_direct(vals)?;
                    for (slot, &winner) in self.best_codes.iter().enumerate() {
                        if winner != u32::MAX
                            && let Some(bytes) = flat.get_bytes(winner)
                        {
                            let gs = GermanStr::from_dict_entry(bytes, dict_slot, winner);
                            let (lo, hi) = gs.to_u64_pair();
                            self.compacted_accs[slot * num_aggs + ai] = AccSlot { lo, hi };
                        }
                    }
                    if null_best_code != u32::MAX
                        && let Some(bytes) = flat.get_bytes(null_best_code)
                    {
                        let gs = GermanStr::from_dict_entry(bytes, dict_slot, null_best_code);
                        let (lo, hi) = gs.to_u64_pair();
                        null_key_accs[ai] = AccSlot { lo, hi };
                    }
                }
                continue;
            }
            if matches!(kind, AggKind::MinBytes { .. } | AggKind::MaxBytes { .. })
                && let Some(vals) = vals_opt.as_ref()
                && vals.as_opt::<OnPair>().is_some()
            {
                let view_opt = if let Some(seval) = scratch.shared_eval {
                    seval.get_or_build_onpair_view(vals, scratch.ctx)?
                } else if let Some(cache) = scratch.shared_dicts.onpair_cache() {
                    cache.get_or_try_build(vals, scratch.ctx)?
                } else {
                    CompressedOnPairDict::try_new(vals, scratch.ctx)?.map(Arc::new)
                };
                if let Some(view) = view_opt {
                    let is_min = matches!(kind, AggKind::MinBytes { .. });
                    let all_valid = view.all_valid();
                    self.best_codes.clear();
                    self.best_codes.resize(num_groups, u32::MAX);
                    let mut null_best_code = u32::MAX;
                    for &(raw_c32, _, slot) in &self.raw_entries {
                        let raw_c = raw_c32 as usize;
                        if !all_valid && !view.is_valid(raw_c) {
                            continue;
                        }
                        let cur_best = if slot == COMPACT_NULL_ID {
                            &mut null_best_code
                        } else {
                            &mut self.best_codes[slot as usize]
                        };
                        if *cur_best == u32::MAX {
                            *cur_best = raw_c32;
                        } else {
                            let ord = view.cmp_rows_lazy(raw_c, *cur_best as usize);
                            let better = if is_min {
                                ord == Ordering::Less
                            } else {
                                ord == Ordering::Greater
                            };
                            if better {
                                *cur_best = raw_c32;
                            }
                        }
                    }
                    let mut reserve_bytes = 0usize;
                    let mut has_inline = false;
                    for &winner in &self.best_codes {
                        if winner != u32::MAX {
                            let len = view.decoded_row_len(winner as usize);
                            if len > INLINE_STR_MAX {
                                reserve_bytes = reserve_bytes.saturating_add(len);
                            } else if len > 0 {
                                has_inline = true;
                            }
                        }
                    }
                    if null_best_code != u32::MAX {
                        let len = view.decoded_row_len(null_best_code as usize);
                        if len > INLINE_STR_MAX {
                            reserve_bytes = reserve_bytes.saturating_add(len);
                        } else if len > 0 {
                            has_inline = true;
                        }
                    }
                    if has_inline {
                        reserve_bytes = reserve_bytes.saturating_add(INLINE_STR_MAX);
                    }
                    scratch.arena.reserve(reserve_bytes);
                    for (slot, &winner) in self.best_codes.iter().enumerate() {
                        if winner != u32::MAX {
                            let gs = view.decode_row_into_arena(winner as usize, scratch.arena);
                            let (lo, hi) = gs.to_u64_pair();
                            self.compacted_accs[slot * num_aggs + ai] = AccSlot { lo, hi };
                        }
                    }
                    if null_best_code != u32::MAX {
                        let gs = view.decode_row_into_arena(null_best_code as usize, scratch.arena);
                        let (lo, hi) = gs.to_u64_pair();
                        null_key_accs[ai] = AccSlot { lo, hi };
                    }
                    continue;
                }
            }
            if let Some(vals) = vals_opt.as_ref()
                && try_fold_compacted_prim_agg(
                    kind,
                    vals,
                    &self.raw_entries,
                    &mut self.compacted_accs,
                    &mut null_key_accs,
                    (num_aggs, ai),
                    scratch,
                )?
            {
                continue;
            }
            pre.refill_for_values(kind, vals_opt.as_ref(), &self.active_codes, scratch)?;
            let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
            for (aidx, &(_, cnt, slot)) in self.raw_entries.iter().enumerate() {
                if slot == COMPACT_NULL_ID {
                    null_key_accs[ai].update_from_pre_resolved_dict(pre, aidx, cnt, &store);
                } else {
                    self.compacted_accs[(slot as usize) * num_aggs + ai]
                        .update_from_pre_resolved_dict(pre, aidx, cnt, &store);
                }
            }
        }

        let (dict_slot, dict, validity) =
            scratch.resolve_str_dict_direct(&compacted.unique_values)?;
        let hasher = scratch.hasher;
        let null_hash = hash_opt_bytes(hasher, None);
        let all_valid = validity.all_true();
        match &dict {
            BorrowedDict::Decoded(vbv) => {
                for (slot, &cid) in self.active_cids.iter().enumerate() {
                    let c = cid as usize;
                    let (gs, h) = if all_valid || validity.value(c) {
                        let bytes = vbv.bytes_at(c);
                        (
                            GermanStr::from_dict_entry(bytes, dict_slot, cid),
                            hash_opt_bytes(hasher, Some(bytes)),
                        )
                    } else {
                        (GermanStr::NULL, null_hash)
                    };
                    let base = slot * num_aggs;
                    state.ingest_pre_folded_accs(
                        HashedGermanStr::new(gs, h),
                        h,
                        &self.compacted_accs[base..base + num_aggs],
                        aggs,
                        scratch.local_dicts,
                        scratch.arena,
                    );
                }
            }
            BorrowedDict::Compressed(comp) => {
                for (slot, &cid) in self.active_cids.iter().enumerate() {
                    let c = cid as usize;
                    let (gs, h) = if all_valid || validity.value(c) {
                        let tok = comp.token_bytes_at(c);
                        (
                            GermanStr::from_compressed_dict_entry(tok, dict_slot, cid),
                            hash_opt_bytes(hasher, Some(tok)),
                        )
                    } else {
                        (GermanStr::NULL, null_hash)
                    };
                    let base = slot * num_aggs;
                    state.ingest_pre_folded_accs(
                        HashedGermanStr::new(gs, h),
                        h,
                        &self.compacted_accs[base..base + num_aggs],
                        aggs,
                        scratch.local_dicts,
                        scratch.arena,
                    );
                }
            }
        }
        if has_null_key {
            state.ingest_pre_folded_accs(
                HashedGermanStr::new(GermanStr::NULL, null_hash),
                null_hash,
                &null_key_accs,
                aggs,
                scratch.local_dicts,
                scratch.arena,
            );
        }
        self.active_codes.clear();
        Ok(())
    }
}

/// Folds `AVG` or `SUM` over a primitive dictionary values array directly from
/// its typed slice into `compacted_accs` (and `null_key_accs`), avoiding the
/// intermediate `PreResolvedDictAgg` vector copy.
///
/// Returns `Ok(true)` when handled directly, or `Ok(false)` to fall back to
/// [`PreResolvedDictAgg::refill_for_values`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if decoding the primitive dictionary values
/// fails.
fn try_fold_compacted_prim_agg(
    kind: &AggKind,
    vals: &vortex::array::ArrayRef,
    raw_entries: &[(u32, u64, u32)],
    compacted_accs: &mut [AccSlot],
    null_key_accs: &mut [AccSlot],
    (num_aggs, ai): (usize, usize),
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<bool> {
    let is_avg = matches!(kind, AggKind::Avg { .. });
    let sum_output_type = match kind {
        AggKind::Sum { output_type, .. } => Some(output_type),
        _ => None,
    };
    if !is_avg && sum_output_type.is_none() {
        return Ok(false);
    }
    let cached = scratch.dict_cache.get_or_decode_prim(vals, scratch.ctx)?;
    let all_valid = cached.validity.all_true();
    let validity = &cached.validity;

    if is_avg {
        macro_rules! fold_avg {
            ($slice:expr, $to_f64:expr) => {{
                let slice = $slice;
                if all_valid {
                    for &(raw_c32, cnt, slot) in raw_entries {
                        let v = ($to_f64)(slice[raw_c32 as usize]);
                        let acc = if slot == COMPACT_NULL_ID {
                            &mut null_key_accs[ai]
                        } else {
                            &mut compacted_accs[(slot as usize) * num_aggs + ai]
                        };
                        let prev = if acc.hi == 0 {
                            0.0
                        } else {
                            f64::from_bits(acc.lo)
                        };
                        acc.lo = (prev + v * (cnt as f64)).to_bits();
                        acc.hi = acc.hi.wrapping_add(cnt);
                    }
                } else {
                    for &(raw_c32, cnt, slot) in raw_entries {
                        let raw_c = raw_c32 as usize;
                        if !validity.value(raw_c) {
                            continue;
                        }
                        let v = ($to_f64)(slice[raw_c]);
                        let acc = if slot == COMPACT_NULL_ID {
                            &mut null_key_accs[ai]
                        } else {
                            &mut compacted_accs[(slot as usize) * num_aggs + ai]
                        };
                        let prev = if acc.hi == 0 {
                            0.0
                        } else {
                            f64::from_bits(acc.lo)
                        };
                        acc.lo = (prev + v * (cnt as f64)).to_bits();
                        acc.hi = acc.hi.wrapping_add(cnt);
                    }
                }
                return Ok(true);
            }};
        }
        match cached.values.ptype() {
            PType::I32 => fold_avg!(cached.values.as_slice::<i32>(), f64::from),
            PType::U32 => fold_avg!(cached.values.as_slice::<u32>(), f64::from),
            PType::I64 => fold_avg!(cached.values.as_slice::<i64>(), |v: i64| v as f64),
            PType::U64 => fold_avg!(cached.values.as_slice::<u64>(), |v: u64| v as f64),
            PType::F64 => fold_avg!(cached.values.as_slice::<f64>(), |v: f64| v),
            _ => return Ok(false),
        }
    }

    let Some(output_type) = sum_output_type else {
        return Ok(false);
    };
    match output_type {
        DataType::Float32 | DataType::Float64 => {
            macro_rules! fold_sum_f64 {
                ($slice:expr, $to_f64:expr) => {{
                    let slice = $slice;
                    if all_valid {
                        for &(raw_c32, cnt, slot) in raw_entries {
                            let v = ($to_f64)(slice[raw_c32 as usize]);
                            let acc = if slot == COMPACT_NULL_ID {
                                &mut null_key_accs[ai]
                            } else {
                                &mut compacted_accs[(slot as usize) * num_aggs + ai]
                            };
                            acc.update_sum_f64(v * (cnt as f64));
                        }
                    } else {
                        for &(raw_c32, cnt, slot) in raw_entries {
                            let raw_c = raw_c32 as usize;
                            if !validity.value(raw_c) {
                                continue;
                            }
                            let v = ($to_f64)(slice[raw_c]);
                            let acc = if slot == COMPACT_NULL_ID {
                                &mut null_key_accs[ai]
                            } else {
                                &mut compacted_accs[(slot as usize) * num_aggs + ai]
                            };
                            acc.update_sum_f64(v * (cnt as f64));
                        }
                    }
                    Ok(true)
                }};
            }
            match cached.values.ptype() {
                PType::I32 => fold_sum_f64!(cached.values.as_slice::<i32>(), f64::from),
                PType::U32 => fold_sum_f64!(cached.values.as_slice::<u32>(), f64::from),
                PType::I64 => fold_sum_f64!(cached.values.as_slice::<i64>(), |v: i64| v as f64),
                PType::U64 => fold_sum_f64!(cached.values.as_slice::<u64>(), |v: u64| v as f64),
                PType::F64 => fold_sum_f64!(cached.values.as_slice::<f64>(), |v: f64| v),
                _ => Ok(false),
            }
        }
        DataType::UInt64 => {
            macro_rules! fold_sum_u64 {
                ($slice:expr, $to_u64:expr) => {{
                    let slice = $slice;
                    if all_valid {
                        for &(raw_c32, cnt, slot) in raw_entries {
                            let v = ($to_u64)(slice[raw_c32 as usize]);
                            let acc = if slot == COMPACT_NULL_ID {
                                &mut null_key_accs[ai]
                            } else {
                                &mut compacted_accs[(slot as usize) * num_aggs + ai]
                            };
                            acc.update_sum_u64(v.wrapping_mul(cnt));
                        }
                    } else {
                        for &(raw_c32, cnt, slot) in raw_entries {
                            let raw_c = raw_c32 as usize;
                            if !validity.value(raw_c) {
                                continue;
                            }
                            let v = ($to_u64)(slice[raw_c]);
                            let acc = if slot == COMPACT_NULL_ID {
                                &mut null_key_accs[ai]
                            } else {
                                &mut compacted_accs[(slot as usize) * num_aggs + ai]
                            };
                            acc.update_sum_u64(v.wrapping_mul(cnt));
                        }
                    }
                    Ok(true)
                }};
            }
            match cached.values.ptype() {
                PType::U32 => fold_sum_u64!(cached.values.as_slice::<u32>(), u64::from),
                PType::U64 => fold_sum_u64!(cached.values.as_slice::<u64>(), |v: u64| v),
                _ => Ok(false),
            }
        }
        _ => {
            macro_rules! fold_sum_i64 {
                ($slice:expr, $to_i64:expr) => {{
                    let slice = $slice;
                    if all_valid {
                        for &(raw_c32, cnt, slot) in raw_entries {
                            let v = ($to_i64)(slice[raw_c32 as usize]);
                            let acc = if slot == COMPACT_NULL_ID {
                                &mut null_key_accs[ai]
                            } else {
                                &mut compacted_accs[(slot as usize) * num_aggs + ai]
                            };
                            acc.update_sum_i64(v.wrapping_mul(cnt.cast_signed()));
                        }
                    } else {
                        for &(raw_c32, cnt, slot) in raw_entries {
                            let raw_c = raw_c32 as usize;
                            if !validity.value(raw_c) {
                                continue;
                            }
                            let v = ($to_i64)(slice[raw_c]);
                            let acc = if slot == COMPACT_NULL_ID {
                                &mut null_key_accs[ai]
                            } else {
                                &mut compacted_accs[(slot as usize) * num_aggs + ai]
                            };
                            acc.update_sum_i64(v.wrapping_mul(cnt.cast_signed()));
                        }
                    }
                    Ok(true)
                }};
            }
            match cached.values.ptype() {
                PType::I32 => fold_sum_i64!(cached.values.as_slice::<i32>(), i64::from),
                PType::U32 => fold_sum_i64!(cached.values.as_slice::<u32>(), i64::from),
                PType::I64 => fold_sum_i64!(cached.values.as_slice::<i64>(), |v: i64| v),
                _ => Ok(false),
            }
        }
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
            compacted: None,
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
    pub(crate) decoder: &'b mut StrOutputDecoder,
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
