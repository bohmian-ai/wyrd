//! Typed numeric (`i64`, `u64`, `f64`) row and segment access over [`VortexColumn`].

use arrow::array::{
    Array, ArrowPrimitiveType, Date32Array, Date64Array, Float32Array, Float64Array, Int8Array,
    Int16Array, Int32Array, Int64Array, PrimitiveArray as ArrowPrimitiveArray,
    TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow::datatypes::{
    DataType, Date32Type, Date64Type, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type,
    Int64Type, TimeUnit, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::arrays::PrimitiveArray;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{FL_CHUNK_SIZE, unpack_primitive_chunks};
use vortex::mask::Mask;
use vortex::scalar::Scalar;

use super::super::dictionary::{CachedPrimDict, DictValuesCache};
use super::super::{DictCodes, VortexColumn};
use super::{find_run_end_index, visit_dict_codes, visit_run_ends};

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
        let range = (off, len);
        match array.ptype() {
            PType::U8 => copy_prim_slice(
                array.as_slice::<u8>(),
                validity,
                range,
                out_vals,
                out_valid,
                u64::from,
            ),
            PType::U16 => copy_prim_slice(
                array.as_slice::<u16>(),
                validity,
                range,
                out_vals,
                out_valid,
                u64::from,
            ),
            PType::U32 => copy_prim_slice(
                array.as_slice::<u32>(),
                validity,
                range,
                out_vals,
                out_valid,
                u64::from,
            ),
            PType::U64 => copy_prim_exact(
                array.as_slice::<u64>(),
                validity,
                range,
                out_vals,
                out_valid,
            ),
            PType::I8 => copy_prim_slice(
                array.as_slice::<i8>(),
                validity,
                range,
                out_vals,
                out_valid,
                |v| i64::from(v).cast_unsigned(),
            ),
            PType::I16 => copy_prim_slice(
                array.as_slice::<i16>(),
                validity,
                range,
                out_vals,
                out_valid,
                |v| i64::from(v).cast_unsigned(),
            ),
            PType::I32 => copy_prim_slice(
                array.as_slice::<i32>(),
                validity,
                range,
                out_vals,
                out_valid,
                |v| i64::from(v).cast_unsigned(),
            ),
            PType::I64 => copy_prim_slice(
                array.as_slice::<i64>(),
                validity,
                range,
                out_vals,
                out_valid,
                i64::cast_unsigned,
            ),
            _ => fill_zero_with_validity(validity, range, out_vals, out_valid),
        }
    }

    fn resolve_arrow_slice(
        array: &dyn arrow::array::Array,
        off: usize,
        len: usize,
        out_vals: &mut Vec<Self>,
        out_valid: &mut Vec<u8>,
    ) -> bool {
        let range = (off, len);
        let fast = match array.data_type() {
            DataType::UInt8 => {
                try_copy_arrow_prim::<UInt8Type, _>(array, range, out_vals, out_valid, u64::from)
            }
            DataType::UInt16 => {
                try_copy_arrow_prim::<UInt16Type, _>(array, range, out_vals, out_valid, u64::from)
            }
            DataType::UInt32 => {
                try_copy_arrow_prim::<UInt32Type, _>(array, range, out_vals, out_valid, u64::from)
            }
            DataType::UInt64 => {
                try_copy_arrow_exact::<UInt64Type>(array, range, out_vals, out_valid)
            }
            DataType::Int8 => {
                try_copy_arrow_prim::<Int8Type, _>(array, range, out_vals, out_valid, |v| {
                    i64::from(v).cast_unsigned()
                })
            }
            DataType::Int16 => {
                try_copy_arrow_prim::<Int16Type, _>(array, range, out_vals, out_valid, |v| {
                    i64::from(v).cast_unsigned()
                })
            }
            DataType::Int32 => {
                try_copy_arrow_prim::<Int32Type, _>(array, range, out_vals, out_valid, |v| {
                    i64::from(v).cast_unsigned()
                })
            }
            DataType::Int64 => try_copy_arrow_prim::<Int64Type, _>(
                array,
                range,
                out_vals,
                out_valid,
                i64::cast_unsigned,
            ),
            _ => None,
        };
        fast.unwrap_or_else(|| copy_arrow_fallback::<Self>(array, range, out_vals, out_valid))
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
        let range = (off, len);
        match array.ptype() {
            PType::F64 => copy_prim_exact(
                array.as_slice::<f64>(),
                validity,
                range,
                out_vals,
                out_valid,
            ),
            PType::F32 => copy_prim_slice(
                array.as_slice::<f32>(),
                validity,
                range,
                out_vals,
                out_valid,
                f64::from,
            ),
            PType::I8 => copy_prim_slice(
                array.as_slice::<i8>(),
                validity,
                range,
                out_vals,
                out_valid,
                f64::from,
            ),
            PType::I16 => copy_prim_slice(
                array.as_slice::<i16>(),
                validity,
                range,
                out_vals,
                out_valid,
                f64::from,
            ),
            PType::I32 => copy_prim_slice(
                array.as_slice::<i32>(),
                validity,
                range,
                out_vals,
                out_valid,
                f64::from,
            ),
            PType::I64 => copy_prim_slice(
                array.as_slice::<i64>(),
                validity,
                range,
                out_vals,
                out_valid,
                |v| v as f64,
            ),
            PType::U8 => copy_prim_slice(
                array.as_slice::<u8>(),
                validity,
                range,
                out_vals,
                out_valid,
                f64::from,
            ),
            PType::U16 => copy_prim_slice(
                array.as_slice::<u16>(),
                validity,
                range,
                out_vals,
                out_valid,
                f64::from,
            ),
            PType::U32 => copy_prim_slice(
                array.as_slice::<u32>(),
                validity,
                range,
                out_vals,
                out_valid,
                f64::from,
            ),
            PType::U64 => copy_prim_slice(
                array.as_slice::<u64>(),
                validity,
                range,
                out_vals,
                out_valid,
                |v| v as f64,
            ),
            PType::F16 => copy_prim_fallback::<Self>(array, validity, range, out_vals, out_valid),
        }
    }

    fn resolve_arrow_slice(
        array: &dyn arrow::array::Array,
        off: usize,
        len: usize,
        out_vals: &mut Vec<Self>,
        out_valid: &mut Vec<u8>,
    ) -> bool {
        let range = (off, len);
        let fast = match array.data_type() {
            DataType::Float64 => {
                try_copy_arrow_exact::<Float64Type>(array, range, out_vals, out_valid)
            }
            DataType::Float32 => {
                try_copy_arrow_prim::<Float32Type, _>(array, range, out_vals, out_valid, f64::from)
            }
            DataType::Int8 => {
                try_copy_arrow_prim::<Int8Type, _>(array, range, out_vals, out_valid, f64::from)
            }
            DataType::Int16 => {
                try_copy_arrow_prim::<Int16Type, _>(array, range, out_vals, out_valid, f64::from)
            }
            DataType::Int32 => {
                try_copy_arrow_prim::<Int32Type, _>(array, range, out_vals, out_valid, f64::from)
            }
            DataType::Int64 => {
                try_copy_arrow_prim::<Int64Type, _>(array, range, out_vals, out_valid, |v| v as f64)
            }
            DataType::UInt8 => {
                try_copy_arrow_prim::<UInt8Type, _>(array, range, out_vals, out_valid, f64::from)
            }
            DataType::UInt16 => {
                try_copy_arrow_prim::<UInt16Type, _>(array, range, out_vals, out_valid, f64::from)
            }
            DataType::UInt32 => {
                try_copy_arrow_prim::<UInt32Type, _>(array, range, out_vals, out_valid, f64::from)
            }
            DataType::UInt64 => {
                try_copy_arrow_prim::<UInt64Type, _>(array, range, out_vals, out_valid, |v| {
                    v as f64
                })
            }
            _ => None,
        };
        fast.unwrap_or_else(|| copy_arrow_fallback::<Self>(array, range, out_vals, out_valid))
    }
}

