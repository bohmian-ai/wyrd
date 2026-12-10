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
use tokio_util::sync::CancellationToken;
use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
use vortex::mask::Mask;

/// Row interval between cooperative cancellation checks inside generic Arrow
/// fallback update loops.
const ARROW_FALLBACK_CANCEL_CHUNK: usize = 4_096;

/// Returns [`DataFusionError::Execution`] when `cancel` has been triggered.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] with `"query cancelled"` if `cancel`
/// is `Some` and has been cancelled.
#[inline]
fn check_cancelled(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    Ok(())
}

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

/// Accumulates `values` converted to `f64` across 4 independent lanes using
/// Arrow's exact 4-lane tree reduction (`(acc[0] + acc[2]) + (acc[1] + acc[3])`
/// with remainder elements folded into `acc[0..remainder.len()]`) to break the
/// serial floating-point dependency chain while preserving bit-exact parity
/// with pinned `arrow::compute::sum` / DataFusion `AVG` and `SUM(Float64)`.
///
/// Polls `cancel` every [`ARROW_FALLBACK_CANCEL_CHUNK`] rows when `Some`
/// without altering 4-lane reduction order.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires mid-span.
#[inline]
fn sum_f64_unrolled_checked<T: Copy>(
    values: &[T],
    cancel: Option<&CancellationToken>,
    to_f64: impl Fn(T) -> f64,
) -> DataFusionResult<f64> {
    const CHUNK_MASK: usize = (ARROW_FALLBACK_CANCEL_CHUNK / 4) - 1;
    let mut acc = [0.0_f64; 4];
    let (chunks, remainder) = values.as_chunks::<4>();
    for (chunk_idx, &[a, b, c, d]) in chunks.iter().enumerate() {
        if cancel.is_some() && (chunk_idx & CHUNK_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        acc[0] += to_f64(a);
        acc[1] += to_f64(b);
        acc[2] += to_f64(c);
        acc[3] += to_f64(d);
    }
    for (lane, &v) in acc.iter_mut().zip(remainder.iter()) {
        *lane += to_f64(v);
    }
    Ok((acc[0] + acc[2]) + (acc[1] + acc[3]))
}

/// Infallible wrapper around [`sum_f64_unrolled_checked`] for bounded
/// `<= 1,024`-row prepared tiles (cancellation is checked at tile boundaries).
#[inline]
fn sum_f64_unrolled<T: Copy>(values: &[T], to_f64: impl Fn(T) -> f64) -> f64 {
    sum_f64_unrolled_checked(values, None, to_f64).expect("None cancellation token cannot fail")
}

/// Accumulates valid elements of `values` converted to `f64` across 4
/// independent lanes using Arrow's 4-lane tree reduction
/// (`(acc[0] + acc[2]) + (acc[1] + acc[3])`), skipping null lanes without
/// touching null payloads (preventing null `NaN` poisoning), and returns
/// `(sum, valid_count)`.
///
/// Polls `cancel` every [`ARROW_FALLBACK_CANCEL_CHUNK`] rows when `Some`
/// without altering 4-lane reduction order.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires mid-span.
#[inline]
fn sum_f64_unrolled_masked_checked<T: Copy>(
    values: &[T],
    cancel: Option<&CancellationToken>,
    is_valid: impl Fn(usize) -> bool,
    to_f64: impl Fn(T) -> f64,
) -> DataFusionResult<(f64, u64)> {
    const CHUNK_MASK: usize = (ARROW_FALLBACK_CANCEL_CHUNK / 4) - 1;
    let mut acc = [0.0_f64; 4];
    let mut valid_count = 0_u64;
    let (chunks, remainder) = values.as_chunks::<4>();
    for (chunk_idx, &[a, b, c, d]) in chunks.iter().enumerate() {
        if cancel.is_some() && (chunk_idx & CHUNK_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        let base = chunk_idx * 4;
        if is_valid(base) {
            acc[0] += to_f64(a);
            valid_count += 1;
        }
        if is_valid(base + 1) {
            acc[1] += to_f64(b);
            valid_count += 1;
        }
        if is_valid(base + 2) {
            acc[2] += to_f64(c);
            valid_count += 1;
        }
        if is_valid(base + 3) {
            acc[3] += to_f64(d);
            valid_count += 1;
        }
    }
    let rem_base = chunks.len() * 4;
    for (offset, &v) in remainder.iter().enumerate() {
        if is_valid(rem_base + offset) {
            acc[offset] += to_f64(v);
            valid_count += 1;
        }
    }
    Ok(((acc[0] + acc[2]) + (acc[1] + acc[3]), valid_count))
}

/// Infallible wrapper around [`sum_f64_unrolled_masked_checked`] for bounded
/// `<= 1,024`-row prepared tiles (cancellation is checked at tile boundaries).
#[inline]
fn sum_f64_unrolled_masked<T: Copy>(
    values: &[T],
    is_valid: impl Fn(usize) -> bool,
    to_f64: impl Fn(T) -> f64,
) -> (f64, u64) {
    sum_f64_unrolled_masked_checked(values, None, is_valid, to_f64)
        .expect("None cancellation token cannot fail")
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
                        *sum += sum_f64_unrolled(values, |v| v.into_i64() as f64);
                        *has_value = true;
                    }
                    ScalarAggState::Avg { sum, count } => {
                        *sum += sum_f64_unrolled(values, |v| v.into_i64() as f64);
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
                        let (tile_sum, valid) =
                            sum_f64_unrolled_masked(values, |i| mask[i], |v| v.into_i64() as f64);
                        if valid > 0 {
                            *sum += tile_sum;
                            *has_value = true;
                        }
                    }
                    ScalarAggState::Avg { sum, count } => {
                        let (tile_sum, valid) =
                            sum_f64_unrolled_masked(values, |i| mask[i], |v| v.into_i64() as f64);
                        if valid > 0 {
                            *sum += tile_sum;
                            *count = count.saturating_add(valid);
                        }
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
                        *sum += sum_f64_unrolled(values, |v| v.into_u64() as f64);
                        *has_value = true;
                    }
                    ScalarAggState::Avg { sum, count } => {
                        *sum += sum_f64_unrolled(values, |v| v.into_u64() as f64);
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
                        let (tile_sum, valid) =
                            sum_f64_unrolled_masked(values, |i| mask[i], |v| v.into_u64() as f64);
                        if valid > 0 {
                            *sum += tile_sum;
                            *has_value = true;
                        }
                    }
                    ScalarAggState::Avg { sum, count } => {
                        let (tile_sum, valid) =
                            sum_f64_unrolled_masked(values, |i| mask[i], |v| v.into_u64() as f64);
                        if valid > 0 {
                            *sum += tile_sum;
                            *count = count.saturating_add(valid);
                        }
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

/// Shared Arrow array, optional ancestor validity mask, and optional
/// cancellation token passed through generic Arrow fallback update helpers.
#[derive(Clone, Copy)]
struct ArrowFallbackCtx<'a> {
    /// Decoded Arrow array being aggregated.
    array: &'a dyn Array,
    /// Optional conjoined ancestor validity mask.
    ancestor: Option<&'a Mask>,
    /// Optional cooperative cancellation token polled every
    /// [`ARROW_FALLBACK_CANCEL_CHUNK`] rows.
    cancel: Option<&'a CancellationToken>,
}

impl ArrowFallbackCtx<'_> {
    /// Returns `true` when neither `array` nor `ancestor` has any nulls.
    #[inline]
    fn all_valid(self) -> bool {
        self.array.null_count() == 0 && matches!(self.ancestor, None | Some(Mask::AllTrue(_)))
    }
}

/// Generic fallback update for any decoded Arrow [`ArrayRef`], conjoining an
/// optional `ancestor` validity [`Mask`] so ancestor struct nulls are never
/// dropped.
///
/// Polls `cancel` at [`ARROW_FALLBACK_CANCEL_CHUNK`]-row boundaries inside
/// every fallback loop so sibling failures or query cancellations interrupt
/// large fallback spans promptly. Invokes `admit_growth` with the exact byte
/// capacity delta BEFORE allocating or growing owned byte buffers in
/// `MIN`/`MAX` string or binary accumulators.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires or `array`'s Arrow
/// type does not match the expected aggregate state family, or propagates any
/// [`DataFusionError::ResourcesExhausted`] returned by `admit_growth` without
/// mutating accumulator capacity.
pub(crate) fn update_from_arrow_array(
    states: &mut [ScalarAggState],
    agg_indices: &[usize],
    array: &ArrayRef,
    ancestor: Option<&Mask>,
    cancel: Option<&CancellationToken>,
    mut admit_growth: impl FnMut(usize) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    let len = array.len();
    if len == 0 || matches!(ancestor, Some(Mask::AllFalse(_))) {
        return Ok(());
    }
    check_cancelled(cancel)?;
    let ctx = ArrowFallbackCtx {
        array: array.as_ref(),
        ancestor,
        cancel,
    };

    for &agg_idx in agg_indices {
        check_cancelled(cancel)?;
        let state = &mut states[agg_idx];
        if let ScalarAggState::Count(cnt) = state {
            let valid = count_valid_rows(ctx)?;
            *cnt = cnt.wrapping_add(i64::try_from(valid).unwrap_or(i64::MAX));
            continue;
        }
        match array.data_type() {
            DataType::Int8 => {
                let arr = downcast_arrow::<Int8Array>(array)?;
                update_signed_arrow(state, arr.values(), ctx, i64::from)?;
            }
            DataType::Int16 => {
                let arr = downcast_arrow::<Int16Array>(array)?;
                update_signed_arrow(state, arr.values(), ctx, i64::from)?;
            }
            DataType::Int32 => {
                let arr = downcast_arrow::<Int32Array>(array)?;
                update_signed_arrow(state, arr.values(), ctx, i64::from)?;
            }
            DataType::Int64 => {
                let arr = downcast_arrow::<Int64Array>(array)?;
                update_signed_arrow(state, arr.values(), ctx, |v| v)?;
            }
            DataType::Date32 => {
                let arr = downcast_arrow::<Date32Array>(array)?;
                update_signed_arrow(state, arr.values(), ctx, i64::from)?;
            }
            DataType::Date64 => {
                let arr = downcast_arrow::<Date64Array>(array)?;
                update_signed_arrow(state, arr.values(), ctx, |v| v)?;
            }
            DataType::Timestamp(TimeUnit::Second, _) => {
                let arr = downcast_arrow::<TimestampSecondArray>(array)?;
                update_signed_arrow(state, arr.values(), ctx, |v| v)?;
            }
            DataType::Timestamp(TimeUnit::Millisecond, _) => {
                let arr = downcast_arrow::<TimestampMillisecondArray>(array)?;
                update_signed_arrow(state, arr.values(), ctx, |v| v)?;
            }
            DataType::Timestamp(TimeUnit::Microsecond, _) => {
                let arr = downcast_arrow::<TimestampMicrosecondArray>(array)?;
                update_signed_arrow(state, arr.values(), ctx, |v| v)?;
            }
            DataType::Timestamp(TimeUnit::Nanosecond, _) => {
                let arr = downcast_arrow::<TimestampNanosecondArray>(array)?;
                update_signed_arrow(state, arr.values(), ctx, |v| v)?;
            }
            DataType::UInt8 => {
                let arr = downcast_arrow::<UInt8Array>(array)?;
                update_unsigned_arrow(state, arr.values(), ctx, u64::from)?;
            }
            DataType::UInt16 => {
                let arr = downcast_arrow::<UInt16Array>(array)?;
                update_unsigned_arrow(state, arr.values(), ctx, u64::from)?;
            }
            DataType::UInt32 => {
                let arr = downcast_arrow::<UInt32Array>(array)?;
                update_unsigned_arrow(state, arr.values(), ctx, u64::from)?;
            }
            DataType::UInt64 => {
                let arr = downcast_arrow::<UInt64Array>(array)?;
                update_unsigned_arrow(state, arr.values(), ctx, |v| v)?;
            }
            DataType::Float32 => {
                let arr = downcast_arrow::<Float32Array>(array)?;
                update_float_arrow(state, arr.values(), ctx, f64::from)?;
            }
            DataType::Float64 => {
                let arr = downcast_arrow::<Float64Array>(array)?;
                update_float_arrow(state, arr.values(), ctx, |v| v)?;
            }
            DataType::Utf8 => {
                let arr = downcast_arrow::<StringArray>(array)?;
                update_bytes_arrow(
                    state,
                    len,
                    ctx,
                    |i| arr.value(i).as_bytes(),
                    &mut admit_growth,
                )?;
            }
            DataType::Utf8View => {
                let arr = downcast_arrow::<StringViewArray>(array)?;
                update_bytes_arrow(
                    state,
                    len,
                    ctx,
                    |i| arr.value(i).as_bytes(),
                    &mut admit_growth,
                )?;
            }
            DataType::LargeUtf8 => {
                let arr = downcast_arrow::<LargeStringArray>(array)?;
                update_bytes_arrow(
                    state,
                    len,
                    ctx,
                    |i| arr.value(i).as_bytes(),
                    &mut admit_growth,
                )?;
            }
            DataType::Binary => {
                let arr = downcast_arrow::<BinaryArray>(array)?;
                update_bytes_arrow(state, len, ctx, |i| arr.value(i), &mut admit_growth)?;
            }
            DataType::BinaryView => {
                let arr = downcast_arrow::<BinaryViewArray>(array)?;
                update_bytes_arrow(state, len, ctx, |i| arr.value(i), &mut admit_growth)?;
            }
            DataType::LargeBinary => {
                let arr = downcast_arrow::<LargeBinaryArray>(array)?;
                update_bytes_arrow(state, len, ctx, |i| arr.value(i), &mut admit_growth)?;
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

/// Counts valid rows in `ctx.array` after conjoining optional `ctx.ancestor`
/// validity, polling `ctx.cancel` every [`ARROW_FALLBACK_CANCEL_CHUNK`] rows.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `ctx.cancel` fires mid-scan.
fn count_valid_rows(ctx: ArrowFallbackCtx<'_>) -> DataFusionResult<usize> {
    match ctx.ancestor {
        None | Some(Mask::AllTrue(_)) => Ok(ctx.array.len().saturating_sub(ctx.array.null_count())),
        Some(Mask::AllFalse(_)) => Ok(0),
        Some(Mask::Values(vals)) => {
            if ctx.array.null_count() == 0 {
                Ok(vals.true_count())
            } else {
                let mut valid = 0_usize;
                for start in (0..ctx.array.len()).step_by(ARROW_FALLBACK_CANCEL_CHUNK) {
                    check_cancelled(ctx.cancel)?;
                    let end = (start + ARROW_FALLBACK_CANCEL_CHUNK).min(ctx.array.len());
                    for i in start..end {
                        if !ctx.array.is_null(i) && vals.value(i) {
                            valid += 1;
                        }
                    }
                }
                Ok(valid)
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
///
/// Dispatches on `state` once per batch/column rather than per element and
/// polls `ctx.cancel` every [`ARROW_FALLBACK_CANCEL_CHUNK`] rows.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `ctx.cancel` fires mid-span.
fn update_signed_arrow<T: Copy>(
    state: &mut ScalarAggState,
    values: &[T],
    ctx: ArrowFallbackCtx<'_>,
    to_i64: impl Fn(T) -> i64,
) -> DataFusionResult<()> {
    if values.is_empty() {
        return Ok(());
    }
    let all_valid = ctx.all_valid();
    match state {
        ScalarAggState::SumI64 { sum, has_value } => {
            if all_valid {
                let mut acc = *sum;
                for chunk in values.chunks(ARROW_FALLBACK_CANCEL_CHUNK) {
                    check_cancelled(ctx.cancel)?;
                    for &v in chunk {
                        acc = acc.wrapping_add(to_i64(v));
                    }
                }
                *sum = acc;
                *has_value = true;
            } else {
                let mut acc = *sum;
                let mut any = *has_value;
                for (chunk_idx, chunk) in values.chunks(ARROW_FALLBACK_CANCEL_CHUNK).enumerate() {
                    check_cancelled(ctx.cancel)?;
                    let base = chunk_idx * ARROW_FALLBACK_CANCEL_CHUNK;
                    for (offset, &v) in chunk.iter().enumerate() {
                        if row_is_valid(ctx.array, ctx.ancestor, base + offset) {
                            acc = acc.wrapping_add(to_i64(v));
                            any = true;
                        }
                    }
                }
                *sum = acc;
                *has_value = any;
            }
        }
        ScalarAggState::SumF64 { sum, has_value } => {
            update_f64_sum_arrow(
                sum,
                F64AccumTarget::Sum { has_value },
                values,
                all_valid,
                ctx,
                |v| to_i64(v) as f64,
            )?;
        }
        ScalarAggState::Avg { sum, count } => {
            update_f64_sum_arrow(
                sum,
                F64AccumTarget::Avg { count },
                values,
                all_valid,
                ctx,
                |v| to_i64(v) as f64,
            )?;
        }
        ScalarAggState::MinI64 { value, has_value } => {
            update_extremum_arrow(value, has_value, values, all_valid, ctx, to_i64, |a, b| {
                a < b
            })?;
        }
        ScalarAggState::MaxI64 { value, has_value } => {
            update_extremum_arrow(value, has_value, values, all_valid, ctx, to_i64, |a, b| {
                a > b
            })?;
        }
        _ => {}
    }
    Ok(())
}

/// Updates one unsigned numeric accumulator from an Arrow primitive slice.
///
/// Dispatches on `state` once per batch/column rather than per element and
/// polls `ctx.cancel` every [`ARROW_FALLBACK_CANCEL_CHUNK`] rows.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `ctx.cancel` fires mid-span.
fn update_unsigned_arrow<T: Copy>(
    state: &mut ScalarAggState,
    values: &[T],
    ctx: ArrowFallbackCtx<'_>,
    to_u64: impl Fn(T) -> u64,
) -> DataFusionResult<()> {
    if values.is_empty() {
        return Ok(());
    }
    let all_valid = ctx.all_valid();
    match state {
        ScalarAggState::SumU64 { sum, has_value } => {
            if all_valid {
                let mut acc = *sum;
                for chunk in values.chunks(ARROW_FALLBACK_CANCEL_CHUNK) {
                    check_cancelled(ctx.cancel)?;
                    for &v in chunk {
                        acc = acc.wrapping_add(to_u64(v));
                    }
                }
                *sum = acc;
                *has_value = true;
            } else {
                let mut acc = *sum;
                let mut any = *has_value;
                for (chunk_idx, chunk) in values.chunks(ARROW_FALLBACK_CANCEL_CHUNK).enumerate() {
                    check_cancelled(ctx.cancel)?;
                    let base = chunk_idx * ARROW_FALLBACK_CANCEL_CHUNK;
                    for (offset, &v) in chunk.iter().enumerate() {
                        if row_is_valid(ctx.array, ctx.ancestor, base + offset) {
                            acc = acc.wrapping_add(to_u64(v));
                            any = true;
                        }
                    }
                }
                *sum = acc;
                *has_value = any;
            }
        }
        ScalarAggState::SumI64 { sum, has_value } => {
            if all_valid {
                let mut acc = *sum;
                for chunk in values.chunks(ARROW_FALLBACK_CANCEL_CHUNK) {
                    check_cancelled(ctx.cancel)?;
                    for &v in chunk {
                        acc = acc.wrapping_add(to_u64(v).cast_signed());
                    }
                }
                *sum = acc;
                *has_value = true;
            } else {
                let mut acc = *sum;
                let mut any = *has_value;
                for (chunk_idx, chunk) in values.chunks(ARROW_FALLBACK_CANCEL_CHUNK).enumerate() {
                    check_cancelled(ctx.cancel)?;
                    let base = chunk_idx * ARROW_FALLBACK_CANCEL_CHUNK;
                    for (offset, &v) in chunk.iter().enumerate() {
                        if row_is_valid(ctx.array, ctx.ancestor, base + offset) {
                            acc = acc.wrapping_add(to_u64(v).cast_signed());
                            any = true;
                        }
                    }
                }
                *sum = acc;
                *has_value = any;
            }
        }
        ScalarAggState::SumF64 { sum, has_value } => {
            update_f64_sum_arrow(
                sum,
                F64AccumTarget::Sum { has_value },
                values,
                all_valid,
                ctx,
                |v| to_u64(v) as f64,
            )?;
        }
        ScalarAggState::Avg { sum, count } => {
            update_f64_sum_arrow(
                sum,
                F64AccumTarget::Avg { count },
                values,
                all_valid,
                ctx,
                |v| to_u64(v) as f64,
            )?;
        }
        ScalarAggState::MinU64 { value, has_value } => {
            update_extremum_arrow(value, has_value, values, all_valid, ctx, to_u64, |a, b| {
                a < b
            })?;
        }
        ScalarAggState::MaxU64 { value, has_value } => {
            update_extremum_arrow(value, has_value, values, all_valid, ctx, to_u64, |a, b| {
                a > b
            })?;
        }
        _ => {}
    }
    Ok(())
}

/// Updates one floating-point accumulator from an Arrow float slice.
///
/// Dispatches on `state` once per batch/column rather than per element and
/// polls `ctx.cancel` every [`ARROW_FALLBACK_CANCEL_CHUNK`] rows.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `ctx.cancel` fires mid-span.
fn update_float_arrow<T: Copy>(
    state: &mut ScalarAggState,
    values: &[T],
    ctx: ArrowFallbackCtx<'_>,
    to_f64: impl Fn(T) -> f64,
) -> DataFusionResult<()> {
    if values.is_empty() {
        return Ok(());
    }
    let all_valid = ctx.all_valid();
    match state {
        ScalarAggState::SumF64 { sum, has_value } => {
            update_f64_sum_arrow(
                sum,
                F64AccumTarget::Sum { has_value },
                values,
                all_valid,
                ctx,
                to_f64,
            )?;
        }
        ScalarAggState::Avg { sum, count } => {
            update_f64_sum_arrow(
                sum,
                F64AccumTarget::Avg { count },
                values,
                all_valid,
                ctx,
                to_f64,
            )?;
        }
        ScalarAggState::MinF64 { value, has_value } => {
            update_extremum_arrow(value, has_value, values, all_valid, ctx, to_f64, |a, b| {
                a.total_cmp(&b).is_lt()
            })?;
        }
        ScalarAggState::MaxF64 { value, has_value } => {
            update_extremum_arrow(value, has_value, values, all_valid, ctx, to_f64, |a, b| {
                a.total_cmp(&b).is_gt()
            })?;
        }
        _ => {}
    }
    Ok(())
}

/// Replaces `cur` with `bytes`, pre-admitting any required capacity growth via
/// `admit_growth` BEFORE allocating or mutating `cur`.
///
/// # Errors
///
/// Propagates any error from `admit_growth` while leaving `cur` and its
/// allocated capacity unchanged.
#[inline]
fn replace_owned_bytes(
    cur: &mut Option<Vec<u8>>,
    bytes: &[u8],
    admit_growth: &mut impl FnMut(usize) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    if let Some(existing) = cur {
        let extra = bytes.len().saturating_sub(existing.capacity());
        if extra > 0 {
            admit_growth(extra)?;
            existing.clear();
            existing.reserve_exact(bytes.len());
        } else {
            existing.clear();
        }
        existing.extend_from_slice(bytes);
    } else {
        if !bytes.is_empty() {
            admit_growth(bytes.len())?;
        }
        let mut buf = Vec::with_capacity(bytes.len());
        buf.extend_from_slice(bytes);
        *cur = Some(buf);
    }
    Ok(())
}

/// Target state updated alongside an `f64` sum reduction so `SumF64` and `Avg`
/// cannot supply invalid `has_value` / `count` combinations.
enum F64AccumTarget<'a> {
    /// `SUM(f64)` tracks whether at least one non-null value was seen.
    Sum { has_value: &'a mut bool },
    /// `AVG` tracks the exact count of non-null values accumulated.
    Avg { count: &'a mut u64 },
}

/// Accumulates `SumF64` or `Avg` from an Arrow primitive slice using Arrow's
/// 4-lane tree reduction for both all-valid and nullable slices while polling
/// `ctx.cancel` every [`ARROW_FALLBACK_CANCEL_CHUNK`] rows.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `ctx.cancel` fires mid-span.
#[inline]
fn update_f64_sum_arrow<T: Copy>(
    sum: &mut f64,
    target: F64AccumTarget<'_>,
    values: &[T],
    all_valid: bool,
    ctx: ArrowFallbackCtx<'_>,
    to_f64: impl Fn(T) -> f64,
) -> DataFusionResult<()> {
    if all_valid {
        *sum += sum_f64_unrolled_checked(values, ctx.cancel, to_f64)?;
        match target {
            F64AccumTarget::Sum { has_value } => *has_value = true,
            F64AccumTarget::Avg { count } => *count = count.saturating_add(values.len() as u64),
        }
    } else {
        let (tile_sum, valid) = sum_f64_unrolled_masked_checked(
            values,
            ctx.cancel,
            |i| row_is_valid(ctx.array, ctx.ancestor, i),
            to_f64,
        )?;
        if valid > 0 {
            *sum += tile_sum;
            match target {
                F64AccumTarget::Sum { has_value } => *has_value = true,
                F64AccumTarget::Avg { count } => *count = count.saturating_add(valid),
            }
        }
    }
    Ok(())
}

/// Accumulates a `MIN` or `MAX` scalar extremum from an Arrow primitive slice,
/// parameterized by `is_better(candidate, current)`, while polling `ctx.cancel`
/// every [`ARROW_FALLBACK_CANCEL_CHUNK`] rows.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `ctx.cancel` fires mid-span.
#[inline]
fn update_extremum_arrow<T: Copy, V: Copy>(
    value: &mut V,
    has_value: &mut bool,
    values: &[T],
    all_valid: bool,
    ctx: ArrowFallbackCtx<'_>,
    convert: impl Fn(T) -> V,
    is_better: impl Fn(V, V) -> bool,
) -> DataFusionResult<()> {
    if all_valid {
        let mut cur = if *has_value {
            *value
        } else {
            convert(values[0])
        };
        for chunk in values.chunks(ARROW_FALLBACK_CANCEL_CHUNK) {
            check_cancelled(ctx.cancel)?;
            for &v in chunk {
                let x = convert(v);
                if is_better(x, cur) {
                    cur = x;
                }
            }
        }
        *value = cur;
        *has_value = true;
    } else {
        let mut cur = *value;
        let mut any = *has_value;
        for (chunk_idx, chunk) in values.chunks(ARROW_FALLBACK_CANCEL_CHUNK).enumerate() {
            check_cancelled(ctx.cancel)?;
            let base = chunk_idx * ARROW_FALLBACK_CANCEL_CHUNK;
            for (offset, &v) in chunk.iter().enumerate() {
                if row_is_valid(ctx.array, ctx.ancestor, base + offset) {
                    let x = convert(v);
                    if !any || is_better(x, cur) {
                        cur = x;
                        any = true;
                    }
                }
            }
        }
        *value = cur;
        *has_value = any;
    }
    Ok(())
}

/// Updates one `MIN`/`MAX` byte-slice accumulator from an Arrow string/binary array.
///
/// Dispatches on `state` once per batch/column rather than per element, polls
/// `ctx.cancel` every [`ARROW_FALLBACK_CANCEL_CHUNK`] rows, and pre-admits any
/// owned byte-buffer growth via `admit_growth` before reallocating.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `ctx.cancel` fires mid-span, or
/// propagates any [`DataFusionError::ResourcesExhausted`] returned by
/// `admit_growth` without modifying accumulator capacity.
fn update_bytes_arrow<'a>(
    state: &mut ScalarAggState,
    len: usize,
    ctx: ArrowFallbackCtx<'_>,
    get_bytes: impl Fn(usize) -> &'a [u8],
    admit_growth: &mut impl FnMut(usize) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    if len == 0 {
        return Ok(());
    }
    let all_valid = ctx.all_valid();
    let (cur, is_max) = match state {
        ScalarAggState::MinBytes(cur) => (cur, false),
        ScalarAggState::MaxBytes(cur) => (cur, true),
        _ => return Ok(()),
    };
    let is_better = |cand: &[u8], existing: &[u8]| {
        if is_max {
            cand > existing
        } else {
            cand < existing
        }
    };
    let mut best: Option<&[u8]> = None;
    for start in (0..len).step_by(ARROW_FALLBACK_CANCEL_CHUNK) {
        check_cancelled(ctx.cancel)?;
        let end = (start + ARROW_FALLBACK_CANCEL_CHUNK).min(len);
        for i in start..end {
            if !all_valid && !row_is_valid(ctx.array, ctx.ancestor, i) {
                continue;
            }
            let bytes = get_bytes(i);
            if best.is_none_or(|b| is_better(bytes, b)) {
                best = Some(bytes);
            }
        }
    }
    if let Some(winner) = best
        && cur
            .as_deref()
            .is_none_or(|existing| is_better(winner, existing))
    {
        replace_owned_bytes(cur, winner, admit_growth)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::*;
    use crate::oracle::fused::memory::FusedReservation;

    /// Verifies that 4-lane prepared `AVG` / `SumF64` matches pinned Arrow's
    /// `arrow::compute::sum` bit-for-bit across cancellation-sensitive
    /// magnitudes (`[2^54, 1, -2^54, 1]`), remainder tails, successive tiles,
    /// nulls, `NaN`, and infinities.
    ///
    /// # Panics
    ///
    /// Panics if any reduced sum or count disagrees with Arrow's reference
    /// reduction.
    #[test]
    fn prepared_avg_four_lane_unroll_matches_arrow_reference_reduction() {
        // 1. Cancellation-sensitive magnitude test: [2^54, 1, -2^54, 1] -> Arrow produces 2.0.
        let big = 1_i64 << 54;
        let cancel_i64 = [big, 1, -big, 1];
        let arrow_cancel = arrow::compute::sum(&Float64Array::from(
            cancel_i64.iter().map(|&v| v as f64).collect::<Vec<_>>(),
        ))
        .expect("arrow sum");
        assert_eq!(arrow_cancel.to_bits(), 2.0_f64.to_bits());

        let mut cancel_states = [
            ScalarAggState::Avg { sum: 0.0, count: 0 },
            ScalarAggState::SumF64 {
                sum: 0.0,
                has_value: false,
            },
        ];
        update_tile_signed(
            &mut cancel_states,
            &[0, 1],
            PrimitiveTile {
                values: &cancel_i64,
                validity: TileValidity::AllValid,
            },
        );
        assert!(matches!(
            cancel_states[0],
            ScalarAggState::Avg { sum, count: 4 } if sum.to_bits() == arrow_cancel.to_bits()
        ));
        assert!(matches!(
            cancel_states[1],
            ScalarAggState::SumF64 { sum, has_value: true } if sum.to_bits() == arrow_cancel.to_bits()
        ));

        // 2. Remainder tails and full tile lengths (0..=1024), signed and unsigned.
        for len in [0_usize, 1, 2, 3, 4, 5, 7, 8, 15, 1023, 1024] {
            let signed_vals: Vec<i64> = (0..len)
                .map(|i| match i % 4 {
                    0 => big,
                    1 => i64::try_from(i).expect("index fits i64"),
                    2 => -big,
                    _ => -i64::try_from(i).expect("index fits i64") + 3,
                })
                .collect();
            let arrow_signed = arrow::compute::sum(&Float64Array::from(
                signed_vals.iter().map(|&v| v as f64).collect::<Vec<_>>(),
            ));
            let mut s_states = [
                ScalarAggState::Avg { sum: 0.0, count: 0 },
                ScalarAggState::SumF64 {
                    sum: 0.0,
                    has_value: false,
                },
            ];
            update_tile_signed(
                &mut s_states,
                &[0, 1],
                PrimitiveTile {
                    values: &signed_vals,
                    validity: TileValidity::AllValid,
                },
            );
            let expected_s = arrow_signed.unwrap_or(0.0);
            assert!(
                matches!(s_states[0], ScalarAggState::Avg { sum, count } if count == len as u64 && sum.to_bits() == expected_s.to_bits()),
                "signed AVG mismatch for len={len}: {:?} vs {expected_s}",
                s_states[0]
            );
            assert!(
                matches!(s_states[1], ScalarAggState::SumF64 { sum, has_value } if has_value == (len > 0) && sum.to_bits() == expected_s.to_bits()),
                "signed SumF64 mismatch for len={len}: {:?} vs {expected_s}",
                s_states[1]
            );

            let unsigned_vals: Vec<u64> = (0..len).map(|i| (i as u64) * 13 + 5).collect();
            let arrow_unsigned = arrow::compute::sum(&Float64Array::from(
                unsigned_vals.iter().map(|&v| v as f64).collect::<Vec<_>>(),
            ));
            let mut u_states = [
                ScalarAggState::Avg { sum: 0.0, count: 0 },
                ScalarAggState::SumF64 {
                    sum: 0.0,
                    has_value: false,
                },
            ];
            update_tile_unsigned(
                &mut u_states,
                &[0, 1],
                PrimitiveTile {
                    values: &unsigned_vals,
                    validity: TileValidity::AllValid,
                },
            );
            let expected_u = arrow_unsigned.unwrap_or(0.0);
            assert!(
                matches!(u_states[0], ScalarAggState::Avg { sum, count } if count == len as u64 && sum.to_bits() == expected_u.to_bits()),
                "unsigned AVG mismatch for len={len}: {:?} vs {expected_u}",
                u_states[0]
            );
            assert!(
                matches!(u_states[1], ScalarAggState::SumF64 { sum, has_value } if has_value == (len > 0) && sum.to_bits() == expected_u.to_bits()),
                "unsigned SumF64 mismatch for len={len}: {:?} vs {expected_u}",
                u_states[1]
            );
        }

        // 3. Successive tiles + Arrow fallback NaN / +/-inf / nulls parity.
        let mut multi_tile = [ScalarAggState::Avg { sum: 0.0, count: 0 }];
        update_tile_signed(
            &mut multi_tile,
            &[0],
            PrimitiveTile {
                values: &cancel_i64,
                validity: TileValidity::AllValid,
            },
        );
        update_tile_signed(
            &mut multi_tile,
            &[0],
            PrimitiveTile {
                values: &[10_i64, 20, 30],
                validity: TileValidity::Mask(&[true, false, true]),
            },
        );
        assert!(matches!(
            multi_tile[0],
            ScalarAggState::Avg { sum, count: 6 } if sum.to_bits() == 42.0_f64.to_bits()
        ));

        for special in [
            vec![1.0, f64::NAN, 2.0, 3.0, 4.0],
            vec![1.0, f64::INFINITY, -1.0, 2.0],
            vec![f64::INFINITY, 1.0, f64::NEG_INFINITY, 2.0],
        ] {
            let farr = Float64Array::from(special);
            let expected = arrow::compute::sum(&farr).expect("arrow special sum");
            let arr_ref: ArrayRef = Arc::new(farr);
            let mut st = [ScalarAggState::Avg { sum: 0.0, count: 0 }];
            update_from_arrow_array(&mut st, &[0], &arr_ref, None, None, |_| Ok(()))
                .expect("float special update");
            let ScalarAggState::Avg { sum, count } = st[0] else {
                panic!("expected Avg state");
            };
            assert_eq!(count, arr_ref.len() as u64);
            if expected.is_nan() {
                assert!(sum.is_nan(), "expected NaN, got {sum}");
            } else {
                assert_eq!(sum.to_bits(), expected.to_bits());
            }
        }

        // 4. Nullable cancellation-sensitive parity against arrow::compute::sum
        //    on [Some(2^54), Some(1), Some(-2^54), Some(1), None] (Arrow produces 2.0 / AVG 0.5),
        //    both prepared masked tile and Arrow fallback (Float64 & Int64), plus null NaN safety.
        let nullable_f64 = Float64Array::from(vec![
            Some(big as f64),
            Some(1.0),
            Some(-big as f64),
            Some(1.0),
            None,
        ]);
        let arrow_nullable = arrow::compute::sum(&nullable_f64).expect("arrow nullable sum");
        assert_eq!(arrow_nullable.to_bits(), 2.0_f64.to_bits());

        let mut masked_tile_states = [
            ScalarAggState::Avg { sum: 0.0, count: 0 },
            ScalarAggState::SumF64 {
                sum: 0.0,
                has_value: false,
            },
        ];
        update_tile_signed(
            &mut masked_tile_states,
            &[0, 1],
            PrimitiveTile {
                values: &[big, 1, -big, 1, 999],
                validity: TileValidity::Mask(&[true, true, true, true, false]),
            },
        );
        assert!(matches!(
            masked_tile_states[0],
            ScalarAggState::Avg { sum, count: 4 } if sum.to_bits() == arrow_nullable.to_bits()
        ));
        assert!(matches!(
            masked_tile_states[1],
            ScalarAggState::SumF64 { sum, has_value: true } if sum.to_bits() == arrow_nullable.to_bits()
        ));

        let nullable_f64_ref: ArrayRef = Arc::new(nullable_f64);
        let mut fallback_null_states = [
            ScalarAggState::Avg { sum: 0.0, count: 0 },
            ScalarAggState::SumF64 {
                sum: 0.0,
                has_value: false,
            },
        ];
        update_from_arrow_array(
            &mut fallback_null_states,
            &[0, 1],
            &nullable_f64_ref,
            None,
            None,
            |_| Ok(()),
        )
        .expect("nullable float fallback");
        assert!(matches!(
            fallback_null_states[0],
            ScalarAggState::Avg { sum, count: 4 } if sum.to_bits() == arrow_nullable.to_bits()
        ));
        assert!(matches!(
            fallback_null_states[1],
            ScalarAggState::SumF64 { sum, has_value: true } if sum.to_bits() == arrow_nullable.to_bits()
        ));

        // Nullable float with NaN masked out by ancestor validity must NOT poison the sum.
        let nan_in_null: ArrayRef = Arc::new(Float64Array::from(vec![1.0, f64::NAN, 3.0, 5.0]));
        let mask_out_nan = Mask::from_iter([true, false, true, true]);
        let mut safe_states = [
            ScalarAggState::Avg { sum: 0.0, count: 0 },
            ScalarAggState::SumF64 {
                sum: 0.0,
                has_value: false,
            },
        ];
        update_from_arrow_array(
            &mut safe_states,
            &[0, 1],
            &nan_in_null,
            Some(&mask_out_nan),
            None,
            |_| Ok(()),
        )
        .expect("masked NaN fallback");
        assert!(matches!(
            safe_states[0],
            ScalarAggState::Avg { sum, count: 3 } if sum.to_bits() == 9.0_f64.to_bits()
        ));
        assert!(matches!(
            safe_states[1],
            ScalarAggState::SumF64 { sum, has_value: true } if sum.to_bits() == 9.0_f64.to_bits()
        ));
    }

    /// Verifies that hoisted Arrow fallback updates preserve exact values and
    /// conjoined ancestor validity across signed, unsigned, float, and byte
    /// columns.
    ///
    /// # Panics
    ///
    /// Panics if any aggregate state disagrees with expected values.
    #[test]
    fn hoisted_arrow_fallback_preserves_signed_unsigned_float_and_bytes_with_nulls() {
        // Signed with array nulls + ancestor mask.
        let arr: ArrayRef = Arc::new(Int64Array::from(vec![
            Some(10),
            None,
            Some(-4),
            Some(20),
            Some(6),
        ]));
        let ancestor = Mask::from_iter([true, true, true, false, true]);
        let mut states = [
            ScalarAggState::SumI64 {
                sum: 0,
                has_value: false,
            },
            ScalarAggState::Avg { sum: 0.0, count: 0 },
            ScalarAggState::MinI64 {
                value: i64::MAX,
                has_value: false,
            },
            ScalarAggState::MaxI64 {
                value: i64::MIN,
                has_value: false,
            },
        ];
        update_from_arrow_array(
            &mut states,
            &[0, 1, 2, 3],
            &arr,
            Some(&ancestor),
            None,
            |_| Ok(()),
        )
        .expect("signed arrow update");
        assert!(matches!(
            states[0],
            ScalarAggState::SumI64 {
                sum: 12,
                has_value: true
            }
        ));
        assert!(matches!(
            states[1],
            ScalarAggState::Avg { sum, count: 3 } if (sum - 12.0).abs() < 1e-12
        ));
        assert!(matches!(
            states[2],
            ScalarAggState::MinI64 {
                value: -4,
                has_value: true
            }
        ));
        assert!(matches!(
            states[3],
            ScalarAggState::MaxI64 {
                value: 10,
                has_value: true
            }
        ));

        // Unsigned all-valid.
        let uarr: ArrayRef = Arc::new(UInt32Array::from(vec![3_u32, 7, 2, 9, 4]));
        let mut ustates = [
            ScalarAggState::SumU64 {
                sum: 0,
                has_value: false,
            },
            ScalarAggState::Avg { sum: 0.0, count: 0 },
            ScalarAggState::MinU64 {
                value: u64::MAX,
                has_value: false,
            },
            ScalarAggState::MaxU64 {
                value: 0,
                has_value: false,
            },
        ];
        update_from_arrow_array(&mut ustates, &[0, 1, 2, 3], &uarr, None, None, |_| Ok(()))
            .expect("unsigned arrow update");
        assert!(matches!(
            ustates[0],
            ScalarAggState::SumU64 {
                sum: 25,
                has_value: true
            }
        ));
        assert!(matches!(
            ustates[1],
            ScalarAggState::Avg { sum, count: 5 } if (sum - 25.0).abs() < 1e-12
        ));
        assert!(matches!(
            ustates[2],
            ScalarAggState::MinU64 {
                value: 2,
                has_value: true
            }
        ));
        assert!(matches!(
            ustates[3],
            ScalarAggState::MaxU64 {
                value: 9,
                has_value: true
            }
        ));

        // Float all-valid.
        let farr: ArrayRef = Arc::new(Float64Array::from(vec![1.5, -2.5, 4.0, 3.0, 0.5]));
        let mut fstates = [
            ScalarAggState::Avg { sum: 0.0, count: 0 },
            ScalarAggState::MinF64 {
                value: f64::INFINITY,
                has_value: false,
            },
            ScalarAggState::MaxF64 {
                value: f64::NEG_INFINITY,
                has_value: false,
            },
        ];
        update_from_arrow_array(&mut fstates, &[0, 1, 2], &farr, None, None, |_| Ok(()))
            .expect("float arrow update");
        assert!(matches!(
            fstates[0],
            ScalarAggState::Avg { sum, count: 5 } if (sum - 6.5).abs() < 1e-12
        ));
        assert!(matches!(
            fstates[1],
            ScalarAggState::MinF64 { value, has_value: true } if (value - (-2.5)).abs() < 1e-12
        ));
        assert!(matches!(
            fstates[2],
            ScalarAggState::MaxF64 { value, has_value: true } if (value - 4.0).abs() < 1e-12
        ));

        // Bytes with nulls.
        let sarr: ArrayRef = Arc::new(StringArray::from(vec![
            Some("delta"),
            None,
            Some("alpha"),
            Some("omega"),
        ]));
        let mut bstates = [
            ScalarAggState::MinBytes(None),
            ScalarAggState::MaxBytes(None),
        ];
        update_from_arrow_array(&mut bstates, &[0, 1], &sarr, None, None, |_| Ok(()))
            .expect("bytes arrow update");
        assert!(matches!(&bstates[0], ScalarAggState::MinBytes(Some(b)) if b == b"alpha"));
        assert!(matches!(&bstates[1], ScalarAggState::MaxBytes(Some(b)) if b == b"omega"));
    }

    /// Verifies REQ-004 pre-admission for byte accumulators: a tight memory
    /// pool refuses growth BEFORE reallocating `MinBytes`/`MaxBytes` and leaves
    /// existing accumulator capacity completely unchanged.
    ///
    /// # Panics
    ///
    /// Panics if OOM refusal does not occur or if accumulator capacity changes.
    #[test]
    fn byte_accumulator_pre_admission_refusal_leaves_capacity_unchanged() {
        // 1. MinBytes refusal leaves existing capacity unchanged.
        let min_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
        let mut min_res = FusedReservation::new("min_byte_pre_admit_test", &min_pool);
        let initial_min = "m_initial";
        min_res
            .sync_exact(initial_min.len())
            .expect("admit initial min");
        let mut min_states = [ScalarAggState::MinBytes(Some(
            initial_min.as_bytes().to_vec(),
        ))];
        let cap_before_min = min_states[0].heap_bytes();
        let huge_min = format!("a_{}", "x".repeat(4096));
        let min_arr: ArrayRef = Arc::new(StringArray::from(vec![Some(huge_min.as_str())]));
        let mut live_min = min_res.reserved();
        let min_err =
            update_from_arrow_array(&mut min_states, &[0], &min_arr, None, None, |extra| {
                let next = live_min.saturating_add(extra);
                min_res.sync_exact(next)?;
                live_min = next;
                Ok(())
            })
            .expect_err("tight 128 B pool must refuse 4 KiB MinBytes growth");
        assert!(
            matches!(min_err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted for MinBytes, got {min_err:?}"
        );
        assert_eq!(
            min_states[0].heap_bytes(),
            cap_before_min,
            "MinBytes capacity must remain unchanged after OOM refusal"
        );
        drop(min_res);
        assert_eq!(min_pool.reserved(), 0);

        // 2. MaxBytes refusal independently leaves existing capacity unchanged.
        let max_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
        let mut max_res = FusedReservation::new("max_byte_pre_admit_test", &max_pool);
        let initial_max = "b_initial";
        max_res
            .sync_exact(initial_max.len())
            .expect("admit initial max");
        let mut max_states = [ScalarAggState::MaxBytes(Some(
            initial_max.as_bytes().to_vec(),
        ))];
        let cap_before_max = max_states[0].heap_bytes();
        let huge_max = format!("z_{}", "y".repeat(4096));
        let max_arr: ArrayRef = Arc::new(StringArray::from(vec![Some(huge_max.as_str())]));
        let mut live_max = max_res.reserved();
        let max_err =
            update_from_arrow_array(&mut max_states, &[0], &max_arr, None, None, |extra| {
                let next = live_max.saturating_add(extra);
                max_res.sync_exact(next)?;
                live_max = next;
                Ok(())
            })
            .expect_err("tight 128 B pool must refuse 4 KiB MaxBytes growth");
        assert!(
            matches!(max_err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted for MaxBytes, got {max_err:?}"
        );
        assert_eq!(
            max_states[0].heap_bytes(),
            cap_before_max,
            "MaxBytes capacity must remain unchanged after OOM refusal"
        );
        drop(max_res);
        assert_eq!(max_pool.reserved(), 0);
    }

    /// Verifies that the cooperative cancellation check inside the 4,096-row
    /// inner loop aborts mid-span independently of entry checks (stopping at
    /// the next 4,096-row boundary rather than scanning the remaining rows),
    /// and that [`update_from_arrow_array`] propagates cancellation cleanly.
    ///
    /// # Panics
    ///
    /// Panics if mid-loop cancellation does not fire or scans past the first
    /// 4,096-row boundary after cancellation.
    #[test]
    fn arrow_fallback_polls_cancellation_token() {
        use std::cell::Cell;

        // 1. Mid-loop cancellation: token is NOT cancelled at entry, cancels
        //    at row 100, and must abort at the 4,096-row chunk check.
        let values = vec![1.0_f64; 16_384];
        let token = CancellationToken::new();
        let visited = Cell::new(0_usize);
        let err = sum_f64_unrolled_checked(&values, Some(&token), |v| {
            let n = visited.get() + 1;
            visited.set(n);
            if n == 100 {
                token.cancel();
            }
            v
        })
        .expect_err("mid-loop cancellation must abort at the 4,096-row chunk check");
        assert!(
            err.to_string().contains("query cancelled"),
            "unexpected error: {err}"
        );
        assert!(
            visited.get() >= 100 && visited.get() <= ARROW_FALLBACK_CANCEL_CHUNK,
            "expected abort at first 4,096-row boundary after row 100, visited {}",
            visited.get()
        );

        // 2. Entry-level cancellation propagation through `update_from_arrow_array`.
        let arr: ArrayRef = Arc::new(Float64Array::from(values));
        let mut states = [ScalarAggState::Avg { sum: 0.0, count: 0 }];
        let err2 = update_from_arrow_array(&mut states, &[0], &arr, None, Some(&token), |_| Ok(()))
            .expect_err("cancelled token must interrupt Arrow fallback");
        assert!(
            err2.to_string().contains("query cancelled"),
            "unexpected error: {err2}"
        );
    }
}
