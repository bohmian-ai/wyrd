//! Ingestion kernels for fixed-width keys and fixed keys paired with a string.

use super::super::key_layout::FixedKeyCol;
use super::{
    AccSlot, AggKind, Arc, BorrowedDict, CompactFixed64StrKey, DataFusionResult, DecodedSegment,
    DenseU32Mode, DenseU32Table, DictCodes, FixedIntKey, FixedKeySchema, GermanStr, GroupKey,
    HashedGermanStr, IngestSwwcRunStage, LocalByteHasher, MemoryPool, RowSelection, STR_NULL_HASH,
    ScatterSpec, SegmentScratchBufs, StrArena, StrStore, VortexColumn, WorkerKeyState,
    WorkerScratch, extract_retained_flat_dict_any, hash_opt_bytes, mix_u64, mix_u128,
    update_direct_aggs_slice, visit_dict_codes,
};

/// Attempts zero-copy extraction of single-column non-null primitive `u32`
/// keys directly into `out`, bypassing `pack_segment_u128_with_nulls`.
///
/// Streams FastLanes [`VortexColumn::PackedPrimitive`] columns directly into
/// `out` via 1,024-element L1 stack buffers with zero heap allocation.
///
/// Returns `Ok(true)` when `out` was populated directly (`out.len() == seg.len`).
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if slicing or FastLanes
/// chunk unpacking fails.
fn try_extract_u32_keys_direct(
    schema: &FixedKeySchema,
    seg: &DecodedSegment,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut Vec<u32>,
) -> DataFusionResult<bool> {
    if schema.cols.len() != 1 || schema.cols[0].null_bit.is_some() {
        return Ok(false);
    }
    match &seg.columns[schema.cols[0].proj_col] {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            if !validity.all_true() {
                return Ok(false);
            }
            Ok(extract_u32_primitive_slice(array, *offset, seg.len, out))
        }
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            ..
        } => {
            if !validity.all_true() {
                return Ok(false);
            }
            extract_u32_packed_slice(array, *offset, seg.len, ctx, out)
        }
        _ => Ok(false),
    }
}

/// Copies a non-null [`vortex::array::arrays::PrimitiveArray`] slice `[off..off + len]`
/// of `<= 32`-bit integers directly into `out` as raw `u32` bit patterns.
fn extract_u32_primitive_slice(
    array: &vortex::array::arrays::PrimitiveArray,
    off: usize,
    len: usize,
    out: &mut Vec<u32>,
) -> bool {
    let end = off + len;
    out.clear();
    out.reserve(len);
    match array.ptype() {
        vortex::dtype::PType::I32 => {
            out.extend(
                array.as_slice::<i32>()[off..end]
                    .iter()
                    .map(|&v| v.cast_unsigned()),
            );
            true
        }
        vortex::dtype::PType::U32 => {
            out.extend_from_slice(&array.as_slice::<u32>()[off..end]);
            true
        }
        vortex::dtype::PType::I16 => {
            out.extend(
                array.as_slice::<i16>()[off..end]
                    .iter()
                    .map(|&v| u32::from(v.cast_unsigned())),
            );
            true
        }
        vortex::dtype::PType::U16 => {
            out.extend(
                array.as_slice::<u16>()[off..end]
                    .iter()
                    .map(|&v| u32::from(v)),
            );
            true
        }
        vortex::dtype::PType::I8 => {
            out.extend(
                array.as_slice::<i8>()[off..end]
                    .iter()
                    .map(|&v| u32::from(v.cast_unsigned())),
            );
            true
        }
        vortex::dtype::PType::U8 => {
            out.extend(
                array.as_slice::<u8>()[off..end]
                    .iter()
                    .map(|&v| u32::from(v)),
            );
            true
        }
        _ => false,
    }
}

/// Streams a non-null FastLanes [`VortexColumn::PackedPrimitive`] slice
/// `[off..off + len]` of `<= 32`-bit integers directly into `out`.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if slicing or FastLanes
/// chunk unpacking fails.
fn extract_u32_packed_slice(
    array: &vortex::array::ArrayRef,
    off: usize,
    len: usize,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut Vec<u32>,
) -> DataFusionResult<bool> {
    let sliced = if off == 0 && len == array.len() {
        array.clone()
    } else {
        array
            .slice(off..off + len)
            .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
    };
    out.clear();
    out.reserve(len);
    macro_rules! stream_u32 {
        ($ty:ty, $conv:expr) => {{
            let mut scratch = [<$ty>::default(); vortex::encodings::fastlanes::FL_CHUNK_SIZE];
            vortex::encodings::fastlanes::unpack_primitive_chunks(
                &sliced,
                &mut scratch,
                ctx,
                |chunk| {
                    for &v in chunk {
                        out.push(($conv)(v));
                    }
                },
            )
            .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
        }};
    }
    let handled = match sliced.dtype() {
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I32, _) => {
            stream_u32!(i32, i32::cast_unsigned)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U32, _) => {
            stream_u32!(u32, |v: u32| v)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I16, _) => {
            stream_u32!(i16, |v: i16| u32::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U16, _) => {
            stream_u32!(u16, u32::from)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I8, _) => {
            stream_u32!(i8, |v: i8| u32::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U8, _) => {
            stream_u32!(u8, u32::from)
        }
        _ => false,
    };
    Ok(handled)
}

/// Canonicalizes an `f32` value (`-0.0` -> `+0.0`, NaN -> canonical NaN) into
/// low 32 bits of a `u64` for packed fixed-key hashing and equality.
#[inline]
fn canon_f32_bits(v: f32) -> u64 {
    let bits = if v == 0.0 {
        0.0f32.to_bits()
    } else if v.is_nan() {
        f32::NAN.to_bits()
    } else {
        v.to_bits()
    };
    u64::from(bits)
}

/// Canonicalizes an `f64` value (`-0.0` -> `+0.0`, NaN -> canonical NaN) into
/// 64 raw bits for packed fixed-key hashing and equality.
#[inline]
fn canon_f64_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else if v.is_nan() {
        f64::NAN.to_bits()
    } else {
        v.to_bits()
    }
}

/// Returns `true` when every column in `schema` has a directly packable
/// [`VortexColumn::Primitive`] or FastLanes [`VortexColumn::PackedPrimitive`]
/// representation in `seg`.
fn can_pack_u64_keys_direct(schema: &FixedKeySchema, seg: &DecodedSegment) -> bool {
    schema.cols.iter().all(|col| {
        if matches!(col.data_type, arrow::datatypes::DataType::Boolean) {
            return false;
        }
        match &seg.columns[col.proj_col] {
            VortexColumn::Primitive { array, .. } => matches!(
                array.ptype(),
                vortex::dtype::PType::I8
                    | vortex::dtype::PType::U8
                    | vortex::dtype::PType::I16
                    | vortex::dtype::PType::U16
                    | vortex::dtype::PType::I32
                    | vortex::dtype::PType::U32
                    | vortex::dtype::PType::I64
                    | vortex::dtype::PType::U64
                    | vortex::dtype::PType::F32
                    | vortex::dtype::PType::F64
            ),
            VortexColumn::PackedPrimitive { array, .. } => matches!(
                array.dtype(),
                vortex::dtype::DType::Primitive(
                    vortex::dtype::PType::I8
                        | vortex::dtype::PType::U8
                        | vortex::dtype::PType::I16
                        | vortex::dtype::PType::U16
                        | vortex::dtype::PType::I32
                        | vortex::dtype::PType::U32
                        | vortex::dtype::PType::I64
                        | vortex::dtype::PType::U64,
                    _
                )
            ),
            _ => false,
        }
    })
}

