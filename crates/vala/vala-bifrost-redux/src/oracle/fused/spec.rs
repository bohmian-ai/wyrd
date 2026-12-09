//! Immutable physical specifications for fused Vortex scalar aggregation.
//!
//! [`FusedScalarSpec`] captures the scan configuration, deduplicated raw scan
//! column projection, typed scalar aggregate descriptors, DataFusion output
//! mode (`Single`, `Partial`, or `Final`), and exact output Arrow schema.

use std::sync::Arc;

use arrow::datatypes::{DataType, SchemaRef};
use datafusion::datasource::physical_plan::FileScanConfig;
use vortex_datafusion::VortexSource;

/// Output schema mode for a fused scalar aggregate operator, matching
/// DataFusion's `AggregateMode` stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AggregateOutputMode {
    /// Single-phase aggregate (`AggregateMode::Single` / `SinglePartitioned`)
    /// emitting final SQL result columns.
    Single,
    /// Distributed follower / first-stage aggregate (`AggregateMode::Partial`)
    /// emitting DataFusion's exact intermediate accumulator state columns.
    Partial,
    /// Two-phase local aggregate (`AggregateMode::Final` / `FinalPartitioned`
    /// fused over `Partial`) emitting final SQL result columns.
    Final,
}

impl AggregateOutputMode {
    /// Returns `true` when this operator emits DataFusion intermediate
    /// `Partial` state arrays rather than finalized SQL result values.
    #[inline]
    #[must_use]
    pub(crate) const fn is_partial(self) -> bool {
        matches!(self, Self::Partial)
    }
}

/// Supported zero-group-key scalar aggregate operations for Journey 3.2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScalarAggKind {
    /// `COUNT(*)` or `COUNT(<non-null literal>)`.
    CountStar,
    /// `COUNT(col)` counting non-null values of any column type.
    Count {
        /// Index into [`FusedScalarSpec::needed_scan_cols`].
        col_idx: usize,
        /// Logical Arrow data type of the input column.
        input_type: DataType,
    },
    /// `SUM(col)` accumulating into `Int64`, `UInt64`, or `Float64`.
    Sum {
        /// Index into [`FusedScalarSpec::needed_scan_cols`].
        col_idx: usize,
        /// Logical Arrow data type of the input column.
        input_type: DataType,
        /// Output Arrow data type (`Int64`, `UInt64`, or `Float64`).
        output_type: DataType,
        /// Whether the input column may contain SQL `NULL`.
        input_nullable: bool,
    },
    /// `AVG(col)` accumulating `(count: u64, sum: f64)`.
    Avg {
        /// Index into [`FusedScalarSpec::needed_scan_cols`].
        col_idx: usize,
        /// Logical Arrow data type of the input column.
        input_type: DataType,
        /// Whether the input column may contain SQL `NULL`.
        input_nullable: bool,
    },
    /// `MIN(col)` over numeric, date, or timestamp types.
    Min {
        /// Index into [`FusedScalarSpec::needed_scan_cols`].
        col_idx: usize,
        /// Input and output Arrow data type.
        data_type: DataType,
        /// Whether the input column may contain SQL `NULL`.
        input_nullable: bool,
    },
    /// `MAX(col)` over numeric, date, or timestamp types.
    Max {
        /// Index into [`FusedScalarSpec::needed_scan_cols`].
        col_idx: usize,
        /// Input and output Arrow data type.
        data_type: DataType,
        /// Whether the input column may contain SQL `NULL`.
        input_nullable: bool,
    },
    /// `MIN(col)` over UTF-8 or binary string types.
    MinBytes {
        /// Index into [`FusedScalarSpec::needed_scan_cols`].
        col_idx: usize,
        /// Input and output Arrow data type.
        data_type: DataType,
    },
    /// `MAX(col)` over UTF-8 or binary string types.
    MaxBytes {
        /// Index into [`FusedScalarSpec::needed_scan_cols`].
        col_idx: usize,
        /// Input and output Arrow data type.
        data_type: DataType,
    },
}

