//! Typed aggregate descriptors ([`AggKind`]), 16-byte accumulator slots
//! ([`AccSlot`]), and cancellable Arrow output emission for
//! [`super::VortexAggregateExec`].

use std::sync::Arc;

use arrow::array::{
    Array as _, ArrayRef, Float64Builder, Int64Builder, PrimitiveBuilder, UInt64Builder,
};
use arrow::datatypes::{
    ArrowPrimitiveType, DataType, Date32Type, Date64Type, Float32Type, Float64Type, Int8Type,
    Int16Type, Int32Type, Int64Type, TimeUnit, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use num_traits::ToPrimitive as _;
use tokio_util::sync::CancellationToken;

use crate::engine::topk::{CANCEL_POLL_INTERVAL, check_cancel};
pub(crate) use crate::fused::spec::AggregateOutputMode;

/// Narrows a `Float32` `MIN`/`MAX` accumulator value stored as `f64` back to
/// `f32`, preserving `NaN`, `±Inf`, and signed zero (`-0.0`).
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

/// Supported orthogonal aggregate operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AggKind {
    /// `COUNT(*)` or `COUNT(1)`.
    CountStar,
    /// `COUNT(col)` (counts non-null values of any column type).
    Count {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input column data type.
        input_type: DataType,
    },
    /// `SUM(col)` accumulating into `i64`, `u64`, or `f64`.
    Sum {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input column data type.
        input_type: DataType,
        /// Final/partial sum output data type (`Int64`, `UInt64`, or `Float64`).
        output_type: DataType,
        /// Whether the input column may contain SQL `NULL`.
        input_nullable: bool,
    },
    /// `AVG(col)` accumulating `(count: u64, sum: f64)`.
    Avg {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input column data type.
        input_type: DataType,
        /// Whether the input column may contain SQL `NULL`.
        input_nullable: bool,
    },
    /// `MIN(col)` over numeric, date, or timestamp types.
    Min {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input/output column data type.
        data_type: DataType,
        /// Whether the input column may contain SQL `NULL`.
        input_nullable: bool,
    },
    /// `MAX(col)` over numeric, date, or timestamp types.
    Max {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input/output column data type.
        data_type: DataType,
        /// Whether the input column may contain SQL `NULL`.
        input_nullable: bool,
    },
    /// `MIN(col)` over UTF-8 or binary string types.
    MinBytes {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input/output column data type.
        data_type: DataType,
    },
    /// `MAX(col)` over UTF-8 or binary string types.
    MaxBytes {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input/output column data type.
        data_type: DataType,
    },
}

impl AggKind {
    /// Returns `true` when this aggregate uses floating-point accumulation.
    #[inline]
    pub(crate) fn is_float(&self) -> bool {
        match self {
            Self::Sum { output_type, .. } => {
                matches!(output_type, DataType::Float64 | DataType::Float32)
            }
            Self::Avg { .. } => true,
            Self::Min { data_type, .. } | Self::Max { data_type, .. } => {
                matches!(data_type, DataType::Float32 | DataType::Float64)
            }
            _ => false,
        }
    }

    /// Returns `true` when this aggregate requires unsigned `u64` semantics.
    #[inline]
    pub(crate) fn is_unsigned_u64(&self) -> bool {
        match self {
            Self::Sum { output_type, .. } => matches!(output_type, DataType::UInt64),
            Self::Min { data_type, .. } | Self::Max { data_type, .. } => {
                matches!(data_type, DataType::UInt64)
            }
            _ => false,
        }
    }

    /// Returns the projected input column index for this aggregate, or `None`
    /// for `COUNT(*)`.
    #[inline]
    pub(crate) const fn proj_col(&self) -> Option<usize> {
        match self {
            Self::CountStar => None,
            Self::Count { proj_col, .. }
            | Self::Sum { proj_col, .. }
            | Self::Avg { proj_col, .. }
            | Self::Min { proj_col, .. }
            | Self::Max { proj_col, .. }
            | Self::MinBytes { proj_col, .. }
            | Self::MaxBytes { proj_col, .. } => Some(*proj_col),
        }
    }

    /// Returns the number of Arrow output columns emitted by this aggregate in `mode`.
    #[inline]
    pub(crate) const fn output_col_count(&self, mode: AggregateOutputMode) -> usize {
        match (self, mode) {
            (Self::Avg { .. }, AggregateOutputMode::Partial) => 2,
            _ => 1,
        }
    }

