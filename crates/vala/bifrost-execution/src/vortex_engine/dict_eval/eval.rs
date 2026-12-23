//! Segment-level and dictionary-level evaluation dispatch for [`ComputedColSpec`].

use super::*;

/// Borrowed query and worker context for dictionary-lifted expression evaluation.
pub(crate) struct DictEvalCtx<'a> {
    /// Worker-local L1 pointer cache and sparsity tracker.
    pub(crate) cache: &'a mut DictEvalCache,
    /// Query-scoped single-flight dictionary evaluation registry.
    pub(crate) shared_eval: &'a SharedDictEvalRegistry,
    /// Optional shared borrowed string dictionary registry.
    pub(crate) shared_dicts: Option<&'a SharedBorrowedDictRegistry>,
    /// Vortex session for Arrow-to-Vortex array conversion.
    pub(crate) session: &'a VortexSession,
    /// Worker Vortex execution context.
    pub(crate) ctx: &'a mut ExecutionCtx,
}

/// Immutable shared registries and session borrowed during dictionary evaluation.
pub(super) struct DictEvalEnv<'a> {
    /// Query-scoped single-flight dictionary evaluation registry.
    pub(super) shared_eval: &'a SharedDictEvalRegistry,
    /// Optional shared borrowed string dictionary registry.
    pub(super) shared_dicts: Option<&'a SharedBorrowedDictRegistry>,
    /// Vortex session for Arrow-to-Vortex array conversion.
    pub(super) session: &'a VortexSession,
}

/// Materializes all `computed_cols` onto `seg.columns` in order so downstream
/// operators index computed columns identically to raw scan columns.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if expression evaluation or Arrow/Vortex
/// conversion fails on actually referenced rows.
pub(crate) fn materialize_computed_cols(
    seg: &mut DecodedSegment,
    computed_cols: &[ComputedColSpec],
    eval_ctx: &mut DictEvalCtx<'_>,
) -> DataFusionResult<()> {
    if computed_cols.is_empty() || seg.len == 0 {
        return Ok(());
    }
    let mut new_cols = Vec::with_capacity(computed_cols.len());
    for (expr_idx, spec) in computed_cols.iter().enumerate() {
        let col = eval_computed_col(seg, expr_idx, spec, eval_ctx)?;
        new_cols.push(col);
    }
    seg.columns.extend(new_cols);
    Ok(())
}

/// Evaluates one [`ComputedColSpec`] against `seg`, lifting over
/// [`VortexColumn::Dict`] through [`SharedDictEvalRegistry`] or executing native
/// primitive kernels when eligible and falling back cleanly otherwise.
fn eval_computed_col(
    seg: &DecodedSegment,
    expr_idx: usize,
    spec: &ComputedColSpec,
    eval_ctx: &mut DictEvalCtx<'_>,
) -> DataFusionResult<VortexColumn> {
    if let Some(col) = try_eval_timestamp_part_col(seg, spec, eval_ctx)? {
        return Ok(col);
    }
    if let Some(col) = try_eval_emptiness_col(seg, spec, eval_ctx)? {
        return Ok(col);
    }
    if let Some(col) = try_eval_dict_lifted_col(seg, expr_idx, spec, eval_ctx)? {
        return Ok(col);
    }
    if let Some(col) = try_eval_non_dict_length_col(seg, spec, eval_ctx)? {
        return Ok(col);
    }
    if spec
        .input_schema
        .fields()
        .iter()
        .any(|f| is_str_or_bin_type(f.data_type()))
    {
        eval_ctx
            .shared_eval
            .record_full_string_fallback_rows(seg.len);
    }
    let (col, rowwise_res) =
        eval_segment_rowwise(seg, spec, &eval_ctx.shared_eval.pool, eval_ctx.ctx)?;
    eval_ctx
        .cache
        .retain_segment(rowwise_res, eval_ctx.shared_eval)?;
    Ok(col)
}

/// Evaluates a single-column native timestamp-seconds part kernel on
/// [`VortexColumn::Primitive`] or [`VortexColumn::PackedPrimitive`].
fn try_eval_timestamp_part_col(
    seg: &DecodedSegment,
    spec: &ComputedColSpec,
    eval_ctx: &mut DictEvalCtx<'_>,
) -> DataFusionResult<Option<VortexColumn>> {
    let Some(NativeKernel::TimestampSecondsPart(part)) = spec.native_kernel else {
        return Ok(None);
    };
    if spec.input_proj_cols.len() != 1 {
        return Ok(None);
    }
    match &seg.columns[spec.input_proj_cols[0]] {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            len,
        } => Ok(try_eval_native_timestamp_part(
            array,
            validity,
            *offset,
            *len,
            part,
            spec.output_field.data_type(),
        )),
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            len,
        } => try_eval_native_timestamp_part_packed(
            array,
            validity,
            *offset,
            *len,
            part,
            spec.output_field.data_type(),
            eval_ctx.ctx,
        ),
        _ => Ok(None),
    }
}

