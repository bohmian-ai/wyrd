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

/// Counts UTF-8 characters within one `OnPair` dictionary token.
///
/// In valid UTF-8, every code point has exactly one non-continuation byte
/// `(b & 0xC0) != 0x80`, so character counts are additive across arbitrary
/// byte-pair token boundaries.
#[inline]
fn onpair_token_char_len(tok: &[u8]) -> usize {
    if tok.is_ascii() {
        tok.len()
    } else {
        tok.iter().filter(|&&b| (b & 0xC0) != 0x80).count()
    }
}

/// Evaluates UTF-8 character lengths directly over a retained [`FlatDict`].
fn eval_flat_dict_char_length(
    flat: &crate::storage::file_cache::FlatDict,
    output_dt: &DataType,
    extra_out_elem_bytes: usize,
    reservation: &MemoryReservation,
) -> DataFusionResult<Option<VortexArrayRef>> {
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
    Ok(out)
}

/// Evaluates UTF-8 character lengths over a compressed [`CompressedOnPairDict`]
/// by summing precomputed per-token character counts.
fn eval_onpair_char_length(
    view: &CompressedOnPairDict,
    output_dt: &DataType,
    extra_out_elem_bytes: usize,
    reservation: &MemoryReservation,
) -> DataFusionResult<Option<VortexArrayRef>> {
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
        token_char_lens.push(onpair_token_char_len(view.dict_token(code)));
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
        vortex::array::validity::Validity::from_mask(view.validity().clone(), Nullability::Nullable)
    };
    let out = build_length_output_primitive(vals_u64, validity, output_dt);
    let release = tok_bytes.saturating_add(if extra_out_elem_bytes > 0 {
        vals_bytes
    } else {
        0
    });
    reservation.shrink(release.min(reservation.size()));
    Ok(out)
}

