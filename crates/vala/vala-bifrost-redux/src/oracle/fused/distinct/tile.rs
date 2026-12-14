use super::{
    Arc, Array, BoundedStringInterner, ByteArena, CachedDecodedVarBinView, DataFusionError,
    DataFusionResult, DataType, Date32Array, Date32Type, Date64Array, Date64Type, DictTileRef,
    FlatDict, Float64Array, FusedGroupKey, IngestBudget, Int8Array, Int8Type, Int16Array,
    Int16Type, Int32Array, Int32Type, Int64Array, Int64Type, LocalByteHasher, Mask, PrimitiveArray,
    PrimitiveTile, RetainedFlatDict, TileValidity, TimeUnit, TimestampMicrosecondArray,
    TimestampMicrosecondType, TimestampMillisecondArray, TimestampMillisecondType,
    TimestampNanosecondArray, TimestampNanosecondType, TimestampSecondArray, TimestampSecondType,
    UInt8Array, UInt8Type, UInt16Array, UInt16Type, UInt32Array, UInt32Type, UInt64Array,
    UInt64Type, extract_bytes_value, extract_f64_value, extract_group_key, extract_i32_value,
    extract_i64_value, extract_u64_value,
};
#[cfg(test)]
use super::{DistinctScalar, RiderState};

/// Owned group key extracted for `Partial -> Final` state exchange across
/// partitions or workers.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnedGroupKey {
    /// Global zero-group-key aggregate.
    Empty,
    /// Signed 64-bit integer group key (`None` = SQL `NULL`).
    Int64(Option<i64>),
    /// Unsigned 64-bit integer group key (`None` = SQL `NULL`).
    UInt64(Option<u64>),
    /// UTF-8 or binary group key (`None` = SQL `NULL`).
    Bytes(Option<Vec<u8>>),
}

/// Owned per-group partial state emitted by [`FusedDistinctAggregator::finish_partial`]
/// and merged by [`FusedDistinctAggregator::merge_partial`].
#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct PartialDistinctGroup {
    /// Group key.
    pub(crate) key: OwnedGroupKey,
    /// Deduplicated non-null distinct values per `COUNT(DISTINCT)` aggregate.
    pub(crate) distinct_values: Vec<Vec<DistinctScalar>>,
    /// Partial rider accumulator states (`AVG` carries `(sum, count)`, etc.).
    pub(crate) riders: Vec<RiderState>,
}

/// Serializable/mergeable `Partial` state across all groups produced by one
/// worker or partition.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct PartialDistinctState {
    /// Partial groups emitted by this worker/partition.
    pub(crate) groups: Vec<PartialDistinctGroup>,
}