/// Evaluates a single-column native emptiness (`= ''` / `<> ''`) kernel on
/// dictionary or non-dictionary columns and retains its segment reservation.
fn try_eval_emptiness_col(
    seg: &DecodedSegment,
    spec: &ComputedColSpec,
    eval_ctx: &mut DictEvalCtx<'_>,
) -> DataFusionResult<Option<VortexColumn>> {
    if spec.input_proj_cols.len() != 1 {
        return Ok(None);
    }
    let Some(kernel @ (NativeKernel::IsNonEmpty | NativeKernel::IsEmpty)) = spec.native_kernel
    else {
        return Ok(None);
    };
    let result = match &seg.columns[spec.input_proj_cols[0]] {
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted: None,
            offset,
            len,
            ..
        } => try_eval_native_emptiness_dict(
            (codes, codes_validity, values, *offset, *len),
            kernel,
            eval_ctx.shared_eval,
            eval_ctx.ctx,
        )?,
        other => try_eval_native_emptiness_on_col(
            other,
            kernel,
            &eval_ctx.shared_eval.pool,
            eval_ctx.ctx,
        )?,
    };
    let Some((col, reservation)) = result else {
        return Ok(None);
    };
    eval_ctx
        .cache
        .retain_segment(reservation, eval_ctx.shared_eval)?;
    Ok(Some(col))
}

/// Resolves or computes a cached dictionary-lifted [`ChargedDictResult`] for
/// `(values, expr_idx)` using the worker L1 cache, shared registry lookup,
/// and single-flight evaluation when break-even allows full-dict lifting.
fn resolve_dict_lifted_result(
    values: &VortexArrayRef,
    expr_idx: usize,
    seg_len: usize,
    spec: &ComputedColSpec,
    eval_ctx: &mut DictEvalCtx<'_>,
) -> DataFusionResult<Option<Arc<ChargedDictResult>>> {
    if let Some(cached) = eval_ctx.cache.get(values, expr_idx).cloned() {
        return Ok(Some(cached));
    }
    if let Some(shared_hit) = eval_ctx.shared_eval.get_if_cached(values, expr_idx)? {
        eval_ctx.cache.insert(
            values,
            expr_idx,
            Arc::clone(&shared_hit),
            eval_ctx.shared_eval,
        );
        return Ok(Some(shared_hit));
    }
    if !should_lift_full_dict(values, expr_idx, seg_len, spec, eval_ctx) {
        return Ok(None);
    }
    let cancel = eval_ctx.shared_eval.cancellation.as_ref().or_else(|| {
        eval_ctx
            .shared_dicts
            .and_then(SharedBorrowedDictRegistry::cancellation)
    });
    let Some(eval_res) = eval_ctx.shared_eval.get_or_eval_with_cancel(
        values,
        expr_idx,
        cancel,
        |eval_reservation| {
            let env = DictEvalEnv {
                shared_eval: eval_ctx.shared_eval,
                shared_dicts: eval_ctx.shared_dicts,
                session: eval_ctx.session,
            };
            try_eval_on_dict_values(
                values,
                spec,
                eval_ctx.cache,
                &env,
                eval_reservation,
                eval_ctx.ctx,
            )
        },
    )?
    else {
        return Ok(None);
    };
    eval_ctx.cache.insert(
        values,
        expr_idx,
        Arc::clone(&eval_res),
        eval_ctx.shared_eval,
    );
    Ok(Some(eval_res))
}

