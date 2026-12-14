//! Structure-of-Arrays (SoA) native-width scatter columns, inline payload
//! packing, and segment-resolved scatter views for [`super::AccSlot`] plans.

use arrow::array::NullBufferBuilder;
use arrow::datatypes::{DataType, FieldRef};
use datafusion::error::Result as DataFusionResult;
use num_traits::ToPrimitive as _;

use super::super::german_str::GermanStr;
use super::super::key_layout::{FixedKeyCol, FixedKeySchema, KeyLayout};
use super::super::vector::{
    DecodedSegment, DictValuesCache, PackColMode, WorkerScratch, pack_fixed_col_into_u128,
    resolve_f64_segment, resolve_i64_segment, resolve_str_segment, resolve_u64_segment,
    resolve_valid_segment,
};
use super::{AccSlot, AccWordLayout, AggKind};

/// Native physical storage width for one scattered SoA column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScatterColKind {
    /// 1-byte validity-only flag (`0` = null, `1` = non-null) for `COUNT(col)`
    /// on any Arrow type (bool, decimal, string, numeric) without copying bytes.
    Bool,
    /// 2-byte signed integer (`Int8`, `Int16`, `UInt8`).
    I16,
    /// 4-byte signed integer (`Int32`, `UInt16`, `Date32`).
    I32,
    /// 8-byte signed integer (`Int64`, `UInt32`, `Date64`, `Timestamp`).
    I64,
    /// 8-byte unsigned integer (`UInt64`).
    U64,
    /// 8-byte floating-point (`Float32`, `Float64`).
    F64,
    /// 16-byte [`GermanStr`] (`Utf8`, `LargeUtf8`, `Utf8View`, `Binary`, etc.).
    Str,
}

impl ScatterColKind {
    /// Selects the narrowest native scatter width for `dt`.
    #[inline]
    pub(crate) const fn from_data_type(dt: &DataType) -> Self {
        match dt {
            DataType::Int8 | DataType::Int16 | DataType::UInt8 => Self::I16,
            DataType::Int32 | DataType::UInt16 | DataType::Date32 => Self::I32,
            DataType::UInt64 => Self::U64,
            DataType::Float32 | DataType::Float64 => Self::F64,
            DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView => Self::Str,
            _ => Self::I64,
        }
    }
}

/// Native fixed-width value representation packed inline into the unused high
/// bits of a `u128` scatter key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InlineValKind {
    /// 8-bit signed integer.
    I8,
    /// 16-bit signed integer.
    I16,
    /// 32-bit signed integer (`Int32`, `Date32`).
    I32,
    /// 64-bit signed integer (`Int64`, `Date64`, `Timestamp`).
    I64,
    /// 8-bit unsigned integer.
    U8,
    /// 16-bit unsigned integer.
    U16,
    /// 32-bit unsigned integer.
    U32,
    /// 64-bit unsigned integer.
    U64,
    /// 32-bit IEEE-754 floating-point.
    F32,
    /// 64-bit IEEE-754 floating-point.
    F64,
}

impl InlineValKind {
    /// Maps a fixed-width Arrow [`DataType`] to its [`InlineValKind`], or
    /// returns `None` when the type is not eligible for inline-in-key packing.
    #[inline]
    pub(crate) const fn from_data_type(dt: &DataType) -> Option<Self> {
        match dt {
            DataType::Int8 => Some(Self::I8),
            DataType::Int16 => Some(Self::I16),
            DataType::Int32 | DataType::Date32 => Some(Self::I32),
            DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => Some(Self::I64),
            DataType::UInt8 => Some(Self::U8),
            DataType::UInt16 => Some(Self::U16),
            DataType::UInt32 => Some(Self::U32),
            DataType::UInt64 => Some(Self::U64),
            DataType::Float32 => Some(Self::F32),
            DataType::Float64 => Some(Self::F64),
            _ => None,
        }
    }

    /// Selects the narrowest exact [`InlineValKind`] for `dt`, narrowing
    /// integer columns when exact `[min, max]` bounds are statically proven by
    /// file/footer statistics.
    #[inline]
    pub(crate) fn narrow_for_bounds(dt: &DataType, bounds: Option<(i64, i64)>) -> Option<Self> {
        let native = Self::from_data_type(dt)?;
        let Some((min_v, max_v)) = bounds else {
            return Some(native);
        };
        if min_v > max_v
            || !matches!(
                dt,
                DataType::Int8
                    | DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::UInt8
                    | DataType::UInt16
                    | DataType::UInt32
            )
        {
            return Some(native);
        }
        let narrowed = if min_v >= i64::from(i8::MIN) && max_v <= i64::from(i8::MAX) {
            Self::I8
        } else if min_v >= 0 && max_v <= i64::from(u8::MAX) {
            Self::U8
        } else if min_v >= i64::from(i16::MIN) && max_v <= i64::from(i16::MAX) {
            Self::I16
        } else if min_v >= 0 && max_v <= i64::from(u16::MAX) {
            Self::U16
        } else if min_v >= i64::from(i32::MIN) && max_v <= i64::from(i32::MAX) {
            Self::I32
        } else {
            native
        };
        if narrowed.bit_width() < native.bit_width() {
            Some(narrowed)
        } else {
            Some(native)
        }
    }

    /// Returns the bit width occupied by this value inside the packed `u128`.
    #[inline]
    pub(crate) const fn bit_width(self) -> u8 {
        match self {
            Self::I8 | Self::U8 => 8,
            Self::I16 | Self::U16 => 16,
            Self::I32 | Self::U32 | Self::F32 => 32,
            Self::I64 | Self::U64 | Self::F64 => 64,
        }
    }

    /// Extracts this inline value from `word` at `bit_offset` as a signed `i64`
    /// with full two's-complement sign extension for signed narrow types.
    #[inline]
    pub(crate) fn extract_i64(self, word: u128, bit_offset: u8) -> i64 {
        let bs = (word >> bit_offset).to_le_bytes();
        match self {
            Self::I8 => i64::from(bs[0].cast_signed()),
            Self::I16 => i64::from(i16::from_le_bytes([bs[0], bs[1]])),
            Self::I32 => i64::from(i32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])),
            Self::I64 => {
                i64::from_le_bytes([bs[0], bs[1], bs[2], bs[3], bs[4], bs[5], bs[6], bs[7]])
            }
            Self::U8 => i64::from(bs[0]),
            Self::U16 => i64::from(u16::from_le_bytes([bs[0], bs[1]])),
            Self::U32 => i64::from(u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])),
            Self::U64 => {
                u64::from_le_bytes([bs[0], bs[1], bs[2], bs[3], bs[4], bs[5], bs[6], bs[7]])
                    .cast_signed()
            }
            Self::F32 | Self::F64 => 0,
        }
    }

    /// Extracts this inline value from `word` at `bit_offset` as an unsigned `u64`.
    #[inline]
    pub(crate) fn extract_u64(self, word: u128, bit_offset: u8) -> u64 {
        let bs = (word >> bit_offset).to_le_bytes();
        match self {
            Self::U8 => u64::from(bs[0]),
            Self::U16 => u64::from(u16::from_le_bytes([bs[0], bs[1]])),
            Self::U32 => u64::from(u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])),
            Self::U64 => {
                u64::from_le_bytes([bs[0], bs[1], bs[2], bs[3], bs[4], bs[5], bs[6], bs[7]])
            }
            Self::I8 | Self::I16 | Self::I32 | Self::I64 => {
                self.extract_i64(word, bit_offset).cast_unsigned()
            }
            Self::F32 | Self::F64 => 0,
        }
    }

    /// Extracts this inline value from `word` at `bit_offset` as `f64`.
    #[inline]
    pub(crate) fn extract_f64(self, word: u128, bit_offset: u8) -> f64 {
        let bs = (word >> bit_offset).to_le_bytes();
        match self {
            Self::I8 => f64::from(bs[0].cast_signed()),
            Self::I16 => f64::from(i16::from_le_bytes([bs[0], bs[1]])),
            Self::I32 => f64::from(i32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])),
            Self::I64 => {
                i64::from_le_bytes([bs[0], bs[1], bs[2], bs[3], bs[4], bs[5], bs[6], bs[7]])
                    .to_f64()
                    .unwrap_or(0.0)
            }
            Self::U8 => f64::from(bs[0]),
            Self::U16 => f64::from(u16::from_le_bytes([bs[0], bs[1]])),
            Self::U32 => f64::from(u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])),
            Self::U64 => {
                u64::from_le_bytes([bs[0], bs[1], bs[2], bs[3], bs[4], bs[5], bs[6], bs[7]])
                    .to_f64()
                    .unwrap_or(0.0)
            }
            Self::F32 => f64::from(f32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])),
            Self::F64 => {
                f64::from_le_bytes([bs[0], bs[1], bs[2], bs[3], bs[4], bs[5], bs[6], bs[7]])
            }
        }
    }
}

