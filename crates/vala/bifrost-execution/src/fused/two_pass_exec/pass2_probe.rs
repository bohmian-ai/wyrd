/// Decoded values for one fixed scalar or computed group column across the
/// surviving rows of a span/batch.
enum DecodedFixedCol {
    I64 { vals: Vec<Option<i64>> },
    U64 { vals: Vec<Option<u64>> },
    Bool { vals: Vec<Option<bool>> },
}

impl DecodedFixedCol {
    /// Clears buffered values while retaining allocated capacity.
    fn clear(&mut self) {
        match self {
            Self::I64 { vals } => vals.clear(),
            Self::U64 { vals } => vals.clear(),
            Self::Bool { vals } => vals.clear(),
        }
    }

    /// Returns the number of buffered row values.
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::I64 { vals } => vals.len(),
            Self::U64 { vals } => vals.len(),
            Self::Bool { vals } => vals.len(),
        }
    }

    /// Returns the heap byte capacity currently retained by this column buffer.
    #[inline]
    fn capacity_bytes(&self) -> usize {
        match self {
            Self::I64 { vals } => vals.capacity().saturating_mul(size_of::<Option<i64>>()),
            Self::U64 { vals } => vals.capacity().saturating_mul(size_of::<Option<u64>>()),
            Self::Bool { vals } => vals.capacity().saturating_mul(size_of::<Option<bool>>()),
        }
    }
}

/// Evaluates a native timestamp computed column or general Arrow expression into
/// typed `DecodedFixedCol` storage over `surviving` rows, charging capacity
/// growth against `aux_res` before allocating.
fn fill_fixed_col_from_arrow(
    arr: &dyn Array,
    row_indices: Option<&[u32]>,
    ancestor_mask: Option<&Mask>,
    native_kernel: Option<TwoPassComputedKernel>,
    dst: &mut DecodedFixedCol,
    aux_res: &mut FusedReservation,
) -> DataFusionResult<()> {
    let n = row_indices.map_or_else(|| arr.len(), <[u32]>::len);
    match dst {
        DecodedFixedCol::I64 { vals } => {
            vals.clear();
            ensure_admitted_vals_cap(vals, aux_res, n)?;
            for i in 0..n {
                let row = row_indices.map_or(i, |rows| rows[i] as usize);
                if ancestor_mask.is_some_and(|m| !m.value(row)) {
                    vals.push(None);
                    continue;
                }
                let raw = extract_rider_i64(arr, row)?;
                let v = match (raw, native_kernel) {
                    (None, _) => None,
                    (
                        Some(s),
                        Some(TwoPassComputedKernel::TimestampSecondsPart { unit_sec, modulus }),
                    ) => Some(s.div_euclid(unit_sec).rem_euclid(modulus)),
                    (Some(s), Some(TwoPassComputedKernel::TimestampSecondsTrunc { step_sec })) => {
                        Some(s.div_euclid(step_sec).saturating_mul(step_sec))
                    }
                    (Some(s), None) => Some(s),
                };
                vals.push(v);
            }
        }
        DecodedFixedCol::U64 { vals } => {
            vals.clear();
            ensure_admitted_vals_cap(vals, aux_res, n)?;
            for i in 0..n {
                let row = row_indices.map_or(i, |rows| rows[i] as usize);
                if ancestor_mask.is_some_and(|m| !m.value(row)) {
                    vals.push(None);
                    continue;
                }
                vals.push(extract_rider_u64(arr, row)?);
            }
        }
        DecodedFixedCol::Bool { vals } => {
            vals.clear();
            ensure_admitted_vals_cap(vals, aux_res, n)?;
            for i in 0..n {
                let row = row_indices.map_or(i, |rows| rows[i] as usize);
                if ancestor_mask.is_some_and(|m| !m.value(row)) {
                    vals.push(None);
                    continue;
                }
                let v = match extract_borrowed_val(arr, row)? {
                    BorrowedKeyVal::Null => None,
                    BorrowedKeyVal::Bool(b) => Some(b),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "expected Boolean for fixed engine column, got {other:?}"
                        )));
                    }
                };
                vals.push(v);
            }
        }
    }
    Ok(())
}

/// Borrowed context needed for Pass-2 scalar-column admission probing.
struct Pass2ScalarProbeCtx<'a> {
    admission: &'a CompactAdmitSet,
    aux_reservation: &'a mut FusedReservation,
    scratch: &'a mut ScalarTileScratch,
    admitted_rows: &'a mut Vec<u32>,
    admitted_fixed: Option<&'a mut DecodedFixedCol>,
    extra_fixed_bytes: usize,
    ctx: &'a mut ExecutionCtx,
    cancel: Option<&'a CancellationToken>,
}

impl Pass2ScalarProbeCtx<'_> {
    /// Returns the retained heap capacity bytes of `admitted_fixed` (`0` if `None`).
    #[inline]
    fn admitted_fixed_capacity_bytes(&self) -> usize {
        self.admitted_fixed
            .as_deref()
            .map_or(0, DecodedFixedCol::capacity_bytes)
    }
}

/// Outcome of probing one peeled primitive Vortex scalar span in Pass 2.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PrimSpanProbeOutcome {
    /// Span requires Arrow fallback; caller must clear partial buffers.
    Fallback,
    /// Span succeeded natively and populated `admitted_fixed` (when matched).
    AdmittedPrepared,
    /// Span succeeded natively (`Dict`/`RunEnd` or unpopulated) without
    /// populating `admitted_fixed`.
    AdmittedUnpopulated,
}

/// Context passed into prepared primitive tile probing in Pass 2.
struct PreparedProbeCtx<'a, T: FastLanesChunkUnpack, V> {
    /// Starting row offset of this peeled column span within the outer struct span.
    local_start: usize,
    /// Reusable worker-local `<= 1,024`-value primitive tile scratch buffer.
    scratch: &'a mut PrimitiveTileScratch<T>,
    /// Output buffer collecting admitted row indices relative to `0..base_len`.
    admitted_rows: &'a mut Vec<u32>,
    /// Optional typed output buffer and reservation populated alongside `admitted_rows`.
    admitted_vals: Option<(&'a mut Vec<Option<V>>, &'a mut FusedReservation)>,
    /// Vortex execution context used for one-time tile preparation.
    ctx: &'a mut ExecutionCtx,
    /// Optional cooperative cancellation token checked between tiles.
    cancel: Option<&'a CancellationToken>,
}

/// Builds a compact per-dictionary-code boolean admission table for a decoded
/// primitive dictionary `values_prim` against `admission`, returning `None` if
/// the dictionary value type is incompatible with `admission`.
fn build_dict_prim_admit_table(
    values_prim: &PrimitiveArray,
    val_mask: &vortex::mask::Mask,
    admit_null: bool,
    admission: &CompactAdmitSet,
) -> Option<Vec<bool>> {
    let dict_len = values_prim.len();
    let mut dict_admit = Vec::with_capacity(dict_len);
    match admission {
        CompactAdmitSet::I64(set) => {
            for idx in 0..dict_len {
                let ok = if val_mask.value(idx) {
                    let v = prim_array_i64(values_prim, idx)?;
                    set.is_admitted(v.cast_unsigned())
                } else {
                    admit_null
                };
                dict_admit.push(ok);
            }
        }
        CompactAdmitSet::U64(set) => {
            for idx in 0..dict_len {
                let ok = if val_mask.value(idx) {
                    let v = prim_array_u64(values_prim, idx)?;
                    set.is_admitted(v)
                } else {
                    admit_null
                };
                dict_admit.push(ok);
            }
        }
        _ => return None,
    }
    Some(dict_admit)
}