/// Packs one typed value slice into `out` at `col`'s bit offset and optional
/// null-bit position, writing fresh words when `is_first` is `true` and
/// OR-ing into existing words otherwise.
#[inline]
fn pack_typed_slice_u64<T: Copy>(
    vals: &[T],
    validity: &vortex::mask::Mask,
    validity_offset: usize,
    col: &FixedKeyCol,
    is_first: bool,
    out: &mut [u64],
    to_bits: impl Fn(T) -> u64,
) {
    let mask = if col.bit_width == 64 {
        u64::MAX
    } else {
        (1u64 << col.bit_width) - 1
    };
    let null_mask = col.null_bit.map_or(0u64, |nb| 1u64 << nb);
    let shift = col.bit_offset;
    if validity.all_true() {
        if is_first {
            for (dst, &v) in out.iter_mut().zip(vals.iter()) {
                *dst = null_mask | ((to_bits(v) & mask) << shift);
            }
        } else {
            for (dst, &v) in out.iter_mut().zip(vals.iter()) {
                *dst |= null_mask | ((to_bits(v) & mask) << shift);
            }
        }
    } else if is_first {
        for (r, (dst, &v)) in out.iter_mut().zip(vals.iter()).enumerate() {
            *dst = if validity.value(validity_offset + r) {
                null_mask | ((to_bits(v) & mask) << shift)
            } else {
                0
            };
        }
    } else {
        for (r, (dst, &v)) in out.iter_mut().zip(vals.iter()).enumerate() {
            if validity.value(validity_offset + r) {
                *dst |= null_mask | ((to_bits(v) & mask) << shift);
            }
        }
    }
}

/// Packs one [`VortexColumn::Primitive`] key column into `out`, returning
/// `false` if the primitive type is unsupported (e.g. `F16`).
fn pack_primitive_col_u64(
    col: &FixedKeyCol,
    is_first: bool,
    array: &vortex::array::arrays::PrimitiveArray,
    validity: &vortex::mask::Mask,
    offset: usize,
    out: &mut [u64],
) -> bool {
    use vortex::dtype::PType;
    let end = offset + out.len();
    match array.ptype() {
        PType::I8 => {
            let s = &array.as_slice::<i8>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, |v| {
                u64::from(v.cast_unsigned())
            });
        }
        PType::U8 => {
            let s = &array.as_slice::<u8>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, u64::from);
        }
        PType::I16 => {
            let s = &array.as_slice::<i16>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, |v| {
                u64::from(v.cast_unsigned())
            });
        }
        PType::U16 => {
            let s = &array.as_slice::<u16>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, u64::from);
        }
        PType::I32 => {
            let s = &array.as_slice::<i32>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, |v| {
                u64::from(v.cast_unsigned())
            });
        }
        PType::U32 => {
            let s = &array.as_slice::<u32>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, u64::from);
        }
        PType::I64 => {
            let s = &array.as_slice::<i64>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, i64::cast_unsigned);
        }
        PType::U64 => {
            let s = &array.as_slice::<u64>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, |v| v);
        }
        PType::F32 => {
            let s = &array.as_slice::<f32>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, canon_f32_bits);
        }
        PType::F64 => {
            let s = &array.as_slice::<f64>()[offset..end];
            pack_typed_slice_u64(s, validity, offset, col, is_first, out, canon_f64_bits);
        }
        PType::F16 => return false,
    }
    true
}