/// Copies and converts `slice[off..off + len]` into `out_vals`, populating
/// `out_valid` only when `validity` is not all-true.
#[inline]
fn copy_prim_slice<S: Copy, T: ScalarSegmentCodec>(
    slice: &[S],
    validity: &Mask,
    (off, len): (usize, usize),
    out_vals: &mut Vec<T>,
    out_valid: &mut Vec<u8>,
    conv: impl Fn(S) -> T,
) -> bool {
    let vals = &slice[off..off + len];
    if validity.all_true() {
        out_vals.extend(vals.iter().map(|&v| conv(v)));
        return false;
    }
    out_valid.reserve(len);
    let mut any_null = false;
    for (r, &v) in vals.iter().enumerate() {
        if validity.value(off + r) {
            out_vals.push(conv(v));
            out_valid.push(1);
        } else {
            out_vals.push(T::ZERO);
            out_valid.push(0);
            any_null = true;
        }
    }
    any_null
}

/// Copies `slice[off..off + len]` via `extend_from_slice` when all-valid, or
/// falls back to per-row validity tracking.
#[inline]
fn copy_prim_exact<T: ScalarSegmentCodec>(
    slice: &[T],
    validity: &Mask,
    (off, len): (usize, usize),
    out_vals: &mut Vec<T>,
    out_valid: &mut Vec<u8>,
) -> bool {
    if validity.all_true() {
        out_vals.extend_from_slice(&slice[off..off + len]);
        false
    } else {
        copy_prim_slice(slice, validity, (off, len), out_vals, out_valid, |v| v)
    }
}

