use super::*;

/// Returns the exact Unicode character count of a UTF-8 byte slice, using an
/// `O(1)` byte-length fast path when the slice is pure ASCII.
#[inline]
pub(crate) fn utf8_char_len(bytes: &[u8]) -> usize {
    if bytes.is_ascii() {
        bytes.len()
    } else {
        std::str::from_utf8(bytes).map_or_else(
            |_| bytes.iter().filter(|&&b| (b & 0xC0) != 0x80).count(),
            |s| s.chars().count(),
        )
    }
}

/// Returns the element width in bytes for numeric output types supported by
/// [`build_length_output_primitive`] and [`build_length_prim_from_iter`].
#[inline]
fn length_output_elem_bytes(output_dt: &DataType) -> Option<usize> {
    match output_dt {
        DataType::Int32 | DataType::UInt32 => Some(size_of::<u32>()),
        DataType::Int64 | DataType::UInt64 | DataType::Float64 => Some(size_of::<u64>()),
        _ => None,
    }
}

/// Evaluates SQL `length` / `char_length` / `character_length` directly over
/// UTF-8 dictionary values (`FlatDict`, compressed `OnPair`, or `VarBinView`),
/// using an ASCII fast path (`bytes.len()`) and exact UTF-8 character counting
/// for non-ASCII strings.
///
/// Pre-reserves scratch and output capacity on `reservation` before allocating
/// so tight memory pools return [`DataFusionError::ResourcesExhausted`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving scratch or
/// output capacity fails, or a [`DataFusionError`] if reading dictionary
/// validity or unpacking `OnPair` fails.
pub(super) fn try_eval_native_char_length(
    values: &VortexArrayRef,
    output_dt: &DataType,
    shared_eval: &SharedDictEvalRegistry,
    reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<VortexArrayRef>> {
    let Some(out_elem_bytes) = length_output_elem_bytes(output_dt) else {
        return Ok(None);
    };
    let extra_out_elem_bytes = if matches!(output_dt, DataType::UInt64) {
        0
    } else {
        out_elem_bytes
    };
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict(values) {
        let flat = retained.flat();
        let n = flat.len();
        let vals_bytes = n.saturating_mul(size_of::<u64>());
        let out_bytes = n.saturating_mul(extra_out_elem_bytes);
        reservation.try_grow(vals_bytes.saturating_add(out_bytes))?;
        let mut vals_u64 = Vec::with_capacity(n);
        if flat.bytes.is_ascii() {
            for w in flat.offsets.windows(2) {
                let Some(byte_len) = w[1].checked_sub(w[0]) else {
                    return Ok(None);
                };
                vals_u64.push(u64::from(byte_len));
            }
        } else {
            for w in flat.offsets.windows(2) {
                let (Ok(start), Ok(end)) = (usize::try_from(w[0]), usize::try_from(w[1])) else {
                    return Ok(None);
                };
                let Some(bytes) = flat.bytes.get(start..end) else {
                    return Ok(None);
                };
                vals_u64.push(utf8_char_len(bytes) as u64);
            }
        }
        let out = build_length_output_primitive(
            vals_u64,
            vortex::array::validity::Validity::NonNullable,
            output_dt,
        );
        if extra_out_elem_bytes > 0 {
            reservation.shrink(vals_bytes.min(reservation.size()));
        }
        return Ok(out);
    }
    if let Some(view) =
        super::optional_cache(shared_eval.get_or_build_onpair_view(values, ctx))?.flatten()
    {
        let num_tokens = view.num_tokens();
        let n = view.len();
        let tok_bytes = num_tokens.saturating_mul(size_of::<usize>());
        let vals_bytes = n.saturating_mul(size_of::<u64>());
        let out_bytes = n.saturating_mul(extra_out_elem_bytes);
        reservation.try_grow(
            tok_bytes
                .saturating_add(vals_bytes)
                .saturating_add(out_bytes),
        )?;
        let mut token_char_lens = Vec::with_capacity(num_tokens);
        for tid in 0..num_tokens {
            let code = u16::try_from(tid).expect("OnPair token ID fits in u16");
            let tok = view.dict_token(code);
            let clen = if tok.is_ascii() {
                tok.len()
            } else {
                // In valid UTF-8, every code point has exactly one non-continuation
                // byte `(b & 0xC0) != 0x80`, so character counts are additive across
                // arbitrary byte-pair token boundaries.
                tok.iter().filter(|&&b| (b & 0xC0) != 0x80).count()
            };
            token_char_lens.push(clen);
        }
        let all_valid = view.all_valid();
        let mut vals_u64 = Vec::with_capacity(n);
        for row in 0..n {
            if !all_valid && !view.is_valid(row) {
                vals_u64.push(0);
                continue;
            }
            let mut total = 0usize;
            for &code in view.row_codes(row) {
                total = total.saturating_add(token_char_lens[usize::from(code)]);
            }
            vals_u64.push(total as u64);
        }
        drop(token_char_lens);
        let validity = if all_valid {
            vortex::array::validity::Validity::NonNullable
        } else {
            vortex::array::validity::Validity::from_mask(
                view.validity().clone(),
                Nullability::Nullable,
            )
        };
        let out = build_length_output_primitive(vals_u64, validity, output_dt);
        let release = tok_bytes.saturating_add(if extra_out_elem_bytes > 0 {
            vals_bytes
        } else {
            0
        });
        reservation.shrink(release.min(reservation.size()));
        return Ok(out);
    }
    if matches!(values.dtype(), DType::Utf8(_)) {
        let n = values.len();
        let vals_bytes = n.saturating_mul(size_of::<u64>());
        let out_bytes = n.saturating_mul(extra_out_elem_bytes);
        reservation.try_grow(vals_bytes.saturating_add(out_bytes))?;
        let vbv = values
            .clone()
            .execute::<VarBinViewArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let validity = vbv
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let mask = validity
            .clone()
            .execute_mask(n, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let all_valid = mask.all_true();
        let mut vals_u64 = Vec::with_capacity(n);
        for row in 0..n {
            if !all_valid && !mask.value(row) {
                vals_u64.push(0);
                continue;
            }
            vals_u64.push(utf8_char_len(varbinview_bytes_at(&vbv, row)) as u64);
        }
        let out = build_length_output_primitive(vals_u64, validity, output_dt);
        if extra_out_elem_bytes > 0 {
            reservation.shrink(vals_bytes.min(reservation.size()));
        }
        return Ok(out);
    }
    Ok(None)
}

/// Builds a target [`PrimitiveArray`] (`Int32`/`Int64`/`UInt32`/`UInt64`) directly
/// from an iterator of `Option<u64>` scaled lengths without an intermediate `Vec<u64>`.
fn build_length_prim_from_iter(
    len: usize,
    iter: impl Iterator<Item = Option<u64>>,
    vx_validity: vortex::array::validity::Validity,
    output_dt: &DataType,
) -> Option<PrimitiveArray> {
    match output_dt {
        DataType::Int32 => {
            let mut v = Vec::with_capacity(len);
            for x in iter {
                let n = i32::try_from(x?).ok()?;
                v.push(n);
            }
            Some(PrimitiveArray::new(
                vortex::buffer::Buffer::from(v),
                vx_validity,
            ))
        }
        DataType::Int64 => {
            let mut v = Vec::with_capacity(len);
            for x in iter {
                let n = i64::try_from(x?).ok()?;
                v.push(n);
            }
            Some(PrimitiveArray::new(
                vortex::buffer::Buffer::from(v),
                vx_validity,
            ))
        }
        DataType::UInt32 => {
            let mut v = Vec::with_capacity(len);
            for x in iter {
                let n = u32::try_from(x?).ok()?;
                v.push(n);
            }
            Some(PrimitiveArray::new(
                vortex::buffer::Buffer::from(v),
                vx_validity,
            ))
        }
        DataType::UInt64 => {
            let mut v = Vec::with_capacity(len);
            for x in iter {
                v.push(x?);
            }
            Some(PrimitiveArray::new(
                vortex::buffer::Buffer::from(v),
                vx_validity,
            ))
        }
        DataType::Float64 => {
            let mut v = Vec::with_capacity(len);
            for x in iter {
                let n = u32::try_from(x?).ok()?;
                v.push(f64::from(n));
            }
            Some(PrimitiveArray::new(
                vortex::buffer::Buffer::from(v),
                vx_validity,
            ))
        }
        _ => None,
    }
}

/// Converts a sliced Arrow null buffer window `(offset, len)` into a Vortex
/// [`Mask`] and [`vortex::array::validity::Validity`] with an `O(1)` fast path
/// when no nulls are present.
fn arrow_nulls_to_vortex(
    array: &dyn arrow::array::Array,
    offset: usize,
    len: usize,
) -> (Mask, vortex::array::validity::Validity) {
    if let Some(nulls) = array.nulls() {
        let sliced = nulls.slice(offset, len);
        if sliced.null_count() > 0 {
            let mask = Mask::from_iter((0..len).map(|i| sliced.is_valid(i)));
            let validity =
                vortex::array::validity::Validity::from_mask(mask.clone(), Nullability::Nullable);
            return (mask, validity);
        }
    }
    (
        Mask::new_true(len),
        vortex::array::validity::Validity::NonNullable,
    )
}

/// Scales a Vortex [`PrimitiveArray`] of byte lengths by `mul` (`1` or `8`) into
/// the requested integer [`DataType`] (`Int32`/`Int64`/`UInt32`/`UInt64`) without
/// an intermediate `Vec<u64>`.
fn scale_length_primitive(
    prim: &PrimitiveArray,
    mul: u64,
    validity: vortex::array::validity::Validity,
    output_dt: &DataType,
) -> Option<PrimitiveArray> {
    let len = prim.len();
    match prim.ptype() {
        PType::U32 => build_length_prim_from_iter(
            len,
            prim.as_slice::<u32>()
                .iter()
                .map(|&v| u64::from(v).checked_mul(mul)),
            validity,
            output_dt,
        ),
        PType::I32 => build_length_prim_from_iter(
            len,
            prim.as_slice::<i32>()
                .iter()
                .map(|&v| u64::try_from(v).ok().and_then(|x| x.checked_mul(mul))),
            validity,
            output_dt,
        ),
        PType::U64 => build_length_prim_from_iter(
            len,
            prim.as_slice::<u64>().iter().map(|&v| v.checked_mul(mul)),
            validity,
            output_dt,
        ),
        PType::I64 => build_length_prim_from_iter(
            len,
            prim.as_slice::<i64>()
                .iter()
                .map(|&v| u64::try_from(v).ok().and_then(|x| x.checked_mul(mul))),
            validity,
            output_dt,
        ),
        _ => None,
    }
}

/// Evaluates `octet_length` / `byte_length` / `bit_length` / `char_length`
/// natively on non-dictionary [`VortexColumn`] variants (`OnPair` and
/// `ArrowFallback` over `StringView`/`BinaryView`/`Utf8`/`LargeUtf8`/`Binary`/
/// `LargeBinary`), returning a [`VortexColumn::Primitive`] with zero string
/// copies, zero `VarBinView` materialization, and zero Arrow `RecordBatch`
/// round-trip.
///
/// Pre-reserves scratch, validity mask, and output capacity on `pool` before
/// any allocation so tight query memory pools fail cleanly with
/// [`DataFusionError::ResourcesExhausted`]. On success, shrinks off temporary
/// scratch (such as intermediate `OnPair` primitive lengths) and returns the
/// retained [`MemoryReservation`] alongside the [`VortexColumn::Primitive`] so
/// output and validity bytes stay charged while the segment column is live.
/// On fallback (`Ok(None)`) or error, all temporary charges release immediately.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving scratch,
/// validity, or output capacity exceeds `pool`, or a [`DataFusionError`] if
/// slicing a Vortex array or reading its validity mask fails.
pub(super) fn try_eval_native_length_on_col(
    col: &VortexColumn,
    kernel: NativeKernel,
    output_dt: &DataType,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<(VortexColumn, MemoryReservation)>> {
    let Some(out_elem_bytes) = length_output_elem_bytes(output_dt) else {
        return Ok(None);
    };
    let reservation = MemoryConsumer::new("VortexAggregateExec[native_length_col]").register(pool);
    match col {
        VortexColumn::OnPair { array, offset, len } => {
            let mul: u64 = match kernel {
                NativeKernel::ByteLength => 1,
                NativeKernel::BitLength => 8,
                NativeKernel::CharLength
                | NativeKernel::TimestampSecondsPart(_)
                | NativeKernel::PrefixDelimExtract(_)
                | NativeKernel::IsNonEmpty
                | NativeKernel::IsEmpty => return Ok(None),
            };
            let prim_bytes = len.saturating_mul(size_of::<u64>());
            let mask_bytes = len.div_ceil(8);
            let out_bytes = len.saturating_mul(out_elem_bytes);
            reservation.try_grow(
                prim_bytes
                    .saturating_add(mask_bytes)
                    .saturating_add(out_bytes),
            )?;
            let sliced = if *offset == 0 && *len == array.len() {
                array.clone()
            } else {
                array
                    .slice(*offset..*offset + *len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let Ok(applied) = sliced.apply(&byte_length(root())) else {
                return Ok(None);
            };
            let Ok(prim) = applied.execute::<PrimitiveArray>(ctx) else {
                return Ok(None);
            };
            let validity = prim
                .validity()
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let mask = validity
                .clone()
                .execute_mask(*len, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let Some(out_prim) = scale_length_primitive(&prim, mul, validity, output_dt) else {
                return Ok(None);
            };
            drop(prim);
            let retained_mask_bytes = if mask.all_true() { 0 } else { mask_bytes };
            let retained_bytes = out_bytes.saturating_add(retained_mask_bytes);
            let release = reservation.size().saturating_sub(retained_bytes);
            if release > 0 {
                reservation.shrink(release);
            }
            Ok(Some((
                VortexColumn::Primitive {
                    array: out_prim,
                    validity: mask,
                    offset: 0,
                    len: *len,
                },
                reservation,
            )))
        }
        VortexColumn::ArrowFallback { array, offset, len } => {
            let supported = match kernel {
                NativeKernel::ByteLength | NativeKernel::BitLength => {
                    array.as_any().is::<StringViewArray>()
                        || array.as_any().is::<BinaryViewArray>()
                        || array.as_any().is::<StringArray>()
                        || array.as_any().is::<BinaryArray>()
                        || array.as_any().is::<LargeStringArray>()
                        || array.as_any().is::<LargeBinaryArray>()
                }
                NativeKernel::CharLength => {
                    array.as_any().is::<StringViewArray>()
                        || array.as_any().is::<StringArray>()
                        || array.as_any().is::<LargeStringArray>()
                }
                NativeKernel::TimestampSecondsPart(_)
                | NativeKernel::PrefixDelimExtract(_)
                | NativeKernel::IsNonEmpty
                | NativeKernel::IsEmpty => false,
            };
            if !supported {
                return Ok(None);
            }
            let has_nulls = array
                .nulls()
                .is_some_and(|n| n.slice(*offset, *len).null_count() > 0);
            let mask_bytes = if has_nulls { len.div_ceil(8) } else { 0 };
            let out_bytes = len.saturating_mul(out_elem_bytes);
            reservation.try_grow(mask_bytes.saturating_add(out_bytes))?;
            let (mask, validity) = arrow_nulls_to_vortex(array.as_ref(), *offset, *len);
            let out_prim = match kernel {
                NativeKernel::ByteLength | NativeKernel::BitLength => {
                    let mul: u64 = if matches!(kernel, NativeKernel::BitLength) {
                        8
                    } else {
                        1
                    };
                    if let Some(sv) = array.as_any().downcast_ref::<StringViewArray>() {
                        build_length_prim_from_iter(
                            *len,
                            sv.views()[*offset..*offset + *len]
                                .iter()
                                .map(|&v| u64::from(ByteView::from(v).length).checked_mul(mul)),
                            validity,
                            output_dt,
                        )
                    } else if let Some(bv) = array.as_any().downcast_ref::<BinaryViewArray>() {
                        build_length_prim_from_iter(
                            *len,
                            bv.views()[*offset..*offset + *len]
                                .iter()
                                .map(|&v| u64::from(ByteView::from(v).length).checked_mul(mul)),
                            validity,
                            output_dt,
                        )
                    } else if let Some(sa) = array.as_any().downcast_ref::<StringArray>() {
                        build_length_prim_from_iter(
                            *len,
                            sa.offsets()[*offset..=*offset + *len].windows(2).map(|w| {
                                u64::try_from(w[1] - w[0])
                                    .ok()
                                    .and_then(|n| n.checked_mul(mul))
                            }),
                            validity,
                            output_dt,
                        )
                    } else if let Some(ba) = array.as_any().downcast_ref::<BinaryArray>() {
                        build_length_prim_from_iter(
                            *len,
                            ba.offsets()[*offset..=*offset + *len].windows(2).map(|w| {
                                u64::try_from(w[1] - w[0])
                                    .ok()
                                    .and_then(|n| n.checked_mul(mul))
                            }),
                            validity,
                            output_dt,
                        )
                    } else if let Some(lsa) = array.as_any().downcast_ref::<LargeStringArray>() {
                        build_length_prim_from_iter(
                            *len,
                            lsa.offsets()[*offset..=*offset + *len].windows(2).map(|w| {
                                u64::try_from(w[1] - w[0])
                                    .ok()
                                    .and_then(|n| n.checked_mul(mul))
                            }),
                            validity,
                            output_dt,
                        )
                    } else if let Some(lba) = array.as_any().downcast_ref::<LargeBinaryArray>() {
                        build_length_prim_from_iter(
                            *len,
                            lba.offsets()[*offset..=*offset + *len].windows(2).map(|w| {
                                u64::try_from(w[1] - w[0])
                                    .ok()
                                    .and_then(|n| n.checked_mul(mul))
                            }),
                            validity,
                            output_dt,
                        )
                    } else {
                        None
                    }
                }
                NativeKernel::CharLength => {
                    let all_valid = mask.all_true();
                    if let Some(sv) = array.as_any().downcast_ref::<StringViewArray>() {
                        build_length_prim_from_iter(
                            *len,
                            (*offset..*offset + *len).map(|i| {
                                if !all_valid && sv.is_null(i) {
                                    Some(0u64)
                                } else {
                                    Some(utf8_char_len(sv.value(i).as_bytes()) as u64)
                                }
                            }),
                            validity,
                            output_dt,
                        )
                    } else if let Some(sa) = array.as_any().downcast_ref::<StringArray>() {
                        build_length_prim_from_iter(
                            *len,
                            (*offset..*offset + *len).map(|i| {
                                if !all_valid && sa.is_null(i) {
                                    Some(0u64)
                                } else {
                                    Some(utf8_char_len(sa.value(i).as_bytes()) as u64)
                                }
                            }),
                            validity,
                            output_dt,
                        )
                    } else if let Some(lsa) = array.as_any().downcast_ref::<LargeStringArray>() {
                        build_length_prim_from_iter(
                            *len,
                            (*offset..*offset + *len).map(|i| {
                                if !all_valid && lsa.is_null(i) {
                                    Some(0u64)
                                } else {
                                    Some(utf8_char_len(lsa.value(i).as_bytes()) as u64)
                                }
                            }),
                            validity,
                            output_dt,
                        )
                    } else {
                        None
                    }
                }
                NativeKernel::TimestampSecondsPart(_)
                | NativeKernel::PrefixDelimExtract(_)
                | NativeKernel::IsNonEmpty
                | NativeKernel::IsEmpty => None,
            };
            Ok(out_prim.map(|prim| {
                (
                    VortexColumn::Primitive {
                        array: prim,
                        validity: mask,
                        offset: 0,
                        len: *len,
                    },
                    reservation,
                )
            }))
        }
        _ => Ok(None),
    }
}

/// Evaluates `octet_length` / `byte_length` / `bit_length` directly on `values`
/// via zero-copy `FlatDict` offset subtraction, `VarBinView` view-length reads,
/// or Vortex's native [`byte_length`] kernel without decompressing `OnPair`
/// strings, reserving output capacity on `reservation` before allocating.
pub fn try_eval_native_byte_length(
    values: &VortexArrayRef,
    kernel: NativeKernel,
    output_dt: &DataType,
    reservation: &mut MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<VortexArrayRef>> {
    let mul: u64 = match kernel {
        NativeKernel::ByteLength => 1,
        NativeKernel::BitLength => 8,
        NativeKernel::CharLength
        | NativeKernel::TimestampSecondsPart(_)
        | NativeKernel::PrefixDelimExtract(_)
        | NativeKernel::IsNonEmpty
        | NativeKernel::IsEmpty => {
            return Ok(None);
        }
    };
    let Some(out_elem_bytes) = length_output_elem_bytes(output_dt) else {
        return Ok(None);
    };
    if let Some(fc_lens) = crate::oracle::vortex_scan::extract_front_coded_lengths(values) {
        let lens = fc_lens.byte_lengths();
        let n = lens.len();
        let out_bytes = n.saturating_mul(out_elem_bytes);
        reservation.try_grow(out_bytes)?;
        let validity = values
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let out = build_length_prim_from_iter(
            n,
            lens.iter()
                .map(|&byte_len| u64::from(byte_len).checked_mul(mul)),
            validity,
            output_dt,
        )
        .map(vortex::array::IntoArray::into_array);
        if out.is_none() {
            reservation.shrink(out_bytes.min(reservation.size()));
        }
        return Ok(out);
    }
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict_any(values) {
        let flat = retained.flat();
        let n = flat.len();
        let out_bytes = n.saturating_mul(out_elem_bytes);
        reservation.try_grow(out_bytes)?;
        let validity = values
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let out = build_length_prim_from_iter(
            n,
            flat.offsets.windows(2).map(|w| {
                let byte_len = w[1].checked_sub(w[0])?;
                u64::from(byte_len).checked_mul(mul)
            }),
            validity,
            output_dt,
        )
        .map(vortex::array::IntoArray::into_array);
        if out.is_none() {
            reservation.shrink(out_bytes.min(reservation.size()));
        }
        return Ok(out);
    }
    if let Some(vbv) = values.as_opt::<VarBinView>() {
        let n = vbv.len();
        let out_bytes = n.saturating_mul(out_elem_bytes);
        reservation.try_grow(out_bytes)?;
        let validity = vbv
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let out = build_length_prim_from_iter(
            n,
            vbv.views()
                .iter()
                .map(|view| u64::from(view.len()).checked_mul(mul)),
            validity,
            output_dt,
        )
        .map(vortex::array::IntoArray::into_array);
        if out.is_none() {
            reservation.shrink(out_bytes.min(reservation.size()));
        }
        return Ok(out);
    }
    let len = values.len();
    let prim_bytes = len.saturating_mul(size_of::<u64>());
    let out_bytes = len.saturating_mul(out_elem_bytes);
    reservation.try_grow(prim_bytes.saturating_add(out_bytes))?;
    let Ok(applied) = values.clone().apply(&byte_length(root())) else {
        reservation.shrink(prim_bytes.saturating_add(out_bytes).min(reservation.size()));
        return Ok(None);
    };
    let Ok(prim) = applied.execute::<PrimitiveArray>(ctx) else {
        reservation.shrink(prim_bytes.saturating_add(out_bytes).min(reservation.size()));
        return Ok(None);
    };
    let validity = prim
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let out = scale_length_primitive(&prim, mul, validity, output_dt)
        .map(vortex::array::IntoArray::into_array);
    drop(prim);
    let release = if out.is_some() {
        prim_bytes
    } else {
        prim_bytes.saturating_add(out_bytes)
    };
    reservation.shrink(release.min(reservation.size()));
    Ok(out)
}

/// Returns `true` when `expr` is an empty string or binary literal (`""` / `b""`).
fn is_empty_string_lit(expr: &Arc<dyn PhysicalExpr>) -> bool {
    (expr.as_ref() as &dyn Any)
        .downcast_ref::<Literal>()
        .is_some_and(|lit| match lit.value() {
            ScalarValue::Utf8(Some(s))
            | ScalarValue::LargeUtf8(Some(s))
            | ScalarValue::Utf8View(Some(s)) => s.is_empty(),
            ScalarValue::Binary(Some(b))
            | ScalarValue::LargeBinary(Some(b))
            | ScalarValue::BinaryView(Some(b)) => b.is_empty(),
            _ => false,
        })
}

/// Returns whether `expr` references column `(col_idx, col_name)` at any node.
fn expr_references_col(expr: &Arc<dyn PhysicalExpr>, col_idx: usize, col_name: &str) -> bool {
    if let Some(col) = (expr.as_ref() as &dyn Any).downcast_ref::<Column>() {
        return col.index() == col_idx || col.name() == col_name;
    }
    expr.children()
        .iter()
        .any(|child| expr_references_col(child, col_idx, col_name))
}

/// Returns `true` when `expr` is a direct reference to column `(col_idx, col_name)`
/// (optionally wrapped in a transparent UTF-8/binary `CAST`).
fn is_target_col_expr(expr: &Arc<dyn PhysicalExpr>, col_idx: usize, col_name: &str) -> bool {
    if let Some(col) = (expr.as_ref() as &dyn Any).downcast_ref::<Column>() {
        return col.index() == col_idx || col.name() == col_name;
    }
    if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>()
        && matches!(
            cast.cast_type(),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Binary
        )
    {
        return is_target_col_expr(cast.expr(), col_idx, col_name);
    }
    false
}

/// Returns `true` when every reference to `(col_idx, col_name)` inside `expr`
/// is strictly an emptiness (`= ''` / `<> ''`) or nullability (`IS [NOT] NULL`)
/// predicate, so the column's dictionary does not need full string expansion.
fn expr_uses_col_only_for_emptiness_or_nullability(
    expr: &Arc<dyn PhysicalExpr>,
    col_idx: usize,
    col_name: &str,
) -> bool {
    if !expr_references_col(expr, col_idx, col_name) {
        return true;
    }
    if let Some(not) = (expr.as_ref() as &dyn Any).downcast_ref::<NotExpr>() {
        return expr_uses_col_only_for_emptiness_or_nullability(not.arg(), col_idx, col_name);
    }
    if let Some(is_null) = (expr.as_ref() as &dyn Any).downcast_ref::<IsNullExpr>() {
        return is_target_col_expr(is_null.arg(), col_idx, col_name);
    }
    if let Some(is_not_null) = (expr.as_ref() as &dyn Any).downcast_ref::<IsNotNullExpr>() {
        return is_target_col_expr(is_not_null.arg(), col_idx, col_name);
    }
    if let Some(bin) = (expr.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>() {
        match bin.op() {
            Operator::And | Operator::Or => {
                return expr_uses_col_only_for_emptiness_or_nullability(
                    bin.left(),
                    col_idx,
                    col_name,
                ) && expr_uses_col_only_for_emptiness_or_nullability(
                    bin.right(),
                    col_idx,
                    col_name,
                );
            }
            Operator::Eq | Operator::NotEq => {
                let left_col = is_target_col_expr(bin.left(), col_idx, col_name);
                let right_col = is_target_col_expr(bin.right(), col_idx, col_name);
                if left_col && is_empty_string_lit(bin.right()) {
                    return true;
                }
                if right_col && is_empty_string_lit(bin.left()) {
                    return true;
                }
                return false;
            }
            _ => return false,
        }
    }
    false
}

/// Classifies a pushed-down `VortexSource` projection expression `expr` when
/// it is a single-column `octet_length` or `character_length` / `length` call
/// (optionally wrapped in lossless numeric casts), returning
/// `Some((table_col_idx, demand))`.
fn classify_pushed_length_projection(
    expr: &Arc<dyn PhysicalExpr>,
    file_schema: &SchemaRef,
) -> Option<(usize, crate::oracle::vortex_scan::FrontCodedLengthDemand)> {
    use crate::oracle::vortex_scan::FrontCodedLengthDemand;

    let peeled = peel_lossless_length_output_casts(expr, file_schema);
    let sfn = (peeled.as_ref() as &dyn Any).downcast_ref::<ScalarFunctionExpr>()?;
    if sfn.args().len() != 1 {
        return None;
    }
    let arg = peel_lossless_str_or_bin_casts(&sfn.args()[0], file_schema);
    let col = (arg.as_ref() as &dyn Any).downcast_ref::<Column>()?;
    let table_col_idx = col.index();
    let input_dt = file_schema.fields().get(table_col_idx)?.data_type();
    let udf_any = sfn.fun().inner().as_ref() as &dyn Any;
    if udf_any.is::<datafusion::functions::string::octet_length::OctetLengthFunc>()
        && is_str_or_bin_type(input_dt)
    {
        return Some((
            table_col_idx,
            FrontCodedLengthDemand::ByteLengthsAndEmptiness,
        ));
    }
    if udf_any.is::<datafusion::functions::unicode::character_length::CharacterLengthFunc>()
        && matches!(
            input_dt,
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        )
    {
        return Some((
            table_col_idx,
            FrontCodedLengthDemand::CharLengthsAndEmptiness,
        ));
    }
    None
}

/// Returns the stable column IDs (`PARQUET:field_id`, or fallback schema column
/// index) on `agg` paired with their [`FrontCodedLengthDemand`] whose
/// string/binary columns are consumed strictly for byte length, bit length,
/// UTF-8 character length, emptiness (`= ''` / `<> ''`), or nullability checks
/// (`COUNT(col)`, `IS [NOT] NULL`), so front-coded dictionaries can skip full
/// `FlatDict` string expansion.
#[must_use]
pub(crate) fn length_and_emptiness_only_col_ids(
    agg: &super::super::VortexAggregateExec,
) -> Vec<(u32, crate::oracle::vortex_scan::FrontCodedLengthDemand)> {
    use crate::oracle::vortex_scan::FrontCodedLengthDemand;

    use super::super::agg_state::AggKind;
    use super::super::key_layout::KeyLayout;

    let spec = &agg.spec;
    let file_schema = spec.file_scan_config.file_schema();
    let num_needed = spec.needed_scan_cols.len();
    let mut raw_col_needs_full_strings = vec![false; num_needed];
    let mut raw_col_has_length_consumer = vec![false; num_needed];
    let mut raw_col_needs_byte_len = vec![false; num_needed];
    let mut raw_col_needs_char_len = vec![false; num_needed];

    // 1. Any raw scan column used directly as a GROUP BY key requires full strings.
    let mut mark_key_col = |proj_col: usize| {
        if proj_col < num_needed {
            raw_col_needs_full_strings[proj_col] = true;
        }
    };
    match &spec.layout {
        KeyLayout::Empty => {}
        KeyLayout::FixedU32(s) | KeyLayout::FixedU64(s) | KeyLayout::FixedU128(s) => {
            for col in &s.cols {
                mark_key_col(col.proj_col);
            }
        }
        KeyLayout::GermanStr(s) => mark_key_col(s.proj_col),
        KeyLayout::FixedPlusStr(s) => {
            for col in &s.fixed_schema.cols {
                mark_key_col(col.proj_col);
            }
            mark_key_col(s.str_col.proj_col);
        }
        KeyLayout::RowBytes(s) => {
            for &proj_col in &s.proj_cols {
                mark_key_col(proj_col);
            }
        }
    }

    // 2. Any raw scan column used directly as a non-Count aggregate input requires full strings.
    for agg_kind in &spec.aggs {
        match agg_kind {
            AggKind::CountStar => {}
            AggKind::Count { proj_col, .. } => {
                if *proj_col < num_needed {
                    raw_col_has_length_consumer[*proj_col] = true;
                }
            }
            AggKind::Sum { proj_col, .. }
            | AggKind::Avg { proj_col, .. }
            | AggKind::Min { proj_col, .. }
            | AggKind::Max { proj_col, .. }
            | AggKind::MinBytes { proj_col, .. }
            | AggKind::MaxBytes { proj_col, .. } => {
                if *proj_col < num_needed {
                    raw_col_needs_full_strings[*proj_col] = true;
                }
            }
        }
    }

    // 3. Computed columns: only length/emptiness single-column kernels allow skipping expansion.
    for cc in &spec.computed_cols {
        let single_col = cc.input_proj_cols.len() == 1;
        for &proj_col in &cc.input_proj_cols {
            if proj_col < num_needed {
                match cc.native_kernel {
                    Some(NativeKernel::ByteLength | NativeKernel::BitLength) if single_col => {
                        raw_col_has_length_consumer[proj_col] = true;
                        raw_col_needs_byte_len[proj_col] = true;
                    }
                    Some(NativeKernel::CharLength) if single_col => {
                        raw_col_has_length_consumer[proj_col] = true;
                        raw_col_needs_char_len[proj_col] = true;
                    }
                    Some(NativeKernel::IsEmpty | NativeKernel::IsNonEmpty) if single_col => {
                        raw_col_has_length_consumer[proj_col] = true;
                    }
                    _ => {
                        raw_col_needs_full_strings[proj_col] = true;
                    }
                }
            }
        }
    }

    let proj = spec.file_scan_config.file_source().projection();
    let num_file_cols = file_schema.fields().len();
    let mut file_col_needs_full = vec![false; num_file_cols];
    let mut file_col_has_consumer = vec![false; num_file_cols];
    let mut file_col_needs_byte_len = vec![false; num_file_cols];
    let mut file_col_needs_char_len = vec![false; num_file_cols];

    // Inspect pushed-down `VortexSource` projection expressions:
    // - Pushed `octet_length(col)` -> `needs_byte_len`
    // - Pushed `length(col)` / `char_length(col)` -> `needs_char_len`
    // - Any other pushed expression -> full strings.
    if let Some(proj_exprs) = proj {
        for pexpr in proj_exprs.as_ref() {
            if (pexpr.expr.as_ref() as &dyn Any)
                .downcast_ref::<Column>()
                .is_some()
            {
                continue;
            }
            if let Some((table_col_idx, demand)) =
                classify_pushed_length_projection(&pexpr.expr, file_schema)
                && table_col_idx < num_file_cols
            {
                file_col_has_consumer[table_col_idx] = true;
                match demand {
                    FrontCodedLengthDemand::ByteLengthsAndEmptiness => {
                        file_col_needs_byte_len[table_col_idx] = true;
                    }
                    FrontCodedLengthDemand::CharLengthsAndEmptiness => {
                        file_col_needs_char_len[table_col_idx] = true;
                    }
                }
                continue;
            }
            for (table_col_idx, field) in file_schema.fields().iter().enumerate() {
                if expr_references_col(&pexpr.expr, table_col_idx, field.name()) {
                    file_col_needs_full[table_col_idx] = true;
                }
            }
        }
    }

    for (scan_pos, &scan_col_idx) in spec.needed_scan_cols.iter().enumerate() {
        let table_col_idx = match proj {
            None => Some(scan_col_idx),
            Some(proj_exprs) => proj_exprs
                .as_ref()
                .get(scan_col_idx)
                .and_then(|pe| (pe.expr.as_ref() as &dyn Any).downcast_ref::<Column>())
                .map(Column::index),
        };
        if let Some(idx) = table_col_idx
            && idx < num_file_cols
        {
            if raw_col_needs_full_strings[scan_pos] {
                file_col_needs_full[idx] = true;
            }
            if raw_col_has_length_consumer[scan_pos] {
                file_col_has_consumer[idx] = true;
            }
            if raw_col_needs_byte_len[scan_pos] {
                file_col_needs_byte_len[idx] = true;
            }
            if raw_col_needs_char_len[scan_pos] {
                file_col_needs_char_len[idx] = true;
            }
        }
    }

    let predicate = spec.vortex_source.predicate();
    let mut out = Vec::new();
    for (table_col_idx, field) in file_schema.fields().iter().enumerate() {
        if !matches!(
            field.data_type(),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View | DataType::Binary
        ) {
            continue;
        }
        if file_col_needs_full[table_col_idx]
            || (file_col_needs_byte_len[table_col_idx] && file_col_needs_char_len[table_col_idx])
        {
            continue;
        }
        let referenced_in_pred =
            predicate.is_some_and(|pred| expr_references_col(pred, table_col_idx, field.name()));
        if referenced_in_pred
            && predicate.is_some_and(|pred| {
                !expr_uses_col_only_for_emptiness_or_nullability(pred, table_col_idx, field.name())
            })
        {
            continue;
        }
        let has_consumer = referenced_in_pred || file_col_has_consumer[table_col_idx];
        if !has_consumer {
            continue;
        }
        let demand = if file_col_needs_char_len[table_col_idx] {
            FrontCodedLengthDemand::CharLengthsAndEmptiness
        } else {
            FrontCodedLengthDemand::ByteLengthsAndEmptiness
        };
        let col_id = field
            .metadata()
            .get(crate::tables::fields::PARQUET_FIELD_ID)
            .and_then(|raw| raw.parse::<u32>().ok())
            .unwrap_or_else(|| u32::try_from(table_col_idx).unwrap_or(u32::MAX));
        out.push((col_id, demand));
    }
    out
}

/// Converts `lengths` into an `Arc<[u32]>` while pre-admitting the transient
/// copy buffer (`lengths.len() * size_of::<u32>()`) against `reservation` and
/// releasing it once the source vector drops.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving the transient
/// copy peak exceeds the memory pool.
fn into_arc_u32_slice(
    lengths: Vec<u32>,
    reservation: &mut MemoryReservation,
) -> DataFusionResult<Arc<[u32]>> {
    let copy_bytes = lengths.len().saturating_mul(size_of::<u32>());
    reservation.try_grow(copy_bytes)?;
    let arc: Arc<[u32]> = Arc::from(lengths.into_boxed_slice());
    reservation.shrink(copy_bytes.min(reservation.size()));
    Ok(arc)
}

/// Computes per-dictionary-entry native byte lengths (`u32`) and optional
/// validity mask for `values` without decompressing `OnPair` string payloads,
/// charging the retained buffer against `pool`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving memory exceeds
/// `pool`, or [`DataFusionError::External`] if Vortex validity/length execution
/// fails.
pub(super) fn compute_native_dict_byte_lengths(
    values: &VortexArrayRef,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedDictByteLengths>> {
    let mut reservation =
        MemoryConsumer::new("VortexAggregateExec[shared_byte_lengths]").register(pool);
    if let Some(fc_lens) = crate::oracle::vortex_scan::extract_front_coded_lengths(values) {
        return Ok(Some(CachedDictByteLengths {
            lengths: Arc::clone(fc_lens.byte_lengths()),
            validity: fc_lens.validity().cloned(),
            reservation,
        }));
    }
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict_any(values) {
        let flat = retained.flat();
        let n = flat.len();
        let len_bytes = n.saturating_mul(size_of::<u32>());
        let mask_bytes = n.div_ceil(8);
        reservation.try_grow(len_bytes.saturating_add(mask_bytes))?;
        let validity = values
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let mask = validity
            .execute_mask(n, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let opt_mask = if mask.all_true() {
            reservation.shrink(mask_bytes.min(reservation.size()));
            None
        } else {
            Some(mask)
        };
        let mut lengths = Vec::with_capacity(n);
        for w in flat.offsets.windows(2) {
            let Some(byte_len) = w[1].checked_sub(w[0]) else {
                return Ok(None);
            };
            lengths.push(byte_len);
        }
        let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
        return Ok(Some(CachedDictByteLengths {
            lengths: arc_lengths,
            validity: opt_mask,
            reservation,
        }));
    }
    if let Some(vbv) = values.as_opt::<VarBinView>() {
        let n = vbv.len();
        let len_bytes = n.saturating_mul(size_of::<u32>());
        let mask_bytes = n.div_ceil(8);
        reservation.try_grow(len_bytes.saturating_add(mask_bytes))?;
        let validity = vbv
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let mask = validity
            .execute_mask(n, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let opt_mask = if mask.all_true() {
            reservation.shrink(mask_bytes.min(reservation.size()));
            None
        } else {
            Some(mask)
        };
        let mut lengths = Vec::with_capacity(n);
        for view in vbv.views() {
            lengths.push(view.len());
        }
        let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
        return Ok(Some(CachedDictByteLengths {
            lengths: arc_lengths,
            validity: opt_mask,
            reservation,
        }));
    }
    let n = values.len();
    let prim_bytes = n.saturating_mul(size_of::<u64>());
    let len_bytes = n.saturating_mul(size_of::<u32>());
    let mask_bytes = n.div_ceil(8);
    reservation.try_grow(
        prim_bytes
            .saturating_add(len_bytes)
            .saturating_add(mask_bytes),
    )?;
    let Ok(applied) = values.clone().apply(&byte_length(root())) else {
        return Ok(None);
    };
    let Ok(prim) = applied.execute::<PrimitiveArray>(ctx) else {
        return Ok(None);
    };
    let validity = prim
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let mask = validity
        .execute_mask(n, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let mut lengths = Vec::with_capacity(n);
    let ok = match prim.ptype() {
        PType::U8 => {
            lengths.extend(prim.as_slice::<u8>().iter().map(|&v| u32::from(v)));
            true
        }
        PType::U16 => {
            lengths.extend(prim.as_slice::<u16>().iter().map(|&v| u32::from(v)));
            true
        }
        PType::U32 => {
            lengths.extend_from_slice(prim.as_slice::<u32>());
            true
        }
        PType::U64 => prim.as_slice::<u64>().iter().all(|&v| {
            let Ok(v32) = u32::try_from(v) else {
                return false;
            };
            lengths.push(v32);
            true
        }),
        PType::I32 => prim.as_slice::<i32>().iter().all(|&v| {
            let Ok(v32) = u32::try_from(v) else {
                return false;
            };
            lengths.push(v32);
            true
        }),
        PType::I64 => prim.as_slice::<i64>().iter().all(|&v| {
            let Ok(v32) = u32::try_from(v) else {
                return false;
            };
            lengths.push(v32);
            true
        }),
        _ => false,
    };
    drop(prim);
    if !ok {
        return Ok(None);
    }
    let retained_mask = if mask.all_true() { 0 } else { mask_bytes };
    let opt_mask = (!mask.all_true()).then_some(mask);
    let retained = len_bytes.saturating_add(retained_mask);
    let release = reservation.size().saturating_sub(retained);
    if release > 0 {
        reservation.shrink(release);
    }
    let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
    Ok(Some(CachedDictByteLengths {
        lengths: arc_lengths,
        validity: opt_mask,
        reservation,
    }))
}

/// Computes shared native per-entry UTF-8 character lengths (`u32`) for
/// dictionary `values` (`FlatDict` with ASCII fast path, compressed `OnPair`
/// token lengths, or `VarBinView`) with zero per-row string materialization,
/// charging all retained memory against `pool`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving memory exceeds
/// `pool`, or [`DataFusionError::External`] if Vortex validity or unpacking
/// fails.
pub(super) fn compute_native_dict_char_lengths(
    values: &VortexArrayRef,
    shared_eval: &SharedDictEvalRegistry,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedDictByteLengths>> {
    let mut reservation =
        MemoryConsumer::new("VortexAggregateExec[shared_char_lengths]").register(pool);
    if let Some(fc_lens) = crate::oracle::vortex_scan::extract_front_coded_lengths(values) {
        return Ok(Some(CachedDictByteLengths {
            lengths: Arc::clone(fc_lens.char_lengths()),
            validity: fc_lens.validity().cloned(),
            reservation,
        }));
    }
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict_any(values) {
        let flat = retained.flat();
        let n = flat.len();
        let len_bytes = n.saturating_mul(size_of::<u32>());
        let mask_bytes = n.div_ceil(8);
        reservation.try_grow(len_bytes.saturating_add(mask_bytes))?;
        let validity = values
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let mask = validity
            .execute_mask(n, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let all_valid = mask.all_true();
        let mut lengths = Vec::with_capacity(n);
        if flat.bytes.is_ascii() {
            for (row, w) in flat.offsets.windows(2).enumerate() {
                if !all_valid && !mask.value(row) {
                    lengths.push(0);
                    continue;
                }
                let Some(byte_len) = w[1].checked_sub(w[0]) else {
                    return Ok(None);
                };
                lengths.push(byte_len);
            }
        } else {
            for (row, w) in flat.offsets.windows(2).enumerate() {
                if !all_valid && !mask.value(row) {
                    lengths.push(0);
                    continue;
                }
                let (Ok(start), Ok(end)) = (usize::try_from(w[0]), usize::try_from(w[1])) else {
                    return Ok(None);
                };
                let Some(bytes) = flat.bytes.get(start..end) else {
                    return Ok(None);
                };
                let Ok(clen) = u32::try_from(utf8_char_len(bytes)) else {
                    return Ok(None);
                };
                lengths.push(clen);
            }
        }
        let opt_mask = if all_valid {
            reservation.shrink(mask_bytes.min(reservation.size()));
            None
        } else {
            Some(mask)
        };
        let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
        return Ok(Some(CachedDictByteLengths {
            lengths: arc_lengths,
            validity: opt_mask,
            reservation,
        }));
    }
    if let Some(view) =
        super::optional_cache(shared_eval.get_or_build_onpair_view(values, ctx))?.flatten()
    {
        let num_tokens = view.num_tokens();
        let n = view.len();
        let tok_bytes = num_tokens.saturating_mul(size_of::<u32>());
        let len_bytes = n.saturating_mul(size_of::<u32>());
        let all_valid = view.all_valid();
        let mask_bytes = if all_valid { 0 } else { n.div_ceil(8) };
        reservation.try_grow(
            tok_bytes
                .saturating_add(len_bytes)
                .saturating_add(mask_bytes),
        )?;
        let mut token_char_lens = Vec::with_capacity(num_tokens);
        for tid in 0..num_tokens {
            let code = u16::try_from(tid).expect("OnPair token ID fits in u16");
            let tok = view.dict_token(code);
            let clen = if tok.is_ascii() {
                tok.len()
            } else {
                tok.iter().filter(|&&b| (b & 0xC0) != 0x80).count()
            };
            let Ok(clen_u32) = u32::try_from(clen) else {
                return Ok(None);
            };
            token_char_lens.push(clen_u32);
        }
        let mut lengths = Vec::with_capacity(n);
        for row in 0..n {
            if !all_valid && !view.is_valid(row) {
                lengths.push(0);
                continue;
            }
            let mut total = 0u32;
            for &code in view.row_codes(row) {
                total = total.saturating_add(token_char_lens[usize::from(code)]);
            }
            lengths.push(total);
        }
        drop(token_char_lens);
        reservation.shrink(tok_bytes.min(reservation.size()));
        let opt_mask = (!all_valid).then(|| view.validity().clone());
        let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
        return Ok(Some(CachedDictByteLengths {
            lengths: arc_lengths,
            validity: opt_mask,
            reservation,
        }));
    }
    if matches!(values.dtype(), DType::Utf8(_)) {
        let n = values.len();
        let len_bytes = n.saturating_mul(size_of::<u32>());
        let mask_bytes = n.div_ceil(8);
        reservation.try_grow(len_bytes.saturating_add(mask_bytes))?;
        let vbv = if let Some(existing) = values.as_opt::<VarBinView>() {
            existing.into_owned()
        } else {
            values
                .clone()
                .execute::<VarBinViewArray>(ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        };
        let validity = vbv
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let mask = validity
            .execute_mask(n, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let all_valid = mask.all_true();
        let mut lengths = Vec::with_capacity(n);
        for row in 0..n {
            if !all_valid && !mask.value(row) {
                lengths.push(0);
                continue;
            }
            let Ok(clen) = u32::try_from(utf8_char_len(varbinview_bytes_at(&vbv, row))) else {
                return Ok(None);
            };
            lengths.push(clen);
        }
        let opt_mask = if all_valid {
            reservation.shrink(mask_bytes.min(reservation.size()));
            None
        } else {
            Some(mask)
        };
        let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
        return Ok(Some(CachedDictByteLengths {
            lengths: arc_lengths,
            validity: opt_mask,
            reservation,
        }));
    }
    Ok(None)
}

/// Materializes a typed `ByteLength`/`BitLength`/`CharLength` primitive array
/// from shared [`CachedDictByteLengths`], charging the output array against
/// `reservation`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving output bytes
/// exceeds the memory pool.
pub(super) fn build_scaled_length_from_cached(
    cached: &CachedDictByteLengths,
    kernel: NativeKernel,
    output_dt: &DataType,
    reservation: &mut MemoryReservation,
) -> DataFusionResult<Option<VortexArrayRef>> {
    let mul: u64 = match kernel {
        NativeKernel::ByteLength | NativeKernel::CharLength => 1,
        NativeKernel::BitLength => 8,
        _ => return Ok(None),
    };
    let Some(out_elem_bytes) = length_output_elem_bytes(output_dt) else {
        return Ok(None);
    };
    let n = cached.lengths.len();
    let out_bytes = n.saturating_mul(out_elem_bytes);
    reservation.try_grow(out_bytes)?;
    let validity = match &cached.validity {
        None => vortex::array::validity::Validity::NonNullable,
        Some(mask) => {
            vortex::array::validity::Validity::from_mask(mask.clone(), Nullability::Nullable)
        }
    };
    let out = build_length_prim_from_iter(
        n,
        cached
            .lengths
            .iter()
            .map(|&v| u64::from(v).checked_mul(mul)),
        validity,
        output_dt,
    )
    .map(vortex::array::IntoArray::into_array);
    if out.is_none() {
        reservation.shrink(out_bytes.min(reservation.size()));
    }
    Ok(out)
}

/// Evaluates `col <> ''` ([`NativeKernel::IsNonEmpty`]) or `col = ''`
/// ([`NativeKernel::IsEmpty`]) over a [`VortexColumn::Dict`] using shared
/// native byte lengths from [`SharedDictEvalRegistry::get_or_compute_byte_lengths`],
/// avoiding `OnPair` string decompression and preserving SQL `NULL` semantics.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving output bytes
/// fails, or a [`DataFusionError`] if code unpacking or byte-length evaluation fails.
pub(super) fn try_eval_native_emptiness_dict(
    dict: (&DictCodes, &Mask, &VortexArrayRef, usize, usize),
    kernel: NativeKernel,
    shared_eval: &SharedDictEvalRegistry,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<(VortexColumn, MemoryReservation)>> {
    let (codes, codes_validity, values, offset, len) = dict;
    let want_non_empty = matches!(kernel, NativeKernel::IsNonEmpty);
    let codes_all_valid = codes_validity.all_true();
    // Fast path for all-valid demand-specific front-coded lengths (checked
    // first so length/emptiness-only queries never expand FlatDict) or
    // all-valid RetainedFlatDict using precomputed `empty_code`:
    // - No empty entry -> constant boolean (or direct validity bitmap when codes have nulls).
    // - Unique empty entry (`empty_count == 1` or sorted FlatDict) with
    //   `Some(empty_code)` -> single `code != empty_code` register compare per
    //   row with zero `CachedDictByteLengths` allocation or decoding.
    let fast_empty_info = if let Some(fc_lens) =
        crate::oracle::vortex_scan::extract_front_coded_lengths(values)
        && fc_lens.validity().is_none()
    {
        Some((fc_lens.empty_count() <= 1, fc_lens.empty_code()))
    } else if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict(values) {
        let flat = retained.flat();
        Some((flat.is_sorted, flat.empty_code))
    } else {
        None
    };
    if let Some((unique_empty, maybe_empty_code)) = fast_empty_info {
        if maybe_empty_code.is_none() {
            let reservation = MemoryConsumer::new("VortexAggregateExec[native_emptiness_col]")
                .register(&shared_eval.pool);
            if codes_all_valid {
                return Ok(Some((
                    VortexColumn::Constant {
                        scalar: vortex::scalar::Scalar::bool(
                            want_non_empty,
                            Nullability::NonNullable,
                        ),
                        len,
                    },
                    reservation,
                )));
            }
            let out_bytes = len.div_ceil(8).saturating_mul(2);
            reservation.try_grow(out_bytes)?;
            let mut builder = BooleanBuilder::with_capacity(len);
            for r in 0..len {
                if codes_validity.value(offset + r) {
                    builder.append_value(want_non_empty);
                } else {
                    builder.append_null();
                }
            }
            let arr: ArrayRef = Arc::new(builder.finish());
            return Ok(Some((
                VortexColumn::ArrowFallback {
                    array: arr,
                    offset: 0,
                    len,
                },
                reservation,
            )));
        }
        if unique_empty && let Some(empty_code) = maybe_empty_code {
            let empty_idx = empty_code as usize;
            let reservation = MemoryConsumer::new("VortexAggregateExec[native_emptiness_col]")
                .register(&shared_eval.pool);
            let out_bytes = len.div_ceil(8).saturating_mul(2);
            reservation.try_grow(out_bytes)?;
            let mut builder = BooleanBuilder::with_capacity(len);
            if codes_all_valid {
                super::super::vector::visit_dict_codes(codes, offset, len, ctx, |_, code| {
                    builder.append_value((code != empty_idx) == want_non_empty);
                })?;
            } else {
                super::super::vector::visit_dict_codes(codes, offset, len, ctx, |r, code| {
                    if codes_validity.value(offset + r) {
                        builder.append_value((code != empty_idx) == want_non_empty);
                    } else {
                        builder.append_null();
                    }
                })?;
            }
            let arr: ArrayRef = Arc::new(builder.finish());
            return Ok(Some((
                VortexColumn::ArrowFallback {
                    array: arr,
                    offset: 0,
                    len,
                },
                reservation,
            )));
        }
    }
    let Some(cached_lens) = shared_eval.get_or_compute_byte_lengths(values, ctx)? else {
        return Ok(None);
    };
    let reservation = MemoryConsumer::new("VortexAggregateExec[native_emptiness_col]")
        .register(&shared_eval.pool);
    // 1 bit per row for values + up to 1 bit per row for validity bitmap.
    let out_bytes = len.div_ceil(8).saturating_mul(2);
    if let Err(err) = reservation.try_grow(out_bytes) {
        if matches!(err, DataFusionError::ResourcesExhausted(_)) {
            drop(cached_lens);
            shared_eval.evict_optional_length_cache(values, super::LengthKind::Bytes);
            return Ok(None);
        }
        return Err(err);
    }

    let lengths = cached_lens.lengths.as_ref();
    let dict_val_mask = cached_lens.validity.as_ref();
    let mut builder = BooleanBuilder::with_capacity(len);
    if codes_all_valid && dict_val_mask.is_none() {
        super::super::vector::visit_dict_codes(codes, offset, len, ctx, |_, code| {
            builder.append_value((lengths[code] > 0) == want_non_empty);
        })?;
    } else {
        super::super::vector::visit_dict_codes(codes, offset, len, ctx, |r, code| {
            let valid = (codes_all_valid || codes_validity.value(offset + r))
                && dict_val_mask.is_none_or(|m| m.value(code));
            if valid {
                builder.append_value((lengths[code] > 0) == want_non_empty);
            } else {
                builder.append_null();
            }
        })?;
    }
    let arr: ArrayRef = Arc::new(builder.finish());
    Ok(Some((
        VortexColumn::ArrowFallback {
            array: arr,
            offset: 0,
            len,
        },
        reservation,
    )))
}

/// Evaluates `col <> ''` ([`NativeKernel::IsNonEmpty`]) or `col = ''`
/// ([`NativeKernel::IsEmpty`]) natively on non-dictionary [`VortexColumn`]
/// variants (`OnPair` and Arrow string/binary arrays) without decompressing
/// `OnPair` payloads.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving output bytes
/// fails, or a [`DataFusionError`] if Vortex execution fails.
pub(super) fn try_eval_native_emptiness_on_col(
    col: &VortexColumn,
    kernel: NativeKernel,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<(VortexColumn, MemoryReservation)>> {
    let want_non_empty = matches!(kernel, NativeKernel::IsNonEmpty);
    let reservation =
        MemoryConsumer::new("VortexAggregateExec[native_emptiness_col]").register(pool);
    match col {
        VortexColumn::OnPair { array, offset, len } => {
            let prim_bytes = len.saturating_mul(size_of::<u64>());
            let out_bytes = len.div_ceil(8).saturating_mul(2);
            reservation.try_grow(prim_bytes.saturating_add(out_bytes))?;
            let sliced = if *offset == 0 && *len == array.len() {
                array.clone()
            } else {
                array
                    .slice(*offset..*offset + *len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let Ok(applied) = sliced.apply(&byte_length(root())) else {
                return Ok(None);
            };
            let Ok(prim) = applied.execute::<PrimitiveArray>(ctx) else {
                return Ok(None);
            };
            let validity = prim
                .validity()
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let mask = validity
                .execute_mask(*len, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let all_valid = mask.all_true();
            let mut builder = BooleanBuilder::with_capacity(*len);
            macro_rules! push_prim_empty {
                ($slice:expr) => {{
                    for (r, &v) in $slice.iter().enumerate() {
                        if !all_valid && !mask.value(r) {
                            builder.append_null();
                        } else {
                            builder.append_value((v > 0) == want_non_empty);
                        }
                    }
                    true
                }};
            }
            let handled = match prim.ptype() {
                PType::U8 => push_prim_empty!(prim.as_slice::<u8>()),
                PType::U16 => push_prim_empty!(prim.as_slice::<u16>()),
                PType::U32 => push_prim_empty!(prim.as_slice::<u32>()),
                PType::U64 => push_prim_empty!(prim.as_slice::<u64>()),
                PType::I32 => push_prim_empty!(prim.as_slice::<i32>()),
                PType::I64 => push_prim_empty!(prim.as_slice::<i64>()),
                _ => false,
            };
            drop(prim);
            if !handled {
                return Ok(None);
            }
            let release = reservation.size().saturating_sub(out_bytes);
            if release > 0 {
                reservation.shrink(release);
            }
            let arr: ArrayRef = Arc::new(builder.finish());
            Ok(Some((
                VortexColumn::ArrowFallback {
                    array: arr,
                    offset: 0,
                    len: *len,
                },
                reservation,
            )))
        }
        VortexColumn::ArrowFallback { array, offset, len } => {
            let out_bytes = len.div_ceil(8).saturating_mul(2);
            let mut builder = BooleanBuilder::with_capacity(*len);
            let end = *offset + *len;
            let matched = if let Some(a) = array.as_any().downcast_ref::<StringViewArray>() {
                reservation.try_grow(out_bytes)?;
                for i in *offset..end {
                    if a.is_null(i) {
                        builder.append_null();
                    } else {
                        let byte_len = ByteView::from(a.views()[i]).length;
                        builder.append_value((byte_len > 0) == want_non_empty);
                    }
                }
                true
            } else if let Some(a) = array.as_any().downcast_ref::<BinaryViewArray>() {
                reservation.try_grow(out_bytes)?;
                for i in *offset..end {
                    if a.is_null(i) {
                        builder.append_null();
                    } else {
                        let byte_len = ByteView::from(a.views()[i]).length;
                        builder.append_value((byte_len > 0) == want_non_empty);
                    }
                }
                true
            } else if let Some(a) = array.as_any().downcast_ref::<StringArray>() {
                reservation.try_grow(out_bytes)?;
                let offsets = a.value_offsets();
                for i in *offset..end {
                    if a.is_null(i) {
                        builder.append_null();
                    } else {
                        let byte_len = offsets[i + 1] - offsets[i];
                        builder.append_value((byte_len > 0) == want_non_empty);
                    }
                }
                true
            } else if let Some(a) = array.as_any().downcast_ref::<LargeStringArray>() {
                reservation.try_grow(out_bytes)?;
                let offsets = a.value_offsets();
                for i in *offset..end {
                    if a.is_null(i) {
                        builder.append_null();
                    } else {
                        let byte_len = offsets[i + 1] - offsets[i];
                        builder.append_value((byte_len > 0) == want_non_empty);
                    }
                }
                true
            } else if let Some(a) = array.as_any().downcast_ref::<BinaryArray>() {
                reservation.try_grow(out_bytes)?;
                let offsets = a.value_offsets();
                for i in *offset..end {
                    if a.is_null(i) {
                        builder.append_null();
                    } else {
                        let byte_len = offsets[i + 1] - offsets[i];
                        builder.append_value((byte_len > 0) == want_non_empty);
                    }
                }
                true
            } else if let Some(a) = array.as_any().downcast_ref::<LargeBinaryArray>() {
                reservation.try_grow(out_bytes)?;
                let offsets = a.value_offsets();
                for i in *offset..end {
                    if a.is_null(i) {
                        builder.append_null();
                    } else {
                        let byte_len = offsets[i + 1] - offsets[i];
                        builder.append_value((byte_len > 0) == want_non_empty);
                    }
                }
                true
            } else {
                false
            };
            if !matched {
                return Ok(None);
            }
            let arr: ArrayRef = Arc::new(builder.finish());
            Ok(Some((
                VortexColumn::ArrowFallback {
                    array: arr,
                    offset: 0,
                    len: *len,
                },
                reservation,
            )))
        }
        _ => Ok(None),
    }
}

/// Materializes computed byte/bit length integers into the requested Arrow
/// output integer width (`Int32`/`Int64`/`UInt32`/`UInt64`).
fn build_length_output_primitive(
    vals_u64: Vec<u64>,
    vx_validity: vortex::array::validity::Validity,
    output_dt: &DataType,
) -> Option<VortexArrayRef> {
    let out_arr = match output_dt {
        DataType::Int32 => {
            let mut v = Vec::with_capacity(vals_u64.len());
            for x in vals_u64 {
                let Ok(n) = i32::try_from(x) else {
                    return None;
                };
                v.push(n);
            }
            PrimitiveArray::new(vortex::buffer::Buffer::from(v), vx_validity).into_array()
        }
        DataType::Int64 => {
            let mut v = Vec::with_capacity(vals_u64.len());
            for x in vals_u64 {
                let Ok(n) = i64::try_from(x) else {
                    return None;
                };
                v.push(n);
            }
            PrimitiveArray::new(vortex::buffer::Buffer::from(v), vx_validity).into_array()
        }
        DataType::UInt32 => {
            let mut v = Vec::with_capacity(vals_u64.len());
            for x in vals_u64 {
                let Ok(n) = u32::try_from(x) else {
                    return None;
                };
                v.push(n);
            }
            PrimitiveArray::new(vortex::buffer::Buffer::from(v), vx_validity).into_array()
        }
        DataType::UInt64 => {
            PrimitiveArray::new(vortex::buffer::Buffer::from(vals_u64), vx_validity).into_array()
        }
        DataType::Float64 => {
            let mut v = Vec::with_capacity(vals_u64.len());
            for x in vals_u64 {
                let Ok(n) = u32::try_from(x) else {
                    return None;
                };
                v.push(f64::from(n));
            }
            PrimitiveArray::new(vortex::buffer::Buffer::from(v), vx_validity).into_array()
        }
        _ => return None,
    };
    Some(out_arr)
}

/// Evaluates `date_part('second' | 'minute' | 'hour', to_timestamp_seconds(col))`
/// directly over a primitive `i32`/`i64` epoch-seconds slice into a
/// [`VortexColumn::Primitive`] with zero Arrow `RecordBatch` round-trip.
pub(super) fn try_eval_native_timestamp_part(
    array: &PrimitiveArray,
    validity: &Mask,
    offset: usize,
    len: usize,
    part: TimePart,
    output_dt: &DataType,
) -> Option<VortexColumn> {
    let sliced_validity = validity.slice(offset..(offset + len));
    let vx_validity = vortex::array::validity::Validity::from_mask(
        sliced_validity.clone(),
        vortex::dtype::Nullability::Nullable,
    );
    macro_rules! build_prim {
        ($src:expr, $to_i64:expr) => {{
            let slice = &$src[offset..offset + len];
            let prim = match output_dt {
                DataType::Int32 => {
                    let mut out = Vec::with_capacity(len);
                    for &v in slice {
                        out.push(part.extract_seconds(($to_i64)(v)));
                    }
                    PrimitiveArray::new(vortex::buffer::Buffer::from(out), vx_validity)
                }
                DataType::Int64 => {
                    let mut out = Vec::with_capacity(len);
                    for &v in slice {
                        out.push(i64::from(part.extract_seconds(($to_i64)(v))));
                    }
                    PrimitiveArray::new(vortex::buffer::Buffer::from(out), vx_validity)
                }
                DataType::Float64 => {
                    let mut out = Vec::with_capacity(len);
                    for &v in slice {
                        out.push(f64::from(part.extract_seconds(($to_i64)(v))));
                    }
                    PrimitiveArray::new(vortex::buffer::Buffer::from(out), vx_validity)
                }
                _ => return None,
            };
            Some(VortexColumn::Primitive {
                array: prim,
                validity: sliced_validity,
                offset: 0,
                len,
            })
        }};
    }
    match array.ptype() {
        PType::I32 => build_prim!(array.as_slice::<i32>(), i64::from),
        PType::I64 => build_prim!(array.as_slice::<i64>(), |v: i64| v),
        _ => None,
    }
}

/// Evaluates `date_part('second' | 'minute' | 'hour', to_timestamp_seconds(col))`
/// over a FastLanes [`VortexColumn::PackedPrimitive`] `i32`/`i64` column by
/// streaming 1,024-element L1 stack chunks with zero intermediate array allocation.
pub(super) fn try_eval_native_timestamp_part_packed(
    array: &VortexArrayRef,
    validity: &Mask,
    offset: usize,
    len: usize,
    part: TimePart,
    output_dt: &DataType,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<VortexColumn>> {
    let sliced = if offset == 0 && len == array.len() {
        array.clone()
    } else {
        array
            .slice(offset..offset + len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    let sliced_validity = validity.slice(offset..(offset + len));
    let vx_validity = vortex::array::validity::Validity::from_mask(
        sliced_validity.clone(),
        vortex::dtype::Nullability::Nullable,
    );
    macro_rules! stream_ts {
        ($ty:ty, $to_i64:expr) => {{
            let mut scratch = [<$ty>::default(); vortex::encodings::fastlanes::FL_CHUNK_SIZE];
            match output_dt {
                DataType::Int32 => {
                    let mut out = Vec::with_capacity(len);
                    let ok = vortex::encodings::fastlanes::unpack_primitive_chunks(
                        &sliced,
                        &mut scratch,
                        ctx,
                        |chunk| {
                            for &v in chunk {
                                out.push(part.extract_seconds(($to_i64)(v)));
                            }
                        },
                    )
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    if !ok {
                        return Ok(None);
                    }
                    Some(PrimitiveArray::new(
                        vortex::buffer::Buffer::from(out),
                        vx_validity,
                    ))
                }
                DataType::Int64 => {
                    let mut out = Vec::with_capacity(len);
                    let ok = vortex::encodings::fastlanes::unpack_primitive_chunks(
                        &sliced,
                        &mut scratch,
                        ctx,
                        |chunk| {
                            for &v in chunk {
                                out.push(i64::from(part.extract_seconds(($to_i64)(v))));
                            }
                        },
                    )
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    if !ok {
                        return Ok(None);
                    }
                    Some(PrimitiveArray::new(
                        vortex::buffer::Buffer::from(out),
                        vx_validity,
                    ))
                }
                DataType::Float64 => {
                    let mut out = Vec::with_capacity(len);
                    let ok = vortex::encodings::fastlanes::unpack_primitive_chunks(
                        &sliced,
                        &mut scratch,
                        ctx,
                        |chunk| {
                            for &v in chunk {
                                out.push(f64::from(part.extract_seconds(($to_i64)(v))));
                            }
                        },
                    )
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    if !ok {
                        return Ok(None);
                    }
                    Some(PrimitiveArray::new(
                        vortex::buffer::Buffer::from(out),
                        vx_validity,
                    ))
                }
                _ => None,
            }
        }};
    }
    let prim = match sliced.dtype() {
        vortex::dtype::DType::Primitive(PType::I32, _) => stream_ts!(i32, i64::from),
        vortex::dtype::DType::Primitive(PType::I64, _) => stream_ts!(i64, |v: i64| v),
        _ => None,
    };
    Ok(prim.map(|array| VortexColumn::Primitive {
        array,
        validity: sliced_validity,
        offset: 0,
        len,
    }))
}

/// Compact per-code boolean predicate bitset evaluated once over a dictionary's
/// non-null entries and governed by a query [`MemoryReservation`].
pub struct DictPredicateBitmap {
    /// Bit-packed per-code predicate outcomes (`1` bit per dictionary code).
    words: Vec<u64>,
    /// Total number of codes in the source dictionary.
    ncodes: usize,
    /// Number of non-null dictionary codes actually passed to the predicate.
    evaluated_codes: usize,
}

impl DictPredicateBitmap {
    /// Evaluates `predicate` once per non-null entry in `values`, pre-admitting
    /// the bitset allocation against `reservation` BEFORE allocating.
    ///
    /// Null dictionary entries are never passed to `predicate` and record `false`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admitting the bitset
    /// exceeds the memory pool, or [`DataFusionError::External`] if Vortex
    /// validity or view execution fails.
    pub fn try_build(
        values: &VortexArrayRef,
        mut predicate: impl FnMut(&[u8]) -> bool,
        reservation: &MemoryReservation,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Self> {
        let ncodes = values.len();
        let word_count = ncodes.div_ceil(64).max(1);
        let bitset_bytes = word_count.saturating_mul(size_of::<u64>());
        reservation.try_grow(bitset_bytes)?;

        let vbv = if let Some(existing) = values.as_opt::<VarBinView>() {
            existing.into_owned()
        } else {
            values
                .clone()
                .execute::<VarBinViewArray>(ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        };
        let validity = vbv
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let mask = validity
            .execute_mask(ncodes, ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let all_valid = mask.all_true();

        let mut words = vec![0u64; word_count];
        let mut evaluated_codes = 0usize;
        for code in 0..ncodes {
            if !all_valid && !mask.value(code) {
                continue;
            }
            evaluated_codes += 1;
            if predicate(varbinview_bytes_at(&vbv, code)) {
                words[code / 64] |= 1u64 << (code % 64);
            }
        }
        Ok(Self {
            words,
            ncodes,
            evaluated_codes,
        })
    }

    /// Returns the total number of dictionary codes covered by this bitset.
    #[inline]
    #[must_use]
    pub const fn ncodes(&self) -> usize {
        self.ncodes
    }

    /// Returns the number of non-null dictionary codes evaluated by `predicate`.
    #[inline]
    #[must_use]
    pub const fn evaluated_codes(&self) -> usize {
        self.evaluated_codes
    }

    /// Returns `true` if `code` satisfied the predicate.
    #[inline]
    #[must_use]
    pub fn test(&self, code: usize) -> bool {
        let word = code / 64;
        word < self.words.len() && ((self.words[word] >> (code % 64)) & 1) != 0
    }

    /// Gathers per-row predicate results for `codes` (supporting `u16`, `u32`,
    /// `u64`, and `usize` code widths) into `out`, clearing any row whose bit
    /// in `valid_mask` is `0` and clearing unused tail bits.
    pub fn gather_mask<C: Copy + TryInto<usize>>(
        &self,
        codes: &[C],
        valid_mask: &[u64],
        out: &mut [u64],
    ) {
        out.fill(0);
        for (row, &code) in codes.iter().enumerate() {
            let w = row / 64;
            let b = row % 64;
            let is_valid = w < valid_mask.len() && ((valid_mask[w] >> b) & 1) != 0;
            if is_valid && code.try_into().is_ok_and(|c| self.test(c)) && w < out.len() {
                out[w] |= 1u64 << b;
            }
        }
    }

    /// Intersects `target` in-place with the per-row predicate bits for `codes`
    /// (supporting `u16`, `u32`, `u64`, and `usize` code widths).
    pub fn and_mask<C: Copy + TryInto<usize>>(&self, codes: &[C], target: &mut [u64]) {
        for (row, &code) in codes.iter().enumerate() {
            let w = row / 64;
            if w < target.len() && !code.try_into().is_ok_and(|c| self.test(c)) {
                target[w] &= !(1u64 << (row % 64));
            }
        }
    }
}

/// Gathers per-code `i64` values indexed by `codes` into `out` for lanes whose
/// bit in `valid_mask` is `1`, leaving invalid lanes untouched.
///
/// Only the first `codes.len().min(out.len()).min(64)` lanes are processed.
///
/// # Panics
///
/// Panics if a valid lane's code is out of bounds for `values`.
pub fn gather_i64_with_validity(values: &[i64], codes: &[usize], valid_mask: u64, out: &mut [i64]) {
    let lanes = codes.len().min(out.len()).min(64);
    for lane in 0..lanes {
        if (valid_mask >> lane) & 1 != 0 {
            out[lane] = values[codes[lane]];
        }
    }
}

/// Per-code derived hash table over a dictionary's entries, governed by a
/// query [`MemoryReservation`] and using Bifrost's canonical
/// [`super::super::german_str::BYTE_HASHER_SEED`].
pub struct DictHashTable {
    /// One 64-bit hash per dictionary code.
    hashes: Vec<u64>,
    /// Number of non-null dictionary codes hashed.
    evaluated_codes: usize,
}

impl DictHashTable {
    /// Computes per-code 64-bit hashes over `values` after applying `transform`
    /// into a single reused scratch buffer, pre-admitting the hash table
    /// allocation against `reservation` BEFORE allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admitting the hash
    /// table exceeds the memory pool, or [`DataFusionError::External`] if
    /// Vortex validity execution fails.
    pub fn try_build_derived(
        values: &VarBinViewArray,
        mut transform: impl FnMut(&[u8], &mut Vec<u8>),
        reservation: &MemoryReservation,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Self> {
        let n = values.len();
        let hash_bytes = n.saturating_mul(size_of::<u64>());
        reservation.try_grow(hash_bytes)?;

        let validity = values
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let mask = if matches!(
            validity,
            vortex::array::validity::Validity::NonNullable
                | vortex::array::validity::Validity::AllValid
        ) {
            None
        } else {
            Some(
                validity
                    .execute_mask(n, ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?,
            )
        };

        let hasher = datafusion::common::hash_utils::LocalByteHasher::with_seed(
            super::super::german_str::BYTE_HASHER_SEED,
        );
        let mut hashes = Vec::with_capacity(n);
        let mut scratch = Vec::with_capacity(64);
        let mut evaluated_codes = 0usize;
        for code in 0..n {
            if let Some(ref m) = mask
                && !m.value(code)
            {
                hashes.push(super::super::german_str::hash_opt_bytes(&hasher, None));
                continue;
            }
            evaluated_codes += 1;
            scratch.clear();
            transform(varbinview_bytes_at(values, code), &mut scratch);
            hashes.push(super::super::german_str::hash_opt_bytes(
                &hasher,
                Some(scratch.as_slice()),
            ));
        }
        Ok(Self {
            hashes,
            evaluated_codes,
        })
    }

    /// Returns the per-code hash slice.
    #[inline]
    #[must_use]
    pub fn hashes(&self) -> &[u64] {
        &self.hashes
    }

    /// Returns the number of non-null dictionary codes hashed.
    #[inline]
    #[must_use]
    pub const fn evaluated_codes(&self) -> usize {
        self.evaluated_codes
    }

    /// Gathers hashes for `codes` into `out`.
    pub fn gather(&self, codes: &[usize], out: &mut [u64]) {
        for (dst, &code) in out.iter_mut().zip(codes.iter()) {
            *dst = self.hashes[code];
        }
    }
}
