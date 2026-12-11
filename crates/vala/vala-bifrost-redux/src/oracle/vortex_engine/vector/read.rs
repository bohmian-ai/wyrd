//! Typed row and segment access over [`VortexColumn`] representations.

use arrow::array::{
    Array, Date32Array, Date64Array, DictionaryArray, Float32Array, Float64Array, Int8Array,
    Int16Array, Int32Array, Int64Array, LargeBinaryArray, LargeStringArray, StringArray,
    StringViewArray, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array,
    UInt64Array,
};
use arrow::datatypes::{
    ArrowDictionaryKeyType, DataType, Int8Type, Int16Type, Int32Type, Int64Type, UInt8Type,
    UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _};
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{FL_CHUNK_SIZE, unpack_primitive_chunks};
use vortex::mask::Mask;
use vortex::scalar::Scalar;

use super::super::dict_eval::COMPACT_NULL_ID;
use super::super::german_str::{
    GermanStr, hash_opt_bytes, varbinview_allocated_bytes, varbinview_bytes_at,
};
use super::dictionary::{CachedPrimDict, DictValuesCache};
use super::{DictCodes, VortexColumn, WorkerScratch};
use crate::storage::file_cache::{
    RetainedFlatDict, extract_retained_flat_dict, extract_retained_flat_dict_any,
};