    /// Returns the exact Arrow [`DataType`]s emitted by this aggregate in
    /// [`AggregateOutputMode::Partial`], used by the planner to validate schema compatibility.
    pub(crate) fn partial_state_types(&self) -> Vec<DataType> {
        match self {
            Self::CountStar | Self::Count { .. } => vec![DataType::Int64],
            Self::Sum { output_type, .. } => vec![output_type.clone()],
            Self::Avg { .. } => vec![DataType::UInt64, DataType::Float64],
            Self::Min { data_type, .. }
            | Self::Max { data_type, .. }
            | Self::MinBytes { data_type, .. }
            | Self::MaxBytes { data_type, .. } => vec![data_type.clone()],
        }
    }
}

/// Fixed 16-byte accumulator slot shared by Phase 1 L2 tables, Phase 2 tables,
/// and `FlushedPart` chunks.
///
/// - `CountStar` / `Count` / `CountDistinct`: `lo = count as u64`, `hi = 0`.
/// - `Sum` (signed/unsigned int): `lo = sum bits`, `hi = has_val as u64`.
/// - `Sum` (float): `lo = sum.to_bits()`, `hi = has_val as u64`.
/// - `Avg`: `lo = sum.to_bits()`, `hi = count as u64`.
/// - `Min` / `Max` (signed/unsigned int): `lo = val bits`, `hi = has_val as u64`.
/// - `Min` / `Max` (float): `lo = val.to_bits()`, `hi = has_val as u64`.
/// - `MinBytes` / `MaxBytes`: `lo = representative word`, `hi = has_val as u64`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AccSlot {
    /// First 64-bit state word.
    pub lo: u64,
    /// Second 64-bit state word.
    pub hi: u64,
}

impl AccSlot {
    /// Evaluates this slot to a signed `Option<i64>` for Top-K comparison.
    #[inline]
    pub(crate) fn final_i64_opt(self, kind: &AggKind) -> Option<i64> {
        match kind {
            AggKind::CountStar | AggKind::Count { .. } => Some(self.lo.cast_signed()),
            AggKind::Sum { .. } | AggKind::Min { .. } | AggKind::Max { .. } => {
                (self.hi != 0).then_some(self.lo.cast_signed())
            }
            _ => None,
        }
    }

    /// Evaluates this slot to an unsigned `Option<u64>` for Top-K comparison.
    #[inline]
    pub(crate) fn final_u64_opt(self, kind: &AggKind) -> Option<u64> {
        match kind {
            AggKind::Sum { .. } | AggKind::Min { .. } | AggKind::Max { .. } => {
                (self.hi != 0).then_some(self.lo)
            }
            _ => None,
        }
    }

    /// Evaluates this slot to a final `Option<f64>` for float Top-K comparison.
    #[inline]
    pub(crate) fn final_f64_opt(self, kind: &AggKind) -> Option<f64> {
        match kind {
            AggKind::Sum { .. } | AggKind::Min { .. } | AggKind::Max { .. } => {
                (self.hi != 0).then_some(f64::from_bits(self.lo))
            }
            AggKind::Avg { .. } => {
                (self.hi != 0).then(|| f64::from_bits(self.lo) / (self.hi as f64))
            }
            _ => None,
        }
    }
}

/// Polls an optional [`CancellationToken`] via [`check_cancel`].
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is cancelled.
#[inline]
fn check_cancel_opt(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    match cancel {
        Some(token) => check_cancel(token),
        None => Ok(()),
    }
}

/// Builds a primitive Arrow array with entry and `<= 1,024`-row cancellation polling.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is cancelled.
fn emit_prim_array_checked<T: ArrowPrimitiveType>(
    len: usize,
    cancel: Option<&CancellationToken>,
    value_at: impl Fn(usize) -> Option<T::Native>,
) -> DataFusionResult<ArrayRef> {
    check_cancel_opt(cancel)?;
    let mut builder = PrimitiveBuilder::<T>::with_capacity(len);
    for i in 0..len {
        if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel_opt(cancel)?;
        }
        builder.append_option(value_at(i));
    }
    Ok(Arc::new(builder.finish()))
}