/// One non-null fixed-width aggregate input column packed inline into the
/// unused high bits of a `u128` scatter key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InlinePayloadCol {
    /// Bit-packing descriptor reused by [`pack_fixed_col_into_u128`].
    pub(crate) fixed_col: FixedKeyCol,
    /// Native value kind for register-only extraction during merge.
    pub(crate) val_kind: InlineValKind,
}

/// Pre-compiled register-only execution plan for [`InlinePayloadSpec`],
/// hoisted outside the hot merge loop to eliminate per-row `AggKind`,
/// `DataType`, and `Vec` indexing dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InlineFastPlan {
    /// `COUNT(*)` + signed-`i64` `SUM(col_a)` + non-null `AVG(col_b)`
    /// (sharing `COUNT(*)`'s count word), in any aggregate order.
    CountStarSumI64Avg {
        /// Word offset of `COUNT(*)` (also shared by `AVG`).
        count_off: usize,
        /// Word offset of `SUM` (`gw[sum_off]` = sum, `gw[sum_off + 1]` = 1).
        sum_off: usize,
        /// Bit offset of `SUM`'s inline payload inside the `u128` key.
        sum_shift: u8,
        /// Native value kind of `SUM`'s inline payload.
        sum_kind: InlineValKind,
        /// Word offset of `AVG`'s `f64` sum word.
        avg_sum_off: usize,
        /// Bit offset of `AVG`'s inline payload inside the `u128` key.
        avg_shift: u8,
        /// Native value kind of `AVG`'s inline payload.
        avg_kind: InlineValKind,
    },
    /// `COUNT(*)` + signed-`i64` `SUM(col)` in any aggregate order.
    CountStarSumI64 {
        /// Word offset of `COUNT(*)`.
        count_off: usize,
        /// Word offset of `SUM` (`gw[sum_off]` = sum, `gw[sum_off + 1]` = 1).
        sum_off: usize,
        /// Bit offset of `SUM`'s inline payload inside the `u128` key.
        sum_shift: u8,
        /// Native value kind of `SUM`'s inline payload.
        sum_kind: InlineValKind,
    },
    /// `COUNT(*)` + non-null `AVG(col)` (sharing `COUNT(*)`'s count word) in
    /// any aggregate order.
    CountStarAvg {
        /// Word offset of `COUNT(*)` (also shared by `AVG`).
        count_off: usize,
        /// Word offset of `AVG`'s `f64` sum word.
        avg_sum_off: usize,
        /// Bit offset of `AVG`'s inline payload inside the `u128` key.
        avg_shift: u8,
        /// Native value kind of `AVG`'s inline payload.
        avg_kind: InlineValKind,
    },
    /// Single signed-`i64` `SUM(col)` with no other aggregates.
    SumI64Only {
        /// Word offset of `SUM` (`gw[sum_off]` = sum, `gw[sum_off + 1]` = 1).
        sum_off: usize,
        /// Bit offset of `SUM`'s inline payload inside the `u128` key.
        sum_shift: u8,
        /// Native value kind of `SUM`'s inline payload.
        sum_kind: InlineValKind,
    },
    /// General fallback supporting arbitrary combinations of `COUNT(*)`,
    /// `SUM` (`i64`/`u64`/`f64`), `AVG`, `MIN`, and `MAX`.
    Generic,
}

impl InlineFastPlan {
    /// Compiles `aggs` and their inline payload columns into the tightest
    /// specialized [`InlineFastPlan`] matching [`AccWordLayout::new(aggs)`].
    #[must_use]
    pub(crate) fn compile(
        aggs: &[AggKind],
        agg_to_col: &[Option<usize>],
        cols: &[InlinePayloadCol],
        word_layout: &AccWordLayout,
    ) -> Self {
        let mut count_off: Option<usize> = None;
        let mut sum_i64: Option<(usize, u8, InlineValKind)> = None;
        let mut avg_shared: Option<(usize, usize, u8, InlineValKind)> = None;

        for (ai, kind) in aggs.iter().enumerate() {
            let off = word_layout.offsets[ai];
            match kind {
                AggKind::CountStar => {
                    if count_off.is_some() {
                        return Self::Generic;
                    }
                    count_off = Some(off);
                }
                AggKind::Sum { output_type, .. } => {
                    if sum_i64.is_some()
                        || matches!(
                            output_type,
                            DataType::Float64 | DataType::Float32 | DataType::UInt64
                        )
                    {
                        return Self::Generic;
                    }
                    let Some(ci) = agg_to_col[ai] else {
                        return Self::Generic;
                    };
                    let col = &cols[ci];
                    sum_i64 = Some((off, col.fixed_col.bit_offset, col.val_kind));
                }
                AggKind::Avg { .. } => {
                    if avg_shared.is_some() {
                        return Self::Generic;
                    }
                    let Some(shared_off) = word_layout.shared_count_offsets[ai] else {
                        return Self::Generic;
                    };
                    let Some(ci) = agg_to_col[ai] else {
                        return Self::Generic;
                    };
                    let col = &cols[ci];
                    avg_shared = Some((shared_off, off, col.fixed_col.bit_offset, col.val_kind));
                }
                _ => return Self::Generic,
            }
        }

        match (count_off, sum_i64, avg_shared) {
            (
                Some(c_off),
                Some((s_off, s_shift, s_kind)),
                Some((shared_off, a_off, a_shift, a_kind)),
            ) if shared_off == c_off => Self::CountStarSumI64Avg {
                count_off: c_off,
                sum_off: s_off,
                sum_shift: s_shift,
                sum_kind: s_kind,
                avg_sum_off: a_off,
                avg_shift: a_shift,
                avg_kind: a_kind,
            },
            (Some(c_off), Some((s_off, s_shift, s_kind)), None) => Self::CountStarSumI64 {
                count_off: c_off,
                sum_off: s_off,
                sum_shift: s_shift,
                sum_kind: s_kind,
            },
            (Some(c_off), None, Some((shared_off, a_off, a_shift, a_kind)))
                if shared_off == c_off =>
            {
                Self::CountStarAvg {
                    count_off: c_off,
                    avg_sum_off: a_off,
                    avg_shift: a_shift,
                    avg_kind: a_kind,
                }
            }
            (None, Some((s_off, s_shift, s_kind)), None) => Self::SumI64Only {
                sum_off: s_off,
                sum_shift: s_shift,
                sum_kind: s_kind,
            },
            _ => Self::Generic,
        }
    }
}

/// Specification for packing all non-null fixed-width aggregate inputs directly
/// into the unused high bits of a `u128` scatter key, eliminating separate
/// SoA scatter columns and `sb_indices` allocations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InlinePayloadSpec {
    /// Bitmask isolating the pure group-key bits (`(1u128 << key_bits) - 1`).
    pub(crate) key_mask: u128,
    /// Deduplicated inline payload columns packed above `key_bits`.
    pub(crate) cols: Vec<InlinePayloadCol>,
    /// L2-only `(proj_col, ScatterColKind)` descriptors used only while a
    /// worker is still in L2 pre-aggregation mode (`!scattered_mode`).
    pub(crate) l2_cols: Vec<(usize, ScatterColKind)>,
    /// Pre-compiled register-only execution plan hoisted outside the hot merge loop.
    pub(crate) fast_plan: InlineFastPlan,
}

impl InlinePayloadSpec {
    /// Packs all inline payload columns of `seg` into the unused high bits of
    /// `out` (which must already contain the packed group key bits in `0..key_bits`).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if primitive dictionary decoding fails.
    pub(crate) fn pack_segment_into_u128(
        &self,
        seg: &DecodedSegment,
        dict_cache: &mut DictValuesCache,
        ctx: &mut vortex::array::ExecutionCtx,
        out: &mut Vec<u128>,
    ) -> DataFusionResult<()> {
        for col in &self.cols {
            pack_fixed_col_into_u128(
                seg,
                &col.fixed_col,
                PackColMode {
                    is_first: false,
                    canonicalize_floats: false,
                },
                dict_cache,
                ctx,
                out,
                None,
            )?;
        }
        Ok(())
    }

