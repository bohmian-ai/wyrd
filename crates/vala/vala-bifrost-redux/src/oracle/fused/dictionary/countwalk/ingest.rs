#[cfg(test)]
use super::DictWorkDiagnosticCounts;
use super::{
    AggLaneSlot, Arc, Array, ArrayRef, BinaryArray, BinaryBuilder, BinaryViewArray,
    BinaryViewBuilder, BooleanArray, CachedPrefixDelimDict, CancellationToken, DataFusionError,
    DataFusionResult, DataType, Date32Array, Date64Array, DerivedExprChunkEstimator,
    DerivedFpGroupKeys, DerivedFpRep, DictGroupAccumulator, DictGroupAggKind, DictValuesSlice,
    FieldRef, Float32Array, Float64Array, FusedReservation, GroupKey, Int8Array, Int16Array,
    Int32Array, Int64Array, LEN_MINMAX_EMPTY, LargeBinaryArray, LargeBinaryBuilder,
    LargeStringArray, LargeStringBuilder, LengthMetric, NATIVE_DERIVED_CHUNK_CODES,
    NATIVE_DERIVED_RUN_BATCH, NativeKernel, PREFETCH_AHEAD, PendingDerivedRun, PhysicalExpr,
    PrefixDelimPattern, RADIX_CANCEL_POLL_MASK, RecordBatch, Schema, SliceCodeCounter, StringArray,
    StringBuilder, StringViewArray, StringViewBuilder, TimeUnit, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
    UInt16Array, UInt32Array, UInt64Array, detect_native_kernel, extract_prefix_delim_bytes,
    new_null_array, prefetch_slice_element, utf8_char_len,
};

/// Compares exact derived bytes of two dictionary codes within `dict_slice`
/// under `pattern`, returning `true` immediately when `code_a == code_b` so
/// forced 128-bit fingerprint collisions can never coalesce distinct derived
/// values into one run.
///
/// # Errors
///
/// Propagates dictionary lookup or front-coded resolution errors.
fn dict_codes_equal_derived_bytes(
    dict_slice: &DictValuesSlice,
    code_a: u32,
    code_b: u32,
    pattern: PrefixDelimPattern,
    check_tail_newline: bool,
    fp_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
) -> DataFusionResult<bool> {
    if code_a == code_b {
        return Ok(true);
    }
    if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
        let mut scratch_a = fp_entry.resolution_scratch();
        let scratch_b = fp_scratch.get_or_insert_with(|| fp_entry.resolution_scratch());
        fp_entry.with_resolved_entry_bytes(code_a, &mut scratch_a, |opt_a| {
            let Some(bytes_a) = opt_a else {
                return Ok(false);
            };
            let (der_a, _) = extract_prefix_delim_bytes(bytes_a, pattern, check_tail_newline);
            fp_entry.with_resolved_entry_bytes(code_b, scratch_b, |opt_b| {
                Ok(opt_b.is_some_and(|bytes_b| {
                    extract_prefix_delim_bytes(bytes_b, pattern, check_tail_newline).0 == der_a
                }))
            })?
        })?
    } else {
        let Some(orig_a) = dict_slice.get_opt_bytes(code_a)? else {
            return Ok(false);
        };
        let Some(orig_b) = dict_slice.get_opt_bytes(code_b)? else {
            return Ok(false);
        };
        Ok(
            extract_prefix_delim_bytes(orig_a, pattern, check_tail_newline).0
                == extract_prefix_delim_bytes(orig_b, pattern, check_tail_newline).0,
        )
    }
}

impl DictGroupAccumulator {
    /// Pass 2 live-code countwalk: walks live codes adaptively in dense
    /// dictionary order (when `counter.is_dense()`) or sparse `touched` order,
    /// collapsing adjacent equal derived-expression keys when `key_expr` is
    /// present and storing zero-copy [`GroupKey::DictStr`] handles via a
    /// 16-ahead software-pipelined prefetch ring when grouping directly on the
    /// dictionary column.
    ///
    /// Any live code pointing to a `NULL` dictionary entry folds into
    /// `null_count` so `NULL` rows follow exact SQL semantics.
    ///
    /// # Errors
    ///
    /// Propagates any expression evaluation error on live codes (preserving
    /// exact DataFusion fallible-expression semantics) or UTF-8/bounds errors.
    #[cfg(test)]
    pub(crate) fn consume_live_codes(
        &mut self,
        dict_slice: DictValuesSlice,
        counter: &SliceCodeCounter,
        source_field: &FieldRef,
        key_expr: Option<&Arc<dyn PhysicalExpr>>,
        work_diag: Option<&DictWorkDiagnosticCounts>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let ctx = super::super::DictFlushCtx {
            source_field,
            key_expr,
            work_diag,
            cancel,
        };
        self.consume_live_codes_with_reservation(dict_slice, counter, &ctx, None)
    }

