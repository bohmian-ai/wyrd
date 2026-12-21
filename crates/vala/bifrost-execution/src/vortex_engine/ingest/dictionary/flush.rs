//! Flush and compacted-folding helpers for [`PendingDictPreAgg`].

use std::cmp::Ordering;
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::MemoryPool;
use vortex::array::arrays::PrimitiveArray;
use vortex::dtype::PType;
use vortex::mask::Mask;
use vortex_onpair::OnPair;

use super::super::super::agg_state::{AccSlot, AggKind, PreResolvedDictAgg};
use super::super::super::dict_eval::{COMPACT_NULL_ID, CompactedDict};
use super::super::super::german_str::{
    BorrowedDict, GermanStr, HashedGermanStr, INLINE_STR_MAX, StrStore, hash_opt_bytes,
};
use super::super::super::vector::WorkerScratch;
use super::super::worker::WorkerKeyState;
use super::{
    PendingDictPreAgg, PendingDictTarget, geometric_growth_delta, pre_resolved_agg_entry_bytes,
    resolve_str_dict_for_flush,
};
use crate::storage::dictionary::onpair::CompressedOnPairDict;
use crate::storage::file_cache::{FlatDict, RetainedFlatDict, extract_retained_flat_dict};

impl PendingDictPreAgg {
    /// Flushes standard raw-code (or compacted `CountStar`-only) counts into
    /// `state`.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if dictionary decoding,
    /// scratch reservation, or worker ingestion fails.
    pub(super) fn flush_raw_into(
        &mut self,
        state: &mut WorkerKeyState<HashedGermanStr>,
        target: &PendingDictTarget,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let key_vals_ref = match &target.key_compacted {
            Some(comp) if target.is_count_star_only => &comp.unique_values,
            _ => &target.key_values,
        };
        let dict_len = key_vals_ref.len();
        let is_dense = self.active_codes.len().saturating_mul(4) >= dict_len;
        let (dict_slot, dict, validity) = resolve_str_dict_for_flush(scratch, key_vals_ref)?;
        let hasher = scratch.hasher;
        let null_hash = hash_opt_bytes(hasher, None);

        let pool = Arc::clone(scratch.shared_dicts.memory_pool());
        let needed_runs = self.active_codes.len().saturating_add(1);
        let add_runs = needed_runs
            .saturating_sub(self.resolved_runs.capacity())
            .saturating_mul(size_of::<(HashedGermanStr, Option<usize>, u64)>());
        self.pre_reserve(&pool, add_runs)?;
        self.resolved_runs.clear();
        if self.resolved_runs.capacity() < needed_runs {
            self.resolved_runs.reserve_exact(needed_runs);
        }
        self.sync_reservation(&pool)?;

        if is_dense {
            self.collect_dense_raw_runs(dict_len, dict_slot, &dict, &validity, hasher);
        } else {
            self.collect_sparse_raw_runs(dict_slot, &dict, &validity, hasher);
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
                state.take_oom_err()?;
            }
            Ok(())
        } else {
            self.flush_pre_resolved_raw_runs(state, target, aggs, &pool, scratch)
        }
    }

    /// Scans `dict_counts[0..dict_len]` densely, zeroing non-zero counts,
    /// rebuilding `active_codes` in ascending order, and populating
    /// `resolved_runs`.
    fn collect_dense_raw_runs(
        &mut self,
        dict_len: usize,
        dict_slot: u32,
        dict: &BorrowedDict,
        validity: &Mask,
        hasher: &LocalByteHasher,
    ) {
        let null_hash = hash_opt_bytes(hasher, None);
        let all_valid = validity.all_true();
        self.active_codes.clear();
        match dict {
            BorrowedDict::Decoded(vbv) => {
                let entry_hashes = vbv
                    .retained_flat_dict()
                    .and_then(RetainedFlatDict::entry_hashes);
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
                        let hash = match entry_hashes {
                            Some(hashes) => hashes[c],
                            None => hash_opt_bytes(hasher, Some(bytes)),
                        };
                        (GermanStr::from_dict_entry(bytes, dict_slot, c32), hash)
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
            BorrowedDict::FrontCodedFingerprints(_) => {
                unreachable!(
                    "FrontCodedFingerprints is only registered for FixedPlusStr key columns"
                )
            }
        }
    }

    /// Walks `active_codes` sparsely, zeroing each active entry in `dict_counts`
    /// and populating `resolved_runs`.
    fn collect_sparse_raw_runs(
        &mut self,
        dict_slot: u32,
        dict: &BorrowedDict,
        validity: &Mask,
        hasher: &LocalByteHasher,
    ) {
        let null_hash = hash_opt_bytes(hasher, None);
        let all_valid = validity.all_true();
        match dict {
            BorrowedDict::Decoded(vbv) => {
                let entry_hashes = vbv
                    .retained_flat_dict()
                    .and_then(RetainedFlatDict::entry_hashes);
                for (aidx, &c32) in self.active_codes.iter().enumerate() {
                    let c = c32 as usize;
                    let cnt = self.dict_counts[c];
                    self.dict_counts[c] = 0;
                    let (gs, h) = if all_valid || validity.value(c) {
                        let bytes = vbv.bytes_at(c);
                        let hash = match entry_hashes {
                            Some(hashes) => hashes[c],
                            None => hash_opt_bytes(hasher, Some(bytes)),
                        };
                        (GermanStr::from_dict_entry(bytes, dict_slot, c32), hash)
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
            BorrowedDict::FrontCodedFingerprints(_) => {
                unreachable!(
                    "FrontCodedFingerprints is only registered for FixedPlusStr key columns"
                )
            }
        }
    }

    /// Pre-resolves co-located aggregate dictionaries for `active_codes` and
    /// ingests every entry in `resolved_runs` into `state`.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if pre-reservation,
    /// dictionary decoding, or worker ingestion fails.
    fn flush_pre_resolved_raw_runs(
        &mut self,
        state: &mut WorkerKeyState<HashedGermanStr>,
        target: &PendingDictTarget,
        aggs: &[AggKind],
        pool: &Arc<dyn MemoryPool>,
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let add_outer = aggs
            .len()
            .saturating_sub(self.pre_resolved_aggs.capacity())
            .saturating_mul(size_of::<PreResolvedDictAgg>());
        let mut add_inner = 0usize;
        for (ai, kind) in aggs.iter().enumerate() {
            let needed = self
                .active_codes
                .len()
                .saturating_mul(pre_resolved_agg_entry_bytes(kind));
            let cur = self
                .pre_resolved_aggs
                .get(ai)
                .map_or(0, PreResolvedDictAgg::allocated_bytes);
            add_inner = add_inner.saturating_add(geometric_growth_delta(cur, needed));
        }
        self.pre_reserve(pool, add_outer.saturating_add(add_inner))?;
        if self.pre_resolved_aggs.len() != aggs.len() {
            self.pre_resolved_aggs = aggs.iter().map(PreResolvedDictAgg::new_for_kind).collect();
        }
        for ((pre, kind), vals_opt) in self
            .pre_resolved_aggs
            .iter_mut()
            .zip(aggs.iter())
            .zip(target.agg_values.iter())
        {
            pre.refill_for_values(kind, vals_opt.as_ref(), &self.active_codes, scratch)?;
        }
        self.sync_reservation(pool)?;
        for &(hk, aidx_opt, cnt) in &self.resolved_runs {
            state.ingest_pre_resolved_dict_run(
                (hk, hk.hash),
                (aidx_opt, cnt),
                aggs,
                &self.pre_resolved_aggs,
                scratch.local_dicts,
                scratch.arena,
            );
            state.take_oom_err()?;
        }
        Ok(())
    }

    /// Flushes direct-compacted streaming accumulators into `state`, resolving
    /// only the winning raw codes for sorted `FlatDict` `MIN`/`MAX` aggregates
    /// and emitting each active compacted group once per dictionary.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if dictionary decoding
    /// or worker ingestion fails.
    pub(super) fn flush_direct_compacted_into(
        &mut self,
        state: &mut WorkerKeyState<HashedGermanStr>,
        target: &PendingDictTarget,
        compacted: &CompactedDict,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let unique_len = compacted.unique_values.len();
        let num_aggs = aggs.len();
        let null_slot_touched = self
            .direct_active_flags
            .get(unique_len)
            .copied()
            .unwrap_or(0)
            != 0;
        let has_null_key = null_slot_touched || target.null_count > 0;
        if self.active_cids.is_empty() && !has_null_key {
            return Ok(());
        }

        if target.num_direct_bytes_aggs > 0 {
            self.materialize_direct_sorted_bytes(
                target,
                unique_len,
                aggs,
                null_slot_touched,
                scratch,
            )?;
        }

        if target.null_count > 0 {
            let base = unique_len * num_aggs;
            if !null_slot_touched {
                for (ai, kind) in aggs.iter().enumerate() {
                    self.direct_accs[base + ai] = AccSlot::init(kind);
                }
            }
            for (ai, kind) in aggs.iter().enumerate() {
                if matches!(kind, AggKind::CountStar) {
                    self.direct_accs[base + ai].add_count(target.null_count);
                }
            }
        }

        let null_hash =
            self.emit_pre_folded_into(true, &compacted.unique_values, state, aggs, scratch)?;
        if has_null_key {
            let base = unique_len * num_aggs;
            state.ingest_pre_folded_accs(
                HashedGermanStr::new(GermanStr::NULL, null_hash),
                null_hash,
                &self.direct_accs[base..base + num_aggs],
                aggs,
                scratch.local_dicts,
                scratch.arena,
            );
            state.take_oom_err()?;
        }
        Ok(())
    }

    /// Materializes winning [`GermanStr`] handles into `direct_accs` for sorted
    /// `FlatDict` `MIN`/`MAX` aggregates without triggering `VarBinViewArray`
    /// canonicalization.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if registering the
    /// dictionary in `shared_dicts` fails.
    fn materialize_direct_sorted_bytes(
        &mut self,
        target: &PendingDictTarget,
        unique_len: usize,
        aggs: &[AggKind],
        null_slot_touched: bool,
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let num_aggs = aggs.len();
        let num_bytes_aggs = target.num_direct_bytes_aggs;
        let mut bytes_agg_idx = 0usize;
        for (ai, (kind, vals_opt)) in aggs.iter().zip(target.agg_values.iter()).enumerate() {
            if !matches!(kind, AggKind::MinBytes { .. } | AggKind::MaxBytes { .. }) {
                continue;
            }
            let vals = vals_opt
                .as_ref()
                .expect("direct sorted bytes agg carries values");
            let retained = extract_retained_flat_dict(vals)
                .expect("direct sorted bytes agg is backed by RetainedFlatDict");
            let flat = retained.flat();
            let (dict_slot, _) = scratch
                .shared_dicts
                .get_or_decode_varbinview(vals, scratch.ctx)?;
            if (dict_slot as usize) >= scratch.local_dicts.len() {
                *scratch.local_dicts = scratch.shared_dicts.snapshot();
            }
            for &cid in &self.active_cids {
                let slot = cid as usize;
                let winner = self.direct_best_codes[slot * num_bytes_aggs + bytes_agg_idx];
                if winner != u32::MAX
                    && let Some(bytes) = flat.get_bytes(winner)
                {
                    let gs = GermanStr::from_dict_entry(bytes, dict_slot, winner);
                    let (lo, hi) = gs.to_u64_pair();
                    self.direct_accs[slot * num_aggs + ai] = AccSlot { lo, hi };
                }
            }
            if null_slot_touched {
                let winner = self.direct_best_codes[unique_len * num_bytes_aggs + bytes_agg_idx];
                if winner != u32::MAX
                    && let Some(bytes) = flat.get_bytes(winner)
                {
                    let gs = GermanStr::from_dict_entry(bytes, dict_slot, winner);
                    let (lo, hi) = gs.to_u64_pair();
                    self.direct_accs[unique_len * num_aggs + ai] = AccSlot { lo, hi };
                }
            }
            bytes_agg_idx += 1;
        }
        Ok(())
    }

    /// Resolves `unique_values` once and emits every active compacted group's
    /// pre-folded accumulators (`direct_accs` when `use_direct` is `true`, else
    /// `compacted_accs`) into `state`, returning the null-key hash.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if dictionary decoding
    /// or worker ingestion fails.
    fn emit_pre_folded_into(
        &self,
        use_direct: bool,
        unique_values: &vortex::array::ArrayRef,
        state: &mut WorkerKeyState<HashedGermanStr>,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<u64> {
        let num_aggs = aggs.len();
        let accs = if use_direct {
            &self.direct_accs
        } else {
            &self.compacted_accs
        };
        let (dict_slot, dict, validity) = resolve_str_dict_for_flush(scratch, unique_values)?;
        let hasher = scratch.hasher;
        let null_hash = hash_opt_bytes(hasher, None);
        let all_valid = validity.all_true();

        match &dict {
            BorrowedDict::Decoded(vbv) => {
                let entry_hashes = vbv
                    .retained_flat_dict()
                    .and_then(RetainedFlatDict::entry_hashes);
                for (slot, &cid) in self.active_cids.iter().enumerate() {
                    let c = cid as usize;
                    let (gs, h) = if all_valid || validity.value(c) {
                        let bytes = vbv.bytes_at(c);
                        let hash = match entry_hashes {
                            Some(hashes) => hashes[c],
                            None => hash_opt_bytes(hasher, Some(bytes)),
                        };
                        (GermanStr::from_dict_entry(bytes, dict_slot, cid), hash)
                    } else {
                        (GermanStr::NULL, null_hash)
                    };
                    let base = if use_direct { c } else { slot } * num_aggs;
                    state.ingest_pre_folded_accs(
                        HashedGermanStr::new(gs, h),
                        h,
                        &accs[base..base + num_aggs],
                        aggs,
                        scratch.local_dicts,
                        scratch.arena,
                    );
                    state.take_oom_err()?;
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
                    let base = if use_direct { c } else { slot } * num_aggs;
                    state.ingest_pre_folded_accs(
                        HashedGermanStr::new(gs, h),
                        h,
                        &accs[base..base + num_aggs],
                        aggs,
                        scratch.local_dicts,
                        scratch.arena,
                    );
                    state.take_oom_err()?;
                }
            }
            BorrowedDict::FrontCodedFingerprints(_) => {
                unreachable!(
                    "FrontCodedFingerprints is only registered for FixedPlusStr key columns"
                )
            }
        }
        Ok(null_hash)
    }

    /// Folds raw dictionary code counts and co-located aggregates by
    /// `compacted_id = compacted.remap[raw_code]`, using zero-allocation lazy
    /// `OnPairCompressedView::cmp_rows_lazy` for `OnPair`-backed `MIN`/`MAX`
    /// byte aggregates and decoding only the single winning string per
    /// compacted group before probing L2.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if scratch reservation,
    /// dictionary decoding, or worker ingestion fails.
    pub(super) fn flush_compacted_into(
        &mut self,
        state: &mut WorkerKeyState<HashedGermanStr>,
        target: &PendingDictTarget,
        compacted: &CompactedDict,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let pool = Arc::clone(scratch.shared_dicts.memory_pool());
        let num_aggs = aggs.len();
        let has_null_key = self.build_compacted_raw_entries(compacted, &pool, target.null_count)?;
        self.init_compacted_accumulators(aggs, &pool, has_null_key, target.null_count)?;

        for (ai, (kind, vals_opt)) in aggs.iter().zip(target.agg_values.iter()).enumerate() {
            if matches!(kind, AggKind::CountStar) {
                for &(_, cnt, slot) in &self.raw_entries {
                    if slot == COMPACT_NULL_ID {
                        self.null_key_accs[ai].add_count(cnt);
                    } else {
                        self.compacted_accs[(slot as usize) * num_aggs + ai].add_count(cnt);
                    }
                }
                continue;
            }
            if matches!(kind, AggKind::MinBytes { .. } | AggKind::MaxBytes { .. })
                && let Some(vals) = vals_opt.as_ref()
            {
                let is_min = matches!(kind, AggKind::MinBytes { .. });
                if self.try_fold_compacted_flat_bytes(ai, is_min, vals, num_aggs, scratch)? {
                    continue;
                }
                if self.try_fold_compacted_onpair_bytes(ai, is_min, vals, num_aggs, scratch)? {
                    continue;
                }
            }
            if let Some(vals) = vals_opt.as_ref()
                && try_fold_compacted_prim_agg(
                    kind,
                    vals,
                    &self.raw_entries,
                    &mut self.compacted_accs,
                    &mut self.null_key_accs,
                    (num_aggs, ai),
                    scratch,
                )?
            {
                continue;
            }
            self.fold_compacted_pre_resolved_agg(
                ai,
                kind,
                vals_opt.as_ref(),
                num_aggs,
                &pool,
                scratch,
            )?;
        }
        self.sync_reservation(&pool)?;

        let null_hash =
            self.emit_pre_folded_into(false, &compacted.unique_values, state, aggs, scratch)?;
        if has_null_key {
            state.ingest_pre_folded_accs(
                HashedGermanStr::new(GermanStr::NULL, null_hash),
                null_hash,
                &self.null_key_accs,
                aggs,
                scratch.local_dicts,
                scratch.arena,
            );
            state.take_oom_err()?;
        }
        self.active_codes.clear();
        self.active_cids.clear();
        Ok(())
    }

    /// Maps `active_codes` through `compacted.remap`, draining `dict_counts`
    /// into `raw_entries` and `active_cids`, and returns whether any NULL key
    /// group was observed.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if scratch
    /// pre-reservation fails.
    fn build_compacted_raw_entries(
        &mut self,
        compacted: &CompactedDict,
        pool: &Arc<dyn MemoryPool>,
        null_count: u64,
    ) -> DataFusionResult<bool> {
        let unique_len = compacted.unique_values.len();
        let remap = compacted.remap.as_slice();
        let active_len = self.active_codes.len();

        let add_cid_map = unique_len
            .saturating_sub(self.cid_to_slot.capacity())
            .saturating_mul(size_of::<u32>());
        let add_active_cids = active_len
            .min(unique_len)
            .saturating_sub(self.active_cids.capacity())
            .saturating_mul(size_of::<u32>());
        let add_raw = active_len
            .saturating_sub(self.raw_entries.capacity())
            .saturating_mul(size_of::<(u32, u64, u32)>());
        self.pre_reserve(
            pool,
            add_cid_map
                .saturating_add(add_active_cids)
                .saturating_add(add_raw),
        )?;

        if self.cid_to_slot.len() < unique_len {
            self.cid_to_slot
                .reserve_exact(unique_len - self.cid_to_slot.len());
            self.cid_to_slot.resize(unique_len, u32::MAX);
        }
        self.active_cids.clear();
        if self.active_cids.capacity() < active_len.min(unique_len) {
            self.active_cids.reserve_exact(active_len.min(unique_len));
        }
        self.raw_entries.clear();
        if self.raw_entries.capacity() < active_len {
            self.raw_entries.reserve_exact(active_len);
        }

        let mut has_null_key = null_count > 0;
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
        Ok(has_null_key)
    }

    /// Reserves and initializes `compacted_accs`, `null_key_accs`, and
    /// `pre_resolved_aggs` for the compacted groups built by
    /// [`Self::build_compacted_raw_entries`].
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if memory reservation
    /// fails.
    fn init_compacted_accumulators(
        &mut self,
        aggs: &[AggKind],
        pool: &Arc<dyn MemoryPool>,
        has_null_key: bool,
        null_count: u64,
    ) -> DataFusionResult<()> {
        let num_aggs = aggs.len();
        let num_groups = self.active_cids.len();
        let needed_compacted_accs = num_groups.saturating_mul(num_aggs);
        let add_compacted_accs = needed_compacted_accs
            .saturating_sub(self.compacted_accs.capacity())
            .saturating_mul(size_of::<AccSlot>());
        let add_null_key_accs = if has_null_key {
            num_aggs
                .saturating_sub(self.null_key_accs.capacity())
                .saturating_mul(size_of::<AccSlot>())
        } else {
            0
        };
        let add_best_codes = num_groups
            .saturating_sub(self.best_codes.capacity())
            .saturating_mul(size_of::<u32>());
        let add_pre_outer = num_aggs
            .saturating_sub(self.pre_resolved_aggs.capacity())
            .saturating_mul(size_of::<PreResolvedDictAgg>());
        self.pre_reserve(
            pool,
            add_compacted_accs
                .saturating_add(add_null_key_accs)
                .saturating_add(add_best_codes)
                .saturating_add(add_pre_outer),
        )?;
        self.compacted_accs.clear();
        if self.compacted_accs.capacity() < needed_compacted_accs {
            self.compacted_accs.reserve_exact(needed_compacted_accs);
        }
        for _ in 0..num_groups {
            for kind in aggs {
                self.compacted_accs.push(AccSlot::init(kind));
            }
        }
        self.null_key_accs.clear();
        if has_null_key {
            if self.null_key_accs.capacity() < num_aggs {
                self.null_key_accs.reserve_exact(num_aggs);
            }
            for kind in aggs {
                self.null_key_accs.push(AccSlot::init(kind));
            }
            if null_count > 0 {
                for (ai, kind) in aggs.iter().enumerate() {
                    if matches!(kind, AggKind::CountStar) {
                        self.null_key_accs[ai].add_count(null_count);
                    }
                }
            }
        }
        if self.pre_resolved_aggs.len() != num_aggs {
            self.pre_resolved_aggs = aggs.iter().map(PreResolvedDictAgg::new_for_kind).collect();
        }
        self.sync_reservation(pool)
    }

    /// Attempts to fold a `MIN`/`MAX` bytes aggregate backed by a
    /// [`RetainedFlatDict`] directly into `compacted_accs` and `null_key_accs`.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if registering the
    /// dictionary in `shared_dicts` fails.
    fn try_fold_compacted_flat_bytes(
        &mut self,
        ai: usize,
        is_min: bool,
        vals: &vortex::array::ArrayRef,
        num_aggs: usize,
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<bool> {
        let Some(retained) = extract_retained_flat_dict(vals) else {
            return Ok(false);
        };
        let flat = retained.flat();
        let num_groups = self.active_cids.len();
        self.best_codes.clear();
        if self.best_codes.capacity() < num_groups {
            self.best_codes.reserve_exact(num_groups);
        }
        self.best_codes.resize(num_groups, u32::MAX);
        let null_best_code =
            select_flat_dict_winners(&self.raw_entries, flat, is_min, &mut self.best_codes);

        let any_winner =
            null_best_code != u32::MAX || self.best_codes.iter().any(|&w| w != u32::MAX);
        if any_winner {
            let (dict_slot, _) = scratch
                .shared_dicts
                .get_or_decode_varbinview(vals, scratch.ctx)?;
            if (dict_slot as usize) >= scratch.local_dicts.len() {
                *scratch.local_dicts = scratch.shared_dicts.snapshot();
            }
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
                self.null_key_accs[ai] = AccSlot { lo, hi };
            }
        }
        Ok(true)
    }

    /// Attempts to fold a `MIN`/`MAX` bytes aggregate backed by an `OnPair`
    /// dictionary using lazy row comparison, decoding only winning entries into
    /// `scratch.arena`.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if building the
    /// `OnPair` view fails.
    fn try_fold_compacted_onpair_bytes(
        &mut self,
        ai: usize,
        is_min: bool,
        vals: &vortex::array::ArrayRef,
        num_aggs: usize,
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<bool> {
        if vals.as_opt::<OnPair>().is_none() {
            return Ok(false);
        }
        let view_opt = if let Some(seval) = scratch.shared_eval {
            seval.get_or_build_onpair_view(vals, scratch.ctx)?
        } else if let Some(cache) = scratch.shared_dicts.onpair_cache() {
            cache.get_or_try_build(vals, scratch.ctx)?
        } else {
            CompressedOnPairDict::try_new(vals, scratch.ctx)?.map(Arc::new)
        };
        let Some(view) = view_opt else {
            return Ok(false);
        };

        let num_groups = self.active_cids.len();
        self.best_codes.clear();
        if self.best_codes.capacity() < num_groups {
            self.best_codes.reserve_exact(num_groups);
        }
        self.best_codes.resize(num_groups, u32::MAX);
        let null_best_code =
            select_onpair_winners(&self.raw_entries, &view, is_min, &mut self.best_codes);

        let reserve_bytes = onpair_winners_arena_bytes(&view, &self.best_codes, null_best_code);
        scratch.arena.reserve(reserve_bytes);
        for (slot, &winner) in self.best_codes.iter().enumerate() {
            if winner != u32::MAX {
                let gs = scratch.arena.push_onpair_row(&view, winner as usize);
                let (lo, hi) = gs.to_u64_pair();
                self.compacted_accs[slot * num_aggs + ai] = AccSlot { lo, hi };
            }
        }
        if null_best_code != u32::MAX {
            let gs = scratch
                .arena
                .push_onpair_row(&view, null_best_code as usize);
            let (lo, hi) = gs.to_u64_pair();
            self.null_key_accs[ai] = AccSlot { lo, hi };
        }
        Ok(true)
    }

    /// Fallback compacted fold that refills `pre_resolved_aggs[ai]` and updates
    /// `compacted_accs` / `null_key_accs` from it.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if pre-reservation or
    /// dictionary decoding fails.
    fn fold_compacted_pre_resolved_agg(
        &mut self,
        ai: usize,
        kind: &AggKind,
        vals_opt: Option<&vortex::array::ArrayRef>,
        num_aggs: usize,
        pool: &Arc<dyn MemoryPool>,
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let needed_pre = self
            .active_codes
            .len()
            .saturating_mul(pre_resolved_agg_entry_bytes(kind));
        let cur_pre = self.pre_resolved_aggs[ai].allocated_bytes();
        self.pre_reserve(pool, geometric_growth_delta(cur_pre, needed_pre))?;
        self.pre_resolved_aggs[ai].refill_for_values(
            kind,
            vals_opt,
            &self.active_codes,
            scratch,
        )?;
        self.sync_reservation(pool)?;
        let pre = &self.pre_resolved_aggs[ai];
        let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
        for (aidx, &(_, cnt, slot)) in self.raw_entries.iter().enumerate() {
            if slot == COMPACT_NULL_ID {
                self.null_key_accs[ai].update_from_pre_resolved_dict(pre, aidx, cnt, &store);
            } else {
                self.compacted_accs[(slot as usize) * num_aggs + ai]
                    .update_from_pre_resolved_dict(pre, aidx, cnt, &store);
            }
        }
        Ok(())
    }
}

/// Selects the winning raw dictionary code per compacted group (and for the
/// NULL key group) over a [`FlatDict`], using code-order comparisons when
/// `flat.is_sorted` is `true` and byte comparisons otherwise.
fn select_flat_dict_winners(
    raw_entries: &[(u32, u64, u32)],
    flat: &FlatDict,
    is_min: bool,
    best_codes: &mut [u32],
) -> u32 {
    let mut null_best_code = u32::MAX;
    if flat.is_sorted {
        // Sorted FlatDict: lexicographical order equals code order,
        // so min/max per compacted group requires zero byte reads.
        for &(raw_c32, _, slot) in raw_entries {
            let cur_best = if slot == COMPACT_NULL_ID {
                &mut null_best_code
            } else {
                &mut best_codes[slot as usize]
            };
            let better = if is_min {
                raw_c32 < *cur_best
            } else {
                *cur_best == u32::MAX || raw_c32 > *cur_best
            };
            if better {
                *cur_best = raw_c32;
            }
        }
    } else {
        for &(raw_c32, _, slot) in raw_entries {
            let cur_best = if slot == COMPACT_NULL_ID {
                &mut null_best_code
            } else {
                &mut best_codes[slot as usize]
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
    null_best_code
}

/// Selects the winning raw dictionary code per compacted group (and for the
/// NULL key group) over a [`CompressedOnPairDict`] via lazy comparisons.
fn select_onpair_winners(
    raw_entries: &[(u32, u64, u32)],
    view: &CompressedOnPairDict,
    is_min: bool,
    best_codes: &mut [u32],
) -> u32 {
    let all_valid = view.all_valid();
    let mut null_best_code = u32::MAX;
    for &(raw_c32, _, slot) in raw_entries {
        let raw_c = raw_c32 as usize;
        if !all_valid && !view.is_valid(raw_c) {
            continue;
        }
        let cur_best = if slot == COMPACT_NULL_ID {
            &mut null_best_code
        } else {
            &mut best_codes[slot as usize]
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
    null_best_code
}

/// Computes the exact arena byte reservation needed to decode all winning
/// `OnPair` rows in `best_codes` and `null_best_code`.
fn onpair_winners_arena_bytes(
    view: &CompressedOnPairDict,
    best_codes: &[u32],
    null_best_code: u32,
) -> usize {
    let mut reserve_bytes = 0usize;
    let mut has_inline = false;
    for &winner in best_codes.iter().chain(std::iter::once(&null_best_code)) {
        if winner != u32::MAX {
            let len = view.decoded_row_len(winner as usize);
            if len > INLINE_STR_MAX {
                reserve_bytes = reserve_bytes.saturating_add(len);
            } else if len > 0 {
                has_inline = true;
            }
        }
    }
    if has_inline {
        reserve_bytes = reserve_bytes.saturating_add(INLINE_STR_MAX);
    }
    reserve_bytes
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
/// Returns a [`datafusion::error::DataFusionError`] if decoding the primitive
/// dictionary values fails.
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
    let validity = (!cached.validity.all_true()).then_some(&cached.validity);

    if is_avg {
        return Ok(try_fold_prim_avg(
            &cached.values,
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            (num_aggs, ai),
        ));
    }

    let Some(output_type) = sum_output_type else {
        return Ok(false);
    };
    let handled = match output_type {
        DataType::Float32 | DataType::Float64 => try_fold_prim_sum_f64(
            &cached.values,
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            (num_aggs, ai),
        ),
        DataType::UInt64 => try_fold_prim_sum_u64(
            &cached.values,
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            (num_aggs, ai),
        ),
        _ => try_fold_prim_sum_i64(
            &cached.values,
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            (num_aggs, ai),
        ),
    };
    Ok(handled)
}

/// Dispatches `AVG` compacted folding across supported primitive dictionary
/// physical types.
fn try_fold_prim_avg(
    values: &PrimitiveArray,
    validity: Option<&Mask>,
    raw_entries: &[(u32, u64, u32)],
    compacted_accs: &mut [AccSlot],
    null_key_accs: &mut [AccSlot],
    slot_pos: (usize, usize),
) -> bool {
    match values.ptype() {
        PType::I32 => fold_prim_avg_slice(
            values.as_slice::<i32>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            f64::from,
        ),
        PType::U32 => fold_prim_avg_slice(
            values.as_slice::<u32>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            f64::from,
        ),
        PType::I64 => fold_prim_avg_slice(
            values.as_slice::<i64>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            |v| v as f64,
        ),
        PType::U64 => fold_prim_avg_slice(
            values.as_slice::<u64>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            |v| v as f64,
        ),
        PType::F64 => fold_prim_avg_slice(
            values.as_slice::<f64>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            |v| v,
        ),
        _ => return false,
    }
    true
}

/// Dispatches float `SUM` compacted folding across supported primitive
/// dictionary physical types.
fn try_fold_prim_sum_f64(
    values: &PrimitiveArray,
    validity: Option<&Mask>,
    raw_entries: &[(u32, u64, u32)],
    compacted_accs: &mut [AccSlot],
    null_key_accs: &mut [AccSlot],
    slot_pos: (usize, usize),
) -> bool {
    match values.ptype() {
        PType::I32 => fold_prim_sum_f64_slice(
            values.as_slice::<i32>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            f64::from,
        ),
        PType::U32 => fold_prim_sum_f64_slice(
            values.as_slice::<u32>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            f64::from,
        ),
        PType::I64 => fold_prim_sum_f64_slice(
            values.as_slice::<i64>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            |v| v as f64,
        ),
        PType::U64 => fold_prim_sum_f64_slice(
            values.as_slice::<u64>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            |v| v as f64,
        ),
        PType::F64 => fold_prim_sum_f64_slice(
            values.as_slice::<f64>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            |v| v,
        ),
        _ => return false,
    }
    true
}

/// Dispatches unsigned `SUM` compacted folding across supported primitive
/// dictionary physical types.
fn try_fold_prim_sum_u64(
    values: &PrimitiveArray,
    validity: Option<&Mask>,
    raw_entries: &[(u32, u64, u32)],
    compacted_accs: &mut [AccSlot],
    null_key_accs: &mut [AccSlot],
    slot_pos: (usize, usize),
) -> bool {
    match values.ptype() {
        PType::U32 => fold_prim_sum_u64_slice(
            values.as_slice::<u32>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            u64::from,
        ),
        PType::U64 => fold_prim_sum_u64_slice(
            values.as_slice::<u64>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            |v| v,
        ),
        _ => return false,
    }
    true
}

/// Dispatches signed `SUM` compacted folding across supported primitive
/// dictionary physical types.
fn try_fold_prim_sum_i64(
    values: &PrimitiveArray,
    validity: Option<&Mask>,
    raw_entries: &[(u32, u64, u32)],
    compacted_accs: &mut [AccSlot],
    null_key_accs: &mut [AccSlot],
    slot_pos: (usize, usize),
) -> bool {
    match values.ptype() {
        PType::I32 => fold_prim_sum_i64_slice(
            values.as_slice::<i32>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            i64::from,
        ),
        PType::U32 => fold_prim_sum_i64_slice(
            values.as_slice::<u32>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            i64::from,
        ),
        PType::I64 => fold_prim_sum_i64_slice(
            values.as_slice::<i64>(),
            validity,
            raw_entries,
            compacted_accs,
            null_key_accs,
            slot_pos,
            |v| v,
        ),
        _ => return false,
    }
    true
}

/// Accumulates weighted `AVG` updates from typed dictionary slice `slice` into
/// `compacted_accs` and `null_key_accs`.
#[inline]
fn fold_prim_avg_slice<T: Copy>(
    slice: &[T],
    validity: Option<&Mask>,
    raw_entries: &[(u32, u64, u32)],
    compacted_accs: &mut [AccSlot],
    null_key_accs: &mut [AccSlot],
    (num_aggs, ai): (usize, usize),
    to_f64: impl Fn(T) -> f64,
) {
    let mut update = |raw_c: usize, cnt: u64, slot: u32| {
        let v = to_f64(slice[raw_c]);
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
    };
    if let Some(mask) = validity {
        for &(raw_c32, cnt, slot) in raw_entries {
            let raw_c = raw_c32 as usize;
            if mask.value(raw_c) {
                update(raw_c, cnt, slot);
            }
        }
    } else {
        for &(raw_c32, cnt, slot) in raw_entries {
            update(raw_c32 as usize, cnt, slot);
        }
    }
}

/// Accumulates weighted float `SUM` updates from typed dictionary slice `slice`
/// into `compacted_accs` and `null_key_accs`.
#[inline]
fn fold_prim_sum_f64_slice<T: Copy>(
    slice: &[T],
    validity: Option<&Mask>,
    raw_entries: &[(u32, u64, u32)],
    compacted_accs: &mut [AccSlot],
    null_key_accs: &mut [AccSlot],
    (num_aggs, ai): (usize, usize),
    to_f64: impl Fn(T) -> f64,
) {
    let mut update = |raw_c: usize, cnt: u64, slot: u32| {
        let v = to_f64(slice[raw_c]);
        let acc = if slot == COMPACT_NULL_ID {
            &mut null_key_accs[ai]
        } else {
            &mut compacted_accs[(slot as usize) * num_aggs + ai]
        };
        acc.update_sum_f64(v * (cnt as f64));
    };
    if let Some(mask) = validity {
        for &(raw_c32, cnt, slot) in raw_entries {
            let raw_c = raw_c32 as usize;
            if mask.value(raw_c) {
                update(raw_c, cnt, slot);
            }
        }
    } else {
        for &(raw_c32, cnt, slot) in raw_entries {
            update(raw_c32 as usize, cnt, slot);
        }
    }
}

/// Accumulates weighted unsigned `SUM` updates from typed dictionary slice
/// `slice` into `compacted_accs` and `null_key_accs`.
#[inline]
fn fold_prim_sum_u64_slice<T: Copy>(
    slice: &[T],
    validity: Option<&Mask>,
    raw_entries: &[(u32, u64, u32)],
    compacted_accs: &mut [AccSlot],
    null_key_accs: &mut [AccSlot],
    (num_aggs, ai): (usize, usize),
    to_u64: impl Fn(T) -> u64,
) {
    let mut update = |raw_c: usize, cnt: u64, slot: u32| {
        let v = to_u64(slice[raw_c]);
        let acc = if slot == COMPACT_NULL_ID {
            &mut null_key_accs[ai]
        } else {
            &mut compacted_accs[(slot as usize) * num_aggs + ai]
        };
        acc.update_sum_u64(v.wrapping_mul(cnt));
    };
    if let Some(mask) = validity {
        for &(raw_c32, cnt, slot) in raw_entries {
            let raw_c = raw_c32 as usize;
            if mask.value(raw_c) {
                update(raw_c, cnt, slot);
            }
        }
    } else {
        for &(raw_c32, cnt, slot) in raw_entries {
            update(raw_c32 as usize, cnt, slot);
        }
    }
}

/// Accumulates weighted signed `SUM` updates from typed dictionary slice
/// `slice` into `compacted_accs` and `null_key_accs`.
#[inline]
fn fold_prim_sum_i64_slice<T: Copy>(
    slice: &[T],
    validity: Option<&Mask>,
    raw_entries: &[(u32, u64, u32)],
    compacted_accs: &mut [AccSlot],
    null_key_accs: &mut [AccSlot],
    (num_aggs, ai): (usize, usize),
    to_i64: impl Fn(T) -> i64,
) {
    let mut update = |raw_c: usize, cnt: u64, slot: u32| {
        let v = to_i64(slice[raw_c]);
        let acc = if slot == COMPACT_NULL_ID {
            &mut null_key_accs[ai]
        } else {
            &mut compacted_accs[(slot as usize) * num_aggs + ai]
        };
        acc.update_sum_i64(v.wrapping_mul(cnt.cast_signed()));
    };
    if let Some(mask) = validity {
        for &(raw_c32, cnt, slot) in raw_entries {
            let raw_c = raw_c32 as usize;
            if mask.value(raw_c) {
                update(raw_c, cnt, slot);
            }
        }
    } else {
        for &(raw_c32, cnt, slot) in raw_entries {
            update(raw_c32 as usize, cnt, slot);
        }
    }
}