    /// Updates a group's compact accumulator words `gw` directly from the
    /// inline payload bits inside `raw_word`, dispatching through
    /// [`Self::fast_plan`] before falling back to [`Self::update_group_words_generic`].
    #[cfg(test)]
    #[inline]
    pub(crate) fn update_group_words(
        &self,
        gw: &mut [u64],
        raw_word: u128,
        aggs: &[AggKind],
        agg_to_col: &[Option<usize>],
        word_layout: &AccWordLayout,
    ) {
        match self.fast_plan {
            InlineFastPlan::CountStarSumI64Avg {
                count_off,
                sum_off,
                sum_shift,
                sum_kind,
                avg_sum_off,
                avg_shift,
                avg_kind,
            } => {
                gw[count_off] = gw[count_off].wrapping_add(1);
                let sv = sum_kind.extract_i64(raw_word, sum_shift);
                gw[sum_off] = gw[sum_off].cast_signed().wrapping_add(sv).cast_unsigned();
                gw[sum_off + 1] = 1;
                let av = avg_kind.extract_f64(raw_word, avg_shift);
                gw[avg_sum_off] = (f64::from_bits(gw[avg_sum_off]) + av).to_bits();
            }
            InlineFastPlan::CountStarSumI64 {
                count_off,
                sum_off,
                sum_shift,
                sum_kind,
            } => {
                gw[count_off] = gw[count_off].wrapping_add(1);
                let sv = sum_kind.extract_i64(raw_word, sum_shift);
                gw[sum_off] = gw[sum_off].cast_signed().wrapping_add(sv).cast_unsigned();
                gw[sum_off + 1] = 1;
            }
            InlineFastPlan::CountStarAvg {
                count_off,
                avg_sum_off,
                avg_shift,
                avg_kind,
            } => {
                gw[count_off] = gw[count_off].wrapping_add(1);
                let av = avg_kind.extract_f64(raw_word, avg_shift);
                gw[avg_sum_off] = (f64::from_bits(gw[avg_sum_off]) + av).to_bits();
            }
            InlineFastPlan::SumI64Only {
                sum_off,
                sum_shift,
                sum_kind,
            } => {
                let sv = sum_kind.extract_i64(raw_word, sum_shift);
                gw[sum_off] = gw[sum_off].cast_signed().wrapping_add(sv).cast_unsigned();
                gw[sum_off + 1] = 1;
            }
            InlineFastPlan::Generic => {
                self.update_group_words_generic(gw, raw_word, aggs, agg_to_col, word_layout);
            }
        }
    }

    /// Generic per-aggregate fallback updating `gw` from the inline payload
    /// bits inside `raw_word`.
    #[inline]
    pub(crate) fn update_group_words_generic(
        &self,
        gw: &mut [u64],
        raw_word: u128,
        aggs: &[AggKind],
        agg_to_col: &[Option<usize>],
        word_layout: &AccWordLayout,
    ) {
        for (ai, kind) in aggs.iter().enumerate() {
            let off = word_layout.offsets[ai];
            match kind {
                AggKind::CountStar => {
                    gw[off] = gw[off].wrapping_add(1);
                }
                AggKind::Sum { output_type, .. } => {
                    let ci = agg_to_col[ai].expect("Sum has inline payload col");
                    let col = &self.cols[ci];
                    match output_type {
                        DataType::Float64 | DataType::Float32 => {
                            let v = col.val_kind.extract_f64(raw_word, col.fixed_col.bit_offset);
                            let sum = f64::from_bits(gw[off]) + v;
                            gw[off] = sum.to_bits();
                            gw[off + 1] = 1;
                        }
                        DataType::UInt64 => {
                            let v = col.val_kind.extract_u64(raw_word, col.fixed_col.bit_offset);
                            gw[off] = gw[off].wrapping_add(v);
                            gw[off + 1] = 1;
                        }
                        _ => {
                            let v = col.val_kind.extract_i64(raw_word, col.fixed_col.bit_offset);
                            gw[off] = gw[off].cast_signed().wrapping_add(v).cast_unsigned();
                            gw[off + 1] = 1;
                        }
                    }
                }
                AggKind::Avg { .. } => {
                    let ci = agg_to_col[ai].expect("Avg has inline payload col");
                    let col = &self.cols[ci];
                    let v = col.val_kind.extract_f64(raw_word, col.fixed_col.bit_offset);
                    let sum = f64::from_bits(gw[off]) + v;
                    gw[off] = sum.to_bits();
                    if word_layout.shared_count_offsets[ai].is_none() {
                        gw[off + 1] = gw[off + 1].wrapping_add(1);
                    }
                }
                AggKind::Min { data_type, .. } | AggKind::Max { data_type, .. } => {
                    let ci = agg_to_col[ai].expect("Min/Max has inline payload col");
                    let col = &self.cols[ci];
                    let is_min = matches!(kind, AggKind::Min { .. });
                    let mut slot = AccSlot {
                        lo: gw[off],
                        hi: gw[off + 1],
                    };
                    match data_type {
                        DataType::Float32 | DataType::Float64 => {
                            let v = col.val_kind.extract_f64(raw_word, col.fixed_col.bit_offset);
                            slot.update_minmax_f64(v, is_min);
                        }
                        DataType::UInt64 => {
                            let v = col.val_kind.extract_u64(raw_word, col.fixed_col.bit_offset);
                            slot.update_minmax_u64(v, is_min);
                        }
                        _ => {
                            let v = col.val_kind.extract_i64(raw_word, col.fixed_col.bit_offset);
                            slot.update_minmax_i64(v, is_min);
                        }
                    }
                    gw[off] = slot.lo;
                    gw[off + 1] = slot.hi;
                }
                AggKind::Count { .. } | AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => {}
            }
        }
    }
}

/// Deduplicated SoA scatter column descriptor shared by Phase 1 and Phase 2.
#[derive(Debug, Clone)]
pub struct ScatterSpec {
    /// Unique `(proj_col, ScatterColKind)` columns to scatter (`empty` for
    /// `COUNT(*)` or when [`Self::inline_payload`] packs all inputs into `u128`).
    pub(crate) cols: Vec<(usize, ScatterColKind)>,
    /// For each `AggKind` in `aggs`, the index in `self.cols` (or in
    /// `inline_payload.cols` when inline packing is active), or `None` for
    /// `CountStar`/`CountDistinct`.
    pub(crate) agg_to_col: Vec<Option<usize>>,
    /// Optional inline-in-`u128`-key payload packing specification.
    pub(crate) inline_payload: Option<InlinePayloadSpec>,
}

impl ScatterSpec {
    /// Builds a deduplicated [`ScatterSpec`] from `aggs` without inline-in-key packing.
    ///
    /// A validity-only `COUNT(col)` ([`ScatterColKind::Bool`]) shares any richer
    /// scatter column already present for the same `proj_col`, and is upgraded
    /// in place if a subsequent aggregate needs the typed values of `proj_col`.
    #[must_use]
    pub fn build(aggs: &[AggKind]) -> Self {
        let mut cols: Vec<(usize, ScatterColKind)> = Vec::new();
        let mut agg_to_col = Vec::with_capacity(aggs.len());
        for agg in aggs {
            if let Some((proj_col, kind)) = agg.scatter_requirement() {
                if kind == ScatterColKind::Bool {
                    if let Some(pos) = cols.iter().position(|(p, _)| *p == proj_col) {
                        agg_to_col.push(Some(pos));
                    } else {
                        let pos = cols.len();
                        cols.push((proj_col, kind));
                        agg_to_col.push(Some(pos));
                    }
                } else if let Some(pos) = cols.iter().position(|c| *c == (proj_col, kind)) {
                    agg_to_col.push(Some(pos));
                } else if let Some(pos) = cols
                    .iter()
                    .position(|&(p, k)| p == proj_col && k == ScatterColKind::Bool)
                {
                    cols[pos].1 = kind;
                    agg_to_col.push(Some(pos));
                } else {
                    let pos = cols.len();
                    cols.push((proj_col, kind));
                    agg_to_col.push(Some(pos));
                }
            } else {
                agg_to_col.push(None);
            }
        }
        Self {
            cols,
            agg_to_col,
            inline_payload: None,
        }
    }

