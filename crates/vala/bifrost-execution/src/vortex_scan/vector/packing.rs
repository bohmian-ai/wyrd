//! Fixed-width key bit-packing into `u128` words.

use arrow::array::{
    Array as _, ArrowPrimitiveType, BooleanArray, Date32Array, Date64Array, Float32Array,
    Float64Array, Int8Array, Int16Array, Int32Array, Int64Array,
    PrimitiveArray as ArrowPrimitiveArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow::datatypes::{
    DataType, Date32Type, Date64Type, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type,
    Int64Type, TimeUnit, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::arrays::PrimitiveArray;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::dtype::{DType, NativePType, PType};
use vortex::encodings::fastlanes::{FL_CHUNK_SIZE, unpack_primitive_chunks};
use vortex::mask::Mask;
use vortex::scalar::Scalar;

use super::dictionary::{CachedPrimDict, DictValuesCache};
use super::read::{read_arrow_i64, visit_dict_codes, visit_run_ends};
use super::{DecodedSegment, DictCodes, VortexColumn};
use crate::aggregate_exec::key_layout::FixedKeyCol;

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
    out_valid: Option<&mut Vec<u8>>,
) -> DataFusionResult<bool> {
    let col = &seg.columns[key_col.proj_col];
    let mut packer = FixedColPacker::new(key_col, seg.len, mode, out, out_valid);
    packer.pack_column(col, &key_col.data_type, dict_cache, ctx)?;
    Ok(packer.any_null)
}

/// Stateful bit-packer that encodes one fixed-width [`VortexColumn`] into
/// `u128` words and optional per-row validity bytes.
struct FixedColPacker<'a> {
    is_first: bool,
    canonicalize_floats: bool,
    len: usize,
    mask: u64,
    null_mask: u128,
    shift: u8,
    out: &'a mut Vec<u128>,
    out_valid: Option<&'a mut Vec<u8>>,
    any_null: bool,
}

impl<'a> FixedColPacker<'a> {
    /// Initializes output buffers and bit-packing parameters for one column segment.
    fn new(
        key_col: &FixedKeyCol,
        len: usize,
        mode: PackColMode,
        out: &'a mut Vec<u128>,
        mut out_valid: Option<&'a mut Vec<u8>>,
    ) -> Self {
        let mask = if key_col.bit_width == 64 {
            u64::MAX
        } else {
            (1u64 << key_col.bit_width) - 1
        };
        let null_mask = key_col.null_bit.map_or(0u128, |nb| 1u128 << nb);
        if mode.is_first {
            out.clear();
            out.reserve(len);
        }
        if let Some(v) = out_valid.as_deref_mut() {
            v.clear();
        }
        Self {
            is_first: mode.is_first,
            canonicalize_floats: mode.canonicalize_floats,
            len,
            mask,
            null_mask,
            shift: key_col.bit_offset,
            out,
            out_valid,
            any_null: false,
        }
    }

    /// Encodes `bits` into the target bit position with the column's validity bit.
    #[inline]
    fn word(&self, bits: u64) -> u128 {
        self.null_mask | (u128::from(bits & self.mask) << self.shift)
    }

    /// Dispatches packing across the concrete [`VortexColumn`] representation.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if packed integer unpacking or primitive
    /// dictionary decoding fails.
    fn pack_column(
        &mut self,
        col: &VortexColumn,
        dt: &DataType,
        dict_cache: &mut DictValuesCache,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        match col {
            VortexColumn::Primitive {
                array,
                validity,
                offset,
                ..
            } => self.pack_primitive(array, validity, *offset),
            VortexColumn::PackedPrimitive {
                array,
                validity,
                offset,
                ..
            } => self.pack_packed_primitive(array, validity, *offset, ctx)?,
            VortexColumn::RunEnd {
                ends,
                values,
                values_validity,
                offset,
                ..
            } => self.pack_run_end(ends, values, values_validity, *offset),
            VortexColumn::Constant { scalar, .. } => self.pack_constant(scalar, dt),
            VortexColumn::Dict {
                codes,
                codes_validity,
                values,
                offset,
                ..
            } => {
                let cached = dict_cache.get_or_decode_prim(values, ctx)?;
                self.pack_dict(codes, codes_validity, *offset, cached, ctx)?;
            }
            VortexColumn::OnPair { .. } => self.pack_all_null(),
            VortexColumn::ArrowFallback { array, offset, .. } => {
                self.pack_arrow_fallback(array.as_ref(), *offset, dt);
            }
        }
        Ok(())
    }