/// Streams one FastLanes [`VortexColumn::PackedPrimitive`] key column into
/// `out` via 1,024-element L1 stack chunks, returning `Ok(false)` when the
/// underlying encoding is not handled.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if slicing or FastLanes
/// chunk unpacking fails.
fn pack_packed_col_u64(
    col: &FixedKeyCol,
    is_first: bool,
    array: &vortex::array::ArrayRef,
    validity: &vortex::mask::Mask,
    offset: usize,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut [u64],
) -> DataFusionResult<bool> {
    let len = out.len();
    let sliced = if offset == 0 && len == array.len() {
        array.clone()
    } else {
        array
            .slice(offset..offset + len)
            .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
    };
    macro_rules! pack_fl_u64 {
        ($ty:ty, $to_bits:expr) => {{
            let mut scratch = [<$ty>::default(); vortex::encodings::fastlanes::FL_CHUNK_SIZE];
            let mut row = 0usize;
            vortex::encodings::fastlanes::unpack_primitive_chunks(
                &sliced,
                &mut scratch,
                ctx,
                |chunk| {
                    let dst = &mut out[row..row + chunk.len()];
                    pack_typed_slice_u64(
                        chunk,
                        validity,
                        offset + row,
                        col,
                        is_first,
                        dst,
                        $to_bits,
                    );
                    row += chunk.len();
                },
            )
            .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
        }};
    }
    let handled = match sliced.dtype() {
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I8, _) => {
            pack_fl_u64!(i8, |v: i8| u64::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U8, _) => {
            pack_fl_u64!(u8, u64::from)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I16, _) => {
            pack_fl_u64!(i16, |v: i16| u64::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U16, _) => {
            pack_fl_u64!(u16, u64::from)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I32, _) => {
            pack_fl_u64!(i32, |v: i32| u64::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U32, _) => {
            pack_fl_u64!(u32, u64::from)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I64, _) => {
            pack_fl_u64!(i64, i64::cast_unsigned)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U64, _) => {
            pack_fl_u64!(u64, |v: u64| v)
        }
        _ => false,
    };
    Ok(handled)
}

/// Directly packs any `<= 64`-bit [`FixedKeySchema`] (single-column non-null,
/// single-column nullable, or multi-column nullable/non-null) into `out` without
/// staging through `pack_segment_u128` + copying whenever every key column is a
/// [`VortexColumn::Primitive`] or FastLanes [`VortexColumn::PackedPrimitive`].
///
/// Returns `Ok(true)` when `out` was populated directly (`out.len() == seg.len`),
/// or `Ok(false)` to fall back to `pack_segment_u128` for unsupported column
/// encodings (e.g. `Dict`, `RunEnd`, `Constant`, `ArrowFallback`, or `Boolean`).
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if slicing or FastLanes
/// chunk unpacking fails.
///
/// # Panics
///
/// Panics if `schema.total_bits > 64` or if a column's `proj_col` or slice
/// `[offset..offset + seg.len]` is out of bounds.
pub(super) fn try_pack_u64_keys_direct(
    schema: &FixedKeySchema,
    seg: &DecodedSegment,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut Vec<u64>,
) -> DataFusionResult<bool> {
    if schema.cols.is_empty() {
        out.clear();
        out.resize(seg.len, 0u64);
        return Ok(true);
    }
    if try_extract_u64_keys_direct(schema, seg, ctx, out)? {
        return Ok(true);
    }
    if !can_pack_u64_keys_direct(schema, seg) {
        return Ok(false);
    }

    out.clear();
    out.resize(seg.len, 0u64);
    for (col_idx, col) in schema.cols.iter().enumerate() {
        let is_first = col_idx == 0;
        let ok = match &seg.columns[col.proj_col] {
            VortexColumn::Primitive {
                array,
                validity,
                offset,
                ..
            } => pack_primitive_col_u64(col, is_first, array, validity, *offset, out),
            VortexColumn::PackedPrimitive {
                array,
                validity,
                offset,
                ..
            } => pack_packed_col_u64(col, is_first, array, validity, *offset, ctx, out)?,
            _ => false,
        };
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Attempts zero-copy extraction of single-column non-null integer `u64` keys
/// directly into `out`, bypassing `pack_segment_u128_with_nulls`.
///
/// Streams FastLanes [`VortexColumn::PackedPrimitive`] columns directly into
/// `out` via 1,024-element L1 stack buffers with zero heap allocation.
///
/// Returns `Ok(true)` when `out` was populated directly (`out.len() == seg.len`).
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if slicing or FastLanes
/// chunk unpacking fails.
fn try_extract_u64_keys_direct(
    schema: &FixedKeySchema,
    seg: &DecodedSegment,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut Vec<u64>,
) -> DataFusionResult<bool> {
    if schema.cols.len() != 1 || schema.cols[0].null_bit.is_some() {
        return Ok(false);
    }
    match &seg.columns[schema.cols[0].proj_col] {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            if !validity.all_true() {
                return Ok(false);
            }
            Ok(extract_u64_primitive_slice(array, *offset, seg.len, out))
        }
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            ..
        } => {
            if !validity.all_true() {
                return Ok(false);
            }
            extract_u64_packed_slice(array, *offset, seg.len, ctx, out)
        }
        _ => Ok(false),
    }
}

/// Copies a non-null [`vortex::array::arrays::PrimitiveArray`] slice `[off..off + len]`
/// of `<= 64`-bit integers directly into `out` as raw `u64` bit patterns.
fn extract_u64_primitive_slice(
    array: &vortex::array::arrays::PrimitiveArray,
    off: usize,
    len: usize,
    out: &mut Vec<u64>,
) -> bool {
    let end = off + len;
    out.clear();
    out.reserve(len);
    match array.ptype() {
        vortex::dtype::PType::I64 => {
            out.extend(
                array.as_slice::<i64>()[off..end]
                    .iter()
                    .map(|&v| v.cast_unsigned()),
            );
            true
        }
        vortex::dtype::PType::U64 => {
            out.extend_from_slice(&array.as_slice::<u64>()[off..end]);
            true
        }
        vortex::dtype::PType::I32 => {
            out.extend(
                array.as_slice::<i32>()[off..end]
                    .iter()
                    .map(|&v| u64::from(v.cast_unsigned())),
            );
            true
        }
        vortex::dtype::PType::U32 => {
            out.extend(
                array.as_slice::<u32>()[off..end]
                    .iter()
                    .map(|&v| u64::from(v)),
            );
            true
        }
        vortex::dtype::PType::I16 => {
            out.extend(
                array.as_slice::<i16>()[off..end]
                    .iter()
                    .map(|&v| u64::from(v.cast_unsigned())),
            );
            true
        }
        vortex::dtype::PType::U16 => {
            out.extend(
                array.as_slice::<u16>()[off..end]
                    .iter()
                    .map(|&v| u64::from(v)),
            );
            true
        }
        vortex::dtype::PType::I8 => {
            out.extend(
                array.as_slice::<i8>()[off..end]
                    .iter()
                    .map(|&v| u64::from(v.cast_unsigned())),
            );
            true
        }
        vortex::dtype::PType::U8 => {
            out.extend(
                array.as_slice::<u8>()[off..end]
                    .iter()
                    .map(|&v| u64::from(v)),
            );
            true
        }
        _ => false,
    }
}

/// Streams a non-null FastLanes [`VortexColumn::PackedPrimitive`] slice
/// `[off..off + len]` of `<= 64`-bit integers directly into `out`.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if slicing or FastLanes
/// chunk unpacking fails.
fn extract_u64_packed_slice(
    array: &vortex::array::ArrayRef,
    off: usize,
    len: usize,
    ctx: &mut vortex::array::ExecutionCtx,
    out: &mut Vec<u64>,
) -> DataFusionResult<bool> {
    let sliced = if off == 0 && len == array.len() {
        array.clone()
    } else {
        array
            .slice(off..off + len)
            .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
    };
    out.clear();
    out.reserve(len);
    macro_rules! stream_u64 {
        ($ty:ty, $conv:expr) => {{
            let mut scratch = [<$ty>::default(); vortex::encodings::fastlanes::FL_CHUNK_SIZE];
            vortex::encodings::fastlanes::unpack_primitive_chunks(
                &sliced,
                &mut scratch,
                ctx,
                |chunk| {
                    for &v in chunk {
                        out.push(($conv)(v));
                    }
                },
            )
            .map_err(|e| datafusion::error::DataFusionError::External(Box::new(e)))?
        }};
    }
    let handled = match sliced.dtype() {
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I64, _) => {
            stream_u64!(i64, i64::cast_unsigned)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U64, _) => {
            stream_u64!(u64, |v: u64| v)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I32, _) => {
            stream_u64!(i32, |v: i32| u64::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U32, _) => {
            stream_u64!(u32, u64::from)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I16, _) => {
            stream_u64!(i16, |v: i16| u64::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U16, _) => {
            stream_u64!(u16, u64::from)
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::I8, _) => {
            stream_u64!(i8, |v: i8| u64::from(v.cast_unsigned()))
        }
        vortex::dtype::DType::Primitive(vortex::dtype::PType::U8, _) => {
            stream_u64!(u8, u64::from)
        }
        _ => false,
    };
    Ok(handled)
}

/// Runs bounded-hash L2 pre-aggregation directly over fixed-width `keys` with
/// consecutive-key run detection and direct columnar/dictionary aggregate
/// accumulation (avoiding `(K, u64)` key-hash materialization and skipping
/// [`SegmentScratchBufs::resolve_scatter_view`] whenever all aggregates are
/// handled directly).
///
/// Returns the number of leading rows consumed in L2 (`keys.len()` when all
/// rows fit in L2, or `consumed < keys.len()` once `state` transitions to
/// scattered mode).
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if direct dictionary
/// decoding or fallback scatter column resolution fails.
pub(super) fn ingest_fixed_l2_only<K: FixedIntKey>(
    state: &mut WorkerKeyState<K>,
    keys: &[K],
    selection: RowSelection<'_>,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<usize> {
    if keys.is_empty() || state.is_scattered() {
        return Ok(0);
    }
    let (seg, aggs, scatter_spec) = plan;
    if aggs.is_empty() || (aggs.len() == 1 && matches!(aggs[0], AggKind::CountStar)) {
        let (consumed, hashes) = state.ingest_fixed_count_star_l2(keys, aggs);
        bufs.hashes_computed = bufs.hashes_computed.saturating_add(hashes);
        return Ok(consumed);
    }
    let (consumed, hashes, overflowed) =
        state.prepare_fixed_l2_slots(keys, aggs, &mut bufs.work.l2_slot_indices);
    bufs.hashes_computed = bufs.hashes_computed.saturating_add(hashes);
    if consumed > 0 {
        let num_aggs = state.num_aggs();
        let fallback_aggs = update_direct_aggs_slice(
            state.l2_accs_mut(),
            num_aggs,
            aggs,
            seg,
            &bufs.work.l2_slot_indices,
            selection,
            scratch,
        )?;
        if !fallback_aggs.is_empty() {
            let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
            let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
            let row_indices = selection.prefix_slice(work.l2_slot_indices.len());
            let l2_accs = state.l2_accs_mut();
            for &agg_idx in &fallback_aggs {
                let kind = &aggs[agg_idx];
                let col = resolved.col_for_agg(agg_idx);
                AccSlot::update_l2_single_agg_from_resolved(
                    l2_accs,
                    (num_aggs, agg_idx, kind),
                    col,
                    &work.l2_slot_indices,
                    row_indices,
                    &store,
                );
            }
        }
    }
    if overflowed {
        state.enter_scatter_mode();
    }
    Ok(consumed)
}

/// Ingests fixed-width `keys` into `state`, running direct bounded-hash L2
/// pre-aggregation first and seamlessly scattering any overflow tail with
/// consecutive-key run detection.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if direct dictionary
/// decoding or scatter column resolution fails.
pub(super) fn ingest_fixed_slice_into_worker<K: FixedIntKey>(
    state: &mut WorkerKeyState<K>,
    keys: &[K],
    selection: RowSelection<'_>,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let consumed = ingest_fixed_l2_only(state, keys, selection, plan, scratch, bufs)?;
    if state.has_oom_err() || consumed >= keys.len() {
        return Ok(());
    }
    let (seg, aggs, scatter_spec) = plan;
    let tail_keys = &keys[consumed..];
    if scatter_spec.l2_scatter_cols().is_empty() || aggs.is_empty() {
        let hashes = state.scatter_fixed_count_only_runs(tail_keys);
        bufs.hashes_computed = bufs.hashes_computed.saturating_add(hashes);
    } else {
        let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
        let hashes =
            state.scatter_fixed_slice_with_cols(tail_keys, selection, consumed, resolved, work);
        bufs.hashes_computed = bufs.hashes_computed.saturating_add(hashes);
    }
    Ok(())
}

/// Extracts or packs `FixedU32` keys for `seg`, splitting nullable rows into
/// `non_null_rows` and `null_rows` when `has_nulls` is `true`.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if key extraction or
/// packing fails.
///
/// # Panics
///
/// Panics if the segment row count exceeds `u32::MAX`.
fn extract_u32_segment_keys(
    schema: &FixedKeySchema,
    seg: &DecodedSegment,
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
    u32_keys: &mut Vec<u32>,
    non_null_rows: &mut Vec<u32>,
    null_rows: &mut Vec<u32>,
) -> DataFusionResult<bool> {
    if try_extract_u32_keys_direct(schema, seg, scratch.ctx, u32_keys)? {
        return Ok(false);
    }
    let has_nulls = schema.pack_segment_u128_with_nulls(
        seg,
        scratch.dict_cache,
        scratch.ctx,
        &mut bufs.fixed_keys,
        &mut bufs.key_valid_buf,
    )?;
    u32_keys.reserve(bufs.fixed_keys.len());
    if has_nulls {
        non_null_rows.reserve(bufs.fixed_keys.len());
        for (r, &w) in bufs.fixed_keys.iter().enumerate() {
            let r32 = u32::try_from(r).expect("segment row fits in u32");
            if bufs.key_valid_buf[r] != 0 {
                u32_keys.push(u32::from_u128_word(w));
                non_null_rows.push(r32);
            } else {
                null_rows.push(r32);
            }
        }
    } else {
        for &w in &bufs.fixed_keys {
            u32_keys.push(u32::from_u128_word(w));
        }
    }
    Ok(has_nulls)
}

/// Ingests the leading in-range prefix of `u32_keys` into an active
/// [`DenseU32Table`], returning the first row index outside the dense range.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if direct or fallback
/// aggregate decoding fails.
fn ingest_u32_dense_prefix(
    tbl: &mut DenseU32Table,
    u32_keys: &[u32],
    selection: RowSelection<'_>,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<usize> {
    if u32_keys.is_empty() {
        return Ok(0);
    }
    let (seg, aggs, scatter_spec) = plan;
    if aggs.len() == 1 && matches!(aggs[0], AggKind::CountStar) {
        return Ok(tbl.ingest_count_star(u32_keys));
    }
    let tail_start = tbl.prepare_slots(u32_keys, aggs, &mut bufs.work.l2_slot_indices);
    if tail_start > 0 {
        let fallback_aggs =
            tbl.update_direct_aggs(aggs, seg, &bufs.work.l2_slot_indices, selection, scratch)?;
        if !fallback_aggs.is_empty() {
            let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
            let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
            tbl.update_fallback_aggs(
                &fallback_aggs,
                aggs,
                resolved,
                &work.l2_slot_indices,
                selection,
                &store,
            );
        }
    }
    Ok(tail_start)
}

/// Ingests one segment for `FixedU32`, using direct-indexed [`DenseU32Table`]
/// L2 mode when keys fit in the bounded dense range and falling back cleanly
/// (once, mid-segment if needed) to bounded-hash [`WorkerKeyState<u32>`] L2 and
/// radix scatter mode without widening keys to `u128` or materializing
/// intermediate `(u32, u64)` hash buffers.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if key extraction/packing,
/// direct dictionary decoding, or scatter column resolution fails.
///
/// # Panics
///
/// Panics if the segment row count exceeds `u32::MAX`.
pub(super) fn ingest_fixed_u32_segment(
    state: &mut WorkerKeyState<u32>,
    dense: &mut DenseU32Mode,
    schema: &FixedKeySchema,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    let (seg, aggs, scatter_spec) = plan;
    let mut u32_keys = std::mem::take(&mut bufs.u32_keys);
    let mut non_null_rows = std::mem::take(&mut bufs.row_indices_a);
    let mut null_rows = std::mem::take(&mut bufs.row_indices_b);
    u32_keys.clear();
    non_null_rows.clear();
    null_rows.clear();

    let res = (|| -> DataFusionResult<()> {
        let has_nulls = extract_u32_segment_keys(
            schema,
            seg,
            scratch,
            bufs,
            &mut u32_keys,
            &mut non_null_rows,
            &mut null_rows,
        )?;
        let selection = if has_nulls {
            RowSelection::Selected(&non_null_rows)
        } else {
            RowSelection::Dense
        };

        if matches!(dense, DenseU32Mode::Pending) && !u32_keys.is_empty() {
            let grant_bytes = state.dense_grant_bytes();
            if let Some(tbl) = DenseU32Table::try_init_with_grant_and_pool(
                &u32_keys,
                aggs,
                grant_bytes,
                state.memory_pool(),
            ) {
                *dense = DenseU32Mode::Active(tbl);
            } else {
                *dense = DenseU32Mode::Hash;
            }
        }

        let tail_start = if let DenseU32Mode::Active(tbl) = dense {
            let consumed = ingest_u32_dense_prefix(tbl, &u32_keys, selection, plan, scratch, bufs)?;
            if consumed < u32_keys.len() {
                // Out-of-range key arrived: flush dense table once and transition to Hash.
                tbl.flush_into_parts(state);
                state.take_oom_err()?;
                *dense = DenseU32Mode::Hash;
            }
            consumed
        } else {
            0
        };

        // Handle full segment (Hash / Pending->Hash) or out-of-range tail directly in bounded L2/scatter.
        if tail_start < u32_keys.len() {
            let tail_keys = &u32_keys[tail_start..];
            let tail_sel = if has_nulls {
                RowSelection::Selected(&non_null_rows[tail_start..])
            } else if tail_start == 0 {
                RowSelection::Dense
            } else {
                // Reuse non_null_rows to pass `tail_start..u32_keys.len()`.
                non_null_rows.clear();
                non_null_rows.reserve(tail_keys.len());
                for r in tail_start..u32_keys.len() {
                    non_null_rows.push(u32::try_from(r).expect("segment row fits in u32"));
                }
                RowSelection::Selected(&non_null_rows)
            };
            ingest_fixed_slice_into_worker(state, tail_keys, tail_sel, plan, scratch, bufs)?;
        }

        if has_nulls && !null_rows.is_empty() {
            let (resolved, _work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
            state.ingest_null_rows(&null_rows, resolved, aggs, scratch);
        }
        Ok(())
    })();

    bufs.u32_keys = u32_keys;
    bufs.row_indices_a = non_null_rows;
    bufs.row_indices_b = null_rows;
    res
}

/// Ingests one segment for `FixedU64`, extracting single-column non-null
/// integer keys directly without widening to `u128` and routing through
/// run-aware bounded L2 / radix scatter ingestion.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if key extraction/packing,
/// direct dictionary decoding, or scatter column resolution fails.
///
/// # Panics
///
/// Panics if the segment row count exceeds `u32::MAX`.
pub(super) fn ingest_fixed_u64_segment(
    state: &mut WorkerKeyState<u64>,
    schema: &FixedKeySchema,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    let (seg, aggs, scatter_spec) = plan;
    let mut u64_keys = std::mem::take(&mut bufs.u64_keys);
    let mut non_null_rows = std::mem::take(&mut bufs.row_indices_a);
    let mut null_rows = std::mem::take(&mut bufs.row_indices_b);
    u64_keys.clear();
    non_null_rows.clear();
    null_rows.clear();

    let res = (|| -> DataFusionResult<()> {
        let has_nulls = if try_extract_u64_keys_direct(schema, seg, scratch.ctx, &mut u64_keys)? {
            false
        } else {
            let hn = schema.pack_segment_u128_with_nulls(
                seg,
                scratch.dict_cache,
                scratch.ctx,
                &mut bufs.fixed_keys,
                &mut bufs.key_valid_buf,
            )?;
            if hn {
                u64_keys.reserve(bufs.fixed_keys.len());
                non_null_rows.reserve(bufs.fixed_keys.len());
                for (r, &w) in bufs.fixed_keys.iter().enumerate() {
                    let r32 = u32::try_from(r).expect("segment row fits in u32");
                    if bufs.key_valid_buf[r] != 0 {
                        u64_keys.push(u64::from_u128_word(w));
                        non_null_rows.push(r32);
                    } else {
                        null_rows.push(r32);
                    }
                }
            } else {
                u64_keys.reserve(bufs.fixed_keys.len());
                for &w in &bufs.fixed_keys {
                    u64_keys.push(u64::from_u128_word(w));
                }
            }
            hn
        };

        let selection = if has_nulls {
            RowSelection::Selected(&non_null_rows)
        } else {
            RowSelection::Dense
        };
        ingest_fixed_slice_into_worker(state, &u64_keys, selection, plan, scratch, bufs)?;

        if has_nulls && !null_rows.is_empty() {
            let (resolved, _work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
            state.ingest_null_rows(&null_rows, resolved, aggs, scratch);
        }
        Ok(())
    })();

    bufs.u64_keys = u64_keys;
    bufs.row_indices_a = non_null_rows;
    bufs.row_indices_b = null_rows;
    res
}

/// Borrowed `(key, hash)` slice paired with its selected source row indices.
type KeyHashSplit<'a, K> = (&'a [(K, u64)], &'a [u32]);

/// Borrowed lazy empty-string worker state slot paired with its optional query
/// memory pool.
type EmptySideSlot<'a, E> = (
    &'a mut Option<Box<WorkerKeyState<E>>>,
    Option<&'a Arc<dyn MemoryPool>>,
);

/// Fixed-width key word and paired `FixedPlusStr` main-lane [`GroupKey`]
/// unifying narrow 64-bit ([`CompactFixed64StrKey`], 32 B) and wide 128-bit
/// (`(u128, HashedGermanStr)`, 48 B) execution without duplicating ingest loops.
pub(super) trait FixedPlusStrWord: FixedIntKey {
    /// Main-lane [`GroupKey`] for non-empty and `NULL` strings.
    type MainKey: GroupKey;

    /// Combines a packed fixed key word with `(gs, str_hash)` into
    /// `(main_key, combined_hash)`.
    fn make_main_key_and_hash(self, gs: GermanStr, str_hash: u64) -> (Self::MainKey, u64);

    /// Builds a [`Self::MainKey`] from `self` and `(gs, str_hash)` without
    /// mixing the combined hash (used for consecutive-run equality checks).
    fn make_main_key(self, gs: GermanStr, str_hash: u64) -> Self::MainKey;

    /// Computes the combined 64-bit hash for `(self, str_hash)`.
    fn hash_main(self, str_hash: u64) -> u64;
}

impl FixedPlusStrWord for u64 {
    type MainKey = CompactFixed64StrKey;

    #[inline]
    fn make_main_key_and_hash(self, gs: GermanStr, str_hash: u64) -> (Self::MainKey, u64) {
        (
            CompactFixed64StrKey::new(self, gs, str_hash),
            self.hash_main(str_hash),
        )
    }

    #[inline]
    fn make_main_key(self, gs: GermanStr, str_hash: u64) -> Self::MainKey {
        CompactFixed64StrKey::new(self, gs, str_hash)
    }

    #[inline]
    fn hash_main(self, str_hash: u64) -> u64 {
        mix_u64(self) ^ str_hash.rotate_left(17)
    }
}

impl FixedPlusStrWord for u128 {
    type MainKey = (u128, HashedGermanStr);

    #[inline]
    fn make_main_key_and_hash(self, gs: GermanStr, str_hash: u64) -> (Self::MainKey, u64) {
        (
            (self, HashedGermanStr::new(gs, str_hash)),
            self.hash_main(str_hash),
        )
    }

    #[inline]
    fn make_main_key(self, gs: GermanStr, str_hash: u64) -> Self::MainKey {
        (self, HashedGermanStr::new(gs, str_hash))
    }

    #[inline]
    fn hash_main(self, str_hash: u64) -> u64 {
        mix_u128(self) ^ str_hash.rotate_left(17)
    }
}

/// Shared split ingestion for `FixedPlusStr` driving both the `main` state and
/// the lazily-initialized narrow (`u64`) or wide (`u128`) empty-string state
/// from a single [`super::ResolvedSegment`].
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if scatter column
/// resolution or dictionary decoding fails.
///
/// # Panics
///
/// Panics if `main_split.0.len() != main_split.1.len()`, if
/// `empty_split.0.len() != empty_split.1.len()`, or if any selected row index
/// is out of bounds for `plan.0` (`seg.len`).
pub(super) fn ingest_fixed_plus_str_split<W: FixedPlusStrWord>(
    main: &mut WorkerKeyState<W::MainKey>,
    empty_side: EmptySideSlot<'_, W>,
    main_split: KeyHashSplit<'_, W::MainKey>,
    empty_split: KeyHashSplit<'_, W>,
    plan: (&DecodedSegment, &[AggKind], &ScatterSpec),
    scratch: &mut WorkerScratch<'_>,
    bufs: &mut SegmentScratchBufs,
) -> DataFusionResult<()> {
    let (es_opt, pool) = empty_side;
    let (main_khs, main_rows) = main_split;
    let (empty_khs, empty_rows) = empty_split;
    let (seg, aggs, scatter_spec) = plan;
    let (resolved, work) = bufs.resolve_scatter_view(seg, scatter_spec, aggs, scratch)?;
    let main_sel = if main_rows.len() == seg.len {
        RowSelection::Dense
    } else {
        RowSelection::Selected(main_rows)
    };
    main.ingest_segment_selection(main_khs, main_sel, resolved, aggs, scratch, work);
    if !empty_rows.is_empty() {
        let part_plan = main.partition_plan();
        let es = WorkerKeyState::empty_lane(es_opt, aggs, scatter_spec, pool, part_plan)?;
        let empty_sel = if empty_rows.len() == seg.len {
            RowSelection::Dense
        } else {
            RowSelection::Selected(empty_rows)
        };
        es.ingest_segment_selection(empty_khs, empty_sel, resolved, aggs, scratch, work);
    }
    Ok(())
}

/// Borrowed view over a `VortexColumn::Dict` segment slice for fused
/// `FixedPlusStr` count-only ingestion.
#[derive(Clone, Copy)]
pub(super) struct DictSlice<'a> {
    /// Dictionary code buffer.
    pub(super) codes: &'a DictCodes,
    /// Code validity mask.
    pub(super) codes_validity: &'a vortex::mask::Mask,
    /// Dictionary values array.
    pub(super) values: &'a vortex::array::ArrayRef,
    /// Starting row offset inside `codes`.
    pub(super) offset: usize,
    /// Number of rows in the segment.
    pub(super) len: usize,
}

/// Resolved string-key classification for one dictionary code during
/// `FixedPlusStr` count-only ingestion.
#[derive(Clone, Copy)]
enum DictCodeKey {
    /// Non-null empty string (`""`), routed to the empty-string lane.
    Empty,
    /// Non-empty string or SQL `NULL`, routed to the main lane as
    /// `(GermanStr, hash)`.
    Main(GermanStr, u64),
}

/// Representation-specific dictionary code reader feeding the unified
/// `FixedPlusStr` count-only ingest stage.
trait FixedPlusStrDictReader {
    /// Resolves dictionary `code` (a valid code index) into either
    /// [`DictCodeKey::Empty`] or [`DictCodeKey::Main`].
    ///
    /// # Panics
    ///
    /// Panics if `code` exceeds `u32::MAX` or the underlying dictionary bounds.
    fn resolve_code(&mut self, code: usize) -> DictCodeKey;

    /// Returns the `(GermanStr, hash)` pair used when a row's dictionary code
    /// is SQL `NULL`.
    fn null_key(&self) -> (GermanStr, u64);
}

/// Dictionary code reader over a governed `16 B/code` front-coded fingerprint
/// table ([`crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry`]).
struct FrontCodedFp128Reader<'a> {
    /// Cached front-coded fingerprint entry.
    fp_entry: &'a crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry,
    /// Registered slot in `SharedBorrowedDictRegistry` for lazy survivor decode.
    dict_slot: u32,
    /// `true` when the dictionary values array contains no SQL `NULL` entries.
    dict_all_valid: bool,
    /// Unique dictionary code holding `""`, if exactly one exists.
    unique_empty: Option<u32>,
}

impl FixedPlusStrDictReader for FrontCodedFp128Reader<'_> {
    #[inline]
    fn resolve_code(&mut self, code: usize) -> DictCodeKey {
        let c32 = u32::try_from(code).expect("dict code fits in u32");
        if !self.dict_all_valid && !self.fp_entry.table.is_valid(c32) {
            return DictCodeKey::Main(GermanStr::FP128_NULL, STR_NULL_HASH);
        }
        if self
            .unique_empty
            .map_or_else(|| self.fp_entry.is_empty_code(c32), |ec| ec == c32)
        {
            return DictCodeKey::Empty;
        }
        let [fp_lo, fp_hi] = self.fp_entry.table.fingerprints[code];
        DictCodeKey::Main(
            GermanStr::from_fp128_dict_entry(self.dict_slot, c32, fp_hi),
            fp_lo,
        )
    }

    #[inline]
    fn null_key(&self) -> (GermanStr, u64) {
        (GermanStr::FP128_NULL, STR_NULL_HASH)
    }
}

/// Dictionary code reader over a cache-resident flat dictionary
/// ([`crate::storage::file_cache::RetainedFlatDict`]) paired with cached
/// `16 B/code` `Fp128` fingerprints.
struct FlatDictFp128Reader<'a> {
    /// Cache-resident flat dictionary for emptiness and null checks.
    retained: &'a crate::storage::file_cache::RetainedFlatDict,
    /// Cached per-code `[fp_lo, fp_hi]` fingerprints.
    entry_fps: &'a [[u64; 2]],
    /// Registered slot in `SharedBorrowedDictRegistry`.
    dict_slot: u32,
}

