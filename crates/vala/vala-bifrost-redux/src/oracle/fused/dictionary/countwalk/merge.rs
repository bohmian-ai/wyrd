use super::{
    AggLaneSlot, Arc, Array, ArrayRef, BinaryArray, BinaryViewArray, CancellationToken,
    DataFusionError, DataFusionResult, DataType, DeferredStringExtremum, DerivedExprChunkEstimator,
    DerivedFpGroupKeys, DerivedFpRep, DerivedRepResolveScratch, DictGroupAccumulator,
    DictGroupAggKind, DictHavingCountFloor, DictRegistry, DictTopKSpec, FusedReservation, GroupKey,
    GroupKeyTable, IncomingDerivedRep, LEN_MINMAX_EMPTY, LargeBinaryArray, LargeStringArray,
    LengthMetric, LengthSumCount, Mask, MergeSlotRemapScratch, NativeKernel, PREFETCH_AHEAD,
    RADIX_CANCEL_POLL_MASK, RecordBatch, STRING_ARENA_SLAB_BYTES, Schema, StringArena, StringArray,
    StringViewArray, arrow_slice_payload_bytes, detect_native_kernel, new_null_array,
    prefetch_slice_element,
};
#[cfg(test)]
use super::{DictWorkDiagnosticCounts, FieldRef, PhysicalExpr};

impl DictGroupAccumulator {
    /// Consumes a non-dictionary fallback Arrow string/binary array with
    /// optional `ancestor_mask`, recording `full_string_fallback_rows`.
    ///
    /// Skips reading source bytes on `CountStar`-only plans, and checks only
    /// Arrow null validity when only `CountSameCol` needs nullness.
    ///
    /// # Errors
    ///
    /// Propagates any expression evaluation or type mismatch error.
    #[cfg(test)]
    pub(crate) fn consume_fallback_arrow(
        &mut self,
        source_array: &ArrayRef,
        ancestor_mask: Option<&Mask>,
        source_field: &FieldRef,
        key_expr: Option<&Arc<dyn PhysicalExpr>>,
        work_diag: Option<&DictWorkDiagnosticCounts>,
    ) -> DataFusionResult<()> {
        let ctx = super::super::DictFlushCtx {
            source_field,
            key_expr,
            work_diag,
            cancel: None,
        };
        self.consume_fallback_arrow_with_reservation(source_array, ancestor_mask, &ctx, None)
    }

    /// Interns all rows of `key_array` alongside their aligned `source_slice`
    /// into [`Self::keys`] and dense aggregate lanes.
    ///
    /// # Errors
    ///
    /// Propagates any Arrow value decoding or type mismatch error.
    /// Interns one fallback Arrow key row into [`Self::derived_fp_keys`] when
    /// derived `Fp128` grouping is active, or into [`Self::keys`] otherwise.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reading the Arrow cell fails.
    #[inline]
    fn intern_fallback_key(
        &mut self,
        key_array: &dyn Array,
        row: usize,
    ) -> DataFusionResult<(usize, bool)> {
        if let Some(ref mut dfp) = self.derived_fp_keys {
            return match read_arrow_opt_bytes(key_array, row)? {
                Some(bytes) => {
                    let fp = crate::oracle::vortex_scan::fp128_bytes(bytes);
                    dfp.intern_owned_fp(fp, bytes, &self.registry)
                }
                None => Ok(dfp.intern_null()),
            };
        }
        self.keys.intern_arrow_value(key_array, row, &self.registry)
    }

