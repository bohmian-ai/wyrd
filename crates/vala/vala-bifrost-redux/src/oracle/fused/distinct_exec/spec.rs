//! Immutable query specification types for fused `COUNT(DISTINCT)` with
//! ordinary aggregate riders.

use arrow::datatypes::DataType;

use crate::oracle::fused::merge::RiderKind;
use crate::oracle::fused::spec::AggregateOutputMode;

/// Physical storage classification for a `COUNT(DISTINCT col)` input column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DistinctValKind {
    /// Narrow signed integer (`Int8`, `Int16`, `Int32`, `UInt8`, `UInt16`, `Date32`).
    I32,
    /// Wide signed integer or temporal (`Int64`, `UInt32`, `Date64`, `Timestamp`).
    I64,
    /// 64-bit unsigned integer (`UInt64`).
    U64,
    /// Variable-length UTF-8 or binary value (`Utf8`, `Binary`, view, or dictionary).
    Bytes,
}

impl DistinctValKind {
    /// Maps an Arrow [`DataType`] (including `Dictionary(_, value_type)`) to a
    /// [`DistinctValKind`], or returns `None` when unsupported.
    #[must_use]
    pub(crate) fn from_data_type(dt: &DataType) -> Option<Self> {
        let logical = match dt {
            DataType::Dictionary(_, val_type) => val_type.as_ref(),
            other => other,
        };
        match logical {
            DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView => Some(Self::Bytes),
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::UInt8
            | DataType::UInt16
            | DataType::Date32 => Some(Self::I32),
            DataType::Int64 | DataType::UInt32 | DataType::Date64 | DataType::Timestamp(_, _) => {
                Some(Self::I64)
            }
            DataType::UInt64 => Some(Self::U64),
            _ => None,
        }
    }
}

/// Column binding for one `COUNT(DISTINCT col)` aggregate in [`FusedDistinctSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DistinctColSpec {
    /// Column index in the input [`arrow::record_batch::RecordBatch`].
    pub(crate) col_idx: usize,
    /// Input Arrow type, preserving dictionary encoding metadata for lane planning.
    pub(crate) data_type: DataType,
    /// Native physical value representation.
    pub(crate) val_kind: DistinctValKind,
}

/// Column binding for one ordinary rider aggregate in [`FusedDistinctSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RiderColSpec {
    /// Input column index in the [`arrow::record_batch::RecordBatch`], or `None` for `COUNT(*)`.
    pub(crate) col_idx: Option<usize>,
    /// Ordinary rider aggregate kind (`SUM`, `COUNT(*)`, `COUNT(col)`, `AVG`, `MIN`, `MAX`).
    pub(crate) kind: RiderKind,
}

/// Immutable specification for a fused `COUNT(DISTINCT)` + ordinary rider
/// aggregation over Vortex or Arrow input batches.
#[derive(Debug, Clone)]
pub(crate) struct FusedDistinctSpec {
    /// Ordered group key column indices and logical Arrow data types (empty = global).
    pub(crate) group_cols: Vec<(usize, DataType)>,
    /// Ordered `COUNT(DISTINCT)` column specifications.
    pub(crate) distincts: Vec<DistinctColSpec>,
    /// Ordered ordinary rider specifications.
    pub(crate) riders: Vec<RiderColSpec>,
    /// Emission mode (`Single`, `Partial`, or `Final`).
    pub(crate) output_mode: AggregateOutputMode,
}

impl FusedDistinctSpec {
    /// Returns the number of grouping columns (`0` for global, `1` for single-key,
    /// `2` for composite).
    #[inline]
    #[must_use]
    pub(crate) fn group_width(&self) -> usize {
        self.group_cols.len()
    }

    /// Returns `true` when this specification is a global (zero-group-column) aggregate.
    #[inline]
    #[must_use]
    pub(crate) fn is_global(&self) -> bool {
        self.group_cols.is_empty()
    }
}

/// Returns `true` when `dt` (or its dictionary value type) is a UTF-8 or binary
/// group key type represented via 128-bit fingerprint identity plus retained
/// representative.
#[inline]
#[must_use]
pub(crate) fn is_str_group_type(dt: &DataType) -> bool {
    let logical = match dt {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    };
    matches!(
        logical,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    )
}