impl FixedPlusStrDictReader for FlatDictFp128Reader<'_> {
    #[inline]
    fn resolve_code(&mut self, code: usize) -> DictCodeKey {
        let c32 = u32::try_from(code).expect("dict code fits in u32");
        match self.retained.get_bytes(c32) {
            Some(b"") => DictCodeKey::Empty,
            Some(_) => {
                let [fp_lo, fp_hi] = self.entry_fps[code];
                DictCodeKey::Main(
                    GermanStr::from_fp128_dict_entry(self.dict_slot, c32, fp_hi),
                    fp_lo,
                )
            }
            None => DictCodeKey::Main(GermanStr::FP128_NULL, STR_NULL_HASH),
        }
    }

    #[inline]
    fn null_key(&self) -> (GermanStr, u64) {
        (GermanStr::FP128_NULL, STR_NULL_HASH)
    }
}

/// Dictionary code reader over a decoded `VarBinView` dictionary paired with
/// cached `16 B/code` `Fp128` fingerprints.
struct DecodedDictFp128Reader<'a> {
    /// Cached string dictionary metadata (validity and emptiness checks).
    cached: &'a super::super::vector::CachedStrDict,
    /// Cached per-code `[fp_lo, fp_hi]` fingerprints.
    entry_fps: &'a [[u64; 2]],
    /// Registered slot in `SharedBorrowedDictRegistry`.
    dict_slot: u32,
    /// `true` when all dictionary entries are non-null.
    dict_all_valid: bool,
    /// Unique dictionary code holding `""`, if exactly one exists.
    fast_empty: Option<usize>,
}