    /// Builds a [`ScatterSpec`] that packs all non-null fixed-width aggregate
    /// inputs inline into the unused high bits of a `u128` scatter key whenever
    /// `layout` is `FixedU64` or `FixedU128`, at least one scatter column
    /// exists, every scatter input is non-null and fixed-width, and
    /// `key_bits + sum(payload_bits) <= 128`.
    ///
    /// Optional per-aggregate exact integer bounds (`agg_bounds`, parallel to
    /// `aggs`) narrow widened integer columns (e.g. Iceberg `Int32` with exact
    /// bounds `0..=1` → `I8` or `0..=65535` → `U16`) to their tightest exact
    /// bit width without runtime guards.
    ///
    /// Promotes `layout` from [`KeyLayout::FixedU64`] to
    /// [`KeyLayout::FixedU128`] when inline packing activates; otherwise leaves
    /// `layout` untouched and falls back to [`Self::build`].
    #[must_use]
    pub(crate) fn build_with_inline(
        aggs: &[AggKind],
        agg_bounds: &[Option<(i64, i64)>],
        key_cols: &[(usize, FieldRef)],
        layout: &mut KeyLayout,
    ) -> Self {
        let u128_schema = match layout {
            KeyLayout::FixedU128(s) => s.clone(),
            KeyLayout::FixedU64(_) => {
                let fixed_specs: Vec<(usize, DataType, bool)> = key_cols
                    .iter()
                    .map(|(col, f)| (*col, f.data_type().clone(), f.is_nullable()))
                    .collect();
                let Some(s) = FixedKeySchema::try_new(&fixed_specs, 128, false) else {
                    return Self::build(aggs);
                };
                s
            }
            _ => return Self::build(aggs),
        };
        let key_bits = u128_schema.total_bits;
        if key_bits >= 128 {
            return Self::build(aggs);
        }

        let mut inline_cols: Vec<InlinePayloadCol> = Vec::new();
        let mut l2_cols: Vec<(usize, ScatterColKind)> = Vec::new();
        let mut agg_to_col = Vec::with_capacity(aggs.len());
        let mut bit_cursor = key_bits;

        for (ai, agg) in aggs.iter().enumerate() {
            let Some((proj_col, dt, input_nullable)) = agg.inline_payload_input() else {
                agg_to_col.push(None);
                continue;
            };
            if input_nullable {
                return Self::build(aggs);
            }
            let bounds = agg_bounds.get(ai).copied().flatten();
            let Some(val_kind) = InlineValKind::narrow_for_bounds(dt, bounds) else {
                return Self::build(aggs);
            };
            if let Some(pos) = inline_cols
                .iter()
                .position(|c| c.fixed_col.proj_col == proj_col && c.val_kind == val_kind)
            {
                agg_to_col.push(Some(pos));
            } else {
                let width = val_kind.bit_width();
                let Some(next_cursor) = bit_cursor.checked_add(u16::from(width)) else {
                    return Self::build(aggs);
                };
                if next_cursor > 128 {
                    return Self::build(aggs);
                }
                let Ok(bit_offset) = u8::try_from(bit_cursor) else {
                    return Self::build(aggs);
                };
                let pos = inline_cols.len();
                inline_cols.push(InlinePayloadCol {
                    fixed_col: FixedKeyCol {
                        proj_col,
                        data_type: dt.clone(),
                        nullable: false,
                        bit_offset,
                        bit_width: width,
                        null_bit: None,
                    },
                    val_kind,
                });
                l2_cols.push((proj_col, ScatterColKind::from_data_type(dt)));
                agg_to_col.push(Some(pos));
                bit_cursor = next_cursor;
            }
        }

        if inline_cols.is_empty() {
            return Self::build(aggs);
        }

        let key_mask = (1u128 << key_bits) - 1;
        let word_layout = AccWordLayout::new(aggs);
        let fast_plan = InlineFastPlan::compile(aggs, &agg_to_col, &inline_cols, &word_layout);
        *layout = KeyLayout::FixedU128(u128_schema);
        Self {
            cols: Vec::new(),
            agg_to_col,
            inline_payload: Some(InlinePayloadSpec {
                key_mask,
                cols: inline_cols,
                l2_cols,
                fast_plan,
            }),
        }
    }

    /// Returns the bitmask isolating pure group-key bits (`u128::MAX` when
    /// inline payload packing is inactive).
    #[inline]
    pub(crate) fn key_mask(&self) -> u128 {
        self.inline_payload
            .as_ref()
            .map_or(u128::MAX, |p| p.key_mask)
    }

    /// Returns the column descriptors needed to resolve scatter inputs while a
    /// worker is still in L2 pre-aggregation mode (`!scattered_mode`).
    #[inline]
    pub(crate) fn l2_scatter_cols(&self) -> &[(usize, ScatterColKind)] {
        self.inline_payload
            .as_ref()
            .map_or(self.cols.as_slice(), |p| p.l2_cols.as_slice())
    }

    /// Allocates empty [`TypedScatterCol`] vectors matching `self.cols`.
    pub(crate) fn new_empty_cols(&self) -> Vec<TypedScatterCol> {
        self.cols
            .iter()
            .map(|&(_, kind)| TypedScatterCol::new(kind))
            .collect()
    }
}

/// Generic compact vector paired with a lazily allocated validity bitmap.
///
/// Non-null segments need no bitmap. A nullable segment funds one bitmap per
/// touched block, while dictionary copies materialize it on the first null.
pub(crate) struct NullableVec<T> {
    /// Packed values (`T::default()` at null positions).
    values: Vec<T>,
    /// Lazily allocated validity bitmap.
    nulls: Option<NullBufferBuilder>,
}

impl<T: Copy + Default> NullableVec<T> {
    /// Creates an empty [`NullableVec`].
    #[must_use]
    const fn new() -> Self {
        Self {
            values: Vec::new(),
            nulls: None,
        }
    }

    /// Constructs a [`NullableVec`] from prebuilt values and optional null bitmap.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn from_parts(values: Vec<T>, nulls: Option<NullBufferBuilder>) -> Self {
        Self { values, nulls }
    }

    /// Counts the actual value and Arrow bitmap capacities, including alignment slack.
    fn allocated_bytes(&self) -> usize {
        self.values.capacity() * size_of::<T>()
            + self
                .nulls
                .as_ref()
                .map_or(0, NullBufferBuilder::allocated_size)
    }

    /// Reserves capacity for at least `additional` more elements.
    #[inline]
    fn reserve(&mut self, additional: usize) {
        self.values.reserve_exact(additional);
    }

    /// Appends a known non-null value (zero null-bitmap overhead when no nulls exist).
    #[inline]
    fn push_non_null(&mut self, v: T) {
        if let Some(nb) = self.nulls.as_mut() {
            nb.append_non_null();
        }
        self.values.push(v);
    }

    /// Appends an optional value, initializing `nulls` lazily on the first `None`.
    #[inline]
    pub(crate) fn push_opt(&mut self, opt: Option<T>) {
        if let Some(v) = opt {
            if let Some(nb) = self.nulls.as_mut() {
                nb.append_non_null();
            }
            self.values.push(v);
        } else {
            let nb = self.nulls.get_or_insert_with(|| {
                let mut b = NullBufferBuilder::new(self.values.len() + 1);
                b.append_n_non_nulls(self.values.len());
                b
            });
            nb.append_null();
            self.values.push(T::default());
        }
    }

    /// Returns `true` when `row` is non-null.
    #[inline]
    fn is_valid(&self, row: usize) -> bool {
        self.nulls.as_ref().is_none_or(|b| b.is_valid(row))
    }

    /// Reads `row` as `Option<T>`.
    #[inline]
    fn get(&self, row: usize) -> Option<T> {
        self.is_valid(row).then(|| self.values[row])
    }

    /// Copies one dictionary row after admitting the full incoming Arrow bitmap.
    ///
    /// # Errors
    /// Refusal leaves both the row count and validity unchanged.
    fn push_from(
        &mut self,
        src: &Self,
        row: usize,
        tracked: &mut super::super::memory::TrackedReservation,
    ) -> DataFusionResult<()> {
        let valid = src.is_valid(row);
        let old = self
            .nulls
            .as_ref()
            .map_or(0, NullBufferBuilder::allocated_size);
        if (old != 0 || !valid) && self.values.len() >= old * 8 {
            let replacement = validity_bytes(self.values.len() + 1).max(old.saturating_mul(2));
            let before = tracked.reserved();
            tracked.try_grow_to(before.saturating_add(replacement))?;
            self.push_opt(valid.then(|| src.values[row]));
            let actual = self
                .nulls
                .as_ref()
                .map_or(0, NullBufferBuilder::allocated_size);
            tracked.sync_exact(before.saturating_add(actual - old))?;
        } else if valid {
            self.push_non_null(src.values[row]);
        } else {
            self.push_opt(None);
        }
        Ok(())
    }
}

/// Arrow rounds validity backing up to whole 64-byte allocations.
pub(in crate::oracle::vortex_engine) const fn validity_bytes(rows: usize) -> usize {
    rows.div_ceil(512) * 64
}

/// Structure-of-Arrays (SoA) native-width scatter buffer with lazy validity tracking.
pub(crate) enum TypedScatterCol {
    /// 1-byte validity-only column (`0` = null, `1` = valid).
    Bool(Vec<u8>),
    /// 2-byte signed integer column.
    I16(NullableVec<i16>),
    /// 4-byte signed integer column.
    I32(NullableVec<i32>),
    /// 8-byte signed integer column.
    I64(NullableVec<i64>),
    /// 8-byte unsigned integer column.
    U64(NullableVec<u64>),
    /// 8-byte floating-point column.
    F64(NullableVec<f64>),
    /// 16-byte [`GermanStr`] column (`GermanStr::NULL` encodes null natively).
    Str(Vec<GermanStr>),
}

/// Converts an I/O error from spill deserialization into a [`DataFusionError`].
fn spill_io_err(e: std::io::Error) -> datafusion::error::DataFusionError {
    datafusion::error::DataFusionError::Execution(format!("vortex ingest spill I/O failed: {e}"))
}

/// Checks that `n` bytes remain in the spill frame payload and deducts them.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `n` exceeds `remaining`.
fn take_spill_wire(remaining: &mut usize, n: usize) -> datafusion::error::Result<()> {
    if n > *remaining {
        return Err(datafusion::error::DataFusionError::Execution(
            "spill typed scatter column length exceeds frame payload".to_owned(),
        ));
    }
    *remaining -= n;
    Ok(())
}