#[cfg(test)]
static SPARSE_STR_DICT_TAKE_CALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Returns the cumulative number of sparse dictionary `take()` executions in
/// [`resolve_sparse_str_dict_segment`] (test instrumentation only).
#[cfg(test)]
pub(crate) fn sparse_str_dict_take_calls() -> usize {
    SPARSE_STR_DICT_TAKE_CALLS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Resolves a dictionary-encoded Arrow array entry at `row` into its borrowed
/// values array and optional values index (`None` when the key at `row` is null).
///
/// Dispatches across all 8 Arrow integer dictionary key types (`Int8`..`Int64`,
/// `UInt8`..`UInt64`) without cloning the underlying values `Arc`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if `array` does not match its declared
/// dictionary key type, or [`DataFusionError::Execution`] if `array` is not a
/// dictionary array, uses an unsupported key type, or holds a negative key index.
#[inline]
pub(crate) fn resolve_arrow_dict_entry(
    array: &dyn Array,
    row: usize,
) -> DataFusionResult<(&dyn Array, Option<usize>)> {
    fn resolve_typed<K: ArrowDictionaryKeyType>(
        array: &dyn Array,
        row: usize,
    ) -> DataFusionResult<(&dyn Array, Option<usize>)>
    where
        K::Native: TryInto<usize>,
    {
        let dict = array
            .as_any()
            .downcast_ref::<DictionaryArray<K>>()
            .ok_or_else(|| {
                DataFusionError::Internal("dictionary array key-type mismatch".to_owned())
            })?;
        let values = dict.values().as_ref();
        if dict.is_null(row) {
            return Ok((values, None));
        }
        let idx =
            dict.keys().value(row).try_into().map_err(|_| {
                DataFusionError::Execution("negative dictionary key index".to_owned())
            })?;
        Ok((values, Some(idx)))
    }

    let DataType::Dictionary(key_type, _) = array.data_type() else {
        return Err(DataFusionError::Execution(format!(
            "expected dictionary array, got {:?}",
            array.data_type()
        )));
    };
    match key_type.as_ref() {
        DataType::Int8 => resolve_typed::<Int8Type>(array, row),
        DataType::Int16 => resolve_typed::<Int16Type>(array, row),
        DataType::Int32 => resolve_typed::<Int32Type>(array, row),
        DataType::Int64 => resolve_typed::<Int64Type>(array, row),
        DataType::UInt8 => resolve_typed::<UInt8Type>(array, row),
        DataType::UInt16 => resolve_typed::<UInt16Type>(array, row),
        DataType::UInt32 => resolve_typed::<UInt32Type>(array, row),
        DataType::UInt64 => resolve_typed::<UInt64Type>(array, row),
        other => Err(DataFusionError::Execution(format!(
            "unsupported dictionary key type: {other:?}"
        ))),
    }
}

/// Visits dictionary codes `codes[offset..offset + len]` as `(row_idx, code)`.
///
/// For [`DictCodes::Packed`], streams 1,024-element L1-resident stack chunks via
/// FastLanes [`unpack_primitive_chunks`] with zero heap allocation, falling back
/// to canonical [`PrimitiveArray`] execution only for unsupported encodings.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if FastLanes unpacking or fallback execution fails.
#[inline]
pub(crate) fn visit_dict_codes(
    codes: &DictCodes,
    offset: usize,
    len: usize,
    ctx: &mut ExecutionCtx,
    mut f: impl FnMut(usize, usize),
) -> DataFusionResult<()> {
    if len == 0 {
        return Ok(());
    }
    match codes {
        DictCodes::Primitive(prim) => {
            visit_prim_codes(prim, offset, len, f);
            Ok(())
        }
        DictCodes::RunEnd {
            ends,
            values,
            ree_offset,
            ..
        } => {
            visit_run_ends(
                ends,
                *ree_offset + offset,
                len,
                |run_idx, row_start, run_len| {
                    let code = read_prim_code(values, run_idx);
                    for r in row_start..row_start + run_len {
                        f(r, code);
                    }
                },
            );
            Ok(())
        }
        DictCodes::Packed(arr) => {
            let sliced = if offset == 0 && len == arr.len() {
                arr.clone()
            } else {
                arr.slice(offset..offset + len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let mut row_idx = 0usize;
            let handled = match sliced.dtype() {
                DType::Primitive(PType::U8, _) => {
                    let mut scratch = [0u8; FL_CHUNK_SIZE];
                    unpack_primitive_chunks(&sliced, &mut scratch, ctx, |chunk| {
                        for &c in chunk {
                            f(row_idx, usize::from(c));
                            row_idx += 1;
                        }
                    })
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                }
                DType::Primitive(PType::U16, _) => {
                    let mut scratch = [0u16; FL_CHUNK_SIZE];
                    unpack_primitive_chunks(&sliced, &mut scratch, ctx, |chunk| {
                        for &c in chunk {
                            f(row_idx, usize::from(c));
                            row_idx += 1;
                        }
                    })
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                }
                DType::Primitive(PType::U32, _) => {
                    let mut scratch = [0u32; FL_CHUNK_SIZE];
                    unpack_primitive_chunks(&sliced, &mut scratch, ctx, |chunk| {
                        for &c in chunk {
                            f(row_idx, usize::try_from(c).unwrap_or(0));
                            row_idx += 1;
                        }
                    })
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                }
                DType::Primitive(PType::U64, _) => {
                    let mut scratch = [0u64; FL_CHUNK_SIZE];
                    unpack_primitive_chunks(&sliced, &mut scratch, ctx, |chunk| {
                        for &c in chunk {
                            f(row_idx, usize::try_from(c).unwrap_or(0));
                            row_idx += 1;
                        }
                    })
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                }
                _ => false,
            };
            if !handled {
                let prim = sliced
                    .execute::<PrimitiveArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                visit_prim_codes(&prim, 0, len, f);
            }
            Ok(())
        }
    }
}

/// Binary-searches strictly increasing `ends` (`u8`/`u16`/`u32`/`u64`) for the
/// physical run index containing `logical_idx`.
#[inline]
pub(crate) fn find_run_end_index(ends: &PrimitiveArray, logical_idx: usize) -> usize {
    match ends.ptype() {
        PType::U8 => ends
            .as_slice::<u8>()
            .partition_point(|&e| usize::from(e) <= logical_idx),
        PType::U16 => ends
            .as_slice::<u16>()
            .partition_point(|&e| usize::from(e) <= logical_idx),
        PType::U32 => ends
            .as_slice::<u32>()
            .partition_point(|&e| usize::try_from(e).unwrap_or(usize::MAX) <= logical_idx),
        PType::U64 => ends
            .as_slice::<u64>()
            .partition_point(|&e| usize::try_from(e).unwrap_or(usize::MAX) <= logical_idx),
        _ => 0,
    }
}

/// Visits runs overlapping logical window `[offset .. offset + len)` in `ends`,
/// invoking `f(run_idx, row_start, run_len)` for each non-empty run without
/// materializing a dense primitive array.
#[inline]
pub(crate) fn visit_run_ends(
    ends: &PrimitiveArray,
    offset: usize,
    len: usize,
    mut f: impl FnMut(usize, usize, usize),
) {
    if len == 0 || ends.is_empty() {
        return;
    }
    let window_end = offset + len;
    macro_rules! walk {
        ($slice:expr, $to_usize:expr) => {{
            let slice = $slice;
            let mut run_idx = slice.partition_point(|&e| ($to_usize)(e) <= offset);
            let mut pos = offset;
            while pos < window_end && run_idx < slice.len() {
                let run_end = ($to_usize)(slice[run_idx]).min(window_end);
                if run_end > pos {
                    f(run_idx, pos - offset, run_end - pos);
                    pos = run_end;
                }
                run_idx += 1;
            }
        }};
    }
    match ends.ptype() {
        PType::U8 => walk!(ends.as_slice::<u8>(), usize::from),
        PType::U16 => walk!(ends.as_slice::<u16>(), usize::from),
        PType::U32 => walk!(ends.as_slice::<u32>(), |e: u32| usize::try_from(e)
            .unwrap_or(usize::MAX)),
        PType::U64 => walk!(ends.as_slice::<u64>(), |e: u64| usize::try_from(e)
            .unwrap_or(usize::MAX)),
        _ => {}
    }
}

/// Visits canonical [`PrimitiveArray`] dictionary codes `codes[offset..offset + len]`.
#[inline]
fn visit_prim_codes(
    codes: &PrimitiveArray,
    offset: usize,
    len: usize,
    mut f: impl FnMut(usize, usize),
) {
    let end = offset + len;
    match codes.ptype() {
        PType::U8 => {
            for (r, &c) in codes.as_slice::<u8>()[offset..end].iter().enumerate() {
                f(r, usize::from(c));
            }
        }
        PType::U16 => {
            for (r, &c) in codes.as_slice::<u16>()[offset..end].iter().enumerate() {
                f(r, usize::from(c));
            }
        }
        PType::U32 => {
            for (r, &c) in codes.as_slice::<u32>()[offset..end].iter().enumerate() {
                f(r, usize::try_from(c).unwrap_or(0));
            }
        }
        PType::U64 => {
            for (r, &c) in codes.as_slice::<u64>()[offset..end].iter().enumerate() {
                f(r, usize::try_from(c).unwrap_or(0));
            }
        }
        _ => {
            for r in 0..len {
                f(r, read_prim_code(codes, offset + r));
            }
        }
    }
}

/// Reads dictionary code at `idx` from a canonical [`PrimitiveArray`] as `usize`.
#[inline]
pub(super) fn read_prim_code(codes: &PrimitiveArray, idx: usize) -> usize {
    match codes.ptype() {
        PType::U8 => usize::from(codes.as_slice::<u8>()[idx]),
        PType::U16 => usize::from(codes.as_slice::<u16>()[idx]),
        PType::U32 => usize::try_from(codes.as_slice::<u32>()[idx]).unwrap_or(0),
        PType::U64 => usize::try_from(codes.as_slice::<u64>()[idx]).unwrap_or(0),
        PType::I8 => usize::try_from(codes.as_slice::<i8>()[idx]).unwrap_or(0),
        PType::I16 => usize::try_from(codes.as_slice::<i16>()[idx]).unwrap_or(0),
        PType::I32 => usize::try_from(codes.as_slice::<i32>()[idx]).unwrap_or(0),
        PType::I64 => usize::try_from(codes.as_slice::<i64>()[idx]).unwrap_or(0),
        _ => 0,
    }
}

/// Checks whether row `row` of `col` is non-null without copying strings or
/// converting numeric types (used by `COUNT(col)` on any Arrow/Vortex type).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
#[inline]
pub(crate) fn col_is_valid_row(
    col: &VortexColumn,
    row: usize,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<bool> {
    match col {
        VortexColumn::Primitive {
            validity, offset, ..
        }
        | VortexColumn::PackedPrimitive {
            validity, offset, ..
        } => Ok(validity.value(*offset + row)),
        VortexColumn::RunEnd {
            ends,
            values_validity,
            offset,
            ..
        } => {
            if values_validity.all_true() {
                Ok(true)
            } else {
                let run_idx = find_run_end_index(ends, *offset + row);
                Ok(values_validity.value(run_idx))
            }
        }
        VortexColumn::Constant { scalar, .. } => Ok(!scalar.is_null()),
        VortexColumn::OnPair { array, offset, .. } => {
            let cached = scratch.get_or_decode_str(array)?;
            Ok(cached.is_valid(*offset + row))
        }
        VortexColumn::ArrowFallback { array, offset, .. } => Ok(!array.is_null(*offset + row)),
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted,
            offset,
            ..
        } => {
            let idx = *offset + row;
            if !codes_validity.value(idx) {
                return Ok(false);
            }
            let code = codes.read_at(idx, scratch.ctx)?;
            if let Some(comp) = compacted {
                let cid = comp.remap[code];
                if cid == COMPACT_NULL_ID {
                    return Ok(false);
                }
                let cached = scratch.get_or_decode_str(&comp.unique_values)?;
                return Ok(cached.is_valid(cid as usize));
            }
            if matches!(values.dtype(), DType::Utf8(_) | DType::Binary(_)) {
                let cached = scratch.get_or_decode_str(values)?;
                Ok(cached.is_valid(code))
            } else {
                let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
                Ok(cached.is_valid(code))
            }
        }
    }
}

/// Resolves row `row` of a string [`VortexColumn`] into `(GermanStr, hash)`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
#[inline]
pub(crate) fn read_str_col_row(
    col: &VortexColumn,
    row: usize,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<(GermanStr, u64)> {
    match col {
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted,
            offset,
            ..
        } => {
            let idx = *offset + row;
            if !codes_validity.value(idx) {
                return Ok((GermanStr::NULL, hash_opt_bytes(scratch.hasher, None)));
            }
            let code = codes.read_at(idx, scratch.ctx)?;
            let hasher = scratch.hasher;
            if let Some(comp) = compacted {
                let cid = comp.remap[code];
                if cid == COMPACT_NULL_ID {
                    return Ok((GermanStr::NULL, hash_opt_bytes(hasher, None)));
                }
                let cached = scratch.get_or_decode_str(&comp.unique_values)?;
                return Ok(cached.resolve(cid as usize, hasher));
            }
            let cached = scratch.get_or_decode_str(values)?;
            Ok(cached.resolve(code, hasher))
        }
        VortexColumn::OnPair { array, offset, .. } => {
            let hasher = scratch.hasher;
            let cached = scratch.get_or_decode_str(array)?;
            Ok(cached.resolve(*offset + row, hasher))
        }
        VortexColumn::Constant { scalar, .. } => {
            if scalar.is_null() {
                Ok((GermanStr::NULL, hash_opt_bytes(scratch.hasher, None)))
            } else if let Some(s) = scalar.as_utf8_opt().and_then(|u| u.value()) {
                let bytes = s.as_bytes();
                if !bytes.is_empty() {
                    scratch.shared_dicts.mark_non_compressed_seen();
                }
                Ok((
                    GermanStr::from_bytes_in_arena(bytes, scratch.arena),
                    hash_opt_bytes(scratch.hasher, Some(bytes)),
                ))
            } else if let Some(b) = scalar.as_binary_opt().and_then(|b| b.value()) {
                let bytes = b.as_slice();
                if !bytes.is_empty() {
                    scratch.shared_dicts.mark_non_compressed_seen();
                }
                Ok((
                    GermanStr::from_bytes_in_arena(bytes, scratch.arena),
                    hash_opt_bytes(scratch.hasher, Some(bytes)),
                ))
            } else {
                Ok((GermanStr::NULL, hash_opt_bytes(scratch.hasher, None)))
            }
        }
        VortexColumn::ArrowFallback { array, offset, .. } => {
            let opt = read_arrow_bytes(array.as_ref(), *offset + row);
            if opt.is_some_and(|b| !b.is_empty()) {
                scratch.shared_dicts.mark_non_compressed_seen();
            }
            Ok((
                GermanStr::from_opt_bytes_in_arena(opt, scratch.arena),
                hash_opt_bytes(scratch.hasher, opt),
            ))
        }
        VortexColumn::Primitive { .. }
        | VortexColumn::PackedPrimitive { .. }
        | VortexColumn::RunEnd { .. } => {
            Ok((GermanStr::NULL, hash_opt_bytes(scratch.hasher, None)))
        }
    }
}

/// Resolves an entire string [`VortexColumn`] segment into `(GermanStr, hash)`
/// pairs once per segment, hoisting dictionary lookup and `VortexColumn`
/// dispatch outside the row loop.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
pub(crate) fn resolve_str_segment(
    col: &VortexColumn,
    len: usize,
    scratch: &mut WorkerScratch<'_>,
    out: &mut Vec<(GermanStr, u64)>,
) -> DataFusionResult<()> {
    out.clear();
    out.reserve(len);
    match col {
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted,
            offset,
            ..
        } => {
            let off = *offset;
            if let Some(comp) = compacted {
                let remap = comp.remap.as_slice();
                if let Some(retained) = extract_retained_flat_dict(&comp.unique_values) {
                    let (dict_slot, _) = scratch
                        .shared_dicts
                        .get_or_decode_varbinview(&comp.unique_values, scratch.ctx)?;
                    if (dict_slot as usize) >= scratch.local_dicts.len() {
                        *scratch.local_dicts = scratch.shared_dicts.snapshot();
                    }
                    let flat = retained.flat();
                    let entry_hashes = retained.entry_hashes();
                    let hasher = scratch.hasher;
                    let null_h = hash_opt_bytes(hasher, None);
                    if codes_validity.all_true() {
                        visit_dict_codes(codes, off, len, scratch.ctx, |_, code| {
                            let cid = remap[code];
                            if cid == COMPACT_NULL_ID {
                                out.push((GermanStr::NULL, null_h));
                            } else {
                                let bytes = flat
                                    .get_bytes(cid)
                                    .expect("compacted code within FlatDict bounds");
                                let gs = GermanStr::from_dict_entry(bytes, dict_slot, cid);
                                let h = match entry_hashes {
                                    Some(hashes) => hashes[cid as usize],
                                    None => hash_opt_bytes(hasher, Some(bytes)),
                                };
                                out.push((gs, h));
                            }
                        })?;
                    } else {
                        visit_dict_codes(codes, off, len, scratch.ctx, |r, code| {
                            if codes_validity.value(off + r) {
                                let cid = remap[code];
                                if cid == COMPACT_NULL_ID {
                                    out.push((GermanStr::NULL, null_h));
                                } else {
                                    let bytes = flat
                                        .get_bytes(cid)
                                        .expect("compacted code within FlatDict bounds");
                                    let gs = GermanStr::from_dict_entry(bytes, dict_slot, cid);
                                    let h = match entry_hashes {
                                        Some(hashes) => hashes[cid as usize],
                                        None => hash_opt_bytes(hasher, Some(bytes)),
                                    };
                                    out.push((gs, h));
                                }
                            } else {
                                out.push((GermanStr::NULL, null_h));
                            }
                        })?;
                    }
                    return Ok(());
                }
                let (cached, ctx, hasher) =
                    scratch.get_or_decode_str_with_ctx(&comp.unique_values)?;
                let null_h = hash_opt_bytes(hasher, None);
                if codes_validity.all_true() {
                    visit_dict_codes(codes, off, len, ctx, |_, code| {
                        let cid = remap[code];
                        if cid == COMPACT_NULL_ID {
                            out.push((GermanStr::NULL, null_h));
                        } else {
                            out.push(cached.resolve(cid as usize, hasher));
                        }
                    })?;
                } else {
                    visit_dict_codes(codes, off, len, ctx, |r, code| {
                        if codes_validity.value(off + r) {
                            let cid = remap[code];
                            if cid == COMPACT_NULL_ID {
                                out.push((GermanStr::NULL, null_h));
                            } else {
                                out.push(cached.resolve(cid as usize, hasher));
                            }
                        } else {
                            out.push((GermanStr::NULL, null_h));
                        }
                    })?;
                }
                return Ok(());
            }
            // Already-decoded `RetainedFlatDict`: `would_full_decompress == false`.
            // Borrow bytes/offsets directly and retain the owner in `shared_dicts`
            // without sparse `HashMap`/`take()`/arena copies or per-entry lazy tables,
            // reusing cached `FlatDict::entry_hashes()` when cache-resident.
            if let Some(retained) = extract_retained_flat_dict_any(values) {
                return resolve_retained_flat_dict_segment(
                    codes,
                    codes_validity,
                    values,
                    &retained,
                    (off, len),
                    scratch,
                    out,
                );
            }
            // Sparse post-filter fast path (e.g. Q22/Q21 `WHERE Title LIKE ...`):
            // when the dictionary is not yet cached and we would otherwise
            // decompress all ~24K entries for a tiny filtered slice, `take()`
            // only the unique active codes and copy them into `scratch.arena`.
            let would_full_decompress = !scratch.shared_dicts.allow_compressed()
                || values.as_opt::<vortex_onpair::OnPair>().is_none();
            if len > 0
                && len.saturating_mul(4) < values.len()
                && would_full_decompress
                && !scratch.dict_cache.contains_str(values)
                && !scratch.shared_dicts.contains(values)?
            {
                return resolve_sparse_str_dict_segment(
                    codes,
                    codes_validity,
                    values,
                    off,
                    len,
                    scratch,
                    out,
                );
            }
            let (cached, ctx, hasher) = scratch.get_or_decode_str_with_ctx(values)?;
            let null_h = hash_opt_bytes(hasher, None);
            if codes_validity.all_true() {
                visit_dict_codes(codes, off, len, ctx, |_, code| {
                    out.push(cached.resolve(code, hasher));
                })?;
            } else {
                visit_dict_codes(codes, off, len, ctx, |r, code| {
                    if codes_validity.value(off + r) {
                        out.push(cached.resolve(code, hasher));
                    } else {
                        out.push((GermanStr::NULL, null_h));
                    }
                })?;
            }
        }
        VortexColumn::OnPair { array, offset, .. } => {
            let hasher = scratch.hasher;
            let cached = scratch.get_or_decode_str(array)?;
            let off = *offset;
            for r in 0..len {
                out.push(cached.resolve(off + r, hasher));
            }
        }
        VortexColumn::Constant { .. } => {
            let pair = read_str_col_row(col, 0, scratch)?;
            out.resize(len, pair);
        }
        VortexColumn::ArrowFallback { array, offset, .. } => {
            let arr = array.as_ref();
            let mut saw_non_empty = false;
            for r in 0..len {
                let opt = read_arrow_bytes(arr, *offset + r);
                if opt.is_some_and(|b| !b.is_empty()) {
                    saw_non_empty = true;
                }
                out.push((
                    GermanStr::from_opt_bytes_in_arena(opt, scratch.arena),
                    hash_opt_bytes(scratch.hasher, opt),
                ));
            }
            if saw_non_empty {
                scratch.shared_dicts.mark_non_compressed_seen();
            }
        }
        VortexColumn::Primitive { .. }
        | VortexColumn::PackedPrimitive { .. }
        | VortexColumn::RunEnd { .. } => {
            let null_h = hash_opt_bytes(scratch.hasher, None);
            out.resize(len, (GermanStr::NULL, null_h));
        }
    }
    Ok(())
}

/// Resolves an already-decoded [`RetainedFlatDict`] segment in O(1) per row
/// without sparse `HashMap`/`take()`/arena copying or per-entry lazy tables,
/// retaining the dictionary owner in `scratch.shared_dicts` and reusing cached
/// [`RetainedFlatDict::entry_hashes`] when available.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if registering the dictionary or unpacking
/// FastLanes codes fails.
fn resolve_retained_flat_dict_segment(
    codes: &DictCodes,
    codes_validity: &Mask,
    values: &VortexArrayRef,
    retained: &RetainedFlatDict,
    (offset, len): (usize, usize),
    scratch: &mut WorkerScratch<'_>,
    out: &mut Vec<(GermanStr, u64)>,
) -> DataFusionResult<()> {
    let (dict_slot, _) = scratch
        .shared_dicts
        .get_or_decode_varbinview(values, scratch.ctx)?;
    if (dict_slot as usize) >= scratch.local_dicts.len() {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }
    let entry_hashes = retained.entry_hashes();
    let hasher = scratch.hasher;
    let null_h = hash_opt_bytes(hasher, None);
    if codes_validity.all_true() {
        visit_dict_codes(codes, offset, len, scratch.ctx, |_, code| {
            let c32 = u32::try_from(code).expect("dict code fits in u32");
            match retained.get_bytes(c32) {
                Some(bytes) => {
                    let gs = GermanStr::from_dict_entry(bytes, dict_slot, c32);
                    let h = match entry_hashes {
                        Some(hashes) => hashes[code],
                        None => hash_opt_bytes(hasher, Some(bytes)),
                    };
                    out.push((gs, h));
                }
                None => out.push((GermanStr::NULL, null_h)),
            }
        })?;
    } else {
        visit_dict_codes(codes, offset, len, scratch.ctx, |r, code| {
            if codes_validity.value(offset + r) {
                let c32 = u32::try_from(code).expect("dict code fits in u32");
                match retained.get_bytes(c32) {
                    Some(bytes) => {
                        let gs = GermanStr::from_dict_entry(bytes, dict_slot, c32);
                        let h = match entry_hashes {
                            Some(hashes) => hashes[code],
                            None => hash_opt_bytes(hasher, Some(bytes)),
                        };
                        out.push((gs, h));
                    }
                    None => out.push((GermanStr::NULL, null_h)),
                }
            } else {
                out.push((GermanStr::NULL, null_h));
            }
        })?;
    }
    Ok(())
}

/// Decompresses ONLY the unique active dictionary codes referenced by a sparse
/// filtered `VortexColumn::Dict` segment (`len * 4 < values.len()`) via
/// `values.take(unique_codes)`, copying the few decoded strings into
/// `scratch.arena` instead of decompressing the entire dictionary.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if FastLanes code unpacking, Vortex `take`,
/// or `VarBinViewArray` execution fails.
fn resolve_sparse_str_dict_segment(
    codes: &DictCodes,
    codes_validity: &Mask,
    values: &VortexArrayRef,
    offset: usize,
    len: usize,
    scratch: &mut WorkerScratch<'_>,
    out: &mut Vec<(GermanStr, u64)>,
) -> DataFusionResult<()> {
    #[cfg(test)]
    SPARSE_STR_DICT_TAKE_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let null_h = hash_opt_bytes(scratch.hasher, None);
    let mut row_to_unique: Vec<u32> = Vec::with_capacity(len);
    let mut unique_codes: Vec<u32> = Vec::with_capacity(len.min(256));
    let mut code_to_unique: std::collections::HashMap<u32, u32> =
        std::collections::HashMap::with_capacity(len.min(256));

    if codes_validity.all_true() {
        visit_dict_codes(codes, offset, len, scratch.ctx, |_, code| {
            let c32 = u32::try_from(code).expect("dict code fits in u32");
            let uidx = *code_to_unique.entry(c32).or_insert_with(|| {
                let next = u32::try_from(unique_codes.len()).expect("unique codes fit in u32");
                unique_codes.push(c32);
                next
            });
            row_to_unique.push(uidx);
        })?;
    } else {
        visit_dict_codes(codes, offset, len, scratch.ctx, |r, code| {
            if codes_validity.value(offset + r) {
                let c32 = u32::try_from(code).expect("dict code fits in u32");
                let uidx = *code_to_unique.entry(c32).or_insert_with(|| {
                    let next = u32::try_from(unique_codes.len()).expect("unique codes fit in u32");
                    unique_codes.push(c32);
                    next
                });
                row_to_unique.push(uidx);
            } else {
                row_to_unique.push(u32::MAX);
            }
        })?;
    }

    let temp_res = datafusion::execution::memory_pool::MemoryConsumer::new(
        "VortexAggregateExec::sparse_dict_take",
    )
    .register(scratch.shared_dicts.memory_pool());
    let index_bytes = row_to_unique
        .capacity()
        .saturating_mul(size_of::<u32>())
        .saturating_add(unique_codes.capacity().saturating_mul(size_of::<u32>()))
        .saturating_add(
            code_to_unique
                .capacity()
                .saturating_mul(size_of::<(u32, u32)>()),
        );
    temp_res.try_grow(index_bytes)?;

    if unique_codes.is_empty() {
        out.resize(len, (GermanStr::NULL, null_h));
        return Ok(());
    }

    let indices = PrimitiveArray::new(
        vortex::buffer::Buffer::from(unique_codes),
        vortex::array::validity::Validity::NonNullable,
    )
    .into_array();
    let taken = values
        .take(indices)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute::<VarBinViewArray>(scratch.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let taken_validity = taken
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(taken.len(), scratch.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let taken_bytes = varbinview_allocated_bytes(&taken, &taken_validity)
        .saturating_add(taken.len().saturating_mul(size_of::<(GermanStr, u64)>()));
    temp_res.try_grow(taken_bytes)?;

    let mut resolved_unique: Vec<(GermanStr, u64)> = Vec::with_capacity(taken.len());
    let mut saw_non_empty = false;
    for ui in 0..taken.len() {
        if taken_validity.value(ui) {
            let bytes = varbinview_bytes_at(&taken, ui);
            if !bytes.is_empty() {
                saw_non_empty = true;
            }
            resolved_unique.push((
                GermanStr::from_bytes_in_arena(bytes, scratch.arena),
                hash_opt_bytes(scratch.hasher, Some(bytes)),
            ));
        } else {
            resolved_unique.push((GermanStr::NULL, null_h));
        }
    }
    if saw_non_empty {
        scratch.shared_dicts.mark_non_compressed_seen();
    }

    for &uidx in &row_to_unique {
        if uidx == u32::MAX {
            out.push((GermanStr::NULL, null_h));
        } else {
            out.push(resolved_unique[uidx as usize]);
        }
    }
    Ok(())
}

/// Static codec unifying typed scalar row access and unsigned/float segment
/// resolution without virtual dispatch or per-row allocation.
trait ScalarSegmentCodec: Copy {
    /// Zero sentinel written for SQL `NULL` positions in resolved value buffers.
    const ZERO: Self;

    /// Reads one entry from a canonical Vortex [`PrimitiveArray`].
    fn read_prim(array: &PrimitiveArray, idx: usize) -> Option<Self>;

    /// Reads one entry from a cached primitive dictionary.
    fn read_dict(dict: &CachedPrimDict, code: usize) -> Option<Self>;

    /// Extracts a typed value from a Vortex [`Scalar`].
    fn read_scalar(scalar: &Scalar) -> Option<Self>;

    /// Extracts a typed value from an Arrow fallback array.
    fn read_arrow(array: &dyn arrow::array::Array, idx: usize) -> Option<Self>;

    /// Resolves a contiguous slice of a canonical Vortex [`PrimitiveArray`]
    /// into `out_vals` (and `out_valid` when nulls are present), hoisting
    /// `PType` dispatch outside the row loop.
    ///
    /// # Panics
    ///
    /// Panics if `off + len` exceeds `array.len()` or `validity.len()`.
    fn resolve_prim_slice(
        array: &PrimitiveArray,
        validity: &Mask,
        off: usize,
        len: usize,
        out_vals: &mut Vec<Self>,
        out_valid: &mut Vec<u8>,
    ) -> bool {
        if validity.all_true() {
            for r in 0..len {
                out_vals.push(Self::read_prim(array, off + r).unwrap_or(Self::ZERO));
            }
            false
        } else {
            out_valid.reserve(len);
            let mut any_null = false;
            for r in 0..len {
                if validity.value(off + r) {
                    out_vals.push(Self::read_prim(array, off + r).unwrap_or(Self::ZERO));
                    out_valid.push(1);
                } else {
                    out_vals.push(Self::ZERO);
                    out_valid.push(0);
                    any_null = true;
                }
            }
            any_null
        }
    }

    /// Resolves a contiguous slice of an Arrow fallback array into `out_vals`
    /// (and `out_valid` when nulls are present), hoisting type downcast
    /// outside the row loop.
    ///
    /// # Panics
    ///
    /// Panics if `off + len` exceeds `array.len()`.
    fn resolve_arrow_slice(
        array: &dyn arrow::array::Array,
        off: usize,
        len: usize,
        out_vals: &mut Vec<Self>,
        out_valid: &mut Vec<u8>,
    ) -> bool {
        if array.null_count() == 0 {
            for r in 0..len {
                out_vals.push(Self::read_arrow(array, off + r).unwrap_or(Self::ZERO));
            }
            false
        } else {
            out_valid.reserve(len);
            let mut any_null = false;
            for r in 0..len {
                if let Some(v) = Self::read_arrow(array, off + r) {
                    out_vals.push(v);
                    out_valid.push(1);
                } else {
                    out_vals.push(Self::ZERO);
                    out_valid.push(0);
                    any_null = true;
                }
            }
            any_null
        }
    }
}

impl ScalarSegmentCodec for i64 {
    const ZERO: Self = 0;

    #[inline]
    fn read_prim(array: &PrimitiveArray, idx: usize) -> Option<Self> {
        read_prim_i64(array, idx)
    }

    #[inline]
    fn read_dict(dict: &CachedPrimDict, code: usize) -> Option<Self> {
        dict.get_i64(code)
    }

    #[inline]
    fn read_scalar(scalar: &Scalar) -> Option<Self> {
        scalar_as_i64(scalar)
    }

    #[inline]
    fn read_arrow(array: &dyn arrow::array::Array, idx: usize) -> Option<Self> {
        read_arrow_i64(array, idx)
    }
}

impl ScalarSegmentCodec for u64 {
    const ZERO: Self = 0;

    #[inline]
    fn read_prim(array: &PrimitiveArray, idx: usize) -> Option<Self> {
        read_prim_u64(array, idx)
    }

    #[inline]
    fn read_dict(dict: &CachedPrimDict, code: usize) -> Option<Self> {
        dict.get_u64(code)
    }

    #[inline]
    fn read_scalar(scalar: &Scalar) -> Option<Self> {
        scalar_as_u64(scalar)
    }

    #[inline]
    fn read_arrow(array: &dyn arrow::array::Array, idx: usize) -> Option<Self> {
        read_arrow_u64(array, idx)
    }

    fn resolve_prim_slice(
        array: &PrimitiveArray,
        validity: &Mask,
        off: usize,
        len: usize,
        out_vals: &mut Vec<Self>,
        out_valid: &mut Vec<u8>,
    ) -> bool {
        macro_rules! resolve_slice {
            ($slice:expr, $conv:expr) => {{
                let vals = &$slice[off..off + len];
                if validity.all_true() {
                    out_vals.extend(vals.iter().map(|&v| ($conv)(v)));
                    false
                } else {
                    out_valid.reserve(len);
                    let mut any_null = false;
                    for (r, &v) in vals.iter().enumerate() {
                        if validity.value(off + r) {
                            out_vals.push(($conv)(v));
                            out_valid.push(1);
                        } else {
                            out_vals.push(0);
                            out_valid.push(0);
                            any_null = true;
                        }
                    }
                    any_null
                }
            }};
        }
        match array.ptype() {
            PType::U8 => resolve_slice!(array.as_slice::<u8>(), u64::from),
            PType::U16 => resolve_slice!(array.as_slice::<u16>(), u64::from),
            PType::U32 => resolve_slice!(array.as_slice::<u32>(), u64::from),
            PType::U64 => {
                let vals = &array.as_slice::<u64>()[off..off + len];
                if validity.all_true() {
                    out_vals.extend_from_slice(vals);
                    false
                } else {
                    resolve_slice!(array.as_slice::<u64>(), |v: u64| v)
                }
            }
            PType::I8 => {
                resolve_slice!(array.as_slice::<i8>(), |v: i8| i64::from(v).cast_unsigned())
            }
            PType::I16 => resolve_slice!(array.as_slice::<i16>(), |v: i16| i64::from(v)
                .cast_unsigned()),
            PType::I32 => resolve_slice!(array.as_slice::<i32>(), |v: i32| i64::from(v)
                .cast_unsigned()),
            PType::I64 => resolve_slice!(array.as_slice::<i64>(), i64::cast_unsigned),
            _ => {
                out_vals.resize(out_vals.len() + len, 0);
                if validity.all_true() {
                    false
                } else {
                    out_valid.reserve(len);
                    let mut any_null = false;
                    for r in 0..len {
                        let valid = validity.value(off + r);
                        out_valid.push(u8::from(valid));
                        any_null |= !valid;
                    }
                    any_null
                }
            }
        }
    }

    fn resolve_arrow_slice(
        array: &dyn arrow::array::Array,
        off: usize,
        len: usize,
        out_vals: &mut Vec<Self>,
        out_valid: &mut Vec<u8>,
    ) -> bool {
        let no_nulls = array.null_count() == 0;
        macro_rules! resolve_arrow {
            ($arr_ty:ty, $conv:expr) => {{
                if let Some(typed) = array.as_any().downcast_ref::<$arr_ty>() {
                    let vals = &typed.values()[off..off + len];
                    if no_nulls {
                        out_vals.extend(vals.iter().map(|&v| ($conv)(v)));
                        return false;
                    }
                    out_valid.reserve(len);
                    let mut any_null = false;
                    for (r, &v) in vals.iter().enumerate() {
                        if typed.is_valid(off + r) {
                            out_vals.push(($conv)(v));
                            out_valid.push(1);
                        } else {
                            out_vals.push(0);
                            out_valid.push(0);
                            any_null = true;
                        }
                    }
                    return any_null;
                }
            }};
        }
        match array.data_type() {
            DataType::UInt8 => resolve_arrow!(UInt8Array, u64::from),
            DataType::UInt16 => resolve_arrow!(UInt16Array, u64::from),
            DataType::UInt32 => resolve_arrow!(UInt32Array, u64::from),
            DataType::UInt64 => {
                if let Some(typed) = array.as_any().downcast_ref::<UInt64Array>()
                    && no_nulls
                {
                    out_vals.extend_from_slice(&typed.values()[off..off + len]);
                    return false;
                }
                resolve_arrow!(UInt64Array, |v: u64| v);
            }
            DataType::Int8 => resolve_arrow!(Int8Array, |v: i8| i64::from(v).cast_unsigned()),
            DataType::Int16 => resolve_arrow!(Int16Array, |v: i16| i64::from(v).cast_unsigned()),
            DataType::Int32 => resolve_arrow!(Int32Array, |v: i32| i64::from(v).cast_unsigned()),
            DataType::Int64 => resolve_arrow!(Int64Array, i64::cast_unsigned),
            _ => {}
        }
        if no_nulls {
            for r in 0..len {
                out_vals.push(read_arrow_u64(array, off + r).unwrap_or(0));
            }
            false
        } else {
            out_valid.reserve(len);
            let mut any_null = false;
            for r in 0..len {
                if let Some(v) = read_arrow_u64(array, off + r) {
                    out_vals.push(v);
                    out_valid.push(1);
                } else {
                    out_vals.push(0);
                    out_valid.push(0);
                    any_null = true;
                }
            }
            any_null
        }
    }
}

impl ScalarSegmentCodec for f64 {
    const ZERO: Self = 0.0;

    #[inline]
    fn read_prim(array: &PrimitiveArray, idx: usize) -> Option<Self> {
        read_prim_f64(array, idx)
    }

    #[inline]
    fn read_dict(dict: &CachedPrimDict, code: usize) -> Option<Self> {
        dict.get_f64(code)
    }

    #[inline]
    fn read_scalar(scalar: &Scalar) -> Option<Self> {
        scalar_as_f64(scalar)
    }

    #[inline]
    fn read_arrow(array: &dyn arrow::array::Array, idx: usize) -> Option<Self> {
        read_arrow_f64(array, idx)
    }

    fn resolve_prim_slice(
        array: &PrimitiveArray,
        validity: &Mask,
        off: usize,
        len: usize,
        out_vals: &mut Vec<Self>,
        out_valid: &mut Vec<u8>,
    ) -> bool {
        macro_rules! resolve_slice {
            ($slice:expr, $conv:expr) => {{
                let vals = &$slice[off..off + len];
                if validity.all_true() {
                    out_vals.extend(vals.iter().map(|&v| ($conv)(v)));
                    false
                } else {
                    out_valid.reserve(len);
                    let mut any_null = false;
                    for (r, &v) in vals.iter().enumerate() {
                        if validity.value(off + r) {
                            out_vals.push(($conv)(v));
                            out_valid.push(1);
                        } else {
                            out_vals.push(0.0);
                            out_valid.push(0);
                            any_null = true;
                        }
                    }
                    any_null
                }
            }};
        }
        match array.ptype() {
            PType::F64 => {
                let vals = &array.as_slice::<f64>()[off..off + len];
                if validity.all_true() {
                    out_vals.extend_from_slice(vals);
                    false
                } else {
                    resolve_slice!(array.as_slice::<f64>(), |v: f64| v)
                }
            }
            PType::F32 => resolve_slice!(array.as_slice::<f32>(), f64::from),
            PType::I8 => resolve_slice!(array.as_slice::<i8>(), f64::from),
            PType::I16 => resolve_slice!(array.as_slice::<i16>(), f64::from),
            PType::I32 => resolve_slice!(array.as_slice::<i32>(), f64::from),
            PType::I64 => resolve_slice!(array.as_slice::<i64>(), |v: i64| v as f64),
            PType::U8 => resolve_slice!(array.as_slice::<u8>(), f64::from),
            PType::U16 => resolve_slice!(array.as_slice::<u16>(), f64::from),
            PType::U32 => resolve_slice!(array.as_slice::<u32>(), f64::from),
            PType::U64 => resolve_slice!(array.as_slice::<u64>(), |v: u64| v as f64),
            PType::F16 => {
                if validity.all_true() {
                    for r in 0..len {
                        out_vals.push(read_prim_f64(array, off + r).unwrap_or(0.0));
                    }
                    false
                } else {
                    out_valid.reserve(len);
                    let mut any_null = false;
                    for r in 0..len {
                        if validity.value(off + r) {
                            out_vals.push(read_prim_f64(array, off + r).unwrap_or(0.0));
                            out_valid.push(1);
                        } else {
                            out_vals.push(0.0);
                            out_valid.push(0);
                            any_null = true;
                        }
                    }
                    any_null
                }
            }
        }
    }

    fn resolve_arrow_slice(
        array: &dyn arrow::array::Array,
        off: usize,
        len: usize,
        out_vals: &mut Vec<Self>,
        out_valid: &mut Vec<u8>,
    ) -> bool {
        let no_nulls = array.null_count() == 0;
        macro_rules! resolve_arrow {
            ($arr_ty:ty, $conv:expr) => {{
                if let Some(typed) = array.as_any().downcast_ref::<$arr_ty>() {
                    let vals = &typed.values()[off..off + len];
                    if no_nulls {
                        out_vals.extend(vals.iter().map(|&v| ($conv)(v)));
                        return false;
                    }
                    out_valid.reserve(len);
                    let mut any_null = false;
                    for (r, &v) in vals.iter().enumerate() {
                        if typed.is_valid(off + r) {
                            out_vals.push(($conv)(v));
                            out_valid.push(1);
                        } else {
                            out_vals.push(0.0);
                            out_valid.push(0);
                            any_null = true;
                        }
                    }
                    return any_null;
                }
            }};
        }
        match array.data_type() {
            DataType::Float64 => {
                if let Some(typed) = array.as_any().downcast_ref::<Float64Array>()
                    && no_nulls
                {
                    out_vals.extend_from_slice(&typed.values()[off..off + len]);
                    return false;
                }
                resolve_arrow!(Float64Array, |v: f64| v);
            }
            DataType::Float32 => resolve_arrow!(Float32Array, f64::from),
            DataType::Int8 => resolve_arrow!(Int8Array, f64::from),
            DataType::Int16 => resolve_arrow!(Int16Array, f64::from),
            DataType::Int32 => resolve_arrow!(Int32Array, f64::from),
            DataType::Int64 => resolve_arrow!(Int64Array, |v: i64| v as f64),
            DataType::UInt8 => resolve_arrow!(UInt8Array, f64::from),
            DataType::UInt16 => resolve_arrow!(UInt16Array, f64::from),
            DataType::UInt32 => resolve_arrow!(UInt32Array, f64::from),
            DataType::UInt64 => resolve_arrow!(UInt64Array, |v: u64| v as f64),
            _ => {}
        }
        if no_nulls {
            for r in 0..len {
                out_vals.push(read_arrow_f64(array, off + r).unwrap_or(0.0));
            }
            false
        } else {
            out_valid.reserve(len);
            let mut any_null = false;
            for r in 0..len {
                if let Some(v) = read_arrow_f64(array, off + r) {
                    out_vals.push(v);
                    out_valid.push(1);
                } else {
                    out_vals.push(0.0);
                    out_valid.push(0);
                    any_null = true;
                }
            }
            any_null
        }
    }
}

/// Shared representation traversal for reading a single typed scalar row from
/// any [`VortexColumn`] variant.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
#[inline]
fn read_typed_col_row<T: ScalarSegmentCodec>(
    col: &VortexColumn,
    row: usize,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<T>> {
    match col {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            let idx = *offset + row;
            Ok(validity
                .value(idx)
                .then(|| T::read_prim(array, idx))
                .flatten())
        }
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            ..
        } => {
            let idx = *offset + row;
            if !validity.value(idx) {
                return Ok(None);
            }
            let prim = array
                .slice(idx..idx + 1)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
                .execute::<PrimitiveArray>(ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            Ok(T::read_prim(&prim, 0))
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            ..
        } => {
            let run_idx = find_run_end_index(ends, *offset + row);
            Ok(values_validity
                .value(run_idx)
                .then(|| T::read_prim(values, run_idx))
                .flatten())
        }
        VortexColumn::Constant { scalar, .. } => Ok(T::read_scalar(scalar)),
        VortexColumn::OnPair { .. } => Ok(None),
        VortexColumn::ArrowFallback { array, offset, .. } => {
            Ok(T::read_arrow(array.as_ref(), *offset + row))
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let idx = *offset + row;
            if !codes_validity.value(idx) {
                return Ok(None);
            }
            let code = codes.read_at(idx, ctx)?;
            Ok(T::read_dict(
                dict_cache.get_or_decode_prim(values, ctx)?,
                code,
            ))
        }
    }
}

/// Reads row `row` of an integer/temporal [`VortexColumn`] as `Option<i64>`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
#[inline]
pub(crate) fn read_i64_col_row(
    col: &VortexColumn,
    row: usize,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<i64>> {
    read_typed_col_row::<i64>(col, row, dict_cache, ctx)
}

/// Reads row `row` of an unsigned integer [`VortexColumn`] as `Option<u64>`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
#[inline]
pub(crate) fn read_u64_col_row(
    col: &VortexColumn,
    row: usize,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<u64>> {
    read_typed_col_row::<u64>(col, row, dict_cache, ctx)
}

/// Reads row `row` of a numeric [`VortexColumn`] as `Option<f64>`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
#[inline]
pub(crate) fn read_f64_col_row(
    col: &VortexColumn,
    row: usize,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<f64>> {
    read_typed_col_row::<f64>(col, row, dict_cache, ctx)
}

/// Downcasts an Arrow array to `$ty` and applies `$f` to `arr.value($idx)`.
macro_rules! downcast_prim {
    ($array:expr, $idx:expr, $ty:ty, $f:expr) => {
        $array
            .as_any()
            .downcast_ref::<$ty>()
            .map(|a| ($f)(a.value($idx)))
    };
}

/// Resolves an entire numeric [`VortexColumn`] segment into `out_vals` (`i64`)
/// and `out_valid` (`u8` `0`/`1`, populated only when `has_nulls == true`),
/// hoisting `VortexColumn` dispatch and `DictValuesCache::get_or_decode_prim`
/// outside the row loop.
///
/// Returns `Ok(has_nulls)`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
pub(crate) fn resolve_i64_segment(
    col: &VortexColumn,
    len: usize,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
    out_vals: &mut Vec<i64>,
    out_valid: &mut Vec<u8>,
) -> DataFusionResult<bool> {
    out_vals.clear();
    out_valid.clear();
    out_vals.reserve(len);
    match col {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            let off = *offset;
            macro_rules! resolve_prim_i64 {
                ($slice:expr, $conv:expr) => {{
                    let vals = &$slice[off..off + len];
                    if validity.all_true() {
                        out_vals.extend(vals.iter().map(|&v| ($conv)(v)));
                        Ok(false)
                    } else {
                        out_valid.reserve(len);
                        let mut any_null = false;
                        for (r, &v) in vals.iter().enumerate() {
                            if validity.value(off + r) {
                                out_vals.push(($conv)(v));
                                out_valid.push(1);
                            } else {
                                out_vals.push(0);
                                out_valid.push(0);
                                any_null = true;
                            }
                        }
                        Ok(any_null)
                    }
                }};
            }
            match array.ptype() {
                PType::I8 => resolve_prim_i64!(array.as_slice::<i8>(), i64::from),
                PType::I16 => resolve_prim_i64!(array.as_slice::<i16>(), i64::from),
                PType::I32 => resolve_prim_i64!(array.as_slice::<i32>(), i64::from),
                PType::I64 => {
                    if validity.all_true() {
                        out_vals.extend_from_slice(&array.as_slice::<i64>()[off..off + len]);
                        Ok(false)
                    } else {
                        resolve_prim_i64!(array.as_slice::<i64>(), |v: i64| v)
                    }
                }
                PType::U8 => resolve_prim_i64!(array.as_slice::<u8>(), i64::from),
                PType::U16 => resolve_prim_i64!(array.as_slice::<u16>(), i64::from),
                PType::U32 => resolve_prim_i64!(array.as_slice::<u32>(), i64::from),
                PType::U64 => resolve_prim_i64!(array.as_slice::<u64>(), u64::cast_signed),
                _ => {
                    out_vals.resize(len, 0);
                    if validity.all_true() {
                        Ok(false)
                    } else {
                        out_valid.reserve(len);
                        let mut any_null = false;
                        for r in 0..len {
                            let valid = validity.value(off + r);
                            out_valid.push(u8::from(valid));
                            any_null |= !valid;
                        }
                        Ok(any_null)
                    }
                }
            }
        }
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            ..
        } => {
            let off = *offset;
            let sliced = if off == 0 && len == array.len() {
                array.clone()
            } else {
                array
                    .slice(off..off + len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let all_valid = validity.all_true();
            let mut any_null = false;
            if !all_valid {
                out_valid.reserve(len);
            }
            macro_rules! unpack_i64 {
                ($ty:ty, $conv:expr) => {{
                    let mut scratch = [<$ty>::default(); FL_CHUNK_SIZE];
                    let mut row_idx = 0usize;
                    unpack_primitive_chunks(&sliced, &mut scratch, ctx, |chunk| {
                        if all_valid {
                            for &v in chunk {
                                out_vals.push(($conv)(v));
                            }
                        } else {
                            for &v in chunk {
                                if validity.value(off + row_idx) {
                                    out_vals.push(($conv)(v));
                                    out_valid.push(1);
                                } else {
                                    out_vals.push(0);
                                    out_valid.push(0);
                                    any_null = true;
                                }
                                row_idx += 1;
                            }
                        }
                    })
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                }};
            }
            let handled = match sliced.dtype() {
                DType::Primitive(PType::I8, _) => unpack_i64!(i8, i64::from),
                DType::Primitive(PType::I16, _) => unpack_i64!(i16, i64::from),
                DType::Primitive(PType::I32, _) => unpack_i64!(i32, i64::from),
                DType::Primitive(PType::I64, _) => unpack_i64!(i64, |v: i64| v),
                DType::Primitive(PType::U8, _) => unpack_i64!(u8, i64::from),
                DType::Primitive(PType::U16, _) => unpack_i64!(u16, i64::from),
                DType::Primitive(PType::U32, _) => unpack_i64!(u32, i64::from),
                DType::Primitive(PType::U64, _) => unpack_i64!(u64, u64::cast_signed),
                _ => false,
            };
            if handled {
                Ok(any_null)
            } else {
                let prim = sliced
                    .execute::<PrimitiveArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                if all_valid {
                    for r in 0..len {
                        out_vals.push(i64::read_prim(&prim, r).unwrap_or(0));
                    }
                    Ok(false)
                } else {
                    for r in 0..len {
                        if validity.value(off + r) {
                            out_vals.push(i64::read_prim(&prim, r).unwrap_or(0));
                            out_valid.push(1);
                        } else {
                            out_vals.push(0);
                            out_valid.push(0);
                            any_null = true;
                        }
                    }
                    Ok(any_null)
                }
            }
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let off = *offset;
            let cached = dict_cache.get_or_decode_prim(values, ctx)?;
            macro_rules! resolve_dict_i64 {
                ($dvals:expr, $conv:expr) => {{
                    if codes_validity.all_true() && cached.validity.all_true() {
                        visit_dict_codes(codes, off, len, ctx, |_, code| {
                            out_vals.push(($conv)($dvals[code]));
                        })?;
                        Ok(false)
                    } else {
                        out_valid.reserve(len);
                        let mut any_null = false;
                        visit_dict_codes(codes, off, len, ctx, |r, code| {
                            if codes_validity.value(off + r) && cached.validity.value(code) {
                                out_vals.push(($conv)($dvals[code]));
                                out_valid.push(1);
                            } else {
                                out_vals.push(0);
                                out_valid.push(0);
                                any_null = true;
                            }
                        })?;
                        Ok(any_null)
                    }
                }};
            }
            match cached.values.ptype() {
                PType::I8 => resolve_dict_i64!(cached.values.as_slice::<i8>(), i64::from),
                PType::I16 => resolve_dict_i64!(cached.values.as_slice::<i16>(), i64::from),
                PType::I32 => resolve_dict_i64!(cached.values.as_slice::<i32>(), i64::from),
                PType::I64 => resolve_dict_i64!(cached.values.as_slice::<i64>(), |v: i64| v),
                PType::U8 => resolve_dict_i64!(cached.values.as_slice::<u8>(), i64::from),
                PType::U16 => resolve_dict_i64!(cached.values.as_slice::<u16>(), i64::from),
                PType::U32 => resolve_dict_i64!(cached.values.as_slice::<u32>(), i64::from),
                PType::U64 => resolve_dict_i64!(cached.values.as_slice::<u64>(), u64::cast_signed),
                _ => {
                    out_vals.resize(len, 0);
                    out_valid.resize(len, 0);
                    Ok(len > 0)
                }
            }
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            ..
        } => {
            let off = *offset;
            let all_valid = values_validity.all_true();
            macro_rules! resolve_ree_i64 {
                ($slice:expr, $conv:expr) => {{
                    let vals = $slice;
                    if all_valid {
                        visit_run_ends(ends, off, len, |run_idx, _, run_len| {
                            out_vals.resize(out_vals.len() + run_len, ($conv)(vals[run_idx]));
                        });
                        Ok(false)
                    } else {
                        out_valid.reserve(len);
                        let mut any_null = false;
                        visit_run_ends(ends, off, len, |run_idx, _, run_len| {
                            if values_validity.value(run_idx) {
                                out_vals.resize(out_vals.len() + run_len, ($conv)(vals[run_idx]));
                                out_valid.resize(out_valid.len() + run_len, 1);
                            } else {
                                out_vals.resize(out_vals.len() + run_len, 0);
                                out_valid.resize(out_valid.len() + run_len, 0);
                                any_null = true;
                            }
                        });
                        Ok(any_null)
                    }
                }};
            }
            match values.ptype() {
                PType::I8 => resolve_ree_i64!(values.as_slice::<i8>(), i64::from),
                PType::I16 => resolve_ree_i64!(values.as_slice::<i16>(), i64::from),
                PType::I32 => resolve_ree_i64!(values.as_slice::<i32>(), i64::from),
                PType::I64 => resolve_ree_i64!(values.as_slice::<i64>(), |v: i64| v),
                PType::U8 => resolve_ree_i64!(values.as_slice::<u8>(), i64::from),
                PType::U16 => resolve_ree_i64!(values.as_slice::<u16>(), i64::from),
                PType::U32 => resolve_ree_i64!(values.as_slice::<u32>(), i64::from),
                PType::U64 => resolve_ree_i64!(values.as_slice::<u64>(), u64::cast_signed),
                _ => {
                    out_vals.resize(len, 0);
                    out_valid.resize(len, 0);
                    Ok(len > 0)
                }
            }
        }
        VortexColumn::Constant { scalar, .. } => {
            if let Some(v) = scalar_as_i64(scalar) {
                out_vals.resize(len, v);
                Ok(false)
            } else {
                out_vals.resize(len, 0);
                out_valid.resize(len, 0);
                Ok(len > 0)
            }
        }
        VortexColumn::OnPair { .. } => {
            out_vals.resize(len, 0);
            out_valid.resize(len, 0);
            Ok(len > 0)
        }
        VortexColumn::ArrowFallback { array, offset, .. } => {
            let off = *offset;
            let arr = array.as_ref();
            let no_nulls = arr.null_count() == 0;
            macro_rules! resolve_arrow_i64 {
                ($arr_ty:ty, $conv:expr) => {{
                    if let Some(typed) = arr.as_any().downcast_ref::<$arr_ty>() {
                        let vals = &typed.values()[off..off + len];
                        if no_nulls {
                            out_vals.extend(vals.iter().map(|&v| ($conv)(v)));
                            return Ok(false);
                        }
                        out_valid.reserve(len);
                        let mut any_null = false;
                        for (r, &v) in vals.iter().enumerate() {
                            if typed.is_valid(off + r) {
                                out_vals.push(($conv)(v));
                                out_valid.push(1);
                            } else {
                                out_vals.push(0);
                                out_valid.push(0);
                                any_null = true;
                            }
                        }
                        return Ok(any_null);
                    }
                }};
            }
            match arr.data_type() {
                DataType::Int8 => resolve_arrow_i64!(Int8Array, i64::from),
                DataType::Int16 => resolve_arrow_i64!(Int16Array, i64::from),
                DataType::Int32 => resolve_arrow_i64!(Int32Array, i64::from),
                DataType::Int64 => {
                    if let Some(typed) = arr.as_any().downcast_ref::<Int64Array>()
                        && no_nulls
                    {
                        out_vals.extend_from_slice(&typed.values()[off..off + len]);
                        return Ok(false);
                    }
                    resolve_arrow_i64!(Int64Array, |v: i64| v);
                }
                DataType::UInt8 => resolve_arrow_i64!(UInt8Array, i64::from),
                DataType::UInt16 => resolve_arrow_i64!(UInt16Array, i64::from),
                DataType::UInt32 => resolve_arrow_i64!(UInt32Array, i64::from),
                DataType::UInt64 => resolve_arrow_i64!(UInt64Array, u64::cast_signed),
                DataType::Date32 => resolve_arrow_i64!(Date32Array, i64::from),
                DataType::Date64 => resolve_arrow_i64!(Date64Array, |v: i64| v),
                DataType::Timestamp(arrow::datatypes::TimeUnit::Second, _) => {
                    resolve_arrow_i64!(TimestampSecondArray, |v: i64| v);
                }
                DataType::Timestamp(arrow::datatypes::TimeUnit::Millisecond, _) => {
                    resolve_arrow_i64!(TimestampMillisecondArray, |v: i64| v);
                }
                DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, _) => {
                    resolve_arrow_i64!(TimestampMicrosecondArray, |v: i64| v);
                }
                DataType::Timestamp(arrow::datatypes::TimeUnit::Nanosecond, _) => {
                    resolve_arrow_i64!(TimestampNanosecondArray, |v: i64| v);
                }
                _ => {}
            }
            if no_nulls {
                for r in 0..len {
                    out_vals.push(read_arrow_i64(arr, off + r).unwrap_or(0));
                }
                Ok(false)
            } else {
                out_valid.reserve(len);
                let mut any_null = false;
                for r in 0..len {
                    if let Some(v) = read_arrow_i64(arr, off + r) {
                        out_vals.push(v);
                        out_valid.push(1);
                    } else {
                        out_vals.push(0);
                        out_valid.push(0);
                        any_null = true;
                    }
                }
                Ok(any_null)
            }
        }
    }
}

/// Shared segment resolver for unsigned (`u64`) and floating-point (`f64`)
/// columns, hoisting `VortexColumn` dispatch and dictionary decoding outside
/// the row loop.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
fn resolve_typed_prim_segment<T: ScalarSegmentCodec>(
    col: &VortexColumn,
    len: usize,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
    out_vals: &mut Vec<T>,
    out_valid: &mut Vec<u8>,
) -> DataFusionResult<bool> {
    out_vals.clear();
    out_valid.clear();
    out_vals.reserve(len);
    match col {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => Ok(T::resolve_prim_slice(
            array, validity, *offset, len, out_vals, out_valid,
        )),
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            ..
        } => {
            let off = *offset;
            let sliced = if off == 0 && len == array.len() {
                array.clone()
            } else {
                array
                    .slice(off..off + len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let prim = sliced
                .execute::<PrimitiveArray>(ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            if validity.all_true() {
                for r in 0..len {
                    out_vals.push(T::read_prim(&prim, r).unwrap_or(T::ZERO));
                }
                Ok(false)
            } else {
                out_valid.reserve(len);
                let mut any_null = false;
                for r in 0..len {
                    if validity.value(off + r) {
                        out_vals.push(T::read_prim(&prim, r).unwrap_or(T::ZERO));
                        out_valid.push(1);
                    } else {
                        out_vals.push(T::ZERO);
                        out_valid.push(0);
                        any_null = true;
                    }
                }
                Ok(any_null)
            }
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let off = *offset;
            let cached = dict_cache.get_or_decode_prim(values, ctx)?;
            if codes_validity.all_true() && cached.validity.all_true() {
                visit_dict_codes(codes, off, len, ctx, |_, code| {
                    out_vals.push(T::read_prim(&cached.values, code).unwrap_or(T::ZERO));
                })?;
                Ok(false)
            } else {
                out_valid.reserve(len);
                let mut any_null = false;
                visit_dict_codes(codes, off, len, ctx, |r, code| {
                    if codes_validity.value(off + r)
                        && let Some(v) = T::read_dict(cached, code)
                    {
                        out_vals.push(v);
                        out_valid.push(1);
                    } else {
                        out_vals.push(T::ZERO);
                        out_valid.push(0);
                        any_null = true;
                    }
                })?;
                Ok(any_null)
            }
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            ..
        } => {
            let off = *offset;
            if values_validity.all_true() {
                visit_run_ends(ends, off, len, |run_idx, _, run_len| {
                    let v = T::read_prim(values, run_idx).unwrap_or(T::ZERO);
                    out_vals.resize(out_vals.len() + run_len, v);
                });
                Ok(false)
            } else {
                out_valid.reserve(len);
                let mut any_null = false;
                visit_run_ends(ends, off, len, |run_idx, _, run_len| {
                    if values_validity.value(run_idx) {
                        let v = T::read_prim(values, run_idx).unwrap_or(T::ZERO);
                        out_vals.resize(out_vals.len() + run_len, v);
                        out_valid.resize(out_valid.len() + run_len, 1);
                    } else {
                        out_vals.resize(out_vals.len() + run_len, T::ZERO);
                        out_valid.resize(out_valid.len() + run_len, 0);
                        any_null = true;
                    }
                });
                Ok(any_null)
            }
        }
        VortexColumn::Constant { scalar, .. } => {
            if let Some(v) = T::read_scalar(scalar) {
                out_vals.resize(len, v);
                Ok(false)
            } else {
                out_vals.resize(len, T::ZERO);
                out_valid.resize(len, 0);
                Ok(len > 0)
            }
        }
        VortexColumn::OnPair { .. } => {
            out_vals.resize(len, T::ZERO);
            out_valid.resize(len, 0);
            Ok(len > 0)
        }
        VortexColumn::ArrowFallback { array, offset, .. } => Ok(T::resolve_arrow_slice(
            array.as_ref(),
            *offset,
            len,
            out_vals,
            out_valid,
        )),
    }
}

/// Resolves an entire unsigned numeric [`VortexColumn`] segment into `out_vals` (`u64`)
/// and `out_valid` (`u8` `0`/`1`, populated only when `has_nulls == true`), hoisting
/// `VortexColumn` dispatch and `DictValuesCache::get_or_decode_prim` outside the row loop.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
pub(crate) fn resolve_u64_segment(
    col: &VortexColumn,
    len: usize,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
    out_vals: &mut Vec<u64>,
    out_valid: &mut Vec<u8>,
) -> DataFusionResult<bool> {
    resolve_typed_prim_segment::<u64>(col, len, dict_cache, ctx, out_vals, out_valid)
}

/// Resolves an entire floating-point [`VortexColumn`] segment into `out_vals` (`f64`)
/// and `out_valid` (`u8` `0`/`1`, populated only when `has_nulls == true`), hoisting
/// `VortexColumn` dispatch and `DictValuesCache::get_or_decode_prim` outside the row loop.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
pub(crate) fn resolve_f64_segment(
    col: &VortexColumn,
    len: usize,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
    out_vals: &mut Vec<f64>,
    out_valid: &mut Vec<u8>,
) -> DataFusionResult<bool> {
    resolve_typed_prim_segment::<f64>(col, len, dict_cache, ctx, out_vals, out_valid)
}

/// Resolves validity flags (`0` = null, `1` = valid) for an entire [`VortexColumn`]
/// segment, hoisting dictionary lookup outside the row loop.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails.
pub(crate) fn resolve_valid_segment(
    col: &VortexColumn,
    len: usize,
    scratch: &mut WorkerScratch<'_>,
    out_valid: &mut Vec<u8>,
) -> DataFusionResult<()> {
    out_valid.clear();
    out_valid.reserve(len);
    match col {
        VortexColumn::Primitive {
            validity, offset, ..
        }
        | VortexColumn::PackedPrimitive {
            validity, offset, ..
        } => {
            let off = *offset;
            if validity.all_true() {
                out_valid.resize(len, 1);
            } else {
                for r in 0..len {
                    out_valid.push(u8::from(validity.value(off + r)));
                }
            }
        }
        VortexColumn::RunEnd {
            ends,
            values_validity,
            offset,
            ..
        } => {
            if values_validity.all_true() {
                out_valid.resize(len, 1);
            } else {
                visit_run_ends(ends, *offset, len, |run_idx, _, run_len| {
                    let b = u8::from(values_validity.value(run_idx));
                    out_valid.resize(out_valid.len() + run_len, b);
                });
            }
        }
        VortexColumn::Constant { scalar, .. } => {
            out_valid.resize(len, u8::from(!scalar.is_null()));
        }
        VortexColumn::OnPair { array, offset, .. } => {
            let cached = scratch.get_or_decode_str(array)?;
            let off = *offset;
            if cached.validity.all_true() {
                out_valid.resize(len, 1);
            } else {
                for r in 0..len {
                    out_valid.push(u8::from(cached.is_valid(off + r)));
                }
            }
        }
        VortexColumn::ArrowFallback { array, offset, .. } => {
            let off = *offset;
            if array.null_count() == 0 {
                out_valid.resize(len, 1);
            } else {
                for r in 0..len {
                    out_valid.push(u8::from(!array.is_null(off + r)));
                }
            }
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted,
            offset,
            ..
        } => {
            let off = *offset;
            if let Some(comp) = compacted {
                let remap = comp.remap.as_slice();
                if codes_validity.all_true() {
                    visit_dict_codes(codes, off, len, scratch.ctx, |_, code| {
                        out_valid.push(u8::from(remap[code] != COMPACT_NULL_ID));
                    })?;
                } else {
                    visit_dict_codes(codes, off, len, scratch.ctx, |r, code| {
                        let ok = codes_validity.value(off + r) && remap[code] != COMPACT_NULL_ID;
                        out_valid.push(u8::from(ok));
                    })?;
                }
            } else if matches!(values.dtype(), DType::Utf8(_) | DType::Binary(_)) {
                let (cached, ctx, _) = scratch.get_or_decode_str_with_ctx(values)?;
                if codes_validity.all_true() && cached.validity.all_true() {
                    out_valid.resize(len, 1);
                } else {
                    visit_dict_codes(codes, off, len, ctx, |r, code| {
                        let ok = codes_validity.value(off + r) && cached.is_valid(code);
                        out_valid.push(u8::from(ok));
                    })?;
                }
            } else {
                let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
                if codes_validity.all_true() && cached.validity.all_true() {
                    out_valid.resize(len, 1);
                } else {
                    visit_dict_codes(codes, off, len, scratch.ctx, |r, code| {
                        let ok = codes_validity.value(off + r) && cached.is_valid(code);
                        out_valid.push(u8::from(ok));
                    })?;
                }
            }
        }
    }
    Ok(())
}

/// Reads element `idx` of a Vortex [`PrimitiveArray`] as signed `Option<i64>`.
#[inline]
pub(super) fn read_prim_i64(array: &PrimitiveArray, idx: usize) -> Option<i64> {
    match array.ptype() {
        PType::I8 => Some(i64::from(array.as_slice::<i8>()[idx])),
        PType::I16 => Some(i64::from(array.as_slice::<i16>()[idx])),
        PType::I32 => Some(i64::from(array.as_slice::<i32>()[idx])),
        PType::I64 => Some(array.as_slice::<i64>()[idx]),
        PType::U8 => Some(i64::from(array.as_slice::<u8>()[idx])),
        PType::U16 => Some(i64::from(array.as_slice::<u16>()[idx])),
        PType::U32 => Some(i64::from(array.as_slice::<u32>()[idx])),
        PType::U64 => Some(array.as_slice::<u64>()[idx].cast_signed()),
        _ => None,
    }
}

/// Reads element `idx` of a Vortex [`PrimitiveArray`] as unsigned `Option<u64>`.
#[inline]
pub(super) fn read_prim_u64(array: &PrimitiveArray, idx: usize) -> Option<u64> {
    match array.ptype() {
        PType::U8 => Some(u64::from(array.as_slice::<u8>()[idx])),
        PType::U16 => Some(u64::from(array.as_slice::<u16>()[idx])),
        PType::U32 => Some(u64::from(array.as_slice::<u32>()[idx])),
        PType::U64 => Some(array.as_slice::<u64>()[idx]),
        _ => read_prim_i64(array, idx).map(i64::cast_unsigned),
    }
}

/// Reads element `idx` of a Vortex [`PrimitiveArray`] as `Option<f64>`.
#[inline]
pub(super) fn read_prim_f64(array: &PrimitiveArray, idx: usize) -> Option<f64> {
    match array.ptype() {
        PType::I8 => Some(f64::from(array.as_slice::<i8>()[idx])),
        PType::I16 => Some(f64::from(array.as_slice::<i16>()[idx])),
        PType::I32 => Some(f64::from(array.as_slice::<i32>()[idx])),
        PType::I64 => Some(array.as_slice::<i64>()[idx] as f64),
        PType::U8 => Some(f64::from(array.as_slice::<u8>()[idx])),
        PType::U16 => Some(f64::from(array.as_slice::<u16>()[idx])),
        PType::U32 => Some(f64::from(array.as_slice::<u32>()[idx])),
        PType::U64 => Some(array.as_slice::<u64>()[idx] as f64),
        PType::F32 => Some(f64::from(array.as_slice::<f32>()[idx])),
        PType::F64 => Some(array.as_slice::<f64>()[idx]),
        PType::F16 => None,
    }
}

/// Extracts a signed `i64` from a Vortex [`Scalar`] (unwrapping extension scalars).
#[inline]
fn scalar_as_i64(scalar: &Scalar) -> Option<i64> {
    if scalar.is_null() {
        return None;
    }
    scalar.as_primitive_opt()?.as_::<i64>()
}

/// Extracts an unsigned `u64` from a Vortex [`Scalar`] (unwrapping extension scalars).
#[inline]
fn scalar_as_u64(scalar: &Scalar) -> Option<u64> {
    if scalar.is_null() {
        return None;
    }
    scalar.as_primitive_opt()?.as_::<u64>()
}

/// Extracts an `f64` from a Vortex [`Scalar`] (unwrapping extension scalars).
#[inline]
fn scalar_as_f64(scalar: &Scalar) -> Option<f64> {
    if scalar.is_null() {
        return None;
    }
    let p = scalar.as_primitive_opt()?;
    p.as_::<f64>()
        .or_else(|| p.as_::<u64>().map(|v| v as f64))
        .or_else(|| p.as_::<i64>().map(|v| v as f64))
}

/// Reads element `idx` of an Arrow [`arrow::array::Array`] as signed `Option<i64>`.
#[inline]
pub(super) fn read_arrow_i64(array: &dyn arrow::array::Array, idx: usize) -> Option<i64> {
    if array.is_null(idx) {
        return None;
    }
    match array.data_type() {
        DataType::Int8 => downcast_prim!(array, idx, Int8Array, i64::from),
        DataType::Int16 => downcast_prim!(array, idx, Int16Array, i64::from),
        DataType::Int32 => downcast_prim!(array, idx, Int32Array, i64::from),
        DataType::Int64 => downcast_prim!(array, idx, Int64Array, |v| v),
        DataType::UInt8 => downcast_prim!(array, idx, UInt8Array, i64::from),
        DataType::UInt16 => downcast_prim!(array, idx, UInt16Array, i64::from),
        DataType::UInt32 => downcast_prim!(array, idx, UInt32Array, i64::from),
        DataType::UInt64 => downcast_prim!(array, idx, UInt64Array, u64::cast_signed),
        DataType::Date32 => downcast_prim!(array, idx, Date32Array, i64::from),
        DataType::Date64 => downcast_prim!(array, idx, Date64Array, |v| v),
        DataType::Timestamp(arrow::datatypes::TimeUnit::Second, _) => {
            downcast_prim!(array, idx, TimestampSecondArray, |v| v)
        }
        DataType::Timestamp(arrow::datatypes::TimeUnit::Millisecond, _) => {
            downcast_prim!(array, idx, TimestampMillisecondArray, |v| v)
        }
        DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, _) => {
            downcast_prim!(array, idx, TimestampMicrosecondArray, |v| v)
        }
        DataType::Timestamp(arrow::datatypes::TimeUnit::Nanosecond, _) => {
            downcast_prim!(array, idx, TimestampNanosecondArray, |v| v)
        }
        _ => None,
    }
}

/// Reads element `idx` of an Arrow [`Array`] as unsigned `Option<u64>`.
#[inline]
fn read_arrow_u64(array: &dyn arrow::array::Array, idx: usize) -> Option<u64> {
    if array.is_null(idx) {
        return None;
    }
    match array.data_type() {
        DataType::UInt8 => downcast_prim!(array, idx, UInt8Array, u64::from),
        DataType::UInt16 => downcast_prim!(array, idx, UInt16Array, u64::from),
        DataType::UInt32 => downcast_prim!(array, idx, UInt32Array, u64::from),
        DataType::UInt64 => downcast_prim!(array, idx, UInt64Array, |v| v),
        _ => read_arrow_i64(array, idx).map(i64::cast_unsigned),
    }
}

/// Reads element `idx` of an Arrow [`Array`] as `Option<f64>`.
#[inline]
fn read_arrow_f64(array: &dyn arrow::array::Array, idx: usize) -> Option<f64> {
    if array.is_null(idx) {
        return None;
    }
    match array.data_type() {
        DataType::Float32 => downcast_prim!(array, idx, Float32Array, f64::from),
        DataType::Float64 => downcast_prim!(array, idx, Float64Array, |v| v),
        DataType::UInt64 => downcast_prim!(array, idx, UInt64Array, |v| v as f64),
        _ => read_arrow_i64(array, idx).map(|v| v as f64),
    }
}

/// Reads an optional byte slice from an Arrow string or binary array at `idx`.
#[inline]
pub(crate) fn read_arrow_bytes(array: &dyn arrow::array::Array, idx: usize) -> Option<&[u8]> {
    if array.is_null(idx) {
        return None;
    }
    if let Some(a) = array.as_any().downcast_ref::<StringViewArray>() {
        Some(a.value(idx).as_bytes())
    } else if let Some(a) = array.as_any().downcast_ref::<StringArray>() {
        Some(a.value(idx).as_bytes())
    } else if let Some(a) = array.as_any().downcast_ref::<LargeStringArray>() {
        Some(a.value(idx).as_bytes())
    } else if let Some(a) = array.as_any().downcast_ref::<arrow::array::BinaryArray>() {
        Some(a.value(idx))
    } else if let Some(a) = array.as_any().downcast_ref::<LargeBinaryArray>() {
        Some(a.value(idx))
    } else if let Some(a) = array
        .as_any()
        .downcast_ref::<arrow::array::BinaryViewArray>()
    {
        Some(a.value(idx))
    } else {
        None
    }
}

#[cfg(test)]
mod flat_dict_read_tests {
    use std::sync::Arc;

    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use uuid::Uuid;
    use vortex::VortexSessionDefault as _;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::dtype::{DType, Nullability};
    use vortex::mask::Mask;
    use vortex::session::VortexSession;
    use wyrd_spec::DataTenantId;

    use super::{resolve_str_segment, sparse_str_dict_take_calls};
    use crate::oracle::vortex_engine::german_str::{
        BYTE_HASHER_SEED, SharedBorrowedDictRegistry, StrArena, StrStore, hash_opt_bytes,
    };
    use crate::oracle::vortex_engine::vector::{
        DictCodes, DictValuesCache, VortexColumn, WorkerScratch,
    };
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity, RetainedFlatDict,
        varbin_array_from_retained_flat_dict,
    };

    /// Verifies that `resolve_str_segment` recognizes an already-decoded
    /// `RetainedFlatDict` BEFORE sparse decompression (`would_full_decompress == false`),
    /// never invokes `take(...).execute::<VarBinViewArray>()`, copies zero bytes
    /// into `scratch.arena`, and reuses cached `FlatDict::entry_hashes()`.
    #[test]
    fn retained_flat_dict_skips_sparse_take_and_reuses_entry_hashes() {
        let dict_len = 4_096usize;
        let mut offsets = Vec::with_capacity(dict_len + 1);
        let mut bytes = Vec::new();
        offsets.push(0u32);
        for i in 0..dict_len {
            let s = format!("https://domain-{:03}.example.com/path/{i:06}", i % 64);
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(u32::try_from(bytes.len()).expect("offset fits in u32"));
        }
        let flat = FlatDict {
            offsets: vortex::buffer::Buffer::from(offsets),
            bytes,
            is_sorted: false,
            empty_code: None,
            is_binary: false,
        };
        let cache = ImmutableFileCache::new(64 * 1024 * 1024, None);
        let key = FlatDictKey {
            tenant_id: DataTenantId::new(Uuid::now_v7()).expect("valid tenant id"),
            object: ObjectIdentity::from_path("test/flat_dict_read.vortex", None),
            col_id: 0,
            dict_slice_id: 1,
        };
        let est_bytes = flat.retained_bytes();
        let CacheOutcome::Cached(entry) = cache
            .get_or_insert_flat_dict(key, est_bytes, || Ok::<_, ()>(flat.clone()))
            .expect("cache admits flat dict")
        else {
            panic!("expected cached FlatDict");
        };
        let expected_hashes = entry.entry_hashes();
        let retained = RetainedFlatDict::Cached(Arc::clone(&entry));
        let values =
            varbin_array_from_retained_flat_dict(retained, DType::Utf8(Nullability::NonNullable));

        // Sparse segment: 32 rows out of 4,096 dict entries (`len * 4 < values.len()`).
        let codes_vec: Vec<u32> = (0..32u32).map(|r| (r * 97) % 4_096).collect();
        let col = VortexColumn::Dict {
            codes: DictCodes::Primitive(PrimitiveArray::from_iter(codes_vec.clone())),
            codes_validity: Mask::new_true(codes_vec.len()),
            values: values.clone(),
            compacted: None,
            offset: 0,
            len: codes_vec.len(),
        };

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let shared_dicts = SharedBorrowedDictRegistry::new(&pool, false);
        let mut dict_cache = DictValuesCache::default();
        let mut local_dicts = Vec::new();
        let mut arena = StrArena::default();
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let session = VortexSession::default();
        let mut vx_ctx = session.create_execution_ctx();
        let mut out = Vec::new();

        let takes_before = sparse_str_dict_take_calls();
        {
            let mut scratch = WorkerScratch {
                dict_cache: &mut dict_cache,
                shared_dicts: &shared_dicts,
                shared_eval: None,
                local_dicts: &mut local_dicts,
                arena: &mut arena,
                hasher: &hasher,
                ctx: &mut vx_ctx,
            };
            resolve_str_segment(&col, codes_vec.len(), &mut scratch, &mut out)
                .expect("resolve retained flat dict segment");
        }
        let takes_after = sparse_str_dict_take_calls();

        assert_eq!(
            takes_after, takes_before,
            "retained FlatDict must NOT invoke sparse take(...).execute::<VarBinViewArray>()"
        );
        assert_eq!(
            arena.allocated_bytes(),
            0,
            "retained FlatDict must borrow strings zero-copy without copying into scratch.arena"
        );
        assert!(
            shared_dicts.contains(&values).expect("registry lock"),
            "retained FlatDict owner must be registered in shared_dicts"
        );
        assert_eq!(out.len(), codes_vec.len());

        let store = StrStore::single(&local_dicts, arena.as_slice());
        for (r, &(gs, h)) in out.iter().enumerate() {
            let code = codes_vec[r];
            let expected_bytes = flat.get_bytes(code).expect("valid code");
            assert!(
                gs.is_dict_ref(),
                "long FlatDict string (> 12B) must remain a zero-copy dict ref"
            );
            store.with_bytes(gs, |opt| {
                assert_eq!(opt, Some(expected_bytes));
            });
            assert_eq!(h, expected_hashes[code as usize]);
            assert_eq!(h, hash_opt_bytes(&hasher, Some(expected_bytes)));
        }
    }

    #[test]
    fn resolve_arrow_dict_entry_covers_all_eight_integer_key_types_and_nulls() {
        use arrow::array::{
            Array, DictionaryArray, PrimitiveArray as ArrowPrimitiveArray, StringArray,
        };
        use arrow::datatypes::{
            ArrowDictionaryKeyType, DataType, Int8Type, Int16Type, Int32Type, Int64Type, UInt8Type,
            UInt16Type, UInt32Type, UInt64Type,
        };

        fn check_key_type<K: ArrowDictionaryKeyType>()
        where
            K::Native: TryFrom<usize>,
            <K::Native as TryFrom<usize>>::Error: std::fmt::Debug,
        {
            let values: Arc<dyn Array> =
                Arc::new(StringArray::from(vec!["alpha", "beta", "gamma"]));
            let k0 = K::Native::try_from(0).expect("0 fits");
            let k2 = K::Native::try_from(2).expect("2 fits");
            let keys = ArrowPrimitiveArray::<K>::from_iter([Some(k2), None, Some(k0)]);
            let dict = DictionaryArray::<K>::try_new(keys, values).expect("dict");

            let (vals0, idx0) = super::resolve_arrow_dict_entry(&dict, 0).expect("row 0");
            assert_eq!(idx0, Some(2));
            assert_eq!(
                vals0
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("str")
                    .value(2),
                "gamma"
            );

            let (vals1, idx1) = super::resolve_arrow_dict_entry(&dict, 1).expect("row 1 null");
            assert_eq!(idx1, None);
            assert_eq!(vals1.data_type(), &DataType::Utf8);

            let (_vals2, idx2) = super::resolve_arrow_dict_entry(&dict, 2).expect("row 2");
            assert_eq!(idx2, Some(0));
        }

        check_key_type::<Int8Type>();
        check_key_type::<Int16Type>();
        check_key_type::<Int32Type>();
        check_key_type::<Int64Type>();
        check_key_type::<UInt8Type>();
        check_key_type::<UInt16Type>();
        check_key_type::<UInt32Type>();
        check_key_type::<UInt64Type>();

        // Non-dictionary array must return an execution error.
        let plain = StringArray::from(vec!["plain"]);
        assert!(super::resolve_arrow_dict_entry(&plain, 0).is_err());
    }
}