impl FixedPlusStrDictReader for DecodedDictFp128Reader<'_> {
    #[inline]
    fn resolve_code(&mut self, code: usize) -> DictCodeKey {
        if self
            .fast_empty
            .map_or_else(|| self.cached.is_empty_str_code(code), |ec| code == ec)
        {
            return DictCodeKey::Empty;
        }
        if self.dict_all_valid || self.cached.validity.value(code) {
            let c32 = u32::try_from(code).expect("dict code fits in u32");
            let [fp_lo, fp_hi] = self.entry_fps[code];
            DictCodeKey::Main(
                GermanStr::from_fp128_dict_entry(self.dict_slot, c32, fp_hi),
                fp_lo,
            )
        } else {
            DictCodeKey::Main(GermanStr::FP128_NULL, STR_NULL_HASH)
        }
    }

    #[inline]
    fn null_key(&self) -> (GermanStr, u64) {
        (GermanStr::FP128_NULL, STR_NULL_HASH)
    }
}

/// Fallback dictionary code reader over a non-decoded
/// [`super::super::vector::CachedStrDict`] using inline/borrowed [`GermanStr`] hashing.
struct CachedStrDictReader<'a> {
    /// Cached string dictionary.
    cached: &'a mut super::super::vector::CachedStrDict,
    /// Per-worker byte hasher.
    hasher: &'a LocalByteHasher,
    /// Precomputed hash for SQL `NULL`.
    null_hash: u64,
    /// Unique dictionary code holding `""`, if exactly one exists.
    fast_empty: Option<usize>,
}