/// Fills `len` zero sentinels in `out_vals` and records validity bits when
/// `validity` contains nulls.
fn fill_zero_with_validity<T: ScalarSegmentCodec>(
    validity: &Mask,
    (off, len): (usize, usize),
    out_vals: &mut Vec<T>,
    out_valid: &mut Vec<u8>,
) -> bool {
    out_vals.resize(out_vals.len() + len, T::ZERO);
    if validity.all_true() {
        return false;
    }
    out_valid.reserve(len);
    let mut any_null = false;
    for r in 0..len {
        let valid = validity.value(off + r);
        out_valid.push(u8::from(valid));
        any_null |= !valid;
    }
    any_null
}

/// Row-wise fallback for reading a Vortex [`PrimitiveArray`] (e.g. `F16`).
fn copy_prim_fallback<T: ScalarSegmentCodec>(
    array: &PrimitiveArray,
    validity: &Mask,
    (off, len): (usize, usize),
    out_vals: &mut Vec<T>,
    out_valid: &mut Vec<u8>,
) -> bool {
    if validity.all_true() {
        for r in 0..len {
            out_vals.push(T::read_prim(array, off + r).unwrap_or(T::ZERO));
        }
        return false;
    }
    out_valid.reserve(len);
    let mut any_null = false;
    for r in 0..len {
        if validity.value(off + r) {
            out_vals.push(T::read_prim(array, off + r).unwrap_or(T::ZERO));
            out_valid.push(1);
        } else {
            out_vals.push(T::ZERO);
            out_valid.push(0);
            any_null = true;
        }
    }
    any_null
}

/// Downcasts `array` to [`ArrowPrimitiveArray<A>`] and converts `off..off + len`.
#[inline]
fn try_copy_arrow_prim<A: ArrowPrimitiveType, T: ScalarSegmentCodec>(
    array: &dyn Array,
    (off, len): (usize, usize),
    out_vals: &mut Vec<T>,
    out_valid: &mut Vec<u8>,
    conv: impl Fn(A::Native) -> T,
) -> Option<bool> {
    let typed = array.as_any().downcast_ref::<ArrowPrimitiveArray<A>>()?;
    let vals = &typed.values()[off..off + len];
    if array.null_count() == 0 {
        out_vals.extend(vals.iter().map(|&v| conv(v)));
        return Some(false);
    }
    out_valid.reserve(len);
    let mut any_null = false;
    for (r, &v) in vals.iter().enumerate() {
        if typed.is_valid(off + r) {
            out_vals.push(conv(v));
            out_valid.push(1);
        } else {
            out_vals.push(T::ZERO);
            out_valid.push(0);
            any_null = true;
        }
    }
    Some(any_null)
}

/// Exact-type Arrow primitive fast path using `extend_from_slice` when non-null.
#[inline]
fn try_copy_arrow_exact<A: ArrowPrimitiveType>(
    array: &dyn Array,
    (off, len): (usize, usize),
    out_vals: &mut Vec<A::Native>,
    out_valid: &mut Vec<u8>,
) -> Option<bool>
where
    A::Native: ScalarSegmentCodec,
{
    if array.null_count() == 0
        && let Some(typed) = array.as_any().downcast_ref::<ArrowPrimitiveArray<A>>()
    {
        out_vals.extend_from_slice(&typed.values()[off..off + len]);
        return Some(false);
    }
    try_copy_arrow_prim::<A, A::Native>(array, (off, len), out_vals, out_valid, |v| v)
}