/// Reads a little-endian `u32` from a spill frame while enforcing payload bounds.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on truncation or I/O failure.
fn read_spill_u32(
    inp: &mut impl std::io::Read,
    remaining: &mut usize,
) -> datafusion::error::Result<u32> {
    take_spill_wire(remaining, 4)?;
    let mut b = [0u8; 4];
    inp.read_exact(&mut b).map_err(spill_io_err)?;
    Ok(u32::from_le_bytes(b))
}

/// Reads a nullable typed column vector from a spill frame, pre-admitting
/// element and validity-bitmap buffers through `admit`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on truncation, overflow, I/O error, or OOM.
fn read_spill_nullable<T: Copy + Default>(
    inp: &mut impl std::io::Read,
    remaining: &mut usize,
    admit: &mut dyn FnMut(usize) -> datafusion::error::Result<()>,
    mut read_elem: impl FnMut(&mut dyn std::io::Read) -> std::io::Result<T>,
) -> datafusion::error::Result<NullableVec<T>> {
    use datafusion::error::DataFusionError;

    let len = read_spill_u32(inp, remaining)? as usize;
    take_spill_wire(remaining, 1)?;
    let mut has_nulls = [0u8; 1];
    inp.read_exact(&mut has_nulls).map_err(spill_io_err)?;
    let elem_bytes = len
        .checked_mul(size_of::<T>())
        .ok_or_else(|| DataFusionError::Execution("spill column byte size overflow".to_owned()))?;
    take_spill_wire(remaining, elem_bytes)?;
    admit(elem_bytes)?;
    let mut values = Vec::with_capacity(len);
    for _ in 0..len {
        values.push(read_elem(inp).map_err(spill_io_err)?);
    }
    let nulls = if has_nulls[0] != 0 {
        let blen = read_spill_u32(inp, remaining)? as usize;
        let needed_bytes = len.div_ceil(8);
        if blen < needed_bytes {
            return Err(DataFusionError::Execution(
                "spill nullable bitmap truncated for column length".to_owned(),
            ));
        }
        take_spill_wire(remaining, blen)?;
        admit(blen.saturating_add(needed_bytes))?;
        let mut raw = vec![0u8; blen];
        inp.read_exact(&mut raw).map_err(spill_io_err)?;
        let mut nb = NullBufferBuilder::new(len);
        for i in 0..len {
            let valid = (raw[i >> 3] & (1u8 << (i & 7))) != 0;
            nb.append(valid);
        }
        Some(nb)
    } else {
        None
    };
    Ok(NullableVec { values, nulls })
}

impl TypedScatterCol {
    /// Creates an empty [`TypedScatterCol`] of `kind`.
    #[must_use]
    pub(crate) fn new(kind: ScatterColKind) -> Self {
        match kind {
            ScatterColKind::Bool => Self::Bool(Vec::new()),
            ScatterColKind::I16 => Self::I16(NullableVec::new()),
            ScatterColKind::I32 => Self::I32(NullableVec::new()),
            ScatterColKind::I64 => Self::I64(NullableVec::new()),
            ScatterColKind::U64 => Self::U64(NullableVec::new()),
            ScatterColKind::F64 => Self::F64(NullableVec::new()),
            ScatterColKind::Str => Self::Str(Vec::new()),
        }
    }

