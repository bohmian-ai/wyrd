//! Fixed-width key bit-packing into `u128` words.

use arrow::array::{
    Array as _, BooleanArray, Date32Array, Date64Array, Float32Array, Float64Array, Int8Array,
    Int16Array, Int32Array, Int64Array, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array,
    UInt64Array,
};
use arrow::datatypes::{DataType, TimeUnit};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::ExecutionCtx;
use vortex::array::arrays::PrimitiveArray;
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{FL_CHUNK_SIZE, unpack_primitive_chunks};
use vortex::scalar::Scalar;

use super::super::key_layout::FixedKeyCol;
use super::dictionary::DictValuesCache;
use super::read::{read_arrow_i64, visit_dict_codes, visit_run_ends};
use super::{DecodedSegment, VortexColumn};

macro_rules! downcast_prim {
    ($array:expr, $idx:expr, $ty:ty, $f:expr) => {
        $array
            .as_any()
            .downcast_ref::<$ty>()
            .map(|a| ($f)(a.value($idx)))
    };
}

/// Packing mode controlling buffer initialization and IEEE-754 float bit
/// handling in [`pack_fixed_col_into_u128`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PackColMode {
    /// When `true`, clears and populates `out`; when `false`, ORs bits into
    /// existing words of `out`.
    pub(crate) is_first: bool,
    /// When `true` (GROUP BY keys), canonicalizes `-0.0` to `+0.0` and all
    /// `NaN` bit patterns to a single canonical `NaN`. When `false` (inline
    /// aggregate payloads), preserves raw IEEE-754 bits so `MIN`/`MAX`
    /// `total_cmp` distinguishes `-0.0` and negative `NaN`s.
    pub(crate) canonicalize_floats: bool,
}

