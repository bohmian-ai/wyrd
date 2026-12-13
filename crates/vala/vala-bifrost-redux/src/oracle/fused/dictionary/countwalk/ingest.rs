#[cfg(test)]
use super::DictWorkDiagnosticCounts;
use super::{
    AggLaneSlot, Arc, Array, ArrayRef, BinaryArray, BinaryBuilder, BinaryViewArray,
    BinaryViewBuilder, BooleanArray, CachedPrefixDelimDict, CancellationToken, DataFusionError,
    DataFusionResult, DataType, Date32Array, Date64Array, DerivedExprChunkEstimator,
    DerivedFpGroupKeys, DictGroupAccumulator, DictGroupAggKind, DictValuesSlice, FieldRef,
    Float32Array, Float64Array, FusedReservation, GroupKey, Int8Array, Int16Array, Int32Array,
    Int64Array, LEN_MINMAX_EMPTY, LargeBinaryArray, LargeBinaryBuilder, LargeStringArray,
    LargeStringBuilder, LengthMetric, NATIVE_DERIVED_CHUNK_CODES, NATIVE_DERIVED_RUN_BATCH,
    NativeKernel, PREFETCH_AHEAD, PendingDerivedRun, PhysicalExpr, PrefixDelimPattern,
    RADIX_CANCEL_POLL_MASK, RecordBatch, Schema, SliceCodeCounter, StringArray, StringBuilder,
    StringViewArray, StringViewBuilder, TimeUnit, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
    UInt16Array, UInt32Array, UInt64Array, detect_native_kernel, extract_prefix_delim_bytes,
    new_null_array, prefetch_slice_element, utf8_char_len,
};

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
        let source_field = ctx.source_field;
        let key_expr = ctx.key_expr;
        let work_diag = ctx.work_diag;
        let cancel = ctx.cancel;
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

            if let Some(expr) = key_expr {
                // Pre-admit `valid_touched` capacity BEFORE allocating, then
                // check dictionary nullability via validity bitmap ONLY
                // (never reading/copying string bytes during filtering).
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
                            total_null_count = total_null_count.saturating_add(u64::from(cnt));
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
                            total_null_count =
                                total_null_count.saturating_add(counter.count_of(code));
                        }
                    }
                }

                let input_schema = Arc::new(Schema::new(vec![Arc::clone(source_field)]));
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
                        let needs_registry = self.has_extremum();
                        let is_sorted = dict_slice.is_sorted();
                        let mut dict_slot: Option<u32> = None;
                        let mut estimator = DerivedExprChunkEstimator::from_expr(expr.as_ref());
                        let mut offset = 0_usize;

                        while offset < valid_touched.len() {
                            if cancel.is_some_and(CancellationToken::is_cancelled) {
                                return Err(DataFusionError::Execution(
                                    "query cancelled".to_owned(),
                                ));
                            }
                            let sample_row_bytes = dict_slice
                                .get_opt_bytes(valid_touched[offset])?
                                .map_or(0, <[u8]>::len);
                            let mut chunk_len = estimator.suggested_chunk_rows(
                                valid_touched.len() - offset,
                                sample_row_bytes,
                            );

                            // Pre-admit estimated chunk batch + expression output +
                            // accumulator growth BEFORE building or evaluating the
                            // chunk, halving `chunk_len` down to 1 when remaining
                            // pool headroom is tighter than the initial target so
                            // expanding expressions fail pre-admission BEFORE
                            // calling `evaluate` if even 1 row exceeds the pool.
                            let (chunk_codes, chunk_input_bytes) =
                                if let Some((ref mut reservation, external_bytes)) = pre_admit {
                                    let reg_growth = if needs_registry && dict_slot.is_none() {
                                        self.registry_growth_bytes(1)
                                            .saturating_add(dict_slice.owned_heap_bytes())
                                    } else {
                                        0
                                    };
                                    loop {
                                        let codes = &valid_touched[offset..offset + chunk_len];
                                        let mut input_bytes = 0_usize;
                                        for &code in codes {
                                            if let Some(bytes) = dict_slice.get_opt_bytes(code)? {
                                                input_bytes =
                                                    input_bytes.saturating_add(bytes.len());
                                            }
                                        }
                                        let compact_est = input_bytes
                                            .saturating_add(chunk_len.saturating_mul(20));
                                        let (eval_est, est_row_bytes) =
                                            estimator.estimate_before_eval(chunk_len, input_bytes);
                                        let acc_growth_est = self
                                            .worst_case_growth_bytes_for_lengths(
                                                chunk_len,
                                                std::iter::repeat_n(est_row_bytes, chunk_len),
                                            );
                                        let pre_target = external_bytes
                                            .saturating_add(valid_touched_bytes)
                                            .saturating_add(self.allocated_bytes())
                                            .saturating_add(compact_est)
                                            .saturating_add(eval_est)
                                            .saturating_add(acc_growth_est)
                                            .saturating_add(reg_growth);
                                        match reservation.sync(pre_target) {
                                            Ok(()) => break (codes, input_bytes),
                                            Err(_) if chunk_len > 1 => {
                                                chunk_len = (chunk_len / 2).max(1);
                                            }
                                            Err(err) => return Err(err),
                                        }
                                    }
                                } else {
                                    let codes = &valid_touched[offset..offset + chunk_len];
                                    let mut input_bytes = 0_usize;
                                    for &code in codes {
                                        if let Some(bytes) = dict_slice.get_opt_bytes(code)? {
                                            input_bytes = input_bytes.saturating_add(bytes.len());
                                        }
                                    }
                                    (codes, input_bytes)
                                };

                            let compact_batch =
                                build_live_codes_batch(&dict_slice, chunk_codes, source_field)?;
                            let evaluated = expr.evaluate(&compact_batch)?.into_array(chunk_len)?;
                            let eval_bytes = evaluated.get_array_memory_size();
                            estimator.record_chunk(chunk_len, chunk_input_bytes, eval_bytes);

                            // Reconcile exact post-evaluation output + arena growth
                            // BEFORE interning any keys from this chunk.
                            if let Some((ref mut reservation, external_bytes)) = pre_admit {
                                let compact_bytes = compact_batch.get_array_memory_size();
                                let acc_growth = self.estimate_arrow_growth(&evaluated);
                                let reg_growth = if needs_registry && dict_slot.is_none() {
                                    self.registry_growth_bytes(1)
                                        .saturating_add(dict_slice.owned_heap_bytes())
                                } else {
                                    0
                                };
                                let target = external_bytes
                                    .saturating_add(valid_touched_bytes)
                                    .saturating_add(self.allocated_bytes())
                                    .saturating_add(compact_bytes)
                                    .saturating_add(eval_bytes)
                                    .saturating_add(acc_growth)
                                    .saturating_add(reg_growth);
                                reservation.sync(target)?;
                            }
                            if let Some(diag) = work_diag {
                                diag.deferred_materializations.add(chunk_len);
                            }
                            let active_dict_slot = if needs_registry {
                                Some(*dict_slot.get_or_insert_with(|| {
                                    self.registry.register(dict_slice.clone())
                                }))
                            } else {
                                None
                            };
                            let eval_ref = evaluated.as_ref();

                            let needs_len = self.has_length_agg();
                            // Walk evaluated keys with adjacent equal-derived-key run
                            // collapse so consecutive dictionary codes mapping to the
                            // same derived key perform ONE hash-table intern and ONE
                            // count/length fold.
                            let mut run_start = 0_usize;
                            while run_start < chunk_len {
                                if (run_start & RADIX_CANCEL_POLL_MASK) == 0
                                    && cancel.is_some_and(CancellationToken::is_cancelled)
                                {
                                    return Err(DataFusionError::Execution(
                                        "query cancelled".to_owned(),
                                    ));
                                }
                                let first_code = chunk_codes[run_start];
                                let first_freq = counter.count_of(first_code);
                                let mut run_count = first_freq;
                                let mut run_min_code = first_code;
                                let mut run_max_code = first_code;
                                let mut run_byte_sum = 0_u128;
                                let mut run_byte_min = LEN_MINMAX_EMPTY;
                                let mut run_byte_max = 0_u64;
                                let mut run_char_sum = 0_u128;
                                let mut run_char_min = LEN_MINMAX_EMPTY;
                                let mut run_char_max = 0_u64;
                                if needs_len {
                                    if self.has_byte_len_agg
                                        && let Some(blen) = dict_slice.byte_len(first_code)?
                                    {
                                        run_byte_sum = run_byte_sum.saturating_add(
                                            u128::from(blen) * u128::from(first_freq),
                                        );
                                        run_byte_min = blen;
                                        run_byte_max = blen;
                                    }
                                    if self.has_char_len_agg
                                        && let Some(clen) = dict_slice.char_len(first_code)?
                                    {
                                        run_char_sum = run_char_sum.saturating_add(
                                            u128::from(clen) * u128::from(first_freq),
                                        );
                                        run_char_min = clen;
                                        run_char_max = clen;
                                    }
                                }
                                let mut next_idx = run_start + 1;
                                while next_idx < chunk_len
                                    && arrow_values_equal(eval_ref, run_start, next_idx)
                                {
                                    if (next_idx & RADIX_CANCEL_POLL_MASK) == 0
                                        && cancel.is_some_and(CancellationToken::is_cancelled)
                                    {
                                        return Err(DataFusionError::Execution(
                                            "query cancelled".to_owned(),
                                        ));
                                    }
                                    if next_idx + PREFETCH_AHEAD < chunk_len {
                                        prefetch_slice_element(
                                            chunk_codes,
                                            next_idx + PREFETCH_AHEAD,
                                        );
                                    }
                                    let c = chunk_codes[next_idx];
                                    let freq = counter.count_of(c);
                                    run_count = run_count.saturating_add(freq);
                                    if needs_registry && is_sorted {
                                        run_min_code = run_min_code.min(c);
                                        run_max_code = run_max_code.max(c);
                                    }
                                    if needs_len {
                                        if self.has_byte_len_agg
                                            && let Some(blen) = dict_slice.byte_len(c)?
                                        {
                                            run_byte_sum = run_byte_sum.saturating_add(
                                                u128::from(blen) * u128::from(freq),
                                            );
                                            run_byte_min = run_byte_min.min(blen);
                                            run_byte_max = run_byte_max.max(blen);
                                        }
                                        if self.has_char_len_agg
                                            && let Some(clen) = dict_slice.char_len(c)?
                                        {
                                            run_char_sum = run_char_sum.saturating_add(
                                                u128::from(clen) * u128::from(freq),
                                            );
                                            run_char_min = run_char_min.min(clen);
                                            run_char_max = run_char_max.max(clen);
                                        }
                                    }
                                    next_idx += 1;
                                }
                                if run_start + PREFETCH_AHEAD < chunk_len {
                                    prefetch_slice_element(chunk_codes, run_start + PREFETCH_AHEAD);
                                }
                                #[cfg(test)]
                                {
                                    self.derived_key_interns =
                                        self.derived_key_interns.saturating_add(1);
                                }
                                let (group_id, is_new) = self.keys.intern_arrow_value(
                                    eval_ref,
                                    run_start,
                                    &self.registry,
                                )?;
                                if is_new {
                                    self.push_new_group();
                                }
                                for lane in &mut self.count_lanes {
                                    lane[group_id] = lane[group_id].saturating_add(run_count);
                                }
                                if needs_len {
                                    self.fold_length_run(
                                        group_id,
                                        run_count,
                                        (run_byte_sum, run_byte_min, run_byte_max),
                                        (run_char_sum, run_char_min, run_char_max),
                                    );
                                }
                                if needs_registry {
                                    if is_sorted {
                                        self.update_extremums_from_dict_code(
                                            group_id,
                                            active_dict_slot,
                                            run_min_code,
                                        )?;
                                        if run_max_code != run_min_code {
                                            self.update_extremums_from_dict_code(
                                                group_id,
                                                active_dict_slot,
                                                run_max_code,
                                            )?;
                                        }
                                    } else {
                                        for (ext_idx, &c) in
                                            chunk_codes[run_start..next_idx].iter().enumerate()
                                        {
                                            if (ext_idx & RADIX_CANCEL_POLL_MASK) == 0
                                                && cancel
                                                    .is_some_and(CancellationToken::is_cancelled)
                                            {
                                                return Err(DataFusionError::Execution(
                                                    "query cancelled".to_owned(),
                                                ));
                                            }
                                            self.update_extremums_from_dict_code(
                                                group_id,
                                                active_dict_slot,
                                                c,
                                            )?;
                                        }
                                    }
                                }
                                run_start = next_idx;
                            }

                            drop(evaluated);
                            drop(compact_batch);
                            if let Some((ref mut reservation, external_bytes)) = pre_admit {
                                reservation.sync(
                                    external_bytes
                                        .saturating_add(valid_touched_bytes)
                                        .saturating_add(self.allocated_bytes()),
                                )?;
                            }
                            offset += chunk_len;
                        }
                    }
                }
            } else {
                // Direct dictionary grouping (no key_expr): pin the dictionary
                // slice once and store zero-copy `GroupKey::DictStr` handles
                // (zero `StringArena` bytes) using a 16-ahead software-pipelined
                // prefetch ring over `FlatTagTable`.
                let dict_slot = self.registry.register(dict_slice.clone());
                let cached_hashes = dict_slice.entry_hashes();
                let mut ring = [(0_u32, 0_u64, 0_u64); PREFETCH_AHEAD];
                let mut ring_len = 0_usize;
                let mut ring_head = 0_usize;

                if dense {
                    let counts = counter.counts();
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
                                    u32::try_from(idx + PREFETCH_AHEAD)
                                        .expect("dictionary code fits in u32"),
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
                                total_null_count = total_null_count.saturating_add(count);
                                continue;
                            };
                            self.keys.hash_bytes(bytes)
                        };
                        self.keys.prefetch(hash);
                        if ring_len == PREFETCH_AHEAD {
                            let (ev_code, ev_count, ev_hash) = ring[ring_head];
                            let ev_bytes = dict_slice.get_opt_bytes(ev_code)?.unwrap_or(&[]);
                            let (group_id, is_new) = self.keys.intern_dict_str_with_hash_lazy(
                                ev_bytes,
                                ev_hash,
                                ev_code,
                                &self.registry,
                                || dict_slot,
                            );
                            self.update_group_from_dict_code(
                                group_id,
                                is_new,
                                ev_count,
                                Some(dict_slot),
                                ev_code,
                            )?;
                            ring[ring_head] = (code, count, hash);
                            ring_head = (ring_head + 1) & (PREFETCH_AHEAD - 1);
                        } else {
                            let tail = (ring_head + ring_len) & (PREFETCH_AHEAD - 1);
                            ring[tail] = (code, count, hash);
                            ring_len += 1;
                        }
                    }
                } else {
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
                                total_null_count = total_null_count.saturating_add(count);
                                continue;
                            };
                            self.keys.hash_bytes(bytes)
                        };
                        self.keys.prefetch(hash);
                        if ring_len == PREFETCH_AHEAD {
                            let (ev_code, ev_count, ev_hash) = ring[ring_head];
                            let ev_bytes = dict_slice.get_opt_bytes(ev_code)?.unwrap_or(&[]);
                            let (group_id, is_new) = self.keys.intern_dict_str_with_hash_lazy(
                                ev_bytes,
                                ev_hash,
                                ev_code,
                                &self.registry,
                                || dict_slot,
                            );
                            self.update_group_from_dict_code(
                                group_id,
                                is_new,
                                ev_count,
                                Some(dict_slot),
                                ev_code,
                            )?;
                            ring[ring_head] = (code, count, hash);
                            ring_head = (ring_head + 1) & (PREFETCH_AHEAD - 1);
                        } else {
                            let tail = (ring_head + ring_len) & (PREFETCH_AHEAD - 1);
                            ring[tail] = (code, count, hash);
                            ring_len += 1;
                        }
                    }
                }

                // Drain remaining pipelined entries in exact order.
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
                    self.update_group_from_dict_code(
                        group_id,
                        is_new,
                        ev_count,
                        Some(dict_slot),
                        ev_code,
                    )?;
                }
            }
        }

        if total_null_count > 0 {
            self.consume_null_rows(total_null_count, source_field, key_expr, pre_admit)?;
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
                .intern_fp(run.fp, active_dict_slot, run.rep_code);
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

    /// Zero-copy native Pass-2 live-code countwalk for
    /// [`NativeKernel::PrefixDelimExtract`] (anchored URL host extraction),
    /// bypassing Arrow `StringViewBuilder` payload copying and DataFusion regex
    /// evaluation.
    ///
    /// Reuses [`Self::derived_key_cache`] across workers and flushes so each
    /// shared dictionary's `16 B/code` derived `Fp128` key image is built once
    /// per query in a single sweep with adjacent-value fingerprint reuse,
    /// groups shuffled live codes within each admitted chunk by their full
    /// fingerprint, and folds runs with one intern per derived key. Sorted
    /// dictionaries preserve source order for extremum comparisons.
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
        let work_diag = ctx.work_diag;
        let cancel = ctx.cancel;
        #[cfg(test)]
        {
            self.native_derived_flushes = self.native_derived_flushes.saturating_add(1);
        }

        let dict_len = dict_slice.len();
        let cached: Option<Arc<CachedPrefixDelimDict>> =
            if let Some(cache) = self.derived_key_cache.as_ref() {
                if let Some(hit) = cache.get_if_cached(dict_slice.identity_key()) {
                    Some(hit)
                } else if counter.is_dense() || valid_touched.len().saturating_mul(16) >= dict_len {
                    cache.get_or_build_prefix_delim(dict_slice, pattern, cancel)?
                } else {
                    None
                }
            } else {
                None
            };

        // Never scan the full dictionary payload on uncached sparse flushes:
        // check newline semantics only on the live entries actually evaluated.
        let check_tail_newline = true;

        let needs_len = self.has_length_agg();
        let is_sorted = dict_slice.is_sorted();
        let local_bytes = valid_touched.capacity().saturating_mul(size_of::<u32>());
        let mut dict_slot: Option<u32> = None;
        let mut fp_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch> = None;
        let mut offset = 0_usize;

        while offset < valid_touched.len() {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let remaining = valid_touched.len() - offset;
            let mut chunk_len = remaining.min(NATIVE_DERIVED_CHUNK_CODES);

            if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
                let reg_growth = if dict_slot.is_none() {
                    self.registry_growth_bytes(1)
                        .saturating_add(dict_slice.owned_heap_bytes())
                } else {
                    0
                };
                loop {
                    let acc_growth_est = self.worst_case_growth_bytes_for_lengths(
                        chunk_len,
                        std::iter::repeat_n(0_usize, chunk_len),
                    );
                    let pre_target = (*external_bytes)
                        .saturating_add(local_bytes)
                        .saturating_add(self.allocated_bytes())
                        .saturating_add(acc_growth_est)
                        .saturating_add(reg_growth);
                    match reservation.sync(pre_target) {
                        Ok(()) => break,
                        Err(_) if chunk_len > 1 => {
                            chunk_len = (chunk_len / 2).max(1);
                        }
                        Err(err) => return Err(err),
                    }
                }
            }

            if let Some(diag) = work_diag {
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

            let mut run_start = 0_usize;
            let mut pending_next: Option<(u32, [u64; 2], u64, u64)> = None;
            let mut run_batch = [PendingDerivedRun::EMPTY; NATIVE_DERIVED_RUN_BATCH];
            let mut batch_len = 0_usize;
            while run_start < chunk_len {
                if (run_start & RADIX_CANCEL_POLL_MASK) == 0
                    && cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if run_start + PREFETCH_AHEAD < chunk_len {
                    dict_slice.prefetch_code(chunk_codes[run_start + PREFETCH_AHEAD]);
                }
                let first_code = chunk_codes[run_start];
                let first_fp = cached.as_ref().and_then(|cdict| cdict.fp128(first_code));
                let (resolved_fp, first_byte_len, first_char_len): ([u64; 2], u64, u64) =
                    if let Some(fp) = first_fp {
                        let (blen, clen) = if needs_len {
                            if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
                                let scratch =
                                    fp_scratch.get_or_insert_with(|| fp_entry.resolution_scratch());
                                let Some(lens) = fp_entry.with_resolved_entry_bytes(
                                    first_code,
                                    scratch,
                                    |opt| opt.map(|bytes| self.orig_lens(bytes)),
                                )?
                                else {
                                    run_start += 1;
                                    continue;
                                };
                                lens
                            } else {
                                let Some(orig) = dict_slice.get_opt_bytes(first_code)? else {
                                    run_start += 1;
                                    continue;
                                };
                                self.orig_lens(orig)
                            }
                        } else {
                            (0, 0)
                        };
                        (fp, blen, clen)
                    } else {
                        if cached.is_some() {
                            // Cached table marked `first_code` invalid (NULL).
                            run_start += 1;
                            continue;
                        }
                        if let Some((p_code, p_fp, p_blen, p_clen)) = pending_next.take()
                            && p_code == first_code
                        {
                            (p_fp, p_blen, p_clen)
                        } else if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice
                        {
                            let scratch =
                                fp_scratch.get_or_insert_with(|| fp_entry.resolution_scratch());
                            let Some(resolved) =
                                fp_entry.with_resolved_entry_bytes(first_code, scratch, |opt| {
                                    opt.map(|bytes| {
                                        let (out, _) = extract_prefix_delim_bytes(
                                            bytes,
                                            pattern,
                                            check_tail_newline,
                                        );
                                        let fp = crate::oracle::vortex_scan::fp128_bytes(out);
                                        let (blen, clen) = if needs_len {
                                            self.orig_lens(bytes)
                                        } else {
                                            (0, 0)
                                        };
                                        (fp, blen, clen)
                                    })
                                })?
                            else {
                                run_start += 1;
                                continue;
                            };
                            resolved
                        } else {
                            let Some(orig) = dict_slice.get_opt_bytes(first_code)? else {
                                run_start += 1;
                                continue;
                            };
                            let (out, _) =
                                extract_prefix_delim_bytes(orig, pattern, check_tail_newline);
                            let fp = crate::oracle::vortex_scan::fp128_bytes(out);
                            let (blen, clen) = if needs_len {
                                self.orig_lens(orig)
                            } else {
                                (0, 0)
                            };
                            (fp, blen, clen)
                        }
                    };

                let first_freq = counter.count_of(first_code);
                let mut run_count = first_freq;
                let mut run_min_code = first_code;
                let mut run_max_code = first_code;
                let mut run_byte_sum = 0_u128;
                let mut run_byte_min = LEN_MINMAX_EMPTY;
                let mut run_byte_max = 0_u64;
                let mut run_char_sum = 0_u128;
                let mut run_char_min = LEN_MINMAX_EMPTY;
                let mut run_char_max = 0_u64;
                if needs_len {
                    if self.has_byte_len_agg {
                        run_byte_sum = u128::from(first_byte_len) * u128::from(first_freq);
                        run_byte_min = first_byte_len;
                        run_byte_max = first_byte_len;
                    }
                    if self.has_char_len_agg {
                        run_char_sum = u128::from(first_char_len) * u128::from(first_freq);
                        run_char_min = first_char_len;
                        run_char_max = first_char_len;
                    }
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
                    let matched: Option<(u64, u64)> = if let Some(ref cdict) = cached {
                        if cdict.fp128(c) == Some(resolved_fp) {
                            if needs_len {
                                if let DictValuesSlice::FrontCodedFingerprints(fp_entry) =
                                    dict_slice
                                {
                                    let scratch = fp_scratch
                                        .get_or_insert_with(|| fp_entry.resolution_scratch());
                                    let Some(lens) =
                                        fp_entry.with_resolved_entry_bytes(c, scratch, |opt| {
                                            opt.map(|bytes| self.orig_lens(bytes))
                                        })?
                                    else {
                                        break;
                                    };
                                    Some(lens)
                                } else {
                                    let Some(orig) = dict_slice.get_opt_bytes(c)? else {
                                        break;
                                    };
                                    Some(self.orig_lens(orig))
                                }
                            } else {
                                Some((0, 0))
                            }
                        } else {
                            None
                        }
                    } else {
                        let (next_fp, next_blen, next_clen) =
                            if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
                                let scratch =
                                    fp_scratch.get_or_insert_with(|| fp_entry.resolution_scratch());
                                let Some(resolved) =
                                    fp_entry.with_resolved_entry_bytes(c, scratch, |opt| {
                                        opt.map(|bytes| {
                                            let (out, _) = extract_prefix_delim_bytes(
                                                bytes,
                                                pattern,
                                                check_tail_newline,
                                            );
                                            let fp = crate::oracle::vortex_scan::fp128_bytes(out);
                                            let (bl, cl) = if needs_len {
                                                self.orig_lens(bytes)
                                            } else {
                                                (0, 0)
                                            };
                                            (fp, bl, cl)
                                        })
                                    })?
                                else {
                                    break;
                                };
                                resolved
                            } else {
                                let Some(orig) = dict_slice.get_opt_bytes(c)? else {
                                    break;
                                };
                                let (out, _) =
                                    extract_prefix_delim_bytes(orig, pattern, check_tail_newline);
                                let fp = crate::oracle::vortex_scan::fp128_bytes(out);
                                let (bl, cl) = if needs_len {
                                    self.orig_lens(orig)
                                } else {
                                    (0, 0)
                                };
                                (fp, bl, cl)
                            };
                        if next_fp == resolved_fp {
                            Some((next_blen, next_clen))
                        } else {
                            pending_next = Some((c, next_fp, next_blen, next_clen));
                            None
                        }
                    };
                    let Some((blen, clen)) = matched else {
                        break;
                    };
                    let freq = counter.count_of(c);
                    run_count = run_count.saturating_add(freq);
                    if is_sorted {
                        run_min_code = run_min_code.min(c);
                        run_max_code = run_max_code.max(c);
                    }
                    if needs_len {
                        if self.has_byte_len_agg {
                            run_byte_sum =
                                run_byte_sum.saturating_add(u128::from(blen) * u128::from(freq));
                            run_byte_min = run_byte_min.min(blen);
                            run_byte_max = run_byte_max.max(blen);
                        }
                        if self.has_char_len_agg {
                            run_char_sum =
                                run_char_sum.saturating_add(u128::from(clen) * u128::from(freq));
                            run_char_min = run_char_min.min(clen);
                            run_char_max = run_char_max.max(clen);
                        }
                    }
                    next_idx += 1;
                }

                run_batch[batch_len] = PendingDerivedRun {
                    fp: resolved_fp,
                    rep_code: first_code,
                    run_count,
                    run_start,
                    next_idx,
                    min_code: run_min_code,
                    max_code: run_max_code,
                    byte_sum: run_byte_sum,
                    byte_min: run_byte_min,
                    byte_max: run_byte_max,
                    char_sum: run_char_sum,
                    char_min: run_char_min,
                    char_max: run_char_max,
                };
                batch_len += 1;
                run_start = next_idx;

                if batch_len == NATIVE_DERIVED_RUN_BATCH || run_start >= chunk_len {
                    self.flush_pending_derived_runs(
                        &run_batch[..batch_len],
                        chunk_codes,
                        active_dict_slot,
                        pattern,
                        is_sorted,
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
                    pattern,
                    is_sorted,
                    cancel,
                )?;
            }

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
        let work_diag = ctx.work_diag;
        let cancel = ctx.cancel;
        let input_schema = Schema::new(vec![Arc::clone(ctx.source_field)]);
        let out_dt = expr.data_type(&input_schema)?;
        let is_i64 = match kernel {
            NativeKernel::ByteLength | NativeKernel::BitLength | NativeKernel::CharLength => {
                match out_dt {
                    DataType::Int32 => false,
                    DataType::Int64 => true,
                    _ => return Ok(false),
                }
            }
            NativeKernel::IsNonEmpty | NativeKernel::IsEmpty => {
                if out_dt != DataType::Boolean {
                    return Ok(false);
                }
                false
            }
            _ => return Ok(false),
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
                DictValuesSlice::FrontCodedFingerprints(_) => return Ok(false),
            };
            let max_safe = (i32::MAX as usize) / 8;
            if total_data_bytes > max_safe {
                return Ok(false);
            }
        }

        let eval_code = |code: u32| -> DataFusionResult<Option<GroupKey>> {
            match kernel {
                NativeKernel::ByteLength => {
                    let Some(len) = dict_slice.byte_len(code)? else {
                        return Ok(Some(GroupKey::Null));
                    };
                    if is_i64 {
                        Ok(i64::try_from(len).ok().map(GroupKey::Int64))
                    } else {
                        Ok(i32::try_from(len).ok().map(GroupKey::Int32))
                    }
                }
                NativeKernel::BitLength => {
                    let Some(len) = dict_slice.byte_len(code)? else {
                        return Ok(Some(GroupKey::Null));
                    };
                    let Some(bits) = len.checked_mul(8) else {
                        return Ok(None);
                    };
                    if is_i64 {
                        Ok(i64::try_from(bits).ok().map(GroupKey::Int64))
                    } else {
                        Ok(i32::try_from(bits).ok().map(GroupKey::Int32))
                    }
                }
                NativeKernel::CharLength => {
                    let Some(len) = dict_slice.char_len(code)? else {
                        return Ok(Some(GroupKey::Null));
                    };
                    if is_i64 {
                        Ok(i64::try_from(len).ok().map(GroupKey::Int64))
                    } else {
                        Ok(i32::try_from(len).ok().map(GroupKey::Int32))
                    }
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
        };

        #[cfg(test)]
        {
            self.native_derived_flushes = self.native_derived_flushes.saturating_add(1);
        }

        let needs_registry = self.has_extremum();
        let needs_len = self.has_length_agg();
        let is_sorted = dict_slice.is_sorted();
        let mut dict_slot: Option<u32> = None;
        let mut offset = 0_usize;

        while offset < valid_touched.len() {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let remaining = valid_touched.len() - offset;
            let mut chunk_len = remaining.min(NATIVE_DERIVED_CHUNK_CODES);

            if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
                let reg_growth = if needs_registry && dict_slot.is_none() {
                    self.registry_growth_bytes(1)
                        .saturating_add(dict_slice.owned_heap_bytes())
                } else {
                    0
                };
                loop {
                    let acc_growth_est =
                        self.worst_case_growth_bytes_for_lengths(chunk_len, std::iter::empty());
                    let pre_target = (*external_bytes)
                        .saturating_add(valid_touched_bytes)
                        .saturating_add(self.allocated_bytes())
                        .saturating_add(acc_growth_est)
                        .saturating_add(reg_growth);
                    match reservation.sync(pre_target) {
                        Ok(()) => break,
                        Err(_) if chunk_len > 1 => {
                            chunk_len = (chunk_len / 2).max(1);
                        }
                        Err(err) => return Err(err),
                    }
                }
            }

            if let Some(diag) = work_diag {
                diag.deferred_materializations.add(chunk_len);
            }
            let active_dict_slot = if needs_registry {
                Some(*dict_slot.get_or_insert_with(|| self.registry.register(dict_slice.clone())))
            } else {
                None
            };
            let chunk_codes = &valid_touched[offset..offset + chunk_len];

            let mut run_start = 0_usize;
            while run_start < chunk_len {
                if (run_start & RADIX_CANCEL_POLL_MASK) == 0
                    && cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let first_code = chunk_codes[run_start];
                let Some(first_key) = eval_code(first_code)? else {
                    return Ok(false);
                };
                let first_freq = counter.count_of(first_code);
                let mut run_count = first_freq;
                let mut run_min_code = first_code;
                let mut run_max_code = first_code;
                let mut run_byte_sum = 0_u128;
                let mut run_byte_min = LEN_MINMAX_EMPTY;
                let mut run_byte_max = 0_u64;
                let mut run_char_sum = 0_u128;
                let mut run_char_min = LEN_MINMAX_EMPTY;
                let mut run_char_max = 0_u64;
                if needs_len {
                    if self.has_byte_len_agg
                        && let Some(blen) = dict_slice.byte_len(first_code)?
                    {
                        run_byte_sum =
                            run_byte_sum.saturating_add(u128::from(blen) * u128::from(first_freq));
                        run_byte_min = blen;
                        run_byte_max = blen;
                    }
                    if self.has_char_len_agg
                        && let Some(clen) = dict_slice.char_len(first_code)?
                    {
                        run_char_sum =
                            run_char_sum.saturating_add(u128::from(clen) * u128::from(first_freq));
                        run_char_min = clen;
                        run_char_max = clen;
                    }
                }

                let mut next_idx = run_start + 1;
                while next_idx < chunk_len {
                    if (next_idx & RADIX_CANCEL_POLL_MASK) == 0
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    let c = chunk_codes[next_idx];
                    let Some(next_key) = eval_code(c)? else {
                        break;
                    };
                    let same =
                        matches!(
                            (first_key, next_key),
                            (GroupKey::Int32(a), GroupKey::Int32(b)) if a == b
                        ) || matches!(
                            (first_key, next_key),
                            (GroupKey::Int64(a), GroupKey::Int64(b)) if a == b
                        ) || matches!(
                            (first_key, next_key),
                            (GroupKey::Bool(a), GroupKey::Bool(b)) if a == b
                        ) || matches!((first_key, next_key), (GroupKey::Null, GroupKey::Null));
                    if !same {
                        break;
                    }
                    let freq = counter.count_of(c);
                    run_count = run_count.saturating_add(freq);
                    if needs_registry && is_sorted {
                        run_min_code = run_min_code.min(c);
                        run_max_code = run_max_code.max(c);
                    }
                    if needs_len {
                        if self.has_byte_len_agg
                            && let Some(blen) = dict_slice.byte_len(c)?
                        {
                            run_byte_sum =
                                run_byte_sum.saturating_add(u128::from(blen) * u128::from(freq));
                            run_byte_min = run_byte_min.min(blen);
                            run_byte_max = run_byte_max.max(blen);
                        }
                        if self.has_char_len_agg
                            && let Some(clen) = dict_slice.char_len(c)?
                        {
                            run_char_sum =
                                run_char_sum.saturating_add(u128::from(clen) * u128::from(freq));
                            run_char_min = run_char_min.min(clen);
                            run_char_max = run_char_max.max(clen);
                        }
                    }
                    next_idx += 1;
                }

                #[cfg(test)]
                {
                    self.derived_key_interns = self.derived_key_interns.saturating_add(1);
                }
                let (group_id, is_new) = self.keys.intern_scalar(first_key, &self.registry);
                if is_new {
                    self.push_new_group();
                }
                for lane in &mut self.count_lanes {
                    lane[group_id] = lane[group_id].saturating_add(run_count);
                }
                if needs_len {
                    self.fold_length_run(
                        group_id,
                        run_count,
                        (run_byte_sum, run_byte_min, run_byte_max),
                        (run_char_sum, run_char_min, run_char_max),
                    );
                }
                if needs_registry {
                    if is_sorted {
                        self.update_extremums_from_dict_code(
                            group_id,
                            active_dict_slot,
                            run_min_code,
                        )?;
                        if run_max_code != run_min_code {
                            self.update_extremums_from_dict_code(
                                group_id,
                                active_dict_slot,
                                run_max_code,
                            )?;
                        }
                    } else {
                        for (ext_idx, &c) in chunk_codes[run_start..next_idx].iter().enumerate() {
                            if (ext_idx & RADIX_CANCEL_POLL_MASK) == 0
                                && cancel.is_some_and(CancellationToken::is_cancelled)
                            {
                                return Err(DataFusionError::Execution(
                                    "query cancelled".to_owned(),
                                ));
                            }
                            self.update_extremums_from_dict_code(group_id, active_dict_slot, c)?;
                        }
                    }
                }
                run_start = next_idx;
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
        DataType::Utf8 => array
            .as_any()
            .downcast_ref::<StringArray>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Utf8View => array
            .as_any()
            .downcast_ref::<StringViewArray>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::LargeUtf8 => array
            .as_any()
            .downcast_ref::<LargeStringArray>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Binary => array
            .as_any()
            .downcast_ref::<BinaryArray>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::BinaryView => array
            .as_any()
            .downcast_ref::<BinaryViewArray>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::LargeBinary => array
            .as_any()
            .downcast_ref::<LargeBinaryArray>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Boolean => array
            .as_any()
            .downcast_ref::<BooleanArray>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Int8 => array
            .as_any()
            .downcast_ref::<Int8Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Int16 => array
            .as_any()
            .downcast_ref::<Int16Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Int32 => array
            .as_any()
            .downcast_ref::<Int32Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Int64 => array
            .as_any()
            .downcast_ref::<Int64Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::UInt8 => array
            .as_any()
            .downcast_ref::<UInt8Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::UInt16 => array
            .as_any()
            .downcast_ref::<UInt16Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::UInt32 => array
            .as_any()
            .downcast_ref::<UInt32Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::UInt64 => array
            .as_any()
            .downcast_ref::<UInt64Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Float32 => array
            .as_any()
            .downcast_ref::<Float32Array>()
            .is_some_and(|arr| {
                let va = arr.value(a);
                let vb = arr.value(b);
                GroupKey::canonical_f32_bits(va) == GroupKey::canonical_f32_bits(vb)
            }),
        DataType::Float64 => array
            .as_any()
            .downcast_ref::<Float64Array>()
            .is_some_and(|arr| {
                let va = arr.value(a);
                let vb = arr.value(b);
                GroupKey::canonical_f64_bits(va) == GroupKey::canonical_f64_bits(vb)
            }),
        DataType::Date32 => array
            .as_any()
            .downcast_ref::<Date32Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Date64 => array
            .as_any()
            .downcast_ref::<Date64Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Timestamp(unit, _) => match unit {
            TimeUnit::Second => array
                .as_any()
                .downcast_ref::<TimestampSecondArray>()
                .is_some_and(|arr| arr.value(a) == arr.value(b)),
            TimeUnit::Millisecond => array
                .as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .is_some_and(|arr| arr.value(a) == arr.value(b)),
            TimeUnit::Microsecond => array
                .as_any()
                .downcast_ref::<TimestampMicrosecondArray>()
                .is_some_and(|arr| arr.value(a) == arr.value(b)),
            TimeUnit::Nanosecond => array
                .as_any()
                .downcast_ref::<TimestampNanosecondArray>()
                .is_some_and(|arr| arr.value(a) == arr.value(b)),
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
