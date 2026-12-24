//! Rider and Top-K specification types shared by the fused operators.

use std::cmp::Ordering;

use arrow::datatypes::DataType;

/// Ordinary aggregate rider descriptor co-occurring with `COUNT(DISTINCT)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RiderKind {
    /// `COUNT(*)` counting every selected row in the group.
    CountStar,
    /// `COUNT(col)` counting non-null values of `col`.
    Count {
        /// Logical Arrow data type of the input column.
        input_type: DataType,
    },
    /// `SUM(col)` accumulating into `Int64`, `UInt64`, or `Float64`.
    Sum {
        /// Logical Arrow data type of the input column.
        input_type: DataType,
        /// Output Arrow data type (`Int64`, `UInt64`, or `Float64`).
        output_type: DataType,
    },
    /// `AVG(col)` accumulating `(count: u64, sum: f64)` in both `Single` and
    /// `Partial -> Final` modes.
    Avg {
        /// Logical Arrow data type of the input column.
        input_type: DataType,
    },
    /// `MIN(col)` over numeric, date, or timestamp types.
    Min {
        /// Input and output Arrow data type.
        data_type: DataType,
    },
    /// `MAX(col)` over numeric, date, or timestamp types.
    Max {
        /// Input and output Arrow data type.
        data_type: DataType,
    },
}