/// Packs one fixed-width column from `seg` (described by `key_col`)
/// directly into `out` (`u128` words), hoisting `VortexColumn`, `PType`, `Dict`
/// code `PType`, and nullability checks outside the row loop and avoiding
/// zero-`memset` when `mode.is_first == true`.
///
/// When `out_valid` is `Some(v)`, records per-row validity (`1` = non-null,
/// `0` = null) ONLY if at least one `NULL` is observed, returning `Ok(has_nulls)`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if primitive dictionary decoding fails.
///
/// # Panics
///
/// Panics if `key_col.proj_col` is out of bounds for `seg.columns`, if the
/// column's backing buffer is shorter than `offset + seg.len`, or if
/// `mode.is_first` is `false` and `out.len() < seg.len`.
pub(crate) fn pack_fixed_col_into_u128(
    seg: &DecodedSegment,
    key_col: &FixedKeyCol,
    mode: PackColMode,
    dict_cache: &mut DictValuesCache,
    ctx: &mut ExecutionCtx,
    out: &mut Vec<u128>,
    mut out_valid: Option<&mut Vec<u8>>,
) -> DataFusionResult<bool> {
    let is_first = mode.is_first;
    let canonicalize_floats = mode.canonicalize_floats;
    let col = &seg.columns[key_col.proj_col];
    let dt = &key_col.data_type;
    let len = seg.len;
    let mask = if key_col.bit_width == 64 {
        u64::MAX
    } else {
        (1u64 << key_col.bit_width) - 1
    };
    let null_mask = key_col.null_bit.map_or(0u128, |nb| 1u128 << nb);
    let shift = key_col.bit_offset;
    if is_first {
        out.clear();
        out.reserve(len);
    }
    if let Some(v) = out_valid.as_deref_mut() {
        v.clear();
    }
    let mut any_null = false;

    macro_rules! pack_slice {
        ($slice:expr, $validity:expr, $off:expr, $to_bits:expr) => {{
            let vals = &$slice[$off..$off + len];
            if $validity.all_true() {
                if is_first {
                    if null_mask == 0 && shift == 0 {
                        out.extend(vals.iter().map(|&v| u128::from(($to_bits)(v) & mask)));
                    } else {
                        out.extend(
                            vals.iter()
                                .map(|&v| null_mask | (u128::from(($to_bits)(v) & mask) << shift)),
                        );
                    }
                } else {
                    for (word, &v) in out.iter_mut().zip(vals.iter()) {
                        let bits: u64 = ($to_bits)(v);
                        *word |= null_mask | (u128::from(bits & mask) << shift);
                    }
                }
            } else if let Some(valid_out) = out_valid.as_deref_mut() {
                valid_out.reserve(len);
                if is_first {
                    for (r, &v) in vals.iter().enumerate() {
                        if $validity.value($off + r) {
                            let bits: u64 = ($to_bits)(v);
                            out.push(null_mask | (u128::from(bits & mask) << shift));
                            valid_out.push(1);
                        } else {
                            out.push(0);
                            valid_out.push(0);
                            any_null = true;
                        }
                    }
                } else {
                    for (r, &v) in vals.iter().enumerate() {
                        if $validity.value($off + r) {
                            let bits: u64 = ($to_bits)(v);
                            out[r] |= null_mask | (u128::from(bits & mask) << shift);
                            valid_out.push(1);
                        } else {
                            valid_out.push(0);
                            any_null = true;
                        }
                    }
                }
            } else if is_first {
                for (r, &v) in vals.iter().enumerate() {
                    if $validity.value($off + r) {
                        let bits: u64 = ($to_bits)(v);
                        out.push(null_mask | (u128::from(bits & mask) << shift));
                    } else {
                        out.push(0);
                    }
                }
            } else {
                for (r, &v) in vals.iter().enumerate() {
                    if $validity.value($off + r) {
                        let bits: u64 = ($to_bits)(v);
                        out[r] |= null_mask | (u128::from(bits & mask) << shift);
                    }
                }
            }
        }};
    }

    macro_rules! pack_dict_with_vals {
        ($codes:expr, $codes_val:expr, $off:expr, $dict_val:expr, $dvals:expr, $to_bits:expr) => {{
            let both_valid = $codes_val.all_true() && $dict_val.all_true();
            if both_valid {
                if is_first {
                    visit_dict_codes($codes, $off, len, ctx, |_, code| {
                        let bits: u64 = ($to_bits)($dvals[code]);
                        out.push(null_mask | (u128::from(bits & mask) << shift));
                    })?;
                } else {
                    visit_dict_codes($codes, $off, len, ctx, |r, code| {
                        let bits: u64 = ($to_bits)($dvals[code]);
                        out[r] |= null_mask | (u128::from(bits & mask) << shift);
                    })?;
                }
            } else if let Some(valid_out) = out_valid.as_deref_mut() {
                valid_out.reserve(len);
                if is_first {
                    visit_dict_codes($codes, $off, len, ctx, |r, code| {
                        if $codes_val.value($off + r) && $dict_val.value(code) {
                            let bits: u64 = ($to_bits)($dvals[code]);
                            out.push(null_mask | (u128::from(bits & mask) << shift));
                            valid_out.push(1);
                        } else {
                            out.push(0);
                            valid_out.push(0);
                            any_null = true;
                        }
                    })?;
                } else {
                    visit_dict_codes($codes, $off, len, ctx, |r, code| {
                        if $codes_val.value($off + r) && $dict_val.value(code) {
                            let bits: u64 = ($to_bits)($dvals[code]);
                            out[r] |= null_mask | (u128::from(bits & mask) << shift);
                            valid_out.push(1);
                        } else {
                            valid_out.push(0);
                            any_null = true;
                        }
                    })?;
                }
            } else if is_first {
                visit_dict_codes($codes, $off, len, ctx, |r, code| {
                    if $codes_val.value($off + r) && $dict_val.value(code) {
                        let bits: u64 = ($to_bits)($dvals[code]);
                        out.push(null_mask | (u128::from(bits & mask) << shift));
                    } else {
                        out.push(0);
                    }
                })?;
            } else {
                visit_dict_codes($codes, $off, len, ctx, |r, code| {
                    if $codes_val.value($off + r) && $dict_val.value(code) {
                        let bits: u64 = ($to_bits)($dvals[code]);
                        out[r] |= null_mask | (u128::from(bits & mask) << shift);
                    }
                })?;
            }
        }};
    }

    match col {
        VortexColumn::Primitive {
            array,
            validity,
            offset,
            ..
        } => {
            let off = *offset;
            match array.ptype() {
                PType::I8 => {
                    pack_slice!(array.as_slice::<i8>(), validity, off, |v: i8| u64::from(
                        v.cast_unsigned()
                    ));
                }
                PType::I16 => {
                    pack_slice!(array.as_slice::<i16>(), validity, off, |v: i16| u64::from(
                        v.cast_unsigned()
                    ));
                }
                PType::I32 => {
                    pack_slice!(array.as_slice::<i32>(), validity, off, |v: i32| u64::from(
                        v.cast_unsigned()
                    ));
                }
                PType::I64 => {
                    pack_slice!(array.as_slice::<i64>(), validity, off, i64::cast_unsigned);
                }
                PType::U8 => {
                    pack_slice!(array.as_slice::<u8>(), validity, off, u64::from);
                }
                PType::U16 => {
                    pack_slice!(array.as_slice::<u16>(), validity, off, u64::from);
                }
                PType::U32 => {
                    pack_slice!(array.as_slice::<u32>(), validity, off, u64::from);
                }
                PType::U64 => {
                    pack_slice!(array.as_slice::<u64>(), validity, off, |v: u64| v);
                }
                PType::F32 => {
                    if canonicalize_floats {
                        pack_slice!(array.as_slice::<f32>(), validity, off, |v: f32| u64::from(
                            canonical_f32_bits(v)
                        ));
                    } else {
                        pack_slice!(array.as_slice::<f32>(), validity, off, |v: f32| u64::from(
                            v.to_bits()
                        ));
                    }
                }
                PType::F64 => {
                    if canonicalize_floats {
                        pack_slice!(array.as_slice::<f64>(), validity, off, canonical_f64_bits);
                    } else {
                        pack_slice!(array.as_slice::<f64>(), validity, off, f64::to_bits);
                    }
                }
                PType::F16 => {
                    if is_first {
                        out.resize(len, 0);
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
            if !validity.all_true()
                && let Some(valid_out) = out_valid.as_deref_mut()
            {
                valid_out.reserve(len);
            }
            macro_rules! pack_packed_int {
                ($ty:ty, $to_bits:expr) => {{
                    let mut scratch = [<$ty>::default(); FL_CHUNK_SIZE];
                    let mut row_idx = 0usize;
                    unpack_primitive_chunks(&sliced, &mut scratch, ctx, |chunk| {
                        if validity.all_true() {
                            if is_first {
                                for &v in chunk {
                                    let bits: u64 = ($to_bits)(v);
                                    out.push(null_mask | (u128::from(bits & mask) << shift));
                                }
                            } else {
                                for &v in chunk {
                                    let bits: u64 = ($to_bits)(v);
                                    out[row_idx] |= null_mask | (u128::from(bits & mask) << shift);
                                    row_idx += 1;
                                }
                            }
                        } else if let Some(valid_out) = out_valid.as_deref_mut() {
                            for &v in chunk {
                                if validity.value(off + row_idx) {
                                    let bits: u64 = ($to_bits)(v);
                                    let word = null_mask | (u128::from(bits & mask) << shift);
                                    if is_first {
                                        out.push(word);
                                    } else {
                                        out[row_idx] |= word;
                                    }
                                    valid_out.push(1);
                                } else {
                                    if is_first {
                                        out.push(0);
                                    }
                                    valid_out.push(0);
                                    any_null = true;
                                }
                                row_idx += 1;
                            }
                        } else {
                            for &v in chunk {
                                if validity.value(off + row_idx) {
                                    let bits: u64 = ($to_bits)(v);
                                    let word = null_mask | (u128::from(bits & mask) << shift);
                                    if is_first {
                                        out.push(word);
                                    } else {
                                        out[row_idx] |= word;
                                    }
                                } else if is_first {
                                    out.push(0);
                                }
                                row_idx += 1;
                            }
                        }
                    })
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                }};
            }
            let handled = match sliced.dtype() {
                DType::Primitive(PType::I8, _) => {
                    pack_packed_int!(i8, |v: i8| u64::from(v.cast_unsigned()))
                }
                DType::Primitive(PType::I16, _) => {
                    pack_packed_int!(i16, |v: i16| u64::from(v.cast_unsigned()))
                }
                DType::Primitive(PType::I32, _) => {
                    pack_packed_int!(i32, |v: i32| u64::from(v.cast_unsigned()))
                }
                DType::Primitive(PType::I64, _) => pack_packed_int!(i64, i64::cast_unsigned),
                DType::Primitive(PType::U8, _) => pack_packed_int!(u8, u64::from),
                DType::Primitive(PType::U16, _) => pack_packed_int!(u16, u64::from),
                DType::Primitive(PType::U32, _) => pack_packed_int!(u32, u64::from),
                DType::Primitive(PType::U64, _) => pack_packed_int!(u64, |v: u64| v),
                _ => false,
            };
            if !handled {
                let prim = sliced
                    .execute::<PrimitiveArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let val_slice = validity.slice(off..off + len);
                match prim.ptype() {
                    PType::I8 => {
                        pack_slice!(prim.as_slice::<i8>(), val_slice, 0, |v: i8| u64::from(
                            v.cast_unsigned()
                        ));
                    }
                    PType::I16 => {
                        pack_slice!(prim.as_slice::<i16>(), val_slice, 0, |v: i16| u64::from(
                            v.cast_unsigned()
                        ));
                    }
                    PType::I32 => {
                        pack_slice!(prim.as_slice::<i32>(), val_slice, 0, |v: i32| u64::from(
                            v.cast_unsigned()
                        ));
                    }
                    PType::I64 => {
                        pack_slice!(prim.as_slice::<i64>(), val_slice, 0, i64::cast_unsigned);
                    }
                    PType::U8 => {
                        pack_slice!(prim.as_slice::<u8>(), val_slice, 0, u64::from);
                    }
                    PType::U16 => {
                        pack_slice!(prim.as_slice::<u16>(), val_slice, 0, u64::from);
                    }
                    PType::U32 => {
                        pack_slice!(prim.as_slice::<u32>(), val_slice, 0, u64::from);
                    }
                    PType::U64 => {
                        pack_slice!(prim.as_slice::<u64>(), val_slice, 0, |v: u64| v);
                    }
                    _ => {
                        if is_first {
                            out.resize(len, 0);
                        }
                    }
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
            macro_rules! pack_runend {
                ($vals:expr, $to_bits:expr) => {{
                    let vals = $vals;
                    if let Some(valid_out) = out_valid {
                        valid_out.reserve(len);
                        visit_run_ends(ends, off, len, |run_idx, row_start, run_len| {
                            if all_valid || values_validity.value(run_idx) {
                                let bits: u64 = ($to_bits)(vals[run_idx]);
                                let word = null_mask | (u128::from(bits & mask) << shift);
                                if is_first {
                                    out.resize(out.len() + run_len, word);
                                } else if word != 0 {
                                    for w in &mut out[row_start..row_start + run_len] {
                                        *w |= word;
                                    }
                                }
                                valid_out.resize(valid_out.len() + run_len, 1);
                            } else {
                                if is_first {
                                    out.resize(out.len() + run_len, 0);
                                }
                                valid_out.resize(valid_out.len() + run_len, 0);
                                any_null = true;
                            }
                        });
                    } else {
                        visit_run_ends(ends, off, len, |run_idx, row_start, run_len| {
                            if all_valid || values_validity.value(run_idx) {
                                let bits: u64 = ($to_bits)(vals[run_idx]);
                                let word = null_mask | (u128::from(bits & mask) << shift);
                                if is_first {
                                    out.resize(out.len() + run_len, word);
                                } else if word != 0 {
                                    for w in &mut out[row_start..row_start + run_len] {
                                        *w |= word;
                                    }
                                }
                            } else if is_first {
                                out.resize(out.len() + run_len, 0);
                            }
                        });
                    }
                }};
            }
            match values.ptype() {
                PType::I8 => {
                    pack_runend!(values.as_slice::<i8>(), |v: i8| u64::from(
                        v.cast_unsigned()
                    ));
                }
                PType::I16 => {
                    pack_runend!(values.as_slice::<i16>(), |v: i16| u64::from(
                        v.cast_unsigned()
                    ));
                }
                PType::I32 => {
                    pack_runend!(values.as_slice::<i32>(), |v: i32| u64::from(
                        v.cast_unsigned()
                    ));
                }
                PType::I64 => {
                    pack_runend!(values.as_slice::<i64>(), i64::cast_unsigned);
                }
                PType::U8 => {
                    pack_runend!(values.as_slice::<u8>(), u64::from);
                }
                PType::U16 => {
                    pack_runend!(values.as_slice::<u16>(), u64::from);
                }
                PType::U32 => {
                    pack_runend!(values.as_slice::<u32>(), u64::from);
                }
                PType::U64 => {
                    pack_runend!(values.as_slice::<u64>(), |v: u64| v);
                }
                PType::F32 => {
                    if canonicalize_floats {
                        pack_runend!(values.as_slice::<f32>(), |v: f32| u64::from(
                            canonical_f32_bits(v)
                        ));
                    } else {
                        pack_runend!(values.as_slice::<f32>(), |v: f32| u64::from(v.to_bits()));
                    }
                }
                PType::F64 => {
                    if canonicalize_floats {
                        pack_runend!(values.as_slice::<f64>(), canonical_f64_bits);
                    } else {
                        pack_runend!(values.as_slice::<f64>(), f64::to_bits);
                    }
                }
                PType::F16 => {
                    if is_first {
                        out.resize(len, 0);
                    }
                }
            }
        }
        VortexColumn::Constant { scalar, .. } => {
            let opt_bits = scalar_as_fixed_bits(scalar, dt, canonicalize_floats);
            let word =
                opt_bits.map_or(0u128, |bits| null_mask | (u128::from(bits & mask) << shift));
            if is_first {
                out.resize(len, word);
            } else if word != 0 {
                for w in out.iter_mut() {
                    *w |= word;
                }
            }
            if opt_bits.is_none() && len > 0 {
                if let Some(valid_out) = out_valid {
                    valid_out.resize(len, 0);
                }
                any_null = true;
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
            match cached.values.ptype() {
                PType::I8 => {
                    let dvals = cached.values.as_slice::<i8>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        |v: i8| u64::from(v.cast_unsigned())
                    );
                }
                PType::I16 => {
                    let dvals = cached.values.as_slice::<i16>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        |v: i16| u64::from(v.cast_unsigned())
                    );
                }
                PType::I32 => {
                    let dvals = cached.values.as_slice::<i32>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        |v: i32| u64::from(v.cast_unsigned())
                    );
                }
                PType::I64 => {
                    let dvals = cached.values.as_slice::<i64>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        i64::cast_unsigned
                    );
                }
                PType::U8 => {
                    let dvals = cached.values.as_slice::<u8>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        u64::from
                    );
                }
                PType::U16 => {
                    let dvals = cached.values.as_slice::<u16>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        u64::from
                    );
                }
                PType::U32 => {
                    let dvals = cached.values.as_slice::<u32>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        u64::from
                    );
                }
                PType::U64 => {
                    let dvals = cached.values.as_slice::<u64>();
                    pack_dict_with_vals!(
                        codes,
                        codes_validity,
                        off,
                        cached.validity,
                        dvals,
                        |v: u64| v
                    );
                }
                PType::F32 => {
                    let dvals = cached.values.as_slice::<f32>();
                    if canonicalize_floats {
                        pack_dict_with_vals!(
                            codes,
                            codes_validity,
                            off,
                            cached.validity,
                            dvals,
                            |v: f32| u64::from(canonical_f32_bits(v))
                        );
                    } else {
                        pack_dict_with_vals!(
                            codes,
                            codes_validity,
                            off,
                            cached.validity,
                            dvals,
                            |v: f32| u64::from(v.to_bits())
                        );
                    }
                }
                PType::F64 => {
                    let dvals = cached.values.as_slice::<f64>();
                    if canonicalize_floats {
                        pack_dict_with_vals!(
                            codes,
                            codes_validity,
                            off,
                            cached.validity,
                            dvals,
                            canonical_f64_bits
                        );
                    } else {
                        pack_dict_with_vals!(
                            codes,
                            codes_validity,
                            off,
                            cached.validity,
                            dvals,
                            f64::to_bits
                        );
                    }
                }
                PType::F16 => {
                    if is_first {
                        out.resize(len, 0);
                    }
                }
            }
        }
        VortexColumn::OnPair { .. } => {
            if is_first {
                out.resize(len, 0);
            }
            if len > 0 {
                if let Some(valid_out) = out_valid {
                    valid_out.resize(len, 0);
                }
                any_null = true;
            }
        }
        VortexColumn::ArrowFallback { array, offset, .. } => {
            let arr = array.as_ref();
            let off = *offset;
            let no_nulls = arr.null_count() == 0;

            macro_rules! pack_arrow_prim {
                ($arr_ty:ty, $to_bits:expr) => {{
                    if let Some(typed) = arr.as_any().downcast_ref::<$arr_ty>() {
                        let vals = &typed.values()[off..off + len];
                        if no_nulls {
                            if is_first {
                                if null_mask == 0 && shift == 0 {
                                    out.extend(
                                        vals.iter().map(|&v| u128::from(($to_bits)(v) & mask)),
                                    );
                                } else {
                                    out.extend(vals.iter().map(|&v| {
                                        null_mask | (u128::from(($to_bits)(v) & mask) << shift)
                                    }));
                                }
                            } else {
                                for (word, &v) in out.iter_mut().zip(vals.iter()) {
                                    let bits: u64 = ($to_bits)(v);
                                    *word |= null_mask | (u128::from(bits & mask) << shift);
                                }
                            }
                        } else if let Some(valid_out) = out_valid.as_deref_mut() {
                            valid_out.reserve(len);
                            if is_first {
                                for (r, &v) in vals.iter().enumerate() {
                                    if typed.is_valid(off + r) {
                                        let bits: u64 = ($to_bits)(v);
                                        out.push(null_mask | (u128::from(bits & mask) << shift));
                                        valid_out.push(1);
                                    } else {
                                        out.push(0);
                                        valid_out.push(0);
                                        any_null = true;
                                    }
                                }
                            } else {
                                for (r, &v) in vals.iter().enumerate() {
                                    if typed.is_valid(off + r) {
                                        let bits: u64 = ($to_bits)(v);
                                        out[r] |= null_mask | (u128::from(bits & mask) << shift);
                                        valid_out.push(1);
                                    } else {
                                        valid_out.push(0);
                                        any_null = true;
                                    }
                                }
                            }
                        } else if is_first {
                            for (r, &v) in vals.iter().enumerate() {
                                if typed.is_valid(off + r) {
                                    let bits: u64 = ($to_bits)(v);
                                    out.push(null_mask | (u128::from(bits & mask) << shift));
                                } else {
                                    out.push(0);
                                }
                            }
                        } else {
                            for (r, &v) in vals.iter().enumerate() {
                                if typed.is_valid(off + r) {
                                    let bits: u64 = ($to_bits)(v);
                                    out[r] |= null_mask | (u128::from(bits & mask) << shift);
                                }
                            }
                        }
                        true
                    } else {
                        false
                    }
                }};
            }

            let handled = match dt {
                DataType::Int8 => {
                    pack_arrow_prim!(Int8Array, |v: i8| u64::from(v.cast_unsigned()))
                }
                DataType::Int16 => {
                    pack_arrow_prim!(Int16Array, |v: i16| u64::from(v.cast_unsigned()))
                }
                DataType::Int32 => {
                    pack_arrow_prim!(Int32Array, |v: i32| u64::from(v.cast_unsigned()))
                }
                DataType::Int64 => pack_arrow_prim!(Int64Array, i64::cast_unsigned),
                DataType::UInt8 => pack_arrow_prim!(UInt8Array, u64::from),
                DataType::UInt16 => pack_arrow_prim!(UInt16Array, u64::from),
                DataType::UInt32 => pack_arrow_prim!(UInt32Array, u64::from),
                DataType::UInt64 => pack_arrow_prim!(UInt64Array, |v: u64| v),
                DataType::Date32 => {
                    pack_arrow_prim!(Date32Array, |v: i32| u64::from(v.cast_unsigned()))
                }
                DataType::Date64 => pack_arrow_prim!(Date64Array, i64::cast_unsigned),
                DataType::Timestamp(TimeUnit::Second, _) => {
                    pack_arrow_prim!(TimestampSecondArray, i64::cast_unsigned)
                }
                DataType::Timestamp(TimeUnit::Millisecond, _) => {
                    pack_arrow_prim!(TimestampMillisecondArray, i64::cast_unsigned)
                }
                DataType::Timestamp(TimeUnit::Microsecond, _) => {
                    pack_arrow_prim!(TimestampMicrosecondArray, i64::cast_unsigned)
                }
                DataType::Timestamp(TimeUnit::Nanosecond, _) => {
                    pack_arrow_prim!(TimestampNanosecondArray, i64::cast_unsigned)
                }
                DataType::Float32 => {
                    if canonicalize_floats {
                        pack_arrow_prim!(Float32Array, |v: f32| u64::from(canonical_f32_bits(v)))
                    } else {
                        pack_arrow_prim!(Float32Array, |v: f32| u64::from(v.to_bits()))
                    }
                }
                DataType::Float64 => {
                    if canonicalize_floats {
                        pack_arrow_prim!(Float64Array, canonical_f64_bits)
                    } else {
                        pack_arrow_prim!(Float64Array, f64::to_bits)
                    }
                }
                _ => false,
            };

            if !handled {
                if let Some(valid_out) = out_valid {
                    valid_out.reserve(len);
                    if is_first {
                        for r in 0..len {
                            if let Some(bits) =
                                read_arrow_fixed_bits(arr, off + r, dt, canonicalize_floats)
                            {
                                out.push(null_mask | (u128::from(bits & mask) << shift));
                                valid_out.push(1);
                            } else {
                                out.push(0);
                                valid_out.push(0);
                                any_null = true;
                            }
                        }
                    } else {
                        for (r, word) in out.iter_mut().enumerate().take(len) {
                            if let Some(bits) =
                                read_arrow_fixed_bits(arr, off + r, dt, canonicalize_floats)
                            {
                                *word |= null_mask | (u128::from(bits & mask) << shift);
                                valid_out.push(1);
                            } else {
                                valid_out.push(0);
                                any_null = true;
                            }
                        }
                    }
                } else if is_first {
                    for r in 0..len {
                        let word = read_arrow_fixed_bits(arr, off + r, dt, canonicalize_floats)
                            .map_or(0u128, |bits| null_mask | (u128::from(bits & mask) << shift));
                        out.push(word);
                    }
                } else {
                    for (r, word) in out.iter_mut().enumerate().take(len) {
                        if let Some(bits) =
                            read_arrow_fixed_bits(arr, off + r, dt, canonicalize_floats)
                        {
                            *word |= null_mask | (u128::from(bits & mask) << shift);
                        }
                    }
                }
            }
        }
    }
    Ok(any_null)
}