impl FixedPlusStrDictReader for CachedStrDictReader<'_> {
    #[inline]
    fn resolve_code(&mut self, code: usize) -> DictCodeKey {
        if self
            .fast_empty
            .map_or_else(|| self.cached.is_empty_str_code(code), |ec| code == ec)
        {
            return DictCodeKey::Empty;
        }
        let (gs, sh) = self.cached.resolve(code, self.hasher);
        DictCodeKey::Main(gs, sh)
    }

    #[inline]
    fn null_key(&self) -> (GermanStr, u64) {
        (GermanStr::NULL, self.null_hash)
    }
}

/// Sink interface for the single shared `FixedPlusStr` count-only ingest stage.
///
/// Implementations maintain independent destination-stream RLE state for the
/// main `(fixed, str)` lane and the empty-string `fixed` lane, flushing either
/// into SWWC scatter stages (when both lanes are scattered) or directly into
/// [`WorkerKeyState::ingest_count_only_run`].
trait FixedPlusStrCountSink<W: FixedPlusStrWord> {
    /// Records one row whose string key is the non-null empty string `""`.
    fn push_empty(&mut self, fixed: W);

    /// Records one row whose string key is non-empty or SQL `NULL`.
    fn push_main(&mut self, fixed: W, gs: GermanStr, sh: u64);
}

/// Scattered-mode count-only sink backed by [`IngestSwwcRunStage`] with
/// independent `u16`-capped RLE state for `main` and `es`.
struct ScatteredCountSink<'a, W: FixedPlusStrWord> {
    /// Main `(fixed, str)` worker state (already in scattered mode).
    main: &'a mut WorkerKeyState<W::MainKey>,
    /// Empty-string `fixed` worker state (already in scattered mode).
    es: &'a mut WorkerKeyState<W>,
    /// Borrowed string store for key equality during RLE coalescing.
    store: StrStore<'a>,
    /// SWWC scatter stage for `main`.
    main_stage: IngestSwwcRunStage<W::MainKey>,
    /// SWWC scatter stage for `es`.
    es_stage: IngestSwwcRunStage<W>,
    /// Pending `(key, hash)` run for `main`.
    main_prev: Option<(W::MainKey, u64)>,
    /// Length of pending `main` run (`<= u16::MAX`).
    main_run: u16,
    /// Pending `fixed` key run for `es`.
    es_prev: Option<W>,
    /// Length of pending `es` run (`<= u16::MAX`).
    es_run: u16,
}

impl<'a, W: FixedPlusStrWord> ScatteredCountSink<'a, W> {
    /// Creates a new scattered count-only sink over `main` and `es`.
    ///
    /// Returns `None` if heap SWWC scratch admission fails on either state;
    /// any previously borrowed `main` heap scratch is returned cleanly before
    /// returning `None`.
    fn new(
        main: &'a mut WorkerKeyState<W::MainKey>,
        es: &'a mut WorkerKeyState<W>,
        local_dicts: &'a [BorrowedDict],
        arena: &'a StrArena,
    ) -> Option<Self> {
        let main_stage = IngestSwwcRunStage::from_state(main)?;
        let Some(es_stage) = IngestSwwcRunStage::from_state(es) else {
            main_stage.flush(main);
            return None;
        };
        Some(Self {
            main,
            es,
            store: StrStore::single(local_dicts, arena.as_slice()),
            main_stage,
            es_stage,
            main_prev: None,
            main_run: 0,
            es_prev: None,
            es_run: 0,
        })
    }

    /// Flushes any pending RLE runs and SWWC staging buffers into `main` and
    /// `es`.
    fn finish(mut self) {
        if let Some((prev_k, prev_h)) = self.main_prev {
            self.main_stage
                .push_run(prev_k, prev_h, self.main_run, self.main);
        }
        if let Some(prev_ek) = self.es_prev {
            self.es_stage
                .push_run(prev_ek, prev_ek.hash_fixed(), self.es_run, self.es);
        }
        self.main_stage.flush(self.main);
        self.es_stage.flush(self.es);
    }
}

impl<W: FixedPlusStrWord> FixedPlusStrCountSink<W> for ScatteredCountSink<'_, W> {
    #[inline]
    fn push_empty(&mut self, fixed: W) {
        if self.es_prev == Some(fixed) && self.es_run < u16::MAX {
            self.es_run += 1;
        } else {
            if let Some(prev_ek) = self.es_prev {
                self.es_stage
                    .push_run(prev_ek, prev_ek.hash_fixed(), self.es_run, self.es);
            }
            self.es_prev = Some(fixed);
            self.es_run = 1;
        }
    }

    #[inline]
    fn push_main(&mut self, fixed: W, gs: GermanStr, sh: u64) {
        let key = fixed.make_main_key(gs, sh);
        if let Some((prev_k, _)) = self.main_prev
            && self.main_run < u16::MAX
        {
            match prev_k.try_eq_key(key, &self.store, &mut self.main.cmp_scratch) {
                Ok(true) => {
                    self.main_run += 1;
                    return;
                }
                Ok(false) => {}
                Err(err) => {
                    self.main.record_err(err);
                    return;
                }
            }
        }
        if let Some((prev_k, prev_h)) = self.main_prev {
            self.main_stage
                .push_run(prev_k, prev_h, self.main_run, self.main);
        }
        self.main_prev = Some((key, fixed.hash_main(sh)));
        self.main_run = 1;
    }
}