/// Borrowed `<= 1,024`-row column view for tile-based ingestion into
/// [`FusedDistinctAggregator`], consuming Journey 2 [`PrimitiveTile`]s and
/// Journey 3 [`FlatDict`] + prepared code tiles directly without whole-array
/// Arrow materialization.
pub(crate) enum TileColumn<'a> {
    /// Prepared `i8` primitive tile (validity already conjoined with ancestor struct).
    I8(PrimitiveTile<'a, i8>),
    /// Prepared `i16` primitive tile.
    I16(PrimitiveTile<'a, i16>),
    /// Prepared `i32` primitive tile (also `Date32`).
    I32(PrimitiveTile<'a, i32>),
    /// Prepared `i64` primitive tile (also `Date64` and `Timestamp`).
    I64(PrimitiveTile<'a, i64>),
    /// Prepared `u8` primitive tile.
    U8(PrimitiveTile<'a, u8>),
    /// Prepared `u16` primitive tile.
    U16(PrimitiveTile<'a, u16>),
    /// Prepared `u32` primitive tile.
    U32(PrimitiveTile<'a, u32>),
    /// Prepared `u64` primitive tile.
    U64(PrimitiveTile<'a, u64>),
    /// Dictionary-encoded string/binary column backed by a retained
    /// [`RetainedFlatDict`] and prepared `u32` codes.
    DictFlatU32 {
        /// Retained flat dictionary owner (for `O(1)` identity caching).
        dict: &'a RetainedFlatDict,
        /// Prepared `u32` code tile (validity already conjoined with ancestor struct).
        codes: PrimitiveTile<'a, u32>,
    },
    /// Dictionary-encoded string/binary column backed by a retained
    /// [`RetainedFlatDict`] and prepared `u16` codes.
    DictFlatU16 {
        /// Retained flat dictionary owner (for `O(1)` identity caching).
        dict: &'a RetainedFlatDict,
        /// Prepared `u16` code tile (validity already conjoined with ancestor struct).
        codes: PrimitiveTile<'a, u16>,
    },
    /// Dictionary-encoded string/binary column backed by a retained
    /// [`RetainedFlatDict`] and prepared `u8` codes.
    DictFlatU8 {
        /// Retained flat dictionary owner (for `O(1)` identity caching).
        dict: &'a RetainedFlatDict,
        /// Prepared `u8` code tile (validity already conjoined with ancestor struct).
        codes: PrimitiveTile<'a, u8>,
    },
    /// Dictionary-encoded string/binary column backed by a shared
    /// [`CachedDecodedVarBinView`] and prepared `u32` codes.
    DictVarBinViewU32 {
        /// Shared decoded `VarBinView` dictionary owner.
        dict: &'a Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: &'a Mask,
        /// Optional precomputed per-entry 64-bit hashes.
        entry_hashes: Option<&'a [u64]>,
        /// Prepared `u32` code tile (validity already conjoined with ancestor struct).
        codes: PrimitiveTile<'a, u32>,
    },
    /// Dictionary-encoded string/binary column backed by a shared
    /// [`CachedDecodedVarBinView`] and prepared `u16` codes.
    DictVarBinViewU16 {
        /// Shared decoded `VarBinView` dictionary owner.
        dict: &'a Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: &'a Mask,
        /// Optional precomputed per-entry 64-bit hashes.
        entry_hashes: Option<&'a [u64]>,
        /// Prepared `u16` code tile (validity already conjoined with ancestor struct).
        codes: PrimitiveTile<'a, u16>,
    },
    /// Dictionary-encoded string/binary column backed by a shared
    /// [`CachedDecodedVarBinView`] and prepared `u8` codes.
    DictVarBinViewU8 {
        /// Shared decoded `VarBinView` dictionary owner.
        dict: &'a Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: &'a Mask,
        /// Optional precomputed per-entry 64-bit hashes.
        entry_hashes: Option<&'a [u64]>,
        /// Prepared `u8` code tile (validity already conjoined with ancestor struct).
        codes: PrimitiveTile<'a, u8>,
    },
    /// Dictionary-encoded string/binary column backed by a retained
    /// [`CachedFrontCodedFingerprintsEntry`] and prepared `u32` codes.
    DictFrontCodedU32 {
        /// Front-coded dictionary fingerprint entry resolved lazily on demand.
        dict: &'a Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>,
        /// Prepared `u32` code tile.
        codes: PrimitiveTile<'a, u32>,
    },
    /// Dictionary-encoded string/binary column backed by a retained
    /// [`CachedFrontCodedFingerprintsEntry`] and prepared `u16` codes.
    DictFrontCodedU16 {
        /// Front-coded dictionary fingerprint entry resolved lazily on demand.
        dict: &'a Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>,
        /// Prepared `u16` code tile.
        codes: PrimitiveTile<'a, u16>,
    },
    /// Dictionary-encoded string/binary column backed by a retained
    /// [`CachedFrontCodedFingerprintsEntry`] and prepared `u8` codes.
    DictFrontCodedU8 {
        /// Front-coded dictionary fingerprint entry resolved lazily on demand.
        dict: &'a Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>,
        /// Prepared `u8` code tile.
        codes: PrimitiveTile<'a, u8>,
    },
    /// Generic Arrow fallback slice for unsupported encodings or floating-point
    /// columns, preserving optional ancestor `StructArray` validity.
    Arrow {
        /// Arrow array covering at least `offset..offset + tile_len`.
        array: &'a dyn Array,
        /// Starting row offset within `array` for this tile.
        offset: usize,
        /// Starting row offset within `ancestor_mask` for this tile.
        mask_offset: usize,
        /// Optional ancestor `StructArray` validity mask aligned to `mask_offset`.
        ancestor_mask: Option<&'a Mask>,
    },
}

/// Returns `true` when `array` is logically SQL `NULL` at `idx`, resolving
/// dictionary-value validity when `array` is a `DictionaryArray` (where
/// `Array::is_null` only checks key nullness).
#[inline]
fn arrow_value_is_null(array: &dyn Array, idx: usize) -> bool {
    if array.is_null(idx) {
        return true;
    }
    if let DataType::Dictionary(key_dt, _) = array.data_type() {
        macro_rules! check_dict_val_null {
            ($key_ty:ty) => {{
                if let Some(dict) = array
                    .as_any()
                    .downcast_ref::<arrow::array::DictionaryArray<$key_ty>>()
                {
                    return match dict.key(idx) {
                        Some(v_idx) => dict.values().is_null(v_idx),
                        None => true,
                    };
                }
            }};
        }
        match key_dt.as_ref() {
            DataType::Int8 => check_dict_val_null!(arrow::datatypes::Int8Type),
            DataType::Int16 => check_dict_val_null!(arrow::datatypes::Int16Type),
            DataType::Int32 => check_dict_val_null!(arrow::datatypes::Int32Type),
            DataType::Int64 => check_dict_val_null!(arrow::datatypes::Int64Type),
            DataType::UInt8 => check_dict_val_null!(arrow::datatypes::UInt8Type),
            DataType::UInt16 => check_dict_val_null!(arrow::datatypes::UInt16Type),
            DataType::UInt32 => check_dict_val_null!(arrow::datatypes::UInt32Type),
            DataType::UInt64 => check_dict_val_null!(arrow::datatypes::UInt64Type),
            _ => {}
        }
    }
    false
}

/// Returns `true` when `row` is valid under `validity`.
#[inline]
pub(super) fn tile_validity_is_valid(validity: TileValidity<'_>, row: usize) -> bool {
    match validity {
        TileValidity::AllValid => true,
        TileValidity::AllNull => false,
        TileValidity::Mask(mask) => mask[row],
    }
}

/// Looks up `code` in `flat` when `valid` is `true`, returning `Ok(None)` for
/// SQL `NULL` and an internal error if `code` is out of bounds.
#[inline]
fn extract_flat_dict_bytes(
    flat: &FlatDict,
    valid: bool,
    code: u32,
) -> DataFusionResult<Option<&[u8]>> {
    if !valid {
        return Ok(None);
    }
    let bytes = flat.get_bytes(code).ok_or_else(|| {
        DataFusionError::Internal(format!(
            "dictionary code {code} out of bounds for flat dict len={}",
            flat.len()
        ))
    })?;
    Ok(Some(bytes))
}

impl TileColumn<'_> {
    /// Returns `true` when row `row` is SQL `NULL`.
    #[inline]
    pub(super) fn is_null(&self, row: usize) -> bool {
        match self {
            Self::I8(t) => !tile_validity_is_valid(t.validity, row),
            Self::I16(t) => !tile_validity_is_valid(t.validity, row),
            Self::I32(t) => !tile_validity_is_valid(t.validity, row),
            Self::I64(t) => !tile_validity_is_valid(t.validity, row),
            Self::U8(t) => !tile_validity_is_valid(t.validity, row),
            Self::U16(t) => !tile_validity_is_valid(t.validity, row),
            Self::U32(t) => !tile_validity_is_valid(t.validity, row),
            Self::U64(t) => !tile_validity_is_valid(t.validity, row),
            Self::DictFlatU32 { codes, .. } => !tile_validity_is_valid(codes.validity, row),
            Self::DictFlatU16 { codes, .. } => !tile_validity_is_valid(codes.validity, row),
            Self::DictFlatU8 { codes, .. } => !tile_validity_is_valid(codes.validity, row),
            Self::DictVarBinViewU32 {
                validity, codes, ..
            } => {
                !tile_validity_is_valid(codes.validity, row)
                    || !validity.value(codes.values[row] as usize)
            }
            Self::DictVarBinViewU16 {
                validity, codes, ..
            } => {
                !tile_validity_is_valid(codes.validity, row)
                    || !validity.value(usize::from(codes.values[row]))
            }
            Self::DictVarBinViewU8 {
                validity, codes, ..
            } => {
                !tile_validity_is_valid(codes.validity, row)
                    || !validity.value(usize::from(codes.values[row]))
            }
            Self::DictFrontCodedU32 { dict, codes } => {
                !tile_validity_is_valid(codes.validity, row)
                    || !dict.table.is_valid(codes.values[row])
            }
            Self::DictFrontCodedU16 { dict, codes } => {
                !tile_validity_is_valid(codes.validity, row)
                    || !dict.table.is_valid(u32::from(codes.values[row]))
            }
            Self::DictFrontCodedU8 { dict, codes } => {
                !tile_validity_is_valid(codes.validity, row)
                    || !dict.table.is_valid(u32::from(codes.values[row]))
            }
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                ancestor_mask.is_some_and(|m| !m.value(mask_offset + row))
                    || arrow_value_is_null(*array, offset + row)
            }
        }
    }

    /// Extracts a non-null `i32` value at `row`.
    #[inline]
    pub(super) fn extract_i32(&self, row: usize) -> DataFusionResult<Option<i32>> {
        match self {
            Self::I8(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i32::from(t.values[row])))
            }
            Self::I16(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i32::from(t.values[row])))
            }
            Self::I32(t) => Ok(tile_validity_is_valid(t.validity, row).then(|| t.values[row])),
            Self::U8(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i32::from(t.values[row])))
            }
            Self::U16(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i32::from(t.values[row])))
            }
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                if ancestor_mask.is_some_and(|m| !m.value(mask_offset + row)) {
                    return Ok(None);
                }
                extract_i32_value(*array, offset + row)
            }
            _ => Err(DataFusionError::Execution(
                "unsupported tile column representation for i32 distinct value".to_owned(),
            )),
        }
    }
}