/// Evaluates UTF-8 character lengths over a UTF-8 `VarBinView` dictionary array.
fn eval_varbinview_char_length(
    values: &VortexArrayRef,
    output_dt: &DataType,
    extra_out_elem_bytes: usize,
    reservation: &MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<VortexArrayRef>> {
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
    Ok(out)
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
    if let Some(fc_lens) = crate::oracle::vortex_scan::extract_front_coded_lengths(values) {
        let lens = fc_lens.char_lengths();
        let validity = values
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        return build_reserved_byte_lengths(
            lens.len(),
            lens.iter().map(|&char_len| Some(u64::from(char_len))),
            validity,
            output_dt,
            out_elem_bytes,
            reservation,
        );
    }
    if crate::oracle::vortex_scan::extract_front_coded_fingerprints(values).is_some() {
        return Ok(None);
    }
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict(values) {
        return eval_flat_dict_char_length(
            retained.flat(),
            output_dt,
            extra_out_elem_bytes,
            reservation,
        );
    }
    if let Some(view) =
        super::optional_cache(shared_eval.get_or_build_onpair_view(values, ctx))?.flatten()
    {
        return eval_onpair_char_length(&view, output_dt, extra_out_elem_bytes, reservation);
    }
    if matches!(values.dtype(), DType::Utf8(_)) {
        return eval_varbinview_char_length(
            values,
            output_dt,
            extra_out_elem_bytes,
            reservation,
            ctx,
        );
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

/// Evaluates `ByteLength` / `BitLength` natively on a sliced `OnPair` column.
fn eval_onpair_length_on_col(
    array: &VortexArrayRef,
    range: std::ops::Range<usize>,
    kernel: NativeKernel,
    output_dt: &DataType,
    reservation: MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<(VortexColumn, MemoryReservation)>> {
    let mul: u64 = match kernel {
        NativeKernel::ByteLength => 1,
        NativeKernel::BitLength => 8,
        _ => return Ok(None),
    };
    let Some(out_elem_bytes) = length_output_elem_bytes(output_dt) else {
        return Ok(None);
    };
    let len = range.len();
    let prim_bytes = len.saturating_mul(size_of::<u64>());
    let mask_bytes = len.div_ceil(8);
    let out_bytes = len.saturating_mul(out_elem_bytes);
    reservation.try_grow(
        prim_bytes
            .saturating_add(mask_bytes)
            .saturating_add(out_bytes),
    )?;
    let sliced = if range.start == 0 && len == array.len() {
        array.clone()
    } else {
        array
            .slice(range)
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
        .execute_mask(len, ctx)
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
            len,
        },
        reservation,
    )))
}

/// Builds a scaled byte/bit length primitive from an Arrow `ByteView` slice.
fn build_view_byte_lengths(
    views: &[u128],
    range: std::ops::Range<usize>,
    mul: u64,
    validity: vortex::array::validity::Validity,
    output_dt: &DataType,
) -> Option<PrimitiveArray> {
    build_length_prim_from_iter(
        range.len(),
        views[range]
            .iter()
            .map(|&v| u64::from(ByteView::from(v).length).checked_mul(mul)),
        validity,
        output_dt,
    )
}

/// Builds a scaled byte/bit length primitive from an Arrow offset buffer slice.
fn build_offset_byte_lengths<O>(
    offsets: &[O],
    range: std::ops::Range<usize>,
    mul: u64,
    validity: vortex::array::validity::Validity,
    output_dt: &DataType,
) -> Option<PrimitiveArray>
where
    O: arrow::array::OffsetSizeTrait + TryInto<u64>,
{
    build_length_prim_from_iter(
        range.len(),
        offsets[range.start..=range.end].windows(2).map(|w| {
            (w[1] - w[0])
                .try_into()
                .ok()
                .and_then(|n| n.checked_mul(mul))
        }),
        validity,
        output_dt,
    )
}

/// Evaluates `ByteLength` / `BitLength` over supported Arrow string/binary arrays.
fn eval_arrow_byte_length(
    array: &ArrayRef,
    range: std::ops::Range<usize>,
    mul: u64,
    validity: vortex::array::validity::Validity,
    output_dt: &DataType,
) -> Option<PrimitiveArray> {
    let any = array.as_any();
    if let Some(sv) = any.downcast_ref::<StringViewArray>() {
        build_view_byte_lengths(sv.views(), range, mul, validity, output_dt)
    } else if let Some(bv) = any.downcast_ref::<BinaryViewArray>() {
        build_view_byte_lengths(bv.views(), range, mul, validity, output_dt)
    } else if let Some(sa) = any.downcast_ref::<StringArray>() {
        build_offset_byte_lengths(sa.offsets(), range, mul, validity, output_dt)
    } else if let Some(ba) = any.downcast_ref::<BinaryArray>() {
        build_offset_byte_lengths(ba.offsets(), range, mul, validity, output_dt)
    } else if let Some(lsa) = any.downcast_ref::<LargeStringArray>() {
        build_offset_byte_lengths(lsa.offsets(), range, mul, validity, output_dt)
    } else if let Some(lba) = any.downcast_ref::<LargeBinaryArray>() {
        build_offset_byte_lengths(lba.offsets(), range, mul, validity, output_dt)
    } else {
        None
    }
}

/// Evaluates `CharLength` over supported Arrow UTF-8 string arrays.
fn eval_arrow_char_length(
    array: &ArrayRef,
    range: std::ops::Range<usize>,
    all_valid: bool,
    validity: vortex::array::validity::Validity,
    output_dt: &DataType,
) -> Option<PrimitiveArray> {
    let len = range.len();
    let any = array.as_any();
    if let Some(sv) = any.downcast_ref::<StringViewArray>() {
        build_length_prim_from_iter(
            len,
            range.map(|i| {
                Some(if !all_valid && sv.is_null(i) {
                    0
                } else {
                    utf8_char_len(sv.value(i).as_bytes()) as u64
                })
            }),
            validity,
            output_dt,
        )
    } else if let Some(sa) = any.downcast_ref::<StringArray>() {
        build_length_prim_from_iter(
            len,
            range.map(|i| {
                Some(if !all_valid && sa.is_null(i) {
                    0
                } else {
                    utf8_char_len(sa.value(i).as_bytes()) as u64
                })
            }),
            validity,
            output_dt,
        )
    } else if let Some(lsa) = any.downcast_ref::<LargeStringArray>() {
        build_length_prim_from_iter(
            len,
            range.map(|i| {
                Some(if !all_valid && lsa.is_null(i) {
                    0
                } else {
                    utf8_char_len(lsa.value(i).as_bytes()) as u64
                })
            }),
            validity,
            output_dt,
        )
    } else {
        None
    }
}

/// Returns whether `array` is supported by native Arrow `kernel` length evaluation.
fn arrow_supports_length_kernel(array: &ArrayRef, kernel: NativeKernel) -> bool {
    let any = array.as_any();
    match kernel {
        NativeKernel::ByteLength | NativeKernel::BitLength => {
            any.is::<StringViewArray>()
                || any.is::<BinaryViewArray>()
                || any.is::<StringArray>()
                || any.is::<BinaryArray>()
                || any.is::<LargeStringArray>()
                || any.is::<LargeBinaryArray>()
        }
        NativeKernel::CharLength => {
            any.is::<StringViewArray>() || any.is::<StringArray>() || any.is::<LargeStringArray>()
        }
        NativeKernel::TimestampSecondsPart(_)
        | NativeKernel::PrefixDelimExtract(_)
        | NativeKernel::IsNonEmpty
        | NativeKernel::IsEmpty => false,
    }
}

/// Evaluates `ByteLength` / `BitLength` / `CharLength` natively on an Arrow
/// `ArrowFallback` column slice.
fn eval_arrow_length_on_col(
    array: &ArrayRef,
    range: std::ops::Range<usize>,
    kernel: NativeKernel,
    output_dt: &DataType,
    reservation: MemoryReservation,
) -> DataFusionResult<Option<(VortexColumn, MemoryReservation)>> {
    let Some(out_elem_bytes) = length_output_elem_bytes(output_dt) else {
        return Ok(None);
    };
    if !arrow_supports_length_kernel(array, kernel) {
        return Ok(None);
    }
    let len = range.len();
    let has_nulls = array
        .nulls()
        .is_some_and(|n| n.slice(range.start, len).null_count() > 0);
    let mask_bytes = if has_nulls { len.div_ceil(8) } else { 0 };
    let out_bytes = len.saturating_mul(out_elem_bytes);
    reservation.try_grow(mask_bytes.saturating_add(out_bytes))?;
    let (mask, validity) = arrow_nulls_to_vortex(array.as_ref(), range.start, len);
    let out_prim = match kernel {
        NativeKernel::ByteLength => eval_arrow_byte_length(array, range, 1, validity, output_dt),
        NativeKernel::BitLength => eval_arrow_byte_length(array, range, 8, validity, output_dt),
        NativeKernel::CharLength => {
            eval_arrow_char_length(array, range, mask.all_true(), validity, output_dt)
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
                len,
            },
            reservation,
        )
    }))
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
    if length_output_elem_bytes(output_dt).is_none() {
        return Ok(None);
    }
    let reservation = MemoryConsumer::new("VortexAggregateExec[native_length_col]").register(pool);
    match col {
        VortexColumn::OnPair { array, offset, len } => eval_onpair_length_on_col(
            array,
            *offset..*offset + *len,
            kernel,
            output_dt,
            reservation,
            ctx,
        ),
        VortexColumn::ArrowFallback { array, offset, len } => eval_arrow_length_on_col(
            array,
            *offset..*offset + *len,
            kernel,
            output_dt,
            reservation,
        ),
        _ => Ok(None),
    }
}