    /// Collects non-null live dictionary codes from `counter` into a newly
    /// allocated `Vec<u32>` pre-admitted against `pre_admit`, returning
    /// `(valid_touched, dict_null_count)` without copying string bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pre_admit` rejects
    /// `valid_touched`, [`DataFusionError::Execution`] on cancellation, or
    /// propagates dictionary validity lookup errors.
    fn collect_valid_live_codes(
        &self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        dense: bool,
        cancel: Option<&CancellationToken>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<(Vec<u32>, u64)> {
        let live_count = counter.live_code_count();
        if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
            reservation.sync(
                (*external_bytes)
                    .saturating_add(live_count.saturating_mul(size_of::<u32>()))
                    .saturating_add(self.allocated_bytes()),
            )?;
        }
        let mut valid_touched: Vec<u32> = Vec::with_capacity(live_count);
        let valid_touched_bytes = valid_touched.capacity().saturating_mul(size_of::<u32>());
        if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
            reservation.sync(
                (*external_bytes)
                    .saturating_add(valid_touched_bytes)
                    .saturating_add(self.allocated_bytes()),
            )?;
        }
        let mut dict_nulls = 0_u64;
        if dense {
            for (idx, &cnt) in counter.counts().iter().enumerate() {
                if (idx & RADIX_CANCEL_POLL_MASK) == 0
                    && cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if cnt == 0 {
                    continue;
                }
                let code = u32::try_from(idx).expect("dictionary code fits in u32");
                if dict_slice.is_valid(code)? {
                    valid_touched.push(code);
                } else {
                    dict_nulls = dict_nulls.saturating_add(u64::from(cnt));
                }
            }
        } else {
            for (idx, &code) in counter.touched().iter().enumerate() {
                if (idx & RADIX_CANCEL_POLL_MASK) == 0
                    && cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if dict_slice.is_valid(code)? {
                    valid_touched.push(code);
                } else {
                    dict_nulls = dict_nulls.saturating_add(counter.count_of(code));
                }
            }
        }
        Ok((valid_touched, dict_nulls))
    }

    /// Applies one collapsed code run's count, length, and deferred extremum
    /// updates to `group_id`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates dictionary extremum comparison errors.
    fn apply_code_run(
        &mut self,
        group_id: usize,
        is_new: bool,
        run: &CodeRunAccum,
        active_dict_slot: Option<u32>,
        run_codes: &[u32],
        is_sorted_and_cancel: (bool, Option<&CancellationToken>),
    ) -> DataFusionResult<()> {
        if is_new {
            self.push_new_group();
        }
        for lane in &mut self.count_lanes {
            lane[group_id] = lane[group_id].saturating_add(run.count);
        }
        if self.has_length_agg() {
            self.fold_length_run(
                group_id,
                run.count,
                (run.byte_sum, run.byte_min, run.byte_max),
                (run.char_sum, run.char_min, run.char_max),
            );
        }
        if let Some(slot) = active_dict_slot {
            let (is_sorted, cancel) = is_sorted_and_cancel;
            if is_sorted {
                self.update_extremums_from_dict_code(group_id, Some(slot), run.min_code)?;
                if run.max_code != run.min_code {
                    self.update_extremums_from_dict_code(group_id, Some(slot), run.max_code)?;
                }
            } else {
                for (ext_idx, &c) in run_codes.iter().enumerate() {
                    if (ext_idx & RADIX_CANCEL_POLL_MASK) == 0
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    self.update_extremums_from_dict_code(group_id, Some(slot), c)?;
                }
            }
        }
        Ok(())
    }

    /// Pre-admits one generic derived-expression chunk starting at `offset` in
    /// `valid_touched`, halving `chunk_len` down to `1` when pool headroom is
    /// tight. Returns `(chunk_codes, chunk_input_bytes)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if even a 1-row chunk
    /// exceeds the pool or propagates dictionary lookup errors.
    fn pre_admit_generic_expr_chunk<'a>(
        &self,
        dict_slice: &DictValuesSlice,
        remaining_codes: &'a [u32],
        estimator: &DerivedExprChunkEstimator,
        extra_bytes: usize,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<(&'a [u32], usize)> {
        let sample_row_bytes = dict_slice
            .get_opt_bytes(remaining_codes[0])?
            .map_or(0, <[u8]>::len);
        let mut chunk_len = estimator.suggested_chunk_rows(remaining_codes.len(), sample_row_bytes);

        let Some((reservation, external_bytes)) = pre_admit.as_mut() else {
            let codes = &remaining_codes[..chunk_len];
            let input_bytes = sum_dict_codes_bytes(dict_slice, codes)?;
            return Ok((codes, input_bytes));
        };
        loop {
            let codes = &remaining_codes[..chunk_len];
            let input_bytes = sum_dict_codes_bytes(dict_slice, codes)?;
            let compact_est = input_bytes.saturating_add(chunk_len.saturating_mul(20));
            let (eval_est, est_row_bytes) = estimator.estimate_before_eval(chunk_len, input_bytes);
            let acc_growth_est = self.worst_case_growth_bytes_for_lengths(
                chunk_len,
                std::iter::repeat_n(est_row_bytes, chunk_len),
            );
            let pre_target = (*external_bytes)
                .saturating_add(extra_bytes)
                .saturating_add(self.allocated_bytes())
                .saturating_add(compact_est)
                .saturating_add(eval_est)
                .saturating_add(acc_growth_est);
            match reservation.sync(pre_target) {
                Ok(()) => return Ok((codes, input_bytes)),
                Err(_) if chunk_len > 1 => {
                    chunk_len = (chunk_len / 2).max(1);
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Walks evaluated Arrow derived keys for `chunk_codes` with adjacent
    /// equal-key run collapse so consecutive codes mapping to the same derived
    /// key perform one hash-table intern and one lane fold.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates Arrow/dictionary errors.
    fn fold_evaluated_expr_chunk(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        chunk_codes: &[u32],
        eval_ref: &dyn Array,
        active_dict_slot: Option<u32>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let chunk_len = chunk_codes.len();
        let needs_len = self.has_length_agg();
        let is_sorted = dict_slice.is_sorted();
        let track_minmax = active_dict_slot.is_some() && is_sorted;

        let mut run_start = 0_usize;
        while run_start < chunk_len {
            if (run_start & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let first_code = chunk_codes[run_start];
            let first_freq = counter.count_of(first_code);
            let mut run = CodeRunAccum::start(first_code, first_freq);
            if needs_len {
                run.record_slice_lengths(
                    first_code,
                    first_freq,
                    dict_slice,
                    self.has_byte_len_agg,
                    self.has_char_len_agg,
                )?;
            }
            let mut next_idx = run_start + 1;
            while next_idx < chunk_len && arrow_values_equal(eval_ref, run_start, next_idx) {
                if (next_idx & RADIX_CANCEL_POLL_MASK) == 0
                    && cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if next_idx + PREFETCH_AHEAD < chunk_len {
                    prefetch_slice_element(chunk_codes, next_idx + PREFETCH_AHEAD);
                }
                let c = chunk_codes[next_idx];
                let freq = counter.count_of(c);
                run.record_code(c, freq, track_minmax);
                if needs_len {
                    run.record_slice_lengths(
                        c,
                        freq,
                        dict_slice,
                        self.has_byte_len_agg,
                        self.has_char_len_agg,
                    )?;
                }
                next_idx += 1;
            }
            if run_start + PREFETCH_AHEAD < chunk_len {
                prefetch_slice_element(chunk_codes, run_start + PREFETCH_AHEAD);
            }
            #[cfg(test)]
            {
                self.derived_key_interns = self.derived_key_interns.saturating_add(1);
            }
            let (group_id, is_new) =
                self.keys
                    .intern_arrow_value(eval_ref, run_start, &self.registry)?;
            self.apply_code_run(
                group_id,
                is_new,
                &run,
                active_dict_slot,
                &chunk_codes[run_start..next_idx],
                (is_sorted, cancel),
            )?;
            run_start = next_idx;
        }
        Ok(())
    }

    /// Evaluates a generic DataFusion `key_expr` on bounded chunks of
    /// `valid_touched` live codes with pre-evaluation and post-evaluation
    /// memory admission.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on reservation refusal,
    /// [`DataFusionError::Execution`] on cooperative cancellation, or
    /// propagates expression evaluation and dictionary errors.
    fn consume_live_codes_generic_expr(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        valid_touched: &Vec<u32>,
        ctx: &super::super::DictFlushCtx<'_>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let Some(expr) = ctx.key_expr else {
            return Ok(());
        };
        let valid_touched_bytes = valid_touched.capacity().saturating_mul(size_of::<u32>());
        let needs_registry = self.has_extremum();
        let mut dict_slot: Option<u32> = None;
        let mut estimator = DerivedExprChunkEstimator::from_expr(expr.as_ref());
        let mut offset = 0_usize;

        while offset < valid_touched.len() {
            if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let reg_growth = if needs_registry && dict_slot.is_none() {
                self.registry_growth_bytes(1)
                    .saturating_add(dict_slice.owned_heap_bytes())
            } else {
                0
            };
            let (chunk_codes, chunk_input_bytes) = self.pre_admit_generic_expr_chunk(
                dict_slice,
                &valid_touched[offset..],
                &estimator,
                valid_touched_bytes.saturating_add(reg_growth),
                pre_admit,
            )?;
            let chunk_len = chunk_codes.len();

            let compact_batch = build_live_codes_batch(dict_slice, chunk_codes, ctx.source_field)?;
            let evaluated = expr.evaluate(&compact_batch)?.into_array(chunk_len)?;
            let eval_bytes = evaluated.get_array_memory_size();
            estimator.record_chunk(chunk_len, chunk_input_bytes, eval_bytes);

            if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
                let compact_bytes = compact_batch.get_array_memory_size();
                let acc_growth = self.estimate_arrow_growth(&evaluated);
                let target = (*external_bytes)
                    .saturating_add(valid_touched_bytes)
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(compact_bytes)
                    .saturating_add(eval_bytes)
                    .saturating_add(acc_growth)
                    .saturating_add(reg_growth);
                reservation.sync(target)?;
            }
            if let Some(diag) = ctx.work_diag {
                diag.deferred_materializations.add(chunk_len);
            }
            let active_dict_slot = if needs_registry {
                Some(*dict_slot.get_or_insert_with(|| self.registry.register(dict_slice.clone())))
            } else {
                None
            };
            self.fold_evaluated_expr_chunk(
                dict_slice,
                counter,
                chunk_codes,
                evaluated.as_ref(),
                active_dict_slot,
                ctx.cancel,
            )?;

            drop(evaluated);
            drop(compact_batch);
            if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
                reservation.sync(
                    (*external_bytes)
                        .saturating_add(valid_touched_bytes)
                        .saturating_add(self.allocated_bytes()),
                )?;
            }
            offset += chunk_len;
        }
        Ok(())
    }

    /// Variant of [`Self::consume_live_codes`] that pre-admits evaluated
    /// derived-expression output string growth (e.g., `concat` producing longer
    /// strings than input dictionary entries) against `pre_admit` BEFORE
    /// interning into [`GroupKeyTable`] / [`StringArena`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pre_admit` rejects
    /// the post-evaluation growth budget, [`DataFusionError::Execution`] on
    /// cancellation, or propagates any expression evaluation / bounds error.
    pub(crate) fn consume_live_codes_with_reservation(
        &mut self,
        dict_slice: DictValuesSlice,
        counter: &SliceCodeCounter,
        ctx: &super::super::DictFlushCtx<'_>,
        mut pre_admit: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let mut total_null_count = counter.null_count();
        let live_count = counter.live_code_count();
        if live_count > 0 {
            let dense = counter.is_dense();
            #[cfg(test)]
            if dense {
                self.dense_walk_flushes = self.dense_walk_flushes.saturating_add(1);
            } else {
                self.sparse_walk_flushes = self.sparse_walk_flushes.saturating_add(1);
            }

            if let Some(expr) = ctx.key_expr {
                let (mut valid_touched, dict_nulls) = self.collect_valid_live_codes(
                    &dict_slice,
                    counter,
                    dense,
                    ctx.cancel,
                    &mut pre_admit,
                )?;
                total_null_count = total_null_count.saturating_add(dict_nulls);

                let input_schema = Arc::new(Schema::new(vec![Arc::clone(ctx.source_field)]));
                let detected_kernel = detect_native_kernel(expr, &input_schema);
                // Initialize `derived_fp_keys` BEFORE either the non-null or
                // NULL-only branch so a NULL-first flush interns SQL `NULL`
                // into `derived_fp_keys` and never collides with group index 0
                // on a subsequent non-null flush.
                if let Some(NativeKernel::PrefixDelimExtract(pattern)) = detected_kernel
                    && self.derived_fp_keys.is_none()
                    && self.keys.len() == 0
                {
                    self.derived_fp_keys = Some(DerivedFpGroupKeys::new(pattern));
                }

                if !valid_touched.is_empty() {
                    let native_handled = match detected_kernel {
                        Some(NativeKernel::PrefixDelimExtract(pattern)) => {
                            self.consume_live_codes_native_prefix_delim(
                                &dict_slice,
                                counter,
                                &mut valid_touched,
                                pattern,
                                ctx,
                                &mut pre_admit,
                            )?;
                            true
                        }
                        Some(
                            kernel @ (NativeKernel::ByteLength
                            | NativeKernel::BitLength
                            | NativeKernel::CharLength
                            | NativeKernel::IsNonEmpty
                            | NativeKernel::IsEmpty),
                        ) => self.try_consume_live_codes_native_scalar(
                            &dict_slice,
                            counter,
                            &valid_touched,
                            kernel,
                            ctx,
                            &mut pre_admit,
                        )?,
                        _ => false,
                    };
                    if !native_handled {
                        self.consume_live_codes_generic_expr(
                            &dict_slice,
                            counter,
                            &valid_touched,
                            ctx,
                            &mut pre_admit,
                        )?;
                    }
                }
            } else {
                self.consume_live_codes_direct_dict(
                    &dict_slice,
                    counter,
                    dense,
                    ctx.cancel,
                    &mut pre_admit,
                    &mut total_null_count,
                )?;
            }
        }

        if total_null_count > 0 {
            self.consume_null_rows(total_null_count, ctx.source_field, ctx.key_expr, pre_admit)?;
        }
        Ok(())
    }

    /// Registers `dict_slice`, pre-reserves steady direct-dictionary capacity,
    /// and folds live codes directly without expression evaluation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on admission refusal or
    /// [`DataFusionError::Execution`] on cancellation or out-of-bounds codes.
    fn consume_live_codes_direct_dict(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        dense: bool,
        cancel: Option<&CancellationToken>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
        total_null_count: &mut u64,
    ) -> DataFusionResult<()> {
        // Direct dictionary grouping (no key_expr): pin the dictionary
        // slice once and pre-reserve empty table/lane capacity outside
        // the steady prefetch-ring loop so steady-state live-code
        // accumulation performs zero heap allocations.
        let dict_slot = self.registry.register(dict_slice.clone());
        let steady_no_alloc = self.prepare_steady_direct_dict_capacity(
            dict_slice,
            counter.live_code_count(),
            pre_admit.as_mut().map(|(r, ext)| (&mut **r, *ext)),
        )?;
        let mut run_direct = || {
            self.consume_direct_dict_live_codes(
                dict_slice,
                dict_slot,
                counter,
                dense,
                cancel,
                total_null_count,
            )
        };
        if steady_no_alloc {
            #[cfg(any(test, feature = "test-support"))]
            crate::oracle::fused::worker_span::run_in_worker_hot_loop_scope(&mut run_direct)?;
            #[cfg(not(any(test, feature = "test-support")))]
            run_direct()?;
        } else {
            run_direct()?;
        }
        Ok(())
    }

    /// Pre-reserves initial direct-dictionary group capacity (admitted against
    /// `pre_admit` when present) and returns `true` when `self` has enough
    /// pre-allocated table and aggregate-lane headroom for `live_count`
    /// additional entries without triggering any heap allocation in the steady
    /// live-code loop.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pre-admitting initial
    /// table/lane backing exceeds the query memory pool.
    fn prepare_steady_direct_dict_capacity(
        &mut self,
        dict_slice: &DictValuesSlice,
        live_count: usize,
        mut pre_admit: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<bool> {
        if matches!(dict_slice, DictValuesSlice::FrontCodedFingerprints(_)) {
            return Ok(false);
        }
        if self.keys.len() == 0 && live_count > 0 {
            if let Some((ref mut reservation, external_bytes)) = pre_admit {
                let growth =
                    self.worst_case_growth_bytes_for_lengths(live_count, std::iter::empty());
                reservation.sync(
                    external_bytes
                        .saturating_add(self.allocated_bytes())
                        .saturating_add(growth),
                )?;
            }
            self.keys.reserve_for_empty_merge(live_count, 0);
            for lane in &mut self.count_lanes {
                lane.reserve(live_count);
            }
            for lane in &mut self.extremum_lanes {
                lane.reserve(live_count);
            }
            for lane in &mut self.len_sum_lanes {
                lane.reserve(live_count);
            }
            for lane in &mut self.len_minmax_lanes {
                lane.reserve(live_count);
            }
            if let Some((ref mut reservation, external_bytes)) = pre_admit {
                reservation.sync(external_bytes.saturating_add(self.allocated_bytes()))?;
            }
        }
        let needed = self.keys.len().saturating_add(live_count);
        let table_bytes = self.keys.table_allocated_bytes();
        let table_buckets = table_bytes.saturating_sub(16) / 5;
        let table_load_limit = table_buckets.saturating_mul(3) / 4;
        let lanes_ok = self.count_lanes.iter().all(|l| l.capacity() >= needed)
            && self.extremum_lanes.iter().all(|l| l.capacity() >= needed)
            && self.len_sum_lanes.iter().all(|l| l.capacity() >= needed)
            && self.len_minmax_lanes.iter().all(|l| l.capacity() >= needed);
        Ok(needed <= table_load_limit
            && needed <= self.keys.keys_capacity()
            && needed <= self.keys.hashes_capacity()
            && lanes_ok)
    }

    /// Walks live codes for direct dictionary grouping using a 16-ahead
    /// software-pipelined prefetch ring over [`super::GroupKeyTable`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// dictionary bounds/lookup errors.
    fn consume_direct_dict_live_codes(
        &mut self,
        dict_slice: &DictValuesSlice,
        dict_slot: u32,
        counter: &SliceCodeCounter,
        dense: bool,
        cancel: Option<&CancellationToken>,
        total_null_count: &mut u64,
    ) -> DataFusionResult<()> {
        let mut ring = [(0_u32, 0_u64, 0_u64); PREFETCH_AHEAD];
        let mut ring_len = 0_usize;
        let mut ring_head = 0_usize;
        if dense {
            self.walk_direct_dict_dense(
                dict_slice,
                dict_slot,
                counter.counts(),
                (&mut ring, &mut ring_len, &mut ring_head),
                cancel,
                total_null_count,
            )?;
        } else {
            self.walk_direct_dict_sparse(
                dict_slice,
                dict_slot,
                counter,
                (&mut ring, &mut ring_len, &mut ring_head),
                cancel,
                total_null_count,
            )?;
        }
        self.drain_direct_dict_ring(dict_slice, dict_slot, &ring, ring_len, ring_head)
    }

    /// Pushes one `(code, count, hash)` into the prefetch ring, evicting and
    /// interning the oldest entry when full.
    ///
    /// # Errors
    ///
    /// Propagates dictionary lookup or accumulator update errors.
    fn push_direct_dict_ring(
        &mut self,
        dict_slice: &DictValuesSlice,
        dict_slot: u32,
        entry: (u32, u64, u64),
        ring: &mut [(u32, u64, u64); PREFETCH_AHEAD],
        ring_len: &mut usize,
        ring_head: &mut usize,
    ) -> DataFusionResult<()> {
        if *ring_len == PREFETCH_AHEAD {
            let (ev_code, ev_count, ev_hash) = ring[*ring_head];
            let ev_bytes = dict_slice.get_opt_bytes(ev_code)?.unwrap_or(&[]);
            let (group_id, is_new) = self.keys.intern_dict_str_with_hash_lazy(
                ev_bytes,
                ev_hash,
                ev_code,
                &self.registry,
                || dict_slot,
            );
            self.update_group_from_dict_code(group_id, is_new, ev_count, Some(dict_slot), ev_code)?;
            ring[*ring_head] = entry;
            *ring_head = (*ring_head + 1) & (PREFETCH_AHEAD - 1);
        } else {
            let tail = (*ring_head + *ring_len) & (PREFETCH_AHEAD - 1);
            ring[tail] = entry;
            *ring_len += 1;
        }
        Ok(())
    }

    /// Walks dense dictionary code counts through the prefetch ring.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// dictionary bounds/lookup errors.
    fn walk_direct_dict_dense(
        &mut self,
        dict_slice: &DictValuesSlice,
        dict_slot: u32,
        counts: &[u32],
        (ring, ring_len, ring_head): (
            &mut [(u32, u64, u64); PREFETCH_AHEAD],
            &mut usize,
            &mut usize,
        ),
        cancel: Option<&CancellationToken>,
        total_null_count: &mut u64,
    ) -> DataFusionResult<()> {
        let cached_hashes = dict_slice.entry_hashes();
        let active_len = counts.len();
        for (idx, &cnt) in counts.iter().enumerate() {
            if (idx & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if idx + PREFETCH_AHEAD < active_len {
                prefetch_slice_element(counts, idx + PREFETCH_AHEAD);
                if counts[idx + PREFETCH_AHEAD] > 0 {
                    if let Some(hashes) = cached_hashes
                        && idx + PREFETCH_AHEAD < hashes.len()
                    {
                        prefetch_slice_element(hashes, idx + PREFETCH_AHEAD);
                    }
                    dict_slice.prefetch_code(
                        u32::try_from(idx + PREFETCH_AHEAD).expect("dictionary code fits in u32"),
                    );
                }
            }
            if cnt == 0 {
                continue;
            }
            let code = u32::try_from(idx).expect("dictionary code fits in u32");
            let count = u64::from(cnt);
            let hash = if let Some(hashes) = cached_hashes {
                *hashes.get(idx).ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={}",
                        hashes.len()
                    ))
                })?
            } else {
                let Some(bytes) = dict_slice.get_opt_bytes(code)? else {
                    *total_null_count = total_null_count.saturating_add(count);
                    continue;
                };
                self.keys.hash_bytes(bytes)
            };
            self.keys.prefetch(hash);
            self.push_direct_dict_ring(
                dict_slice,
                dict_slot,
                (code, count, hash),
                ring,
                ring_len,
                ring_head,
            )?;
        }
        Ok(())
    }

    /// Walks sparse touched dictionary codes through the prefetch ring.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// dictionary bounds/lookup errors.
    fn walk_direct_dict_sparse(
        &mut self,
        dict_slice: &DictValuesSlice,
        dict_slot: u32,
        counter: &SliceCodeCounter,
        (ring, ring_len, ring_head): (
            &mut [(u32, u64, u64); PREFETCH_AHEAD],
            &mut usize,
            &mut usize,
        ),
        cancel: Option<&CancellationToken>,
        total_null_count: &mut u64,
    ) -> DataFusionResult<()> {
        let cached_hashes = dict_slice.entry_hashes();
        let touched = counter.touched();
        let tlen = touched.len();
        for (i, &code) in touched.iter().enumerate() {
            if (i & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if i + PREFETCH_AHEAD < tlen {
                prefetch_slice_element(touched, i + PREFETCH_AHEAD);
                let next_code = touched[i + PREFETCH_AHEAD];
                if let Some(hashes) = cached_hashes
                    && (next_code as usize) < hashes.len()
                {
                    prefetch_slice_element(hashes, next_code as usize);
                }
                dict_slice.prefetch_code(next_code);
            }
            let count = counter.count_of(code);
            let hash = if let Some(hashes) = cached_hashes {
                *hashes.get(code as usize).ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={}",
                        hashes.len()
                    ))
                })?
            } else {
                let Some(bytes) = dict_slice.get_opt_bytes(code)? else {
                    *total_null_count = total_null_count.saturating_add(count);
                    continue;
                };
                self.keys.hash_bytes(bytes)
            };
            self.keys.prefetch(hash);
            self.push_direct_dict_ring(
                dict_slice,
                dict_slot,
                (code, count, hash),
                ring,
                ring_len,
                ring_head,
            )?;
        }
        Ok(())
    }

    /// Drains remaining pipelined entries from the prefetch ring in FIFO order.
    ///
    /// # Errors
    ///
    /// Propagates dictionary lookup or accumulator update errors.
    fn drain_direct_dict_ring(
        &mut self,
        dict_slice: &DictValuesSlice,
        dict_slot: u32,
        ring: &[(u32, u64, u64); PREFETCH_AHEAD],
        ring_len: usize,
        mut ring_head: usize,
    ) -> DataFusionResult<()> {
        for _ in 0..ring_len {
            let (ev_code, ev_count, ev_hash) = ring[ring_head];
            ring_head = (ring_head + 1) & (PREFETCH_AHEAD - 1);
            let ev_bytes = dict_slice.get_opt_bytes(ev_code)?.unwrap_or(&[]);
            let (group_id, is_new) = self.keys.intern_dict_str_with_hash_lazy(
                ev_bytes,
                ev_hash,
                ev_code,
                &self.registry,
                || dict_slot,
            );
            self.update_group_from_dict_code(group_id, is_new, ev_count, Some(dict_slot), ev_code)?;
        }
        Ok(())
    }

    /// Evaluates the original byte and Unicode character lengths of one
    /// dictionary entry, scanning characters only when a `CharLength`
    /// aggregate is requested.
    fn orig_lens(&mut self, orig: &[u8]) -> (u64, u64) {
        let blen = if self.has_byte_len_agg {
            u64::try_from(orig.len()).unwrap_or(u64::MAX)
        } else {
            0
        };
        let clen = if self.has_char_len_agg {
            #[cfg(test)]
            {
                self.char_len_evals += 1;
            }
            u64::try_from(utf8_char_len(orig)).unwrap_or(u64::MAX)
        } else {
            0
        };
        (blen, clen)
    }

    /// Flushes a stack-buffered batch of coalesced derived-key runs into
    /// `self.keys`, `self.count_lanes`, length accumulators, and extremum
    /// trackers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// dictionary lookup errors from extremum tracking.
    ///
    /// # Panics
    ///
    /// Panics if any run's `run.run_start..run.next_idx` range is out of
    /// bounds for `chunk_codes` when scanning unsorted dictionary extremums.
    fn flush_pending_derived_runs(
        &mut self,
        runs: &[PendingDerivedRun],
        chunk_codes: &[u32],
        active_dict_slot: u32,
        pattern: PrefixDelimPattern,
        is_sorted: bool,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let needs_len = self.has_length_agg();
        let needs_registry = self.has_extremum();
        if self.derived_fp_keys.is_none() {
            self.derived_fp_keys = Some(DerivedFpGroupKeys::new(pattern));
        }
        for run in runs {
            debug_assert_eq!(chunk_codes[run.run_start], run.rep_code);
            #[cfg(test)]
            {
                self.derived_key_interns = self.derived_key_interns.saturating_add(1);
            }
            let (group_id, is_new) = self
                .derived_fp_keys
                .as_mut()
                .expect("derived_fp_keys initialized")
                .intern_rep(
                    run.fp,
                    DerivedFpRep::DictCode {
                        slot: active_dict_slot,
                        code: run.rep_code,
                    },
                    &self.registry,
                )?;
            if is_new {
                self.push_new_group();
            }
            for lane in &mut self.count_lanes {
                lane[group_id] = lane[group_id].saturating_add(run.run_count);
            }
            if needs_len {
                self.fold_length_run(
                    group_id,
                    run.run_count,
                    (run.byte_sum, run.byte_min, run.byte_max),
                    (run.char_sum, run.char_min, run.char_max),
                );
            }
            if needs_registry {
                if is_sorted {
                    self.update_extremums_from_dict_code(
                        group_id,
                        Some(active_dict_slot),
                        run.min_code,
                    )?;
                    if run.max_code != run.min_code {
                        self.update_extremums_from_dict_code(
                            group_id,
                            Some(active_dict_slot),
                            run.max_code,
                        )?;
                    }
                } else {
                    for (ext_idx, &c) in chunk_codes[run.run_start..run.next_idx].iter().enumerate()
                    {
                        if (ext_idx & RADIX_CANCEL_POLL_MASK) == 0
                            && cancel.is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        self.update_extremums_from_dict_code(group_id, Some(active_dict_slot), c)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Pre-admits a bounded native derived-key chunk length (up to
    /// `NATIVE_DERIVED_CHUNK_CODES`), halving down to `1` when memory headroom
    /// is tight.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if even a 1-code chunk
    /// exceeds the pool.
    fn pre_admit_native_derived_chunk(
        &self,
        remaining: usize,
        extra_bytes: usize,
        use_zero_lengths: bool,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<usize> {
        let mut chunk_len = remaining.min(NATIVE_DERIVED_CHUNK_CODES);
        let Some((reservation, external_bytes)) = pre_admit.as_mut() else {
            return Ok(chunk_len);
        };
        loop {
            let acc_growth_est = if use_zero_lengths {
                self.worst_case_growth_bytes_for_lengths(
                    chunk_len,
                    std::iter::repeat_n(0_usize, chunk_len),
                )
            } else {
                self.worst_case_growth_bytes_for_lengths(chunk_len, std::iter::empty())
            };
            let pre_target = (*external_bytes)
                .saturating_add(extra_bytes)
                .saturating_add(self.allocated_bytes())
                .saturating_add(acc_growth_est);
            match reservation.sync(pre_target) {
                Ok(()) => return Ok(chunk_len),
                Err(_) if chunk_len > 1 => {
                    chunk_len = (chunk_len / 2).max(1);
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Resolves `(byte_len, char_len)` for dictionary `code` when length
    /// aggregates are active, returning `Ok(None)` if `code` is SQL `NULL`.
    ///
    /// # Errors
    ///
    /// Propagates dictionary lookup or front-coded resolution errors.
    fn resolve_code_orig_lens(
        &mut self,
        dict_slice: &DictValuesSlice,
        code: u32,
        fp_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<Option<(u64, u64)>> {
        if !self.has_length_agg() {
            return Ok(Some((0, 0)));
        }
        if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
            let scratch = fp_scratch.get_or_insert_with(|| fp_entry.resolution_scratch());
            fp_entry.with_resolved_entry_bytes(code, scratch, |opt| {
                opt.map(|bytes| self.orig_lens(bytes))
            })
        } else {
            let Some(orig) = dict_slice.get_opt_bytes(code)? else {
                return Ok(None);
            };
            Ok(Some(self.orig_lens(orig)))
        }
    }

    /// Evaluates one uncached dictionary `code` under `pattern`, returning
    /// `Ok(Some((fp128, byte_len, char_len)))` or `Ok(None)` for SQL `NULL`.
    ///
    /// # Errors
    ///
    /// Propagates dictionary lookup or front-coded resolution errors.
    fn eval_uncached_prefix_delim_code(
        &mut self,
        dict_slice: &DictValuesSlice,
        code: u32,
        pattern: PrefixDelimPattern,
        fp_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<Option<([u64; 2], u64, u64)>> {
        let needs_len = self.has_length_agg();
        if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
            let scratch = fp_scratch.get_or_insert_with(|| fp_entry.resolution_scratch());
            fp_entry.with_resolved_entry_bytes(code, scratch, |opt| {
                opt.map(|bytes| {
                    let (out, _) = extract_prefix_delim_bytes(bytes, pattern, true);
                    let fp = crate::oracle::vortex_scan::fp128_bytes(out);
                    let (bl, cl) = if needs_len {
                        self.orig_lens(bytes)
                    } else {
                        (0, 0)
                    };
                    (fp, bl, cl)
                })
            })
        } else {
            let Some(orig) = dict_slice.get_opt_bytes(code)? else {
                return Ok(None);
            };
            let (out, _) = extract_prefix_delim_bytes(orig, pattern, true);
            let fp = crate::oracle::vortex_scan::fp128_bytes(out);
            let (bl, cl) = if needs_len {
                self.orig_lens(orig)
            } else {
                (0, 0)
            };
            Ok(Some((fp, bl, cl)))
        }
    }

    /// Collapses one run starting at `run_start` inside `chunk_codes` under
    /// `pattern`, returning `Ok(Some(PendingDerivedRun))` or `Ok(None)` when
    /// `chunk_codes[run_start]` resolves to SQL `NULL`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates dictionary lookup errors.
    fn collect_prefix_delim_run(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        chunk_codes: &[u32],
        run_start: usize,
        cursor: &mut PrefixDelimChunkCursor<'_>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Option<PendingDerivedRun>> {
        let chunk_len = chunk_codes.len();
        let first_code = chunk_codes[run_start];
        let Some((resolved_fp, first_blen, first_clen)) =
            cursor.resolve_run_head(self, dict_slice, first_code)?
        else {
            return Ok(None);
        };

        let first_freq = counter.count_of(first_code);
        let mut run = CodeRunAccum::start(first_code, first_freq);
        if self.has_length_agg() {
            run.record_precomputed_lengths(
                first_freq,
                first_blen,
                first_clen,
                self.has_byte_len_agg,
                self.has_char_len_agg,
            );
        }

        let mut next_idx = run_start + 1;
        while next_idx < chunk_len {
            if (next_idx & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if next_idx + PREFETCH_AHEAD < chunk_len {
                dict_slice.prefetch_code(chunk_codes[next_idx + PREFETCH_AHEAD]);
            }
            let c = chunk_codes[next_idx];
            let Some((blen, clen)) =
                cursor.try_match_next_code(self, dict_slice, first_code, resolved_fp, c)?
            else {
                break;
            };
            let freq = counter.count_of(c);
            run.record_code(c, freq, cursor.is_sorted);
            if self.has_length_agg() {
                run.record_precomputed_lengths(
                    freq,
                    blen,
                    clen,
                    self.has_byte_len_agg,
                    self.has_char_len_agg,
                );
            }
            next_idx += 1;
        }

        Ok(Some(PendingDerivedRun {
            fp: resolved_fp,
            rep_code: first_code,
            run_count: run.count,
            run_start,
            next_idx,
            min_code: run.min_code,
            max_code: run.max_code,
            byte_sum: run.byte_sum,
            byte_min: run.byte_min,
            byte_max: run.byte_max,
            char_sum: run.char_sum,
            char_min: run.char_min,
            char_max: run.char_max,
        }))
    }

    /// Looks up or builds the query-scoped cached `Fp128` key-image table for
    /// `dict_slice` when dense or live coverage justifies caching.
    ///
    /// # Errors
    ///
    /// Propagates cooperative cancellation or dictionary lookup errors.
    fn resolve_prefix_delim_cache(
        &self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        valid_len: usize,
        pattern: PrefixDelimPattern,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Option<Arc<CachedPrefixDelimDict>>> {
        let Some(cache) = self.derived_key_cache.as_ref() else {
            return Ok(None);
        };
        if let Some(hit) = cache.get_if_cached(dict_slice.identity_key()) {
            return Ok(Some(hit));
        }
        if counter.is_dense() || valid_len.saturating_mul(16) >= dict_slice.len() {
            return cache.get_or_build_prefix_delim(dict_slice, pattern, cancel);
        }
        Ok(None)
    }

    /// Executes Pass-2 native [`PrefixDelimPattern`] live-code countwalk in
    /// bounded chunks, using the query-scoped [`DerivedDictKeyCache`] when
    /// available, sorting shuffled codes within each admitted chunk by cached
    /// fingerprint, and batch-flushing collapsed runs.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pre_admit` rejects
    /// accumulator growth, [`DataFusionError::Execution`] on cooperative
    /// cancellation, or propagates dictionary lookup errors.
    fn consume_live_codes_native_prefix_delim(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        valid_touched: &mut Vec<u32>,
        pattern: PrefixDelimPattern,
        ctx: &super::super::DictFlushCtx<'_>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let cancel = ctx.cancel;
        #[cfg(test)]
        {
            self.native_derived_flushes = self.native_derived_flushes.saturating_add(1);
        }

        let cached = self.resolve_prefix_delim_cache(
            dict_slice,
            counter,
            valid_touched.len(),
            pattern,
            cancel,
        )?;
        let is_sorted = dict_slice.is_sorted();
        let local_bytes = valid_touched.capacity().saturating_mul(size_of::<u32>());
        let mut dict_slot: Option<u32> = None;
        let mut cursor = PrefixDelimChunkCursor::new(cached.as_deref(), pattern, is_sorted);
        let mut offset = 0_usize;

        while offset < valid_touched.len() {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let reg_growth = if dict_slot.is_none() {
                self.registry_growth_bytes(1)
                    .saturating_add(dict_slice.owned_heap_bytes())
            } else {
                0
            };
            let chunk_len = self.pre_admit_native_derived_chunk(
                valid_touched.len() - offset,
                local_bytes.saturating_add(reg_growth),
                true,
                pre_admit,
            )?;

            if let Some(diag) = ctx.work_diag {
                diag.deferred_materializations.add(chunk_len);
            }
            let active_dict_slot =
                *dict_slot.get_or_insert_with(|| self.registry.register(dict_slice.clone()));
            let chunk_codes = &mut valid_touched[offset..offset + chunk_len];
            // Group shuffled codes by the full cached image. Sorting only this
            // bounded, already admitted slice needs no additional allocation
            // or source decoding. Sorted dictionaries retain lexical order
            // for the min/max shortcut.
            if !is_sorted && let Some(images) = &cached {
                chunk_codes.sort_unstable_by_key(|&code| images.fp128(code));
            }

            self.fold_prefix_delim_chunk(
                dict_slice,
                counter,
                chunk_codes,
                active_dict_slot,
                &mut cursor,
                cancel,
            )?;

            if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
                reservation.sync(
                    (*external_bytes)
                        .saturating_add(local_bytes)
                        .saturating_add(self.allocated_bytes()),
                )?;
            }
            offset += chunk_len;
        }
        Ok(())
    }

    /// Scans one admitted prefix-delim chunk, collapsing runs of equal derived
    /// keys into [`PendingDerivedRun`] batches and flushing them into `self`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// dictionary resolution and hash-table flush errors.
    fn fold_prefix_delim_chunk(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        chunk_codes: &[u32],
        active_dict_slot: u32,
        cursor: &mut PrefixDelimChunkCursor<'_>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let chunk_len = chunk_codes.len();
        cursor.pending_next = None;
        let mut run_batch = [PendingDerivedRun::EMPTY; NATIVE_DERIVED_RUN_BATCH];
        let mut batch_len = 0_usize;
        let mut run_start = 0_usize;
        while run_start < chunk_len {
            if (run_start & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if run_start + PREFETCH_AHEAD < chunk_len {
                dict_slice.prefetch_code(chunk_codes[run_start + PREFETCH_AHEAD]);
            }
            let Some(run) = self.collect_prefix_delim_run(
                dict_slice,
                counter,
                chunk_codes,
                run_start,
                cursor,
                cancel,
            )?
            else {
                run_start += 1;
                continue;
            };
            run_start = run.next_idx;
            run_batch[batch_len] = run;
            batch_len += 1;

            if batch_len == NATIVE_DERIVED_RUN_BATCH || run_start >= chunk_len {
                self.flush_pending_derived_runs(
                    &run_batch[..batch_len],
                    chunk_codes,
                    active_dict_slot,
                    cursor.pattern,
                    cursor.is_sorted,
                    cancel,
                )?;
                batch_len = 0;
            }
        }
        if batch_len > 0 {
            self.flush_pending_derived_runs(
                &run_batch[..batch_len],
                chunk_codes,
                active_dict_slot,
                cursor.pattern,
                cursor.is_sorted,
                cancel,
            )?;
        }
        Ok(())
    }

    /// Walks one chunk of live dictionary codes under `mode` with adjacent
    /// equal-scalar-key run collapse, returning `Ok(false)` if any code
    /// overflows and requires fallback to generic expression evaluation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates dictionary lookup errors.
    fn fold_native_scalar_chunk(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        chunk_codes: &[u32],
        mode: NativeScalarMode,
        active_dict_slot: Option<u32>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<bool> {
        let chunk_len = chunk_codes.len();
        let needs_len = self.has_length_agg();
        let is_sorted = dict_slice.is_sorted();
        let track_minmax = active_dict_slot.is_some() && is_sorted;

        let mut run_start = 0_usize;
        while run_start < chunk_len {
            if (run_start & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let first_code = chunk_codes[run_start];
            let Some(first_key) = mode.eval_code(dict_slice, first_code)? else {
                return Ok(false);
            };
            let first_freq = counter.count_of(first_code);
            let mut run = CodeRunAccum::start(first_code, first_freq);
            if needs_len {
                run.record_slice_lengths(
                    first_code,
                    first_freq,
                    dict_slice,
                    self.has_byte_len_agg,
                    self.has_char_len_agg,
                )?;
            }

            let mut next_idx = run_start + 1;
            while next_idx < chunk_len {
                if (next_idx & RADIX_CANCEL_POLL_MASK) == 0
                    && cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let c = chunk_codes[next_idx];
                let Some(next_key) = mode.eval_code(dict_slice, c)? else {
                    break;
                };
                if !scalar_group_keys_equal(first_key, next_key) {
                    break;
                }
                let freq = counter.count_of(c);
                run.record_code(c, freq, track_minmax);
                if needs_len {
                    run.record_slice_lengths(
                        c,
                        freq,
                        dict_slice,
                        self.has_byte_len_agg,
                        self.has_char_len_agg,
                    )?;
                }
                next_idx += 1;
            }

            #[cfg(test)]
            {
                self.derived_key_interns = self.derived_key_interns.saturating_add(1);
            }
            let (group_id, is_new) = self.keys.intern_scalar(first_key, &self.registry);
            self.apply_code_run(
                group_id,
                is_new,
                &run,
                active_dict_slot,
                &chunk_codes[run_start..next_idx],
                (is_sorted, cancel),
            )?;
            run_start = next_idx;
        }
        Ok(true)
    }

    /// Attempts zero-copy native Pass-2 live-code countwalk for scalar
    /// [`NativeKernel`]s (`ByteLength`, `BitLength`, `CharLength`,
    /// `IsNonEmpty`, `IsEmpty`), returning `Ok(true)` if handled or `Ok(false)`
    /// to fall back to generic DataFusion expression evaluation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pre_admit` rejects
    /// accumulator growth, [`DataFusionError::Execution`] on cooperative
    /// cancellation, or propagates dictionary lookup errors.
    fn try_consume_live_codes_native_scalar(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        valid_touched: &Vec<u32>,
        kernel: NativeKernel,
        ctx: &super::super::DictFlushCtx<'_>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<bool> {
        let valid_touched_bytes = valid_touched.capacity().saturating_mul(size_of::<u32>());
        let Some(expr) = ctx.key_expr else {
            return Ok(false);
        };
        let Some(mode) =
            NativeScalarMode::resolve(kernel, dict_slice, expr.as_ref(), ctx.source_field)?
        else {
            return Ok(false);
        };

        #[cfg(test)]
        {
            self.native_derived_flushes = self.native_derived_flushes.saturating_add(1);
        }

        let needs_registry = self.has_extremum();
        let mut dict_slot: Option<u32> = None;
        let mut offset = 0_usize;

        while offset < valid_touched.len() {
            if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let reg_growth = if needs_registry && dict_slot.is_none() {
                self.registry_growth_bytes(1)
                    .saturating_add(dict_slice.owned_heap_bytes())
            } else {
                0
            };
            let chunk_len = self.pre_admit_native_derived_chunk(
                valid_touched.len() - offset,
                valid_touched_bytes.saturating_add(reg_growth),
                false,
                pre_admit,
            )?;

            if let Some(diag) = ctx.work_diag {
                diag.deferred_materializations.add(chunk_len);
            }
            let active_dict_slot = if needs_registry {
                Some(*dict_slot.get_or_insert_with(|| self.registry.register(dict_slice.clone())))
            } else {
                None
            };
            let chunk_codes = &valid_touched[offset..offset + chunk_len];
            if !self.fold_native_scalar_chunk(
                dict_slice,
                counter,
                chunk_codes,
                mode,
                active_dict_slot,
                ctx.cancel,
            )? {
                return Ok(false);
            }

            if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
                reservation.sync(
                    (*external_bytes)
                        .saturating_add(valid_touched_bytes)
                        .saturating_add(self.allocated_bytes()),
                )?;
            }
            offset += chunk_len;
        }
        Ok(true)
    }

    /// Updates deferred `MIN`/`MAX` extremum lanes of `group_id` with
    /// `(dict_slot, code)`.
    ///
    /// # Errors
    ///
    /// Returns an error if a required dictionary slot or value is missing.
    fn update_extremums_from_dict_code(
        &mut self,
        group_id: usize,
        dict_slot: Option<u32>,
        code: u32,
    ) -> DataFusionResult<()> {
        if self.extremum_lanes.is_empty() {
            return Ok(());
        }
        for (agg_idx, kind) in self.aggs.iter().enumerate() {
            if let AggLaneSlot::Extremum(lane_idx) = self.agg_slots[agg_idx] {
                let is_min = match kind {
                    DictGroupAggKind::MinSameCol { .. } => true,
                    DictGroupAggKind::MaxSameCol { .. } => false,
                    _ => continue,
                };
                let slot = dict_slot.ok_or_else(|| {
                    DataFusionError::Internal("missing dict_slot for deferred extremum".to_owned())
                })?;
                let flat = self.registry.get(slot);
                self.extremum_lanes[lane_idx][group_id].update_dict_code(
                    slot,
                    code,
                    flat,
                    &self.registry,
                    is_min,
                )?;
            }
        }
        Ok(())
    }

    /// Folds pre-aggregated run length statistics `(sum, min, max)` and
    /// `run_count` into all length-derived aggregate lanes of `group_id`.
    #[inline]
    fn fold_length_run(
        &mut self,
        group_id: usize,
        run_count: u64,
        byte_stats: (u128, u64, u64),
        char_stats: (u128, u64, u64),
    ) {
        for (agg_idx, kind) in self.aggs.iter().enumerate() {
            match (self.agg_slots[agg_idx], kind) {
                (
                    AggLaneSlot::LenSum(lane_idx),
                    DictGroupAggKind::AvgLengthSameCol { metric }
                    | DictGroupAggKind::SumLengthSameCol { metric, .. },
                ) => {
                    let sum_add = match metric {
                        LengthMetric::ByteLength => byte_stats.0,
                        LengthMetric::CharLength => char_stats.0,
                    };
                    let st = &mut self.len_sum_lanes[lane_idx][group_id];
                    st.sum = st.sum.saturating_add(sum_add);
                    st.count = st.count.saturating_add(run_count);
                }
                (
                    AggLaneSlot::LenMinMax(lane_idx),
                    DictGroupAggKind::MinLengthSameCol { metric, .. },
                ) => {
                    let cand = match metric {
                        LengthMetric::ByteLength => byte_stats.1,
                        LengthMetric::CharLength => char_stats.1,
                    };
                    if cand != LEN_MINMAX_EMPTY {
                        let cur = &mut self.len_minmax_lanes[lane_idx][group_id];
                        if *cur == LEN_MINMAX_EMPTY || cand < *cur {
                            *cur = cand;
                        }
                    }
                }
                (
                    AggLaneSlot::LenMinMax(lane_idx),
                    DictGroupAggKind::MaxLengthSameCol { metric, .. },
                ) => {
                    let (min_check, cand) = match metric {
                        LengthMetric::ByteLength => (byte_stats.1, byte_stats.2),
                        LengthMetric::CharLength => (char_stats.1, char_stats.2),
                    };
                    if min_check != LEN_MINMAX_EMPTY {
                        let cur = &mut self.len_minmax_lanes[lane_idx][group_id];
                        if *cur == LEN_MINMAX_EMPTY || cand > *cur {
                            *cur = cand;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Updates length-derived aggregate lanes of `group_id` with `count`
    /// non-null rows carrying dictionary code `(dict_slot, code)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `dict_slot` is `None` or if
    /// `code` is out of bounds for the registered dictionary slice.
    fn update_lengths_from_dict_code(
        &mut self,
        group_id: usize,
        count: u64,
        dict_slot: Option<u32>,
        code: u32,
    ) -> DataFusionResult<()> {
        if !self.has_length_agg() {
            return Ok(());
        }
        let slot = dict_slot.ok_or_else(|| {
            DataFusionError::Internal("missing dict_slot for length aggregate".to_owned())
        })?;
        let dict = self.registry.get(slot);
        let byte_stats = if self.has_byte_len_agg {
            match dict.byte_len(code)? {
                Some(blen) => (u128::from(blen) * u128::from(count), blen, blen),
                None => (0, LEN_MINMAX_EMPTY, 0),
            }
        } else {
            (0, LEN_MINMAX_EMPTY, 0)
        };
        let char_stats = if self.has_char_len_agg {
            match dict.char_len(code)? {
                Some(clen) => (u128::from(clen) * u128::from(count), clen, clen),
                None => (0, LEN_MINMAX_EMPTY, 0),
            }
        } else {
            (0, LEN_MINMAX_EMPTY, 0)
        };
        self.fold_length_run(group_id, count, byte_stats, char_stats);
        Ok(())
    }

    /// Updates `group_id` with `count` non-null rows carrying dictionary code
    /// `(dict_slot, code)`.
    ///
    /// # Errors
    ///
    /// Propagates dictionary length and extremum lookup errors.
    fn update_group_from_dict_code(
        &mut self,
        group_id: usize,
        is_new: bool,
        count: u64,
        dict_slot: Option<u32>,
        code: u32,
    ) -> DataFusionResult<()> {
        if is_new {
            self.push_new_group();
        }
        for lane in &mut self.count_lanes {
            lane[group_id] = lane[group_id].saturating_add(count);
        }
        self.update_lengths_from_dict_code(group_id, count, dict_slot, code)?;
        self.update_extremums_from_dict_code(group_id, dict_slot, code)
    }

    /// Updates the group mapped from SQL `NULL` (evaluating `key_expr` on a
    /// 1-row `NULL` batch when `key_expr` is present, so `COALESCE(col, ...)`
    /// or `CONCAT(col, <literal>)` maps `NULL` accurately), pre-admitting
    /// estimated expression output and accumulator growth via
    /// [`DerivedExprChunkEstimator`] BEFORE calling `evaluate`.
    ///
    /// # Errors
    ///
    /// Propagates admission and expression evaluation errors.
    fn consume_null_rows(
        &mut self,
        null_count: u64,
        source_field: &FieldRef,
        key_expr: Option<&Arc<dyn PhysicalExpr>>,
        mut pre_admit: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        if self.derived_fp_keys.is_none()
            && self.keys.len() == 0
            && let Some(expr) = key_expr
        {
            let input_schema = Arc::new(Schema::new(vec![Arc::clone(source_field)]));
            if let Some(NativeKernel::PrefixDelimExtract(pattern)) =
                detect_native_kernel(expr, &input_schema)
            {
                self.derived_fp_keys = Some(DerivedFpGroupKeys::new(pattern));
            }
        }
        let (group_id, is_new) = if self.derived_fp_keys.is_some() {
            if let Some((ref mut reservation, external_bytes)) = pre_admit {
                let acc_growth_est =
                    self.worst_case_growth_bytes_for_lengths(0, std::iter::empty());
                let pre_target = external_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(acc_growth_est);
                reservation.sync(pre_target)?;
            }
            let Some(ref mut dfp) = self.derived_fp_keys else {
                unreachable!("derived_fp_keys verified Some above");
            };
            dfp.intern_null()
        } else if let Some(expr) = key_expr {
            if let Some((ref mut reservation, external_bytes)) = pre_admit {
                let estimator = DerivedExprChunkEstimator::from_expr(expr.as_ref());
                let (eval_est, est_row_bytes) = estimator.estimate_before_eval(1, 0);
                let acc_growth_est = self.worst_case_growth_bytes_for_lengths(1, [est_row_bytes]);
                let pre_target = external_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(eval_est)
                    .saturating_add(acc_growth_est);
                reservation.sync(pre_target)?;
            }
            let schema = Arc::new(Schema::new(vec![Arc::clone(source_field)]));
            let null_arr = new_null_array(source_field.data_type(), 1);
            let batch = RecordBatch::try_new(schema, vec![null_arr])?;
            let evaluated = expr.evaluate(&batch)?.into_array(1)?;
            if let Some((reservation, external_bytes)) = pre_admit {
                let target = external_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(evaluated.get_array_memory_size())
                    .saturating_add(self.estimate_arrow_growth(&evaluated));
                reservation.sync(target)?;
            }
            self.keys
                .intern_arrow_value(evaluated.as_ref(), 0, &self.registry)?
        } else {
            self.keys.intern_null(&self.registry)
        };
        if is_new {
            self.push_new_group();
        }
        for (agg_idx, kind) in self.aggs.iter().enumerate() {
            if matches!(kind, DictGroupAggKind::CountStar)
                && let AggLaneSlot::Count(lane_idx) = self.agg_slots[agg_idx]
            {
                let c = &mut self.count_lanes[lane_idx][group_id];
                *c = c.saturating_add(null_count);
            }
        }
        Ok(())
    }
}

/// Accumulated count, extremum bounds, and length aggregates for one collapsed
/// run of dictionary codes sharing a single derived group key.
struct CodeRunAccum {
    /// Total row count across all codes in the run.
    count: u64,
    /// Smallest dictionary code in the run (used on sorted dictionaries).
    min_code: u32,
    /// Largest dictionary code in the run (used on sorted dictionaries).
    max_code: u32,
    /// Sum of `byte_len * freq` across codes in the run.
    byte_sum: u128,
    /// Minimum byte length across codes in the run (`LEN_MINMAX_EMPTY` if none).
    byte_min: u64,
    /// Maximum byte length across codes in the run.
    byte_max: u64,
    /// Sum of `char_len * freq` across codes in the run.
    char_sum: u128,
    /// Minimum char length across codes in the run (`LEN_MINMAX_EMPTY` if none).
    char_min: u64,
    /// Maximum char length across codes in the run.
    char_max: u64,
}

impl CodeRunAccum {
    /// Starts a new run from its first dictionary code and row frequency.
    #[inline]
    const fn start(first_code: u32, first_freq: u64) -> Self {
        Self {
            count: first_freq,
            min_code: first_code,
            max_code: first_code,
            byte_sum: 0,
            byte_min: LEN_MINMAX_EMPTY,
            byte_max: 0,
            char_sum: 0,
            char_min: LEN_MINMAX_EMPTY,
            char_max: 0,
        }
    }

    /// Adds one subsequent dictionary code's frequency and optional sorted
    /// extremum bounds into the run.
    #[inline]
    fn record_code(&mut self, code: u32, freq: u64, track_minmax: bool) {
        self.count = self.count.saturating_add(freq);
        if track_minmax {
            self.min_code = self.min_code.min(code);
            self.max_code = self.max_code.max(code);
        }
    }

    /// Adds precomputed `(byte_len, char_len)` for a code of weight `freq`.
    #[inline]
    fn record_precomputed_lengths(
        &mut self,
        freq: u64,
        blen: u64,
        clen: u64,
        has_byte_len: bool,
        has_char_len: bool,
    ) {
        if has_byte_len {
            self.byte_sum = self
                .byte_sum
                .saturating_add(u128::from(blen) * u128::from(freq));
            self.byte_min = self.byte_min.min(blen);
            self.byte_max = self.byte_max.max(blen);
        }
        if has_char_len {
            self.char_sum = self
                .char_sum
                .saturating_add(u128::from(clen) * u128::from(freq));
            self.char_min = self.char_min.min(clen);
            self.char_max = self.char_max.max(clen);
        }
    }

    /// Reads and accumulates byte/char lengths for `code` directly from
    /// `dict_slice`.
    ///
    /// # Errors
    ///
    /// Propagates dictionary length lookup errors.
    #[inline]
    fn record_slice_lengths(
        &mut self,
        code: u32,
        freq: u64,
        dict_slice: &DictValuesSlice,
        has_byte_len: bool,
        has_char_len: bool,
    ) -> DataFusionResult<()> {
        if has_byte_len && let Some(blen) = dict_slice.byte_len(code)? {
            self.byte_sum = self
                .byte_sum
                .saturating_add(u128::from(blen) * u128::from(freq));
            self.byte_min = self.byte_min.min(blen);
            self.byte_max = self.byte_max.max(blen);
        }
        if has_char_len && let Some(clen) = dict_slice.char_len(code)? {
            self.char_sum = self
                .char_sum
                .saturating_add(u128::from(clen) * u128::from(freq));
            self.char_min = self.char_min.min(clen);
            self.char_max = self.char_max.max(clen);
        }
        Ok(())
    }
}

/// Sums exact UTF-8/binary payload byte lengths for `codes` in `dict_slice`.
///
/// # Errors
///
/// Propagates dictionary lookup errors.
fn sum_dict_codes_bytes(dict_slice: &DictValuesSlice, codes: &[u32]) -> DataFusionResult<usize> {
    let mut input_bytes = 0_usize;
    for &code in codes {
        if let Some(bytes) = dict_slice.get_opt_bytes(code)? {
            input_bytes = input_bytes.saturating_add(bytes.len());
        }
    }
    Ok(input_bytes)
}

/// Stateful streaming cursor for native [`PrefixDelimPattern`] run collection
/// across a chunk of live dictionary codes.
struct PrefixDelimChunkCursor<'a> {
    /// Optional query-scoped cached `Fp128` key-image table for this slice.
    cached: Option<&'a CachedPrefixDelimDict>,
    /// Compiled prefix-delimiter extraction pattern.
    pattern: PrefixDelimPattern,
    /// Whether the underlying dictionary is lexically sorted.
    is_sorted: bool,
    /// Reusable front-coded restart-block decode scratch.
    fp_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    /// Lookahead uncached evaluation carried from the end of the previous run.
    pending_next: Option<(u32, [u64; 2], u64, u64)>,
}

impl<'a> PrefixDelimChunkCursor<'a> {
    /// Creates a fresh cursor for one dictionary flush.
    const fn new(
        cached: Option<&'a CachedPrefixDelimDict>,
        pattern: PrefixDelimPattern,
        is_sorted: bool,
    ) -> Self {
        Self {
            cached,
            pattern,
            is_sorted,
            fp_scratch: None,
            pending_next: None,
        }
    }

    /// Resolves `(fp128, byte_len, char_len)` for the first code of a run,
    /// returning `Ok(None)` when `first_code` is SQL `NULL`.
    ///
    /// # Errors
    ///
    /// Propagates dictionary lookup or front-coded resolution errors.
    fn resolve_run_head(
        &mut self,
        acc: &mut DictGroupAccumulator,
        dict_slice: &DictValuesSlice,
        first_code: u32,
    ) -> DataFusionResult<Option<([u64; 2], u64, u64)>> {
        if let Some(cdict) = self.cached {
            let Some(fp) = cdict.fp128(first_code) else {
                return Ok(None);
            };
            let Some((blen, clen)) =
                acc.resolve_code_orig_lens(dict_slice, first_code, &mut self.fp_scratch)?
            else {
                return Ok(None);
            };
            return Ok(Some((fp, blen, clen)));
        }
        if let Some((p_code, p_fp, p_blen, p_clen)) = self.pending_next.take()
            && p_code == first_code
        {
            return Ok(Some((p_fp, p_blen, p_clen)));
        }
        acc.eval_uncached_prefix_delim_code(
            dict_slice,
            first_code,
            self.pattern,
            &mut self.fp_scratch,
        )
    }

    /// Tests whether subsequent code `c` belongs to the active run headed by
    /// `(first_code, resolved_fp)`, returning `Ok(Some((byte_len, char_len)))`
    /// on match or `Ok(None)` on run boundary (saving lookahead state when
    /// uncached).
    ///
    /// # Errors
    ///
    /// Propagates dictionary lookup or front-coded resolution errors.
    fn try_match_next_code(
        &mut self,
        acc: &mut DictGroupAccumulator,
        dict_slice: &DictValuesSlice,
        first_code: u32,
        resolved_fp: [u64; 2],
        c: u32,
    ) -> DataFusionResult<Option<(u64, u64)>> {
        if let Some(cdict) = self.cached {
            if cdict.fp128(c) == Some(resolved_fp)
                && dict_codes_equal_derived_bytes(
                    dict_slice,
                    first_code,
                    c,
                    self.pattern,
                    true,
                    &mut self.fp_scratch,
                )?
            {
                return acc.resolve_code_orig_lens(dict_slice, c, &mut self.fp_scratch);
            }
            return Ok(None);
        }
        let Some((next_fp, next_blen, next_clen)) =
            acc.eval_uncached_prefix_delim_code(dict_slice, c, self.pattern, &mut self.fp_scratch)?
        else {
            return Ok(None);
        };
        if next_fp == resolved_fp
            && dict_codes_equal_derived_bytes(
                dict_slice,
                first_code,
                c,
                self.pattern,
                true,
                &mut self.fp_scratch,
            )?
        {
            Ok(Some((next_blen, next_clen)))
        } else {
            self.pending_next = Some((c, next_fp, next_blen, next_clen));
            Ok(None)
        }
    }
}

/// Validated native scalar kernel configuration for
/// [`DictGroupAccumulator::try_consume_live_codes_native_scalar`].
#[derive(Clone, Copy)]
struct NativeScalarMode {
    /// Native scalar kernel to evaluate per dictionary code.
    kernel: NativeKernel,
    /// Whether integer length outputs use `Int64` (`true`) or `Int32` (`false`).
    is_i64: bool,
}

impl NativeScalarMode {
    /// Validates `kernel` output type and performs an `O(1)` `Int32` overflow
    /// guard against `dict_slice`, returning `Ok(None)` when evaluation must
    /// fall back to generic DataFusion expressions.
    ///
    /// # Errors
    ///
    /// Propagates expression output type resolution errors.
    fn resolve(
        kernel: NativeKernel,
        dict_slice: &DictValuesSlice,
        expr: &dyn PhysicalExpr,
        source_field: &FieldRef,
    ) -> DataFusionResult<Option<Self>> {
        let input_schema = Schema::new(vec![Arc::clone(source_field)]);
        let out_dt = expr.data_type(&input_schema)?;
        let is_i64 = match kernel {
            NativeKernel::ByteLength | NativeKernel::BitLength | NativeKernel::CharLength => {
                match out_dt {
                    DataType::Int32 => false,
                    DataType::Int64 => true,
                    _ => return Ok(None),
                }
            }
            NativeKernel::IsNonEmpty | NativeKernel::IsEmpty => {
                if out_dt != DataType::Boolean {
                    return Ok(None);
                }
                false
            }
            _ => return Ok(None),
        };

        // Guard against `Int32` length/bit-length overflow in O(1) before
        // mutating any accumulator state so overflowing dicts fall back cleanly.
        if !is_i64
            && matches!(
                kernel,
                NativeKernel::ByteLength | NativeKernel::BitLength | NativeKernel::CharLength
            )
        {
            let total_data_bytes = match dict_slice {
                DictValuesSlice::Flat(r) => r.flat().bytes.len(),
                DictValuesSlice::VarBinView { values, .. } => values
                    .data_buffers()
                    .iter()
                    .map(vortex::array::buffer::BufferHandle::len)
                    .sum(),
                DictValuesSlice::FrontCodedFingerprints(_) => return Ok(None),
            };
            let max_safe = (i32::MAX as usize) / 8;
            if total_data_bytes > max_safe {
                return Ok(None);
            }
        }
        Ok(Some(Self { kernel, is_i64 }))
    }

    /// Evaluates `self.kernel` on dictionary `code`, returning `Ok(None)` if
    /// integer conversion overflows and requires fallback.
    ///
    /// # Errors
    ///
    /// Propagates dictionary length lookup errors.
    #[inline]
    fn eval_code(
        self,
        dict_slice: &DictValuesSlice,
        code: u32,
    ) -> DataFusionResult<Option<GroupKey>> {
        match self.kernel {
            NativeKernel::ByteLength => {
                let Some(len) = dict_slice.byte_len(code)? else {
                    return Ok(Some(GroupKey::Null));
                };
                Ok(if self.is_i64 {
                    i64::try_from(len).ok().map(GroupKey::Int64)
                } else {
                    i32::try_from(len).ok().map(GroupKey::Int32)
                })
            }
            NativeKernel::BitLength => {
                let Some(len) = dict_slice.byte_len(code)? else {
                    return Ok(Some(GroupKey::Null));
                };
                let Some(bits) = len.checked_mul(8) else {
                    return Ok(None);
                };
                Ok(if self.is_i64 {
                    i64::try_from(bits).ok().map(GroupKey::Int64)
                } else {
                    i32::try_from(bits).ok().map(GroupKey::Int32)
                })
            }
            NativeKernel::CharLength => {
                let Some(len) = dict_slice.char_len(code)? else {
                    return Ok(Some(GroupKey::Null));
                };
                Ok(if self.is_i64 {
                    i64::try_from(len).ok().map(GroupKey::Int64)
                } else {
                    i32::try_from(len).ok().map(GroupKey::Int32)
                })
            }
            NativeKernel::IsNonEmpty => {
                let Some(len) = dict_slice.byte_len(code)? else {
                    return Ok(Some(GroupKey::Null));
                };
                Ok(Some(GroupKey::Bool(len > 0)))
            }
            NativeKernel::IsEmpty => {
                let Some(len) = dict_slice.byte_len(code)? else {
                    return Ok(Some(GroupKey::Null));
                };
                Ok(Some(GroupKey::Bool(len == 0)))
            }
            _ => Ok(None),
        }
    }
}

/// Compares two scalar [`GroupKey`] values produced by [`NativeScalarMode`]
/// for adjacent run-collapse equality.
#[inline]
const fn scalar_group_keys_equal(a: GroupKey, b: GroupKey) -> bool {
    matches!(
        (a, b),
        (GroupKey::Int32(x), GroupKey::Int32(y)) if x == y
    ) || matches!(
        (a, b),
        (GroupKey::Int64(x), GroupKey::Int64(y)) if x == y
    ) || matches!(
        (a, b),
        (GroupKey::Bool(x), GroupKey::Bool(y)) if x == y
    ) || matches!((a, b), (GroupKey::Null, GroupKey::Null))
}

/// Downcasts `array` to typed Arrow accessor `A` and compares elements `a` and
/// `b` by value equality.
#[inline]
fn typed_array_eq<A>(array: &dyn Array, a: usize, b: usize) -> bool
where
    A: arrow::array::Array + 'static,
    for<'x> &'x A: arrow::array::ArrayAccessor,
    for<'x> <&'x A as arrow::array::ArrayAccessor>::Item: PartialEq,
{
    use arrow::array::ArrayAccessor as _;
    array
        .as_any()
        .downcast_ref::<A>()
        .is_some_and(|arr| arr.value(a) == arr.value(b))
}

/// Zero-allocation exact equality check between rows `a` and `b` of an Arrow
/// derived-key `array`, used by [`DictGroupAccumulator::consume_live_codes`] to
/// collapse runs of consecutive dictionary codes that evaluate to the same
/// SQL group key (including `NULL == NULL` and canonicalized float `-0.0 == +0.0`
/// / `NaN == NaN`).
#[inline]
#[must_use]
fn arrow_values_equal(array: &dyn Array, a: usize, b: usize) -> bool {
    let a_null = array.is_null(a);
    let b_null = array.is_null(b);
    if a_null || b_null {
        return a_null && b_null;
    }
    match array.data_type() {
        DataType::Utf8 => typed_array_eq::<StringArray>(array, a, b),
        DataType::Utf8View => typed_array_eq::<StringViewArray>(array, a, b),
        DataType::LargeUtf8 => typed_array_eq::<LargeStringArray>(array, a, b),
        DataType::Binary => typed_array_eq::<BinaryArray>(array, a, b),
        DataType::BinaryView => typed_array_eq::<BinaryViewArray>(array, a, b),
        DataType::LargeBinary => typed_array_eq::<LargeBinaryArray>(array, a, b),
        DataType::Boolean => typed_array_eq::<BooleanArray>(array, a, b),
        DataType::Int8 => typed_array_eq::<Int8Array>(array, a, b),
        DataType::Int16 => typed_array_eq::<Int16Array>(array, a, b),
        DataType::Int32 => typed_array_eq::<Int32Array>(array, a, b),
        DataType::Int64 => typed_array_eq::<Int64Array>(array, a, b),
        DataType::UInt8 => typed_array_eq::<UInt8Array>(array, a, b),
        DataType::UInt16 => typed_array_eq::<UInt16Array>(array, a, b),
        DataType::UInt32 => typed_array_eq::<UInt32Array>(array, a, b),
        DataType::UInt64 => typed_array_eq::<UInt64Array>(array, a, b),
        DataType::Float32 => array
            .as_any()
            .downcast_ref::<Float32Array>()
            .is_some_and(|arr| {
                GroupKey::canonical_f32_bits(arr.value(a))
                    == GroupKey::canonical_f32_bits(arr.value(b))
            }),
        DataType::Float64 => array
            .as_any()
            .downcast_ref::<Float64Array>()
            .is_some_and(|arr| {
                GroupKey::canonical_f64_bits(arr.value(a))
                    == GroupKey::canonical_f64_bits(arr.value(b))
            }),
        DataType::Date32 => typed_array_eq::<Date32Array>(array, a, b),
        DataType::Date64 => typed_array_eq::<Date64Array>(array, a, b),
        DataType::Timestamp(unit, _) => match unit {
            TimeUnit::Second => typed_array_eq::<TimestampSecondArray>(array, a, b),
            TimeUnit::Millisecond => typed_array_eq::<TimestampMillisecondArray>(array, a, b),
            TimeUnit::Microsecond => typed_array_eq::<TimestampMicrosecondArray>(array, a, b),
            TimeUnit::Nanosecond => typed_array_eq::<TimestampNanosecondArray>(array, a, b),
        },
        _ => false,
    }
}

/// Builds a compact 1-column Arrow [`RecordBatch`] containing ONLY the valid
/// live dictionary entries listed in `touched`, typed to `source_field`.
fn build_live_codes_batch(
    dict: &DictValuesSlice,
    touched: &[u32],
    source_field: &FieldRef,
) -> DataFusionResult<RecordBatch> {
    let len = touched.len();
    let col: ArrayRef = match source_field.data_type() {
        DataType::Utf8 => {
            let mut builder = StringBuilder::with_capacity(len, len.saturating_mul(8));
            for &code in touched {
                match dict.get_opt_bytes(code)? {
                    Some(bytes) => {
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 dict entry: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::Utf8View => {
            let mut builder = StringViewBuilder::with_capacity(len);
            for &code in touched {
                match dict.get_opt_bytes(code)? {
                    Some(bytes) => {
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 dict entry: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::LargeUtf8 => {
            let mut builder = LargeStringBuilder::with_capacity(len, len.saturating_mul(8));
            for &code in touched {
                match dict.get_opt_bytes(code)? {
                    Some(bytes) => {
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 dict entry: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::Binary => {
            let mut builder = BinaryBuilder::with_capacity(len, len.saturating_mul(8));
            for &code in touched {
                match dict.get_opt_bytes(code)? {
                    Some(bytes) => builder.append_value(bytes),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::BinaryView => {
            let mut builder = BinaryViewBuilder::with_capacity(len);
            for &code in touched {
                match dict.get_opt_bytes(code)? {
                    Some(bytes) => builder.append_value(bytes),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::LargeBinary => {
            let mut builder = LargeBinaryBuilder::with_capacity(len, len.saturating_mul(8));
            for &code in touched {
                match dict.get_opt_bytes(code)? {
                    Some(bytes) => builder.append_value(bytes),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        other => {
            return Err(DataFusionError::NotImplemented(format!(
                "unsupported dictionary source type: {other:?}"
            )));
        }
    };
    let schema = Arc::new(Schema::new(vec![Arc::clone(source_field)]));
    RecordBatch::try_new(schema, vec![col])
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}