/// Evaluates a single-column non-boolean expression lifted over
/// [`VortexColumn::Dict`] using worker-local and shared single-flight caches.
fn try_eval_dict_lifted_col(
    seg: &DecodedSegment,
    expr_idx: usize,
    spec: &ComputedColSpec,
    eval_ctx: &mut DictEvalCtx<'_>,
) -> DataFusionResult<Option<VortexColumn>> {
    if spec.input_proj_cols.len() != 1 || matches!(spec.output_field.data_type(), DataType::Boolean)
    {
        return Ok(None);
    }
    let VortexColumn::Dict {
        codes,
        codes_validity,
        values,
        offset,
        len,
        ..
    } = &seg.columns[spec.input_proj_cols[0]]
    else {
        return Ok(None);
    };
    // When the expression maps NULL -> non-null (e.g. COALESCE) and this
    // segment actually contains null codes, evaluate on the segment directly
    // to preserve exact SQL null semantics.
    if spec.maps_null_to_non_null && !codes_validity.all_true() {
        return Ok(None);
    }
    let Some(cached) = resolve_dict_lifted_result(values, expr_idx, *len, spec, eval_ctx)? else {
        return Ok(None);
    };
    materialize_cached_dict_col(
        &cached,
        codes,
        codes_validity,
        *offset..*offset + *len,
        eval_ctx,
    )
    .map(Some)
}

/// Decides whether uncached dictionary lifting should evaluate `spec` across
/// all entries of `values` based on native kernel support or cumulative
/// seen-row byte break-even.
fn should_lift_full_dict(
    values: &VortexArrayRef,
    expr_idx: usize,
    seg_len: usize,
    spec: &ComputedColSpec,
    eval_ctx: &mut DictEvalCtx<'_>,
) -> bool {
    // Native kernels operate on the encoded input. Generic expressions
    // pay for gathering the input and materializing the output per row.
    if spec.native_kernel.is_some() {
        return true;
    }
    let rows = eval_ctx
        .cache
        .record_seen_rows(values, expr_idx, seg_len, eval_ctx.shared_eval);
    let input = spec
        .input_schema
        .field(0)
        .data_type()
        .primitive_width()
        .unwrap_or(size_of::<ByteView>());
    let output = spec
        .output_field
        .data_type()
        .primitive_width()
        .unwrap_or(size_of::<ByteView>());
    rows.saturating_mul(input.saturating_add(output)) >= values.len().saturating_mul(output)
}

/// Projects a [`ChargedDictResult`] onto a segment slice and retains any
/// transient constant-array reservation on the worker cache.
fn materialize_cached_dict_col(
    cached: &Arc<ChargedDictResult>,
    codes: &DictCodes,
    codes_validity: &Mask,
    range: std::ops::Range<usize>,
    eval_ctx: &mut DictEvalCtx<'_>,
) -> DataFusionResult<VortexColumn> {
    let (col, maybe_res) = cached_result_to_col(
        cached,
        codes,
        codes_validity,
        range.start,
        range.len(),
        eval_ctx.shared_eval,
    )?;
    if let Some(res) = maybe_res {
        eval_ctx.cache.retain_segment(res, eval_ctx.shared_eval)?;
    }
    Ok(col)
}

/// Evaluates native byte/bit/char length kernels on non-dictionary columns and
/// retains the output reservation on the worker cache.
fn try_eval_non_dict_length_col(
    seg: &DecodedSegment,
    spec: &ComputedColSpec,
    eval_ctx: &mut DictEvalCtx<'_>,
) -> DataFusionResult<Option<VortexColumn>> {
    if spec.input_proj_cols.len() != 1 {
        return Ok(None);
    }
    let Some(
        kernel @ (NativeKernel::ByteLength | NativeKernel::BitLength | NativeKernel::CharLength),
    ) = spec.native_kernel
    else {
        return Ok(None);
    };
    let input_col = &seg.columns[spec.input_proj_cols[0]];
    if matches!(input_col, VortexColumn::Dict { .. }) {
        return Ok(None);
    }
    let Some((col, reservation)) = try_eval_native_length_on_col(
        input_col,
        kernel,
        spec.output_field.data_type(),
        &eval_ctx.shared_eval.pool,
        eval_ctx.ctx,
    )?
    else {
        return Ok(None);
    };
    eval_ctx
        .cache
        .retain_segment(reservation, eval_ctx.shared_eval)?;
    Ok(Some(col))
}