/// Direct-mode count-only sink backed by
/// [`WorkerKeyState::ingest_count_only_run`] with independent `u64` RLE state
/// for `main` and `es`.
struct DirectCountSink<'a, W: FixedPlusStrWord> {
    /// Main `(fixed, str)` worker state.
    main: &'a mut WorkerKeyState<W::MainKey>,
    /// Empty-string `fixed` worker state.
    es: &'a mut WorkerKeyState<W>,
    /// Aggregate kinds for count updates.
    aggs: &'a [AggKind],
    /// Worker-local dictionary snapshot.
    local_dicts: &'a [BorrowedDict],
    /// Worker-local string arena.
    arena: &'a StrArena,
    /// Borrowed string store for key equality during RLE coalescing.
    store: StrStore<'a>,
    /// Pending `(key, hash)` run for `main`.
    main_prev: Option<(W::MainKey, u64)>,
    /// Length of pending `main` run.
    main_run: u64,
    /// Pending `fixed` key run for `es`.
    es_prev: Option<W>,
    /// Length of pending `es` run.
    es_run: u64,
}

impl<'a, W: FixedPlusStrWord> DirectCountSink<'a, W> {
    /// Creates a new direct count-only sink over `main` and `es`.
    fn new(
        main: &'a mut WorkerKeyState<W::MainKey>,
        es: &'a mut WorkerKeyState<W>,
        aggs: &'a [AggKind],
        local_dicts: &'a [BorrowedDict],
        arena: &'a StrArena,
    ) -> Self {
        Self {
            main,
            es,
            aggs,
            local_dicts,
            arena,
            store: StrStore::single(local_dicts, arena.as_slice()),
            main_prev: None,
            main_run: 0,
            es_prev: None,
            es_run: 0,
        }
    }

    /// Flushes a single RLE run into `state`, routing unit runs through
    /// [`WorkerKeyState::ingest_count_only_row`] and multi-row runs through
    /// [`WorkerKeyState::ingest_count_only_run`].
    #[inline]
    fn flush_run<K: GroupKey>(
        state: &mut WorkerKeyState<K>,
        key: K,
        hash: u64,
        run_len: u64,
        aggs: &[AggKind],
        local_dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        if run_len == 1 {
            state.ingest_count_only_row(key, hash, aggs, local_dicts, arena);
        } else {
            state.ingest_count_only_run(key, hash, run_len, aggs, local_dicts, arena);
        }
    }

    /// Flushes any pending RLE runs into `main` and `es`.
    fn finish(self) {
        if let Some((prev_k, prev_h)) = self.main_prev {
            Self::flush_run(
                self.main,
                prev_k,
                prev_h,
                self.main_run,
                self.aggs,
                self.local_dicts,
                self.arena,
            );
        }
        if let Some(prev_ek) = self.es_prev {
            Self::flush_run(
                self.es,
                prev_ek,
                prev_ek.hash_fixed(),
                self.es_run,
                self.aggs,
                self.local_dicts,
                self.arena,
            );
        }
    }
}

impl<W: FixedPlusStrWord> FixedPlusStrCountSink<W> for DirectCountSink<'_, W> {
    #[inline]
    fn push_empty(&mut self, fixed: W) {
        if self.es_prev == Some(fixed) {
            self.es_run += 1;
        } else {
            if let Some(prev_ek) = self.es_prev {
                Self::flush_run(
                    self.es,
                    prev_ek,
                    prev_ek.hash_fixed(),
                    self.es_run,
                    self.aggs,
                    self.local_dicts,
                    self.arena,
                );
            }
            self.es_prev = Some(fixed);
            self.es_run = 1;
        }
    }

    #[inline]
    fn push_main(&mut self, fixed: W, gs: GermanStr, sh: u64) {
        let key = fixed.make_main_key(gs, sh);
        if let Some((prev_k, _)) = self.main_prev {
            match prev_k.try_eq_key(key, &self.store, &mut self.main.cmp_scratch) {
                Ok(true) => {
                    self.main_run += 1;
                    return;
                }
                Ok(false) => {}
                Err(err) => {
                    self.main.record_err(err);
                    return;
                }
            }
        }
        if let Some((prev_k, prev_h)) = self.main_prev {
            Self::flush_run(
                self.main,
                prev_k,
                prev_h,
                self.main_run,
                self.aggs,
                self.local_dicts,
                self.arena,
            );
        }
        self.main_prev = Some((key, fixed.hash_main(sh)));
        self.main_run = 1;
    }
}

/// Source feeding rows into the single shared `FixedPlusStr` count-only ingest
/// stage.
trait FixedPlusStrCountSource<W: FixedPlusStrWord> {
    /// Feeds every row in this segment into `sink`.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if unpacking dictionary
    /// codes fails.
    fn feed<S: FixedPlusStrCountSink<W>>(self, sink: &mut S) -> DataFusionResult<()>;
}

/// Dictionary-backed count-only source pairing a [`FixedPlusStrDictReader`]
/// with a 1-entry register cache for consecutive identical dictionary codes.
struct DictCountSource<'a, W: FixedPlusStrWord, R: FixedPlusStrDictReader> {
    /// Segment dictionary slice.
    dict: DictSlice<'a>,
    /// Vortex execution context for FastLanes code unpacking.
    ctx: &'a mut vortex::array::ExecutionCtx,
    /// Packed fixed-width keys aligned with `dict.len`.
    fixed_keys: &'a [W],
    /// Representation-specific dictionary code reader.
    reader: R,
}

impl<W: FixedPlusStrWord, R: FixedPlusStrDictReader> FixedPlusStrCountSource<W>
    for DictCountSource<'_, W, R>
{
    fn feed<S: FixedPlusStrCountSink<W>>(self, sink: &mut S) -> DataFusionResult<()> {
        /// Sentinel `cached_code` value representing no cached dictionary entry.
        const NULL_CODE_SENTINEL: u64 = u64::MAX;

        let off = self.dict.offset;
        let fixed_keys = self.fixed_keys;
        let mut reader = self.reader;
        let (null_gs, null_sh) = reader.null_key();
        let mut cached_code: u64 = NULL_CODE_SENTINEL;
        let mut cached_key = DictCodeKey::Main(null_gs, null_sh);

        let mut resolve_cached = |code: usize| -> DictCodeKey {
            let code_tag = u64::from(u32::try_from(code).expect("dict code fits in u32"));
            if code_tag != cached_code {
                cached_key = reader.resolve_code(code);
                cached_code = code_tag;
            }
            cached_key
        };

        if self.dict.codes_validity.all_true() {
            visit_dict_codes(self.dict.codes, off, self.dict.len, self.ctx, |r, code| {
                let fixed = fixed_keys[r];
                match resolve_cached(code) {
                    DictCodeKey::Empty => sink.push_empty(fixed),
                    DictCodeKey::Main(gs, sh) => sink.push_main(fixed, gs, sh),
                }
            })
        } else {
            visit_dict_codes(self.dict.codes, off, self.dict.len, self.ctx, |r, code| {
                let fixed = fixed_keys[r];
                if self.dict.codes_validity.value(off + r) {
                    match resolve_cached(code) {
                        DictCodeKey::Empty => sink.push_empty(fixed),
                        DictCodeKey::Main(gs, sh) => sink.push_main(fixed, gs, sh),
                    }
                } else {
                    sink.push_main(fixed, null_gs, null_sh);
                }
            })
        }
    }
}

/// Pre-resolved `(fixed_keys, str_keys)` count-only source feeding the shared
/// count-only stage.
struct ResolvedCountSource<'a, W: FixedPlusStrWord> {
    /// Packed fixed-width keys.
    fixed_keys: &'a [W],
    /// Pre-resolved `(GermanStr, hash)` pairs.
    str_keys: &'a [(GermanStr, u64)],
}

impl<W: FixedPlusStrWord> FixedPlusStrCountSource<W> for ResolvedCountSource<'_, W> {
    fn feed<S: FixedPlusStrCountSink<W>>(self, sink: &mut S) -> DataFusionResult<()> {
        for (&fixed, &(gs, sh)) in self.fixed_keys.iter().zip(self.str_keys.iter()) {
            if gs.is_empty_non_null() {
                sink.push_empty(fixed);
            } else {
                sink.push_main(fixed, gs, sh);
            }
        }
        Ok(())
    }
}