/// Row-wise Arrow fallback when no typed primitive downcast matched.
fn copy_arrow_fallback<T: ScalarSegmentCodec>(
    array: &dyn Array,
    (off, len): (usize, usize),
    out_vals: &mut Vec<T>,
    out_valid: &mut Vec<u8>,
) -> bool {
    if array.null_count() == 0 {
        for r in 0..len {
            out_vals.push(T::read_arrow(array, off + r).unwrap_or(T::ZERO));
        }
        return false;
    }
    out_valid.reserve(len);
    let mut any_null = false;
    for r in 0..len {
        if let Some(v) = T::read_arrow(array, off + r) {
            out_vals.push(v);
            out_valid.push(1);
        } else {
            out_vals.push(T::ZERO);
            out_valid.push(0);
            any_null = true;
        }
    }
    any_null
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
        } => Ok(resolve_i64_primitive(
            array,
            validity,
            (*offset, len),
            out_vals,
            out_valid,
        )),
        VortexColumn::PackedPrimitive {
            array,
            validity,
            offset,
            ..
        } => resolve_i64_packed(array, validity, (*offset, len), ctx, out_vals, out_valid),
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let cached = dict_cache.get_or_decode_prim(values, ctx)?;
            resolve_i64_dict(
                codes,
                codes_validity,
                cached,
                (*offset, len),
                ctx,
                out_vals,
                out_valid,
            )
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            ..
        } => Ok(resolve_i64_run_end(
            ends,
            values,
            values_validity,
            (*offset, len),
            out_vals,
            out_valid,
        )),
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
        VortexColumn::ArrowFallback { array, offset, .. } => Ok(resolve_i64_arrow(
            array.as_ref(),
            (*offset, len),
            out_vals,
            out_valid,
        )),
    }
}

/// Resolves a canonical Vortex [`PrimitiveArray`] segment as signed `i64`.
fn resolve_i64_primitive(
    array: &PrimitiveArray,
    validity: &Mask,
    range: (usize, usize),
    out_vals: &mut Vec<i64>,
    out_valid: &mut Vec<u8>,
) -> bool {
    match array.ptype() {
        PType::I8 => copy_prim_slice(
            array.as_slice::<i8>(),
            validity,
            range,
            out_vals,
            out_valid,
            i64::from,
        ),
        PType::I16 => copy_prim_slice(
            array.as_slice::<i16>(),
            validity,
            range,
            out_vals,
            out_valid,
            i64::from,
        ),
        PType::I32 => copy_prim_slice(
            array.as_slice::<i32>(),
            validity,
            range,
            out_vals,
            out_valid,
            i64::from,
        ),
        PType::I64 => copy_prim_exact(
            array.as_slice::<i64>(),
            validity,
            range,
            out_vals,
            out_valid,
        ),
        PType::U8 => copy_prim_slice(
            array.as_slice::<u8>(),
            validity,
            range,
            out_vals,
            out_valid,
            i64::from,
        ),
        PType::U16 => copy_prim_slice(
            array.as_slice::<u16>(),
            validity,
            range,
            out_vals,
            out_valid,
            i64::from,
        ),
        PType::U32 => copy_prim_slice(
            array.as_slice::<u32>(),
            validity,
            range,
            out_vals,
            out_valid,
            i64::from,
        ),
        PType::U64 => copy_prim_slice(
            array.as_slice::<u64>(),
            validity,
            range,
            out_vals,
            out_valid,
            u64::cast_signed,
        ),
        _ => fill_zero_with_validity(validity, range, out_vals, out_valid),
    }
}

