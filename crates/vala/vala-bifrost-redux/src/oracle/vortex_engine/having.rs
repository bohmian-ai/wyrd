//! Pushed-down `HAVING` predicate representation and zero-allocation evaluation
//! directly over finalized [`AccSlot`] rows in Phase 2.
//!
//! Only simple conjunctions of numeric comparisons (`>`, `>=`, `<`, `<=`, `=`, `!=`)
//! between a `Final` aggregate output (`COUNT(*)`, `COUNT`, `COUNT(DISTINCT)`,
//! `SUM`, `AVG`) and a non-null numeric literal are pushed down. Any unsupported
//! predicate remains as an outer DataFusion `FilterExec`.

use std::any::Any;
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::ScalarValue;
use datafusion::logical_expr::Operator;
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::expressions::{BinaryExpr, CastExpr, Column, Literal};

use super::agg_state::{AccSlot, AggKind};

/// Comparison operator supported by pushed-down `HAVING` predicates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HavingOp {
    /// Strict greater-than (`>`).
    Gt,
    /// Greater-than-or-equal (`>=`).
    GtEq,
    /// Strict less-than (`<`).
    Lt,
    /// Less-than-or-equal (`<=`).
    LtEq,
    /// Equality (`=`).
    Eq,
    /// Inequality (`!=` / `<>`).
    NotEq,
}

impl HavingOp {
    /// Flips the comparison direction when the literal appears on the left side.
    #[inline]
    const fn flip(self) -> Self {
        match self {
            Self::Gt => Self::Lt,
            Self::GtEq => Self::LtEq,
            Self::Lt => Self::Gt,
            Self::LtEq => Self::GtEq,
            Self::Eq => Self::Eq,
            Self::NotEq => Self::NotEq,
        }
    }

    /// Maps a DataFusion [`Operator`] to a [`HavingOp`], if supported.
    #[inline]
    const fn from_df(op: Operator) -> Option<Self> {
        match op {
            Operator::Gt => Some(Self::Gt),
            Operator::GtEq => Some(Self::GtEq),
            Operator::Lt => Some(Self::Lt),
            Operator::LtEq => Some(Self::LtEq),
            Operator::Eq => Some(Self::Eq),
            Operator::NotEq => Some(Self::NotEq),
            _ => None,
        }
    }

    /// Evaluates `lhs <op> rhs` for ordered integer types.
    #[inline]
    fn eval_ord<T: Ord>(self, lhs: T, rhs: T) -> bool {
        match self {
            Self::Gt => lhs > rhs,
            Self::GtEq => lhs >= rhs,
            Self::Lt => lhs < rhs,
            Self::LtEq => lhs <= rhs,
            Self::Eq => lhs == rhs,
            Self::NotEq => lhs != rhs,
        }
    }

    /// Evaluates `lhs <op> rhs` using Arrow/DataFusion total-order `Float64`
    /// semantics (`-0.0 == +0.0`, `NaN` ordered above `+inf` so `NaN <> 0` is `true`).
    #[inline]
    fn eval_f64(self, lhs: f64, rhs: f64) -> bool {
        let is_zero = |x: f64| (x.to_bits() & !(1u64 << 63)) == 0;
        let ord = if is_zero(lhs) && is_zero(rhs) {
            std::cmp::Ordering::Equal
        } else {
            lhs.total_cmp(&rhs)
        };
        match self {
            Self::Gt => ord == std::cmp::Ordering::Greater,
            Self::GtEq => ord != std::cmp::Ordering::Less,
            Self::Lt => ord == std::cmp::Ordering::Less,
            Self::LtEq => ord != std::cmp::Ordering::Greater,
            Self::Eq => ord == std::cmp::Ordering::Equal,
            Self::NotEq => ord != std::cmp::Ordering::Equal,
        }
    }
}

/// Typed numeric literal bound for a pushed-down `HAVING` comparison.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum HavingThreshold {
    /// Signed 64-bit integer threshold (used by `COUNT` and signed `SUM`).
    I64(i64),
    /// Unsigned 64-bit integer threshold (used by `UInt64` `SUM`).
    U64(u64),
    /// 64-bit floating-point threshold (used by float `SUM` and `AVG`).
    F64(f64),
}