    /// Returns the number of rows stored in this column.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Bool(v) => v.len(),
            Self::I16(v) => v.values.len(),
            Self::I32(v) => v.values.len(),
            Self::I64(v) => v.values.len(),
            Self::U64(v) => v.values.len(),
            Self::F64(v) => v.values.len(),
            Self::Str(v) => v.len(),
        }
    }

    /// Serializes this column into a spill run stream.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error from `out`.
    pub(crate) fn write_spill(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        fn write_nullable<T: Copy + Default>(
            nv: &NullableVec<T>,
            out: &mut impl std::io::Write,
            mut write_elem: impl FnMut(T, &mut dyn std::io::Write) -> std::io::Result<()>,
        ) -> std::io::Result<()> {
            let len = u32::try_from(nv.values.len())
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "col len"))?;
            out.write_all(&len.to_le_bytes())?;
            let null_bytes = nv.nulls.as_ref().and_then(NullBufferBuilder::as_slice);
            let has_nulls = u8::from(null_bytes.is_some());
            out.write_all(&[has_nulls])?;
            for &v in &nv.values {
                write_elem(v, out)?;
            }
            if let Some(bytes) = null_bytes {
                let blen = u32::try_from(bytes.len()).map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "bitmap len")
                })?;
                out.write_all(&blen.to_le_bytes())?;
                out.write_all(bytes)?;
            }
            Ok(())
        }
        match self {
            Self::Bool(v) => {
                out.write_all(&[0u8])?;
                let len = u32::try_from(v.len())
                    .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "len"))?;
                out.write_all(&len.to_le_bytes())?;
                out.write_all(v)
            }
            Self::I16(nv) => {
                out.write_all(&[1u8])?;
                write_nullable(nv, out, |v, w| w.write_all(&v.to_le_bytes()))
            }
            Self::I32(nv) => {
                out.write_all(&[2u8])?;
                write_nullable(nv, out, |v, w| w.write_all(&v.to_le_bytes()))
            }
            Self::I64(nv) => {
                out.write_all(&[3u8])?;
                write_nullable(nv, out, |v, w| w.write_all(&v.to_le_bytes()))
            }
            Self::U64(nv) => {
                out.write_all(&[4u8])?;
                write_nullable(nv, out, |v, w| w.write_all(&v.to_le_bytes()))
            }
            Self::F64(nv) => {
                out.write_all(&[5u8])?;
                write_nullable(nv, out, |v, w| w.write_all(&v.to_bits().to_le_bytes()))
            }
            Self::Str(v) => {
                out.write_all(&[6u8])?;
                let len = u32::try_from(v.len())
                    .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "len"))?;
                out.write_all(&len.to_le_bytes())?;
                for &gs in v {
                    let (lo, hi) = gs.to_u64_pair();
                    out.write_all(&lo.to_le_bytes())?;
                    out.write_all(&hi.to_le_bytes())?;
                }
                Ok(())
            }
        }
    }

    /// Deserializes one column from a spill run stream while enforcing frame
    /// payload bounds (`remaining`) and pre-admitting every heap buffer through
    /// `admit` before allocation.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error, truncated/invalid frame length or bitmap
    /// length, invalid tag, or memory-admission error.
    pub(crate) fn read_spill(
        inp: &mut impl std::io::Read,
        remaining: &mut usize,
        admit: &mut dyn FnMut(usize) -> datafusion::error::Result<()>,
    ) -> datafusion::error::Result<Self> {
        use datafusion::error::DataFusionError;

        take_spill_wire(remaining, 1)?;
        let mut tag = [0u8; 1];
        inp.read_exact(&mut tag).map_err(spill_io_err)?;
        match tag[0] {
            0 => {
                let len = read_spill_u32(inp, remaining)? as usize;
                take_spill_wire(remaining, len)?;
                admit(len)?;
                let mut v = vec![0u8; len];
                inp.read_exact(&mut v).map_err(spill_io_err)?;
                Ok(Self::Bool(v))
            }
            1 => Ok(Self::I16(read_spill_nullable(
                inp,
                remaining,
                admit,
                |r| {
                    let mut b = [0u8; 2];
                    r.read_exact(&mut b)?;
                    Ok(i16::from_le_bytes(b))
                },
            )?)),
            2 => Ok(Self::I32(read_spill_nullable(
                inp,
                remaining,
                admit,
                |r| {
                    let mut b = [0u8; 4];
                    r.read_exact(&mut b)?;
                    Ok(i32::from_le_bytes(b))
                },
            )?)),
            3 => Ok(Self::I64(read_spill_nullable(
                inp,
                remaining,
                admit,
                |r| {
                    let mut b = [0u8; 8];
                    r.read_exact(&mut b)?;
                    Ok(i64::from_le_bytes(b))
                },
            )?)),
            4 => Ok(Self::U64(read_spill_nullable(
                inp,
                remaining,
                admit,
                |r| {
                    let mut b = [0u8; 8];
                    r.read_exact(&mut b)?;
                    Ok(u64::from_le_bytes(b))
                },
            )?)),
            5 => Ok(Self::F64(read_spill_nullable(
                inp,
                remaining,
                admit,
                |r| {
                    let mut b = [0u8; 8];
                    r.read_exact(&mut b)?;
                    Ok(f64::from_bits(u64::from_le_bytes(b)))
                },
            )?)),
            6 => {
                let len = read_spill_u32(inp, remaining)? as usize;
                let wire_bytes = len.checked_mul(16).ok_or_else(|| {
                    DataFusionError::Execution("spill string column byte size overflow".to_owned())
                })?;
                take_spill_wire(remaining, wire_bytes)?;
                let heap_bytes = len.checked_mul(size_of::<GermanStr>()).ok_or_else(|| {
                    DataFusionError::Execution("spill string column heap size overflow".to_owned())
                })?;
                admit(heap_bytes)?;
                let mut v = Vec::with_capacity(len);
                for _ in 0..len {
                    let mut b = [0u8; 16];
                    inp.read_exact(&mut b).map_err(spill_io_err)?;
                    let lo = u64::from_le_bytes(b[0..8].try_into().expect("8 bytes"));
                    let hi = u64::from_le_bytes(b[8..16].try_into().expect("8 bytes"));
                    v.push(GermanStr::from_u64_pair(lo, hi));
                }
                Ok(Self::Str(v))
            }
            _ => Err(DataFusionError::Execution(
                "invalid TypedScatterCol spill tag".to_owned(),
            )),
        }
    }

    /// Creates an empty [`TypedScatterCol`] matching the variant of `self`.
    #[must_use]
    pub(crate) fn new_empty_like(&self) -> Self {
        match self {
            Self::Bool(_) => Self::Bool(Vec::new()),
            Self::I16(_) => Self::I16(NullableVec::new()),
            Self::I32(_) => Self::I32(NullableVec::new()),
            Self::I64(_) => Self::I64(NullableVec::new()),
            Self::U64(_) => Self::U64(NullableVec::new()),
            Self::F64(_) => Self::F64(NullableVec::new()),
            Self::Str(_) => Self::Str(Vec::new()),
        }
    }

    /// Estimates the value-buffer bytes reserved by `self.new_empty_like()`
    /// followed by `reserve(cap)`.
    #[inline]
    #[must_use]
    pub(crate) const fn estimated_reserve_bytes(&self, cap: usize) -> usize {
        let elem_bytes = match self {
            Self::Bool(_) => size_of::<u8>(),
            Self::I16(_) => size_of::<i16>(),
            Self::I32(_) => size_of::<i32>(),
            Self::I64(_) | Self::U64(_) | Self::F64(_) => size_of::<u64>(),
            Self::Str(_) => size_of::<GermanStr>(),
        };
        cap.saturating_mul(elem_bytes)
    }

    /// Returns the numeric validity slot. Strings and flags encode nulls inline.
    pub(in crate::oracle::vortex_engine) fn validity_mut(
        &mut self,
    ) -> Option<&mut Option<NullBufferBuilder>> {
        match self {
            Self::I16(v) => Some(&mut v.nulls),
            Self::I32(v) => Some(&mut v.nulls),
            Self::I64(v) => Some(&mut v.nulls),
            Self::U64(v) => Some(&mut v.nulls),
            Self::F64(v) => Some(&mut v.nulls),
            Self::Bool(_) | Self::Str(_) => None,
        }
    }

    /// Copies row `row` from `src` (constructed from the same [`ScatterSpec`]
    /// column variant) into `self`.
    ///
    /// # Errors
    /// Returns a bitmap admission error before copying the row.
    ///
    /// # Panics
    ///
    /// Panics if `self` and `src` have different [`TypedScatterCol`] variants.
    #[inline]
    pub(in crate::oracle::vortex_engine) fn push_row_from(
        &mut self,
        src: &Self,
        row: usize,
        tracked: &mut super::super::memory::TrackedReservation,
    ) -> DataFusionResult<()> {
        match (self, src) {
            (Self::Bool(dst), Self::Bool(s)) => dst.push(s[row]),
            (Self::I16(dst), Self::I16(s)) => dst.push_from(s, row, tracked)?,
            (Self::I32(dst), Self::I32(s)) => dst.push_from(s, row, tracked)?,
            (Self::I64(dst), Self::I64(s)) => dst.push_from(s, row, tracked)?,
            (Self::U64(dst), Self::U64(s)) => dst.push_from(s, row, tracked)?,
            (Self::F64(dst), Self::F64(s)) => dst.push_from(s, row, tracked)?,
            (Self::Str(dst), Self::Str(s)) => dst.push(s[row]),
            _ => unreachable!("mismatched TypedScatterCol variants"),
        }
        Ok(())
    }

    /// Admits a reconciliation buffer before copying rows from a source block.
    ///
    /// # Errors
    /// Propagates a query pool refusal before the value vector grows.
    pub(in crate::oracle::vortex_engine) fn reserve_redecode(
        &mut self,
        rows: usize,
        tracked: &mut super::super::memory::TrackedReservation,
    ) -> DataFusionResult<()> {
        match self {
            Self::Bool(v) => tracked.reserve_list(v, rows),
            Self::I16(v) => tracked.reserve_list(&mut v.values, rows),
            Self::I32(v) => tracked.reserve_list(&mut v.values, rows),
            Self::I64(v) => tracked.reserve_list(&mut v.values, rows),
            Self::U64(v) => tracked.reserve_list(&mut v.values, rows),
            Self::F64(v) => tracked.reserve_list(&mut v.values, rows),
            Self::Str(v) => tracked.reserve_list(v, rows),
        }
    }

    /// Reserves the admitted payload without amortized growth on tiny blocks.
    #[inline]
    pub(crate) fn reserve(&mut self, additional: usize) {
        match self {
            Self::Bool(v) => v.reserve_exact(additional),
            Self::I16(v) => v.reserve(additional),
            Self::I32(v) => v.reserve(additional),
            Self::I64(v) => v.reserve(additional),
            Self::U64(v) => v.reserve(additional),
            Self::F64(v) => v.reserve(additional),
            Self::Str(v) => v.reserve_exact(additional),
        }
    }

    /// Returns estimated heap bytes reserved by this column.
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::Bool(v) => v.capacity(),
            Self::I16(v) => v.allocated_bytes(),
            Self::I32(v) => v.allocated_bytes(),
            Self::I64(v) => v.allocated_bytes(),
            Self::U64(v) => v.allocated_bytes(),
            Self::F64(v) => v.allocated_bytes(),
            Self::Str(v) => v.capacity() * size_of::<GermanStr>(),
        }
    }

    /// Tags any arena-backed [`GermanStr`] values in this column with `worker_idx`.
    pub(crate) fn tag_arena_id(&mut self, worker_idx: u16) {
        if let Self::Str(values) = self {
            for v in values.iter_mut() {
                *v = v.with_arena_id(worker_idx);
            }
        }
    }

    /// Returns `true` when `row` is non-null.
    #[inline]
    pub(crate) fn is_valid(&self, row: usize) -> bool {
        match self {
            Self::Bool(v) => v[row] != 0,
            Self::I16(v) => v.is_valid(row),
            Self::I32(v) => v.is_valid(row),
            Self::I64(v) => v.is_valid(row),
            Self::U64(v) => v.is_valid(row),
            Self::F64(v) => v.is_valid(row),
            Self::Str(v) => !v[row].is_null(),
        }
    }

    /// Reads `row` as `Option<i64>`.
    #[inline]
    pub(crate) fn get_i64(&self, row: usize) -> Option<i64> {
        match self {
            Self::I16(v) => v.get(row).map(i64::from),
            Self::I32(v) => v.get(row).map(i64::from),
            Self::I64(v) => v.get(row),
            Self::U64(v) => v.get(row).map(u64::cast_signed),
            Self::Bool(_) | Self::F64(_) | Self::Str(_) => None,
        }
    }

    /// Reads `row` as `Option<u64>`.
    #[inline]
    pub(crate) fn get_u64(&self, row: usize) -> Option<u64> {
        match self {
            Self::U64(v) => v.get(row),
            Self::I16(v) => v.get(row).and_then(|x| u64::try_from(x).ok()),
            Self::I32(v) => v.get(row).and_then(|x| u64::try_from(x).ok()),
            Self::I64(v) => v.get(row).map(i64::cast_unsigned),
            Self::Bool(_) | Self::F64(_) | Self::Str(_) => None,
        }
    }

    /// Reads `row` as `Option<f64>`.
    #[inline]
    pub(crate) fn get_f64(&self, row: usize) -> Option<f64> {
        match self {
            Self::I16(v) => v.get(row).map(f64::from),
            Self::I32(v) => v.get(row).map(f64::from),
            Self::I64(v) => v.get(row).map(|x| x as f64),
            Self::U64(v) => v.get(row).map(|x| x as f64),
            Self::F64(v) => v.get(row),
            Self::Bool(_) | Self::Str(_) => None,
        }
    }

    /// Reads `row` as `Option<GermanStr>` (non-null).
    #[inline]
    pub(crate) fn get_str(&self, row: usize) -> Option<GermanStr> {
        match self {
            Self::Str(v) => {
                let g = v[row];
                (!g.is_null()).then_some(g)
            }
            _ => None,
        }
    }
}