/// Reserves output capacity for `len` elements and materializes a scaled
/// length primitive from `iter`, releasing the reservation if conversion yields `None`.
fn build_reserved_byte_lengths(
    len: usize,
    iter: impl Iterator<Item = Option<u64>>,
    validity: vortex::array::validity::Validity,
    output_dt: &DataType,
    out_elem_bytes: usize,
    reservation: &MemoryReservation,
) -> DataFusionResult<Option<VortexArrayRef>> {
    let out_bytes = len.saturating_mul(out_elem_bytes);
    reservation.try_grow(out_bytes)?;
    let out = build_length_prim_from_iter(len, iter, validity, output_dt)
        .map(vortex::array::IntoArray::into_array);
    if out.is_none() {
        reservation.shrink(out_bytes.min(reservation.size()));
    }
    Ok(out)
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
        | NativeKernel::IsEmpty => return Ok(None),
    };
    let Some(out_elem_bytes) = length_output_elem_bytes(output_dt) else {
        return Ok(None);
    };
    if let Some(fc_lens) = crate::oracle::vortex_scan::extract_front_coded_lengths(values) {
        let lens = fc_lens.byte_lengths();
        let validity = values
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        return build_reserved_byte_lengths(
            lens.len(),
            lens.iter()
                .map(|&byte_len| u64::from(byte_len).checked_mul(mul)),
            validity,
            output_dt,
            out_elem_bytes,
            reservation,
        );
    }
    if let Some(fp_entry) = crate::oracle::vortex_scan::extract_front_coded_fingerprints(values) {
        let lens = fp_entry.byte_lengths.as_slice();
        let validity = values
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        return build_reserved_byte_lengths(
            lens.len(),
            lens.iter()
                .map(|&byte_len| u64::from(byte_len).checked_mul(mul)),
            validity,
            output_dt,
            out_elem_bytes,
            reservation,
        );
    }
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict_any(values) {
        let flat = retained.flat();
        let validity = values
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        return build_reserved_byte_lengths(
            flat.len(),
            flat.offsets
                .windows(2)
                .map(|w| u64::from(w[1].checked_sub(w[0])?).checked_mul(mul)),
            validity,
            output_dt,
            out_elem_bytes,
            reservation,
        );
    }
    if let Some(vbv) = values.as_opt::<VarBinView>() {
        let validity = vbv
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        return build_reserved_byte_lengths(
            vbv.len(),
            vbv.views()
                .iter()
                .map(|view| u64::from(view.len()).checked_mul(mul)),
            validity,
            output_dt,
            out_elem_bytes,
            reservation,
        );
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

/// Executes `validity` into an optional [`Mask`], releasing `mask_bytes` from
/// `reservation` when all rows are valid.
fn execute_optional_mask(
    validity: vortex::array::validity::Validity,
    n: usize,
    mask_bytes: usize,
    reservation: &MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<Mask>> {
    let mask = validity
        .execute_mask(n, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    if mask.all_true() {
        reservation.shrink(mask_bytes.min(reservation.size()));
        Ok(None)
    } else {
        Ok(Some(mask))
    }
}

/// Computes shared `u32` byte lengths from a retained [`FlatDict`].
fn compute_flat_dict_byte_lengths(
    values: &VortexArrayRef,
    flat: &crate::storage::file_cache::FlatDict,
    mut reservation: MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedDictByteLengths>> {
    let n = flat.len();
    let len_bytes = n.saturating_mul(size_of::<u32>());
    let mask_bytes = n.div_ceil(8);
    reservation.try_grow(len_bytes.saturating_add(mask_bytes))?;
    let validity = values
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let opt_mask = execute_optional_mask(validity, n, mask_bytes, &reservation, ctx)?;
    let mut lengths = Vec::with_capacity(n);
    for w in flat.offsets.windows(2) {
        let Some(byte_len) = w[1].checked_sub(w[0]) else {
            return Ok(None);
        };
        lengths.push(byte_len);
    }
    let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
    Ok(Some(CachedDictByteLengths {
        lengths: arc_lengths,
        validity: opt_mask,
        reservation,
    }))
}

/// Computes shared `u32` byte lengths directly from `VarBinView` descriptors.
fn compute_varbinview_byte_lengths(
    vbv: &vortex::array::ArrayView<'_, VarBinView>,
    mut reservation: MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedDictByteLengths>> {
    let n = vbv.len();
    let len_bytes = n.saturating_mul(size_of::<u32>());
    let mask_bytes = n.div_ceil(8);
    reservation.try_grow(len_bytes.saturating_add(mask_bytes))?;
    let validity = vbv
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let opt_mask = execute_optional_mask(validity, n, mask_bytes, &reservation, ctx)?;
    let mut lengths = Vec::with_capacity(n);
    for view in vbv.views() {
        lengths.push(view.len());
    }
    let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
    Ok(Some(CachedDictByteLengths {
        lengths: arc_lengths,
        validity: opt_mask,
        reservation,
    }))
}

/// Extracts `u32` lengths from an executed Vortex [`PrimitiveArray`], returning
/// `false` if the primitive type is unsupported or any entry overflows `u32`.
fn extract_u32_lengths_from_prim(prim: &PrimitiveArray, lengths: &mut Vec<u32>) -> bool {
    match prim.ptype() {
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
    }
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
    if let Some(fp_entry) = crate::oracle::vortex_scan::extract_front_coded_fingerprints(values) {
        return Ok(Some(CachedDictByteLengths {
            lengths: Arc::clone(fp_entry.byte_lengths.as_arc()),
            validity: fp_entry
                .table
                .validity
                .as_ref()
                .map(|bits| vortex::mask::Mask::from_buffer(bits.clone())),
            reservation,
        }));
    }
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict_any(values) {
        return compute_flat_dict_byte_lengths(values, retained.flat(), reservation, ctx);
    }
    if let Some(vbv) = values.as_opt::<VarBinView>() {
        return compute_varbinview_byte_lengths(&vbv, reservation, ctx);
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
    let mask = prim
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(n, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let mut lengths = Vec::with_capacity(n);
    let ok = extract_u32_lengths_from_prim(&prim, &mut lengths);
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

/// Computes shared `u32` UTF-8 character lengths from a retained [`FlatDict`].
fn compute_flat_dict_char_lengths(
    values: &VortexArrayRef,
    flat: &crate::storage::file_cache::FlatDict,
    mut reservation: MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedDictByteLengths>> {
    let n = flat.len();
    let len_bytes = n.saturating_mul(size_of::<u32>());
    let mask_bytes = n.div_ceil(8);
    reservation.try_grow(len_bytes.saturating_add(mask_bytes))?;
    let validity = values
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let opt_mask = execute_optional_mask(validity, n, mask_bytes, &reservation, ctx)?;
    let mut lengths = Vec::with_capacity(n);
    if flat.bytes.is_ascii() {
        for (row, w) in flat.offsets.windows(2).enumerate() {
            if opt_mask.as_ref().is_some_and(|m| !m.value(row)) {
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
            if opt_mask.as_ref().is_some_and(|m| !m.value(row)) {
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
    let arc_lengths = into_arc_u32_slice(lengths, &mut reservation)?;
    Ok(Some(CachedDictByteLengths {
        lengths: arc_lengths,
        validity: opt_mask,
        reservation,
    }))
}

/// Computes shared `u32` UTF-8 character lengths from a compressed [`CompressedOnPairDict`].
fn compute_onpair_char_lengths(
    view: &CompressedOnPairDict,
    mut reservation: MemoryReservation,
) -> DataFusionResult<Option<CachedDictByteLengths>> {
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
        let Ok(clen_u32) = u32::try_from(onpair_token_char_len(view.dict_token(code))) else {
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
    Ok(Some(CachedDictByteLengths {
        lengths: arc_lengths,
        validity: opt_mask,
        reservation,
    }))
}

/// Computes shared `u32` UTF-8 character lengths from a UTF-8 `VarBinView` dictionary.
fn compute_varbinview_char_lengths(
    values: &VortexArrayRef,
    mut reservation: MemoryReservation,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<CachedDictByteLengths>> {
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
    let opt_mask = execute_optional_mask(validity, n, mask_bytes, &reservation, ctx)?;
    let mut lengths = Vec::with_capacity(n);
    for row in 0..n {
        if opt_mask.as_ref().is_some_and(|m| !m.value(row)) {
            lengths.push(0);
            continue;
        }
        let Ok(clen) = u32::try_from(utf8_char_len(varbinview_bytes_at(&vbv, row))) else {
            return Ok(None);
        };
        lengths.push(clen);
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
    let reservation =
        MemoryConsumer::new("VortexAggregateExec[shared_char_lengths]").register(pool);
    if let Some(fc_lens) = crate::oracle::vortex_scan::extract_front_coded_lengths(values) {
        return Ok(Some(CachedDictByteLengths {
            lengths: Arc::clone(fc_lens.char_lengths()),
            validity: fc_lens.validity().cloned(),
            reservation,
        }));
    }
    if crate::oracle::vortex_scan::extract_front_coded_fingerprints(values).is_some() {
        return Ok(None);
    }
    if let Some(retained) = crate::storage::file_cache::extract_retained_flat_dict_any(values) {
        return compute_flat_dict_char_lengths(values, retained.flat(), reservation, ctx);
    }
    if let Some(view) =
        super::optional_cache(shared_eval.get_or_build_onpair_view(values, ctx))?.flatten()
    {
        return compute_onpair_char_lengths(&view, reservation);
    }
    if matches!(values.dtype(), DType::Utf8(_)) {
        return compute_varbinview_char_lengths(values, reservation, ctx);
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

/// Streams 1,024-element FastLanes chunks from `sliced`, extracts `part` via
/// `to_i64` and `cast`, and materializes a [`PrimitiveArray`] with `vx_validity`.
fn stream_timestamp_part<T, Out>(
    sliced: &VortexArrayRef,
    len: usize,
    part: TimePart,
    to_i64: impl Fn(T) -> i64,
    cast: impl Fn(i32) -> Out,
    vx_validity: vortex::array::validity::Validity,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<PrimitiveArray>>
where
    T: vortex::encodings::fastlanes::FastLanesChunkUnpack + Copy + Default,
    Out: vortex::dtype::NativePType,
{
    let mut scratch = [T::default(); vortex::encodings::fastlanes::FL_CHUNK_SIZE];
    let mut out = Vec::with_capacity(len);
    let ok =
        vortex::encodings::fastlanes::unpack_primitive_chunks(sliced, &mut scratch, ctx, |chunk| {
            for &v in chunk {
                out.push(cast(part.extract_seconds(to_i64(v))));
            }
        })
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    Ok(ok.then(|| PrimitiveArray::new(vortex::buffer::Buffer::from(out), vx_validity)))
}

/// Dispatches [`stream_timestamp_part`] across supported numeric output types
/// (`Int32`, `Int64`, `Float64`) for a FastLanes input element type `T`.
fn stream_timestamp_part_for_output<T>(
    sliced: &VortexArrayRef,
    len: usize,
    part: TimePart,
    to_i64: impl Fn(T) -> i64,
    output_dt: &DataType,
    vx_validity: vortex::array::validity::Validity,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<PrimitiveArray>>
where
    T: vortex::encodings::fastlanes::FastLanesChunkUnpack + Copy + Default,
{
    match output_dt {
        DataType::Int32 => {
            stream_timestamp_part(sliced, len, part, to_i64, |v| v, vx_validity, ctx)
        }
        DataType::Int64 => {
            stream_timestamp_part(sliced, len, part, to_i64, i64::from, vx_validity, ctx)
        }
        DataType::Float64 => {
            stream_timestamp_part(sliced, len, part, to_i64, f64::from, vx_validity, ctx)
        }
        _ => Ok(None),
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
    let prim = match sliced.dtype() {
        vortex::dtype::DType::Primitive(PType::I32, _) => stream_timestamp_part_for_output(
            &sliced,
            len,
            part,
            |v: i32| i64::from(v),
            output_dt,
            vx_validity,
            ctx,
        )?,
        vortex::dtype::DType::Primitive(PType::I64, _) => stream_timestamp_part_for_output(
            &sliced,
            len,
            part,
            |v: i64| v,
            output_dt,
            vx_validity,
            ctx,
        )?,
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