/// Converts a [`ChargedDictResult`] into a [`VortexColumn`] sharing the
/// dictionary's original `codes` and `codes_validity`.
///
/// For dictionary value results, binds a cloned `Arc<ChargedDictResult>` onto
/// `DictCodes::Charged` so memory remains charged until the returned column is
/// dropped. For constant scalars, pre-admits the expanded array footprint
/// against `shared_eval`'s query memory pool BEFORE calling
/// `ScalarValue::to_array_of_size(len)` and returns the reservation for
/// segment retention.
fn cached_result_to_col(
    cached: &Arc<ChargedDictResult>,
    codes: &DictCodes,
    codes_validity: &Mask,
    offset: usize,
    len: usize,
    shared_eval: &SharedDictEvalRegistry,
) -> DataFusionResult<(VortexColumn, Option<MemoryReservation>)> {
    match cached.as_ref().as_ref() {
        CachedEvalResult::Values { values, compacted } => Ok((
            VortexColumn::Dict {
                codes: codes.with_charged(Arc::clone(cached)),
                codes_validity: codes_validity.clone(),
                values: values.clone(),
                compacted: compacted.clone(),
                offset,
                len,
            },
            None,
        )),
        CachedEvalResult::Constant(scalar) => {
            let res = shared_eval.new_eval_scratch_reservation();
            let est_bytes = estimate_scalar_array_bytes(scalar, len);
            res.try_grow(est_bytes)?;
            let arr = scalar.to_array_of_size(len)?;
            res.try_resize(arr.get_array_memory_size())?;
            Ok((
                VortexColumn::ArrowFallback {
                    array: arr,
                    offset: 0,
                    len,
                },
                Some(res),
            ))
        }
    }
}