/// Pre-resolved segment-level scatter column buffer hoisting `VortexColumn` and
/// `DictValuesCache::get_or_decode_prim` outside the Phase 1 row loop.
pub(crate) enum ResolvedScatterCol {
    /// 1-byte validity flags (`0` = null, `1` = valid).
    Bool(Vec<u8>),
    /// Resolved `i64` values with optional validity flags (`has_nulls`).
    I64 {
        /// Resolved signed integer values (`0` at null positions).
        vals: Vec<i64>,
        /// Validity flags (`0` = null, `1` = valid), populated only when `has_nulls`.
        valid: Vec<u8>,
        /// Whether any row in the segment is null.
        has_nulls: bool,
    },
    /// Resolved `u64` values with optional validity flags (`has_nulls`).
    U64 {
        /// Resolved unsigned integer values (`0` at null positions).
        vals: Vec<u64>,
        /// Validity flags (`0` = null, `1` = valid), populated only when `has_nulls`.
        valid: Vec<u8>,
        /// Whether any row in the segment is null.
        has_nulls: bool,
    },
    /// Resolved `f64` values with optional validity flags (`has_nulls`).
    F64 {
        /// Resolved floating-point values (`0.0` at null positions).
        vals: Vec<f64>,
        /// Validity flags (`0` = null, `1` = valid), populated only when `has_nulls`.
        valid: Vec<u8>,
        /// Whether any row in the segment is null.
        has_nulls: bool,
    },
    /// Resolved `(GermanStr, hash)` string values.
    Str(Vec<(GermanStr, u64)>),
}

impl ResolvedScatterCol {
    /// Only nullable numeric input can materialize separate validity storage.
    pub(in crate::oracle::vortex_engine) fn needs_validity(&self) -> bool {
        matches!(
            self,
            Self::I64 {
                has_nulls: true,
                ..
            } | Self::U64 {
                has_nulls: true,
                ..
            } | Self::F64 {
                has_nulls: true,
                ..
            }
        )
    }

    /// Creates an empty reusable [`ResolvedScatterCol`] matching `kind`.
    #[must_use]
    pub(crate) fn new(kind: ScatterColKind) -> Self {
        match kind {
            ScatterColKind::Bool => Self::Bool(Vec::new()),
            ScatterColKind::I16 | ScatterColKind::I32 | ScatterColKind::I64 => Self::I64 {
                vals: Vec::new(),
                valid: Vec::new(),
                has_nulls: false,
            },
            ScatterColKind::U64 => Self::U64 {
                vals: Vec::new(),
                valid: Vec::new(),
                has_nulls: false,
            },
            ScatterColKind::F64 => Self::F64 {
                vals: Vec::new(),
                valid: Vec::new(),
                has_nulls: false,
            },
            ScatterColKind::Str => Self::Str(Vec::new()),
        }
    }

    /// Estimates heap bytes retained by this reusable segment scatter buffer.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::Bool(v) => v.capacity(),
            Self::I64 { vals, valid, .. } => vals.capacity() * size_of::<i64>() + valid.capacity(),
            Self::U64 { vals, valid, .. } => vals.capacity() * size_of::<u64>() + valid.capacity(),
            Self::F64 { vals, valid, .. } => vals.capacity() * size_of::<f64>() + valid.capacity(),
            Self::Str(v) => v.capacity() * size_of::<(GermanStr, u64)>(),
        }
    }

    /// Returns `true` when `row` is non-null.
    #[inline]
    pub(crate) fn is_valid(&self, row: usize) -> bool {
        match self {
            Self::Bool(v) => v[row] != 0,
            Self::I64 {
                valid, has_nulls, ..
            }
            | Self::U64 {
                valid, has_nulls, ..
            }
            | Self::F64 {
                valid, has_nulls, ..
            } => !*has_nulls || valid[row] != 0,
            Self::Str(v) => !v[row].0.is_null(),
        }
    }

    /// Reads `row` as `Option<i64>`.
    #[inline]
    pub(crate) fn get_i64(&self, row: usize) -> Option<i64> {
        match self {
            Self::I64 {
                vals,
                valid,
                has_nulls,
            } => (!*has_nulls || valid[row] != 0).then(|| vals[row]),
            Self::U64 {
                vals,
                valid,
                has_nulls,
            } => (!*has_nulls || valid[row] != 0).then(|| vals[row].cast_signed()),
            Self::Bool(_) | Self::F64 { .. } | Self::Str(_) => None,
        }
    }

    /// Reads `row` as `Option<u64>`.
    #[inline]
    pub(crate) fn get_u64(&self, row: usize) -> Option<u64> {
        match self {
            Self::U64 {
                vals,
                valid,
                has_nulls,
            } => (!*has_nulls || valid[row] != 0).then(|| vals[row]),
            Self::I64 {
                vals,
                valid,
                has_nulls,
            } => (!*has_nulls || valid[row] != 0).then(|| vals[row].cast_unsigned()),
            Self::Bool(_) | Self::F64 { .. } | Self::Str(_) => None,
        }
    }

    /// Reads `row` as `Option<f64>`.
    #[inline]
    pub(crate) fn get_f64(&self, row: usize) -> Option<f64> {
        match self {
            Self::F64 {
                vals,
                valid,
                has_nulls,
            } => (!*has_nulls || valid[row] != 0).then(|| vals[row]),
            Self::I64 {
                vals,
                valid,
                has_nulls,
            } => (!*has_nulls || valid[row] != 0).then(|| vals[row] as f64),
            Self::U64 {
                vals,
                valid,
                has_nulls,
            } => (!*has_nulls || valid[row] != 0).then(|| vals[row] as f64),
            Self::Bool(_) | Self::Str(_) => None,
        }
    }

    /// Reads `row` as `Option<GermanStr>` (non-null).
    #[inline]
    pub(crate) fn get_str(&self, row: usize) -> Option<GermanStr> {
        match self {
            Self::Str(v) => {
                let gs = v[row].0;
                (!gs.is_null()).then_some(gs)
            }
            _ => None,
        }
    }

    /// Scatters arbitrary `row_indices` of a resolved `I64` column into an
    /// `I16`, `I32`, or `I64` destination scatter column.
    fn scatter_i64_by_row_indices<K: super::super::key_layout::GroupKey>(
        row_indices: &[u32],
        part_indices: &[u8],
        src: (&[i64], &[u8], bool),
        dsts: &mut [super::super::partitions::PartitionScatter<K>],
        col_idx: usize,
    ) {
        match &dsts[0].cols[col_idx] {
            TypedScatterCol::I16(_) => scatter_nullable_rows(
                row_indices,
                part_indices,
                src,
                dsts,
                col_idx,
                as_i16_dst,
                |v| i16::try_from(v).unwrap_or(0),
            ),
            TypedScatterCol::I32(_) => scatter_nullable_rows(
                row_indices,
                part_indices,
                src,
                dsts,
                col_idx,
                as_i32_dst,
                |v| i32::try_from(v).unwrap_or(0),
            ),
            TypedScatterCol::I64(_) => {
                scatter_nullable_rows(
                    row_indices,
                    part_indices,
                    src,
                    dsts,
                    col_idx,
                    as_i64_dst,
                    |v| v,
                );
            }
            _ => unreachable!("mismatched ResolvedScatterCol::I64 and TypedScatterCol"),
        }
    }

    /// Scatters the selected segment `row_indices` into
    /// `dsts[part_indices[i]].cols[col_idx]` using a single hoisted variant +
    /// nullability dispatch outside the row loop (used by batched `FixedPlusStr`
    /// and single-column `NULL` side-accumulator subsets).
    pub(crate) fn scatter_by_row_indices<K: super::super::key_layout::GroupKey>(
        &self,
        row_indices: &[u32],
        part_indices: &[u8],
        dsts: &mut [super::super::partitions::PartitionScatter<K>],
        col_idx: usize,
    ) {
        if row_indices.is_empty() {
            return;
        }
        match (self, &dsts[0].cols[col_idx]) {
            (Self::Bool(src), TypedScatterCol::Bool(_)) => {
                for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
                    let TypedScatterCol::Bool(dst) = &mut dsts[usize::from(p)].cols[col_idx] else {
                        unreachable!();
                    };
                    dst.push(src[r as usize]);
                }
            }
            (
                Self::I64 {
                    vals,
                    valid,
                    has_nulls,
                },
                _,
            ) => Self::scatter_i64_by_row_indices(
                row_indices,
                part_indices,
                (vals, valid, *has_nulls),
                dsts,
                col_idx,
            ),
            (
                Self::U64 {
                    vals,
                    valid,
                    has_nulls,
                },
                TypedScatterCol::U64(_),
            ) => scatter_nullable_rows(
                row_indices,
                part_indices,
                (vals, valid, *has_nulls),
                dsts,
                col_idx,
                as_u64_dst,
                |v| v,
            ),
            (
                Self::F64 {
                    vals,
                    valid,
                    has_nulls,
                },
                TypedScatterCol::F64(_),
            ) => scatter_nullable_rows(
                row_indices,
                part_indices,
                (vals, valid, *has_nulls),
                dsts,
                col_idx,
                as_f64_dst,
                |v| v,
            ),
            (Self::Str(src), TypedScatterCol::Str(_)) => {
                for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
                    let TypedScatterCol::Str(dst) = &mut dsts[usize::from(p)].cols[col_idx] else {
                        unreachable!();
                    };
                    dst.push(src[r as usize].0);
                }
            }
            _ => unreachable!("mismatched ResolvedScatterCol and TypedScatterCol"),
        }
    }

    /// Populates this reusable buffer from `seg.columns[proj_col]` in one
    /// segment-level pass (hoisting dictionary decoding outside the row loop).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
    pub(crate) fn resolve_from_segment(
        &mut self,
        seg: &DecodedSegment,
        proj_col: usize,
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let col = &seg.columns[proj_col];
        let len = seg.len;
        match self {
            Self::Bool(v) => resolve_valid_segment(col, len, scratch, v),
            Self::I64 {
                vals,
                valid,
                has_nulls,
            } => {
                *has_nulls =
                    resolve_i64_segment(col, len, scratch.dict_cache, scratch.ctx, vals, valid)?;
                Ok(())
            }
            Self::U64 {
                vals,
                valid,
                has_nulls,
            } => {
                *has_nulls =
                    resolve_u64_segment(col, len, scratch.dict_cache, scratch.ctx, vals, valid)?;
                Ok(())
            }
            Self::F64 {
                vals,
                valid,
                has_nulls,
            } => {
                *has_nulls =
                    resolve_f64_segment(col, len, scratch.dict_cache, scratch.ctx, vals, valid)?;
                Ok(())
            }
            Self::Str(v) => resolve_str_segment(col, len, scratch, v),
        }
    }

    /// Scatters contiguous rows `start_row..start_row + indices.len()` of a
    /// resolved `I64` column into an `I16`, `I32`, or `I64` destination column.
    fn scatter_i64_by_indices<K: super::super::key_layout::GroupKey>(
        start_row: usize,
        indices: &[u8],
        src: (&[i64], &[u8], bool),
        dsts: &mut [super::super::partitions::PartitionScatter<K>],
        col_idx: usize,
    ) {
        match &dsts[0].cols[col_idx] {
            TypedScatterCol::I16(_) => {
                scatter_nullable_range(start_row, indices, src, dsts, col_idx, as_i16_dst, |v| {
                    i16::try_from(v).unwrap_or(0)
                });
            }
            TypedScatterCol::I32(_) => {
                scatter_nullable_range(start_row, indices, src, dsts, col_idx, as_i32_dst, |v| {
                    i32::try_from(v).unwrap_or(0)
                });
            }
            TypedScatterCol::I64(_) => {
                scatter_nullable_range(start_row, indices, src, dsts, col_idx, as_i64_dst, |v| v);
            }
            _ => unreachable!("mismatched ResolvedScatterCol::I64 and TypedScatterCol"),
        }
    }

    /// Scatters rows `start_row..start_row + indices.len()` from `self` into
    /// `dsts[indices[i]].cols[col_idx]` using a single hoisted variant + null-flag
    /// dispatch outside the row loop (zero per-row enum branching).
    pub(crate) fn scatter_by_indices<K: super::super::key_layout::GroupKey>(
        &self,
        start_row: usize,
        indices: &[u8],
        dsts: &mut [super::super::partitions::PartitionScatter<K>],
        col_idx: usize,
    ) {
        if indices.is_empty() {
            return;
        }
        match (self, &dsts[0].cols[col_idx]) {
            (Self::Bool(src), TypedScatterCol::Bool(_)) => {
                for (i, &p) in indices.iter().enumerate() {
                    let TypedScatterCol::Bool(dst) = &mut dsts[usize::from(p)].cols[col_idx] else {
                        unreachable!();
                    };
                    dst.push(src[start_row + i]);
                }
            }
            (
                Self::I64 {
                    vals,
                    valid,
                    has_nulls,
                },
                _,
            ) => Self::scatter_i64_by_indices(
                start_row,
                indices,
                (vals, valid, *has_nulls),
                dsts,
                col_idx,
            ),
            (
                Self::U64 {
                    vals,
                    valid,
                    has_nulls,
                },
                TypedScatterCol::U64(_),
            ) => scatter_nullable_range(
                start_row,
                indices,
                (vals, valid, *has_nulls),
                dsts,
                col_idx,
                as_u64_dst,
                |v| v,
            ),
            (
                Self::F64 {
                    vals,
                    valid,
                    has_nulls,
                },
                TypedScatterCol::F64(_),
            ) => scatter_nullable_range(
                start_row,
                indices,
                (vals, valid, *has_nulls),
                dsts,
                col_idx,
                as_f64_dst,
                |v| v,
            ),
            (Self::Str(src), TypedScatterCol::Str(_)) => {
                for (i, &p) in indices.iter().enumerate() {
                    let TypedScatterCol::Str(dst) = &mut dsts[usize::from(p)].cols[col_idx] else {
                        unreachable!();
                    };
                    dst.push(src[start_row + i].0);
                }
            }
            _ => unreachable!("mismatched ResolvedScatterCol and TypedScatterCol"),
        }
    }
}