/// One pushed-down `HAVING` comparison evaluated directly on a finalized
/// group's [`AccSlot`] before Top-K admission or key decoding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct HavingPredicate {
    /// Aggregate index in `VortexAggregateExec::aggs`.
    pub(crate) agg_idx: usize,
    /// Comparison operator (`agg_value <op> threshold`).
    pub(crate) op: HavingOp,
    /// Typed numeric literal threshold.
    pub(crate) threshold: HavingThreshold,
}

impl HavingPredicate {
    /// Evaluates this predicate against a finalized group's `accs` slice.
    ///
    /// SQL `NULL` aggregate values (`SUM`/`AVG` with `hi == 0`) always return
    /// `false` under SQL three-valued logic.
    #[inline]
    #[must_use]
    pub(crate) fn matches(&self, accs: &[AccSlot], aggs: &[AggKind]) -> bool {
        let slot = accs[self.agg_idx];
        match (&aggs[self.agg_idx], self.threshold) {
            (
                AggKind::CountStar | AggKind::Count { .. } | AggKind::CountDistinct { .. },
                HavingThreshold::I64(rhs),
            ) => self.op.eval_ord(slot.lo.cast_signed(), rhs),
            (AggKind::Sum { output_type, .. }, HavingThreshold::I64(rhs))
                if !matches!(
                    output_type,
                    DataType::Float32 | DataType::Float64 | DataType::UInt64
                ) =>
            {
                slot.hi != 0 && self.op.eval_ord(slot.lo.cast_signed(), rhs)
            }
            (AggKind::Sum { output_type, .. }, HavingThreshold::U64(rhs)) => {
                matches!(output_type, DataType::UInt64)
                    && slot.hi != 0
                    && self.op.eval_ord(slot.lo, rhs)
            }
            (AggKind::Sum { output_type, .. }, HavingThreshold::F64(rhs)) => {
                matches!(output_type, DataType::Float32 | DataType::Float64)
                    && slot.hi != 0
                    && self.op.eval_f64(f64::from_bits(slot.lo), rhs)
            }
            (AggKind::Avg { .. }, HavingThreshold::F64(rhs)) => {
                slot.hi != 0
                    && self
                        .op
                        .eval_f64(f64::from_bits(slot.lo) / (slot.hi as f64), rhs)
            }
            _ => false,
        }
    }
}

/// Evaluates all pushed-down `HAVING` predicates against one finalized group.
#[inline]
#[must_use]
pub(crate) fn matches_all_having(
    having: &[HavingPredicate],
    accs: &[AccSlot],
    aggs: &[AggKind],
) -> bool {
    having.iter().all(|pred| pred.matches(accs, aggs))
}

/// Attempts to extract a conjunction of [`HavingPredicate`]s from a `FilterExec`
/// predicate sitting directly above a `Final` `AggregateExec`.
///
/// Returns `None` if any conjunct cannot be evaluated directly on [`AccSlot`]s
/// with exact SQL semantics, leaving the outer `FilterExec` untouched.
pub(crate) fn extract_having_predicates(
    expr: &Arc<dyn PhysicalExpr>,
    num_key_cols: usize,
    aggs: &[AggKind],
) -> Option<Vec<HavingPredicate>> {
    let mut out = Vec::new();
    collect_conjuncts(expr, num_key_cols, aggs, &mut out)?;
    if out.is_empty() {
        return None;
    }
    Some(out)
}