/// Single shared `FixedPlusStr` `COUNT(*)` ingest stage for all dictionary and
/// pre-resolved string representations.
///
/// Dispatches once per segment between scattered SWWC run staging (when both
/// `main` and `es` are already scattered) and direct RLE ingestion, then drives
/// `source` through that sink and flushes all pending runs.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if `source` fails to unpack
/// dictionary codes.
///
/// # Panics
///
/// Panics if internal partition-index, dictionary-code, or L2 slot-index
/// invariants are violated.
fn ingest_fixed_plus_str_count_only<W: FixedPlusStrWord, Src: FixedPlusStrCountSource<W>>(
    main: &mut WorkerKeyState<W::MainKey>,
    es: &mut WorkerKeyState<W>,
    aggs: &[AggKind],
    local_dicts: &[BorrowedDict],
    arena: &StrArena,
    source: Src,
) -> DataFusionResult<()> {
    if main.is_scattered() && es.is_scattered() {
        let Some(mut sink) = ScatteredCountSink::new(main, es, local_dicts, arena) else {
            return Ok(());
        };
        source.feed(&mut sink)?;
        sink.finish();
    } else {
        let mut sink = DirectCountSink::new(main, es, aggs, local_dicts, arena);
        source.feed(&mut sink)?;
        sink.finish();
    }
    Ok(())
}

/// Attempts `FixedPlusStr` `COUNT(*)` ingestion using governed `16 B/code`
/// front-coded `Fp128` dictionary fingerprints, returning `Ok(true)` if handled.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if fingerprint resolution,
/// registration, or code unpacking fails.
fn try_ingest_front_coded_dict_count<W: FixedPlusStrWord>(
    main: &mut WorkerKeyState<W::MainKey>,
    es: &mut WorkerKeyState<W>,
    dict: DictSlice<'_>,
    aggs: &[AggKind],
    scratch: &mut WorkerScratch<'_>,
    fixed_keys: &[W],
) -> DataFusionResult<bool> {
    let Some(fp_entry) =
        crate::oracle::vortex_scan::try_resolve_front_coded_fingerprints(dict.values, scratch.ctx)?
    else {
        return Ok(false);
    };
    let dict_slot = scratch.shared_dicts.register_front_coded_fingerprints(
        dict.values,
        Arc::clone(&fp_entry),
        scratch.ctx.session(),
    )?;
    if (dict_slot as usize) >= scratch.local_dicts.len() {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }
    let reader = FrontCodedFp128Reader {
        dict_all_valid: fp_entry.table.validity.is_none(),
        unique_empty: fp_entry.unique_empty_code(),
        fp_entry: fp_entry.as_ref(),
        dict_slot,
    };
    let source = DictCountSource {
        dict,
        ctx: scratch.ctx,
        fixed_keys,
        reader,
    };
    ingest_fixed_plus_str_count_only(
        main,
        es,
        aggs,
        scratch.local_dicts.as_slice(),
        scratch.arena,
        source,
    )?;
    Ok(true)
}

/// Attempts `FixedPlusStr` `COUNT(*)` ingestion using a cache-resident flat
/// dictionary with `Fp128` fingerprints, returning `Ok(true)` if handled.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if dictionary decoding,
/// fingerprint generation, or code unpacking fails.
fn try_ingest_flat_dict_count<W: FixedPlusStrWord>(
    main: &mut WorkerKeyState<W::MainKey>,
    es: &mut WorkerKeyState<W>,
    dict: DictSlice<'_>,
    aggs: &[AggKind],
    scratch: &mut WorkerScratch<'_>,
    fixed_keys: &[W],
) -> DataFusionResult<bool> {
    let Some(retained) = extract_retained_flat_dict_any(dict.values) else {
        return Ok(false);
    };
    let (dict_slot, decoded) = scratch
        .shared_dicts
        .get_or_decode_varbinview(dict.values, scratch.ctx)?;
    let entry_fps = scratch
        .shared_dicts
        .entry_fp128_for_decoded(dict_slot, &decoded)?;
    if (dict_slot as usize) >= scratch.local_dicts.len() {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }
    let reader = FlatDictFp128Reader {
        retained: &retained,
        entry_fps: entry_fps.as_slice(),
        dict_slot,
    };
    let source = DictCountSource {
        dict,
        ctx: scratch.ctx,
        fixed_keys,
        reader,
    };
    ingest_fixed_plus_str_count_only(
        main,
        es,
        aggs,
        scratch.local_dicts.as_slice(),
        scratch.arena,
        source,
    )?;
    Ok(true)
}

/// Fused single-pass `FixedPlusStr` `COUNT(*)` Dict ingestion generic over
/// narrow 64-bit ([`CompactFixed64StrKey`] / `u64`) or wide 128-bit
/// (`(u128, HashedGermanStr)` / `u128`) key lanes.
///
/// Selects the narrowest representation reader (governed `16 B/code`
/// front-coded `Fp128`, cache-resident flat-dict `Fp128`, decoded `VarBinView`
/// `Fp128`, or fallback [`super::super::vector::CachedStrDict`]) and feeds it into the
/// single shared [`ingest_fixed_plus_str_count_only`] stage.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if dictionary resolution,
/// `Fp128` registration, or FastLanes code unpacking fails.
///
/// # Panics
///
/// Panics if `fixed_keys.len() < dict.len`, if any decoded dictionary code is
/// out of bounds for the resolved dictionary or exceeds `u32::MAX`, or if
/// `dict.offset + dict.len` exceeds `dict.codes_validity.len()`.
pub(super) fn ingest_fixed_plus_str_dict_count_only<W: FixedPlusStrWord>(
    main: &mut WorkerKeyState<W::MainKey>,
    es: &mut WorkerKeyState<W>,
    dict: DictSlice<'_>,
    aggs: &[AggKind],
    scratch: &mut WorkerScratch<'_>,
    fixed_keys: &[W],
) -> DataFusionResult<()> {
    if try_ingest_front_coded_dict_count(main, es, dict, aggs, scratch, fixed_keys)? {
        return Ok(());
    }
    if try_ingest_flat_dict_count(main, es, dict, aggs, scratch, fixed_keys)? {
        return Ok(());
    }

    let (cached, was_hit) =
        scratch
            .dict_cache
            .get_or_decode_str(dict.values, scratch.shared_dicts, scratch.ctx)?;
    if !was_hit || (cached.dict_slot as usize) >= scratch.local_dicts.len() {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }
    if let BorrowedDict::Decoded(ref decoded) = cached.dict {
        let dict_slot = cached.dict_slot;
        let entry_fps = scratch
            .shared_dicts
            .entry_fp128_for_decoded(dict_slot, decoded)?;
        let reader = DecodedDictFp128Reader {
            cached,
            entry_fps: entry_fps.as_slice(),
            dict_slot,
            dict_all_valid: cached.validity.all_true(),
            fast_empty: cached.fast_empty_str_code(),
        };
        let source = DictCountSource {
            dict,
            ctx: scratch.ctx,
            fixed_keys,
            reader,
        };
        return ingest_fixed_plus_str_count_only(
            main,
            es,
            aggs,
            scratch.local_dicts.as_slice(),
            scratch.arena,
            source,
        );
    }

    let fast_empty = cached.fast_empty_str_code();
    let reader = CachedStrDictReader {
        cached,
        hasher: scratch.hasher,
        null_hash: hash_opt_bytes(scratch.hasher, None),
        fast_empty,
    };
    let source = DictCountSource {
        dict,
        ctx: scratch.ctx,
        fixed_keys,
        reader,
    };
    ingest_fixed_plus_str_count_only(
        main,
        es,
        aggs,
        scratch.local_dicts.as_slice(),
        scratch.arena,
        source,
    )
}

/// Direct single-pass `FixedPlusStr` `COUNT(*)` ingestion over pre-resolved
/// `(fixed_keys, str_keys)` generic over narrow 64-bit / wide 128-bit lanes,
/// routed through the shared [`ingest_fixed_plus_str_count_only`] stage.
///
/// # Panics
///
/// Panics if internal partition-index or L2 slot-index invariants are violated.
pub(super) fn ingest_fixed_plus_str_resolved_count_only<W: FixedPlusStrWord>(
    main: &mut WorkerKeyState<W::MainKey>,
    es: &mut WorkerKeyState<W>,
    aggs: &[AggKind],
    scratch: &WorkerScratch<'_>,
    fixed_keys: &[W],
    str_keys: &[(GermanStr, u64)],
) {
    let source = ResolvedCountSource {
        fixed_keys,
        str_keys,
    };
    ingest_fixed_plus_str_count_only(main, es, aggs, scratch.local_dicts, scratch.arena, source)
        .expect("ResolvedCountSource::feed is infallible");
}
