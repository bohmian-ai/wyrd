//! Prepared-tile and generic-Arrow scalar aggregate update loops.
//!
//! Prepared integer tiles branch once per tile on [`TileValidity`] so
//! [`TileValidity::AllValid`] runs tight branch-free loops,
//! [`TileValidity::AllNull`] is an O(1) no-op, and [`TileValidity::Mask`]
//! applies ancestor-conjoined per-row validity cleanly.

use arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryViewArray, Date32Array, Date64Array, Float32Array,
    Float64Array, Int8Array, Int16Array, Int32Array, Int64Array, LargeBinaryArray,
    LargeStringArray, StringArray, StringViewArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
    UInt16Array, UInt32Array, UInt64Array,
};
use arrow::datatypes::{DataType, TimeUnit};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
use vortex::mask::Mask;

use super::ScalarAggState;
use crate::oracle::fused::spec::ScalarAggKind;

/// Adds `row_count` to every [`ScalarAggKind::CountStar`] state in `states`.
#[inline]
pub(crate) fn update_count_star(
    states: &mut [ScalarAggState],
    aggs: &[ScalarAggKind],
    row_count: usize,
) {
    if row_count == 0 {
        return;
    }
    let delta = i64::try_from(row_count).unwrap_or(i64::MAX);
    for (state, kind) in states.iter_mut().zip(aggs.iter()) {
        if matches!(kind, ScalarAggKind::CountStar)
            && let ScalarAggState::Count(cnt) = state
        {
            *cnt = cnt.wrapping_add(delta);
        }
    }
}

/// Trait mapping signed FastLanes integer types (`i8`, `i16`, `i32`, `i64`) to
/// `i64` / `f64` for zero-overhead scalar tile aggregation.
pub(crate) trait SignedTileInt: Copy {
    /// Widens this signed integer losslessly to `i64`.
    fn into_i64(self) -> i64;
}

impl SignedTileInt for i8 {
    #[inline]
    fn into_i64(self) -> i64 {
        i64::from(self)
    }
}
impl SignedTileInt for i16 {
    #[inline]
    fn into_i64(self) -> i64 {
        i64::from(self)
    }
}
impl SignedTileInt for i32 {
    #[inline]
    fn into_i64(self) -> i64 {
        i64::from(self)
    }
}
impl SignedTileInt for i64 {
    #[inline]
    fn into_i64(self) -> i64 {
        self
    }
}

/// Trait mapping unsigned FastLanes integer types (`u8`, `u16`, `u32`, `u64`)
/// to `u64` / `f64` for zero-overhead scalar tile aggregation.
pub(crate) trait UnsignedTileInt: Copy {
    /// Widens this unsigned integer losslessly to `u64`.
    fn into_u64(self) -> u64;
}

impl UnsignedTileInt for u8 {
    #[inline]
    fn into_u64(self) -> u64 {
        u64::from(self)
    }
}
impl UnsignedTileInt for u16 {
    #[inline]
    fn into_u64(self) -> u64 {
        u64::from(self)
    }
}
impl UnsignedTileInt for u32 {
    #[inline]
    fn into_u64(self) -> u64 {
        u64::from(self)
    }
}
impl UnsignedTileInt for u64 {
    #[inline]
    fn into_u64(self) -> u64 {
        self
    }
}