/// Resolves a FastLanes-packed primitive segment as signed `i64`, falling back
/// to full execution when chunk unpacking declines the encoding.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if slicing, unpacking, or execution fails.
fn resolve_i64_packed(
    array: &VortexArrayRef,
    validity: &Mask,
    (off, len): (usize, usize),
    ctx: &mut ExecutionCtx,
    out_vals: &mut Vec<i64>,
    out_valid: &mut Vec<u8>,
) -> DataFusionResult<bool> {
    let sliced = if off == 0 && len == array.len() {
        array.clone()
    } else {
        array
            .slice(off..off + len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    if !validity.all_true() {
        out_valid.reserve(len);
    }
    if let Some(any_null) = try_unpack_i64_packed(&sliced, validity, off, ctx, out_vals, out_valid)?
    {
        return Ok(any_null);
    }
    let prim = sliced
        .execute::<PrimitiveArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    Ok(copy_prim_fallback_with_mask(
        &prim,
        validity,
        (off, len),
        out_vals,
        out_valid,
    ))
}

/// Stateful sink appending unpacked FastLanes integer chunks into `i64` output
/// buffers while tracking per-row validity and null presence.
struct I64ChunkSink<'a> {
    validity: &'a Mask,
    off: usize,
    row_idx: usize,
    out_vals: &'a mut Vec<i64>,
    out_valid: &'a mut Vec<u8>,
    any_null: bool,
}

impl I64ChunkSink<'_> {
    /// Appends one unpacked integer chunk to the output buffers.
    #[inline]
    fn push_chunk<S: Copy>(&mut self, chunk: &[S], conv: impl Fn(S) -> i64) {
        if self.validity.all_true() {
            for &v in chunk {
                self.out_vals.push(conv(v));
            }
        } else {
            for &v in chunk {
                if self.validity.value(self.off + self.row_idx) {
                    self.out_vals.push(conv(v));
                    self.out_valid.push(1);
                } else {
                    self.out_vals.push(0);
                    self.out_valid.push(0);
                    self.any_null = true;
                }
                self.row_idx += 1;
            }
        }
    }
}

/// Attempts FastLanes chunk unpacking for integer bit-packed arrays into `i64`.
/// Returns `Ok(Some(any_null))` when handled or `Ok(None)` if unsupported.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if FastLanes chunk unpacking fails.
fn try_unpack_i64_packed(
    sliced: &VortexArrayRef,
    validity: &Mask,
    off: usize,
    ctx: &mut ExecutionCtx,
    out_vals: &mut Vec<i64>,
    out_valid: &mut Vec<u8>,
) -> DataFusionResult<Option<bool>> {
    let mut sink = I64ChunkSink {
        validity,
        off,
        row_idx: 0,
        out_vals,
        out_valid,
        any_null: false,
    };
    let map_err = |e| DataFusionError::External(Box::new(e));
    let handled = match sliced.dtype() {
        DType::Primitive(PType::I8, _) => {
            let mut s = [0i8; FL_CHUNK_SIZE];
            unpack_primitive_chunks(sliced, &mut s, ctx, |c| sink.push_chunk(c, i64::from))
                .map_err(map_err)?
        }
        DType::Primitive(PType::I16, _) => {
            let mut s = [0i16; FL_CHUNK_SIZE];
            unpack_primitive_chunks(sliced, &mut s, ctx, |c| sink.push_chunk(c, i64::from))
                .map_err(map_err)?
        }
        DType::Primitive(PType::I32, _) => {
            let mut s = [0i32; FL_CHUNK_SIZE];
            unpack_primitive_chunks(sliced, &mut s, ctx, |c| sink.push_chunk(c, i64::from))
                .map_err(map_err)?
        }
        DType::Primitive(PType::I64, _) => {
            let mut s = [0i64; FL_CHUNK_SIZE];
            unpack_primitive_chunks(sliced, &mut s, ctx, |c| sink.push_chunk(c, |v| v))
                .map_err(map_err)?
        }
        DType::Primitive(PType::U8, _) => {
            let mut s = [0u8; FL_CHUNK_SIZE];
            unpack_primitive_chunks(sliced, &mut s, ctx, |c| sink.push_chunk(c, i64::from))
                .map_err(map_err)?
        }
        DType::Primitive(PType::U16, _) => {
            let mut s = [0u16; FL_CHUNK_SIZE];
            unpack_primitive_chunks(sliced, &mut s, ctx, |c| sink.push_chunk(c, i64::from))
                .map_err(map_err)?
        }
        DType::Primitive(PType::U32, _) => {
            let mut s = [0u32; FL_CHUNK_SIZE];
            unpack_primitive_chunks(sliced, &mut s, ctx, |c| sink.push_chunk(c, i64::from))
                .map_err(map_err)?
        }
        DType::Primitive(PType::U64, _) => {
            let mut s = [0u64; FL_CHUNK_SIZE];
            unpack_primitive_chunks(sliced, &mut s, ctx, |c| {
                sink.push_chunk(c, u64::cast_signed);
            })
            .map_err(map_err)?
        }
        _ => false,
    };
    Ok(handled.then_some(sink.any_null))
}

