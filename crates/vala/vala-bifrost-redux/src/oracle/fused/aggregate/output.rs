//! Exact DataFusion-compatible single-row Arrow [`RecordBatch`] emission for
//! scalar `Single`, `Partial`, and `Final` aggregates.

use std::sync::Arc;

use arrow::array::{
    ArrayRef, BinaryBuilder, BinaryViewBuilder, Date32Array, Date64Array, Float32Array,
    Float64Array, Int8Array, Int16Array, Int32Array, Int64Array, LargeBinaryBuilder,
    LargeStringBuilder, RecordBatch, StringBuilder, StringViewBuilder, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
    UInt16Array, UInt32Array, UInt64Array,
};
use arrow::datatypes::{DataType, SchemaRef, TimeUnit};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use num_traits::ToPrimitive as _;

use super::ScalarAggState;
use crate::oracle::fused::spec::{AggregateOutputMode, ScalarAggKind};

/// Emits one 1-row [`RecordBatch`] matching `schema` for `aggs` in `mode`.
///
/// In [`AggregateOutputMode::Partial`], `AVG` emits two columns (`count: UInt64`,
/// `sum: Float64`, both `NULL` when `count == 0` so DataFusion's finalizer
/// returns `NULL` rather than `0.0 / 0.0 = NaN`).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if UTF-8 validation fails for string
/// `MIN`/`MAX`, an unsupported Arrow type is encountered, or `RecordBatch`
/// construction fails.
pub(crate) fn emit_scalar_batch(
    schema: &SchemaRef,
    aggs: &[ScalarAggKind],
    mode: AggregateOutputMode,
    states: &[ScalarAggState],
) -> DataFusionResult<RecordBatch> {
    let mut columns = Vec::with_capacity(schema.fields().len());
    for (kind, state) in aggs.iter().zip(states.iter()) {
        emit_one_agg(kind, mode, state, &mut columns)?;
    }
    RecordBatch::try_new(Arc::clone(schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Appends the 1-element Arrow array(s) for one scalar aggregate state.
fn emit_one_agg(
    kind: &ScalarAggKind,
    mode: AggregateOutputMode,
    state: &ScalarAggState,
    out: &mut Vec<ArrayRef>,
) -> DataFusionResult<()> {
    match (kind, state) {
        (ScalarAggKind::CountStar | ScalarAggKind::Count { .. }, ScalarAggState::Count(cnt)) => {
            out.push(Arc::new(Int64Array::from(vec![*cnt])));
        }
        (ScalarAggKind::Sum { output_type, .. }, ScalarAggState::SumI64 { sum, has_value })
            if *output_type == DataType::Int64 =>
        {
            out.push(Arc::new(Int64Array::from(vec![has_value.then_some(*sum)])));
        }
        (ScalarAggKind::Sum { output_type, .. }, ScalarAggState::SumU64 { sum, has_value })
            if *output_type == DataType::UInt64 =>
        {
            out.push(Arc::new(UInt64Array::from(vec![has_value.then_some(*sum)])));
        }
        (ScalarAggKind::Sum { output_type, .. }, ScalarAggState::SumF64 { sum, has_value })
            if *output_type == DataType::Float64 =>
        {
            out.push(Arc::new(Float64Array::from(vec![
                has_value.then_some(*sum),
            ])));
        }
        (ScalarAggKind::Avg { .. }, ScalarAggState::Avg { sum, count }) => {
            if mode.is_partial() {
                if *count == 0 {
                    out.push(Arc::new(UInt64Array::from(vec![None])));
                    out.push(Arc::new(Float64Array::from(vec![None])));
                } else {
                    out.push(Arc::new(UInt64Array::from(vec![Some(*count)])));
                    out.push(Arc::new(Float64Array::from(vec![Some(*sum)])));
                }
            } else {
                let avg = (*count != 0).then(|| *sum / (*count as f64));
                out.push(Arc::new(Float64Array::from(vec![avg])));
            }
        }
        (
            ScalarAggKind::Min { data_type, .. } | ScalarAggKind::Max { data_type, .. },
            ScalarAggState::MinI64 { value, has_value }
            | ScalarAggState::MaxI64 { value, has_value },
        ) => {
            out.push(emit_signed_minmax(data_type, has_value.then_some(*value))?);
        }
        (
            ScalarAggKind::Min { data_type, .. } | ScalarAggKind::Max { data_type, .. },
            ScalarAggState::MinU64 { value, has_value }
            | ScalarAggState::MaxU64 { value, has_value },
        ) => {
            out.push(emit_unsigned_minmax(
                data_type,
                has_value.then_some(*value),
            )?);
        }
        (
            ScalarAggKind::Min { data_type, .. } | ScalarAggKind::Max { data_type, .. },
            ScalarAggState::MinF64 { value, has_value }
            | ScalarAggState::MaxF64 { value, has_value },
        ) => {
            out.push(emit_float_minmax(data_type, has_value.then_some(*value))?);
        }
        (
            ScalarAggKind::MinBytes { data_type, .. } | ScalarAggKind::MaxBytes { data_type, .. },
            ScalarAggState::MinBytes(val) | ScalarAggState::MaxBytes(val),
        ) => {
            out.push(emit_bytes_minmax(data_type, val.as_deref())?);
        }
        _ => {
            return Err(DataFusionError::Internal(format!(
                "mismatched scalar aggregate kind {kind:?} and state {state:?}"
            )));
        }
    }
    Ok(())
}

/// Emits a 1-element signed integer, date, or timestamp Arrow array.
fn emit_signed_minmax(dt: &DataType, val: Option<i64>) -> DataFusionResult<ArrayRef> {
    match dt {
        DataType::Int8 => Ok(Arc::new(Int8Array::from(vec![
            val.map(|v| i8::try_from(v).unwrap_or(0)),
        ]))),
        DataType::Int16 => Ok(Arc::new(Int16Array::from(vec![
            val.map(|v| i16::try_from(v).unwrap_or(0)),
        ]))),
        DataType::Int32 => Ok(Arc::new(Int32Array::from(vec![
            val.map(|v| i32::try_from(v).unwrap_or(0)),
        ]))),
        DataType::Int64 => Ok(Arc::new(Int64Array::from(vec![val]))),
        DataType::Date32 => Ok(Arc::new(Date32Array::from(vec![
            val.map(|v| i32::try_from(v).unwrap_or(0)),
        ]))),
        DataType::Date64 => Ok(Arc::new(Date64Array::from(vec![val]))),
        DataType::Timestamp(TimeUnit::Second, tz) => Ok(Arc::new(
            TimestampSecondArray::from(vec![val]).with_timezone_opt(tz.clone()),
        )),
        DataType::Timestamp(TimeUnit::Millisecond, tz) => Ok(Arc::new(
            TimestampMillisecondArray::from(vec![val]).with_timezone_opt(tz.clone()),
        )),
        DataType::Timestamp(TimeUnit::Microsecond, tz) => Ok(Arc::new(
            TimestampMicrosecondArray::from(vec![val]).with_timezone_opt(tz.clone()),
        )),
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => Ok(Arc::new(
            TimestampNanosecondArray::from(vec![val]).with_timezone_opt(tz.clone()),
        )),
        other => Err(DataFusionError::Execution(format!(
            "unsupported signed MIN/MAX output type: {other:?}"
        ))),
    }
}

/// Emits a 1-element unsigned integer Arrow array.
fn emit_unsigned_minmax(dt: &DataType, val: Option<u64>) -> DataFusionResult<ArrayRef> {
    match dt {
        DataType::UInt8 => Ok(Arc::new(UInt8Array::from(vec![
            val.map(|v| u8::try_from(v).unwrap_or(0)),
        ]))),
        DataType::UInt16 => Ok(Arc::new(UInt16Array::from(vec![
            val.map(|v| u16::try_from(v).unwrap_or(0)),
        ]))),
        DataType::UInt32 => Ok(Arc::new(UInt32Array::from(vec![
            val.map(|v| u32::try_from(v).unwrap_or(0)),
        ]))),
        DataType::UInt64 => Ok(Arc::new(UInt64Array::from(vec![val]))),
        other => Err(DataFusionError::Execution(format!(
            "unsupported unsigned MIN/MAX output type: {other:?}"
        ))),
    }
}

/// Emits a 1-element floating-point Arrow array, preserving `NaN`, `±Inf`, and
/// `-0.0` when narrowing `f64` back to `Float32`.
fn emit_float_minmax(dt: &DataType, val: Option<f64>) -> DataFusionResult<ArrayRef> {
    match dt {
        DataType::Float32 => Ok(Arc::new(Float32Array::from(vec![
            val.map(narrow_f64_to_f32),
        ]))),
        DataType::Float64 => Ok(Arc::new(Float64Array::from(vec![val]))),
        other => Err(DataFusionError::Execution(format!(
            "unsupported float MIN/MAX output type: {other:?}"
        ))),
    }
}

/// Narrows `f64` back to `f32`, preserving `NaN`, `±Inf`, and signed zero.
#[inline]
fn narrow_f64_to_f32(v: f64) -> f32 {
    if v.is_nan() {
        if v.is_sign_negative() {
            -f32::NAN
        } else {
            f32::NAN
        }
    } else if v.is_infinite() {
        if v.is_sign_negative() {
            f32::NEG_INFINITY
        } else {
            f32::INFINITY
        }
    } else {
        v.to_f32().unwrap_or(if v.is_sign_negative() {
            f32::NEG_INFINITY
        } else {
            f32::INFINITY
        })
    }
}

/// Emits a 1-element UTF-8 or binary Arrow array.
fn emit_bytes_minmax(dt: &DataType, val: Option<&[u8]>) -> DataFusionResult<ArrayRef> {
    fn as_str(bytes: &[u8]) -> DataFusionResult<&str> {
        std::str::from_utf8(bytes)
            .map_err(|e| DataFusionError::Execution(format!("invalid UTF-8 in MIN/MAX: {e}")))
    }
    match dt {
        DataType::Utf8 => {
            let mut b = StringBuilder::with_capacity(1, val.map_or(0, <[u8]>::len));
            match val {
                Some(bytes) => b.append_value(as_str(bytes)?),
                None => b.append_null(),
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Utf8View => {
            let mut b = StringViewBuilder::with_capacity(1);
            match val {
                Some(bytes) => b.append_value(as_str(bytes)?),
                None => b.append_null(),
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeUtf8 => {
            let mut b = LargeStringBuilder::with_capacity(1, val.map_or(0, <[u8]>::len));
            match val {
                Some(bytes) => b.append_value(as_str(bytes)?),
                None => b.append_null(),
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Binary => {
            let mut b = BinaryBuilder::with_capacity(1, val.map_or(0, <[u8]>::len));
            match val {
                Some(bytes) => b.append_value(bytes),
                None => b.append_null(),
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::BinaryView => {
            let mut b = BinaryViewBuilder::with_capacity(1);
            match val {
                Some(bytes) => b.append_value(bytes),
                None => b.append_null(),
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeBinary => {
            let mut b = LargeBinaryBuilder::with_capacity(1, val.map_or(0, <[u8]>::len));
            match val {
                Some(bytes) => b.append_value(bytes),
                None => b.append_null(),
            }
            Ok(Arc::new(b.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported byte MIN/MAX output type: {other:?}"
        ))),
    }
}