/// Resolves a raw unsigned dictionary code into its pre-probed admission flag.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `raw_u64` is out of bounds for
/// `dict_admit`.
#[inline]
fn lookup_dict_admit(raw_u64: u64, dict_admit: &[bool]) -> DataFusionResult<bool> {
    let code =
        usize::try_from(raw_u64).map_err(|_| dict_code_oob_error(raw_u64, dict_admit.len()))?;
    dict_admit
        .get(code)
        .copied()
        .ok_or_else(|| dict_code_oob_error(raw_u64, dict_admit.len()))
}

/// Streams prepared dictionary code tiles of unsigned width `C` against
/// `dict_admit`, appending admitted row indices into `bctx.admitted_rows`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, out-of-bounds code, decode
/// error, or memory exhaustion.
fn probe_dict_prim_codes<C: TileScratchSlot + UnsignedTileInt>(
    codes: &VortexArrayRef,
    ancestors: &[Validity],
    local_start: usize,
    admit_null: bool,
    dict_admit: &[bool],
    bctx: &mut Pass2ScalarProbeCtx<'_>,
) -> DataFusionResult<bool> {
    let Some(prepared) =
        prepare_dict_codes_unsigned::<C>(codes, ancestors, bctx.ctx, bctx.aux_reservation)?
    else {
        return Ok(false);
    };
    let scratch = bctx.scratch.get_or_alloc_for::<C>(bctx.aux_reservation)?;
    let len = prepared.len();
    let mut row = 0usize;
    while row < len {
        check_cancelled(bctx.cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let tile = prepared
            .decode_tile(row..end, scratch)
            .map_err(df_vortex_err)?;
        let tile_base = local_start + row;
        match tile.validity {
            TileValidity::AllNull => {
                if admit_null {
                    for i in 0..tile.values.len() {
                        bctx.admitted_rows
                            .push(u32::try_from(tile_base + i).unwrap_or(u32::MAX));
                    }
                }
            }
            TileValidity::AllValid => {
                for (i, &raw_code) in tile.values.iter().enumerate() {
                    if lookup_dict_admit(raw_code.into_u64(), dict_admit)? {
                        bctx.admitted_rows
                            .push(u32::try_from(tile_base + i).unwrap_or(u32::MAX));
                    }
                }
            }
            TileValidity::Mask(mask) => {
                for (i, (&raw_code, &is_valid)) in tile.values.iter().zip(mask.iter()).enumerate() {
                    let admitted = if is_valid {
                        lookup_dict_admit(raw_code.into_u64(), dict_admit)?
                    } else {
                        admit_null
                    };
                    if admitted {
                        bctx.admitted_rows
                            .push(u32::try_from(tile_base + i).unwrap_or(u32::MAX));
                    }
                }
            }
        }
        row = end;
    }
    Ok(true)
}

/// Probes a primitive-valued `Dict` span in Pass 2 by pre-probing its compact
/// dictionary `values` once into a boolean table and scanning `codes` in
/// `<= 1,024`-row tiles into `bctx.scratch`, with zero Arrow conversion.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, out-of-bounds valid
/// dictionary code, decode error, or memory exhaustion.
fn try_probe_dict_primitive(
    sliced: &VortexArrayRef,
    span_ancestor: &Validity,
    local_start: usize,
    admit_null: bool,
    bctx: &mut Pass2ScalarProbeCtx<'_>,
) -> DataFusionResult<bool> {
    let Some(dict_arr) = sliced.as_opt::<Dict>() else {
        return Ok(false);
    };
    let prev_reserved = bctx.aux_reservation.reserved();
    let scratch_before = bctx.scratch.allocated_bytes();
    let values_raw =
        unwrap_or_exec_prim_extension(dict_arr.values().clone(), bctx.ctx, bctx.aux_reservation)?;
    let DType::Primitive(val_ptype, _) = *values_raw.dtype() else {
        release_temp_decode(
            bctx.aux_reservation,
            prev_reserved,
            scratch_before,
            bctx.scratch.allocated_bytes(),
        );
        return Ok(false);
    };
    let dict_len_est = values_raw.len();
    let est_bytes = dict_len_est
        .saturating_mul(val_ptype.byte_width().saturating_add(size_of::<bool>()))
        .saturating_add(dict_len_est.div_ceil(8));
    let _ = reserve_temp_decode(bctx.aux_reservation, est_bytes)?;
    let values_prim = values_raw
        .execute::<PrimitiveArray>(bctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let val_mask = values_prim
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(values_prim.len(), bctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;

    let dict_admit =
        build_dict_prim_admit_table(&values_prim, &val_mask, admit_null, bctx.admission);
    let codes = dict_arr.codes().clone();
    let res = match (dict_admit.as_deref(), codes.dtype()) {
        (Some(admit_tbl), DType::Primitive(code_ptype, _)) => {
            let ancestors = std::slice::from_ref(span_ancestor);
            match code_ptype {
                PType::U8 => probe_dict_prim_codes::<u8>(
                    &codes,
                    ancestors,
                    local_start,
                    admit_null,
                    admit_tbl,
                    bctx,
                ),
                PType::U16 => probe_dict_prim_codes::<u16>(
                    &codes,
                    ancestors,
                    local_start,
                    admit_null,
                    admit_tbl,
                    bctx,
                ),
                PType::U32 => probe_dict_prim_codes::<u32>(
                    &codes,
                    ancestors,
                    local_start,
                    admit_null,
                    admit_tbl,
                    bctx,
                ),
                PType::U64 => probe_dict_prim_codes::<u64>(
                    &codes,
                    ancestors,
                    local_start,
                    admit_null,
                    admit_tbl,
                    bctx,
                ),
                _ => Ok(false),
            }
        }
        _ => Ok(false),
    };
    drop(dict_admit);
    drop(values_prim);
    drop(val_mask);
    release_temp_decode(
        bctx.aux_reservation,
        prev_reserved,
        scratch_before,
        bctx.scratch.allocated_bytes(),
    );
    res
}

/// Probes a primitive-valued `RunEnd` span in Pass 2 by checking admission once
/// per run and emitting admitted row indices without Arrow conversion.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode failure, or memory
/// exhaustion.
fn try_probe_run_end_primitive(
    sliced: &VortexArrayRef,
    span_ancestor: &Validity,
    local_start: usize,
    admit_null: bool,
    bctx: &mut Pass2ScalarProbeCtx<'_>,
) -> DataFusionResult<bool> {
    if sliced.is_empty() && sliced.as_opt::<RunEnd>().is_some() {
        return Ok(matches!(
            sliced.as_opt::<RunEnd>().map(|r| r.values().dtype()),
            Some(DType::Primitive(_, _))
        ));
    }
    let prev_reserved = bctx.aux_reservation.reserved();
    let scratch_before = bctx.scratch.allocated_bytes();
    let Some(decoded) =
        DecodedRunEndPrim::try_decode(sliced, span_ancestor, bctx.ctx, bctx.aux_reservation)?
    else {
        return Ok(false);
    };
    let res = decoded.probe_pass2(
        local_start,
        admit_null,
        bctx.admission,
        bctx.admitted_rows,
        bctx.cancel,
    );
    drop(decoded);
    release_temp_decode(
        bctx.aux_reservation,
        prev_reserved,
        scratch_before,
        bctx.scratch.allocated_bytes(),
    );
    res
}

/// Dispatches Pass-2 prepared probing for one signed integer type `T`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, tile decode failure, or
/// memory exhaustion.
fn dispatch_probe_prepared_signed<T: TileScratchSlot + SignedTileInt>(
    sliced: &VortexArrayRef,
    span_ancestor: &Validity,
    local_start: usize,
    flags: (bool, bool),
    bctx: &mut Pass2ScalarProbeCtx<'_>,
) -> DataFusionResult<PrimSpanProbeOutcome> {
    let (_, populate_fixed) = flags;
    let CompactAdmitSet::I64(set) = bctx.admission else {
        return Ok(PrimSpanProbeOutcome::Fallback);
    };
    let buf = bctx.scratch.get_or_insert_for::<T>();
    let vals_opt = if populate_fixed {
        match bctx.admitted_fixed.as_deref_mut() {
            Some(DecodedFixedCol::I64 { vals }) => Some(vals),
            _ => None,
        }
    } else {
        None
    };
    let populated = vals_opt.is_some();
    let admitted_vals = vals_opt.map(|vals| (vals, &mut *bctx.aux_reservation));
    let ok = try_probe_prepared_signed::<T>(
        sliced,
        span_ancestor,
        set,
        PreparedProbeCtx {
            local_start,
            scratch: buf,
            admitted_rows: bctx.admitted_rows,
            admitted_vals,
            ctx: bctx.ctx,
            cancel: bctx.cancel,
        },
    )?;
    if !ok {
        Ok(PrimSpanProbeOutcome::Fallback)
    } else if populated {
        Ok(PrimSpanProbeOutcome::AdmittedPrepared)
    } else {
        Ok(PrimSpanProbeOutcome::AdmittedUnpopulated)
    }
}

/// Dispatches Pass-2 prepared probing for one unsigned integer type `T`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, tile decode failure, or
/// memory exhaustion.
fn dispatch_probe_prepared_unsigned<T: TileScratchSlot + UnsignedTileInt>(
    sliced: &VortexArrayRef,
    span_ancestor: &Validity,
    local_start: usize,
    flags: (bool, bool),
    bctx: &mut Pass2ScalarProbeCtx<'_>,
) -> DataFusionResult<PrimSpanProbeOutcome> {
    let (_, populate_fixed) = flags;
    let CompactAdmitSet::U64(set) = bctx.admission else {
        return Ok(PrimSpanProbeOutcome::Fallback);
    };
    let buf = bctx.scratch.get_or_insert_for::<T>();
    let vals_opt = if populate_fixed {
        match bctx.admitted_fixed.as_deref_mut() {
            Some(DecodedFixedCol::U64 { vals }) => Some(vals),
            _ => None,
        }
    } else {
        None
    };
    let populated = vals_opt.is_some();
    let admitted_vals = vals_opt.map(|vals| (vals, &mut *bctx.aux_reservation));
    let ok = try_probe_prepared_unsigned::<T>(
        sliced,
        span_ancestor,
        set,
        PreparedProbeCtx {
            local_start,
            scratch: buf,
            admitted_rows: bctx.admitted_rows,
            admitted_vals,
            ctx: bctx.ctx,
            cancel: bctx.cancel,
        },
    )?;
    if !ok {
        Ok(PrimSpanProbeOutcome::Fallback)
    } else if populated {
        Ok(PrimSpanProbeOutcome::AdmittedPrepared)
    } else {
        Ok(PrimSpanProbeOutcome::AdmittedUnpopulated)
    }
}

/// Dispatches a `DType::Primitive` array through [`PreparedPrimitive`] probing
/// in Pass 2.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, tile decode failure, or
/// memory exhaustion.
fn try_probe_prepared_primitive_dispatch(
    sliced: &VortexArrayRef,
    ptype: PType,
    span_ancestor: &Validity,
    local_start: usize,
    flags: (bool, bool),
    bctx: &mut Pass2ScalarProbeCtx<'_>,
) -> DataFusionResult<PrimSpanProbeOutcome> {
    let prep_aux_bytes = prepared_primitive_aux_bytes::<i64>(sliced.len());
    let _ = reserve_temp_decode(bctx.aux_reservation, prep_aux_bytes)?;
    match ptype {
        PType::I8 => {
            dispatch_probe_prepared_signed::<i8>(sliced, span_ancestor, local_start, flags, bctx)
        }
        PType::I16 => {
            dispatch_probe_prepared_signed::<i16>(sliced, span_ancestor, local_start, flags, bctx)
        }
        PType::I32 => {
            dispatch_probe_prepared_signed::<i32>(sliced, span_ancestor, local_start, flags, bctx)
        }
        PType::I64 => {
            dispatch_probe_prepared_signed::<i64>(sliced, span_ancestor, local_start, flags, bctx)
        }
        PType::U8 => {
            dispatch_probe_prepared_unsigned::<u8>(sliced, span_ancestor, local_start, flags, bctx)
        }
        PType::U16 => dispatch_probe_prepared_unsigned::<u16>(
            sliced,
            span_ancestor,
            local_start,
            flags,
            bctx,
        ),
        PType::U32 => dispatch_probe_prepared_unsigned::<u32>(
            sliced,
            span_ancestor,
            local_start,
            flags,
            bctx,
        ),
        PType::U64 => dispatch_probe_prepared_unsigned::<u64>(
            sliced,
            span_ancestor,
            local_start,
            flags,
            bctx,
        ),
        _ => Ok(PrimSpanProbeOutcome::Fallback),
    }
}

/// Probes one peeled Vortex primitive scalar span through prepared tiles,
/// `Dict`, `RunEnd`, or canonical `PrimitiveArray` without Arrow conversion.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_probe_vortex_prim_span(
    col_leaf: &VortexArrayRef,
    span: std::ops::Range<usize>,
    local_start: usize,
    span_ancestor: &Validity,
    flags: (bool, bool),
    bctx: &mut Pass2ScalarProbeCtx<'_>,
) -> DataFusionResult<PrimSpanProbeOutcome> {
    let (admit_null, populate_fixed) = flags;
    let span_prev_reserved = bctx.aux_reservation.reserved();
    let span_scratch_before = bctx.scratch.allocated_bytes();
    let span_fixed_before = bctx.admitted_fixed_capacity_bytes();
    let unwrapped =
        unwrap_or_exec_prim_extension(col_leaf.clone(), bctx.ctx, bctx.aux_reservation)?;
    let sliced = if span.start == 0 && span.len() == unwrapped.len() {
        unwrapped
    } else {
        unwrapped
            .slice(span)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    let outcome = if let DType::Primitive(ptype, _) = *sliced.dtype() {
        let prep = try_probe_prepared_primitive_dispatch(
            &sliced,
            ptype,
            span_ancestor,
            local_start,
            flags,
            bctx,
        )?;
        if prep != PrimSpanProbeOutcome::Fallback {
            prep
        } else if try_probe_dict_primitive(&sliced, span_ancestor, local_start, admit_null, bctx)?
            || try_probe_run_end_primitive(&sliced, span_ancestor, local_start, admit_null, bctx)?
        {
            PrimSpanProbeOutcome::AdmittedUnpopulated
        } else {
            let est_bytes = sliced
                .len()
                .saturating_mul(ptype.byte_width())
                .saturating_add(sliced.len().div_ceil(8));
            let _ = reserve_temp_decode(bctx.aux_reservation, est_bytes)?;
            let prim = sliced
                .clone()
                .execute::<PrimitiveArray>(bctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            try_probe_prepared_primitive_dispatch(
                &prim.into_array(),
                ptype,
                span_ancestor,
                local_start,
                (admit_null, populate_fixed),
                bctx,
            )?
        }
    } else {
        PrimSpanProbeOutcome::Fallback
    };
    let fixed_delta = bctx
        .admitted_fixed_capacity_bytes()
        .saturating_sub(span_fixed_before);
    release_temp_decode(
        bctx.aux_reservation,
        span_prev_reserved.saturating_add(fixed_delta),
        span_scratch_before,
        bctx.scratch.allocated_bytes(),
    );
    Ok(outcome)
}

/// Attempts native primitive probing across all peeled `col_spans`, returning
/// `(all_admitted_natively, all_prepared_populated)`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_probe_vortex_prim_spans(
    col_spans: &[(VortexArrayRef, usize, usize, usize)],
    base_len: usize,
    ancestor: &Validity,
    admit_null: bool,
    bctx: &mut Pass2ScalarProbeCtx<'_>,
) -> DataFusionResult<(bool, bool)> {
    let mut all_prepared = bctx.admitted_fixed.is_some();
    for &(ref col_leaf, span_off, span_len, local_start) in col_spans {
        if span_len == 0 {
            continue;
        }
        check_cancelled(bctx.cancel)?;
        let span_ancestor = if local_start == 0 && span_len == base_len {
            ancestor.clone()
        } else {
            slice_validity(ancestor, local_start, span_len)?
        };
        let outcome = try_probe_vortex_prim_span(
            col_leaf,
            span_off..span_off + span_len,
            local_start,
            &span_ancestor,
            (admit_null, all_prepared),
            bctx,
        )?;
        match outcome {
            PrimSpanProbeOutcome::Fallback => {
                bctx.admitted_rows.clear();
                if let Some(fixed) = bctx.admitted_fixed.as_deref_mut() {
                    fixed.clear();
                }
                return Ok((false, false));
            }
            PrimSpanProbeOutcome::AdmittedPrepared => {}
            PrimSpanProbeOutcome::AdmittedUnpopulated => {
                all_prepared = false;
                if let Some(fixed) = bctx.admitted_fixed.as_deref_mut() {
                    fixed.clear();
                }
            }
        }
    }
    Ok((true, all_prepared))
}

/// Probes ONLY the Vortex scalar column against `bctx.admission`, populating
/// `bctx.admitted_rows` (relative to `0..base_len`) and, when every non-empty
/// span uses prepared primitive tiles, `bctx.admitted_fixed`. Returns
/// `(Some(arrow_arr), false)` on Arrow fallback, or `(None, populated)` when
/// native probing covered the entire span.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation or Vortex/Arrow decode failure.
fn probe_vortex_scalar_column(
    field_arr: &VortexArrayRef,
    base_off: usize,
    base_len: usize,
    ancestor: &Validity,
    bctx: &mut Pass2ScalarProbeCtx<'_>,
) -> DataFusionResult<(Option<ArrayRef>, bool)> {
    let mut col_spans = Vec::new();
    peel_chunked_and_slice(field_arr, base_off, base_len, 0, &mut col_spans);
    let admit_null = bctx.admission.admit_null();

    // Fast prepared-tile / Dict / RunEnd / native-Primitive path when every
    // peeled span is a supported primitive or temporal extension.
    if matches!(
        bctx.admission,
        CompactAdmitSet::I64(_) | CompactAdmitSet::U64(_)
    ) {
        let (native_ok, populated) =
            try_probe_vortex_prim_spans(&col_spans, base_len, ancestor, admit_null, bctx)?;
        if native_ok {
            let exact_populated = populated
                && bctx
                    .admitted_fixed
                    .as_deref()
                    .is_some_and(|col| col.len() == bctx.admitted_rows.len());
            return Ok((None, exact_populated));
        }
        bctx.admitted_rows.clear();
        if let Some(fixed) = bctx.admitted_fixed.as_deref_mut() {
            fixed.clear();
        }
    }

    // Single-column Arrow fallback (strings, booleans, or non-prepared primitives).
    let sliced = if base_off == 0 && base_len == field_arr.len() {
        field_arr.clone()
    } else {
        field_arr
            .slice(base_off..base_off + base_len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    let arrow_arr = sliced
        .execute_arrow(None, bctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let ancestor_mask = match ancestor {
        Validity::NonNullable | Validity::AllValid => None,
        _ => Some(
            ancestor
                .execute_mask(base_len, bctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        ),
    };
    collect_admitted_rows_arrow(
        arrow_arr.as_ref(),
        ancestor_mask.as_ref(),
        bctx.admission,
        bctx.admitted_rows,
        bctx.cancel,
    )?;
    Ok((Some(arrow_arr), false))
}

/// Grows `vals` capacity to hold at least `extra_len` additional items, charging
/// the capacity delta against `res` before allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` refuses growth or
/// vector reservation fails.
fn ensure_admitted_vals_cap<V>(
    vals: &mut Vec<Option<V>>,
    res: &mut FusedReservation,
    extra_len: usize,
) -> DataFusionResult<()> {
    let need_len = vals.len().saturating_add(extra_len);
    let cur_cap = vals.capacity();
    if need_len <= cur_cap {
        return Ok(());
    }
    let next_cap = need_len.max(cur_cap.saturating_mul(2)).max(FL_CHUNK_SIZE);
    let delta_bytes = next_cap
        .saturating_sub(cur_cap)
        .saturating_mul(size_of::<Option<V>>());
    res.try_grow(delta_bytes)?;
    vals.try_reserve_exact(next_cap - vals.len()).map_err(|e| {
        DataFusionError::ResourcesExhausted(format!("admitted fixed col alloc failed: {e}"))
    })?;
    let actual_delta = vals
        .capacity()
        .saturating_sub(cur_cap)
        .saturating_mul(size_of::<Option<V>>());
    if actual_delta > delta_bytes {
        res.try_grow(actual_delta - delta_bytes)?;
    }
    Ok(())
}

/// Disjoint output sink borrowed by [`probe_prepared_signed_tile`] and
/// [`probe_prepared_unsigned_tile`] while `pctx.scratch` holds the live tile.
struct PreparedTileOut<'a, V> {
    admitted_rows: &'a mut Vec<u32>,
    admitted_vals: Option<(&'a mut Vec<Option<V>>, &'a mut FusedReservation)>,
}

/// Appends admitted row indices (and optional typed `i64` values) for one
/// prepared signed primitive tile.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if growing
/// `out.admitted_vals` exceeds the query memory pool.
fn probe_prepared_signed_tile<T: FastLanesChunkUnpack + SignedTileInt>(
    values: &[T],
    validity: TileValidity<'_>,
    row_base: usize,
    set: &FlatU64AdmitSet,
    run_state: &mut (Option<u64>, bool),
    out: &mut PreparedTileOut<'_, i64>,
) -> DataFusionResult<()> {
    let filter_words = set.prefilter_words();
    let filter_bits = set.prefilter_bits();
    match validity {
        TileValidity::AllNull => {
            if set.is_admitted_null_hoisted(filter_words, filter_bits) {
                let count = values.len();
                if let Some((vals, res)) = out.admitted_vals.as_mut() {
                    ensure_admitted_vals_cap(vals, res, count)?;
                    vals.resize(vals.len() + count, None);
                }
                for i in 0..count {
                    out.admitted_rows
                        .push(u32::try_from(row_base + i).expect("row index fits in u32"));
                }
            }
        }
        TileValidity::AllValid => {
            if let Some((vals, res)) = out.admitted_vals.as_mut() {
                ensure_admitted_vals_cap(vals, res, values.len())?;
            }
            let mut vals_out = out.admitted_vals.as_mut().map(|(v, _)| &mut **v);
            for (i, &raw) in values.iter().enumerate() {
                let val = raw.into_i64();
                let key = val.cast_unsigned();
                let admitted = if run_state.0 == Some(key) {
                    run_state.1
                } else {
                    let a = set.is_admitted_hoisted(key, filter_words, filter_bits);
                    *run_state = (Some(key), a);
                    a
                };
                if admitted {
                    out.admitted_rows
                        .push(u32::try_from(row_base + i).expect("row index fits in u32"));
                    if let Some(vals) = vals_out.as_deref_mut() {
                        vals.push(Some(val));
                    }
                }
            }
        }
        TileValidity::Mask(mask) => {
            if let Some((vals, res)) = out.admitted_vals.as_mut() {
                ensure_admitted_vals_cap(vals, res, values.len())?;
            }
            let mut vals_out = out.admitted_vals.as_mut().map(|(v, _)| &mut **v);
            for (i, (&raw, &is_valid)) in values.iter().zip(mask.iter()).enumerate() {
                let (val_opt, admitted) = if is_valid {
                    let val = raw.into_i64();
                    let key = val.cast_unsigned();
                    let a = if run_state.0 == Some(key) {
                        run_state.1
                    } else {
                        let a = set.is_admitted_hoisted(key, filter_words, filter_bits);
                        *run_state = (Some(key), a);
                        a
                    };
                    (Some(val), a)
                } else {
                    (
                        None,
                        set.is_admitted_null_hoisted(filter_words, filter_bits),
                    )
                };
                if admitted {
                    out.admitted_rows
                        .push(u32::try_from(row_base + i).expect("row index fits in u32"));
                    if let Some(vals) = vals_out.as_deref_mut() {
                        vals.push(val_opt);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Probes a prepared signed integer span against `set`, appending admitted row
/// indices (`pctx.local_start + idx`) into `pctx.admitted_rows` and optionally
/// admitted values into `pctx.admitted_vals`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, tile decode failure, or
/// memory exhaustion.
fn try_probe_prepared_signed<T: FastLanesChunkUnpack + SignedTileInt>(
    array: &VortexArrayRef,
    ancestor: &Validity,
    set: &FlatU64AdmitSet,
    pctx: PreparedProbeCtx<'_, T, i64>,
) -> DataFusionResult<bool> {
    let ancestors = std::slice::from_ref(ancestor);
    let Some(prepared) = PreparedPrimitive::<T>::try_new(array.clone(), ancestors, pctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut run_state: (Option<u64>, bool) = (None, false);
    let mut out = PreparedTileOut {
        admitted_rows: pctx.admitted_rows,
        admitted_vals: pctx.admitted_vals,
    };
    let mut row = 0usize;
    while row < len {
        check_cancelled(pctx.cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let tile = prepared
            .decode_tile(row..end, pctx.scratch)
            .map_err(df_vortex_err)?;
        probe_prepared_signed_tile(
            tile.values,
            tile.validity,
            pctx.local_start + row,
            set,
            &mut run_state,
            &mut out,
        )?;
        row = end;
    }
    Ok(true)
}

/// Appends admitted row indices (and optional typed `u64` values) for one
/// prepared unsigned primitive tile.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if growing
/// `out.admitted_vals` exceeds the query memory pool.
fn probe_prepared_unsigned_tile<T: FastLanesChunkUnpack + UnsignedTileInt>(
    values: &[T],
    validity: TileValidity<'_>,
    row_base: usize,
    set: &FlatU64AdmitSet,
    run_state: &mut (Option<u64>, bool),
    out: &mut PreparedTileOut<'_, u64>,
) -> DataFusionResult<()> {
    let filter_words = set.prefilter_words();
    let filter_bits = set.prefilter_bits();
    match validity {
        TileValidity::AllNull => {
            if set.is_admitted_null_hoisted(filter_words, filter_bits) {
                let count = values.len();
                if let Some((vals, res)) = out.admitted_vals.as_mut() {
                    ensure_admitted_vals_cap(vals, res, count)?;
                    vals.resize(vals.len() + count, None);
                }
                for i in 0..count {
                    out.admitted_rows
                        .push(u32::try_from(row_base + i).expect("row index fits in u32"));
                }
            }
        }
        TileValidity::AllValid => {
            if let Some((vals, res)) = out.admitted_vals.as_mut() {
                ensure_admitted_vals_cap(vals, res, values.len())?;
            }
            let mut vals_out = out.admitted_vals.as_mut().map(|(v, _)| &mut **v);
            for (i, &raw) in values.iter().enumerate() {
                let key = raw.into_u64();
                let admitted = if run_state.0 == Some(key) {
                    run_state.1
                } else {
                    let a = set.is_admitted_hoisted(key, filter_words, filter_bits);
                    *run_state = (Some(key), a);
                    a
                };
                if admitted {
                    out.admitted_rows
                        .push(u32::try_from(row_base + i).expect("row index fits in u32"));
                    if let Some(vals) = vals_out.as_deref_mut() {
                        vals.push(Some(key));
                    }
                }
            }
        }
        TileValidity::Mask(mask) => {
            if let Some((vals, res)) = out.admitted_vals.as_mut() {
                ensure_admitted_vals_cap(vals, res, values.len())?;
            }
            let mut vals_out = out.admitted_vals.as_mut().map(|(v, _)| &mut **v);
            for (i, (&raw, &is_valid)) in values.iter().zip(mask.iter()).enumerate() {
                let (val_opt, admitted) = if is_valid {
                    let key = raw.into_u64();
                    let a = if run_state.0 == Some(key) {
                        run_state.1
                    } else {
                        let a = set.is_admitted_hoisted(key, filter_words, filter_bits);
                        *run_state = (Some(key), a);
                        a
                    };
                    (Some(key), a)
                } else {
                    (
                        None,
                        set.is_admitted_null_hoisted(filter_words, filter_bits),
                    )
                };
                if admitted {
                    out.admitted_rows
                        .push(u32::try_from(row_base + i).expect("row index fits in u32"));
                    if let Some(vals) = vals_out.as_deref_mut() {
                        vals.push(val_opt);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Probes a prepared unsigned integer span against `set` using a hoisted 2-bit
/// prefilter and consecutive-run collapsing, appending admitted row indices
/// (`pctx.local_start + idx`) into `pctx.admitted_rows` and optionally admitted
/// values into `pctx.admitted_vals`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, tile decode failure, or
/// memory exhaustion.
fn try_probe_prepared_unsigned<T: FastLanesChunkUnpack + UnsignedTileInt>(
    array: &VortexArrayRef,
    ancestor: &Validity,
    set: &FlatU64AdmitSet,
    pctx: PreparedProbeCtx<'_, T, u64>,
) -> DataFusionResult<bool> {
    let ancestors = std::slice::from_ref(ancestor);
    let Some(prepared) = PreparedPrimitive::<T>::try_new(array.clone(), ancestors, pctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut run_state: (Option<u64>, bool) = (None, false);
    let mut out = PreparedTileOut {
        admitted_rows: pctx.admitted_rows,
        admitted_vals: pctx.admitted_vals,
    };
    let mut row = 0usize;
    while row < len {
        check_cancelled(pctx.cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let tile = prepared
            .decode_tile(row..end, pctx.scratch)
            .map_err(df_vortex_err)?;
        probe_prepared_unsigned_tile(
            tile.values,
            tile.validity,
            pctx.local_start + row,
            set,
            &mut run_state,
            &mut out,
        )?;
        row = end;
    }
    Ok(true)
}

/// Probes an Arrow scalar array against `admission` using zero-allocation
/// borrowed values with consecutive-run collapsing (so each run of identical
/// primary keys probes `admission` once), appending admitted row indices into
/// `admitted_rows` and polling `cancel` every 4,096 rows.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on unsupported Arrow data types or
/// cancellation.
fn collect_admitted_rows_arrow(
    array: &dyn Array,
    ancestor_mask: Option<&vortex::mask::Mask>,
    admission: &CompactAdmitSet,
    admitted_rows: &mut Vec<u32>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let admit_null = admission.admit_null();
    let mut last_u64: Option<u64> = None;
    let mut last_bytes: Option<&[u8]> = None;
    let mut last_admitted = false;
    for row in 0..array.len() {
        if (row & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        let is_admitted = if ancestor_is_valid(ancestor_mask, row) {
            match extract_borrowed_val(array, row)? {
                BorrowedKeyVal::Null => admit_null,
                BorrowedKeyVal::Int64(v) => {
                    let k = v.cast_unsigned();
                    if last_u64 == Some(k) {
                        last_admitted
                    } else {
                        let a = admission.is_admitted_i64(v);
                        last_u64 = Some(k);
                        last_admitted = a;
                        a
                    }
                }
                BorrowedKeyVal::UInt64(v) => {
                    if last_u64 == Some(v) {
                        last_admitted
                    } else {
                        let a = admission.is_admitted_u64(v);
                        last_u64 = Some(v);
                        last_admitted = a;
                        a
                    }
                }
                BorrowedKeyVal::Bool(v) => admission.is_admitted_bool(v),
                BorrowedKeyVal::Bytes(b) | BorrowedKeyVal::DictBytes { bytes: b, .. } => {
                    if last_bytes == Some(b) {
                        last_admitted
                    } else {
                        let a = admission.is_admitted_bytes(b);
                        last_bytes = Some(b);
                        last_admitted = a;
                        a
                    }
                }
            }
        } else {
            admit_null
        };
        if is_admitted {
            admitted_rows.push(u32::try_from(row).expect("batch row fits in u32"));
        }
    }
    Ok(())
}

/// Decoded per-column input for Pass-2 Vortex survivor aggregation.
enum Pass2ColData {
    /// Standard Arrow array (primitives, booleans, or non-dictionary strings).
    Arrow(ArrayRef),
    /// Zero-copy dictionary-encoded string/binary column carrying decoded
    /// integer codes plus its pinned `dict_slot` in [`Pass2WorkerShards::worker_dicts`].
    Dict { codes: ArrayRef, dict_slot: u32 },
}

/// Decoded rider column input for Pass-2 survivor aggregation.
#[derive(Clone)]
struct Pass2RiderCol {
    /// Decoded Arrow array for this rider column.
    array: ArrayRef,
    /// `true` when `array` is indexed by `orig_row` (full span), `false` when
    /// `take`-compacted and indexed by `compact_idx`.
    is_full_span: bool,
}

/// Resolves an unwrapped Vortex dictionary `values` array into a zero-copy
/// [`DictValuesSlice`], returning `Ok(None)` for non-string/binary value types.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if Vortex fails to execute the
/// dictionary values into a [`VarBinViewArray`] or materialize its validity mask.
fn resolve_pass2_dict_values_slice(
    values: &VortexArrayRef,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<DictValuesSlice>> {
    if let Some(retained) = extract_retained_flat_dict(values) {
        Ok(Some(DictValuesSlice::Flat(retained)))
    } else if let Some(vbv) = values.as_opt::<VarBinView>() {
        let vbv_owned = vbv.into_owned();
        let validity = vbv_owned
            .validity()
            .and_then(|v| v.execute_mask(vbv_owned.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        Ok(Some(DictValuesSlice::VarBinView {
            values: vbv_owned,
            validity,
        }))
    } else if matches!(values.dtype(), DType::Utf8(_) | DType::Binary(_)) {
        let vbv_owned = values
            .clone()
            .execute::<VarBinViewArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let validity = vbv_owned
            .validity()
            .and_then(|v| v.execute_mask(vbv_owned.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        Ok(Some(DictValuesSlice::VarBinView {
            values: vbv_owned,
            validity,
        }))
    } else {
        Ok(None)
    }
}

/// Extracts an unsigned 32-bit dictionary code from a primitive Arrow `codes`
/// array at `row`, returning `Ok(None)` for `NULL` codes.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `codes` has an unsupported type or
/// a negative/out-of-range code.
#[inline]
fn extract_dict_code_u32(codes: &dyn Array, row: usize) -> DataFusionResult<Option<u32>> {
    if codes.is_null(row) {
        return Ok(None);
    }
    let code =
        match codes.data_type() {
            DataType::UInt8 => u32::from(downcast_arr::<UInt8Array>(codes)?.value(row)),
            DataType::UInt16 => u32::from(downcast_arr::<UInt16Array>(codes)?.value(row)),
            DataType::UInt32 => downcast_arr::<UInt32Array>(codes)?.value(row),
            DataType::UInt64 => u32::try_from(downcast_arr::<UInt64Array>(codes)?.value(row))
                .map_err(|_| {
                    DataFusionError::Execution("u64 dictionary code exceeds u32".to_owned())
                })?,
            DataType::Int8 => u32::try_from(downcast_arr::<Int8Array>(codes)?.value(row))
                .map_err(|_| DataFusionError::Execution("negative dictionary code".to_owned()))?,
            DataType::Int16 => u32::try_from(downcast_arr::<Int16Array>(codes)?.value(row))
                .map_err(|_| DataFusionError::Execution("negative dictionary code".to_owned()))?,
            DataType::Int32 => u32::try_from(downcast_arr::<Int32Array>(codes)?.value(row))
                .map_err(|_| DataFusionError::Execution("negative dictionary code".to_owned()))?,
            DataType::Int64 => u32::try_from(downcast_arr::<Int64Array>(codes)?.value(row))
                .map_err(|_| {
                    DataFusionError::Execution("i64 dictionary code out of u32 range".to_owned())
                })?,
            other => {
                return Err(DataFusionError::Execution(format!(
                    "unsupported dictionary code array type: {other:?}"
                )));
            }
        };
    Ok(Some(code))
}

/// Extracts a zero-allocation [`BorrowedKeyVal`] from one [`Pass2ColData`] at
/// `row`, returning [`BorrowedKeyVal::DictBytes`] for zero-copy dictionary
/// columns.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on unsupported types or invalid codes.
#[inline]
fn extract_pass2_col_val<'a>(
    col: &'a Pass2ColData,
    worker_dicts: &'a DictRegistry,
    row: usize,
) -> DataFusionResult<BorrowedKeyVal<'a>> {
    match col {
        Pass2ColData::Arrow(arr) => extract_borrowed_val(arr.as_ref(), row),
        Pass2ColData::Dict { codes, dict_slot } => {
            let Some(code) = extract_dict_code_u32(codes.as_ref(), row)? else {
                return Ok(BorrowedKeyVal::Null);
            };
            match worker_dicts.get(*dict_slot).get_opt_bytes(code)? {
                None => Ok(BorrowedKeyVal::Null),
                Some(bytes) => Ok(BorrowedKeyVal::DictBytes {
                    bytes,
                    dict_slot: *dict_slot,
                    code,
                }),
            }
        }
    }
}

/// Aggregates survivor-only `take`-compacted Pass-2 columns (mixing Arrow
/// arrays and zero-copy dictionary columns) into `shards`, polling `cancel`
/// every 4,096 rows.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on decode, cancellation, or memory exhaustion.
fn aggregate_taken_pass2_cols(
    cols: &[Pass2ColData],
    rider_cols: &[Option<Pass2RiderCol>],
    reused_full_scalar_pos: Option<usize>,
    ancestor_mask: Option<&vortex::mask::Mask>,
    admitted_rows: &[u32],
    shards: &mut Pass2WorkerShards,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let mut probe_buf = Vec::with_capacity(cols.len());
    for (compact_idx, &orig_row_u32) in admitted_rows.iter().enumerate() {
        if (compact_idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        let orig_row = orig_row_u32 as usize;
        probe_buf.clear();
        let valid = ancestor_is_valid(ancestor_mask, orig_row);
        for (pos, col) in cols.iter().enumerate() {
            if valid {
                let row = if reused_full_scalar_pos == Some(pos) {
                    orig_row
                } else {
                    compact_idx
                };
                probe_buf.push(extract_pass2_col_val(col, &shards.worker_dicts, row)?);
            } else {
                probe_buf.push(BorrowedKeyVal::Null);
            }
        }
        let hash = hash_composite_probe(&probe_buf, &shards.hasher);
        let part = partition_for_hash(hash, shards.part_mask);
        let worker_dicts =
            (!shards.worker_dicts.dicts().is_empty()).then_some(&shards.worker_dicts);
        let slot = shards.shards[part].add_group_with_hash(&probe_buf, worker_dicts, hash, 1)?;
        if !rider_cols.is_empty() {
            shards.shards[part].update_riders_from_pass2_cols(
                slot,
                rider_cols,
                orig_row,
                compact_idx,
                valid,
            )?;
        }
    }
    Ok(())
}

/// Aggregates ONLY `admitted_rows` from full-span Pass-2 columns (mixing Arrow
/// arrays and zero-copy dictionary columns) into `shards`, polling `cancel`
/// every 4,096 rows.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on decode, cancellation, or memory exhaustion.
fn aggregate_admitted_pass2_cols(
    cols: &[Pass2ColData],
    rider_cols: &[Option<Pass2RiderCol>],
    ancestor_mask: Option<&vortex::mask::Mask>,
    admitted_rows: &[u32],
    shards: &mut Pass2WorkerShards,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let mut probe_buf = Vec::with_capacity(cols.len());
    for (idx, &row_u32) in admitted_rows.iter().enumerate() {
        if (idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        let row = row_u32 as usize;
        probe_buf.clear();
        let valid = ancestor_is_valid(ancestor_mask, row);
        for col in cols {
            if valid {
                probe_buf.push(extract_pass2_col_val(col, &shards.worker_dicts, row)?);
            } else {
                probe_buf.push(BorrowedKeyVal::Null);
            }
        }
        let hash = hash_composite_probe(&probe_buf, &shards.hasher);
        let part = partition_for_hash(hash, shards.part_mask);
        let worker_dicts =
            (!shards.worker_dicts.dicts().is_empty()).then_some(&shards.worker_dicts);
        let slot = shards.shards[part].add_group_with_hash(&probe_buf, worker_dicts, hash, 1)?;
        if !rider_cols.is_empty() {
            shards.shards[part].update_riders_from_pass2_cols(slot, rider_cols, row, row, valid)?;
        }
    }
    Ok(())
}

/// Aggregates ONLY `admitted_rows` from full-span Arrow `group_arrays` into
/// `shards` with zero per-row `Vec`/`String` allocation, polling `cancel` every
/// 4,096 rows.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on decode, cancellation, or memory exhaustion.
fn aggregate_admitted_arrow_rows(
    group_arrays: &[&dyn Array],
    rider_arrays: &[Option<&dyn Array>],
    ancestor_mask: Option<&vortex::mask::Mask>,
    admitted_rows: &[u32],
    shards: &mut Pass2WorkerShards,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let mut probe_buf = Vec::with_capacity(group_arrays.len());
    for (idx, &row_u32) in admitted_rows.iter().enumerate() {
        if (idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        let row = row_u32 as usize;
        probe_buf.clear();
        let valid = ancestor_is_valid(ancestor_mask, row);
        for &arr in group_arrays {
            if valid {
                probe_buf.push(extract_borrowed_val(arr, row)?);
            } else {
                probe_buf.push(BorrowedKeyVal::Null);
            }
        }
        shards.add_group_with_riders(&probe_buf, 1, rider_arrays, row, valid)?;
    }
    Ok(())
}

// ============================================================================
// Shared Vortex / Arrow helpers
// ============================================================================

/// Checks `cancel` and returns a cancellation execution error if triggered.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `cancel` is cancelled.
#[inline]
fn check_cancelled(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    Ok(())
}

/// Returns `true` when `row` is valid in `ancestor_mask` (or when `None`).
#[inline]
fn ancestor_is_valid(ancestor_mask: Option<&vortex::mask::Mask>, row: usize) -> bool {
    ancestor_mask.is_none_or(|m| m.value(row))
}

/// Extracts a zero-allocation [`BorrowedKeyVal`] from `array` at `row`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on unsupported Arrow data types or
/// invalid dictionary indices.
fn extract_borrowed_val(array: &dyn Array, row: usize) -> DataFusionResult<BorrowedKeyVal<'_>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(BorrowedKeyVal::Null);
        };
        return extract_borrowed_val(values, idx);
    }
    if array.is_null(row) {
        return Ok(BorrowedKeyVal::Null);
    }
    match array.data_type() {
        DataType::Utf8 => Ok(BorrowedKeyVal::Bytes(
            downcast_arr::<StringArray>(array)?.value(row).as_bytes(),
        )),
        DataType::LargeUtf8 => Ok(BorrowedKeyVal::Bytes(
            downcast_arr::<LargeStringArray>(array)?
                .value(row)
                .as_bytes(),
        )),
        DataType::Utf8View => Ok(BorrowedKeyVal::Bytes(
            downcast_arr::<StringViewArray>(array)?
                .value(row)
                .as_bytes(),
        )),
        DataType::Binary => Ok(BorrowedKeyVal::Bytes(
            downcast_arr::<BinaryArray>(array)?.value(row),
        )),
        DataType::LargeBinary => Ok(BorrowedKeyVal::Bytes(
            downcast_arr::<LargeBinaryArray>(array)?.value(row),
        )),
        DataType::BinaryView => Ok(BorrowedKeyVal::Bytes(
            downcast_arr::<BinaryViewArray>(array)?.value(row),
        )),
        DataType::Boolean => Ok(BorrowedKeyVal::Bool(
            downcast_arr::<BooleanArray>(array)?.value(row),
        )),
        DataType::Int8 => Ok(BorrowedKeyVal::Int64(i64::from(
            downcast_arr::<Int8Array>(array)?.value(row),
        ))),
        DataType::Int16 => Ok(BorrowedKeyVal::Int64(i64::from(
            downcast_arr::<Int16Array>(array)?.value(row),
        ))),
        DataType::Int32 => Ok(BorrowedKeyVal::Int64(i64::from(
            downcast_arr::<Int32Array>(array)?.value(row),
        ))),
        DataType::Int64 => Ok(BorrowedKeyVal::Int64(
            downcast_arr::<Int64Array>(array)?.value(row),
        )),
        DataType::Date32 => Ok(BorrowedKeyVal::Int64(i64::from(
            downcast_arr::<Date32Array>(array)?.value(row),
        ))),
        DataType::Date64 => Ok(BorrowedKeyVal::Int64(
            downcast_arr::<Date64Array>(array)?.value(row),
        )),
        DataType::Timestamp(unit, _) => {
            let v = match unit {
                TimeUnit::Second => downcast_arr::<TimestampSecondArray>(array)?.value(row),
                TimeUnit::Millisecond => {
                    downcast_arr::<TimestampMillisecondArray>(array)?.value(row)
                }
                TimeUnit::Microsecond => {
                    downcast_arr::<TimestampMicrosecondArray>(array)?.value(row)
                }
                TimeUnit::Nanosecond => downcast_arr::<TimestampNanosecondArray>(array)?.value(row),
            };
            Ok(BorrowedKeyVal::Int64(v))
        }
        DataType::UInt8 => Ok(BorrowedKeyVal::UInt64(u64::from(
            downcast_arr::<UInt8Array>(array)?.value(row),
        ))),
        DataType::UInt16 => Ok(BorrowedKeyVal::UInt64(u64::from(
            downcast_arr::<UInt16Array>(array)?.value(row),
        ))),
        DataType::UInt32 => Ok(BorrowedKeyVal::UInt64(u64::from(
            downcast_arr::<UInt32Array>(array)?.value(row),
        ))),
        DataType::UInt64 => Ok(BorrowedKeyVal::UInt64(
            downcast_arr::<UInt64Array>(array)?.value(row),
        )),
        other => Err(DataFusionError::Execution(format!(
            "unsupported two-pass composite key type: {other:?}"
        ))),
    }
}

/// Extracts an optional signed 64-bit integer (including narrow signed/unsigned
/// integers, dates, and timestamps) from `array` at `row` for scalar rider
/// accumulation, unwrapping Arrow dictionary encoding when present.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `array` has an unsupported type or
/// an invalid dictionary index.
fn extract_rider_i64(array: &dyn Array, row: usize) -> DataFusionResult<Option<i64>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_rider_i64(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let val = match array.data_type() {
        DataType::Int8 => i64::from(downcast_arr::<Int8Array>(array)?.value(row)),
        DataType::Int16 => i64::from(downcast_arr::<Int16Array>(array)?.value(row)),
        DataType::Int32 => i64::from(downcast_arr::<Int32Array>(array)?.value(row)),
        DataType::Int64 => downcast_arr::<Int64Array>(array)?.value(row),
        DataType::UInt8 => i64::from(downcast_arr::<UInt8Array>(array)?.value(row)),
        DataType::UInt16 => i64::from(downcast_arr::<UInt16Array>(array)?.value(row)),
        DataType::UInt32 => i64::from(downcast_arr::<UInt32Array>(array)?.value(row)),
        DataType::Date32 => i64::from(downcast_arr::<Date32Array>(array)?.value(row)),
        DataType::Date64 => downcast_arr::<Date64Array>(array)?.value(row),
        DataType::Timestamp(unit, _) => match unit {
            TimeUnit::Second => downcast_arr::<TimestampSecondArray>(array)?.value(row),
            TimeUnit::Millisecond => downcast_arr::<TimestampMillisecondArray>(array)?.value(row),
            TimeUnit::Microsecond => downcast_arr::<TimestampMicrosecondArray>(array)?.value(row),
            TimeUnit::Nanosecond => downcast_arr::<TimestampNanosecondArray>(array)?.value(row),
        },
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported two-pass i64 rider input type: {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Extracts an optional unsigned 64-bit integer from `array` at `row` for
/// scalar rider accumulation, unwrapping Arrow dictionary encoding when present.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `array` has an unsupported type or
/// an invalid dictionary index.
fn extract_rider_u64(array: &dyn Array, row: usize) -> DataFusionResult<Option<u64>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_rider_u64(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let val = match array.data_type() {
        DataType::UInt8 => u64::from(downcast_arr::<UInt8Array>(array)?.value(row)),
        DataType::UInt16 => u64::from(downcast_arr::<UInt16Array>(array)?.value(row)),
        DataType::UInt32 => u64::from(downcast_arr::<UInt32Array>(array)?.value(row)),
        DataType::UInt64 => downcast_arr::<UInt64Array>(array)?.value(row),
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported two-pass u64 rider input type: {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Extracts an optional `f64` from any numeric Arrow `array` at `row` for
/// `SUM(f64)` / `AVG` / `MIN` / `MAX` rider accumulation, unwrapping Arrow
/// dictionary encoding when present.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `array` has an unsupported type or
/// an invalid dictionary index.
fn extract_rider_f64(array: &dyn Array, row: usize) -> DataFusionResult<Option<f64>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_rider_f64(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let val = match array.data_type() {
        DataType::Int8 => f64::from(downcast_arr::<Int8Array>(array)?.value(row)),
        DataType::Int16 => f64::from(downcast_arr::<Int16Array>(array)?.value(row)),
        DataType::Int32 => f64::from(downcast_arr::<Int32Array>(array)?.value(row)),
        DataType::Int64 => downcast_arr::<Int64Array>(array)?.value(row) as f64,
        DataType::UInt8 => f64::from(downcast_arr::<UInt8Array>(array)?.value(row)),
        DataType::UInt16 => f64::from(downcast_arr::<UInt16Array>(array)?.value(row)),
        DataType::UInt32 => f64::from(downcast_arr::<UInt32Array>(array)?.value(row)),
        DataType::UInt64 => downcast_arr::<UInt64Array>(array)?.value(row) as f64,
        DataType::Float32 => f64::from(downcast_arr::<Float32Array>(array)?.value(row)),
        DataType::Float64 => downcast_arr::<Float64Array>(array)?.value(row),
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported two-pass f64 rider input type: {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Returns `true` when `array` at `row` is non-null (unwrapping dictionary
/// encoding when present).
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on an invalid dictionary index.
fn rider_array_is_valid(array: &dyn Array, row: usize) -> DataFusionResult<bool> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(false);
        };
        return rider_array_is_valid(values, idx);
    }
    Ok(!array.is_null(row))
}