/// Canonicalizes `f32` bits for SQL grouping equality (`-0.0 -> +0.0`, all `NaN` identical).
#[inline]
pub(crate) fn canonical_f32_bits(v: f32) -> u32 {
    if v.is_nan() {
        f32::NAN.to_bits()
    } else if v == 0.0 {
        0.0f32.to_bits()
    } else {
        v.to_bits()
    }
}

/// Canonicalizes `f64` bits for SQL grouping equality (`-0.0 -> +0.0`, all `NaN` identical).
#[inline]
pub(crate) fn canonical_f64_bits(v: f64) -> u64 {
    if v.is_nan() {
        f64::NAN.to_bits()
    } else if v == 0.0 {
        0.0f64.to_bits()
    } else {
        v.to_bits()
    }
}

/// Extracts fixed-width bit representation of a [`Scalar`] matching `dt`.
#[inline]
fn scalar_as_fixed_bits(scalar: &Scalar, dt: &DataType, canonicalize_floats: bool) -> Option<u64> {
    if scalar.is_null() {
        return None;
    }
    if matches!(dt, DataType::Boolean) {
        return scalar.as_bool_opt()?.value().map(u64::from);
    }
    let p = scalar.as_primitive_opt()?;
    match dt {
        DataType::Int8 => p.as_::<i8>().map(|v| u64::from(v.cast_unsigned())),
        DataType::Int16 => p.as_::<i16>().map(|v| u64::from(v.cast_unsigned())),
        DataType::Int32 | DataType::Date32 => p.as_::<i32>().map(|v| u64::from(v.cast_unsigned())),
        DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => {
            p.as_::<i64>().map(i64::cast_unsigned)
        }
        DataType::UInt8 => p.as_::<u8>().map(u64::from),
        DataType::UInt16 => p.as_::<u16>().map(u64::from),
        DataType::UInt32 => p.as_::<u32>().map(u64::from),
        DataType::UInt64 => p.as_::<u64>(),
        DataType::Float32 => p.as_::<f32>().map(|v| {
            u64::from(if canonicalize_floats {
                canonical_f32_bits(v)
            } else {
                v.to_bits()
            })
        }),
        DataType::Float64 => p.as_::<f64>().map(|v| {
            if canonicalize_floats {
                canonical_f64_bits(v)
            } else {
                v.to_bits()
            }
        }),
        _ => None,
    }
}