/// Recursively collects conjunctive `HAVING` predicates from `expr`.
fn collect_conjuncts(
    expr: &Arc<dyn PhysicalExpr>,
    num_key_cols: usize,
    aggs: &[AggKind],
    out: &mut Vec<HavingPredicate>,
) -> Option<()> {
    let bin = (expr.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>()?;
    if bin.op() == &Operator::And {
        collect_conjuncts(bin.left(), num_key_cols, aggs, out)?;
        collect_conjuncts(bin.right(), num_key_cols, aggs, out)?;
        return Some(());
    }
    let op = HavingOp::from_df(*bin.op())?;
    let (col_idx, lit, eff_op) = if let (Some(c), Some(l)) =
        (unwrap_agg_column(bin.left()), unwrap_literal(bin.right()))
    {
        (c, l, op)
    } else if let (Some(l), Some(c)) = (unwrap_literal(bin.left()), unwrap_agg_column(bin.right()))
    {
        (c, l, op.flip())
    } else {
        return None;
    };
    if col_idx < num_key_cols {
        return None;
    }
    let agg_idx = col_idx - num_key_cols;
    let kind = aggs.get(agg_idx)?;
    let threshold = literal_for_agg_kind(kind, lit)?;
    out.push(HavingPredicate {
        agg_idx,
        op: eff_op,
        threshold,
    });
    Some(())
}

/// Unwraps a direct `Column` (or trivial same-width numeric `CastExpr` over `Column`).
fn unwrap_agg_column(expr: &Arc<dyn PhysicalExpr>) -> Option<usize> {
    if let Some(col) = (expr.as_ref() as &dyn Any).downcast_ref::<Column>() {
        return Some(col.index());
    }
    None
}

/// Extracts a non-null [`ScalarValue`] from a `Literal` (or `CastExpr(Literal)`).
fn unwrap_literal(expr: &Arc<dyn PhysicalExpr>) -> Option<&ScalarValue> {
    if let Some(lit) = (expr.as_ref() as &dyn Any).downcast_ref::<Literal>() {
        return (!lit.value().is_null()).then_some(lit.value());
    }
    if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>()
        && let Some(lit) = (cast.expr().as_ref() as &dyn Any).downcast_ref::<Literal>()
        && !lit.value().is_null()
        && cast.cast_type() == &lit.value().data_type()
    {
        return Some(lit.value());
    }
    None
}

/// Converts a non-null literal into a [`HavingThreshold`] matching `kind`'s exact
/// finalized numeric representation, returning `None` if types disagree or `NaN`.
fn literal_for_agg_kind(kind: &AggKind, val: &ScalarValue) -> Option<HavingThreshold> {
    match kind {
        AggKind::CountStar | AggKind::Count { .. } | AggKind::CountDistinct { .. } => {
            scalar_as_exact_i64(val).map(HavingThreshold::I64)
        }
        AggKind::Sum { output_type, .. } => match output_type {
            DataType::Float32 | DataType::Float64 => {
                scalar_as_finite_f64(val).map(HavingThreshold::F64)
            }
            DataType::UInt64 => scalar_as_exact_u64(val).map(HavingThreshold::U64),
            _ => scalar_as_exact_i64(val).map(HavingThreshold::I64),
        },
        AggKind::Avg { .. } => scalar_as_finite_f64(val).map(HavingThreshold::F64),
        AggKind::Min { .. }
        | AggKind::Max { .. }
        | AggKind::MinBytes { .. }
        | AggKind::MaxBytes { .. } => None,
    }
}

/// Extracts an exact `i64` from an integer [`ScalarValue`].
fn scalar_as_exact_i64(val: &ScalarValue) -> Option<i64> {
    match val {
        ScalarValue::Int8(Some(v)) => Some(i64::from(*v)),
        ScalarValue::Int16(Some(v)) => Some(i64::from(*v)),
        ScalarValue::Int32(Some(v)) => Some(i64::from(*v)),
        ScalarValue::Int64(Some(v)) => Some(*v),
        ScalarValue::UInt8(Some(v)) => Some(i64::from(*v)),
        ScalarValue::UInt16(Some(v)) => Some(i64::from(*v)),
        ScalarValue::UInt32(Some(v)) => Some(i64::from(*v)),
        ScalarValue::UInt64(Some(v)) => i64::try_from(*v).ok(),
        _ => None,
    }
}

/// Extracts an exact `u64` from an unsigned/non-negative [`ScalarValue`].
fn scalar_as_exact_u64(val: &ScalarValue) -> Option<u64> {
    match val {
        ScalarValue::UInt8(Some(v)) => Some(u64::from(*v)),
        ScalarValue::UInt16(Some(v)) => Some(u64::from(*v)),
        ScalarValue::UInt32(Some(v)) => Some(u64::from(*v)),
        ScalarValue::UInt64(Some(v)) => Some(*v),
        ScalarValue::Int8(Some(v)) => u64::try_from(*v).ok(),
        ScalarValue::Int16(Some(v)) => u64::try_from(*v).ok(),
        ScalarValue::Int32(Some(v)) => u64::try_from(*v).ok(),
        ScalarValue::Int64(Some(v)) => u64::try_from(*v).ok(),
        _ => None,
    }
}

/// Extracts a non-NaN `f64` from a floating-point [`ScalarValue`].
fn scalar_as_finite_f64(val: &ScalarValue) -> Option<f64> {
    let f = match val {
        ScalarValue::Float32(Some(v)) => f64::from(*v),
        ScalarValue::Float64(Some(v)) => *v,
        _ => return None,
    };
    (!f.is_nan()).then_some(f)
}