/// Resolves a cached primitive dictionary segment as signed `i64`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary code visitation fails.
fn resolve_i64_dict(
    codes: &DictCodes,
    codes_validity: &Mask,
    cached: &CachedPrimDict,
    range: (usize, usize),
    ctx: &mut ExecutionCtx,
    out_vals: &mut Vec<i64>,
    out_valid: &mut Vec<u8>,
) -> DataFusionResult<bool> {
    let vals = &cached.values;
    let dict_val = &cached.validity;
    match vals.ptype() {
        PType::I8 => copy_dict_i64(
            codes,
            (codes_validity, dict_val),
            vals.as_slice::<i8>(),
            range,
            ctx,
            (out_vals, out_valid),
            i64::from,
        ),
        PType::I16 => copy_dict_i64(
            codes,
            (codes_validity, dict_val),
            vals.as_slice::<i16>(),
            range,
            ctx,
            (out_vals, out_valid),
            i64::from,
        ),
        PType::I32 => copy_dict_i64(
            codes,
            (codes_validity, dict_val),
            vals.as_slice::<i32>(),
            range,
            ctx,
            (out_vals, out_valid),
            i64::from,
        ),
        PType::I64 => copy_dict_i64(
            codes,
            (codes_validity, dict_val),
            vals.as_slice::<i64>(),
            range,
            ctx,
            (out_vals, out_valid),
            |v| v,
        ),
        PType::U8 => copy_dict_i64(
            codes,
            (codes_validity, dict_val),
            vals.as_slice::<u8>(),
            range,
            ctx,
            (out_vals, out_valid),
            i64::from,
        ),
        PType::U16 => copy_dict_i64(
            codes,
            (codes_validity, dict_val),
            vals.as_slice::<u16>(),
            range,
            ctx,
            (out_vals, out_valid),
            i64::from,
        ),
        PType::U32 => copy_dict_i64(
            codes,
            (codes_validity, dict_val),
            vals.as_slice::<u32>(),
            range,
            ctx,
            (out_vals, out_valid),
            i64::from,
        ),
        PType::U64 => copy_dict_i64(
            codes,
            (codes_validity, dict_val),
            vals.as_slice::<u64>(),
            range,
            ctx,
            (out_vals, out_valid),
            u64::cast_signed,
        ),
        _ => {
            out_vals.resize(range.1, 0);
            out_valid.resize(range.1, 0);
            Ok(range.1 > 0)
        }
    }
}

/// Visits dictionary codes and writes converted `i64` values and validity flags.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary code visitation fails.
#[inline]
fn copy_dict_i64<S: Copy>(
    codes: &DictCodes,
    (codes_validity, dict_validity): (&Mask, &Mask),
    dvals: &[S],
    (off, len): (usize, usize),
    ctx: &mut ExecutionCtx,
    (out_vals, out_valid): (&mut Vec<i64>, &mut Vec<u8>),
    conv: impl Fn(S) -> i64,
) -> DataFusionResult<bool> {
    if codes_validity.all_true() && dict_validity.all_true() {
        visit_dict_codes(codes, off, len, ctx, |_, code| {
            out_vals.push(conv(dvals[code]));
        })?;
        return Ok(false);
    }
    out_valid.reserve(len);
    let mut any_null = false;
    visit_dict_codes(codes, off, len, ctx, |r, code| {
        if codes_validity.value(off + r) && dict_validity.value(code) {
            out_vals.push(conv(dvals[code]));
            out_valid.push(1);
        } else {
            out_vals.push(0);
            out_valid.push(0);
            any_null = true;
        }
    })?;
    Ok(any_null)
}