/// Extracts fixed-width bit representation of an Arrow array element matching `dt`.
#[inline]
fn read_arrow_fixed_bits(
    array: &dyn arrow::array::Array,
    idx: usize,
    dt: &DataType,
    canonicalize_floats: bool,
) -> Option<u64> {
    if array.is_null(idx) {
        return None;
    }
    match dt {
        DataType::Boolean => downcast_prim!(array, idx, BooleanArray, u64::from),
        DataType::Int8 => {
            downcast_prim!(array, idx, Int8Array, |v: i8| u64::from(v.cast_unsigned()))
        }
        DataType::Int16 => {
            downcast_prim!(array, idx, Int16Array, |v: i16| u64::from(
                v.cast_unsigned()
            ))
        }
        DataType::Int32 => {
            downcast_prim!(array, idx, Int32Array, |v: i32| u64::from(
                v.cast_unsigned()
            ))
        }
        DataType::Int64 => downcast_prim!(array, idx, Int64Array, i64::cast_unsigned),
        DataType::UInt8 => downcast_prim!(array, idx, UInt8Array, u64::from),
        DataType::UInt16 => downcast_prim!(array, idx, UInt16Array, u64::from),
        DataType::UInt32 => downcast_prim!(array, idx, UInt32Array, u64::from),
        DataType::UInt64 => downcast_prim!(array, idx, UInt64Array, |v| v),
        DataType::Date32 => {
            downcast_prim!(array, idx, Date32Array, |v: i32| u64::from(
                v.cast_unsigned()
            ))
        }
        DataType::Date64 => downcast_prim!(array, idx, Date64Array, i64::cast_unsigned),
        DataType::Float32 => {
            downcast_prim!(array, idx, Float32Array, |v: f32| {
                u64::from(if canonicalize_floats {
                    canonical_f32_bits(v)
                } else {
                    v.to_bits()
                })
            })
        }
        DataType::Float64 => {
            downcast_prim!(array, idx, Float64Array, |v: f64| {
                if canonicalize_floats {
                    canonical_f64_bits(v)
                } else {
                    v.to_bits()
                }
            })
        }
        DataType::Timestamp(_, _) => read_arrow_i64(array, idx).map(i64::cast_unsigned),
        _ => None,
    }
}