    /// Packs a contiguous primitive slice with optional null tracking.
    #[inline]
    fn pack_slice<T: Copy>(
        &mut self,
        slice: &[T],
        validity: &Mask,
        off: usize,
        to_bits: impl Fn(T) -> u64,
    ) {
        let vals = &slice[off..off + self.len];
        if validity.all_true() {
            self.pack_valid_slice(vals, to_bits);
            return;
        }
        if let Some(valid_out) = self.out_valid.as_deref_mut() {
            valid_out.reserve(self.len);
            for (r, &v) in vals.iter().enumerate() {
                if validity.value(off + r) {
                    let w = self.null_mask | (u128::from(to_bits(v) & self.mask) << self.shift);
                    if self.is_first {
                        self.out.push(w);
                    } else {
                        self.out[r] |= w;
                    }
                    valid_out.push(1);
                } else {
                    if self.is_first {
                        self.out.push(0);
                    }
                    valid_out.push(0);
                    self.any_null = true;
                }
            }
        } else {
            for (r, &v) in vals.iter().enumerate() {
                if validity.value(off + r) {
                    let w = self.word(to_bits(v));
                    if self.is_first {
                        self.out.push(w);
                    } else {
                        self.out[r] |= w;
                    }
                } else if self.is_first {
                    self.out.push(0);
                }
            }
        }
    }

    /// Fast path for packing a contiguous slice known to contain no nulls.
    #[inline]
    fn pack_valid_slice<T: Copy>(&mut self, vals: &[T], to_bits: impl Fn(T) -> u64) {
        let mask = self.mask;
        let null_mask = self.null_mask;
        let shift = self.shift;
        if self.is_first {
            if null_mask == 0 && shift == 0 {
                self.out
                    .extend(vals.iter().map(|&v| u128::from(to_bits(v) & mask)));
            } else {
                self.out.extend(
                    vals.iter()
                        .map(|&v| null_mask | (u128::from(to_bits(v) & mask) << shift)),
                );
            }
        } else {
            for (word, &v) in self.out.iter_mut().zip(vals.iter()) {
                *word |= null_mask | (u128::from(to_bits(v) & mask) << shift);
            }
        }
    }

    /// Packs a Vortex [`PrimitiveArray`] across all supported [`PType`] variants.
    fn pack_primitive(&mut self, array: &PrimitiveArray, validity: &Mask, off: usize) {
        match array.ptype() {
            PType::I8 => {
                self.pack_slice(array.as_slice::<i8>(), validity, off, |v| {
                    u64::from(v.cast_unsigned())
                });
            }
            PType::I16 => {
                self.pack_slice(array.as_slice::<i16>(), validity, off, |v| {
                    u64::from(v.cast_unsigned())
                });
            }
            PType::I32 => {
                self.pack_slice(array.as_slice::<i32>(), validity, off, |v| {
                    u64::from(v.cast_unsigned())
                });
            }
            PType::I64 => {
                self.pack_slice(array.as_slice::<i64>(), validity, off, i64::cast_unsigned);
            }
            PType::U8 => self.pack_slice(array.as_slice::<u8>(), validity, off, u64::from),
            PType::U16 => self.pack_slice(array.as_slice::<u16>(), validity, off, u64::from),
            PType::U32 => self.pack_slice(array.as_slice::<u32>(), validity, off, u64::from),
            PType::U64 => self.pack_slice(array.as_slice::<u64>(), validity, off, |v| v),
            PType::F32 => {
                let canon = self.canonicalize_floats;
                self.pack_slice(array.as_slice::<f32>(), validity, off, |v| {
                    f32_packed_bits(v, canon)
                });
            }
            PType::F64 => {
                let canon = self.canonicalize_floats;
                self.pack_slice(array.as_slice::<f64>(), validity, off, |v| {
                    f64_packed_bits(v, canon)
                });
            }
            PType::F16 => {
                if self.is_first {
                    self.out.resize(self.len, 0);
                }
            }
        }
    }