/// Attempts to evaluate `spec` once over the dictionary's `values` array,
/// automatically compacting low-cardinality GROUP BY key outputs
/// when the remap and unique values cost less than plain views.
///
/// Pre-reserves scratch and output capacity on `eval_reservation` before
/// allocating so tight query memory pools fail cleanly with
/// [`DataFusionError::ResourcesExhausted`].
///
/// Returns `Ok(None)` if full-dict evaluation returns an error (e.g. a fallible
/// `CAST` on an unreferenced filtered-out dictionary entry), signaling the caller
/// to fall back cleanly to segment row-wise evaluation.
///
/// # Errors
///
/// Returns decoding, conversion, or required allocation failures.
pub(super) fn try_eval_on_dict_values(
    values: &VortexArrayRef,
    spec: &ComputedColSpec,
    cache: &mut DictEvalCache,
    env: &DictEvalEnv<'_>,
    eval_reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedEvalResult>> {
    // 1. Native Vortex ByteLength / BitLength / CharLength kernel fast path.
    if let Some(kernel @ (NativeKernel::ByteLength | NativeKernel::BitLength)) = spec.native_kernel
        && let Some(res) = try_eval_dict_byte_or_bit_length(
            values,
            kernel,
            spec.output_field.data_type(),
            env.shared_eval,
            eval_reservation,
            ctx,
        )?
    {
        return Ok(Some(res));
    }
    if let Some(NativeKernel::CharLength) = spec.native_kernel
        && let Some(res) = try_eval_dict_char_length(
            values,
            spec.output_field.data_type(),
            env.shared_eval,
            eval_reservation,
            ctx,
        )?
    {
        return Ok(Some(res));
    }

    // 2. Native URL host extraction with fused compaction.
    if let Some(NativeKernel::PrefixDelimExtract(pattern)) = spec.native_kernel
        && let Some(res) = try_eval_dict_prefix_delim(
            values,
            pattern,
            spec,
            env.shared_eval,
            eval_reservation,
            ctx,
        )?
    {
        return Ok(Some(res));
    }

    // 3. Generic DataFusion PhysicalExpr evaluation over 1-column Arrow batch of `values`,
    // reusing the cached decoded Arrow input array across multiple expressions on the same dict.
    eval_generic_expr_on_dict_values(values, spec, cache, env, eval_reservation, ctx)
}

/// Evaluates `ByteLength` / `BitLength` over dictionary `values`, preferring
/// the shared cached byte-length table and falling back to direct native evaluation.
fn try_eval_dict_byte_or_bit_length(
    values: &VortexArrayRef,
    kernel: NativeKernel,
    output_dt: &DataType,
    shared_eval: &SharedDictEvalRegistry,
    eval_reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedEvalResult>> {
    if let Some(cached_lens) = shared_eval.get_or_compute_byte_lengths(values, ctx)? {
        match build_scaled_length_from_cached(&cached_lens, kernel, output_dt, eval_reservation) {
            Ok(Some(res)) => {
                return Ok(Some(CachedEvalResult::Values {
                    values: res,
                    compacted: None,
                }));
            }
            Ok(None) => {}
            Err(DataFusionError::ResourcesExhausted(_)) => {
                drop(cached_lens);
                shared_eval.evict_optional_length_cache(values, LengthKind::Bytes);
            }
            Err(err) => return Err(err),
        }
    }
    Ok(
        try_eval_native_byte_length(values, kernel, output_dt, eval_reservation, ctx)?.map(|res| {
            CachedEvalResult::Values {
                values: res,
                compacted: None,
            }
        }),
    )
}

/// Evaluates `CharLength` over dictionary `values`, preferring the shared
/// cached char-length table and falling back to direct native evaluation.
fn try_eval_dict_char_length(
    values: &VortexArrayRef,
    output_dt: &DataType,
    shared_eval: &SharedDictEvalRegistry,
    eval_reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedEvalResult>> {
    if let Some(cached_lens) = shared_eval.get_or_compute_char_lengths(values, ctx)? {
        match build_scaled_length_from_cached(
            &cached_lens,
            NativeKernel::CharLength,
            output_dt,
            eval_reservation,
        ) {
            Ok(Some(res)) => {
                return Ok(Some(CachedEvalResult::Values {
                    values: res,
                    compacted: None,
                }));
            }
            Ok(None) => {}
            Err(DataFusionError::ResourcesExhausted(_)) => {
                drop(cached_lens);
                shared_eval.evict_optional_length_cache(values, LengthKind::Chars);
            }
            Err(err) => return Err(err),
        }
    }
    Ok(
        try_eval_native_char_length(values, output_dt, shared_eval, eval_reservation, ctx)?.map(
            |res| CachedEvalResult::Values {
                values: res,
                compacted: None,
            },
        ),
    )
}

/// Evaluates [`NativeKernel::PrefixDelimExtract`] over `OnPair`, `FlatDict`,
/// or UTF-8 `VarBinView` dictionary values with optional fused compaction.
fn try_eval_dict_prefix_delim(
    values: &VortexArrayRef,
    pattern: PrefixDelimPattern,
    spec: &ComputedColSpec,
    shared_eval: &SharedDictEvalRegistry,
    eval_reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedEvalResult>> {
    if let Some(view) = optional_cache(shared_eval.get_or_build_onpair_view(values, ctx))?.flatten()
    {
        let (result, _, _) = eval_native_prefix_delim_inner(
            &view,
            pattern,
            spec.output_field.as_ref(),
            spec.is_group_key,
            eval_reservation,
        )?;
        return Ok(Some(result));
    }
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict(values) {
        let result = eval_native_prefix_delim_flat(
            retained.flat(),
            pattern,
            spec.output_field.as_ref(),
            spec.is_group_key,
            eval_reservation,
        )?;
        return Ok(Some(result));
    }
    if matches!(values.dtype(), DType::Utf8(_)) {
        let vbv = values
            .clone()
            .execute::<VarBinViewArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let result = eval_native_prefix_delim_varbinview(
            &vbv,
            pattern,
            spec.output_field.as_ref(),
            spec.is_group_key,
            eval_reservation,
            ctx,
        )?;
        return Ok(Some(result));
    }
    Ok(None)
}

/// Evaluates a generic DataFusion `PhysicalExpr` against a 1-column Arrow batch
/// of dictionary `values`, converting and optionally compacting array outputs.
fn eval_generic_expr_on_dict_values(
    values: &VortexArrayRef,
    spec: &ComputedColSpec,
    cache: &mut DictEvalCache,
    env: &DictEvalEnv<'_>,
    eval_reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedEvalResult>> {
    let expected_field = spec.input_schema.field(0);
    if is_str_or_bin_type(expected_field.data_type()) {
        env.shared_eval
            .record_full_string_fallback_rows(values.len());
    }
    let arrow_vals = cache.get_or_decode_arrow_input(
        values,
        expected_field,
        env.shared_eval,
        env.shared_dicts,
        ctx,
    )?;
    let dict_batch = RecordBatch::try_new(Arc::clone(&spec.input_schema), vec![arrow_vals])
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;

    let target_dt = spec.output_field.data_type();
    let col_val = if is_str_or_bin_type(target_dt) {
        let Some(val) = eval_var_width_expr_chunked(
            spec.expr.as_ref(),
            &dict_batch,
            target_dt,
            eval_reservation,
        )?
        else {
            return Ok(None);
        };
        val
    } else {
        let est_eval = estimate_arrow_output_bytes(
            values.len(),
            target_dt,
            dict_batch.get_array_memory_size(),
        );
        eval_reservation.try_grow(est_eval)?;
        let Ok(val) = spec.expr.evaluate(&dict_batch) else {
            eval_reservation.shrink(est_eval.min(eval_reservation.size()));
            // Fallible expression on an unreferenced dict entry: fall back to segment row-wise eval!
            return Ok(None);
        };
        if matches!(val, ColumnarValue::Scalar(_)) {
            eval_reservation.shrink(est_eval.min(eval_reservation.size()));
        }
        val
    };
    match col_val {
        ColumnarValue::Scalar(s) => Ok(Some(CachedEvalResult::Constant(s))),
        ColumnarValue::Array(arr) => {
            finish_generic_dict_array(arr, spec, env, eval_reservation, ctx).map(Some)
        }
    }
}

/// Casts a dictionary-evaluated Arrow array to `spec.output_field`, converts it
/// into Vortex, and compacts low-cardinality string/binary GROUP BY keys.
fn finish_generic_dict_array(
    arr: ArrayRef,
    spec: &ComputedColSpec,
    env: &DictEvalEnv<'_>,
    eval_reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<CachedEvalResult> {
    let target_dt = spec.output_field.data_type();
    eval_reservation.try_resize(arr.get_array_memory_size())?;
    let arr = if arr.data_type() == target_dt {
        arr
    } else {
        let est_cast =
            estimate_arrow_output_bytes(arr.len(), target_dt, arr.get_array_memory_size());
        eval_reservation.try_grow(est_cast)?;
        let cast_arr = arrow::compute::cast(&arr, target_dt)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        drop(arr);
        eval_reservation.try_resize(cast_arr.get_array_memory_size())?;
        cast_arr
    };
    let arr_bytes = arr.get_array_memory_size();
    eval_reservation.try_grow(arr_bytes)?;
    let vx_arr = env
        .session
        .arrow()
        .from_arrow_array(arr, spec.output_field.as_ref())
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let vx_bytes = usize::try_from(vx_arr.nbytes()).unwrap_or(0);
    eval_reservation.try_resize(vx_bytes)?;
    let compacted = if spec.is_group_key {
        try_compact_str_values(&vx_arr, ctx, eval_reservation)?
    } else {
        None
    };
    let values = match &compacted {
        Some(dict) => {
            drop(vx_arr);
            eval_reservation.shrink(vx_bytes.min(eval_reservation.size()));
            dict.unique_values.clone()
        }
        None => vx_arr,
    };
    Ok(CachedEvalResult::Values { values, compacted })
}

/// Evaluates `spec.expr` directly on the materialized Arrow slice of `seg`,
/// pre-admitting evaluation and cast peaks against `pool` and returning the
/// retained reservation alongside the output column.
fn eval_segment_rowwise(
    seg: &DecodedSegment,
    spec: &ComputedColSpec,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<(VortexColumn, MemoryReservation)> {
    let reservation = MemoryConsumer::new("VortexAggregateExec[rowwise_eval]").register(pool);
    let mut cols: Vec<ArrayRef> = Vec::with_capacity(spec.input_proj_cols.len());
    for (&proj_col, field) in spec.input_proj_cols.iter().zip(spec.input_schema.fields()) {
        let col_arr = vortex_col_to_arrow_slice(&seg.columns[proj_col], field.data_type(), ctx)?;
        reservation.try_grow(col_arr.get_array_memory_size())?;
        cols.push(col_arr);
    }
    let batch = if cols.is_empty() {
        RecordBatch::new_empty(Arc::new(Schema::empty()))
    } else {
        RecordBatch::try_new(Arc::clone(&spec.input_schema), cols)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?
    };
    let target_dt = spec.output_field.data_type();
    let est_eval = estimate_arrow_output_bytes(seg.len, target_dt, batch.get_array_memory_size());
    reservation.try_grow(est_eval)?;
    let col_val = spec.expr.evaluate(&batch)?;
    let arr = col_val.into_array(seg.len)?;
    drop(batch);
    reservation.try_resize(arr.get_array_memory_size())?;
    let arr = if arr.data_type() == target_dt {
        arr
    } else {
        let est_cast =
            estimate_arrow_output_bytes(arr.len(), target_dt, arr.get_array_memory_size());
        reservation.try_grow(est_cast)?;
        let cast_arr = arrow::compute::cast(&arr, target_dt)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        drop(arr);
        reservation.try_resize(cast_arr.get_array_memory_size())?;
        cast_arr
    };
    Ok((
        VortexColumn::ArrowFallback {
            array: arr,
            offset: 0,
            len: seg.len,
        },
        reservation,
    ))
}