    /// Updates all aggregate lanes for `group_id` from one fallback row's
    /// optional source bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if extremum comparison encounters
    /// an out-of-bounds deferred dictionary code.
    fn update_fallback_group_from_bytes(
        &mut self,
        group_id: usize,
        src_bytes: Option<&[u8]>,
    ) -> DataFusionResult<()> {
        let (opt_blen, opt_clen) = if let Some(b) = src_bytes {
            let blen = self
                .has_byte_len_agg
                .then(|| u64::try_from(b.len()).unwrap_or(u64::MAX));
            let clen = self.has_char_len_agg.then(|| {
                let c = crate::oracle::vortex_engine::dict_eval::utf8_char_len(b);
                u64::try_from(c).unwrap_or(u64::MAX)
            });
            (blen, clen)
        } else {
            (None, None)
        };
        for (agg_idx, kind) in self.aggs.iter().enumerate() {
            match (self.agg_slots[agg_idx], kind) {
                (AggLaneSlot::Count(lane_idx), DictGroupAggKind::CountStar) => {
                    let c = &mut self.count_lanes[lane_idx][group_id];
                    *c = c.saturating_add(1);
                }
                (AggLaneSlot::Count(lane_idx), DictGroupAggKind::CountSameCol) => {
                    if src_bytes.is_some() {
                        let c = &mut self.count_lanes[lane_idx][group_id];
                        *c = c.saturating_add(1);
                    }
                }
                (
                    AggLaneSlot::Extremum(lane_idx),
                    DictGroupAggKind::MinSameCol { .. } | DictGroupAggKind::MaxSameCol { .. },
                ) => {
                    if let Some(b) = src_bytes {
                        let is_min = matches!(kind, DictGroupAggKind::MinSameCol { .. });
                        let ext = &mut self.extremum_lanes[lane_idx][group_id];
                        let before = ext.allocated_bytes();
                        ext.update_owned_bytes(b, &self.registry, is_min)?;
                        let after = ext.allocated_bytes();
                        self.owned_extremum_bytes = self
                            .owned_extremum_bytes
                            .saturating_sub(before)
                            .saturating_add(after);
                    }
                }
                (
                    AggLaneSlot::LenSum(lane_idx),
                    DictGroupAggKind::AvgLengthSameCol { metric }
                    | DictGroupAggKind::SumLengthSameCol { metric, .. },
                ) => {
                    let opt_len = match metric {
                        LengthMetric::ByteLength => opt_blen,
                        LengthMetric::CharLength => opt_clen,
                    };
                    if let Some(l) = opt_len {
                        let st = &mut self.len_sum_lanes[lane_idx][group_id];
                        st.sum = st.sum.saturating_add(u128::from(l));
                        st.count = st.count.saturating_add(1);
                    }
                }
                (
                    AggLaneSlot::LenMinMax(lane_idx),
                    DictGroupAggKind::MinLengthSameCol { metric, .. }
                    | DictGroupAggKind::MaxLengthSameCol { metric, .. },
                ) => {
                    let opt_len = match metric {
                        LengthMetric::ByteLength => opt_blen,
                        LengthMetric::CharLength => opt_clen,
                    };
                    if let Some(l) = opt_len {
                        let is_min = matches!(kind, DictGroupAggKind::MinLengthSameCol { .. });
                        let cur = &mut self.len_minmax_lanes[lane_idx][group_id];
                        if *cur == LEN_MINMAX_EMPTY || (is_min && l < *cur) || (!is_min && l > *cur)
                        {
                            *cur = l;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Updates count-only aggregate lanes for `group_id` using only source
    /// nullness without reading string payloads.
    #[inline]
    fn update_fallback_group_counts_only(&mut self, group_id: usize, is_valid: bool) {
        for (agg_idx, kind) in self.aggs.iter().enumerate() {
            if let AggLaneSlot::Count(lane_idx) = self.agg_slots[agg_idx] {
                let inc = match kind {
                    DictGroupAggKind::CountStar => 1,
                    DictGroupAggKind::CountSameCol => u64::from(is_valid),
                    _ => 0,
                };
                let c = &mut self.count_lanes[lane_idx][group_id];
                *c = c.saturating_add(inc);
            }
        }
    }

    /// Interns fallback rows from `key_array` (already evaluated by `key_expr`
    /// if present) and updates aggregate lanes from `source_slice`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on unsupported Arrow key types or
    /// dictionary resolution errors.
    fn intern_fallback_rows(
        &mut self,
        key_array: &dyn Array,
        source_slice: &dyn Array,
    ) -> DataFusionResult<()> {
        let len = key_array.len();
        let needs_src_bytes = self.has_extremum() || self.has_length_agg();
        let needs_src_valid = self.has_count_same_col;

        if !needs_src_bytes && !needs_src_valid {
            // Fast path (`COUNT(*)`-only): avoid unneeded second source read.
            for row in 0..len {
                let (group_id, is_new) = self.intern_fallback_key(key_array, row)?;
                if is_new {
                    self.push_new_group();
                }
                for lane in &mut self.count_lanes {
                    lane[group_id] = lane[group_id].saturating_add(1);
                }
            }
            return Ok(());
        }

        for row in 0..len {
            let (group_id, is_new) = self.intern_fallback_key(key_array, row)?;
            if is_new {
                self.push_new_group();
            }
            if needs_src_bytes {
                let src_bytes = read_arrow_opt_bytes(source_slice, row)?;
                self.update_fallback_group_from_bytes(group_id, src_bytes)?;
            } else {
                // `CountSameCol` (and optional `CountStar`), no extremums:
                // check validity bitmap only without reading string bytes.
                self.update_fallback_group_counts_only(group_id, !source_slice.is_null(row));
            }
        }
        Ok(())
    }

    /// Variant of [`Self::consume_fallback_arrow`] that evaluates any derived
    /// `key_expr` in bounded `<= DERIVED_EXPR_CHUNK_ROWS` slices, pre-admitting
    /// estimated chunk output growth BEFORE calling `evaluate` and reconciling
    /// exact evaluated output + arena growth BEFORE interning into
    /// [`GroupKeyTable`] / [`StringArena`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pre_admit` rejects
    /// the pre-evaluation or post-evaluation growth budget,
    /// [`DataFusionError::Execution`] on cancellation, or propagates any
    /// expression evaluation or type mismatch error.
    pub(crate) fn consume_fallback_arrow_with_reservation(
        &mut self,
        source_array: &ArrayRef,
        ancestor_mask: Option<&Mask>,
        ctx: &super::super::DictFlushCtx<'_>,
        mut pre_admit: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let source_field = ctx.source_field;
        let key_expr = ctx.key_expr;
        let work_diag = ctx.work_diag;
        let cancel = ctx.cancel;
        let len = source_array.len();
        if len == 0 {
            return Ok(());
        }
        if let Some(diag) = work_diag {
            diag.full_string_fallback_rows.add(len);
        }
        let masked_source = apply_ancestor_mask_if_needed(source_array, ancestor_mask)?;
        if let Some(expr) = key_expr {
            let schema = Arc::new(Schema::new(vec![Arc::clone(source_field)]));
            if self.derived_fp_keys.is_none()
                && self.keys.len() == 0
                && let Some(NativeKernel::PrefixDelimExtract(pattern)) =
                    detect_native_kernel(expr, &schema)
            {
                self.derived_fp_keys = Some(DerivedFpGroupKeys::new(pattern));
            }
            let masked_bytes = masked_source.get_array_memory_size();
            let has_extremum = self.has_extremum();
            let mut estimator = DerivedExprChunkEstimator::from_expr(expr.as_ref());
            let mut offset = 0_usize;

            while offset < len {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let sample_row_bytes =
                    arrow_slice_payload_bytes(masked_source.slice(offset, 1).as_ref());
                let mut chunk_len = estimator.suggested_chunk_rows(len - offset, sample_row_bytes);

                let (source_slice, slice_input_bytes, ext_scratch) =
                    if let Some((ref mut reservation, external_bytes)) = pre_admit {
                        loop {
                            let slice = masked_source.slice(offset, chunk_len);
                            let input_bytes = arrow_slice_payload_bytes(slice.as_ref());
                            let scratch = if has_extremum { input_bytes } else { 0 };
                            let (eval_est, est_row_bytes) =
                                estimator.estimate_before_eval(chunk_len, input_bytes);
                            let acc_growth_est = self.worst_case_growth_bytes_for_lengths(
                                chunk_len,
                                std::iter::repeat_n(est_row_bytes, chunk_len),
                            );
                            let pre_target = external_bytes
                                .saturating_add(self.allocated_bytes())
                                .saturating_add(masked_bytes)
                                .saturating_add(eval_est)
                                .saturating_add(acc_growth_est)
                                .saturating_add(scratch);
                            match reservation.sync(pre_target) {
                                Ok(()) => break (slice, input_bytes, scratch),
                                Err(_) if chunk_len > 1 => {
                                    chunk_len = (chunk_len / 2).max(1);
                                }
                                Err(err) => return Err(err),
                            }
                        }
                    } else {
                        let slice = masked_source.slice(offset, chunk_len);
                        let input_bytes = arrow_slice_payload_bytes(slice.as_ref());
                        let scratch = if has_extremum { input_bytes } else { 0 };
                        (slice, input_bytes, scratch)
                    };

                let batch =
                    RecordBatch::try_new(Arc::clone(&schema), vec![Arc::clone(&source_slice)])?;
                let evaluated = expr.evaluate(&batch)?.into_array(chunk_len)?;
                let eval_bytes = evaluated.get_array_memory_size();
                estimator.record_chunk(chunk_len, slice_input_bytes, eval_bytes);

                if let Some((ref mut reservation, external_bytes)) = pre_admit {
                    let post_target = external_bytes
                        .saturating_add(self.allocated_bytes())
                        .saturating_add(masked_bytes)
                        .saturating_add(eval_bytes)
                        .saturating_add(self.estimate_arrow_growth(&evaluated))
                        .saturating_add(ext_scratch);
                    reservation.sync(post_target)?;
                }

                self.intern_fallback_rows(evaluated.as_ref(), source_slice.as_ref())?;
                drop(evaluated);
                drop(batch);
                if let Some((ref mut reservation, external_bytes)) = pre_admit {
                    reservation.sync(
                        external_bytes
                            .saturating_add(self.allocated_bytes())
                            .saturating_add(masked_bytes),
                    )?;
                }
                offset += chunk_len;
            }
            return Ok(());
        }

        self.intern_fallback_rows(masked_source.as_ref(), masked_source.as_ref())
    }

    /// Interns one derived `Fp128` group entry from `src_dfp` at `src_gid`
    /// into `self.derived_fp_keys`, forwarding any pre-materialized compact
    /// representative and remapping dictionary slots through `remap_slot`.
    ///
    /// # Errors
    ///
    /// Propagates dictionary resolution errors on hash collision verification.
    fn intern_derived_fp_from(
        &mut self,
        src_dfp: &DerivedFpGroupKeys,
        src_gid: usize,
        resolve_scratch: &mut DerivedRepResolveScratch,
        allow_rep_arena_grow: bool,
        mut remap_slot: impl FnMut(u32, &mut DictRegistry) -> u32,
    ) -> DataFusionResult<(usize, bool)> {
        match src_dfp.reps[src_gid] {
            DerivedFpRep::DictCode {
                slot: src_slot,
                code: rep_code,
            } => {
                let dst_slot = remap_slot(src_slot, &mut self.registry);
                let src_compact = src_dfp.compact_reps[src_gid];
                let src_bytes = src_dfp.cached_bytes_of(src_gid);
                self.derived_fp_keys
                    .as_mut()
                    .expect("derived_fp_keys initialized")
                    .intern_rep_with_hint(
                        IncomingDerivedRep {
                            fp: src_dfp.fps[src_gid],
                            rep: DerivedFpRep::DictCode {
                                slot: dst_slot,
                                code: rep_code,
                            },
                            compact: src_compact,
                            bytes: src_bytes,
                        },
                        &self.registry,
                        resolve_scratch,
                        allow_rep_arena_grow,
                    )
            }
            DerivedFpRep::Owned { offset, len } => self
                .derived_fp_keys
                .as_mut()
                .expect("derived_fp_keys initialized")
                .intern_owned_fp_with_scratch(
                    src_dfp.fps[src_gid],
                    src_dfp.owned_slice(offset, len),
                    &self.registry,
                    resolve_scratch,
                    allow_rep_arena_grow,
                ),
            DerivedFpRep::Null => Ok(self
                .derived_fp_keys
                .as_mut()
                .expect("derived_fp_keys initialized")
                .intern_null()),
        }
    }

    /// Folds count, length, and optional extremum lanes from `src` at `src_gid`
    /// into `self` at `group_id`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if extremum comparison encounters
    /// an out-of-bounds deferred dictionary code.
    fn merge_group_lanes_from(
        &mut self,
        group_id: usize,
        src: &Self,
        src_gid: usize,
        needs_extremum: bool,
        remap_slot: impl FnMut(u32, &mut DictRegistry) -> u32,
    ) -> DataFusionResult<()> {
        for (dst_lane, src_lane) in self.count_lanes.iter_mut().zip(src.count_lanes.iter()) {
            dst_lane[group_id] = dst_lane[group_id].saturating_add(src_lane[src_gid]);
        }
        if self.has_length_agg() {
            self.merge_group_lengths_from(group_id, src, src_gid);
        }
        if needs_extremum {
            self.merge_group_extremums_from(group_id, src, src_gid, remap_slot)?;
        }
        Ok(())
    }

    /// Merges another file's [`DictGroupAccumulator`] into `self` by cross-file
    /// key identity (`64-bit hash + exact byte equality`), reusing precomputed
    /// 64-bit hashes from [`GroupKeyTable`] without re-hashing strings and
    /// remapping pinned dictionary slots for both zero-copy [`GroupKey::DictStr`]
    /// keys and deferred `MIN`/`MAX` extremums without copying dictionary bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a deferred dictionary code is
    /// out of bounds.
    pub(crate) fn merge_from(&mut self, other: Self) -> DataFusionResult<()> {
        let needs_extremum = self.has_extremum();
        let mut slot_remap: Vec<Option<u32>> = vec![None; other.registry.dicts().len()];

        if let Some(ref other_dfp) = other.derived_fp_keys {
            if self.derived_fp_keys.is_none() {
                self.derived_fp_keys = Some(DerivedFpGroupKeys::with_capacity(
                    other_dfp.pattern,
                    other_dfp.len(),
                ));
            }
            let mut resolve_scratch = DerivedRepResolveScratch::default();
            for src_gid in 0..other_dfp.len() {
                let (group_id, is_new) = self.intern_derived_fp_from(
                    other_dfp,
                    src_gid,
                    &mut resolve_scratch,
                    true,
                    |src_slot, dst_reg| {
                        *slot_remap[src_slot as usize].get_or_insert_with(|| {
                            dst_reg.register(other.registry.get(src_slot).clone())
                        })
                    },
                )?;
                if is_new {
                    self.push_new_group();
                }
                self.merge_group_lanes_from(
                    group_id,
                    &other,
                    src_gid,
                    needs_extremum,
                    |src_slot, dst_reg| {
                        *slot_remap[src_slot as usize].get_or_insert_with(|| {
                            dst_reg.register(other.registry.get(src_slot).clone())
                        })
                    },
                )?;
            }
            return Ok(());
        }

        let other_len = other.keys.len();
        for src_gid in 0..other_len {
            let other_key = other.keys.keys()[src_gid];
            let other_hash = other.keys.hashes()[src_gid];
            let (group_id, is_new) = self.keys.intern_from_other(
                other_key,
                other_hash,
                other.keys.arena(),
                &other.registry,
                &mut self.registry,
                |src_slot, dst_reg| {
                    *slot_remap[src_slot as usize].get_or_insert_with(|| {
                        dst_reg.register(other.registry.get(src_slot).clone())
                    })
                },
            );
            if is_new {
                self.push_new_group();
            }
            self.merge_group_lanes_from(
                group_id,
                &other,
                src_gid,
                needs_extremum,
                |src_slot, dst_reg| {
                    *slot_remap[src_slot as usize].get_or_insert_with(|| {
                        dst_reg.register(other.registry.get(src_slot).clone())
                    })
                },
            )?;
        }
        Ok(())
    }

    /// Merges a radix-partitioned slice of `(source_idx, group_idx)` entries
    /// from `sources` into `self`, reusing precomputed 64-bit hashes without
    /// re-hashing any string or scalar key.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a deferred dictionary code is
    /// out of bounds.
    #[cfg(test)]
    pub(crate) fn merge_selected_from(
        &mut self,
        sources: &[Self],
        selected: &[(u32, u32)],
    ) -> DataFusionResult<()> {
        let mut remap_scratch = MergeSlotRemapScratch::default();
        remap_scratch.prepare(sources);
        self.merge_selected_from_cancellable_with_scratch(
            sources,
            selected,
            &mut remap_scratch,
            None,
        )
    }

    /// Merges selected `(source_idx, group_idx)` entries from derived-`Fp128`
    /// accumulators into `self` with 16-ahead software prefetching and reusable
    /// front-coded resolution scratch.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or
    /// [`DataFusionError::Internal`] if a source lacks `derived_fp_keys` or
    /// references an out-of-bounds dictionary code.
    fn merge_selected_derived_fp(
        &mut self,
        sources: &[Self],
        selected: &[(u32, u32)],
        needs_extremum: bool,
        remap_scratch: &mut MergeSlotRemapScratch,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let sel_len = selected.len();
        let mut resolve_scratch = DerivedRepResolveScratch::default();
        for (idx, &(src_idx_u32, grp_idx_u32)) in selected.iter().enumerate() {
            if (idx & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if idx + 2 * PREFETCH_AHEAD < sel_len {
                prefetch_slice_element(selected, idx + 2 * PREFETCH_AHEAD);
                let (pf2_src_u32, pf2_grp_u32) = selected[idx + 2 * PREFETCH_AHEAD];
                if let Some(pf2_dfp) = sources[pf2_src_u32 as usize].derived_fp_keys.as_ref() {
                    let pf2_grp = pf2_grp_u32 as usize;
                    prefetch_slice_element(&pf2_dfp.fps, pf2_grp);
                    prefetch_slice_element(&pf2_dfp.reps, pf2_grp);
                    prefetch_slice_element(&pf2_dfp.compact_reps, pf2_grp);
                }
            }
            if idx + PREFETCH_AHEAD < sel_len
                && let Some(dst_dfp) = self.derived_fp_keys.as_ref()
            {
                let (pf_src_u32, pf_grp_u32) = selected[idx + PREFETCH_AHEAD];
                if let Some(pf_dfp) = sources[pf_src_u32 as usize].derived_fp_keys.as_ref() {
                    dst_dfp.prefetch(pf_dfp.fps[pf_grp_u32 as usize][0]);
                }
            }
            let src_idx = src_idx_u32 as usize;
            let grp_idx = grp_idx_u32 as usize;
            let src = &sources[src_idx];
            let src_dfp = src.derived_fp_keys.as_ref().ok_or_else(|| {
                DataFusionError::Internal(
                    "mixed derived_fp_keys and generic keys in radix merge".to_owned(),
                )
            })?;
            let (group_id, is_new) = self.intern_derived_fp_from(
                src_dfp,
                grp_idx,
                &mut resolve_scratch,
                true,
                |src_slot, dst_reg| {
                    remap_scratch.get_or_insert(src_idx, src_slot, || {
                        dst_reg.register(src.registry.get(src_slot).clone())
                    })
                },
            )?;
            if is_new {
                self.push_new_group();
            }
            self.merge_group_lanes_from(
                group_id,
                src,
                grp_idx,
                needs_extremum,
                |src_slot, dst_reg| {
                    remap_scratch.get_or_insert(src_idx, src_slot, || {
                        dst_reg.register(src.registry.get(src_slot).clone())
                    })
                },
            )?;
        }
        Ok(())
    }

    /// Merges a radix-partitioned slice of `(source_idx, group_idx)` entries
    /// from `sources` into `self`, reusing precomputed 64-bit hashes with
    /// 16-ahead software pipelining (`prefetch_slice_element` +
    /// [`GroupKeyTable::prefetch`]), zero-copy dictionary key remapping via
    /// the caller's reusable [`MergeSlotRemapScratch`], and cooperative
    /// cancellation polling every 4,096 entries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered, or
    /// [`DataFusionError::Internal`] if a deferred dictionary code is out of
    /// bounds.
    pub(crate) fn merge_selected_from_cancellable_with_scratch(
        &mut self,
        sources: &[Self],
        selected: &[(u32, u32)],
        remap_scratch: &mut MergeSlotRemapScratch,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let needs_extremum = self.has_extremum();
        if !remap_scratch.is_empty() {
            remap_scratch.begin_partition();
        }

        if let Some(pattern) = sources
            .iter()
            .find_map(|s| s.derived_fp_keys.as_ref().map(|d| d.pattern))
        {
            if self.derived_fp_keys.is_none() {
                self.derived_fp_keys =
                    Some(DerivedFpGroupKeys::with_capacity(pattern, selected.len()));
            }
            return self.merge_selected_derived_fp(
                sources,
                selected,
                needs_extremum,
                remap_scratch,
                cancel,
            );
        }

        let sel_len = selected.len();
        for (idx, &(src_idx_u32, grp_idx_u32)) in selected.iter().enumerate() {
            if (idx & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            // Stage 1 (2 * PREFETCH_AHEAD): prefetch upcoming `(src, grp)` pair
            // and its source key/hash metadata.
            if idx + 2 * PREFETCH_AHEAD < sel_len {
                prefetch_slice_element(selected, idx + 2 * PREFETCH_AHEAD);
                let (pf2_src_u32, pf2_grp_u32) = selected[idx + 2 * PREFETCH_AHEAD];
                let pf2_src = &sources[pf2_src_u32 as usize];
                let pf2_grp = pf2_grp_u32 as usize;
                prefetch_slice_element(pf2_src.keys.hashes(), pf2_grp);
                prefetch_slice_element(pf2_src.keys.keys(), pf2_grp);
            }
            // Stage 2 (PREFETCH_AHEAD): prefetch destination `FlatTagTable`
            // tag group + slot using the now-warm source hash.
            if idx + PREFETCH_AHEAD < sel_len {
                let (pf_src_u32, pf_grp_u32) = selected[idx + PREFETCH_AHEAD];
                let pf_src = &sources[pf_src_u32 as usize];
                let pf_grp = pf_grp_u32 as usize;
                let pf_hash = pf_src.keys.hashes()[pf_grp];
                self.keys.prefetch(pf_hash);
            }

            let src_idx = src_idx_u32 as usize;
            let grp_idx = grp_idx_u32 as usize;
            let src = &sources[src_idx];
            let key = src.keys.keys()[grp_idx];
            let hash = src.keys.hashes()[grp_idx];
            let (group_id, is_new) = self.keys.intern_from_other(
                key,
                hash,
                src.keys.arena(),
                &src.registry,
                &mut self.registry,
                |src_slot, dst_reg| {
                    remap_scratch.get_or_insert(src_idx, src_slot, || {
                        dst_reg.register(src.registry.get(src_slot).clone())
                    })
                },
            );
            if is_new {
                self.push_new_group();
            }
            self.merge_group_lanes_from(
                group_id,
                src,
                grp_idx,
                needs_extremum,
                |src_slot, dst_reg| {
                    remap_scratch.get_or_insert(src_idx, src_slot, || {
                        dst_reg.register(src.registry.get(src_slot).clone())
                    })
                },
            )?;
        }
        Ok(())
    }

    /// Folds length-derived aggregate lanes of `src` at `src_gid` into `self`
    /// at `group_id`.
    #[inline]
    fn merge_group_lengths_from(&mut self, group_id: usize, src: &Self, src_gid: usize) {
        for (dst_lane, src_lane) in self.len_sum_lanes.iter_mut().zip(src.len_sum_lanes.iter()) {
            let dst = &mut dst_lane[group_id];
            let s = src_lane[src_gid];
            dst.sum = dst.sum.saturating_add(s.sum);
            dst.count = dst.count.saturating_add(s.count);
        }
        if !self.len_minmax_lanes.is_empty() {
            for (agg_idx, kind) in self.aggs.iter().enumerate() {
                let AggLaneSlot::LenMinMax(lane_idx) = self.agg_slots[agg_idx] else {
                    continue;
                };
                let src_val = src.len_minmax_lanes[lane_idx][src_gid];
                if src_val == LEN_MINMAX_EMPTY {
                    continue;
                }
                let is_min = matches!(kind, DictGroupAggKind::MinLengthSameCol { .. });
                let dst_val = &mut self.len_minmax_lanes[lane_idx][group_id];
                if *dst_val == LEN_MINMAX_EMPTY
                    || (is_min && src_val < *dst_val)
                    || (!is_min && src_val > *dst_val)
                {
                    *dst_val = src_val;
                }
            }
        }
    }

    /// Folds extremum lanes of `src` at `src_gid` into `self` at `group_id`,
    /// lazily remapping deferred dictionary slots and updating
    /// [`Self::owned_extremum_bytes`] in `O(1)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a deferred dictionary code is
    /// out of bounds during extremum comparison.
    fn merge_group_extremums_from(
        &mut self,
        group_id: usize,
        src: &Self,
        src_gid: usize,
        mut remap_slot: impl FnMut(u32, &mut DictRegistry) -> u32,
    ) -> DataFusionResult<()> {
        for (agg_idx, kind) in self.aggs.iter().enumerate() {
            let AggLaneSlot::Extremum(lane_idx) = self.agg_slots[agg_idx] else {
                continue;
            };
            let is_min = match kind {
                DictGroupAggKind::MinSameCol { .. } => true,
                DictGroupAggKind::MaxSameCol { .. } => false,
                _ => continue,
            };
            let remapped = match &src.extremum_lanes[lane_idx][src_gid] {
                DeferredStringExtremum::Empty => continue,
                DeferredStringExtremum::DictRef { dict_slot, code } => {
                    let new_slot = remap_slot(*dict_slot, &mut self.registry);
                    DeferredStringExtremum::DictRef {
                        dict_slot: new_slot,
                        code: *code,
                    }
                }
                DeferredStringExtremum::Owned(bytes) => {
                    DeferredStringExtremum::Owned(bytes.clone())
                }
            };
            let dst = &mut self.extremum_lanes[lane_idx][group_id];
            let before = dst.allocated_bytes();
            dst.merge_from(remapped, &self.registry, is_min)?;
            let after = dst.allocated_bytes();
            self.owned_extremum_bytes = self
                .owned_extremum_bytes
                .saturating_sub(before)
                .saturating_add(after);
        }
        Ok(())
    }

    /// Estimates exact upper-bound heap bytes `(compact_est, payload_bytes)`
    /// for a compact Top-K destination holding `winners`.
    #[must_use]
    fn estimate_compact_top_k_bytes(&self, winners: &[(usize, usize)]) -> (usize, usize) {
        let w = winners.len();
        let needs_extremum = self.has_extremum();
        let has_dicts = !self.registry.is_empty();
        let mut regular_payload_bytes = 0_usize;
        let mut regular_count = 0_usize;
        let mut max_regular_len = 0_usize;
        let mut oversized_bytes = 0_usize;
        let mut oversized_count = 0_usize;
        let mut owned_ext_bytes = 0_usize;
        let mut owned_derived_bytes = 0_usize;
        let mut rep_derived_bytes = 0_usize;
        for &(_, g) in winners {
            if let Some(ref dfp) = self.derived_fp_keys {
                match dfp.reps[g] {
                    DerivedFpRep::Owned { len, .. } => {
                        owned_derived_bytes = owned_derived_bytes.saturating_add(len as usize);
                    }
                    DerivedFpRep::DictCode { .. } => {
                        rep_derived_bytes =
                            rep_derived_bytes.saturating_add(dfp.compact_reps[g].exact_arena_len());
                    }
                    DerivedFpRep::Null => {}
                }
            } else {
                let key_bytes = self.out_of_line_key_bytes_at(g);
                if key_bytes > 0 {
                    if key_bytes > STRING_ARENA_SLAB_BYTES {
                        oversized_bytes = oversized_bytes.saturating_add(key_bytes);
                        oversized_count = oversized_count.saturating_add(1);
                    } else {
                        regular_payload_bytes = regular_payload_bytes.saturating_add(key_bytes);
                        regular_count = regular_count.saturating_add(1);
                        max_regular_len = max_regular_len.max(key_bytes);
                    }
                }
            }
            if needs_extremum {
                for lane in &self.extremum_lanes {
                    owned_ext_bytes = owned_ext_bytes.saturating_add(lane[g].allocated_bytes());
                }
            }
        }
        let payload_bytes = regular_payload_bytes.saturating_add(oversized_bytes);
        let table_meta = if self.derived_fp_keys.is_some() {
            DerivedFpGroupKeys::estimate_growth_peak_bytes(w)
        } else {
            GroupKeyTable::estimate_table_bytes(w)
                .saturating_add(w.saturating_mul(size_of::<GroupKey>()))
                .saturating_add(w.saturating_mul(size_of::<u64>()))
        };
        let arena_est = if self.derived_fp_keys.is_some() {
            DerivedFpGroupKeys::estimate_fresh_owned_arena_peak_bytes(owned_derived_bytes)
                .saturating_add(DerivedFpGroupKeys::estimate_fresh_owned_arena_peak_bytes(
                    rep_derived_bytes,
                ))
        } else {
            StringArena::estimate_fresh_slab_bytes(
                regular_payload_bytes,
                regular_count,
                max_regular_len,
                oversized_bytes,
                oversized_count,
            )
        };
        let lane_bytes = w
            .saturating_mul(self.count_lanes.len())
            .saturating_mul(size_of::<u64>())
            .saturating_add(
                w.saturating_mul(self.extremum_lanes.len())
                    .saturating_mul(size_of::<DeferredStringExtremum>()),
            )
            .saturating_add(
                w.saturating_mul(self.len_sum_lanes.len())
                    .saturating_mul(size_of::<LengthSumCount>()),
            )
            .saturating_add(
                w.saturating_mul(self.len_minmax_lanes.len())
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(owned_ext_bytes);
        let registry_bytes = if has_dicts {
            let total_dicts = self.registry.dicts().len();
            let max_referenced = total_dicts.min(w.saturating_mul(1 + self.extremum_lanes.len()));
            DictRegistry::estimate_bytes(max_referenced)
                .saturating_add(self.registry.varbinview_bytes())
                .saturating_add(total_dicts.saturating_mul(size_of::<Option<u32>>()))
        } else {
            0
        };
        let compact_est = table_meta
            .saturating_add(arena_est)
            .saturating_add(lane_bytes)
            .saturating_add(registry_bytes);
        (compact_est, payload_bytes)
    }

    /// Copies one winning group `src_gid` from `self` into `compact`, lazily
    /// remapping dictionary slots through `lazy_remap`.
    ///
    /// # Errors
    ///
    /// Propagates dictionary resolution errors on derived-key hash verification.
    fn copy_group_into_compact(
        &self,
        compact: &mut Self,
        src_gid: usize,
        needs_extremum: bool,
        lazy_remap: &mut [Option<u32>],
        resolve_scratch: &mut DerivedRepResolveScratch,
    ) -> DataFusionResult<()> {
        let (dst_gid, is_new) = if let Some(ref src_dfp) = self.derived_fp_keys {
            compact.intern_derived_fp_from(
                src_dfp,
                src_gid,
                resolve_scratch,
                true,
                |src_slot, dst_reg| {
                    *lazy_remap[src_slot as usize].get_or_insert_with(|| {
                        dst_reg.register(self.registry.get(src_slot).clone())
                    })
                },
            )?
        } else {
            let key = self.keys.keys()[src_gid];
            let hash = self.keys.hashes()[src_gid];
            compact.keys.intern_from_other(
                key,
                hash,
                self.keys.arena(),
                &self.registry,
                &mut compact.registry,
                |src_slot, dst_reg| {
                    *lazy_remap[src_slot as usize].get_or_insert_with(|| {
                        dst_reg.register(self.registry.get(src_slot).clone())
                    })
                },
            )
        };
        if is_new {
            compact.push_new_group();
        }
        for (dst_lane, src_lane) in compact.count_lanes.iter_mut().zip(self.count_lanes.iter()) {
            dst_lane[dst_gid] = src_lane[src_gid];
        }
        for (dst_lane, src_lane) in compact
            .len_sum_lanes
            .iter_mut()
            .zip(self.len_sum_lanes.iter())
        {
            dst_lane[dst_gid] = src_lane[src_gid];
        }
        for (dst_lane, src_lane) in compact
            .len_minmax_lanes
            .iter_mut()
            .zip(self.len_minmax_lanes.iter())
        {
            dst_lane[dst_gid] = src_lane[src_gid];
        }
        if needs_extremum {
            for (dst_lane, src_lane) in compact
                .extremum_lanes
                .iter_mut()
                .zip(self.extremum_lanes.iter())
            {
                let copied = match &src_lane[src_gid] {
                    DeferredStringExtremum::Empty => DeferredStringExtremum::Empty,
                    DeferredStringExtremum::DictRef { dict_slot, code } => {
                        let new_slot = *lazy_remap[*dict_slot as usize].get_or_insert_with(|| {
                            compact
                                .registry
                                .register(self.registry.get(*dict_slot).clone())
                        });
                        DeferredStringExtremum::DictRef {
                            dict_slot: new_slot,
                            code: *code,
                        }
                    }
                    DeferredStringExtremum::Owned(bytes) => {
                        let owned = DeferredStringExtremum::Owned(bytes.clone());
                        compact.owned_extremum_bytes = compact
                            .owned_extremum_bytes
                            .saturating_add(owned.allocated_bytes());
                        owned
                    }
                };
                dst_lane[dst_gid] = copied;
            }
        }
        Ok(())
    }

    /// Selects the exact `<= spec.limit` winning groups from `self` and copies
    /// ONLY those winners (and any dictionaries referenced by their deferred
    /// extremums or zero-copy dictionary keys) into a tiny compact
    /// [`DictGroupAccumulator`], admitting and reconciling `compact`'s memory
    /// exclusively on `compact_res` (zero uncharged gap and zero 2x
    /// double-charge against the caller's reservation for `self`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` or
    /// `compact_res` rejects the Top-K selection heap or compact destination
    /// pre-admission, or [`DataFusionError::Internal`] if `spec.count_agg_idx`
    /// is not a `COUNT` aggregate.
    pub(crate) fn compact_to_top_k(
        &self,
        spec: DictTopKSpec,
        having_count_floor: Option<DictHavingCountFloor>,
        pool: Option<&Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
        compact_res: &mut crate::oracle::fused::memory::FusedReservation,
    ) -> DataFusionResult<Self> {
        if !self.supports_top_k(spec) {
            return Err(DataFusionError::Internal(format!(
                "compact_to_top_k count_agg_idx={} is not a COUNT aggregate",
                spec.count_agg_idx
            )));
        }
        let single = std::slice::from_ref(self);
        let winners = Self::select_top_k_from_partitions(single, spec, having_count_floor, pool)?;
        if winners.is_empty() {
            return Ok(Self::new(&self.aggs));
        }

        let w = winners.len();
        let needs_extremum = self.has_extremum();
        let has_dicts = !self.registry.is_empty();
        let (compact_est, payload_bytes) = self.estimate_compact_top_k_bytes(&winners);
        let winners_scratch = winners
            .capacity()
            .saturating_mul(size_of::<(usize, usize)>());
        compact_res.sync_exact(compact_est.saturating_add(winners_scratch))?;

        let mut compact = if let Some(ref src_dfp) = self.derived_fp_keys {
            let mut acc = Self::new(&self.aggs);
            acc.derived_fp_keys = Some(DerivedFpGroupKeys::new(src_dfp.pattern));
            acc
        } else {
            Self::with_capacity_and_arena(&self.aggs, w, payload_bytes)
        };
        let mut lazy_remap: Vec<Option<u32>> = if has_dicts {
            vec![None; self.registry.dicts().len()]
        } else {
            Vec::new()
        };

        let mut resolve_scratch = DerivedRepResolveScratch::default();
        for &(_, src_gid) in &winners {
            self.copy_group_into_compact(
                &mut compact,
                src_gid,
                needs_extremum,
                &mut lazy_remap,
                &mut resolve_scratch,
            )?;
        }
        drop(winners);
        drop(lazy_remap);
        compact_res.sync_exact(compact.allocated_bytes())?;
        Ok(compact)
    }
}

/// Applies `ancestor_mask` to `array` by nulling out masked rows so fallback
/// expression evaluation never sees ancestor-masked values.
fn apply_ancestor_mask_if_needed(
    array: &ArrayRef,
    ancestor_mask: Option<&Mask>,
) -> DataFusionResult<ArrayRef> {
    let Some(mask) = ancestor_mask else {
        return Ok(Arc::clone(array));
    };
    match mask {
        Mask::AllTrue(_) => Ok(Arc::clone(array)),
        Mask::AllFalse(len) => Ok(new_null_array(array.data_type(), *len)),
        Mask::Values(vals) => {
            let bools: Vec<bool> = (0..array.len()).map(|i| vals.value(i)).collect();
            let keep = arrow::array::BooleanArray::from(bools);
            let nulls = new_null_array(array.data_type(), array.len());
            arrow::compute::kernels::zip::zip(&keep, array, &nulls)
                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
        }
    }
}

/// Reads an optional byte slice at `row` from an Arrow UTF-8 or binary array.
fn read_arrow_opt_bytes(array: &dyn Array, row: usize) -> DataFusionResult<Option<&[u8]>> {
    if array.is_null(row) {
        return Ok(None);
    }
    match array.data_type() {
        DataType::Utf8 => Ok(Some(
            array
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| DataFusionError::Internal("expected StringArray".to_owned()))?
                .value(row)
                .as_bytes(),
        )),
        DataType::Utf8View => Ok(Some(
            array
                .as_any()
                .downcast_ref::<StringViewArray>()
                .ok_or_else(|| DataFusionError::Internal("expected StringViewArray".to_owned()))?
                .value(row)
                .as_bytes(),
        )),
        DataType::LargeUtf8 => Ok(Some(
            array
                .as_any()
                .downcast_ref::<LargeStringArray>()
                .ok_or_else(|| DataFusionError::Internal("expected LargeStringArray".to_owned()))?
                .value(row)
                .as_bytes(),
        )),
        DataType::Binary => Ok(Some(
            array
                .as_any()
                .downcast_ref::<BinaryArray>()
                .ok_or_else(|| DataFusionError::Internal("expected BinaryArray".to_owned()))?
                .value(row),
        )),
        DataType::BinaryView => Ok(Some(
            array
                .as_any()
                .downcast_ref::<BinaryViewArray>()
                .ok_or_else(|| DataFusionError::Internal("expected BinaryViewArray".to_owned()))?
                .value(row),
        )),
        DataType::LargeBinary => Ok(Some(
            array
                .as_any()
                .downcast_ref::<LargeBinaryArray>()
                .ok_or_else(|| DataFusionError::Internal("expected LargeBinaryArray".to_owned()))?
                .value(row),
        )),
        other => Err(DataFusionError::NotImplemented(format!(
            "unsupported fallback string source type: {other:?}"
        ))),
    }
}