    /// Packs only integer [`PType`] variants of a decoded [`PrimitiveArray`].
    fn pack_primitive_ints(&mut self, array: &PrimitiveArray, validity: &Mask, off: usize) {
        match array.ptype() {
            PType::I8 => {
                self.pack_slice(array.as_slice::<i8>(), validity, off, |v| {
                    u64::from(v.cast_unsigned())
                });
            }
            PType::I16 => {
                self.pack_slice(array.as_slice::<i16>(), validity, off, |v| {
                    u64::from(v.cast_unsigned())
                });
            }
            PType::I32 => {
                self.pack_slice(array.as_slice::<i32>(), validity, off, |v| {
                    u64::from(v.cast_unsigned())
                });
            }
            PType::I64 => {
                self.pack_slice(array.as_slice::<i64>(), validity, off, i64::cast_unsigned);
            }
            PType::U8 => self.pack_slice(array.as_slice::<u8>(), validity, off, u64::from),
            PType::U16 => self.pack_slice(array.as_slice::<u16>(), validity, off, u64::from),
            PType::U32 => self.pack_slice(array.as_slice::<u32>(), validity, off, u64::from),
            PType::U64 => self.pack_slice(array.as_slice::<u64>(), validity, off, |v| v),
            _ => {
                if self.is_first {
                    self.out.resize(self.len, 0);
                }
            }
        }
    }