/// Per-group accumulator state for one ordinary rider aggregate (`SUM`, `COUNT`,
/// `AVG`, `MIN`, `MAX`).
#[derive(Debug, Clone)]
pub enum RiderState {
    /// Non-null row count for `COUNT(*)` or `COUNT(col)`.
    Count(i64),
    /// Signed 64-bit integer sum with explicit non-empty flag.
    SumI64 {
        /// Running wrapping sum of non-null values.
        sum: i64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Unsigned 64-bit integer sum with explicit non-empty flag.
    SumU64 {
        /// Running wrapping sum of non-null values.
        sum: u64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Double-precision floating-point sum with explicit non-empty flag.
    SumF64 {
        /// Running sum of non-null values.
        sum: f64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Average accumulator storing `(sum: f64, count: u64)` matching
    /// DataFusion's `AvgAccumulator` intermediate state.
    Avg {
        /// Running sum of non-null values cast to `f64`.
        sum: f64,
        /// Count of non-null values accumulated.
        count: u64,
    },
    /// Signed 64-bit `MIN` accumulator.
    MinI64 {
        /// Minimum value observed so far.
        value: i64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Signed 64-bit `MAX` accumulator.
    MaxI64 {
        /// Maximum value observed so far.
        value: i64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Unsigned 64-bit `MIN` accumulator.
    MinU64 {
        /// Minimum value observed so far.
        value: u64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Unsigned 64-bit `MAX` accumulator.
    MaxU64 {
        /// Maximum value observed so far.
        value: u64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Floating-point `MIN` accumulator using `f64::total_cmp`.
    MinF64 {
        /// Minimum value observed so far.
        value: f64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Floating-point `MAX` accumulator using `f64::total_cmp`.
    MaxF64 {
        /// Maximum value observed so far.
        value: f64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
}

impl RiderState {
    /// Creates an initial empty accumulator state for `kind`.
    #[must_use]
    pub fn for_kind(kind: &RiderKind) -> Self {
        match kind {
            RiderKind::CountStar | RiderKind::Count { .. } => Self::Count(0),
            RiderKind::Sum { output_type, .. } => match output_type {
                DataType::UInt64 => Self::SumU64 {
                    sum: 0,
                    has_value: false,
                },
                DataType::Float64 => Self::SumF64 {
                    sum: 0.0,
                    has_value: false,
                },
                _ => Self::SumI64 {
                    sum: 0,
                    has_value: false,
                },
            },
            RiderKind::Avg { .. } => Self::Avg { sum: 0.0, count: 0 },
            RiderKind::Min { data_type } => match data_type {
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                    Self::MinU64 {
                        value: u64::MAX,
                        has_value: false,
                    }
                }
                DataType::Float32 | DataType::Float64 => Self::MinF64 {
                    value: f64::INFINITY,
                    has_value: false,
                },
                _ => Self::MinI64 {
                    value: i64::MAX,
                    has_value: false,
                },
            },
            RiderKind::Max { data_type } => match data_type {
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                    Self::MaxU64 {
                        value: 0,
                        has_value: false,
                    }
                }
                DataType::Float32 | DataType::Float64 => Self::MaxF64 {
                    value: f64::NEG_INFINITY,
                    has_value: false,
                },
                _ => Self::MaxI64 {
                    value: i64::MIN,
                    has_value: false,
                },
            },
        }
    }

    /// Updates an optional running sum when `src_has` is true.
    #[inline]
    fn merge_opt_sum<T: Copy>(
        dst: &mut T,
        dst_has: &mut bool,
        src: T,
        src_has: bool,
        combine: impl FnOnce(T, T) -> T,
    ) {
        if src_has {
            *dst = combine(*dst, src);
            *dst_has = true;
        }
    }

    /// Updates an optional running extremum when `src_has` is true and either
    /// `dst_has` is false or `replaces(src, *dst)` holds.
    #[inline]
    fn merge_opt_extremum<T: Copy>(
        dst: &mut T,
        dst_has: &mut bool,
        src: T,
        src_has: bool,
        replaces: impl FnOnce(T, T) -> bool,
    ) {
        if src_has {
            if !*dst_has || replaces(src, *dst) {
                *dst = src;
            }
            *dst_has = true;
        }
    }

    /// Merges `other` into `self` for combining per-row, per-partition, or
    /// `Partial -> Final` rider states.
    pub fn merge_from(&mut self, other: &Self) {
        match (self, other) {
            (Self::Count(dst), Self::Count(src)) => *dst = dst.wrapping_add(*src),
            (
                Self::SumI64 { sum, has_value },
                Self::SumI64 {
                    sum: s,
                    has_value: sh,
                },
            ) => Self::merge_opt_sum(sum, has_value, *s, *sh, i64::wrapping_add),
            (
                Self::SumU64 { sum, has_value },
                Self::SumU64 {
                    sum: s,
                    has_value: sh,
                },
            ) => Self::merge_opt_sum(sum, has_value, *s, *sh, u64::wrapping_add),
            (
                Self::SumF64 { sum, has_value },
                Self::SumF64 {
                    sum: s,
                    has_value: sh,
                },
            ) => Self::merge_opt_sum(sum, has_value, *s, *sh, |a, b| a + b),
            (
                Self::Avg { sum, count },
                Self::Avg {
                    sum: s_sum,
                    count: s_count,
                },
            ) if *s_count > 0 => {
                *sum += *s_sum;
                *count = count.saturating_add(*s_count);
            }
            (
                Self::MinI64 { value, has_value },
                Self::MinI64 {
                    value: v,
                    has_value: sh,
                },
            ) => Self::merge_opt_extremum(value, has_value, *v, *sh, |s, d| s < d),
            (
                Self::MaxI64 { value, has_value },
                Self::MaxI64 {
                    value: v,
                    has_value: sh,
                },
            ) => Self::merge_opt_extremum(value, has_value, *v, *sh, |s, d| s > d),
            (
                Self::MinU64 { value, has_value },
                Self::MinU64 {
                    value: v,
                    has_value: sh,
                },
            ) => Self::merge_opt_extremum(value, has_value, *v, *sh, |s, d| s < d),
            (
                Self::MaxU64 { value, has_value },
                Self::MaxU64 {
                    value: v,
                    has_value: sh,
                },
            ) => Self::merge_opt_extremum(value, has_value, *v, *sh, |s, d| s > d),
            (
                Self::MinF64 { value, has_value },
                Self::MinF64 {
                    value: v,
                    has_value: sh,
                },
            ) => Self::merge_opt_extremum(value, has_value, *v, *sh, |s, d| {
                s.total_cmp(&d) == Ordering::Less
            }),
            (
                Self::MaxF64 { value, has_value },
                Self::MaxF64 {
                    value: v,
                    has_value: sh,
                },
            ) => Self::merge_opt_extremum(value, has_value, *v, *sh, |s, d| {
                s.total_cmp(&d) == Ordering::Greater
            }),
            _ => {}
        }
    }
}

/// Target aggregate column driving primary ordering in [`DistinctTopKSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DistinctTopKOrderBy {
    /// Order by `distinct_counts[idx]` (`COUNT(DISTINCT col)`).
    DistinctCount(usize),
    /// Order by finalized `riders[idx]` (`COUNT(*)`, `COUNT(col)`, `SUM`, `AVG`, `MIN`, `MAX`).
    Rider(usize),
}

/// Bounded Top-K ordering specification pushed into fused `COUNT(DISTINCT)` +
/// rider execution (`Single`/`Final` mode only; never applied in `Partial` mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DistinctTopKSpec {
    /// Maximum number of winning rows to emit (`LIMIT K`).
    pub(crate) limit: usize,
    /// Number of leading winning rows to skip (`OFFSET O`).
    pub(crate) offset: usize,
    /// Primary sort column (distinct count or ordinary rider aggregate).
    pub(crate) order_by: DistinctTopKOrderBy,
    /// Primary sort direction (`true` = `DESC`, `false` = `ASC`).
    pub(crate) descending: bool,
    /// Primary sort `NULLS FIRST` (`true`) vs `NULLS LAST` (`false`).
    pub(crate) nulls_first: bool,
    /// Optional secondary group-key tie-break `(descending, nulls_first)`.
    /// `None` uses deterministic `(false, false)` (`key ASC NULLS LAST`).
    pub(crate) key_tie_break: Option<(bool, bool)>,
}

impl DistinctTopKSpec {
    /// Returns the total heap retention count `limit + offset` (saturated).
    #[inline]
    #[must_use]
    pub(crate) const fn keep_count(self) -> usize {
        self.limit.saturating_add(self.offset)
    }
}