/// Builds a timestamp Arrow array with optional timezone and bounded cancellation polling.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is cancelled.
fn emit_timestamp_array_checked<T: ArrowPrimitiveType<Native = i64>>(
    len: usize,
    tz: Option<Arc<str>>,
    cancel: Option<&CancellationToken>,
    value_at: impl Fn(usize) -> Option<i64>,
) -> DataFusionResult<ArrayRef> {
    check_cancel_opt(cancel)?;
    let mut builder = PrimitiveBuilder::<T>::with_capacity(len);
    for i in 0..len {
        if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel_opt(cancel)?;
        }
        builder.append_option(value_at(i));
    }
    let arr = builder.finish();
    let unit = match arr.data_type() {
        DataType::Timestamp(u, _) => *u,
        _ => TimeUnit::Microsecond,
    };
    let arr = match tz {
        Some(tz) => arr.with_data_type(DataType::Timestamp(unit, Some(tz))),
        None => arr,
    };
    Ok(Arc::new(arr))
}

/// Emits `Final` or `Partial` `AVG` Arrow array(s) with bounded cancellation polling.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is cancelled.
fn emit_avg_arrays_checked(
    mode: AggregateOutputMode,
    num_groups: usize,
    get: impl Fn(usize) -> AccSlot,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Vec<ArrayRef>> {
    check_cancel_opt(cancel)?;
    match mode {
        AggregateOutputMode::Single | AggregateOutputMode::Final => {
            let mut b = Float64Builder::with_capacity(num_groups);
            for g in 0..num_groups {
                if g.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel_opt(cancel)?;
                }
                let s = get(g);
                b.append_option((s.hi != 0).then(|| f64::from_bits(s.lo) / (s.hi as f64)));
            }
            Ok(vec![Arc::new(b.finish())])
        }
        AggregateOutputMode::Partial => {
            // DataFusion Avg::state_fields = [count: UInt64, sum: Float64].
            // When count == 0, emit NULL for both count and sum so DataFusion's
            // AvgGroupsAccumulator::merge_batch yields NULL (never 0.0 / 0.0 = NaN).
            let mut cnt = UInt64Builder::with_capacity(num_groups);
            let mut sum = Float64Builder::with_capacity(num_groups);
            for g in 0..num_groups {
                if g.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel_opt(cancel)?;
                }
                let s = get(g);
                if s.hi == 0 {
                    cnt.append_null();
                    sum.append_null();
                } else {
                    cnt.append_value(s.hi);
                    sum.append_value(f64::from_bits(s.lo));
                }
            }
            Ok(vec![Arc::new(cnt.finish()), Arc::new(sum.finish())])
        }
    }
}

/// Emits Arrow output array(s) for aggregate `agg_idx` across `num_groups`
/// (`dims = (num_groups, num_aggs, agg_idx)`) with entry and bounded
/// (`<= 1,024` rows) cooperative cancellation polling.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if execution is cancelled, UTF-8 decoding
/// fails, or an unsupported aggregate type is encountered.
pub(crate) fn emit_agg_arrays_cancellable(
    kind: &AggKind,
    mode: AggregateOutputMode,
    slots: &[AccSlot],
    dims: (usize, usize, usize),
    cancel: &CancellationToken,
) -> DataFusionResult<Vec<ArrayRef>> {
    emit_agg_arrays_with_cancel(kind, mode, slots, dims, Some(cancel))
}

/// Shared implementation for [`emit_agg_arrays`] and [`emit_agg_arrays_cancellable`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if execution is cancelled, UTF-8 decoding
/// fails, or an unsupported aggregate type is encountered.
fn emit_agg_arrays_with_cancel(
    kind: &AggKind,
    mode: AggregateOutputMode,
    slots: &[AccSlot],
    dims: (usize, usize, usize),
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Vec<ArrayRef>> {
    check_cancel_opt(cancel)?;
    let (num_groups, num_aggs, agg_idx) = dims;
    let get = |g: usize| slots[g * num_aggs + agg_idx];
    match kind {
        AggKind::CountStar | AggKind::Count { .. } => {
            let mut b = Int64Builder::with_capacity(num_groups);
            for g in 0..num_groups {
                if g.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel_opt(cancel)?;
                }
                b.append_value(get(g).lo.cast_signed());
            }
            Ok(vec![Arc::new(b.finish())])
        }
        AggKind::Sum { output_type, .. } => match output_type {
            DataType::Int64 => Ok(vec![emit_prim_array_checked::<Int64Type>(
                num_groups,
                cancel,
                |g| {
                    let s = get(g);
                    (s.hi != 0).then_some(s.lo.cast_signed())
                },
            )?]),
            DataType::UInt64 => Ok(vec![emit_prim_array_checked::<UInt64Type>(
                num_groups,
                cancel,
                |g| {
                    let s = get(g);
                    (s.hi != 0).then_some(s.lo)
                },
            )?]),
            DataType::Float64 => Ok(vec![emit_prim_array_checked::<Float64Type>(
                num_groups,
                cancel,
                |g| {
                    let s = get(g);
                    (s.hi != 0).then_some(f64::from_bits(s.lo))
                },
            )?]),
            other => Err(DataFusionError::Execution(format!(
                "unsupported SUM output type: {other:?}"
            ))),
        },
        AggKind::Avg { .. } => emit_avg_arrays_checked(mode, num_groups, get, cancel),
        AggKind::Min { data_type, .. } | AggKind::Max { data_type, .. } => {
            Ok(vec![emit_typed_minmax_checked(
                data_type, num_groups, cancel, get,
            )?])
        }
        AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => Err(DataFusionError::Internal(
            "byte extrema are not emitted from AccSlot".to_owned(),
        )),
    }
}