    /// Packs a streamable bit-packed primitive column, falling back to full
    /// execution when FastLanes chunk unpacking declines the encoding.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if slicing, chunk unpacking, or fallback
    /// array execution fails.
    fn pack_packed_primitive(
        &mut self,
        array: &VortexArrayRef,
        validity: &Mask,
        off: usize,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        let sliced = if off == 0 && self.len == array.len() {
            array.clone()
        } else {
            array
                .slice(off..off + self.len)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        };
        if !validity.all_true()
            && let Some(valid_out) = self.out_valid.as_deref_mut()
        {
            valid_out.reserve(self.len);
        }
        if !self.try_unpack_packed_ints(&sliced, validity, off, ctx)? {
            let prim = sliced
                .execute::<PrimitiveArray>(ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let val_slice = validity.slice(off..off + self.len);
            self.pack_primitive_ints(&prim, &val_slice, 0);
        }
        Ok(())
    }

    /// Attempts FastLanes chunk unpacking for integer bit-packed arrays.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if chunk unpacking fails.
    fn try_unpack_packed_ints(
        &mut self,
        sliced: &VortexArrayRef,
        validity: &Mask,
        off: usize,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<bool> {
        let mut row_idx = 0usize;
        let map_err = |e| DataFusionError::External(Box::new(e));
        match sliced.dtype() {
            DType::Primitive(PType::I8, _) => {
                let mut s = [0i8; FL_CHUNK_SIZE];
                unpack_primitive_chunks(sliced, &mut s, ctx, |c| {
                    self.pack_chunk(c, validity, off, &mut row_idx, |v| {
                        u64::from(v.cast_unsigned())
                    });
                })
                .map_err(map_err)
            }
            DType::Primitive(PType::I16, _) => {
                let mut s = [0i16; FL_CHUNK_SIZE];
                unpack_primitive_chunks(sliced, &mut s, ctx, |c| {
                    self.pack_chunk(c, validity, off, &mut row_idx, |v| {
                        u64::from(v.cast_unsigned())
                    });
                })
                .map_err(map_err)
            }
            DType::Primitive(PType::I32, _) => {
                let mut s = [0i32; FL_CHUNK_SIZE];
                unpack_primitive_chunks(sliced, &mut s, ctx, |c| {
                    self.pack_chunk(c, validity, off, &mut row_idx, |v| {
                        u64::from(v.cast_unsigned())
                    });
                })
                .map_err(map_err)
            }
            DType::Primitive(PType::I64, _) => {
                let mut s = [0i64; FL_CHUNK_SIZE];
                unpack_primitive_chunks(sliced, &mut s, ctx, |c| {
                    self.pack_chunk(c, validity, off, &mut row_idx, i64::cast_unsigned);
                })
                .map_err(map_err)
            }
            DType::Primitive(PType::U8, _) => {
                let mut s = [0u8; FL_CHUNK_SIZE];
                unpack_primitive_chunks(sliced, &mut s, ctx, |c| {
                    self.pack_chunk(c, validity, off, &mut row_idx, u64::from);
                })
                .map_err(map_err)
            }
            DType::Primitive(PType::U16, _) => {
                let mut s = [0u16; FL_CHUNK_SIZE];
                unpack_primitive_chunks(sliced, &mut s, ctx, |c| {
                    self.pack_chunk(c, validity, off, &mut row_idx, u64::from);
                })
                .map_err(map_err)
            }
            DType::Primitive(PType::U32, _) => {
                let mut s = [0u32; FL_CHUNK_SIZE];
                unpack_primitive_chunks(sliced, &mut s, ctx, |c| {
                    self.pack_chunk(c, validity, off, &mut row_idx, u64::from);
                })
                .map_err(map_err)
            }
            DType::Primitive(PType::U64, _) => {
                let mut s = [0u64; FL_CHUNK_SIZE];
                unpack_primitive_chunks(sliced, &mut s, ctx, |c| {
                    self.pack_chunk(c, validity, off, &mut row_idx, |v| v);
                })
                .map_err(map_err)
            }
            _ => Ok(false),
        }
    }

    /// Packs one unpacked FastLanes chunk into the output buffers.
    #[inline]
    fn pack_chunk<T: Copy>(
        &mut self,
        chunk: &[T],
        validity: &Mask,
        off: usize,
        row_idx: &mut usize,
        to_bits: impl Fn(T) -> u64,
    ) {
        if validity.all_true() {
            for &v in chunk {
                let w = self.word(to_bits(v));
                if self.is_first {
                    self.out.push(w);
                } else {
                    self.out[*row_idx] |= w;
                    *row_idx += 1;
                }
            }
            return;
        }
        if let Some(valid_out) = self.out_valid.as_deref_mut() {
            for &v in chunk {
                if validity.value(off + *row_idx) {
                    let w = self.null_mask | (u128::from(to_bits(v) & self.mask) << self.shift);
                    if self.is_first {
                        self.out.push(w);
                    } else {
                        self.out[*row_idx] |= w;
                    }
                    valid_out.push(1);
                } else {
                    if self.is_first {
                        self.out.push(0);
                    }
                    valid_out.push(0);
                    self.any_null = true;
                }
                *row_idx += 1;
            }
        } else {
            for &v in chunk {
                if validity.value(off + *row_idx) {
                    let w = self.word(to_bits(v));
                    if self.is_first {
                        self.out.push(w);
                    } else {
                        self.out[*row_idx] |= w;
                    }
                } else if self.is_first {
                    self.out.push(0);
                }
                *row_idx += 1;
            }
        }
    }

    /// Packs a run-end encoded column across all supported [`PType`] variants.
    fn pack_run_end(
        &mut self,
        ends: &PrimitiveArray,
        values: &PrimitiveArray,
        values_validity: &Mask,
        off: usize,
    ) {
        match values.ptype() {
            PType::I8 => {
                self.pack_run_end_slice(ends, values.as_slice::<i8>(), values_validity, off, |v| {
                    u64::from(v.cast_unsigned())
                });
            }
            PType::I16 => {
                self.pack_run_end_slice(
                    ends,
                    values.as_slice::<i16>(),
                    values_validity,
                    off,
                    |v| u64::from(v.cast_unsigned()),
                );
            }
            PType::I32 => {
                self.pack_run_end_slice(
                    ends,
                    values.as_slice::<i32>(),
                    values_validity,
                    off,
                    |v| u64::from(v.cast_unsigned()),
                );
            }
            PType::I64 => self.pack_run_end_slice(
                ends,
                values.as_slice::<i64>(),
                values_validity,
                off,
                i64::cast_unsigned,
            ),
            PType::U8 => {
                self.pack_run_end_slice(
                    ends,
                    values.as_slice::<u8>(),
                    values_validity,
                    off,
                    u64::from,
                );
            }
            PType::U16 => {
                self.pack_run_end_slice(
                    ends,
                    values.as_slice::<u16>(),
                    values_validity,
                    off,
                    u64::from,
                );
            }
            PType::U32 => {
                self.pack_run_end_slice(
                    ends,
                    values.as_slice::<u32>(),
                    values_validity,
                    off,
                    u64::from,
                );
            }
            PType::U64 => {
                self.pack_run_end_slice(
                    ends,
                    values.as_slice::<u64>(),
                    values_validity,
                    off,
                    |v| v,
                );
            }
            PType::F32 => {
                let canon = self.canonicalize_floats;
                self.pack_run_end_slice(
                    ends,
                    values.as_slice::<f32>(),
                    values_validity,
                    off,
                    |v| f32_packed_bits(v, canon),
                );
            }
            PType::F64 => {
                let canon = self.canonicalize_floats;
                self.pack_run_end_slice(
                    ends,
                    values.as_slice::<f64>(),
                    values_validity,
                    off,
                    |v| f64_packed_bits(v, canon),
                );
            }
            PType::F16 => {
                if self.is_first {
                    self.out.resize(self.len, 0);
                }
            }
        }
    }

    /// Packs one typed run-end values slice into the output buffers.
    #[inline]
    fn pack_run_end_slice<T: Copy>(
        &mut self,
        ends: &PrimitiveArray,
        vals: &[T],
        values_validity: &Mask,
        off: usize,
        to_bits: impl Fn(T) -> u64,
    ) {
        let all_valid = values_validity.all_true();
        let is_first = self.is_first;
        let mask = self.mask;
        let null_mask = self.null_mask;
        let shift = self.shift;
        if let Some(valid_out) = self.out_valid.as_deref_mut() {
            valid_out.reserve(self.len);
        }
        visit_run_ends(ends, off, self.len, |run_idx, row_start, run_len| {
            if all_valid || values_validity.value(run_idx) {
                let word = null_mask | (u128::from(to_bits(vals[run_idx]) & mask) << shift);
                if is_first {
                    self.out.resize(self.out.len() + run_len, word);
                } else if word != 0 {
                    for w in &mut self.out[row_start..row_start + run_len] {
                        *w |= word;
                    }
                }
                if let Some(valid_out) = self.out_valid.as_deref_mut() {
                    valid_out.resize(valid_out.len() + run_len, 1);
                }
            } else {
                if is_first {
                    self.out.resize(self.out.len() + run_len, 0);
                }
                if let Some(valid_out) = self.out_valid.as_deref_mut() {
                    valid_out.resize(valid_out.len() + run_len, 0);
                    self.any_null = true;
                }
            }
        });
    }

    /// Packs a constant scalar column across all `self.len` rows.
    fn pack_constant(&mut self, scalar: &Scalar, dt: &DataType) {
        let opt_bits = scalar_as_fixed_bits(scalar, dt, self.canonicalize_floats);
        let word = opt_bits.map_or(0u128, |bits| self.word(bits));
        if self.is_first {
            self.out.resize(self.len, word);
        } else if word != 0 {
            for w in self.out.iter_mut() {
                *w |= word;
            }
        }
        if opt_bits.is_none() && self.len > 0 {
            if let Some(valid_out) = self.out_valid.as_deref_mut() {
                valid_out.resize(self.len, 0);
            }
            self.any_null = true;
        }
    }

    /// Marks every row as null (used for non-fixed encodings such as `OnPair`).
    fn pack_all_null(&mut self) {
        if self.is_first {
            self.out.resize(self.len, 0);
        }
        if self.len > 0 {
            if let Some(valid_out) = self.out_valid.as_deref_mut() {
                valid_out.resize(self.len, 0);
            }
            self.any_null = true;
        }
    }

    /// Packs a primitive dictionary column across all supported [`PType`] variants.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary code visitation fails.
    fn pack_dict(
        &mut self,
        codes: &DictCodes,
        codes_val: &Mask,
        off: usize,
        cached: &CachedPrimDict,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        match cached.values.ptype() {
            PType::I8 => self.pack_dict_typed::<i8>(codes, codes_val, off, cached, ctx, |v| {
                u64::from(v.cast_unsigned())
            }),
            PType::I16 => self.pack_dict_typed::<i16>(codes, codes_val, off, cached, ctx, |v| {
                u64::from(v.cast_unsigned())
            }),
            PType::I32 => self.pack_dict_typed::<i32>(codes, codes_val, off, cached, ctx, |v| {
                u64::from(v.cast_unsigned())
            }),
            PType::I64 => {
                self.pack_dict_typed::<i64>(codes, codes_val, off, cached, ctx, i64::cast_unsigned)
            }
            PType::U8 => self.pack_dict_typed::<u8>(codes, codes_val, off, cached, ctx, u64::from),
            PType::U16 => {
                self.pack_dict_typed::<u16>(codes, codes_val, off, cached, ctx, u64::from)
            }
            PType::U32 => {
                self.pack_dict_typed::<u32>(codes, codes_val, off, cached, ctx, u64::from)
            }
            PType::U64 => self.pack_dict_typed::<u64>(codes, codes_val, off, cached, ctx, |v| v),
            PType::F32 => {
                let canon = self.canonicalize_floats;
                self.pack_dict_typed::<f32>(codes, codes_val, off, cached, ctx, |v| {
                    u64::from(if canon {
                        canonical_f32_bits(v)
                    } else {
                        v.to_bits()
                    })
                })
            }
            PType::F64 => {
                let canon = self.canonicalize_floats;
                self.pack_dict_typed::<f64>(codes, codes_val, off, cached, ctx, |v| {
                    if canon {
                        canonical_f64_bits(v)
                    } else {
                        v.to_bits()
                    }
                })
            }
            PType::F16 => {
                if self.is_first {
                    self.out.resize(self.len, 0);
                }
                Ok(())
            }
        }
    }

    /// Packs one typed primitive dictionary into the output buffers.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary code visitation fails.
    #[inline]
    fn pack_dict_typed<T: NativePType>(
        &mut self,
        codes: &DictCodes,
        codes_val: &Mask,
        off: usize,
        cached: &CachedPrimDict,
        ctx: &mut ExecutionCtx,
        to_bits: impl Fn(T) -> u64,
    ) -> DataFusionResult<()> {
        let dvals = cached.values.as_slice::<T>();
        let dict_val = &cached.validity;
        let is_first = self.is_first;
        let mask = self.mask;
        let null_mask = self.null_mask;
        let shift = self.shift;
        if codes_val.all_true() && dict_val.all_true() {
            return visit_dict_codes(codes, off, self.len, ctx, |r, code| {
                let w = null_mask | (u128::from(to_bits(dvals[code]) & mask) << shift);
                if is_first {
                    self.out.push(w);
                } else {
                    self.out[r] |= w;
                }
            });
        }
        if let Some(valid_out) = self.out_valid.as_deref_mut() {
            valid_out.reserve(self.len);
            visit_dict_codes(codes, off, self.len, ctx, |r, code| {
                if codes_val.value(off + r) && dict_val.value(code) {
                    let w = null_mask | (u128::from(to_bits(dvals[code]) & mask) << shift);
                    if is_first {
                        self.out.push(w);
                    } else {
                        self.out[r] |= w;
                    }
                    valid_out.push(1);
                } else {
                    if is_first {
                        self.out.push(0);
                    }
                    valid_out.push(0);
                    self.any_null = true;
                }
            })
        } else {
            visit_dict_codes(codes, off, self.len, ctx, |r, code| {
                if codes_val.value(off + r) && dict_val.value(code) {
                    let w = null_mask | (u128::from(to_bits(dvals[code]) & mask) << shift);
                    if is_first {
                        self.out.push(w);
                    } else {
                        self.out[r] |= w;
                    }
                } else if is_first {
                    self.out.push(0);
                }
            })
        }
    }

    /// Packs an Arrow fallback column using typed primitive fast paths when
    /// available and row-wise decoding otherwise.
    fn pack_arrow_fallback(&mut self, arr: &dyn arrow::array::Array, off: usize, dt: &DataType) {
        let handled = match dt {
            DataType::Int8 => {
                self.pack_arrow_prim::<Int8Type>(arr, off, |v| u64::from(v.cast_unsigned()))
            }
            DataType::Int16 => {
                self.pack_arrow_prim::<Int16Type>(arr, off, |v| u64::from(v.cast_unsigned()))
            }
            DataType::Int32 => {
                self.pack_arrow_prim::<Int32Type>(arr, off, |v| u64::from(v.cast_unsigned()))
            }
            DataType::Int64 => self.pack_arrow_prim::<Int64Type>(arr, off, i64::cast_unsigned),
            DataType::UInt8 => self.pack_arrow_prim::<UInt8Type>(arr, off, u64::from),
            DataType::UInt16 => self.pack_arrow_prim::<UInt16Type>(arr, off, u64::from),
            DataType::UInt32 => self.pack_arrow_prim::<UInt32Type>(arr, off, u64::from),
            DataType::UInt64 => self.pack_arrow_prim::<UInt64Type>(arr, off, |v| v),
            DataType::Date32 => {
                self.pack_arrow_prim::<Date32Type>(arr, off, |v| u64::from(v.cast_unsigned()))
            }
            DataType::Date64 => self.pack_arrow_prim::<Date64Type>(arr, off, i64::cast_unsigned),
            DataType::Timestamp(TimeUnit::Second, _) => {
                self.pack_arrow_prim::<TimestampSecondType>(arr, off, i64::cast_unsigned)
            }
            DataType::Timestamp(TimeUnit::Millisecond, _) => {
                self.pack_arrow_prim::<TimestampMillisecondType>(arr, off, i64::cast_unsigned)
            }
            DataType::Timestamp(TimeUnit::Microsecond, _) => {
                self.pack_arrow_prim::<TimestampMicrosecondType>(arr, off, i64::cast_unsigned)
            }
            DataType::Timestamp(TimeUnit::Nanosecond, _) => {
                self.pack_arrow_prim::<TimestampNanosecondType>(arr, off, i64::cast_unsigned)
            }
            DataType::Float32 => {
                let canon = self.canonicalize_floats;
                self.pack_arrow_prim::<Float32Type>(arr, off, |v| {
                    u64::from(if canon {
                        canonical_f32_bits(v)
                    } else {
                        v.to_bits()
                    })
                })
            }
            DataType::Float64 => {
                let canon = self.canonicalize_floats;
                self.pack_arrow_prim::<Float64Type>(arr, off, |v| {
                    if canon {
                        canonical_f64_bits(v)
                    } else {
                        v.to_bits()
                    }
                })
            }
            _ => false,
        };
        if !handled {
            self.pack_arrow_generic(arr, off, dt);
        }
    }

    /// Downcasts `arr` to an Arrow [`ArrowPrimitiveArray<A>`] and packs it directly.
    #[inline]
    fn pack_arrow_prim<A: ArrowPrimitiveType>(
        &mut self,
        arr: &dyn arrow::array::Array,
        off: usize,
        to_bits: impl Fn(A::Native) -> u64,
    ) -> bool {
        let Some(typed) = arr.as_any().downcast_ref::<ArrowPrimitiveArray<A>>() else {
            return false;
        };
        let vals = &typed.values()[off..off + self.len];
        if arr.null_count() == 0 {
            self.pack_valid_slice(vals, to_bits);
            return true;
        }
        if let Some(valid_out) = self.out_valid.as_deref_mut() {
            valid_out.reserve(self.len);
            for (r, &v) in vals.iter().enumerate() {
                if typed.is_valid(off + r) {
                    let w = self.null_mask | (u128::from(to_bits(v) & self.mask) << self.shift);
                    if self.is_first {
                        self.out.push(w);
                    } else {
                        self.out[r] |= w;
                    }
                    valid_out.push(1);
                } else {
                    if self.is_first {
                        self.out.push(0);
                    }
                    valid_out.push(0);
                    self.any_null = true;
                }
            }
        } else {
            for (r, &v) in vals.iter().enumerate() {
                if typed.is_valid(off + r) {
                    let w = self.word(to_bits(v));
                    if self.is_first {
                        self.out.push(w);
                    } else {
                        self.out[r] |= w;
                    }
                } else if self.is_first {
                    self.out.push(0);
                }
            }
        }
        true
    }

    /// Generic row-wise Arrow fallback packer for non-primitive fixed types (e.g. `Boolean`).
    fn pack_arrow_generic(&mut self, arr: &dyn arrow::array::Array, off: usize, dt: &DataType) {
        let canon = self.canonicalize_floats;
        let is_first = self.is_first;
        let mask = self.mask;
        let null_mask = self.null_mask;
        let shift = self.shift;
        if let Some(valid_out) = self.out_valid.as_deref_mut() {
            valid_out.reserve(self.len);
            for r in 0..self.len {
                if let Some(bits) = read_arrow_fixed_bits(arr, off + r, dt, canon) {
                    let w = null_mask | (u128::from(bits & mask) << shift);
                    if is_first {
                        self.out.push(w);
                    } else {
                        self.out[r] |= w;
                    }
                    valid_out.push(1);
                } else {
                    if is_first {
                        self.out.push(0);
                    }
                    valid_out.push(0);
                    self.any_null = true;
                }
            }
        } else if is_first {
            for r in 0..self.len {
                let w = read_arrow_fixed_bits(arr, off + r, dt, canon)
                    .map_or(0u128, |bits| null_mask | (u128::from(bits & mask) << shift));
                self.out.push(w);
            }
        } else {
            for (r, word) in self.out.iter_mut().enumerate().take(self.len) {
                if let Some(bits) = read_arrow_fixed_bits(arr, off + r, dt, canon) {
                    *word |= null_mask | (u128::from(bits & mask) << shift);
                }
            }
        }
    }
}

/// Converts an `f32` to packed `u64` bits, optionally canonicalizing `-0.0` and `NaN`.
#[inline]
fn f32_packed_bits(v: f32, canonicalize_floats: bool) -> u64 {
    u64::from(if canonicalize_floats {
        canonical_f32_bits(v)
    } else {
        v.to_bits()
    })
}

/// Converts an `f64` to packed `u64` bits, optionally canonicalizing `-0.0` and `NaN`.
#[inline]
fn f64_packed_bits(v: f64, canonicalize_floats: bool) -> u64 {
    if canonicalize_floats {
        canonical_f64_bits(v)
    } else {
        v.to_bits()
    }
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