/// Resolves a run-end encoded column segment as signed `i64`.
fn resolve_i64_run_end(
    ends: &PrimitiveArray,
    values: &PrimitiveArray,
    values_validity: &Mask,
    range: (usize, usize),
    out_vals: &mut Vec<i64>,
    out_valid: &mut Vec<u8>,
) -> bool {
    match values.ptype() {
        PType::I8 => copy_run_end_i64(
            ends,
            values.as_slice::<i8>(),
            values_validity,
            range,
            (out_vals, out_valid),
            i64::from,
        ),
        PType::I16 => copy_run_end_i64(
            ends,
            values.as_slice::<i16>(),
            values_validity,
            range,
            (out_vals, out_valid),
            i64::from,
        ),
        PType::I32 => copy_run_end_i64(
            ends,
            values.as_slice::<i32>(),
            values_validity,
            range,
            (out_vals, out_valid),
            i64::from,
        ),
        PType::I64 => copy_run_end_i64(
            ends,
            values.as_slice::<i64>(),
            values_validity,
            range,
            (out_vals, out_valid),
            |v| v,
        ),
        PType::U8 => copy_run_end_i64(
            ends,
            values.as_slice::<u8>(),
            values_validity,
            range,
            (out_vals, out_valid),
            i64::from,
        ),
        PType::U16 => copy_run_end_i64(
            ends,
            values.as_slice::<u16>(),
            values_validity,
            range,
            (out_vals, out_valid),
            i64::from,
        ),
        PType::U32 => copy_run_end_i64(
            ends,
            values.as_slice::<u32>(),
            values_validity,
            range,
            (out_vals, out_valid),
            i64::from,
        ),
        PType::U64 => copy_run_end_i64(
            ends,
            values.as_slice::<u64>(),
            values_validity,
            range,
            (out_vals, out_valid),
            u64::cast_signed,
        ),
        _ => {
            out_vals.resize(range.1, 0);
            out_valid.resize(range.1, 0);
            range.1 > 0
        }
    }
}

/// Expands typed run-end values into `out_vals` and `out_valid`.
#[inline]
fn copy_run_end_i64<S: Copy>(
    ends: &PrimitiveArray,
    vals: &[S],
    values_validity: &Mask,
    (off, len): (usize, usize),
    (out_vals, out_valid): (&mut Vec<i64>, &mut Vec<u8>),
    conv: impl Fn(S) -> i64,
) -> bool {
    if values_validity.all_true() {
        visit_run_ends(ends, off, len, |run_idx, _, run_len| {
            out_vals.resize(out_vals.len() + run_len, conv(vals[run_idx]));
        });
        return false;
    }
    out_valid.reserve(len);
    let mut any_null = false;
    visit_run_ends(ends, off, len, |run_idx, _, run_len| {
        if values_validity.value(run_idx) {
            out_vals.resize(out_vals.len() + run_len, conv(vals[run_idx]));
            out_valid.resize(out_valid.len() + run_len, 1);
        } else {
            out_vals.resize(out_vals.len() + run_len, 0);
            out_valid.resize(out_valid.len() + run_len, 0);
            any_null = true;
        }
    });
    any_null
}

/// Resolves an Arrow fallback array segment as signed `i64`.
fn resolve_i64_arrow(
    arr: &dyn Array,
    range: (usize, usize),
    out_vals: &mut Vec<i64>,
    out_valid: &mut Vec<u8>,
) -> bool {
    let fast = match arr.data_type() {
        DataType::Int8 => {
            try_copy_arrow_prim::<Int8Type, _>(arr, range, out_vals, out_valid, i64::from)
        }
        DataType::Int16 => {
            try_copy_arrow_prim::<Int16Type, _>(arr, range, out_vals, out_valid, i64::from)
        }
        DataType::Int32 => {
            try_copy_arrow_prim::<Int32Type, _>(arr, range, out_vals, out_valid, i64::from)
        }
        DataType::Int64 => try_copy_arrow_exact::<Int64Type>(arr, range, out_vals, out_valid),
        DataType::UInt8 => {
            try_copy_arrow_prim::<UInt8Type, _>(arr, range, out_vals, out_valid, i64::from)
        }
        DataType::UInt16 => {
            try_copy_arrow_prim::<UInt16Type, _>(arr, range, out_vals, out_valid, i64::from)
        }
        DataType::UInt32 => {
            try_copy_arrow_prim::<UInt32Type, _>(arr, range, out_vals, out_valid, i64::from)
        }
        DataType::UInt64 => {
            try_copy_arrow_prim::<UInt64Type, _>(arr, range, out_vals, out_valid, u64::cast_signed)
        }
        DataType::Date32 => {
            try_copy_arrow_prim::<Date32Type, _>(arr, range, out_vals, out_valid, i64::from)
        }
        DataType::Date64 => {
            try_copy_arrow_prim::<Date64Type, _>(arr, range, out_vals, out_valid, |v| v)
        }
        DataType::Timestamp(TimeUnit::Second, _) => {
            try_copy_arrow_prim::<TimestampSecondType, _>(arr, range, out_vals, out_valid, |v| v)
        }
        DataType::Timestamp(TimeUnit::Millisecond, _) => try_copy_arrow_prim::<
            TimestampMillisecondType,
            _,
        >(
            arr, range, out_vals, out_valid, |v| v
        ),
        DataType::Timestamp(TimeUnit::Microsecond, _) => try_copy_arrow_prim::<
            TimestampMicrosecondType,
            _,
        >(
            arr, range, out_vals, out_valid, |v| v
        ),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => try_copy_arrow_prim::<
            TimestampNanosecondType,
            _,
        >(
            arr, range, out_vals, out_valid, |v| v
        ),
        _ => None,
    };
    fast.unwrap_or_else(|| copy_arrow_fallback::<i64>(arr, range, out_vals, out_valid))
}