/// Decodes a numeric/date/timestamp `MIN`/`MAX` slot sequence into a typed Arrow
/// array with entry and `<= 1,024`-row cancellation polling.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if execution is cancelled or `dt` is unsupported.
fn emit_typed_minmax_checked(
    dt: &DataType,
    num_groups: usize,
    cancel: Option<&CancellationToken>,
    get: impl Fn(usize) -> AccSlot,
) -> DataFusionResult<ArrayRef> {
    let opt_slot = |g: usize| {
        let s = get(g);
        (s.hi != 0).then_some(s.lo)
    };
    match dt {
        DataType::Int8 => emit_prim_array_checked::<Int8Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| i8::try_from(lo.cast_signed()).unwrap_or(0))
        }),
        DataType::Int16 => emit_prim_array_checked::<Int16Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| i16::try_from(lo.cast_signed()).unwrap_or(0))
        }),
        DataType::Int32 => emit_prim_array_checked::<Int32Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| i32::try_from(lo.cast_signed()).unwrap_or(0))
        }),
        DataType::Int64 => emit_prim_array_checked::<Int64Type>(num_groups, cancel, |g| {
            opt_slot(g).map(u64::cast_signed)
        }),
        DataType::UInt8 => emit_prim_array_checked::<UInt8Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| lo.to_le_bytes()[0])
        }),
        DataType::UInt16 => emit_prim_array_checked::<UInt16Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| {
                let bs = lo.to_le_bytes();
                u16::from_le_bytes([bs[0], bs[1]])
            })
        }),
        DataType::UInt32 => emit_prim_array_checked::<UInt32Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| {
                let bs = lo.to_le_bytes();
                u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])
            })
        }),
        DataType::UInt64 => emit_prim_array_checked::<UInt64Type>(num_groups, cancel, opt_slot),
        DataType::Float32 => emit_prim_array_checked::<Float32Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| narrow_f64_to_f32(f64::from_bits(lo)))
        }),
        DataType::Float64 => emit_prim_array_checked::<Float64Type>(num_groups, cancel, |g| {
            opt_slot(g).map(f64::from_bits)
        }),
        DataType::Date32 => emit_prim_array_checked::<Date32Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| i32::try_from(lo.cast_signed()).unwrap_or(0))
        }),
        DataType::Date64 => emit_prim_array_checked::<Date64Type>(num_groups, cancel, |g| {
            opt_slot(g).map(u64::cast_signed)
        }),
        DataType::Timestamp(TimeUnit::Second, tz) => {
            emit_timestamp_array_checked::<TimestampSecondType>(
                num_groups,
                tz.clone(),
                cancel,
                |g| opt_slot(g).map(u64::cast_signed),
            )
        }
        DataType::Timestamp(TimeUnit::Millisecond, tz) => {
            emit_timestamp_array_checked::<TimestampMillisecondType>(
                num_groups,
                tz.clone(),
                cancel,
                |g| opt_slot(g).map(u64::cast_signed),
            )
        }
        DataType::Timestamp(TimeUnit::Microsecond, tz) => {
            emit_timestamp_array_checked::<TimestampMicrosecondType>(
                num_groups,
                tz.clone(),
                cancel,
                |g| opt_slot(g).map(u64::cast_signed),
            )
        }
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => {
            emit_timestamp_array_checked::<TimestampNanosecondType>(
                num_groups,
                tz.clone(),
                cancel,
                |g| opt_slot(g).map(u64::cast_signed),
            )
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported MIN/MAX output type: {other:?}"
        ))),
    }
}