impl ScalarAggKind {
    /// Returns the number of output Arrow columns emitted by this aggregate in
    /// `mode` (`AVG` emits `[count, sum]` in `Partial` mode; all others emit 1).
    #[inline]
    #[must_use]
    pub(crate) const fn output_col_count(&self, mode: AggregateOutputMode) -> usize {
        match (self, mode) {
            (Self::Avg { .. }, AggregateOutputMode::Partial) => 2,
            _ => 1,
        }
    }

    /// Returns the exact Arrow [`DataType`]s emitted by this aggregate in
    /// [`AggregateOutputMode::Partial`] so the planner can verify schema parity
    /// with DataFusion's `AggregateExec(Partial)`.
    #[must_use]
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

    /// Returns the index into [`FusedScalarSpec::needed_scan_cols`] referenced
    /// by this aggregate, or `None` for [`Self::CountStar`].
    #[inline]
    #[must_use]
    pub(crate) const fn col_idx(&self) -> Option<usize> {
        match self {
            Self::CountStar => None,
            Self::Count { col_idx, .. }
            | Self::Sum { col_idx, .. }
            | Self::Avg { col_idx, .. }
            | Self::Min { col_idx, .. }
            | Self::Max { col_idx, .. }
            | Self::MinBytes { col_idx, .. }
            | Self::MaxBytes { col_idx, .. } => Some(*col_idx),
        }
    }

    /// Returns the input Arrow [`DataType`] read by this aggregate, if any.
    #[inline]
    #[must_use]
    pub(crate) const fn input_type(&self) -> Option<&DataType> {
        match self {
            Self::CountStar => None,
            Self::Count { input_type, .. }
            | Self::Sum { input_type, .. }
            | Self::Avg { input_type, .. } => Some(input_type),
            Self::Min { data_type, .. }
            | Self::Max { data_type, .. }
            | Self::MinBytes { data_type, .. }
            | Self::MaxBytes { data_type, .. } => Some(data_type),
        }
    }
}

/// Immutable physical specification of one [`super::FusedScalarAggregateExec`].
#[derive(Clone)]
pub(crate) struct FusedScalarSpec {
    /// Underlying DataFusion file scan configuration (files, object store URL,
    /// schema, and metrics).
    pub(crate) file_scan_config: FileScanConfig,
    /// Underlying Vortex file source carrying the session, caches, predicate,
    /// and attempt context.
    pub(crate) vortex_source: Arc<VortexSource>,
    /// Deduplicated column indices into the raw `DataSourceExec` output schema
    /// required by [`Self::aggs`].
    pub(crate) needed_scan_cols: Vec<usize>,
    /// Per-needed-column mapping to the indices inside [`Self::aggs`] that
    /// consume that column, enabling one tile decode to feed every aggregate on
    /// the same column.
    pub(crate) col_to_aggs: Vec<Vec<usize>>,
    /// Ordered scalar aggregate operations matching [`Self::output_schema`].
    pub(crate) aggs: Vec<ScalarAggKind>,
    /// Output emission mode (`Single`, `Partial`, or `Final`).
    pub(crate) output_mode: AggregateOutputMode,
    /// Exact Arrow output schema emitted by this operator.
    pub(crate) output_schema: SchemaRef,
    /// Whether `vortex_source` carries a pushed-down filter predicate.
    pub(crate) has_filter: bool,
}

impl FusedScalarSpec {
    /// Builds [`Self::col_to_aggs`] for `needed_scan_cols.len()` columns from
    /// `aggs`.
    #[must_use]
    pub(crate) fn build_col_to_aggs(
        needed_count: usize,
        aggs: &[ScalarAggKind],
    ) -> Vec<Vec<usize>> {
        let mut mapping = vec![Vec::new(); needed_count];
        for (agg_idx, kind) in aggs.iter().enumerate() {
            if let Some(col_idx) = kind.col_idx() {
                mapping[col_idx].push(agg_idx);
            }
        }
        mapping
    }
}