/// Copies a decoded [`PrimitiveArray`] starting at index `0` while reading
/// validity bits from `validity` at `off + r`.
fn copy_prim_fallback_with_mask<T: ScalarSegmentCodec>(
    prim: &PrimitiveArray,
    validity: &Mask,
    (off, len): (usize, usize),
    out_vals: &mut Vec<T>,
    out_valid: &mut Vec<u8>,
) -> bool {
    if validity.all_true() {
        for r in 0..len {
            out_vals.push(T::read_prim(prim, r).unwrap_or(T::ZERO));
        }
        return false;
    }
    out_valid.reserve(len);
    let mut any_null = false;
    for r in 0..len {
        if validity.value(off + r) {
            out_vals.push(T::read_prim(prim, r).unwrap_or(T::ZERO));
            out_valid.push(1);
        } else {
            out_vals.push(T::ZERO);
            out_valid.push(0);
            any_null = true;
        }
    }
    any_null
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
            Ok(copy_prim_fallback_with_mask(
                &prim,
                validity,
                (off, len),
                out_vals,
                out_valid,
            ))
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            offset,
            ..
        } => {
            let cached = dict_cache.get_or_decode_prim(values, ctx)?;
            resolve_typed_dict(
                codes,
                codes_validity,
                cached,
                (*offset, len),
                ctx,
                out_vals,
                out_valid,
            )
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            ..
        } => Ok(resolve_typed_run_end(
            ends,
            values,
            values_validity,
            (*offset, len),
            out_vals,
            out_valid,
        )),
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

/// Resolves a primitive dictionary segment through [`ScalarSegmentCodec`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary code visitation fails.
fn resolve_typed_dict<T: ScalarSegmentCodec>(
    codes: &DictCodes,
    codes_validity: &Mask,
    cached: &CachedPrimDict,
    (off, len): (usize, usize),
    ctx: &mut ExecutionCtx,
    out_vals: &mut Vec<T>,
    out_valid: &mut Vec<u8>,
) -> DataFusionResult<bool> {
    if codes_validity.all_true() && cached.validity.all_true() {
        visit_dict_codes(codes, off, len, ctx, |_, code| {
            out_vals.push(T::read_prim(&cached.values, code).unwrap_or(T::ZERO));
        })?;
        return Ok(false);
    }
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

/// Resolves a run-end encoded column segment through [`ScalarSegmentCodec`].
fn resolve_typed_run_end<T: ScalarSegmentCodec>(
    ends: &PrimitiveArray,
    values: &PrimitiveArray,
    values_validity: &Mask,
    (off, len): (usize, usize),
    out_vals: &mut Vec<T>,
    out_valid: &mut Vec<u8>,
) -> bool {
    if values_validity.all_true() {
        visit_run_ends(ends, off, len, |run_idx, _, run_len| {
            let v = T::read_prim(values, run_idx).unwrap_or(T::ZERO);
            out_vals.resize(out_vals.len() + run_len, v);
        });
        return false;
    }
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
    any_null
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

/// Reads element `idx` of a Vortex [`PrimitiveArray`] as signed `Option<i64>`.
#[inline]
pub(in super::super) fn read_prim_i64(array: &PrimitiveArray, idx: usize) -> Option<i64> {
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
pub(in super::super) fn read_prim_u64(array: &PrimitiveArray, idx: usize) -> Option<u64> {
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
pub(in super::super) fn read_prim_f64(array: &PrimitiveArray, idx: usize) -> Option<f64> {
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
pub(in super::super) fn read_arrow_i64(array: &dyn arrow::array::Array, idx: usize) -> Option<i64> {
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