/// Extracts a mutable `NullableVec<i16>` from a `TypedScatterCol::I16`.
#[inline]
fn as_i16_dst(col: &mut TypedScatterCol) -> &mut NullableVec<i16> {
    let TypedScatterCol::I16(dst) = col else {
        unreachable!();
    };
    dst
}

/// Extracts a mutable `NullableVec<i32>` from a `TypedScatterCol::I32`.
#[inline]
fn as_i32_dst(col: &mut TypedScatterCol) -> &mut NullableVec<i32> {
    let TypedScatterCol::I32(dst) = col else {
        unreachable!();
    };
    dst
}

/// Extracts a mutable `NullableVec<i64>` from a `TypedScatterCol::I64`.
#[inline]
fn as_i64_dst(col: &mut TypedScatterCol) -> &mut NullableVec<i64> {
    let TypedScatterCol::I64(dst) = col else {
        unreachable!();
    };
    dst
}

/// Extracts a mutable `NullableVec<u64>` from a `TypedScatterCol::U64`.
#[inline]
fn as_u64_dst(col: &mut TypedScatterCol) -> &mut NullableVec<u64> {
    let TypedScatterCol::U64(dst) = col else {
        unreachable!();
    };
    dst
}

/// Extracts a mutable `NullableVec<f64>` from a `TypedScatterCol::F64`.
#[inline]
fn as_f64_dst(col: &mut TypedScatterCol) -> &mut NullableVec<f64> {
    let TypedScatterCol::F64(dst) = col else {
        unreachable!();
    };
    dst
}

/// Scatters arbitrary `row_indices` of a nullable primitive source slice into
/// destination partition `NullableVec<T>` buffers with hoisted nullability.
#[inline]
fn scatter_nullable_rows<K: super::super::key_layout::GroupKey, S: Copy, T: Copy + Default>(
    row_indices: &[u32],
    part_indices: &[u8],
    src: (&[S], &[u8], bool),
    dsts: &mut [super::super::partitions::PartitionScatter<K>],
    col_idx: usize,
    mut extract: impl FnMut(&mut TypedScatterCol) -> &mut NullableVec<T>,
    mut convert: impl FnMut(S) -> T,
) {
    let (vals, valid, has_nulls) = src;
    if has_nulls {
        for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
            let r = r as usize;
            let dst = extract(&mut dsts[usize::from(p)].cols[col_idx]);
            if valid[r] != 0 {
                dst.push_non_null(convert(vals[r]));
            } else {
                dst.push_opt(None);
            }
        }
    } else {
        for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
            let dst = extract(&mut dsts[usize::from(p)].cols[col_idx]);
            dst.push_non_null(convert(vals[r as usize]));
        }
    }
}

/// Scatters contiguous rows `start_row..start_row + indices.len()` of a
/// nullable primitive source slice into destination partition `NullableVec<T>`
/// buffers with hoisted nullability.
#[inline]
fn scatter_nullable_range<K: super::super::key_layout::GroupKey, S: Copy, T: Copy + Default>(
    start_row: usize,
    indices: &[u8],
    src: (&[S], &[u8], bool),
    dsts: &mut [super::super::partitions::PartitionScatter<K>],
    col_idx: usize,
    mut extract: impl FnMut(&mut TypedScatterCol) -> &mut NullableVec<T>,
    mut convert: impl FnMut(S) -> T,
) {
    let (vals, valid, has_nulls) = src;
    if has_nulls {
        for (i, &p) in indices.iter().enumerate() {
            let r = start_row + i;
            let dst = extract(&mut dsts[usize::from(p)].cols[col_idx]);
            dst.push_opt((valid[r] != 0).then(|| convert(vals[r])));
        }
    } else {
        for (i, &p) in indices.iter().enumerate() {
            let r = start_row + i;
            let dst = extract(&mut dsts[usize::from(p)].cols[col_idx]);
            dst.push_non_null(convert(vals[r]));
        }
    }
}