/// Contiguous non-null integer slice covering `0..num_rows` resolved once per
/// tile from either a prepared primitive tile or an Arrow primitive array
/// without an ancestor mask.
pub(super) enum ContiguousIntSlice<'a> {
    /// Non-null `i8` values.
    I8(&'a [i8]),
    /// Non-null `i16` values.
    I16(&'a [i16]),
    /// Non-null `i32` (or `Date32`) values.
    I32(&'a [i32]),
    /// Non-null `i64` (or `Date64` / `Timestamp`) values.
    I64(&'a [i64]),
    /// Non-null `u8` values.
    U8(&'a [u8]),
    /// Non-null `u16` values.
    U16(&'a [u16]),
    /// Non-null `u32` values.
    U32(&'a [u32]),
}

/// Contiguous non-null unsigned integer slice convertible to `u64` covering
/// `0..num_rows` resolved once per tile.
pub(super) enum ContiguousU64Slice<'a> {
    /// Non-null `u8` values.
    U8(&'a [u8]),
    /// Non-null `u16` values.
    U16(&'a [u16]),
    /// Non-null `u32` values.
    U32(&'a [u32]),
    /// Non-null `u64` values.
    U64(&'a [u64]),
}

/// Validity view resolved once per tile for a typed nullable primitive slice.
#[derive(Clone, Copy)]
enum ResolvedPrimValidity<'a> {
    /// Every row in `0..num_rows` is valid.
    AllValid,
    /// Every row in `0..num_rows` is `NULL`.
    AllNull,
    /// Prepared primitive tile validity mask indexed directly by `row`.
    TileMask(&'a [bool]),
    /// Arrow array null buffer (indexed by `offset + row`) combined with an
    /// optional ancestor struct validity mask (indexed by `mask_offset + row`).
    Arrow {
        /// Optional Arrow null buffer.
        nulls: Option<&'a arrow::buffer::NullBuffer>,
        /// Row offset inside `nulls`.
        offset: usize,
        /// Optional ancestor struct validity mask.
        ancestor_mask: Option<&'a Mask>,
        /// Row offset inside `ancestor_mask`.
        mask_offset: usize,
    },
}

impl ResolvedPrimValidity<'_> {
    /// Returns `true` when `row` is non-null.
    ///
    /// # Panics
    ///
    /// Panics if `row` is out of bounds for the underlying tile mask, Arrow
    /// null buffer (`offset + row`), or ancestor validity mask
    /// (`mask_offset + row`).
    #[inline]
    fn is_valid(&self, row: usize) -> bool {
        match *self {
            Self::AllValid => true,
            Self::AllNull => false,
            Self::TileMask(mask) => mask[row],
            Self::Arrow {
                nulls,
                offset,
                ancestor_mask,
                mask_offset,
            } => {
                if ancestor_mask.is_some_and(|m| !m.value(mask_offset + row)) {
                    return false;
                }
                nulls.is_none_or(|n| n.is_valid(offset + row))
            }
        }
    }
}

/// Typed primitive slice resolved once per tile (including nullable Arrow
/// arrays) so per-row ingestion never performs dynamic type dispatch or
/// downcasts.
enum ResolvedIntValues<'a> {
    /// `i8` values aligned to `0..num_rows`.
    I8(&'a [i8]),
    /// `i16` values aligned to `0..num_rows`.
    I16(&'a [i16]),
    /// `i32` / `Date32` values aligned to `0..num_rows`.
    I32(&'a [i32]),
    /// `i64` / `Date64` / `Timestamp` values aligned to `0..num_rows`.
    I64(&'a [i64]),
    /// `u8` values aligned to `0..num_rows`.
    U8(&'a [u8]),
    /// `u16` values aligned to `0..num_rows`.
    U16(&'a [u16]),
    /// `u32` values aligned to `0..num_rows`.
    U32(&'a [u32]),
    /// `u64` values aligned to `0..num_rows`.
    U64(&'a [u64]),
}

/// Once-per-tile resolved nullable primitive column combining a typed slice and
/// validity view with zero per-row dynamic downcasts.
pub(super) struct ResolvedNullablePrimCol<'a> {
    /// Contiguous typed values slice covering `0..num_rows`.
    values: ResolvedIntValues<'a>,
    /// Per-row validity view.
    validity: ResolvedPrimValidity<'a>,
}

impl ResolvedNullablePrimCol<'_> {
    /// Reads row `row` as `Option<i64>` without dynamic dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the underlying slice is `U64`,
    /// which cannot widen losslessly into `i64`.
    ///
    /// # Panics
    ///
    /// Panics if `row` is out of bounds for the resolved tile length (`0..num_rows`).
    #[inline]
    pub(super) fn get_i64(&self, row: usize) -> DataFusionResult<Option<i64>> {
        if !self.validity.is_valid(row) {
            return Ok(None);
        }
        match self.values {
            ResolvedIntValues::I8(s) => Ok(Some(i64::from(s[row]))),
            ResolvedIntValues::I16(s) => Ok(Some(i64::from(s[row]))),
            ResolvedIntValues::I32(s) => Ok(Some(i64::from(s[row]))),
            ResolvedIntValues::I64(s) => Ok(Some(s[row])),
            ResolvedIntValues::U8(s) => Ok(Some(i64::from(s[row]))),
            ResolvedIntValues::U16(s) => Ok(Some(i64::from(s[row]))),
            ResolvedIntValues::U32(s) => Ok(Some(i64::from(s[row]))),
            ResolvedIntValues::U64(_) => Err(DataFusionError::Execution(
                "unsupported u64 column for i64 extraction".to_owned(),
            )),
        }
    }

    /// Reads row `row` as `Option<i32>` without dynamic dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the underlying slice cannot
    /// widen losslessly into `i32`.
    ///
    /// # Panics
    ///
    /// Panics if `row` is out of bounds for the resolved tile length (`0..num_rows`).
    #[inline]
    pub(super) fn get_i32(&self, row: usize) -> DataFusionResult<Option<i32>> {
        if !self.validity.is_valid(row) {
            return Ok(None);
        }
        match self.values {
            ResolvedIntValues::I8(s) => Ok(Some(i32::from(s[row]))),
            ResolvedIntValues::I16(s) => Ok(Some(i32::from(s[row]))),
            ResolvedIntValues::I32(s) => Ok(Some(s[row])),
            ResolvedIntValues::U8(s) => Ok(Some(i32::from(s[row]))),
            ResolvedIntValues::U16(s) => Ok(Some(i32::from(s[row]))),
            _ => Err(DataFusionError::Execution(
                "unsupported column width for i32 extraction".to_owned(),
            )),
        }
    }

    /// Reads row `row` as `Option<u64>` without dynamic dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the underlying slice is signed.
    ///
    /// # Panics
    ///
    /// Panics if `row` is out of bounds for the resolved tile length (`0..num_rows`).
    #[inline]
    pub(super) fn get_u64(&self, row: usize) -> DataFusionResult<Option<u64>> {
        if !self.validity.is_valid(row) {
            return Ok(None);
        }
        match self.values {
            ResolvedIntValues::U8(s) => Ok(Some(u64::from(s[row]))),
            ResolvedIntValues::U16(s) => Ok(Some(u64::from(s[row]))),
            ResolvedIntValues::U32(s) => Ok(Some(u64::from(s[row]))),
            ResolvedIntValues::U64(s) => Ok(Some(s[row])),
            _ => Err(DataFusionError::Execution(
                "unsupported signed column for u64 extraction".to_owned(),
            )),
        }
    }
}

impl TileColumn<'_> {
    /// Returns a contiguous non-null [`ContiguousIntSlice`] convertible to `i64`
    /// covering `0..num_rows` when this column is an all-valid primitive integer
    /// tile or a non-null Arrow integer/temporal array without an ancestor mask.
    #[inline]
    pub(super) fn as_contiguous_i64_convertible(
        &self,
        num_rows: usize,
    ) -> Option<ContiguousIntSlice<'_>> {
        match self {
            Self::I8(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousIntSlice::I8)
            }
            Self::I16(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousIntSlice::I16)
            }
            Self::I32(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousIntSlice::I32)
            }
            Self::I64(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousIntSlice::I64)
            }
            Self::U8(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousIntSlice::U8)
            }
            Self::U16(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousIntSlice::U16)
            }
            Self::U32(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousIntSlice::U32)
            }
            Self::Arrow {
                array,
                offset,
                ancestor_mask: None,
                ..
            } if array.null_count() == 0 => {
                let end = offset.checked_add(num_rows)?;
                match array.data_type() {
                    DataType::Int8 => array
                        .as_any()
                        .downcast_ref::<Int8Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I8),
                    DataType::Int16 => array
                        .as_any()
                        .downcast_ref::<Int16Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I16),
                    DataType::Int32 => array
                        .as_any()
                        .downcast_ref::<Int32Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I32),
                    DataType::Date32 => array
                        .as_any()
                        .downcast_ref::<Date32Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I32),
                    DataType::Int64 => array
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I64),
                    DataType::Date64 => array
                        .as_any()
                        .downcast_ref::<Date64Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I64),
                    DataType::Timestamp(TimeUnit::Second, _) => array
                        .as_any()
                        .downcast_ref::<TimestampSecondArray>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I64),
                    DataType::Timestamp(TimeUnit::Millisecond, _) => array
                        .as_any()
                        .downcast_ref::<TimestampMillisecondArray>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I64),
                    DataType::Timestamp(TimeUnit::Microsecond, _) => array
                        .as_any()
                        .downcast_ref::<TimestampMicrosecondArray>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I64),
                    DataType::Timestamp(TimeUnit::Nanosecond, _) => array
                        .as_any()
                        .downcast_ref::<TimestampNanosecondArray>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::I64),
                    DataType::UInt8 => array
                        .as_any()
                        .downcast_ref::<UInt8Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::U8),
                    DataType::UInt16 => array
                        .as_any()
                        .downcast_ref::<UInt16Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::U16),
                    DataType::UInt32 => array
                        .as_any()
                        .downcast_ref::<UInt32Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousIntSlice::U32),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Returns a contiguous non-null [`ContiguousU64Slice`] convertible to `u64`
    /// covering `0..num_rows` when this column is an all-valid unsigned integer
    /// tile or a non-null Arrow unsigned integer array without an ancestor mask.
    #[inline]
    pub(super) fn as_contiguous_u64_convertible(
        &self,
        num_rows: usize,
    ) -> Option<ContiguousU64Slice<'_>> {
        match self {
            Self::U8(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousU64Slice::U8)
            }
            Self::U16(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousU64Slice::U16)
            }
            Self::U32(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousU64Slice::U32)
            }
            Self::U64(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows).map(ContiguousU64Slice::U64)
            }
            Self::Arrow {
                array,
                offset,
                ancestor_mask: None,
                ..
            } if array.null_count() == 0 => {
                let end = offset.checked_add(num_rows)?;
                match array.data_type() {
                    DataType::UInt8 => array
                        .as_any()
                        .downcast_ref::<UInt8Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousU64Slice::U8),
                    DataType::UInt16 => array
                        .as_any()
                        .downcast_ref::<UInt16Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousU64Slice::U16),
                    DataType::UInt32 => array
                        .as_any()
                        .downcast_ref::<UInt32Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousU64Slice::U32),
                    DataType::UInt64 => array
                        .as_any()
                        .downcast_ref::<UInt64Array>()
                        .and_then(|a| a.values().get(*offset..end))
                        .map(ContiguousU64Slice::U64),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Resolves a sliced Arrow primitive integer/temporal array into a
    /// [`ResolvedIntValues`] view covering `range`.
    #[inline]
    fn resolve_arrow_int_values(
        array: &dyn Array,
        range: std::ops::Range<usize>,
    ) -> Option<ResolvedIntValues<'_>> {
        /// Downcasts `array` to `PrimitiveArray<T>` and slices its native values buffer.
        #[inline]
        fn slice_values<T: arrow::datatypes::ArrowPrimitiveType>(
            array: &dyn Array,
            range: std::ops::Range<usize>,
        ) -> Option<&[T::Native]> {
            array
                .as_any()
                .downcast_ref::<PrimitiveArray<T>>()?
                .values()
                .get(range)
        }

        match array.data_type() {
            DataType::Int8 => slice_values::<Int8Type>(array, range).map(ResolvedIntValues::I8),
            DataType::Int16 => slice_values::<Int16Type>(array, range).map(ResolvedIntValues::I16),
            DataType::Int32 => slice_values::<Int32Type>(array, range).map(ResolvedIntValues::I32),
            DataType::Date32 => {
                slice_values::<Date32Type>(array, range).map(ResolvedIntValues::I32)
            }
            DataType::Int64 => slice_values::<Int64Type>(array, range).map(ResolvedIntValues::I64),
            DataType::Date64 => {
                slice_values::<Date64Type>(array, range).map(ResolvedIntValues::I64)
            }
            DataType::Timestamp(TimeUnit::Second, _) => {
                slice_values::<TimestampSecondType>(array, range).map(ResolvedIntValues::I64)
            }
            DataType::Timestamp(TimeUnit::Millisecond, _) => {
                slice_values::<TimestampMillisecondType>(array, range).map(ResolvedIntValues::I64)
            }
            DataType::Timestamp(TimeUnit::Microsecond, _) => {
                slice_values::<TimestampMicrosecondType>(array, range).map(ResolvedIntValues::I64)
            }
            DataType::Timestamp(TimeUnit::Nanosecond, _) => {
                slice_values::<TimestampNanosecondType>(array, range).map(ResolvedIntValues::I64)
            }
            DataType::UInt8 => slice_values::<UInt8Type>(array, range).map(ResolvedIntValues::U8),
            DataType::UInt16 => {
                slice_values::<UInt16Type>(array, range).map(ResolvedIntValues::U16)
            }
            DataType::UInt32 => {
                slice_values::<UInt32Type>(array, range).map(ResolvedIntValues::U32)
            }
            DataType::UInt64 => {
                slice_values::<UInt64Type>(array, range).map(ResolvedIntValues::U64)
            }
            _ => None,
        }
    }

    /// Resolves this column once per tile into a [`ResolvedNullablePrimCol`]
    /// (covering both prepared primitive tiles and nullable Arrow integer/temporal
    /// arrays) so per-row ingestion avoids repeated `data_type()` matching and
    /// `as_any().downcast_ref()` calls.
    #[inline]
    pub(super) fn resolve_nullable_prim(
        &self,
        num_rows: usize,
    ) -> Option<ResolvedNullablePrimCol<'_>> {
        /// Maps a prepared primitive tile's [`TileValidity`] into a
        /// [`ResolvedPrimValidity`] view with matching lifetime.
        fn map_tile_validity(v: TileValidity<'_>) -> ResolvedPrimValidity<'_> {
            match v {
                TileValidity::AllValid => ResolvedPrimValidity::AllValid,
                TileValidity::AllNull => ResolvedPrimValidity::AllNull,
                TileValidity::Mask(m) => ResolvedPrimValidity::TileMask(m),
            }
        }
        match self {
            Self::I8(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::I8(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::I16(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::I16(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::I32(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::I32(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::I64(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::I64(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::U8(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::U8(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::U16(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::U16(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::U32(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::U32(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::U64(t) => Some(ResolvedNullablePrimCol {
                values: ResolvedIntValues::U64(t.values.get(..num_rows)?),
                validity: map_tile_validity(t.validity),
            }),
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                let end = offset.checked_add(num_rows)?;
                let values = Self::resolve_arrow_int_values(*array, *offset..end)?;
                let nulls = array.nulls().filter(|_| array.null_count() > 0);
                let validity = if nulls.is_none() && ancestor_mask.is_none() {
                    ResolvedPrimValidity::AllValid
                } else {
                    ResolvedPrimValidity::Arrow {
                        nulls,
                        offset: *offset,
                        ancestor_mask: *ancestor_mask,
                        mask_offset: *mask_offset,
                    }
                };
                Some(ResolvedNullablePrimCol { values, validity })
            }
            _ => None,
        }
    }

    /// Returns a contiguous non-null `&[i32]` slice covering `0..num_rows` when
    /// this column is an all-valid `i32` tile or non-null Arrow `Int32Array`
    /// without an ancestor mask, eliminating per-row dynamic downcasts.
    #[inline]
    pub(super) fn as_contiguous_i32_slice(&self, num_rows: usize) -> Option<&[i32]> {
        match self {
            Self::I32(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows)
            }
            Self::Arrow {
                array,
                offset,
                ancestor_mask: None,
                ..
            } if array.null_count() == 0 => array
                .as_any()
                .downcast_ref::<Int32Array>()
                .and_then(|a| a.values().get(*offset..(*offset + num_rows))),
            _ => None,
        }
    }

    /// Returns a contiguous non-null `&[i64]` slice covering `0..num_rows` when
    /// this column is an all-valid `i64` tile or non-null Arrow `Int64Array`
    /// without an ancestor mask, eliminating per-row dynamic downcasts.
    #[inline]
    pub(super) fn as_contiguous_i64_slice(&self, num_rows: usize) -> Option<&[i64]> {
        match self {
            Self::I64(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows)
            }
            Self::Arrow {
                array,
                offset,
                ancestor_mask: None,
                ..
            } if array.null_count() == 0 => array
                .as_any()
                .downcast_ref::<Int64Array>()
                .and_then(|a| a.values().get(*offset..(*offset + num_rows))),
            _ => None,
        }
    }

    /// Returns a contiguous non-null `&[u64]` slice covering `0..num_rows` when
    /// this column is a non-null `U64` tile or Arrow `UInt64Array` without an
    /// ancestor mask.
    #[inline]
    pub(super) fn as_contiguous_u64_slice(&self, num_rows: usize) -> Option<&[u64]> {
        match self {
            Self::U64(t) if matches!(t.validity, TileValidity::AllValid) => {
                t.values.get(..num_rows)
            }
            Self::Arrow {
                array,
                offset,
                ancestor_mask: None,
                ..
            } if array.null_count() == 0 => array
                .as_any()
                .downcast_ref::<UInt64Array>()
                .and_then(|a| a.values().get(*offset..(*offset + num_rows))),
            _ => None,
        }
    }

    /// Returns a contiguous non-null `&[f64]` slice covering `0..num_rows` when
    /// this column is a non-null Arrow `Float64Array` without an ancestor mask.
    #[inline]
    pub(super) fn as_contiguous_f64_slice(&self, num_rows: usize) -> Option<&[f64]> {
        match self {
            Self::Arrow {
                array,
                offset,
                ancestor_mask: None,
                ..
            } if array.null_count() == 0 => array
                .as_any()
                .downcast_ref::<Float64Array>()
                .and_then(|a| a.values().get(*offset..(*offset + num_rows))),
            _ => None,
        }
    }

    /// Extracts a non-null `i64` value at `row`.
    #[inline]
    pub(super) fn extract_i64(&self, row: usize) -> DataFusionResult<Option<i64>> {
        match self {
            Self::I8(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])))
            }
            Self::I16(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])))
            }
            Self::I32(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])))
            }
            Self::I64(t) => Ok(tile_validity_is_valid(t.validity, row).then(|| t.values[row])),
            Self::U8(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])))
            }
            Self::U16(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])))
            }
            Self::U32(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])))
            }
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                if ancestor_mask.is_some_and(|m| !m.value(mask_offset + row)) {
                    return Ok(None);
                }
                extract_i64_value(*array, offset + row)
            }
            _ => Err(DataFusionError::Execution(
                "unsupported tile column representation for i64 value".to_owned(),
            )),
        }
    }

    /// Extracts a non-null `u64` value at `row`.
    #[inline]
    pub(super) fn extract_u64(&self, row: usize) -> DataFusionResult<Option<u64>> {
        match self {
            Self::U8(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| u64::from(t.values[row])))
            }
            Self::U16(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| u64::from(t.values[row])))
            }
            Self::U32(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| u64::from(t.values[row])))
            }
            Self::U64(t) => Ok(tile_validity_is_valid(t.validity, row).then(|| t.values[row])),
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                if ancestor_mask.is_some_and(|m| !m.value(mask_offset + row)) {
                    return Ok(None);
                }
                extract_u64_value(*array, offset + row)
            }
            _ => Err(DataFusionError::Execution(
                "unsupported tile column representation for u64 value".to_owned(),
            )),
        }
    }

    /// Extracts a non-null `f64` value at `row`.
    #[inline]
    pub(super) fn extract_f64(&self, row: usize) -> DataFusionResult<Option<f64>> {
        match self {
            Self::I8(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| f64::from(t.values[row])))
            }
            Self::I16(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| f64::from(t.values[row])))
            }
            Self::I32(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| f64::from(t.values[row])))
            }
            Self::I64(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| t.values[row] as f64))
            }
            Self::U8(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| f64::from(t.values[row])))
            }
            Self::U16(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| f64::from(t.values[row])))
            }
            Self::U32(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| f64::from(t.values[row])))
            }
            Self::U64(t) => {
                Ok(tile_validity_is_valid(t.validity, row).then(|| t.values[row] as f64))
            }
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                if ancestor_mask.is_some_and(|m| !m.value(mask_offset + row)) {
                    return Ok(None);
                }
                extract_f64_value(*array, offset + row)
            }
            _ => Err(DataFusionError::Execution(
                "unsupported tile column representation for numeric rider".to_owned(),
            )),
        }
    }

    /// Extracts a non-null byte slice at `row` from a flat dictionary or Arrow column.
    #[inline]
    pub(super) fn extract_bytes(&self, row: usize) -> DataFusionResult<Option<&[u8]>> {
        match self {
            Self::DictFlatU32 { dict, codes } => extract_flat_dict_bytes(
                dict.flat(),
                tile_validity_is_valid(codes.validity, row),
                codes.values[row],
            ),
            Self::DictFlatU16 { dict, codes } => extract_flat_dict_bytes(
                dict.flat(),
                tile_validity_is_valid(codes.validity, row),
                u32::from(codes.values[row]),
            ),
            Self::DictFlatU8 { dict, codes } => extract_flat_dict_bytes(
                dict.flat(),
                tile_validity_is_valid(codes.validity, row),
                u32::from(codes.values[row]),
            ),
            Self::DictVarBinViewU32 {
                dict,
                validity,
                codes,
                ..
            } => {
                if !tile_validity_is_valid(codes.validity, row) {
                    return Ok(None);
                }
                let idx = usize::try_from(codes.values[row]).map_err(|_| {
                    DataFusionError::Internal("dictionary code exceeds usize".to_owned())
                })?;
                if idx >= dict.len() {
                    return Err(DataFusionError::Internal(format!(
                        "dictionary code {} out of bounds for varbinview dict len={}",
                        codes.values[row],
                        dict.len()
                    )));
                }
                Ok(validity.value(idx).then(|| dict.bytes_at(idx)))
            }
            Self::DictVarBinViewU16 {
                dict,
                validity,
                codes,
                ..
            } => {
                if !tile_validity_is_valid(codes.validity, row) {
                    return Ok(None);
                }
                let idx = usize::from(codes.values[row]);
                if idx >= dict.len() {
                    return Err(DataFusionError::Internal(format!(
                        "dictionary code {} out of bounds for varbinview dict len={}",
                        codes.values[row],
                        dict.len()
                    )));
                }
                Ok(validity.value(idx).then(|| dict.bytes_at(idx)))
            }
            Self::DictVarBinViewU8 {
                dict,
                validity,
                codes,
                ..
            } => {
                if !tile_validity_is_valid(codes.validity, row) {
                    return Ok(None);
                }
                let idx = usize::from(codes.values[row]);
                if idx >= dict.len() {
                    return Err(DataFusionError::Internal(format!(
                        "dictionary code {} out of bounds for varbinview dict len={}",
                        codes.values[row],
                        dict.len()
                    )));
                }
                Ok(validity.value(idx).then(|| dict.bytes_at(idx)))
            }
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                if ancestor_mask.is_some_and(|m| !m.value(mask_offset + row)) {
                    return Ok(None);
                }
                extract_bytes_value(*array, offset + row)
            }
            _ => Err(DataFusionError::Execution(
                "unsupported tile column representation for bytes value".to_owned(),
            )),
        }
    }

    /// Extracts row `row` into a [`FusedGroupKey`], pre-admitting any arena
    /// growth through `budget` before interning byte keys into `arena`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if arena growth exceeds
    /// the query memory pool, or [`DataFusionError::Execution`] for unsupported
    /// types.
    #[inline]
    pub(super) fn extract_group_key(
        &self,
        row: usize,
        str_interner: &mut BoundedStringInterner,
        arena: &mut ByteArena,
        hasher: &LocalByteHasher,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<FusedGroupKey> {
        match self {
            Self::I8(t) => Ok(FusedGroupKey::Int64(
                tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])),
            )),
            Self::I16(t) => Ok(FusedGroupKey::Int64(
                tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])),
            )),
            Self::I32(t) => Ok(FusedGroupKey::Int64(
                tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])),
            )),
            Self::I64(t) => Ok(FusedGroupKey::Int64(
                tile_validity_is_valid(t.validity, row).then(|| t.values[row]),
            )),
            Self::U8(t) => Ok(FusedGroupKey::Int64(
                tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])),
            )),
            Self::U16(t) => Ok(FusedGroupKey::Int64(
                tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])),
            )),
            Self::U32(t) => Ok(FusedGroupKey::Int64(
                tile_validity_is_valid(t.validity, row).then(|| i64::from(t.values[row])),
            )),
            Self::U64(t) => Ok(FusedGroupKey::UInt64(
                tile_validity_is_valid(t.validity, row).then(|| t.values[row]),
            )),
            Self::DictFlatU32 { .. }
            | Self::DictFlatU16 { .. }
            | Self::DictFlatU8 { .. }
            | Self::DictVarBinViewU32 { .. }
            | Self::DictVarBinViewU16 { .. }
            | Self::DictVarBinViewU8 { .. } => match self.extract_bytes(row)? {
                Some(bytes) => Ok(FusedGroupKey::Str(Some(
                    str_interner.try_intern(bytes, arena, hasher, budget)?,
                ))),
                None => Ok(FusedGroupKey::Str(None)),
            },
            Self::DictFrontCodedU32 { .. }
            | Self::DictFrontCodedU16 { .. }
            | Self::DictFrontCodedU8 { .. } => Err(DataFusionError::Internal(
                "front-coded dictionary column must flow through composite DictCodeRef path"
                    .to_owned(),
            )),
            Self::Arrow {
                array,
                offset,
                mask_offset,
                ancestor_mask,
            } => {
                let idx = offset + row;
                if ancestor_mask.is_some_and(|m| !m.value(mask_offset + row)) {
                    let logical = match array.data_type() {
                        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
                        other => other,
                    };
                    return Ok(match logical {
                        DataType::UInt64 => FusedGroupKey::UInt64(None),
                        DataType::Utf8
                        | DataType::LargeUtf8
                        | DataType::Utf8View
                        | DataType::Binary
                        | DataType::LargeBinary
                        | DataType::BinaryView => FusedGroupKey::Str(None),
                        _ => FusedGroupKey::Int64(None),
                    });
                }
                extract_group_key(*array, idx, str_interner, arena, hasher, budget)
            }
        }
    }

    /// Returns `(DictTileRef, DictCodeTile)` when this column is a flat or
    /// `VarBinView` dictionary column.
    #[inline]
    pub(super) fn as_dict_tile(&self) -> Option<(DictTileRef<'_>, DictCodeTile<'_>)> {
        match self {
            Self::DictFlatU32 { dict, codes } => {
                Some((DictTileRef::Flat(dict), DictCodeTile::U32(codes)))
            }
            Self::DictFlatU16 { dict, codes } => {
                Some((DictTileRef::Flat(dict), DictCodeTile::U16(codes)))
            }
            Self::DictFlatU8 { dict, codes } => {
                Some((DictTileRef::Flat(dict), DictCodeTile::U8(codes)))
            }
            Self::DictVarBinViewU32 {
                dict,
                validity,
                entry_hashes,
                codes,
            } => Some((
                DictTileRef::VarBinView {
                    dict,
                    validity,
                    entry_hashes: *entry_hashes,
                },
                DictCodeTile::U32(codes),
            )),
            Self::DictVarBinViewU16 {
                dict,
                validity,
                entry_hashes,
                codes,
            } => Some((
                DictTileRef::VarBinView {
                    dict,
                    validity,
                    entry_hashes: *entry_hashes,
                },
                DictCodeTile::U16(codes),
            )),
            Self::DictVarBinViewU8 {
                dict,
                validity,
                entry_hashes,
                codes,
            } => Some((
                DictTileRef::VarBinView {
                    dict,
                    validity,
                    entry_hashes: *entry_hashes,
                },
                DictCodeTile::U8(codes),
            )),
            _ => None,
        }
    }

    /// Returns `(DictTileRef, DictCodeTile)` for any dictionary-encoded column,
    /// including lazy front-coded dictionaries used by composite keys.
    #[inline]
    pub(super) fn as_dict_tile_any(&self) -> Option<(DictTileRef<'_>, DictCodeTile<'_>)> {
        if let Some(pair) = self.as_dict_tile() {
            return Some(pair);
        }
        match self {
            Self::DictFrontCodedU32 { dict, codes } => {
                Some((DictTileRef::FrontCoded(dict), DictCodeTile::U32(codes)))
            }
            Self::DictFrontCodedU16 { dict, codes } => {
                Some((DictTileRef::FrontCoded(dict), DictCodeTile::U16(codes)))
            }
            Self::DictFrontCodedU8 { dict, codes } => {
                Some((DictTileRef::FrontCoded(dict), DictCodeTile::U8(codes)))
            }
            _ => None,
        }
    }

    /// Returns `(&RetainedFlatDict, DictCodeTile)` when this column is backed by
    /// a [`RetainedFlatDict`].
    #[inline]
    pub(super) fn as_flat_dict_tile(&self) -> Option<(&RetainedFlatDict, DictCodeTile<'_>)> {
        match self {
            Self::DictFlatU32 { dict, codes } => Some((dict, DictCodeTile::U32(codes))),
            Self::DictFlatU16 { dict, codes } => Some((dict, DictCodeTile::U16(codes))),
            Self::DictFlatU8 { dict, codes } => Some((dict, DictCodeTile::U8(codes))),
            _ => None,
        }
    }
}

/// Borrowed dictionary code tile parameterized by integer code width so callers
/// dispatch once per tile instead of expanding per-width macros.
#[derive(Clone, Copy)]
pub(super) enum DictCodeTile<'a> {
    /// 32-bit unsigned dictionary codes.
    U32(&'a PrimitiveTile<'a, u32>),
    /// 16-bit unsigned dictionary codes.
    U16(&'a PrimitiveTile<'a, u16>),
    /// 8-bit unsigned dictionary codes.
    U8(&'a PrimitiveTile<'a, u8>),
}
