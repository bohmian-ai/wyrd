//! Scalar aggregate accumulator states, prepared-tile update kernels, and
//! Arrow `RecordBatch` emission for `oracle/fused/`.

pub(crate) mod output;
pub(crate) mod update;

use arrow::datatypes::DataType;

use super::spec::ScalarAggKind;

/// Single scalar accumulator state for one zero-group-key aggregate expression.
#[derive(Debug, Clone)]
pub enum ScalarAggState {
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
    /// Signed 64-bit `MIN` accumulator (covers `Int8..Int64`, `Date32`,
    /// `Date64`, and `Timestamp`).
    MinI64 {
        /// Minimum value observed so far.
        value: i64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Signed 64-bit `MAX` accumulator (covers `Int8..Int64`, `Date32`,
    /// `Date64`, and `Timestamp`).
    MaxI64 {
        /// Maximum value observed so far.
        value: i64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Unsigned 64-bit `MIN` accumulator (covers `UInt8..UInt64`).
    MinU64 {
        /// Minimum value observed so far.
        value: u64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Unsigned 64-bit `MAX` accumulator (covers `UInt8..UInt64`).
    MaxU64 {
        /// Maximum value observed so far.
        value: u64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Floating-point `MIN` accumulator (covers `Float32`, `Float64`) using
    /// `f64::total_cmp` to match DataFusion float ordering.
    MinF64 {
        /// Minimum value observed so far.
        value: f64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Floating-point `MAX` accumulator (covers `Float32`, `Float64`) using
    /// `f64::total_cmp` to match DataFusion float ordering.
    MaxF64 {
        /// Maximum value observed so far.
        value: f64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Lexicographic byte-slice `MIN` accumulator for UTF-8 and binary types.
    MinBytes(Option<Vec<u8>>),
    /// Lexicographic byte-slice `MAX` accumulator for UTF-8 and binary types.
    MaxBytes(Option<Vec<u8>>),
}

impl ScalarAggState {
    /// Creates an initial empty accumulator state for `kind`.
    #[must_use]
    pub fn for_kind(kind: &ScalarAggKind) -> Self {
        match kind {
            ScalarAggKind::CountStar | ScalarAggKind::Count { .. } => Self::Count(0),
            ScalarAggKind::Sum { output_type, .. } => match output_type {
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
            ScalarAggKind::Avg { .. } => Self::Avg { sum: 0.0, count: 0 },
            ScalarAggKind::Min { data_type, .. } => match data_type {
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
            ScalarAggKind::Max { data_type, .. } => match data_type {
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
            ScalarAggKind::MinBytes { .. } => Self::MinBytes(None),
            ScalarAggKind::MaxBytes { .. } => Self::MaxBytes(None),
        }
    }

    /// Merges `other` into `self` for combining per-file or per-worker scalar
    /// states.
    pub fn merge_from(&mut self, other: &Self) {
        match (self, other) {
            (Self::Count(dst), Self::Count(src)) => {
                *dst = dst.wrapping_add(*src);
            }
            (
                Self::SumI64 { sum, has_value },
                Self::SumI64 {
                    sum: s_sum,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    *sum = sum.wrapping_add(*s_sum);
                    *has_value = true;
                }
            }
            (
                Self::SumU64 { sum, has_value },
                Self::SumU64 {
                    sum: s_sum,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    *sum = sum.wrapping_add(*s_sum);
                    *has_value = true;
                }
            }
            (
                Self::SumF64 { sum, has_value },
                Self::SumF64 {
                    sum: s_sum,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    *sum += *s_sum;
                    *has_value = true;
                }
            }
            (
                Self::Avg { sum, count },
                Self::Avg {
                    sum: s_sum,
                    count: s_cnt,
                },
            ) => {
                if *s_cnt > 0 {
                    *sum += *s_sum;
                    *count = count.saturating_add(*s_cnt);
                }
            }
            (
                Self::MinI64 { value, has_value },
                Self::MinI64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    *value = if *has_value {
                        (*value).min(*s_val)
                    } else {
                        *s_val
                    };
                    *has_value = true;
                }
            }
            (
                Self::MaxI64 { value, has_value },
                Self::MaxI64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    *value = if *has_value {
                        (*value).max(*s_val)
                    } else {
                        *s_val
                    };
                    *has_value = true;
                }
            }
            (
                Self::MinU64 { value, has_value },
                Self::MinU64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    *value = if *has_value {
                        (*value).min(*s_val)
                    } else {
                        *s_val
                    };
                    *has_value = true;
                }
            }
            (
                Self::MaxU64 { value, has_value },
                Self::MaxU64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    *value = if *has_value {
                        (*value).max(*s_val)
                    } else {
                        *s_val
                    };
                    *has_value = true;
                }
            }
            (
                Self::MinF64 { value, has_value },
                Self::MinF64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    if !*has_value || s_val.total_cmp(value).is_lt() {
                        *value = *s_val;
                    }
                    *has_value = true;
                }
            }
            (
                Self::MaxF64 { value, has_value },
                Self::MaxF64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    if !*has_value || s_val.total_cmp(value).is_gt() {
                        *value = *s_val;
                    }
                    *has_value = true;
                }
            }
            (Self::MinBytes(dst), Self::MinBytes(Some(src))) => match dst {
                Some(cur) => {
                    if src.as_slice() < cur.as_slice() {
                        cur.clear();
                        cur.extend_from_slice(src);
                    }
                }
                None => *dst = Some(src.clone()),
            },
            (Self::MaxBytes(dst), Self::MaxBytes(Some(src))) => match dst {
                Some(cur) => {
                    if src.as_slice() > cur.as_slice() {
                        cur.clear();
                        cur.extend_from_slice(src);
                    }
                }
                None => *dst = Some(src.clone()),
            },
            _ => {}
        }
    }

    /// Returns heap bytes currently owned by this state (nonzero only for
    /// variable-width byte `MIN`/`MAX` accumulators).
    #[inline]
    #[must_use]
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            Self::MinBytes(Some(b)) | Self::MaxBytes(Some(b)) => b.capacity(),
            _ => 0,
        }
    }
}

/// Maximum number of scalar aggregate states stored inline without heap
/// allocation.
const INLINE_SCALAR_STATES: usize = 5;

/// Inline-or-heap storage for [`ScalarAggAccumulator`] states.
#[derive(Debug, Clone)]
enum ScalarStates {
    /// Inline fixed buffer for queries with at most [`INLINE_SCALAR_STATES`]
    /// scalar aggregates (zero heap allocations).
    Inline {
        /// Fixed-size inline state slots; indices `0..len` are active.
        buf: [ScalarAggState; INLINE_SCALAR_STATES],
        /// Number of active scalar states (`<= INLINE_SCALAR_STATES`).
        len: usize,
    },
    /// Heap-backed storage for queries with more than [`INLINE_SCALAR_STATES`]
    /// scalar aggregates.
    Heap(Vec<ScalarAggState>),
}

/// Complete per-execution scalar aggregate accumulator vector aligned 1:1 with
/// [`super::spec::FusedScalarSpec::aggs`].
#[derive(Debug, Clone)]
pub struct ScalarAggAccumulator {
    /// Per-aggregate accumulator states.
    states: ScalarStates,
}

impl ScalarAggAccumulator {
    /// Initializes a fresh accumulator for `aggs`.
    #[must_use]
    pub fn new(aggs: &[ScalarAggKind]) -> Self {
        let states = if aggs.len() <= INLINE_SCALAR_STATES {
            let buf = std::array::from_fn(|idx| {
                aggs.get(idx)
                    .map_or(ScalarAggState::Count(0), ScalarAggState::for_kind)
            });
            ScalarStates::Inline {
                buf,
                len: aggs.len(),
            }
        } else {
            ScalarStates::Heap(aggs.iter().map(ScalarAggState::for_kind).collect())
        };
        Self { states }
    }

    /// Returns a shared slice of all accumulator states.
    #[inline]
    #[must_use]
    pub fn states(&self) -> &[ScalarAggState] {
        match &self.states {
            ScalarStates::Inline { buf, len } => &buf[..*len],
            ScalarStates::Heap(v) => v.as_slice(),
        }
    }

    /// Returns a mutable slice of all accumulator states.
    #[inline]
    #[must_use]
    pub fn states_mut(&mut self) -> &mut [ScalarAggState] {
        match &mut self.states {
            ScalarStates::Inline { buf, len } => &mut buf[..*len],
            ScalarStates::Heap(v) => v.as_mut_slice(),
        }
    }

    /// Merges `other` into `self`.
    pub fn merge_from(&mut self, other: &Self) {
        for (dst, src) in self.states_mut().iter_mut().zip(other.states().iter()) {
            dst.merge_from(src);
        }
    }

    /// Returns the total heap bytes currently owned by this accumulator.
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        let vec_bytes = match &self.states {
            ScalarStates::Inline { .. } => 0,
            ScalarStates::Heap(v) => v.capacity() * size_of::<ScalarAggState>(),
        };
        let extra: usize = self.states().iter().map(ScalarAggState::heap_bytes).sum();
        vec_bytes.saturating_add(extra)
    }
}