/// Updates every aggregate in `agg_indices` from one prepared signed integer
/// [`PrimitiveTile`].
pub(crate) fn update_tile_signed<T: SignedTileInt>(
    states: &mut [ScalarAggState],
    agg_indices: &[usize],
    tile: PrimitiveTile<'_, T>,
) {
    if tile.values.is_empty() {
        return;
    }
    match tile.validity {
        TileValidity::AllNull => {}
        TileValidity::AllValid => {
            let values = tile.values;
            let len = values.len();
            for &agg_idx in agg_indices {
                match &mut states[agg_idx] {
                    ScalarAggState::Count(cnt) => {
                        *cnt = cnt.wrapping_add(i64::try_from(len).unwrap_or(i64::MAX));
                    }
                    ScalarAggState::SumI64 { sum, has_value } => {
                        let mut acc = *sum;
                        for &v in values {
                            acc = acc.wrapping_add(v.into_i64());
                        }
                        *sum = acc;
                        *has_value = true;
                    }
                    ScalarAggState::SumF64 { sum, has_value } => {
                        let mut acc = *sum;
                        for &v in values {
                            acc += v.into_i64() as f64;
                        }
                        *sum = acc;
                        *has_value = true;
                    }
                    ScalarAggState::Avg { sum, count } => {
                        let mut acc = *sum;
                        for &v in values {
                            acc += v.into_i64() as f64;
                        }
                        *sum = acc;
                        *count = count.saturating_add(len as u64);
                    }
                    ScalarAggState::MinI64 { value, has_value } => {
                        let mut cur = if *has_value {
                            *value
                        } else {
                            values[0].into_i64()
                        };
                        for &v in values {
                            let x = v.into_i64();
                            if x < cur {
                                cur = x;
                            }
                        }
                        *value = cur;
                        *has_value = true;
                    }
                    ScalarAggState::MaxI64 { value, has_value } => {
                        let mut cur = if *has_value {
                            *value
                        } else {
                            values[0].into_i64()
                        };
                        for &v in values {
                            let x = v.into_i64();
                            if x > cur {
                                cur = x;
                            }
                        }
                        *value = cur;
                        *has_value = true;
                    }
                    _ => {}
                }
            }
        }
        TileValidity::Mask(mask) => {
            let values = tile.values;
            for &agg_idx in agg_indices {
                match &mut states[agg_idx] {
                    ScalarAggState::Count(cnt) => {
                        let mut valid_count = 0_i64;
                        for &is_valid in mask {
                            valid_count += i64::from(is_valid);
                        }
                        *cnt = cnt.wrapping_add(valid_count);
                    }
                    ScalarAggState::SumI64 { sum, has_value } => {
                        let mut acc = *sum;
                        let mut any = *has_value;
                        for (&v, &is_valid) in values.iter().zip(mask.iter()) {
                            if is_valid {
                                acc = acc.wrapping_add(v.into_i64());
                                any = true;
                            }
                        }
                        *sum = acc;
                        *has_value = any;
                    }
                    ScalarAggState::SumF64 { sum, has_value } => {
                        let mut acc = *sum;
                        let mut any = *has_value;
                        for (&v, &is_valid) in values.iter().zip(mask.iter()) {
                            if is_valid {
                                acc += v.into_i64() as f64;
                                any = true;
                            }
                        }
                        *sum = acc;
                        *has_value = any;
                    }
                    ScalarAggState::Avg { sum, count } => {
                        let mut acc = *sum;
                        let mut cnt = *count;
                        for (&v, &is_valid) in values.iter().zip(mask.iter()) {
                            if is_valid {
                                acc += v.into_i64() as f64;
                                cnt = cnt.saturating_add(1);
                            }
                        }
                        *sum = acc;
                        *count = cnt;
                    }
                    ScalarAggState::MinI64 { value, has_value } => {
                        let mut cur = *value;
                        let mut any = *has_value;
                        for (&v, &is_valid) in values.iter().zip(mask.iter()) {
                            if is_valid {
                                let x = v.into_i64();
                                if !any || x < cur {
                                    cur = x;
                                    any = true;
                                }
                            }
                        }
                        *value = cur;
                        *has_value = any;
                    }
                    ScalarAggState::MaxI64 { value, has_value } => {
                        let mut cur = *value;
                        let mut any = *has_value;
                        for (&v, &is_valid) in values.iter().zip(mask.iter()) {
                            if is_valid {
                                let x = v.into_i64();
                                if !any || x > cur {
                                    cur = x;
                                    any = true;
                                }
                            }
                        }
                        *value = cur;
                        *has_value = any;
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Updates every aggregate in `agg_indices` from one prepared unsigned integer
/// [`PrimitiveTile`].
pub(crate) fn update_tile_unsigned<T: UnsignedTileInt>(
    states: &mut [ScalarAggState],
    agg_indices: &[usize],
    tile: PrimitiveTile<'_, T>,
) {
    if tile.values.is_empty() {
        return;
    }
    match tile.validity {
        TileValidity::AllNull => {}
        TileValidity::AllValid => {
            let values = tile.values;
            let len = values.len();
            for &agg_idx in agg_indices {
                match &mut states[agg_idx] {
                    ScalarAggState::Count(cnt) => {
                        *cnt = cnt.wrapping_add(i64::try_from(len).unwrap_or(i64::MAX));
                    }
                    ScalarAggState::SumU64 { sum, has_value } => {
                        let mut acc = *sum;
                        for &v in values {
                            acc = acc.wrapping_add(v.into_u64());
                        }
                        *sum = acc;
                        *has_value = true;
                    }
                    ScalarAggState::SumI64 { sum, has_value } => {
                        let mut acc = *sum;
                        for &v in values {
                            acc = acc.wrapping_add(v.into_u64().cast_signed());
                        }
                        *sum = acc;
                        *has_value = true;
                    }
                    ScalarAggState::SumF64 { sum, has_value } => {
                        let mut acc = *sum;
                        for &v in values {
                            acc += v.into_u64() as f64;
                        }
                        *sum = acc;
                        *has_value = true;
                    }
                    ScalarAggState::Avg { sum, count } => {
                        let mut acc = *sum;
                        for &v in values {
                            acc += v.into_u64() as f64;
                        }
                        *sum = acc;
                        *count = count.saturating_add(len as u64);
                    }
                    ScalarAggState::MinU64 { value, has_value } => {
                        let mut cur = if *has_value {
                            *value
                        } else {
                            values[0].into_u64()
                        };
                        for &v in values {
                            let x = v.into_u64();
                            if x < cur {
                                cur = x;
                            }
                        }
                        *value = cur;
                        *has_value = true;
                    }
                    ScalarAggState::MaxU64 { value, has_value } => {
                        let mut cur = if *has_value {
                            *value
                        } else {
                            values[0].into_u64()
                        };
                        for &v in values {
                            let x = v.into_u64();
                            if x > cur {
                                cur = x;
                            }
                        }
                        *value = cur;
                        *has_value = true;
                    }
                    _ => {}
                }
            }
        }
        TileValidity::Mask(mask) => {
            let values = tile.values;
            for &agg_idx in agg_indices {
                match &mut states[agg_idx] {
                    ScalarAggState::Count(cnt) => {
                        let mut valid_count = 0_i64;
                        for &is_valid in mask {
                            valid_count += i64::from(is_valid);
                        }
                        *cnt = cnt.wrapping_add(valid_count);
                    }
                    ScalarAggState::SumU64 { sum, has_value } => {
                        let mut acc = *sum;
                        let mut any = *has_value;
                        for (&v, &is_valid) in values.iter().zip(mask.iter()) {
                            if is_valid {
                                acc = acc.wrapping_add(v.into_u64());
                                any = true;
                            }
                        }
                        *sum = acc;
                        *has_value = any;
                    }
                    ScalarAggState::SumI64 { sum, has_value } => {
                        let mut acc = *sum;
                        let mut any = *has_value;
                        for (&v, &is_valid) in values.iter().zip(mask.iter()) {
                            if is_valid {
                                acc = acc.wrapping_add(v.into_u64().cast_signed());
                                any = true;
                            }
                        }
                        *sum = acc;
                        *has_value = any;
                    }
                    ScalarAggState::SumF64 { sum, has_value } => {
                        let mut acc = *sum;
                        let mut any = *has_value;
                        for (&v, &is_valid) in values.iter().zip(mask.iter()) {
                            if is_valid {
                                acc += v.into_u64() as f64;
                                any = true;
                            }
                        }
                        *sum = acc;
                        *has_value = any;
                    }
                    ScalarAggState::Avg { sum, count } => {
                        let mut acc = *sum;
                        let mut cnt = *count;
                        for (&v, &is_valid) in values.iter().zip(mask.iter()) {
                            if is_valid {
                                acc += v.into_u64() as f64;
                                cnt = cnt.saturating_add(1);
                            }
                        }
                        *sum = acc;
                        *count = cnt;
                    }
                    ScalarAggState::MinU64 { value, has_value } => {
                        let mut cur = *value;
                        let mut any = *has_value;
                        for (&v, &is_valid) in values.iter().zip(mask.iter()) {
                            if is_valid {
                                let x = v.into_u64();
                                if !any || x < cur {
                                    cur = x;
                                    any = true;
                                }
                            }
                        }
                        *value = cur;
                        *has_value = any;
                    }
                    ScalarAggState::MaxU64 { value, has_value } => {
                        let mut cur = *value;
                        let mut any = *has_value;
                        for (&v, &is_valid) in values.iter().zip(mask.iter()) {
                            if is_valid {
                                let x = v.into_u64();
                                if !any || x > cur {
                                    cur = x;
                                    any = true;
                                }
                            }
                        }
                        *value = cur;
                        *has_value = any;
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Returns `true` when both `ancestor` (if present) and `array` mark row `row`
/// as valid (non-null).
#[inline]
fn row_is_valid(array: &dyn Array, ancestor: Option<&Mask>, row: usize) -> bool {
    if array.is_null(row) {
        return false;
    }
    match ancestor {
        None | Some(Mask::AllTrue(_)) => true,
        Some(Mask::AllFalse(_)) => false,
        Some(Mask::Values(vals)) => vals.value(row),
    }
}

/// Generic fallback update for any decoded Arrow [`ArrayRef`], conjoining an
/// optional `ancestor` validity [`Mask`] so ancestor struct nulls are never
/// dropped.
///
/// # Errors
///
/// Returns a [`DataFusionError::Execution`] if `array`'s Arrow type does not
/// match the expected aggregate state family.
pub(crate) fn update_from_arrow_array(
    states: &mut [ScalarAggState],
    agg_indices: &[usize],
    array: &ArrayRef,
    ancestor: Option<&Mask>,
) -> DataFusionResult<()> {
    let len = array.len();
    if len == 0 || matches!(ancestor, Some(Mask::AllFalse(_))) {
        return Ok(());
    }

    for &agg_idx in agg_indices {
        let state = &mut states[agg_idx];
        if let ScalarAggState::Count(cnt) = state {
            let valid = count_valid_rows(array.as_ref(), ancestor);
            *cnt = cnt.wrapping_add(i64::try_from(valid).unwrap_or(i64::MAX));
            continue;
        }
        match array.data_type() {
            DataType::Int8 => {
                let arr = downcast_arrow::<Int8Array>(array)?;
                update_signed_arrow(state, arr.values(), array.as_ref(), ancestor, i64::from);
            }
            DataType::Int16 => {
                let arr = downcast_arrow::<Int16Array>(array)?;
                update_signed_arrow(state, arr.values(), array.as_ref(), ancestor, i64::from);
            }
            DataType::Int32 => {
                let arr = downcast_arrow::<Int32Array>(array)?;
                update_signed_arrow(state, arr.values(), array.as_ref(), ancestor, i64::from);
            }
            DataType::Int64 => {
                let arr = downcast_arrow::<Int64Array>(array)?;
                update_signed_arrow(state, arr.values(), array.as_ref(), ancestor, |v| v);
            }
            DataType::Date32 => {
                let arr = downcast_arrow::<Date32Array>(array)?;
                update_signed_arrow(state, arr.values(), array.as_ref(), ancestor, i64::from);
            }
            DataType::Date64 => {
                let arr = downcast_arrow::<Date64Array>(array)?;
                update_signed_arrow(state, arr.values(), array.as_ref(), ancestor, |v| v);
            }
            DataType::Timestamp(TimeUnit::Second, _) => {
                let arr = downcast_arrow::<TimestampSecondArray>(array)?;
                update_signed_arrow(state, arr.values(), array.as_ref(), ancestor, |v| v);
            }
            DataType::Timestamp(TimeUnit::Millisecond, _) => {
                let arr = downcast_arrow::<TimestampMillisecondArray>(array)?;
                update_signed_arrow(state, arr.values(), array.as_ref(), ancestor, |v| v);
            }
            DataType::Timestamp(TimeUnit::Microsecond, _) => {
                let arr = downcast_arrow::<TimestampMicrosecondArray>(array)?;
                update_signed_arrow(state, arr.values(), array.as_ref(), ancestor, |v| v);
            }
            DataType::Timestamp(TimeUnit::Nanosecond, _) => {
                let arr = downcast_arrow::<TimestampNanosecondArray>(array)?;
                update_signed_arrow(state, arr.values(), array.as_ref(), ancestor, |v| v);
            }
            DataType::UInt8 => {
                let arr = downcast_arrow::<UInt8Array>(array)?;
                update_unsigned_arrow(state, arr.values(), array.as_ref(), ancestor, u64::from);
            }
            DataType::UInt16 => {
                let arr = downcast_arrow::<UInt16Array>(array)?;
                update_unsigned_arrow(state, arr.values(), array.as_ref(), ancestor, u64::from);
            }
            DataType::UInt32 => {
                let arr = downcast_arrow::<UInt32Array>(array)?;
                update_unsigned_arrow(state, arr.values(), array.as_ref(), ancestor, u64::from);
            }
            DataType::UInt64 => {
                let arr = downcast_arrow::<UInt64Array>(array)?;
                update_unsigned_arrow(state, arr.values(), array.as_ref(), ancestor, |v| v);
            }
            DataType::Float32 => {
                let arr = downcast_arrow::<Float32Array>(array)?;
                update_float_arrow(state, arr.values(), array.as_ref(), ancestor, f64::from);
            }
            DataType::Float64 => {
                let arr = downcast_arrow::<Float64Array>(array)?;
                update_float_arrow(state, arr.values(), array.as_ref(), ancestor, |v| v);
            }
            DataType::Utf8 => {
                let arr = downcast_arrow::<StringArray>(array)?;
                update_bytes_arrow(state, len, array.as_ref(), ancestor, |i| {
                    arr.value(i).as_bytes()
                });
            }
            DataType::Utf8View => {
                let arr = downcast_arrow::<StringViewArray>(array)?;
                update_bytes_arrow(state, len, array.as_ref(), ancestor, |i| {
                    arr.value(i).as_bytes()
                });
            }
            DataType::LargeUtf8 => {
                let arr = downcast_arrow::<LargeStringArray>(array)?;
                update_bytes_arrow(state, len, array.as_ref(), ancestor, |i| {
                    arr.value(i).as_bytes()
                });
            }
            DataType::Binary => {
                let arr = downcast_arrow::<BinaryArray>(array)?;
                update_bytes_arrow(state, len, array.as_ref(), ancestor, |i| arr.value(i));
            }
            DataType::BinaryView => {
                let arr = downcast_arrow::<BinaryViewArray>(array)?;
                update_bytes_arrow(state, len, array.as_ref(), ancestor, |i| arr.value(i));
            }
            DataType::LargeBinary => {
                let arr = downcast_arrow::<LargeBinaryArray>(array)?;
                update_bytes_arrow(state, len, array.as_ref(), ancestor, |i| arr.value(i));
            }
            other => {
                return Err(DataFusionError::Execution(format!(
                    "unsupported Arrow array type in fused scalar fallback: {other:?}"
                )));
            }
        }
    }
    Ok(())
}

/// Counts valid rows in `array` after conjoining optional `ancestor` validity.
fn count_valid_rows(array: &dyn Array, ancestor: Option<&Mask>) -> usize {
    match ancestor {
        None | Some(Mask::AllTrue(_)) => array.len().saturating_sub(array.null_count()),
        Some(Mask::AllFalse(_)) => 0,
        Some(Mask::Values(vals)) => {
            if array.null_count() == 0 {
                vals.true_count()
            } else {
                let mut valid = 0_usize;
                for i in 0..array.len() {
                    if !array.is_null(i) && vals.value(i) {
                        valid += 1;
                    }
                }
                valid
            }
        }
    }
}

/// Downcasts `array` to concrete Arrow type `A` with a descriptive execution error.
fn downcast_arrow<A: 'static>(array: &ArrayRef) -> DataFusionResult<&A> {
    array.as_any().downcast_ref::<A>().ok_or_else(|| {
        DataFusionError::Execution(format!(
            "unexpected Arrow array downcast for data type {:?}",
            array.data_type()
        ))
    })
}

/// Updates one signed numeric accumulator from an Arrow primitive slice.
fn update_signed_arrow<T: Copy>(
    state: &mut ScalarAggState,
    values: &[T],
    array: &dyn Array,
    ancestor: Option<&Mask>,
    to_i64: impl Fn(T) -> i64,
) {
    let all_valid = array.null_count() == 0 && matches!(ancestor, None | Some(Mask::AllTrue(_)));
    if all_valid {
        for &v in values {
            apply_signed_value(state, to_i64(v));
        }
    } else {
        for (i, &v) in values.iter().enumerate() {
            if row_is_valid(array, ancestor, i) {
                apply_signed_value(state, to_i64(v));
            }
        }
    }
}

/// Applies one valid signed `i64` value to `state`.
#[inline]
fn apply_signed_value(state: &mut ScalarAggState, x: i64) {
    match state {
        ScalarAggState::SumI64 { sum, has_value } => {
            *sum = sum.wrapping_add(x);
            *has_value = true;
        }
        ScalarAggState::SumF64 { sum, has_value } => {
            *sum += x as f64;
            *has_value = true;
        }
        ScalarAggState::Avg { sum, count } => {
            *sum += x as f64;
            *count = count.saturating_add(1);
        }
        ScalarAggState::MinI64 { value, has_value } => {
            if !*has_value || x < *value {
                *value = x;
                *has_value = true;
            }
        }
        ScalarAggState::MaxI64 { value, has_value } if !*has_value || x > *value => {
            *value = x;
            *has_value = true;
        }
        _ => {}
    }
}

/// Updates one unsigned numeric accumulator from an Arrow primitive slice.
fn update_unsigned_arrow<T: Copy>(
    state: &mut ScalarAggState,
    values: &[T],
    array: &dyn Array,
    ancestor: Option<&Mask>,
    to_u64: impl Fn(T) -> u64,
) {
    let all_valid = array.null_count() == 0 && matches!(ancestor, None | Some(Mask::AllTrue(_)));
    if all_valid {
        for &v in values {
            apply_unsigned_value(state, to_u64(v));
        }
    } else {
        for (i, &v) in values.iter().enumerate() {
            if row_is_valid(array, ancestor, i) {
                apply_unsigned_value(state, to_u64(v));
            }
        }
    }
}

/// Applies one valid unsigned `u64` value to `state`.
#[inline]
fn apply_unsigned_value(state: &mut ScalarAggState, x: u64) {
    match state {
        ScalarAggState::SumU64 { sum, has_value } => {
            *sum = sum.wrapping_add(x);
            *has_value = true;
        }
        ScalarAggState::SumI64 { sum, has_value } => {
            *sum = sum.wrapping_add(x.cast_signed());
            *has_value = true;
        }
        ScalarAggState::SumF64 { sum, has_value } => {
            *sum += x as f64;
            *has_value = true;
        }
        ScalarAggState::Avg { sum, count } => {
            *sum += x as f64;
            *count = count.saturating_add(1);
        }
        ScalarAggState::MinU64 { value, has_value } => {
            if !*has_value || x < *value {
                *value = x;
                *has_value = true;
            }
        }
        ScalarAggState::MaxU64 { value, has_value } if !*has_value || x > *value => {
            *value = x;
            *has_value = true;
        }
        _ => {}
    }
}

/// Updates one floating-point accumulator from an Arrow float slice.
fn update_float_arrow<T: Copy>(
    state: &mut ScalarAggState,
    values: &[T],
    array: &dyn Array,
    ancestor: Option<&Mask>,
    to_f64: impl Fn(T) -> f64,
) {
    let all_valid = array.null_count() == 0 && matches!(ancestor, None | Some(Mask::AllTrue(_)));
    if all_valid {
        for &v in values {
            apply_float_value(state, to_f64(v));
        }
    } else {
        for (i, &v) in values.iter().enumerate() {
            if row_is_valid(array, ancestor, i) {
                apply_float_value(state, to_f64(v));
            }
        }
    }
}

/// Applies one valid `f64` value to `state`.
#[inline]
fn apply_float_value(state: &mut ScalarAggState, x: f64) {
    match state {
        ScalarAggState::SumF64 { sum, has_value } => {
            *sum += x;
            *has_value = true;
        }
        ScalarAggState::Avg { sum, count } => {
            *sum += x;
            *count = count.saturating_add(1);
        }
        ScalarAggState::MinF64 { value, has_value } => {
            if !*has_value || x.total_cmp(value).is_lt() {
                *value = x;
                *has_value = true;
            }
        }
        ScalarAggState::MaxF64 { value, has_value }
            if !*has_value || x.total_cmp(value).is_gt() =>
        {
            *value = x;
            *has_value = true;
        }
        _ => {}
    }
}

/// Updates one `MIN`/`MAX` byte-slice accumulator from an Arrow string/binary array.
fn update_bytes_arrow<'a>(
    state: &mut ScalarAggState,
    len: usize,
    array: &dyn Array,
    ancestor: Option<&Mask>,
    get_bytes: impl Fn(usize) -> &'a [u8],
) {
    for i in 0..len {
        if !row_is_valid(array, ancestor, i) {
            continue;
        }
        let bytes = get_bytes(i);
        match state {
            ScalarAggState::MinBytes(cur) => match cur {
                Some(existing) => {
                    if bytes < existing.as_slice() {
                        existing.clear();
                        existing.extend_from_slice(bytes);
                    }
                }
                None => *cur = Some(bytes.to_vec()),
            },
            ScalarAggState::MaxBytes(cur) => match cur {
                Some(existing) => {
                    if bytes > existing.as_slice() {
                        existing.clear();
                        existing.extend_from_slice(bytes);
                    }
                }
                None => *cur = Some(bytes.to_vec()),
            },
            _ => {}
        }
    }
}
