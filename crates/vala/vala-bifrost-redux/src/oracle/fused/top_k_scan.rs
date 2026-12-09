//! General 2-phase late-materialization Top-K scan operator ([`VortexTopKScanExec`])
//! and Option-A per-part / per-granule ZoneWalk pruning for `oracle/fused/`.
//!
//! Replaces `[GlobalLimitExec(skip, fetch)] -> [ProjectionExec] -> [SortPreservingMergeExec(fetch = Some(K))] -> SortExec(fetch = Some(K))`
//! over optional `CoalescePartitionsExec` over `DataSourceExec(VortexSource)`
//! when `skip + fetch <= MAX_TOP_K_SCAN_FETCH` and all sort expressions are simple
//! comparable [`Column`] references:
//!
//! 1. **Phase 1 (narrow `[sort_cols..., #row_idx]` scan with Option-A per-part bounds):**
//!    Work-steals across `W = target_partitions` workers over the original
//!    `FileScanConfig` morsels (preserving `vortex_predicate` and
//!    `VortexAccessPlan`), maintaining a bounded per-worker max-heap
//!    (`<= skip + fetch`) tracked against DataFusion's `MemoryPool`.
//!    - Because Bifrost emits independently sorted immutable Vortex parts
//!      (Option A) whose leading-key ranges may overlap across parts,
//!      ZoneWalk and granule pruning use each part's own [`PartSortEvidence`]
//!      and [`PreparedFileIndex`] exact bounds and NEVER assume globally
//!      disjoint parts.
//!    - A granule or remaining suffix is pruned ONLY when its exact best
//!      possible leading-key value is strictly worse (`Ordering::Greater`)
//!      than the full heap's worst entry, preserving secondary sort ties,
//!      null order, floating-point `NaN` semantics, and dictionary row
//!      occurrences.
//!    - Inexact (`exact == false`) or missing/stale sort metadata declines
//!      ZoneWalk cleanly to an ordinary unpruned scan.
//!    - `LIMIT 0` short-circuits immediately with zero rows gathered.
//! 2. **Phase 2 (late materialization of `<= fetch` winning rows after `OFFSET`):**
//!    Slices the sorted `[0..skip + fetch]` winners to `[skip..]` (at most
//!    `fetch` rows), groups winning `(file_idx, row_idx)` pairs by unique
//!    physical file, sorts `row_idx` strictly ascending, attaches
//!    `VortexAccessPlan::default().with_selection(Selection::IncludeByIndex(...))`,
//!    opens a predicate-free `VortexSource` projected strictly to the required
//!    output columns, and interleaves the fetched rows into exact Top-K output
//!    order. When `work_diagnostics_enabled()` is `true`, records the exact
//!    number of gathered payload rows under [`TOPK_PAYLOAD_ROWS_GATHERED_METRIC`].

use std::any::Any;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::fmt::{Debug, Display, Formatter};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use arrow::array::{
    ArrayRef, BinaryBuilder, BinaryViewBuilder, BooleanBuilder, Date32Builder, Date64Builder,
    Float32Builder, Float64Builder, Int8Builder, Int16Builder, Int32Builder, Int64Builder,
    LargeBinaryBuilder, LargeStringBuilder, StringBuilder, StringViewBuilder,
    TimestampMicrosecondBuilder, TimestampMillisecondBuilder, TimestampNanosecondBuilder,
    TimestampSecondBuilder, UInt8Builder, UInt16Builder, UInt32Builder, UInt64Builder,
};
use arrow::compute::{SortOptions, concat_batches, interleave_record_batch};
use arrow::datatypes::{DataType, SchemaRef, TimeUnit};
use arrow::record_batch::RecordBatch;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::{FileScanConfig, FileSource};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
use datafusion::physical_expr::{
    EquivalenceProperties, LexOrdering, PhysicalExpr, PhysicalSortExpr,
};
use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder, MetricsSet};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    execution_plan::{Boundedness, EmissionType},
};
use futures_util::StreamExt as _;
use vortex::array::VortexSessionExecute as _;
use vortex::buffer::Buffer;
use vortex::scan::selection::Selection;
use vortex::scan::strict_sorted_buffer::StrictSortedBuffer;
use vortex_datafusion::{VortexAccessPlan, VortexSource};

use super::memory::FusedReservation;
use super::work_diagnostics_enabled;
use crate::oracle::vortex_engine::german_str::{
    BYTE_HASHER_SEED, SharedBorrowedDictRegistry, StrArena, StrStore,
};
use crate::oracle::vortex_engine::vector::{
    DecodedSegment, DictValuesCache, VortexColumn, WorkerScratch, col_is_valid_row,
    peel_scan_batch, read_arrow_bytes, read_f64_col_row, read_i64_col_row, read_str_col_row,
    read_u64_col_row, resolve_u64_segment,
};
use crate::storage::DecodedOnPairCache;
use crate::storage::file_cache::{GranuleStats, PreparedFileIndex, StatScalar};

/// Maximum `skip + fetch` eligible for 2-phase late-materialization [`VortexTopKScanExec`].
pub(crate) const MAX_TOP_K_SCAN_FETCH: usize = 10_000;

/// Pinned DataFusion `MetricValue::Count` name for exact payload rows gathered
/// in Phase 2 (`Selection::IncludeByIndex`) when work diagnostics are enabled.
pub(crate) const TOPK_PAYLOAD_ROWS_GATHERED_METRIC: &str = "topk_payload_rows_gathered";

/// DataFusion `MetricValue::Count` name for Phase 1 granules pruned by Option-A
/// ZoneWalk when work diagnostics are enabled.
const TOPK_GRANULES_PRUNED_METRIC: &str = "topk_granules_pruned";

/// Column name used for the synthetic `row_index()` column in Phase 1 scans.
const ROW_INDEX_COL_NAME: &str = "__vortex_top_k_row_idx";

/// Supported owned sort-key value for `<= skip + fetch` Top-K heap entries and
/// exact granule bound comparisons.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SortVal {
    /// SQL `NULL`.
    Null,
    /// Signed 64-bit integer (covers `Int8`/`16`/`32`/`64`, `Date32`/`64`, `Timestamp`).
    I64(i64),
    /// Unsigned 64-bit integer (covers `UInt8`/`16`/`32`/`64`).
    U64(u64),
    /// IEEE-754 float64 using `total_cmp` (covers `Float32`/`Float64`).
    F64(f64),
    /// Boolean (`false < true`).
    Bool(bool),
    /// Owned UTF-8 / binary bytes.
    Bytes(Vec<u8>),
}

impl SortVal {
    /// Converts a [`StatScalar`] from [`PreparedFileIndex`] into a [`SortVal`]
    /// matching `dt`, returning `None` if the representation is incompatible.
    #[must_use]
    pub(crate) fn from_stat_scalar(scalar: &StatScalar, dt: &DataType) -> Option<Self> {
        match (scalar, dt) {
            (
                StatScalar::I64(v),
                DataType::Int8
                | DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::Date32
                | DataType::Date64
                | DataType::Timestamp(_, _),
            ) => Some(Self::I64(*v)),
            (
                StatScalar::U64(v),
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64,
            ) => Some(Self::U64(*v)),
            (StatScalar::F64(v), DataType::Float32 | DataType::Float64) => Some(Self::F64(*v)),
            (StatScalar::Bool(v), DataType::Boolean) => Some(Self::Bool(*v)),
            (
                StatScalar::Bytes(b),
                DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
                | DataType::Binary
                | DataType::LargeBinary
                | DataType::BinaryView,
            ) => Some(Self::Bytes(b.clone())),
            _ => None,
        }
    }

    /// Estimates heap bytes owned by this sort value.
    #[inline]
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Bytes(v) => v.capacity(),
            _ => 0,
        }
    }

    /// Compares `self` and `other` under SQL `SortOptions` (`descending`, `nulls_first`).
    #[inline]
    #[must_use]
    pub(crate) fn cmp_with(&self, other: &Self, opts: SortOptions) -> Ordering {
        match (self, other) {
            (Self::Null, Self::Null) => Ordering::Equal,
            (Self::Null, _) => {
                if opts.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (_, Self::Null) => {
                if opts.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (a, b) => {
                let raw = match (a, b) {
                    (Self::I64(x), Self::I64(y)) => x.cmp(y),
                    (Self::U64(x), Self::U64(y)) => x.cmp(y),
                    (Self::F64(x), Self::F64(y)) => x.total_cmp(y),
                    (Self::Bool(x), Self::Bool(y)) => x.cmp(y),
                    (Self::Bytes(x), Self::Bytes(y)) => x.cmp(y),
                    _ => Ordering::Equal,
                };
                if opts.descending { raw.reverse() } else { raw }
            }
        }
    }
}

/// Returns `true` when `dt` is supported by [`SortVal`] comparison and direct emission.
#[must_use]
pub(crate) fn is_supported_sort_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float32
            | DataType::Float64
            | DataType::Boolean
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
            | DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    )
}

/// One resolved sort column stamped on an individual Option-A immutable Vortex part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PartSortColumn {
    /// Stable Iceberg field ID matching `PreparedColumnStats::col_id`.
    pub(crate) field_id: u32,
    /// `true` for `DESC`, `false` for `ASC`.
    pub(crate) descending: bool,
    /// `true` for `NULLS FIRST`, `false` for `NULLS LAST`.
    pub(crate) nulls_first: bool,
}

/// Per-part sort metadata and prepared granule index attached to a single
/// physical Vortex file (Option A: sibling parts may overlap in leading-key
/// range and may carry different sort orders).
#[derive(Debug, Clone)]
pub(crate) struct PartSortEvidence {
    /// Ordered sort columns stamped on this specific part (`empty` means unsorted).
    pub(crate) sort_columns: Vec<PartSortColumn>,
    /// Prepared file and per-granule statistics index for this part, if available.
    pub(crate) prepared_index: Option<Arc<PreparedFileIndex>>,
}

impl PartSortEvidence {
    /// Builds [`PartSortEvidence`] from an Iceberg [`iceberg::spec::SortOrder`]
    /// and optional [`PreparedFileIndex`].
    ///
    /// Only identity-transformed sort fields with positive Iceberg field IDs
    /// are retained; non-identity transforms stop the prefix so derived
    /// bucket/truncate orders are never mistaken for raw column sort orders.
    #[must_use]
    pub(crate) fn from_iceberg_sort_order(
        order: &iceberg::spec::SortOrder,
        prepared_index: Option<Arc<PreparedFileIndex>>,
    ) -> Self {
        let mut sort_columns = Vec::with_capacity(order.fields.len());
        for field in &order.fields {
            if field.transform != iceberg::spec::Transform::Identity {
                break;
            }
            let Ok(field_id) = u32::try_from(field.source_id) else {
                break;
            };
            sort_columns.push(PartSortColumn {
                field_id,
                descending: matches!(field.direction, iceberg::spec::SortDirection::Descending),
                nulls_first: matches!(field.null_order, iceberg::spec::NullOrder::First),
            });
        }
        Self {
            sort_columns,
            prepared_index,
        }
    }
}

/// Direction in which a sorted part's granules are visited during ZoneWalk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalkDirection {
    /// Part sort order matches query order; walk granules `0..len`.
    Forward,
    /// Part sort order is the exact inverse of query order; walk granules `(0..len).rev()`.
    Reverse,
}

/// Reason a part declines ZoneWalk and falls back to an ordinary unpruned scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ZoneWalkDeclineReason {
    /// The part carries no stamped sort order metadata.
    MissingSortMetadata,
    /// The part's leading sort column does not match the query's leading sort key.
    SortKeyMismatch,
    /// The part's null order is neither identical to nor the exact inverse of the query's.
    NullOrderMismatch,
    /// No [`PreparedFileIndex`] or column stats exist for the leading sort key.
    MissingPreparedIndex,
    /// File or granule statistics have `exact == false`.
    InexactStatistics,
    /// The prepared column carries no per-granule bounds.
    EmptyGranules,
    /// The leading sort key's Arrow type is unsupported by [`SortVal`].
    UnsupportedSortType,
}

/// Result of evaluating Option-A ZoneWalk eligibility for one physical part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ZoneWalkEligibility {
    /// Part is eligible for monotone per-granule ZoneWalk in `direction`.
    Eligible {
        /// Granule traversal direction aligned with the query's leading sort order.
        direction: WalkDirection,
    },
    /// Part must decline ZoneWalk and scan normally.
    Declined(ZoneWalkDeclineReason),
}

/// Evaluates whether a single immutable part's stamped sort order and
/// [`PreparedFileIndex`] legally support Option-A per-granule ZoneWalk for
/// `leading_field_id` under `leading_opts`.
///
/// Never assumes global disjointness across sibling parts; each part is
/// validated strictly from its own metadata and exact granule statistics.
#[must_use]
pub(crate) fn evaluate_part_zone_walk(
    evidence: &PartSortEvidence,
    leading_field_id: u32,
    leading_dt: &DataType,
    leading_opts: SortOptions,
) -> ZoneWalkEligibility {
    if !is_supported_sort_type(leading_dt) {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::UnsupportedSortType);
    }
    let Some(leading) = evidence.sort_columns.first() else {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingSortMetadata);
    };
    if leading.field_id != leading_field_id {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::SortKeyMismatch);
    }
    let direction = if leading.descending == leading_opts.descending
        && leading.nulls_first == leading_opts.nulls_first
    {
        WalkDirection::Forward
    } else if leading.descending != leading_opts.descending
        && leading.nulls_first != leading_opts.nulls_first
    {
        WalkDirection::Reverse
    } else {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::NullOrderMismatch);
    };
    let Some(index) = &evidence.prepared_index else {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingPreparedIndex);
    };
    let Some(col_stats) = index
        .columns
        .iter()
        .find(|col| col.col_id == leading_field_id)
    else {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingPreparedIndex);
    };
    if col_stats.granules.is_empty() {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::EmptyGranules);
    }
    if !col_stats.file_stats.exact || col_stats.granules.iter().any(|g| !g.exact) {
        return ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::InexactStatistics);
    }
    ZoneWalkEligibility::Eligible { direction }
}

/// Computes the best (smallest under `opts`) possible leading-key [`SortVal`]
/// that any row inside `granule` could hold, or `None` if exact bounds cannot
/// be proved.
///
/// Accounts for `exact`, `null_count`, `non_null`, `NULLS FIRST`/`NULLS LAST`,
/// and IEEE-754 `NaN` ordering in `DESC` mode (`+NaN > +inf` under `total_cmp`).
#[must_use]
pub(crate) fn granule_best_possible_value(
    granule: &GranuleStats,
    dt: &DataType,
    opts: SortOptions,
) -> Option<SortVal> {
    if !granule.exact {
        return None;
    }
    if matches!(dt, DataType::Float32 | DataType::Float64)
        && opts.descending
        && granule.nan_count != Some(0)
    {
        return None;
    }
    let may_have_nulls = match granule.null_count {
        Some(0) => false,
        Some(_) | None => true,
    };
    if may_have_nulls && opts.nulls_first {
        return Some(SortVal::Null);
    }
    if granule.non_null == Some(0) {
        return Some(SortVal::Null);
    }
    let raw_bound = if opts.descending {
        granule.max.as_ref()?
    } else {
        granule.min.as_ref()?
    };
    SortVal::from_stat_scalar(raw_bound, dt)
}

/// Returns `true` ONLY when `granule`'s exact leading-key bounds strictly
/// exclude every row that could beat or tie `worst_primary` under `opts`.
///
/// Requires `best_possible.cmp_with(worst_primary, opts) == Ordering::Greater`
/// so equal leading keys with better secondary sort keys (or tie-breakers) are
/// NEVER pruned.
#[must_use]
pub(crate) fn can_prune_granule(
    granule: &GranuleStats,
    dt: &DataType,
    worst_primary: &SortVal,
    opts: SortOptions,
) -> bool {
    let Some(best_possible) = granule_best_possible_value(granule, dt, opts) else {
        return false;
    };
    best_possible.cmp_with(worst_primary, opts) == Ordering::Greater
}

/// One scheduled granule in an Option-A multi-part ZoneWalk plan.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlannedGranule {
    /// Index of the owning part in the caller's parts slice.
    pub(crate) part_idx: usize,
    /// Index of the granule within the part's [`PreparedColumnStats::granules`],
    /// or `0` for an unindexed/declined whole-part scan.
    pub(crate) granule_idx: usize,
    /// Half-open row range `[start, end)` within the part, when indexed.
    pub(crate) row_range: Option<(u64, u64)>,
    /// Exact best possible leading-key value in this granule, or `None` when
    /// the part declined ZoneWalk and must be scanned unconditionally.
    pub(crate) best_possible: Option<SortVal>,
    /// `true` when this granule came from an eligible sorted part.
    pub(crate) eligible_sorted: bool,
}

/// Plans Option-A cross-part granule visit order using each part's own
/// [`PartSortEvidence`].
///
/// Eligible sorted parts contribute their per-granule entries ordered by
/// `best_possible` under `leading_opts` across ALL parts (handling overlapping
/// leading-key ranges cleanly). Parts that decline ZoneWalk are retained as
/// unconditional whole-part entries (`eligible_sorted == false`) so no rows are
/// ever dropped or falsely pruned.
#[must_use]
pub(crate) fn plan_option_a_granule_order(
    parts: &[PartSortEvidence],
    leading_field_id: u32,
    leading_dt: &DataType,
    leading_opts: SortOptions,
) -> Vec<PlannedGranule> {
    let mut eligible_granules = Vec::new();
    let mut declined_parts = Vec::new();

    for (part_idx, part) in parts.iter().enumerate() {
        match evaluate_part_zone_walk(part, leading_field_id, leading_dt, leading_opts) {
            ZoneWalkEligibility::Eligible { direction } => {
                let Some(index) = &part.prepared_index else {
                    declined_parts.push(PlannedGranule {
                        part_idx,
                        granule_idx: 0,
                        row_range: None,
                        best_possible: None,
                        eligible_sorted: false,
                    });
                    continue;
                };
                let Some(col_stats) = index
                    .columns
                    .iter()
                    .find(|col| col.col_id == leading_field_id)
                else {
                    declined_parts.push(PlannedGranule {
                        part_idx,
                        granule_idx: 0,
                        row_range: None,
                        best_possible: None,
                        eligible_sorted: false,
                    });
                    continue;
                };
                let indices: Vec<usize> = match direction {
                    WalkDirection::Forward => (0..col_stats.granules.len()).collect(),
                    WalkDirection::Reverse => (0..col_stats.granules.len()).rev().collect(),
                };
                for g_idx in indices {
                    let granule = &col_stats.granules[g_idx];
                    eligible_granules.push(PlannedGranule {
                        part_idx,
                        granule_idx: g_idx,
                        row_range: Some(granule.row_range),
                        best_possible: granule_best_possible_value(
                            granule,
                            leading_dt,
                            leading_opts,
                        ),
                        eligible_sorted: true,
                    });
                }
            }
            ZoneWalkEligibility::Declined(_) => {
                declined_parts.push(PlannedGranule {
                    part_idx,
                    granule_idx: 0,
                    row_range: None,
                    best_possible: None,
                    eligible_sorted: false,
                });
            }
        }
    }

    eligible_granules.sort_by(|a, b| match (&a.best_possible, &b.best_possible) {
        (Some(va), Some(vb)) => va
            .cmp_with(vb, leading_opts)
            .then_with(|| (a.part_idx, a.granule_idx).cmp(&(b.part_idx, b.granule_idx))),
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (None, None) => (a.part_idx, a.granule_idx).cmp(&(b.part_idx, b.granule_idx)),
    });

    eligible_granules.extend(declined_parts);
    eligible_granules
}

/// One candidate row inside a bounded Top-K max-heap (`heap.peek()` is the worst).
#[derive(Clone)]
struct HeapEntry {
    /// Sort-key values aligned with `sort_options`.
    keys: Vec<SortVal>,
    /// Shared sort options for ordering comparisons.
    options: Arc<[SortOptions]>,
    /// Index into `unique_files` identifying the physical Vortex file.
    file_idx: u32,
    /// File-relative physical row index (`vortex_datafusion::row_index()`).
    row_idx: u64,
}

impl HeapEntry {
    /// Estimates heap bytes owned by this entry.
    fn heap_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<SortVal>())
            .saturating_add(self.keys.iter().map(SortVal::heap_bytes).sum::<usize>())
    }

    /// Compares `self` and `other` in exact SQL output order, breaking ties
    /// deterministically by `(file_idx, row_idx)`.
    #[inline]
    fn cmp_order(&self, other: &Self) -> Ordering {
        for ((a, b), &opts) in self
            .keys
            .iter()
            .zip(other.keys.iter())
            .zip(self.options.iter())
        {
            let ord = a.cmp_with(b, opts);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        (self.file_idx, self.row_idx).cmp(&(other.file_idx, other.row_idx))
    }
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_order(other) == Ordering::Equal
    }
}

impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_order(other)
    }
}

/// One Phase 1 work morsel paired with its deduplicated physical `file_idx`
/// and optional per-granule [`GranuleStats`] for Option-A ZoneWalk pruning.
#[derive(Clone)]
struct TopKMorsel {
    /// File group index in `FileScanConfig::file_groups`.
    group_idx: usize,
    /// Original `PartitionedFile` (preserving `range`, `VortexAccessPlan`, and optional `PartSortEvidence`).
    file: PartitionedFile,
    /// Deduplicated index into `unique_files` for Phase 2 late materialization.
    file_idx: u32,
    /// Exact granule statistics when this morsel represents one scheduled
    /// Option-A ZoneWalk granule slice.
    granule_stats: Option<GranuleStats>,
}

/// Immutable specification for [`VortexTopKScanExec`].
#[derive(Clone)]
struct TopKScanSpec {
    /// Original full-projection [`FileScanConfig`] (also exposed to `OracleQueryScanStats`).
    file_scan_config: FileScanConfig,
    /// Narrow Phase 1 [`VortexSource`] projecting `[narrow_cols..., #row_idx]`.
    phase1_source: VortexSource,
    /// Narrow Phase 1 [`FileScanConfig`].
    phase1_config: FileScanConfig,
    /// Predicate-free Phase 2 [`VortexSource`] projected strictly to required output columns.
    phase2_source: VortexSource,
    /// Phase 2 [`FileScanConfig`] matching `phase2_source`.
    phase2_config: FileScanConfig,
    /// Optional column index remapping from `phase2_source` columns to `output_schema`
    /// when a `ProjectionExec` was folded in (handles aliases, reordering, or duplicates).
    phase2_col_remap: Option<Vec<usize>>,
    /// Exact projected output schema matching the replaced operator root.
    output_schema: SchemaRef,
    /// Original sort expressions over `scan_schema` (for display/debugging).
    sort_exprs: LexOrdering,
    /// Leading prefix of `sort_exprs` preserved in `output_schema` coordinates.
    output_ordering: Option<LexOrdering>,
    /// Per-sort-key `SortOptions`.
    sort_options: Arc<[SortOptions]>,
    /// For each sort expression `i`, index into Phase 1's `narrow_cols`.
    sort_narrow_indices: Vec<usize>,
    /// Data types of each Phase 1 narrow column (`0..narrow_cols.len()`).
    narrow_types: Vec<DataType>,
    /// Optional Iceberg field ID of the leading sort column for Option-A ZoneWalk.
    leading_field_id: Option<u32>,
    /// When `Some`, maps each `output_schema` column `c` to its index in `sort_exprs`
    /// so Phase 2 can be skipped completely.
    direct_emit_map: Option<Vec<usize>>,
    /// Number of leading sorted rows to skip (`OFFSET`).
    skip: usize,
    /// Maximum number of rows to return (`LIMIT`, including `0`).
    fetch: usize,
}

impl TopKScanSpec {
    /// Total rows retained by the Phase 1 Top-K heaps (`skip + fetch`).
    #[inline]
    const fn heap_limit(&self) -> usize {
        self.skip.saturating_add(self.fetch)
    }
}

/// General 2-phase late-materialization Top-K scan operator over Vortex files.
pub(crate) struct VortexTopKScanExec {
    /// Immutable operator specification.
    spec: Arc<TopKScanSpec>,
    /// DataFusion physical plan properties (1 partition by default, exact preserved ordering).
    properties: Arc<PlanProperties>,
    /// Per-execution metrics registry (populated with work diagnostics ONLY when opted in).
    metrics: ExecutionPlanMetricsSet,
    /// Optional unexecuted original child subtree retained ONLY when fused on a
    /// distributed Oracle worker so `datafusion-distributed`'s pre-order
    /// `MetricsCollector` and leader `rewrite_distributed_plan_with_metrics`
    /// observe the exact node count of the serialized stage plan.
    metric_topology_child: Option<Arc<dyn ExecutionPlan>>,
}

impl VortexTopKScanExec {
    /// Retains the original unexecuted child subtree solely to preserve the
    /// pre-order node count for `datafusion-distributed` stage metric folding.
    #[must_use]
    pub(crate) fn with_metric_topology_child(mut self, child: Arc<dyn ExecutionPlan>) -> Self {
        self.metric_topology_child = Some(child);
        self
    }

    /// Sets the declared output partition count (used on distributed workers
    /// when replacing a multi-partition `SortExec(preserve_partitioning=true)`).
    /// Partition 0 executes the Top-K scan across the worker's files; partitions
    /// `1..partition_count` emit an empty sorted batch.
    #[must_use]
    pub(crate) fn with_output_partitions(mut self, partition_count: usize) -> Self {
        let count = partition_count.max(1);
        if self.properties.partitioning.partition_count() != count {
            let mut props = (*self.properties).clone();
            props.partitioning = Partitioning::UnknownPartitioning(count);
            self.properties = Arc::new(props);
        }
        self
    }

    /// Returns the underlying Phase 1 [`VortexSource`] for physical-plan cache
    /// inspection.
    #[inline]
    #[must_use]
    pub(crate) fn phase1_vortex_source(&self) -> &VortexSource {
        &self.spec.phase1_source
    }

    /// Returns the underlying Phase 2 [`VortexSource`] for attempt-context binding.
    #[inline]
    #[must_use]
    pub(crate) fn phase2_vortex_source(&self) -> &VortexSource {
        &self.spec.phase2_source
    }

    /// Rebinds all embedded [`VortexSource`] handles (Phase 1, Phase 2, and
    /// stats `FileScanConfig`) for a fresh query execution with a fresh metrics
    /// registry.
    #[must_use]
    pub(crate) fn rebind_vortex_sources(
        &self,
        rebind: impl Fn(&VortexSource) -> Arc<VortexSource>,
    ) -> Arc<Self> {
        let mut spec = (*self.spec).clone();
        let bound_p1 = rebind(&spec.phase1_source);
        spec.phase1_source = (*bound_p1).clone();
        spec.phase1_config.file_source = Arc::clone(&bound_p1) as Arc<dyn FileSource>;
        let bound_p2 = rebind(&spec.phase2_source);
        spec.phase2_source = (*bound_p2).clone();
        spec.phase2_config.file_source = bound_p2 as Arc<dyn FileSource>;
        if let Some(orig) = (spec.file_scan_config.file_source().as_ref() as &dyn Any)
            .downcast_ref::<VortexSource>()
        {
            spec.file_scan_config.file_source = rebind(orig) as Arc<dyn FileSource>;
        }
        Arc::new(Self {
            spec: Arc::new(spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
        })
    }

    /// Attempts to construct a [`VortexTopKScanExec`] replacing `SortExec(fetch)`
    /// (plus optional `OFFSET` and optional folded `ProjectionExec`) over a
    /// Vortex-backed `FileScanConfig`.
    ///
    /// Supports `LIMIT 0` (emitting an empty batch with zero rows gathered),
    /// `OFFSET` (`skip`), and late payload materialization whenever at least
    /// one non-sort payload column exists (including `output_col_count == sort_exprs.len() + 1`,
    /// such as 3 output columns `(key, secondary, id)` with 2 sort columns).
    ///
    /// Returns `None` when `skip + fetch > MAX_TOP_K_SCAN_FETCH`,
    /// `table_partition_cols` is non-empty, `sort_exprs` is empty, any sort
    /// expression is not a simple comparable [`Column`], or Phase 1/2
    /// projection pushdown is rejected.
    #[must_use]
    pub(crate) fn try_new(
        sort_exprs: LexOrdering,
        skip: usize,
        fetch: usize,
        file_scan_config: FileScanConfig,
        vortex_source: VortexSource,
        scan_schema: SchemaRef,
        output_projection: Option<(SchemaRef, Vec<usize>)>,
    ) -> Option<Self> {
        let heap_limit = skip.checked_add(fetch)?;
        if heap_limit > MAX_TOP_K_SCAN_FETCH {
            return None;
        }
        if !file_scan_config.table_partition_cols().is_empty() {
            return None;
        }
        if sort_exprs.is_empty() {
            return None;
        }

        let has_folded_projection = output_projection.is_some();
        let (output_schema, output_col_indices) =
            if let Some((out_schema, indices)) = output_projection {
                if out_schema.fields().len() != indices.len() || indices.is_empty() {
                    return None;
                }
                for (out_pos, &scan_idx) in indices.iter().enumerate() {
                    let scan_field = scan_schema.fields().get(scan_idx)?;
                    if out_schema.field(out_pos).data_type() != scan_field.data_type() {
                        return None;
                    }
                }
                (out_schema, indices)
            } else {
                let indices = (0..scan_schema.fields().len()).collect();
                (Arc::clone(&scan_schema), indices)
            };

        // Map each sort expression to its column index in `scan_schema` and
        // deduplicate narrow Phase 1 columns.
        let mut narrow_scan_cols: Vec<usize> = Vec::with_capacity(sort_exprs.len());
        let mut narrow_types: Vec<DataType> = Vec::with_capacity(sort_exprs.len());
        let mut sort_narrow_indices: Vec<usize> = Vec::with_capacity(sort_exprs.len());
        let mut sort_options: Vec<SortOptions> = Vec::with_capacity(sort_exprs.len());
        let mut sort_scan_indices: Vec<usize> = Vec::with_capacity(sort_exprs.len());

        for se in &sort_exprs {
            let col = (se.expr.as_ref() as &dyn Any).downcast_ref::<Column>()?;
            let scan_idx = col.index();
            let field = scan_schema.fields().get(scan_idx)?;
            let dt = field.data_type();
            if !is_supported_sort_type(dt) {
                return None;
            }
            let narrow_idx = if let Some(pos) = narrow_scan_cols.iter().position(|&c| c == scan_idx)
            {
                pos
            } else {
                let pos = narrow_scan_cols.len();
                narrow_scan_cols.push(scan_idx);
                narrow_types.push(dt.clone());
                pos
            };
            sort_narrow_indices.push(narrow_idx);
            sort_options.push(se.options);
            sort_scan_indices.push(scan_idx);
        }

        let leading_field_id = scan_schema
            .fields()
            .get(sort_scan_indices[0])
            .and_then(|f| f.metadata().get("PARQUET:field_id"))
            .and_then(|raw| raw.parse::<u32>().ok());

        // Check if every projected output column is covered by a sort key (skip Phase 2!).
        let mut direct_map = Vec::with_capacity(output_col_indices.len());
        let mut can_skip_phase2 = true;
        for &scan_idx in &output_col_indices {
            if let Some(sort_pos) = sort_scan_indices.iter().position(|&s| s == scan_idx) {
                direct_map.push(sort_pos);
            } else {
                can_skip_phase2 = false;
                break;
            }
        }
        let direct_emit_map = can_skip_phase2.then_some(direct_map);

        // Build Phase 1 narrow projection: `[sort_cols..., row_index()]`.
        let mut proj_exprs: Vec<ProjectionExpr> = Vec::with_capacity(narrow_scan_cols.len() + 1);
        for &scan_idx in &narrow_scan_cols {
            let field = scan_schema.field(scan_idx);
            proj_exprs.push(ProjectionExpr::new(
                Arc::new(Column::new(field.name(), scan_idx)),
                field.name().clone(),
            ));
        }
        proj_exprs.push(ProjectionExpr::new(
            vortex_datafusion::row_index(),
            ROW_INDEX_COL_NAME,
        ));
        let narrow_proj = ProjectionExprs::from(proj_exprs);
        let phase1_file_source = vortex_source.try_pushdown_projection(&narrow_proj).ok()??;
        let phase1_source = phase1_file_source.downcast_ref::<VortexSource>()?.clone();

        let mut phase1_config = file_scan_config.clone();
        phase1_config.file_source = Arc::new(phase1_source.clone());

        // Build predicate-free Phase 2 source projected strictly to the output columns.
        let base_phase2_source = vortex_source.without_predicates();
        let (phase2_source, phase2_config, phase2_col_remap) = if has_folded_projection
            && direct_emit_map.is_none()
        {
            let mut unique_out_scan_cols: Vec<usize> = Vec::with_capacity(output_col_indices.len());
            let mut remap: Vec<usize> = Vec::with_capacity(output_col_indices.len());
            for &scan_idx in &output_col_indices {
                let pos = if let Some(existing) =
                    unique_out_scan_cols.iter().position(|&c| c == scan_idx)
                {
                    existing
                } else {
                    let p = unique_out_scan_cols.len();
                    unique_out_scan_cols.push(scan_idx);
                    p
                };
                remap.push(pos);
            }
            let p2_exprs: Vec<ProjectionExpr> = unique_out_scan_cols
                .iter()
                .map(|&scan_idx| {
                    let field = scan_schema.field(scan_idx);
                    ProjectionExpr::new(
                        Arc::new(Column::new(field.name(), scan_idx)),
                        field.name().clone(),
                    )
                })
                .collect();
            let p2_proj = ProjectionExprs::from(p2_exprs);
            let p2_file_source = base_phase2_source
                .try_pushdown_projection(&p2_proj)
                .ok()??;
            let p2_source = p2_file_source.downcast_ref::<VortexSource>()?.clone();
            let mut p2_config = file_scan_config.clone();
            p2_config.file_source = Arc::new(p2_source.clone());
            (p2_source, p2_config, Some(remap))
        } else {
            let mut p2_config = file_scan_config.clone();
            p2_config.file_source = Arc::new(base_phase2_source.clone());
            (base_phase2_source, p2_config, None)
        };

        // Preserve only the leading prefix of `sort_exprs` still present in `output_schema`.
        let output_ordering = if has_folded_projection {
            let mut remapped_sort = Vec::with_capacity(sort_exprs.len());
            for (se, &scan_idx) in sort_exprs.iter().zip(&sort_scan_indices) {
                if let Some(out_pos) = output_col_indices.iter().position(|&c| c == scan_idx) {
                    let out_name = output_schema.field(out_pos).name();
                    remapped_sort.push(PhysicalSortExpr::new(
                        Arc::new(Column::new(out_name, out_pos)),
                        se.options,
                    ));
                } else {
                    break;
                }
            }
            LexOrdering::new(remapped_sort)
        } else {
            Some(sort_exprs.clone())
        };

        let eq_props = match &output_ordering {
            Some(ord) => {
                EquivalenceProperties::new_with_orderings(Arc::clone(&output_schema), [ord.clone()])
            }
            None => EquivalenceProperties::new(Arc::clone(&output_schema)),
        };
        let properties = Arc::new(PlanProperties::new(
            eq_props,
            Partitioning::UnknownPartitioning(1),
            EmissionType::Final,
            Boundedness::Bounded,
        ));

        let spec = Arc::new(TopKScanSpec {
            file_scan_config,
            phase1_source,
            phase1_config,
            phase2_source,
            phase2_config,
            phase2_col_remap,
            output_schema,
            sort_exprs,
            output_ordering,
            sort_options: Arc::from(sort_options),
            sort_narrow_indices,
            narrow_types,
            leading_field_id,
            direct_emit_map,
            skip,
            fetch,
        });

        Some(Self {
            spec,
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: None,
        })
    }

    /// Returns the underlying [`FileScanConfig`] so `OracleQueryScanStats`
    /// captures scan telemetry identically to `DataSourceExec`.
    #[must_use]
    pub(crate) fn file_scan_config(&self) -> &FileScanConfig {
        &self.spec.file_scan_config
    }

    /// Returns `true` when all output columns are covered by the sort keys and
    /// Phase 2 late materialization is skipped completely.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn skips_phase2(&self) -> bool {
        self.spec.direct_emit_map.is_some()
    }

    /// Executes Phase 1 (parallel narrow Top-K scan with `heap_limit = skip + fetch`)
    /// and Phase 2 (late materialization of `[skip..skip + fetch]` winning rows,
    /// skipped when `fetch == 0` or `direct_emit_map` covers all projected columns).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if object-store resolution, Vortex scan
    /// execution, memory reservation, or Phase 2 batch interleaving fails.
    async fn run_top_k(
        spec: Arc<TopKScanSpec>,
        context: Arc<TaskContext>,
        metrics: ExecutionPlanMetricsSet,
    ) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
        let diag_enabled = work_diagnostics_enabled();
        let payload_rows_metric = diag_enabled
            .then(|| MetricBuilder::new(&metrics).counter(TOPK_PAYLOAD_ROWS_GATHERED_METRIC, 0));
        let granules_pruned_metric = diag_enabled
            .then(|| MetricBuilder::new(&metrics).counter(TOPK_GRANULES_PRUNED_METRIC, 0));

        // `LIMIT 0`: zero files opened, zero payload rows gathered.
        if spec.fetch == 0 {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }

        let pool = context.memory_pool();
        let attempt_cancel = crate::oracle::bindings::bindings_for_task(&context)
            .ok()
            .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()));
        crate::oracle::vortex_scan::bind_source_attempt_context(
            &spec.phase1_source,
            attempt_cancel.clone(),
            Some(Arc::clone(pool)),
        );
        crate::oracle::vortex_scan::bind_source_attempt_context(
            &spec.phase2_source,
            attempt_cancel,
            Some(Arc::clone(pool)),
        );
        let decoded_onpair_cache = context
            .session_config()
            .get_extension::<DecodedOnPairCache>();
        let object_store = context
            .runtime_env()
            .object_store(&spec.file_scan_config.object_store_url)?;

        // Deduplicate physical files across file_groups/ranges for Phase 2 and share one
        // query-scoped `ScanCache` per physical file across its Phase 1 morsels.
        let mut unique_files: Vec<PartitionedFile> = Vec::new();
        let mut file_caches: Vec<vortex::layout::scan::v2::ScanCache> = Vec::new();
        let mut path_to_idx: HashMap<String, u32> = HashMap::new();
        let mut raw_morsels: Vec<TopKMorsel> = Vec::new();
        for (group_idx, group) in spec.file_scan_config.file_groups.iter().enumerate() {
            for file in group.iter() {
                let loc = file.object_meta.location.to_string();
                let file_idx = if let Some(&idx) = path_to_idx.get(&loc) {
                    idx
                } else {
                    let idx = u32::try_from(unique_files.len()).map_err(|_| {
                        DataFusionError::Execution("file count exceeds u32".to_owned())
                    })?;
                    let mut clean = file.clone();
                    clean.range = None;
                    let _ = std::mem::take(&mut clean.extensions);
                    unique_files.push(clean);
                    file_caches.push(vortex::layout::scan::v2::ScanCache::default());
                    path_to_idx.insert(loc, idx);
                    idx
                };
                let mut morsel_file = file.clone();
                morsel_file
                    .extensions
                    .insert(file_caches[file_idx as usize].clone());
                raw_morsels.push(TopKMorsel {
                    group_idx,
                    file: morsel_file,
                    file_idx,
                    granule_stats: None,
                });
            }
        }

        if raw_morsels.is_empty() {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }

        // Option-A ZoneWalk: when the leading sort column has a known Iceberg
        // field ID and at least one unsliced part carries `PartSortEvidence`
        // with a `PreparedFileIndex`, order eligible granules by best leading
        // bound and slice each granule via `VortexAccessPlan::with_row_range`.
        let scheduled_morsels: Vec<TopKMorsel> = if let Some(leading_field_id) =
            spec.leading_field_id
            && raw_morsels.iter().any(|m| {
                m.file.range.is_none()
                    && m.file.extensions.get::<VortexAccessPlan>().is_none()
                    && m.file
                        .extensions
                        .get::<PartSortEvidence>()
                        .is_some_and(|ev| ev.prepared_index.is_some())
            }) {
            let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
            let primary_opts = spec.sort_options[0];
            let parts: Vec<PartSortEvidence> = raw_morsels
                .iter()
                .map(|m| {
                    if m.file.range.is_none()
                        && m.file.extensions.get::<VortexAccessPlan>().is_none()
                        && let Some(ev) = m.file.extensions.get::<PartSortEvidence>()
                    {
                        ev.clone()
                    } else {
                        PartSortEvidence {
                            sort_columns: Vec::new(),
                            prepared_index: None,
                        }
                    }
                })
                .collect();
            let planned =
                plan_option_a_granule_order(&parts, leading_field_id, primary_dt, primary_opts);
            let mut expanded = Vec::with_capacity(planned.len());
            for pg in planned {
                let base = &raw_morsels[pg.part_idx];
                if pg.eligible_sorted
                    && let Some((start, end)) = pg.row_range
                {
                    if start >= end {
                        continue;
                    }
                    let granule_stats = parts[pg.part_idx]
                        .prepared_index
                        .as_ref()
                        .and_then(|idx| {
                            idx.columns
                                .iter()
                                .find(|col| col.col_id == leading_field_id)
                        })
                        .and_then(|col| col.granules.get(pg.granule_idx))
                        .cloned();
                    let mut file = base.file.clone();
                    file.extensions
                        .insert(VortexAccessPlan::default().with_row_range(start..end));
                    expanded.push(TopKMorsel {
                        group_idx: base.group_idx,
                        file,
                        file_idx: base.file_idx,
                        granule_stats,
                    });
                } else {
                    expanded.push(base.clone());
                }
            }
            expanded
        } else {
            raw_morsels
        };

        if scheduled_morsels.is_empty() {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }

        let morsels: Vec<std::sync::Mutex<Option<TopKMorsel>>> = scheduled_morsels
            .into_iter()
            .map(|m| std::sync::Mutex::new(Some(m)))
            .collect();

        let worker_count = context
            .session_config()
            .target_partitions()
            .max(1)
            .min(morsels.len());
        let morsels = Arc::new(morsels);
        let cursor = Arc::new(AtomicUsize::new(0));
        let shared_worst_primary: Arc<std::sync::Mutex<Option<SortVal>>> =
            Arc::new(std::sync::Mutex::new(None));
        let needed_cols: Arc<[usize]> =
            Arc::from((0..=spec.narrow_types.len()).collect::<Vec<_>>());

        // Structured cancellation: dropping `join_set` on early error or query
        // cancellation immediately aborts all sibling Phase 1 workers.
        let mut join_set = tokio::task::JoinSet::new();
        for _ in 0..worker_count {
            let spec_w = Arc::clone(&spec);
            let morsels_w = Arc::clone(&morsels);
            let cursor_w = Arc::clone(&cursor);
            let store_w = Arc::clone(&object_store);
            let needed_w = Arc::clone(&needed_cols);
            let pool_w = Arc::clone(pool);
            let cache_w = decoded_onpair_cache.clone();
            let worst_w = Arc::clone(&shared_worst_primary);
            let pruned_w = granules_pruned_metric.clone();
            join_set.spawn(async move {
                run_phase1_worker(
                    spec_w, morsels_w, cursor_w, store_w, needed_w, pool_w, cache_w, worst_w,
                    pruned_w,
                )
                .await
            });
        }

        // Merge per-worker bounded heaps into one global Top-K heap sized to `skip + fetch`.
        let heap_limit = spec.heap_limit();
        let mut global_res = FusedReservation::new("VortexTopKScanExec[global_heap]", pool);
        let initial_global_backing = heap_limit
            .saturating_add(1)
            .saturating_mul(std::mem::size_of::<HeapEntry>());
        global_res.sync_exact(initial_global_backing)?;
        let mut global_heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(heap_limit + 1);
        let mut global_bytes = 0usize;

        while let Some(joined) = join_set.join_next().await {
            let (worker_entries, worker_res) = joined.map_err(|e| {
                DataFusionError::Execution(format!("top-k worker join error: {e}"))
            })??;
            for entry in worker_entries {
                if global_heap.len() < heap_limit {
                    let next_bytes = global_bytes.saturating_add(entry.heap_bytes());
                    let next_total = next_bytes.saturating_add(
                        global_heap
                            .capacity()
                            .saturating_mul(std::mem::size_of::<HeapEntry>()),
                    );
                    global_res.sync(next_total)?;
                    global_bytes = next_bytes;
                    global_heap.push(entry);
                } else if let Some(worst) = global_heap.peek()
                    && entry.cmp_order(worst) == Ordering::Less
                {
                    let next_bytes = global_bytes
                        .saturating_sub(worst.heap_bytes())
                        .saturating_add(entry.heap_bytes());
                    let next_total = next_bytes.saturating_add(
                        global_heap
                            .capacity()
                            .saturating_mul(std::mem::size_of::<HeapEntry>()),
                    );
                    global_res.sync(next_total)?;
                    let _ = global_heap.pop().expect("non-empty heap");
                    global_bytes = next_bytes;
                    global_heap.push(entry);
                }
            }
            drop(worker_res);
            let global_total = global_bytes.saturating_add(
                global_heap
                    .capacity()
                    .saturating_mul(std::mem::size_of::<HeapEntry>()),
            );
            global_res.sync(global_total)?;
        }

        let all_winners = global_heap.into_sorted_vec();
        let winners_total = global_bytes.saturating_add(
            all_winners
                .capacity()
                .saturating_mul(std::mem::size_of::<HeapEntry>()),
        );
        global_res.sync_exact(winners_total)?;

        if all_winners.len() <= spec.skip {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }
        let winners = &all_winners[spec.skip..];
        if winners.is_empty() {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }

        // Skip Phase 2 when projected_cols ⊆ sort_cols!
        if let Some(direct_map) = &spec.direct_emit_map {
            let mut emit_res = FusedReservation::new("VortexTopKScanExec[direct_emit]", pool);
            let est_bytes = estimate_direct_emit_bytes(winners, direct_map, &spec.output_schema);
            emit_res.sync_exact(est_bytes)?;
            let batch = emit_direct_from_winners(winners, direct_map, &spec.output_schema)?;
            emit_res.sync_exact(batch.get_array_memory_size())?;
            drop(all_winners);
            drop(global_res);
            return Ok((batch, Some(emit_res)));
        }

        // Phase 2: fetch ONLY the `<= fetch` winning rows in `[skip..skip + fetch]`
        // (and ONLY projected output columns) from each touched physical file.
        let winners_len = winners.len();
        let mut by_file: HashMap<u32, Vec<(u64, usize)>> = HashMap::new();
        for (rank_pos, entry) in winners.iter().enumerate() {
            by_file
                .entry(entry.file_idx)
                .or_default()
                .push((entry.row_idx, rank_pos));
        }
        drop(all_winners);
        drop(global_res);

        let opener = spec.phase2_source.create_file_opener(
            Arc::clone(&object_store),
            &spec.phase2_config,
            0,
        )?;

        let mut phase2_res = FusedReservation::new("VortexTopKScanExec[phase2_fetch]", pool);
        let mut fetched_batches: Vec<RecordBatch> = Vec::with_capacity(by_file.len());
        let mut interleave_idx: Vec<(usize, usize)> = vec![(0, 0); winners_len];
        let mut retained_bytes = interleave_idx
            .capacity()
            .saturating_mul(size_of::<(usize, usize)>());
        phase2_res.sync_exact(retained_bytes)?;

        let mut total_payload_rows_gathered = 0usize;
        for (file_idx, mut row_ranks) in by_file {
            row_ranks.sort_unstable_by_key(|&(row_idx, _)| row_idx);
            let sorted_indices: Vec<u64> = row_ranks.iter().map(|&(r, _)| r).collect();
            let strict = StrictSortedBuffer::try_new(Buffer::from(sorted_indices))
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let selection = Selection::IncludeByIndex(strict);
            let mut file = unique_files[file_idx as usize].clone();
            file.range = None;
            let _ = std::mem::take(&mut file.extensions);
            let file = file.with_extension(VortexAccessPlan::default().with_selection(selection));

            let mut stream = opener.open(file)?.await?;
            let mut file_batches: Vec<RecordBatch> = Vec::new();
            let mut file_batches_bytes = 0usize;
            while let Some(batch) = stream.next().await {
                let b = batch?;
                if b.num_rows() > 0 {
                    file_batches_bytes =
                        file_batches_bytes.saturating_add(b.get_array_memory_size());
                    phase2_res.sync_exact(retained_bytes.saturating_add(file_batches_bytes))?;
                    file_batches.push(b);
                }
            }
            let combined = if file_batches.len() == 1 {
                file_batches.pop().expect("single batch")
            } else if let Some(first) = file_batches.first() {
                phase2_res.sync_exact(
                    retained_bytes.saturating_add(file_batches_bytes.saturating_mul(2)),
                )?;
                let batch_schema = first.schema();
                concat_batches(&batch_schema, &file_batches)?
            } else {
                return Err(DataFusionError::Execution(format!(
                    "VortexTopKScanExec Phase 2 row count mismatch: expected {}, got 0",
                    row_ranks.len()
                )));
            };
            drop(file_batches);
            retained_bytes = retained_bytes.saturating_add(combined.get_array_memory_size());
            phase2_res.sync_exact(retained_bytes)?;

            if combined.num_rows() != row_ranks.len() {
                return Err(DataFusionError::Execution(format!(
                    "VortexTopKScanExec Phase 2 row count mismatch: expected {}, got {}",
                    row_ranks.len(),
                    combined.num_rows()
                )));
            }
            total_payload_rows_gathered =
                total_payload_rows_gathered.saturating_add(combined.num_rows());
            let batch_idx = fetched_batches.len();
            for (local_row, &(_, rank_pos)) in row_ranks.iter().enumerate() {
                interleave_idx[rank_pos] = (batch_idx, local_row);
            }
            fetched_batches.push(combined);
        }

        if let Some(counter) = payload_rows_metric {
            counter.add(total_payload_rows_gathered);
        }

        // Pre-charge peak memory for interleaved output alongside `fetched_batches`.
        phase2_res.sync_exact(retained_bytes.saturating_mul(2))?;
        let batch_refs: Vec<&RecordBatch> = fetched_batches.iter().collect();
        let interleaved = interleave_record_batch(&batch_refs, &interleave_idx)?;
        drop(fetched_batches);
        let result = if let Some(remap) = &spec.phase2_col_remap {
            let cols: Vec<ArrayRef> = remap
                .iter()
                .map(|&idx| Arc::clone(interleaved.column(idx)))
                .collect();
            RecordBatch::try_new(Arc::clone(&spec.output_schema), cols)
                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?
        } else {
            interleaved
        };
        phase2_res.sync_exact(result.get_array_memory_size())?;
        Ok((result, Some(phase2_res)))
    }
}

/// Estimates Arrow output buffer bytes for direct emission from `winners`
/// before allocating the builders.
fn estimate_direct_emit_bytes(
    winners: &[HeapEntry],
    direct_map: &[usize],
    output_schema: &SchemaRef,
) -> usize {
    let n = winners.len();
    let mut total = 0usize;
    for (col_idx, &sort_pos) in direct_map.iter().enumerate() {
        let dt = output_schema.field(col_idx).data_type();
        let col_bytes = match dt {
            DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView => {
                let data_bytes: usize = winners
                    .iter()
                    .map(|w| match &w.keys[sort_pos] {
                        SortVal::Bytes(b) => b.len(),
                        _ => 0,
                    })
                    .sum();
                data_bytes.saturating_add(n.saturating_mul(16))
            }
            _ => n.saturating_mul(8).saturating_add(n.div_ceil(8)),
        };
        total = total.saturating_add(col_bytes);
    }
    total
}

/// Tightens `shared_worst_primary` monotonically with `local_worst` under
/// `primary_opts` once a worker's heap has reached `heap_limit`.
fn tighten_shared_worst_primary(
    shared: &std::sync::Mutex<Option<SortVal>>,
    local_worst: &SortVal,
    primary_opts: SortOptions,
) {
    if let Ok(mut guard) = shared.lock() {
        let should_replace = match guard.as_ref() {
            None => true,
            Some(prev) => local_worst.cmp_with(prev, primary_opts) == Ordering::Less,
        };
        if should_replace {
            *guard = Some(local_worst.clone());
        }
    }
}

/// Checks whether a morsel carrying per-granule [`GranuleStats`] or per-part
/// [`PartSortEvidence`] can be pruned against the tightest active worst
/// primary key without opening the file/granule.
fn can_prune_morsel_by_bounds(
    morsel: &TopKMorsel,
    spec: &TopKScanSpec,
    heap: &BinaryHeap<HeapEntry>,
    shared_worst_primary: &std::sync::Mutex<Option<SortVal>>,
) -> bool {
    let primary_dt = &spec.narrow_types[spec.sort_narrow_indices[0]];
    let primary_opts = spec.sort_options[0];
    let local_worst = (heap.len() >= spec.heap_limit())
        .then(|| heap.peek().map(|w| w.keys[0].clone()))
        .flatten();
    let shared_worst = shared_worst_primary.lock().ok().and_then(|g| g.clone());
    let worst_primary = match (local_worst, shared_worst) {
        (Some(l), Some(s)) => {
            if l.cmp_with(&s, primary_opts) == Ordering::Less {
                l
            } else {
                s
            }
        }
        (Some(l), None) => l,
        (None, Some(s)) => s,
        (None, None) => return false,
    };

    if let Some(granule) = &morsel.granule_stats {
        return can_prune_granule(granule, primary_dt, &worst_primary, primary_opts);
    }
    let Some(leading_field_id) = spec.leading_field_id else {
        return false;
    };
    let Some(evidence) = morsel.file.extensions.get::<PartSortEvidence>() else {
        return false;
    };
    let Some(index) = &evidence.prepared_index else {
        return false;
    };
    let Some(col_stats) = index
        .columns
        .iter()
        .find(|col| col.col_id == leading_field_id)
    else {
        return false;
    };
    can_prune_granule(
        &col_stats.file_stats,
        primary_dt,
        &worst_primary,
        primary_opts,
    )
}

/// Executes one Phase 1 work-stealing worker, returning its bounded Top-K
/// candidate entries and retained [`FusedReservation`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if opening or decoding a Vortex scan batch
/// fails or if reserving worker heap memory exceeds the pool limit.
#[expect(
    clippy::too_many_arguments,
    reason = "Phase 1 worker receives shared query-scoped handles"
)]
async fn run_phase1_worker(
    spec: Arc<TopKScanSpec>,
    morsels: Arc<Vec<std::sync::Mutex<Option<TopKMorsel>>>>,
    cursor: Arc<AtomicUsize>,
    object_store: Arc<dyn object_store::ObjectStore>,
    needed_cols: Arc<[usize]>,
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    decoded_onpair_cache: Option<Arc<DecodedOnPairCache>>,
    shared_worst_primary: Arc<std::sync::Mutex<Option<SortVal>>>,
    granules_pruned_metric: Option<datafusion::physical_plan::metrics::Count>,
) -> DataFusionResult<(Vec<HeapEntry>, FusedReservation)> {
    let heap_limit = spec.heap_limit();
    let mut ctx = spec.phase1_source.vortex_session().create_execution_ctx();
    let shared_dicts =
        SharedBorrowedDictRegistry::with_onpair_cache(&pool, false, decoded_onpair_cache);
    let mut dict_cache = DictValuesCache::default();
    let mut local_dicts = Vec::new();
    let mut arena = StrArena::new();
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let mut tracked = FusedReservation::new("VortexTopKScanExec[phase1_worker]", &pool);
    let initial_worker_backing = heap_limit
        .saturating_add(1)
        .saturating_mul(std::mem::size_of::<HeapEntry>());
    tracked.sync_exact(initial_worker_backing)?;
    let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::with_capacity(heap_limit + 1);
    let mut heap_bytes = 0usize;

    loop {
        let idx = cursor.fetch_add(1, AtomicOrdering::Relaxed);
        let Some(slot) = morsels.get(idx) else {
            break;
        };
        let Some(morsel) = slot
            .lock()
            .map_err(|_| DataFusionError::Execution("top-k morsel slot lock poisoned".to_owned()))?
            .take()
        else {
            continue;
        };
        if can_prune_morsel_by_bounds(&morsel, &spec, &heap, &shared_worst_primary) {
            if let Some(counter) = &granules_pruned_metric {
                counter.add(1);
            }
            continue;
        }
        let open_fut = spec.phase1_source.open_scan_batches(
            Arc::clone(&object_store),
            &spec.phase1_config,
            morsel.group_idx,
            morsel.file.clone(),
        )?;
        let mut stream = open_fut.await?;
        while let Some(item) = stream.next().await {
            let batch = item?;
            let segs = peel_scan_batch(batch, &needed_cols, &mut ctx)?;
            for seg in &segs {
                if seg.len == 0 {
                    continue;
                }
                let row_idx_col = seg.columns.last().expect("row_index column present");
                let row_indices = extract_row_indices(row_idx_col, seg.len, &mut ctx)?;
                let mut scratch = WorkerScratch {
                    dict_cache: &mut dict_cache,
                    shared_dicts: &shared_dicts,
                    shared_eval: None,
                    local_dicts: &mut local_dicts,
                    arena: &mut arena,
                    hasher: &hasher,
                    ctx: &mut ctx,
                };

                ingest_general_segment(
                    seg,
                    &row_indices,
                    morsel.file_idx,
                    &spec,
                    &mut heap,
                    &mut heap_bytes,
                    &mut tracked,
                    &mut scratch,
                )?;
                let total_bytes = heap_bytes
                    .saturating_add(
                        heap.capacity()
                            .saturating_mul(std::mem::size_of::<HeapEntry>()),
                    )
                    .saturating_add(arena.allocated_bytes())
                    .saturating_add(dict_cache.allocated_bytes());
                tracked.sync(total_bytes)?;
                if heap.len() >= heap_limit
                    && let Some(worst) = heap.peek()
                {
                    tighten_shared_worst_primary(
                        &shared_worst_primary,
                        &worst.keys[0],
                        spec.sort_options[0],
                    );
                }
            }
        }
    }

    dict_cache.clear();
    drop(arena);
    let entries = heap.into_vec();
    let retained_bytes = heap_bytes.saturating_add(
        entries
            .capacity()
            .saturating_mul(std::mem::size_of::<HeapEntry>()),
    );
    tracked.sync_exact(retained_bytes)?;
    Ok((entries, tracked))
}

/// General multi-column / primitive / string segment ingestion.
///
/// Iterates over every row occurrence (counting dictionary occurrences, never
/// deduplicating dictionary codes) and compares the primary sort key against
/// `heap.peek()` using a zero-allocation borrowed comparison FIRST so
/// [`read_sort_val`] and tie-break columns are read ONLY when a row beats or
/// ties the current Top-K threshold. Candidate key buffers are admitted
/// against `tracked` BEFORE allocation.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading or decoding a sort-key value fails
/// or if memory reservation hits the pool limit.
#[expect(
    clippy::too_many_arguments,
    reason = "segment ingestion updates bounded heap and reservation together"
)]
fn ingest_general_segment(
    seg: &DecodedSegment,
    row_indices: &[u64],
    file_idx: u32,
    spec: &TopKScanSpec,
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    tracked: &mut FusedReservation,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<()> {
    let heap_limit = spec.heap_limit();
    let primary_narrow = spec.sort_narrow_indices[0];
    let primary_dt = &spec.narrow_types[primary_narrow];
    let primary_opts = spec.sort_options[0];
    let num_sort_cols = spec.sort_options.len();
    let fixed_keys_bytes = num_sort_cols.saturating_mul(std::mem::size_of::<SortVal>());

    for (r, &row_idx) in row_indices.iter().enumerate() {
        if heap.len() >= heap_limit
            && let Some(worst) = heap.peek()
        {
            let ord = cmp_col_row_against_sort_val(
                &seg.columns[primary_narrow],
                primary_dt,
                r,
                &worst.keys[0],
                primary_opts,
                scratch,
            )?;
            if ord == Ordering::Greater {
                continue;
            }
            if ord == Ordering::Equal
                && num_sort_cols == 1
                && (file_idx, row_idx) >= (worst.file_idx, worst.row_idx)
            {
                continue;
            }
        }
        let base_bytes = heap_bytes
            .saturating_add(
                heap.capacity()
                    .saturating_mul(std::mem::size_of::<HeapEntry>()),
            )
            .saturating_add(scratch.arena.allocated_bytes())
            .saturating_add(scratch.dict_cache.allocated_bytes());
        let mut pending_bytes = fixed_keys_bytes;
        tracked.sync(base_bytes.saturating_add(pending_bytes))?;
        let mut keys = Vec::with_capacity(num_sort_cols);
        for s_idx in 0..num_sort_cols {
            let ni = spec.sort_narrow_indices[s_idx];
            let dt = &spec.narrow_types[ni];
            let val = read_sort_val(
                &seg.columns[ni],
                dt,
                r,
                scratch,
                tracked,
                base_bytes.saturating_add(pending_bytes),
            )?;
            pending_bytes = pending_bytes.saturating_add(val.heap_bytes());
            keys.push(val);
        }
        let candidate = HeapEntry {
            keys,
            options: Arc::clone(&spec.sort_options),
            file_idx,
            row_idx,
        };
        push_bounded_heap(heap, heap_bytes, candidate, heap_limit);
    }
    Ok(())
}

/// Compares an optional borrowed row value against a stored [`SortVal`] under
/// SQL `SortOptions` (`descending`, `nulls_first`).
#[inline]
fn cmp_opt_against_sort_val<T>(
    row_val: Option<T>,
    other: &SortVal,
    opts: SortOptions,
    cmp_non_null: impl FnOnce(T, &SortVal) -> Ordering,
) -> Ordering {
    match (row_val, other) {
        (None, SortVal::Null) => Ordering::Equal,
        (None, _) => {
            if opts.nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Some(_), SortVal::Null) => {
            if opts.nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (Some(v), other) => {
            let raw = cmp_non_null(v, other);
            if opts.descending { raw.reverse() } else { raw }
        }
    }
}

/// Compares a single row value in `col` against `other` under `opts` without
/// allocating owned [`SortVal::Bytes`] buffers.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails or `dt` is unsupported.
#[inline]
fn cmp_col_row_against_sort_val(
    col: &VortexColumn,
    dt: &DataType,
    row: usize,
    other: &SortVal,
    opts: SortOptions,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<Ordering> {
    match dt {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Date32
        | DataType::Date64
        | DataType::Timestamp(_, _) => {
            let val = read_i64_col_row(col, row, scratch.dict_cache, scratch.ctx)?;
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::I64(y) => x.cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            let val = read_u64_col_row(col, row, scratch.dict_cache, scratch.ctx)?;
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::U64(y) => x.cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::Float32 | DataType::Float64 => {
            let val = read_f64_col_row(col, row, scratch.dict_cache, scratch.ctx)?;
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::F64(y) => x.total_cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::Boolean => {
            let val = if col_is_valid_row(col, row, scratch)? {
                match col {
                    VortexColumn::ArrowFallback { array, offset, .. } => {
                        let b = array
                            .as_any()
                            .downcast_ref::<arrow::array::BooleanArray>()
                            .ok_or_else(|| {
                                DataFusionError::Execution("expected BooleanArray".to_owned())
                            })?;
                        Some(b.value(*offset + row))
                    }
                    VortexColumn::Constant { scalar, .. } => {
                        scalar.as_bool_opt().and_then(|b| b.value())
                    }
                    _ => {
                        return Err(DataFusionError::Execution(
                            "unsupported Boolean column representation in VortexTopKScanExec"
                                .to_owned(),
                        ));
                    }
                }
            } else {
                None
            };
            Ok(cmp_opt_against_sort_val(val, other, opts, |x, o| match o {
                SortVal::Bool(y) => x.cmp(y),
                _ => Ordering::Equal,
            }))
        }
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => match col {
            VortexColumn::ArrowFallback { array, offset, .. } => {
                let opt = read_arrow_bytes(array.as_ref(), *offset + row);
                Ok(cmp_opt_against_sort_val(opt, other, opts, |x, o| match o {
                    SortVal::Bytes(y) => x.cmp(y.as_slice()),
                    _ => Ordering::Equal,
                }))
            }
            VortexColumn::Constant { scalar, .. } => {
                let ord = if scalar.is_null() {
                    cmp_opt_against_sort_val::<&[u8]>(None, other, opts, |_, _| Ordering::Equal)
                } else if let Some(s) = scalar.as_utf8_opt().and_then(|u| u.value()) {
                    cmp_opt_against_sort_val(Some(s.as_bytes()), other, opts, |x, o| match o {
                        SortVal::Bytes(y) => x.cmp(y.as_slice()),
                        _ => Ordering::Equal,
                    })
                } else if let Some(b) = scalar.as_binary_opt().and_then(|b| b.value()) {
                    cmp_opt_against_sort_val(Some(b.as_slice()), other, opts, |x, o| match o {
                        SortVal::Bytes(y) => x.cmp(y.as_slice()),
                        _ => Ordering::Equal,
                    })
                } else {
                    cmp_opt_against_sort_val::<&[u8]>(None, other, opts, |_, _| Ordering::Equal)
                };
                Ok(ord)
            }
            _ => {
                let (gs, _) = read_str_col_row(col, row, scratch)?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                Ok(store.with_bytes(gs, |opt| {
                    cmp_opt_against_sort_val(opt, other, opts, |x, o| match o {
                        SortVal::Bytes(y) => x.cmp(y.as_slice()),
                        _ => Ordering::Equal,
                    })
                }))
            }
        },
        other => Err(DataFusionError::Execution(format!(
            "unsupported sort key data type in VortexTopKScanExec: {other:?}"
        ))),
    }
}

/// Pushes `candidate` into bounded max-heap `heap` (`len <= heap_limit`), updating `heap_bytes`.
#[inline]
fn push_bounded_heap(
    heap: &mut BinaryHeap<HeapEntry>,
    heap_bytes: &mut usize,
    candidate: HeapEntry,
    heap_limit: usize,
) {
    if heap.len() < heap_limit {
        *heap_bytes = heap_bytes.saturating_add(candidate.heap_bytes());
        heap.push(candidate);
    } else if let Some(worst) = heap.peek()
        && candidate.cmp_order(worst) == Ordering::Less
    {
        let evicted = heap.pop().expect("non-empty heap");
        *heap_bytes = heap_bytes
            .saturating_sub(evicted.heap_bytes())
            .saturating_add(candidate.heap_bytes());
        heap.push(candidate);
    }
}

/// Extracts the non-null `u64` physical row indices from the synthetic `#row_idx` column.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading a row index fails or produces `NULL`.
fn extract_row_indices(
    col: &VortexColumn,
    len: usize,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<Vec<u64>> {
    match col {
        VortexColumn::Primitive { array, offset, .. }
            if array.ptype() == vortex::dtype::PType::U64 =>
        {
            Ok(array.as_slice::<u64>()[*offset..*offset + len].to_vec())
        }
        VortexColumn::PackedPrimitive { .. } => {
            let mut out = Vec::with_capacity(len);
            let mut valid = Vec::new();
            let mut dummy_cache = DictValuesCache::default();
            let has_nulls =
                resolve_u64_segment(col, len, &mut dummy_cache, ctx, &mut out, &mut valid)?;
            if has_nulls {
                return Err(DataFusionError::Execution(
                    "row_index() produced NULL".to_owned(),
                ));
            }
            Ok(out)
        }
        _ => {
            let mut out = Vec::with_capacity(len);
            let mut dummy_cache = DictValuesCache::default();
            for r in 0..len {
                let v = read_u64_col_row(col, r, &mut dummy_cache, ctx)?.ok_or_else(|| {
                    DataFusionError::Execution("row_index() produced NULL".to_owned())
                })?;
                out.push(v);
            }
            Ok(out)
        }
    }
}

/// Reads a single row value from `col` as a [`SortVal`], admitting any owned
/// byte-buffer allocation against `tracked` BEFORE allocating.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if dictionary decoding fails, `dt` is
/// unsupported, or memory reservation hits the pool limit.
fn read_sort_val(
    col: &VortexColumn,
    dt: &DataType,
    row: usize,
    scratch: &mut WorkerScratch<'_>,
    tracked: &mut FusedReservation,
    base_bytes: usize,
) -> DataFusionResult<SortVal> {
    match dt {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Date32
        | DataType::Date64
        | DataType::Timestamp(_, _) => {
            Ok(read_i64_col_row(col, row, scratch.dict_cache, scratch.ctx)?
                .map_or(SortVal::Null, SortVal::I64))
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            Ok(read_u64_col_row(col, row, scratch.dict_cache, scratch.ctx)?
                .map_or(SortVal::Null, SortVal::U64))
        }
        DataType::Float32 | DataType::Float64 => {
            Ok(read_f64_col_row(col, row, scratch.dict_cache, scratch.ctx)?
                .map_or(SortVal::Null, SortVal::F64))
        }
        DataType::Boolean => {
            if !col_is_valid_row(col, row, scratch)? {
                return Ok(SortVal::Null);
            }
            match col {
                VortexColumn::ArrowFallback { array, offset, .. } => {
                    let b = array
                        .as_any()
                        .downcast_ref::<arrow::array::BooleanArray>()
                        .ok_or_else(|| {
                            DataFusionError::Execution("expected BooleanArray".to_owned())
                        })?;
                    Ok(SortVal::Bool(b.value(*offset + row)))
                }
                VortexColumn::Constant { scalar, .. } => Ok(scalar
                    .as_bool_opt()
                    .and_then(|b| b.value())
                    .map_or(SortVal::Null, SortVal::Bool)),
                _ => Err(DataFusionError::Execution(
                    "unsupported Boolean column representation in VortexTopKScanExec".to_owned(),
                )),
            }
        }
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => {
            let (gs, _) = read_str_col_row(col, row, scratch)?;
            let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
            let byte_len = store.with_bytes(gs, |opt| opt.map_or(0, <[u8]>::len));
            if byte_len > 0 {
                tracked.sync(base_bytes.saturating_add(byte_len))?;
            }
            Ok(store.with_bytes(gs, |opt| {
                opt.map_or(SortVal::Null, |b| SortVal::Bytes(b.to_vec()))
            }))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported sort key data type in VortexTopKScanExec: {other:?}"
        ))),
    }
}

/// Emits the final sorted [`RecordBatch`] directly from Phase 1 winners when
/// `projected_cols ⊆ sort_cols` (skipping Phase 2 completely).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if UTF-8 validation or `RecordBatch` construction fails.
fn emit_direct_from_winners(
    winners: &[HeapEntry],
    direct_map: &[usize],
    output_schema: &SchemaRef,
) -> DataFusionResult<RecordBatch> {
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(output_schema.fields().len());
    for (col_idx, &sort_pos) in direct_map.iter().enumerate() {
        let dt = output_schema.field(col_idx).data_type();
        columns.push(build_array_from_sort_vals(winners, sort_pos, dt)?);
    }
    RecordBatch::try_new(Arc::clone(output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Builds one Arrow column array from `winners[..].keys[sort_pos]`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if a UTF-8 sort value is invalid or `dt` is unsupported.
fn build_array_from_sort_vals(
    winners: &[HeapEntry],
    sort_pos: usize,
    dt: &DataType,
) -> DataFusionResult<ArrayRef> {
    let n = winners.len();
    macro_rules! emit_i64 {
        ($builder:expr, $conv:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::I64(v) => b.append_value($conv(*v)),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! emit_u64 {
        ($builder:expr, $conv:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::U64(v) => b.append_value($conv(*v)),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! emit_utf8 {
        ($builder:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::Bytes(bytes) => {
                        let s = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 sort value: {e}"))
                        })?;
                        b.append_value(s);
                    }
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    macro_rules! emit_bin {
        ($builder:expr) => {{
            let mut b = $builder;
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::Bytes(bytes) => b.append_value(bytes),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    match dt {
        DataType::Int8 => emit_i64!(Int8Builder::with_capacity(n), |v| i8::try_from(v)
            .unwrap_or(0)),
        DataType::Int16 => emit_i64!(Int16Builder::with_capacity(n), |v| i16::try_from(v)
            .unwrap_or(0)),
        DataType::Int32 => emit_i64!(Int32Builder::with_capacity(n), |v| i32::try_from(v)
            .unwrap_or(0)),
        DataType::Int64 => emit_i64!(Int64Builder::with_capacity(n), |v| v),
        DataType::Date32 => emit_i64!(Date32Builder::with_capacity(n), |v| i32::try_from(v)
            .unwrap_or(0)),
        DataType::Date64 => emit_i64!(Date64Builder::with_capacity(n), |v| v),
        DataType::UInt8 => emit_u64!(UInt8Builder::with_capacity(n), |v| u8::try_from(v)
            .unwrap_or(0)),
        DataType::UInt16 => emit_u64!(UInt16Builder::with_capacity(n), |v| u16::try_from(v)
            .unwrap_or(0)),
        DataType::UInt32 => emit_u64!(UInt32Builder::with_capacity(n), |v| u32::try_from(v)
            .unwrap_or(0)),
        DataType::UInt64 => emit_u64!(UInt64Builder::with_capacity(n), |v| v),
        DataType::Float32 => {
            let mut b = Float32Builder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::F64(v) => b.append_option(num_traits::ToPrimitive::to_f32(v)),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Float64 => {
            let mut b = Float64Builder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::F64(v) => b.append_value(*v),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Boolean => {
            let mut b = BooleanBuilder::with_capacity(n);
            for w in winners {
                match &w.keys[sort_pos] {
                    SortVal::Bool(v) => b.append_value(*v),
                    _ => b.append_null(),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Timestamp(TimeUnit::Second, tz) => {
            emit_i64!(
                TimestampSecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Timestamp(TimeUnit::Millisecond, tz) => {
            emit_i64!(
                TimestampMillisecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Timestamp(TimeUnit::Microsecond, tz) => {
            emit_i64!(
                TimestampMicrosecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => {
            emit_i64!(
                TimestampNanosecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
                |v| v
            )
        }
        DataType::Utf8 => emit_utf8!(StringBuilder::with_capacity(n, n * 16)),
        DataType::LargeUtf8 => emit_utf8!(LargeStringBuilder::with_capacity(n, n * 16)),
        DataType::Utf8View => emit_utf8!(StringViewBuilder::with_capacity(n)),
        DataType::Binary => emit_bin!(BinaryBuilder::with_capacity(n, n * 16)),
        DataType::LargeBinary => emit_bin!(LargeBinaryBuilder::with_capacity(n, n * 16)),
        DataType::BinaryView => emit_bin!(BinaryViewBuilder::with_capacity(n)),
        other => Err(DataFusionError::Execution(format!(
            "unsupported direct-emit sort data type: {other:?}"
        ))),
    }
}

impl Debug for VortexTopKScanExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VortexTopKScanExec")
            .field("skip", &self.spec.skip)
            .field("fetch", &self.spec.fetch)
            .field("sort_exprs", &self.spec.sort_exprs)
            .field("skip_phase2", &self.spec.direct_emit_map.is_some())
            .finish_non_exhaustive()
    }
}

impl DisplayAs for VortexTopKScanExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "VortexTopKScanExec: skip={}, fetch={}, sort=[{}], skip_phase2={}",
            self.spec.skip,
            self.spec.fetch,
            self.spec.sort_exprs,
            self.spec.direct_emit_map.is_some()
        )
    }
}

impl Display for VortexTopKScanExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.fmt_as(DisplayFormatType::Default, f)
    }
}

impl ExecutionPlan for VortexTopKScanExec {
    fn name(&self) -> &'static str {
        "VortexTopKScanExec"
    }

    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.spec.output_schema)
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        self.metric_topology_child.as_ref().into_iter().collect()
    }

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    fn apply_expressions(
        &self,
        f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> DataFusionResult<TreeNodeRecursion>,
    ) -> DataFusionResult<TreeNodeRecursion> {
        if let Some(ord) = &self.spec.output_ordering {
            for se in ord {
                if f(&se.expr)? == TreeNodeRecursion::Stop {
                    return Ok(TreeNodeRecursion::Stop);
                }
            }
        }
        Ok(TreeNodeRecursion::Continue)
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let metric_topology_child = match (self.metric_topology_child.is_some(), children.len()) {
            (false, 0) => None,
            (true, 1) => Some(children.into_iter().next().expect("length checked to be 1")),
            (expected_child, actual) => {
                let expected = usize::from(expected_child);
                return Err(DataFusionError::Plan(format!(
                    "VortexTopKScanExec expects {expected} children, got {actual}"
                )));
            }
        };
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child,
        }))
    }

    fn reset_state(self: Arc<Self>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
        }))
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DataFusionResult<SendableRecordBatchStream> {
        enum TopKStreamState {
            Pending {
                spec: Arc<TopKScanSpec>,
                context: Arc<TaskContext>,
                metrics: ExecutionPlanMetricsSet,
            },
            Emitted {
                reservation: Option<FusedReservation>,
            },
        }
        let partition_count = self.properties.partitioning.partition_count();
        if partition >= partition_count {
            return Err(DataFusionError::Execution(format!(
                "VortexTopKScanExec partition {partition} out of bounds for {partition_count} partitions"
            )));
        }
        let schema = Arc::clone(&self.spec.output_schema);
        if partition > 0 {
            let empty = RecordBatch::new_empty(Arc::clone(&schema));
            return Ok(Box::pin(RecordBatchStreamAdapter::new(
                schema,
                futures_util::stream::once(async move { Ok(empty) }),
            )));
        }
        let init = TopKStreamState::Pending {
            spec: Arc::clone(&self.spec),
            context,
            metrics: self.metrics.clone(),
        };
        let stream = futures_util::stream::unfold(init, |state| async move {
            match state {
                TopKStreamState::Pending {
                    spec,
                    context,
                    metrics,
                } => match Self::run_top_k(spec, context, metrics).await {
                    Ok((batch, reservation)) => {
                        Some((Ok(batch), TopKStreamState::Emitted { reservation }))
                    }
                    Err(err) => Some((Err(err), TopKStreamState::Emitted { reservation: None })),
                },
                TopKStreamState::Emitted { reservation } => {
                    drop(reservation);
                    None
                }
            }
        });
        Ok(Box::pin(RecordBatchStreamAdapter::new(schema, stream)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{Field, Schema};
    use datafusion::datasource::memory::DataSourceExec;
    use datafusion::physical_plan::collect;
    use datafusion::physical_plan::metrics::MetricValue;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex_datafusion::VortexFormat;

    use crate::storage::file_cache::PreparedColumnStats;

    fn make_granule(
        row_range: (u64, u64),
        min: Option<StatScalar>,
        max: Option<StatScalar>,
        non_null: Option<u32>,
        null_count: Option<u32>,
        exact: bool,
    ) -> GranuleStats {
        GranuleStats {
            row_range,
            min,
            max,
            non_null,
            null_count,
            nan_count: Some(0),
            sum_i128: None,
            sum_overflow: false,
            dict_code_range: None,
            exact,
        }
    }

    fn find_scan(plan: &Arc<dyn ExecutionPlan>) -> Option<(FileScanConfig, VortexSource)> {
        if let Some(dse) = plan.downcast_ref::<DataSourceExec>()
            && let Some(fsc) = dse.data_source().downcast_ref::<FileScanConfig>()
            && let Some(vs) = fsc.file_source().downcast_ref::<VortexSource>()
        {
            return Some((fsc.clone(), vs.clone()));
        }
        for child in plan.children() {
            if let Some(found) = find_scan(child) {
                return Some(found);
            }
        }
        None
    }

    /// Writes `batches` to separate Vortex files in an in-memory object store
    /// and returns a `SessionContext` with table `t` registered plus its
    /// underlying `(FileScanConfig, VortexSource, SchemaRef)`.
    async fn setup_vortex_scan_fixture(
        batches: &[RecordBatch],
        filter_sql: Option<&str>,
    ) -> (
        datafusion::prelude::SessionContext,
        FileScanConfig,
        VortexSource,
        SchemaRef,
    ) {
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::ObjectStore;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use url::Url;
        use vortex::arrow::ArrowSessionExt as _;

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let schema = batches[0].schema();
        for (idx, batch) in batches.iter().enumerate() {
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("data/part-{idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
                .await
                .expect("open writer");
            session
                .write_options()
                .write(&mut writer, arr.to_array_stream())
                .await
                .expect("write vortex");
            vortex::io::VortexWrite::shutdown(&mut writer)
                .await
                .expect("shutdown writer");
        }

        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://topk/").expect("url"),
            Arc::clone(&store),
        );
        let config = SessionConfig::new().with_target_partitions(2);
        let ctx = SessionContext::new_with_config_rt(config, runtime);
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://topk/data/").expect("table url");
        let table_cfg = ListingTableConfig::new(table_url)
            .with_listing_options(opts)
            .with_schema(Arc::clone(&schema));
        let table = Arc::new(ListingTable::try_new(table_cfg).expect("listing table"));
        ctx.register_table("t", table).expect("register table");

        let sql = match filter_sql {
            Some(pred) => format!("SELECT * FROM t WHERE {pred}"),
            None => "SELECT * FROM t".to_owned(),
        };
        let plan = ctx
            .sql(&sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("physical plan");

        let (fsc, vs) = find_scan(&plan).expect("DataSourceExec(VortexSource) present");
        let scan_schema = plan.schema();
        (ctx, fsc, vs, scan_schema)
    }

    fn metric_count(plan: &dyn ExecutionPlan, name: &str) -> Option<usize> {
        let set = plan.metrics()?;
        let mut found = false;
        let mut total = 0usize;
        for m in set.iter() {
            if let MetricValue::Count {
                name: metric_name,
                count,
            } = m.value()
                && metric_name.as_ref() == name
            {
                found = true;
                total += count.value();
            }
        }
        found.then_some(total)
    }

    /// Required Acceptance 3.6:
    /// `(a,4,40),(a,3,30)` in earlier span and `(a,1,11),(a,2,20),(b,1,10)` in
    /// last span of a file sorted on leading key `key` alone, with a separate
    /// filtered-out `(a,0,99)` row. `ORDER BY key, secondary LIMIT 2 OFFSET 1`
    /// must return payload IDs `[20, 30]` in that order, and Phase 2 payload
    /// gather must touch only admitted locators (`<= skip + fetch`).
    #[tokio::test]
    async fn top_k_scan_required_acceptance_3_6_offset_and_late_gather_work() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8, false),
            Field::new("secondary", DataType::Int64, false),
            Field::new("id", DataType::Int64, false),
        ]));
        let span1 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["a", "a", "a"])),
                Arc::new(Int64Array::from(vec![0, 4, 3])),
                Arc::new(Int64Array::from(vec![99, 40, 30])),
            ],
        )
        .expect("span1");
        let span2 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["a", "a", "b"])),
                Arc::new(Int64Array::from(vec![1, 2, 1])),
                Arc::new(Int64Array::from(vec![11, 20, 10])),
            ],
        )
        .expect("span2");

        let (ctx, fsc, vs, scan_schema) =
            setup_vortex_scan_fixture(&[span1, span2], Some("secondary > 0")).await;

        let sort_exprs = LexOrdering::new(vec![
            PhysicalSortExpr::new(
                Arc::new(Column::new("key", 0)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
            PhysicalSortExpr::new(
                Arc::new(Column::new("secondary", 1)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
        ])
        .expect("lex ordering");

        // 3 output cols `(key, secondary, id)` with 2 sort cols must be accepted!
        let exec = Arc::new(
            VortexTopKScanExec::try_new(sort_exprs, 1, 2, fsc, vs, scan_schema, None)
                .expect("3-col projection with 2 sort cols and OFFSET must be accepted"),
        );
        assert!(!exec.skips_phase2());

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, ctx.task_ctx())
            .await
            .expect("collect top-k");
        let combined = concat_batches(&exec.schema(), &batches).expect("concat");
        assert_eq!(combined.num_rows(), 2);

        let ids = combined
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id col");
        assert_eq!(ids.values().as_ref(), &[20, 30]);

        let gathered = metric_count(exec.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC)
            .expect("work diagnostics enabled must record topk_payload_rows_gathered");
        assert_eq!(
            gathered, 2,
            "Phase 2 must gather only the 2 admitted output locators, never all 6 rows"
        );
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// Verifies `LIMIT 0` gathers zero payload rows and emits an empty batch,
    /// and `OFFSET` past available rows gathers zero payload rows.
    #[tokio::test]
    async fn top_k_scan_limit_zero_and_offset_past_end() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8, false),
            Field::new("secondary", DataType::Int64, false),
            Field::new("id", DataType::Int64, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["a", "b"])),
                Arc::new(Int64Array::from(vec![1, 2])),
                Arc::new(Int64Array::from(vec![10, 20])),
            ],
        )
        .expect("batch");

        let (ctx, fsc, vs, scan_schema) = setup_vortex_scan_fixture(&[batch], None).await;
        let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("key", 0)),
            SortOptions::default(),
        )])
        .expect("lex ordering");

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;

        // LIMIT 0
        let exec_zero = Arc::new(
            VortexTopKScanExec::try_new(
                sort_exprs.clone(),
                0,
                0,
                fsc.clone(),
                vs.clone(),
                Arc::clone(&scan_schema),
                None,
            )
            .expect("LIMIT 0 must be accepted"),
        );
        let zero_batches = collect(
            Arc::clone(&exec_zero) as Arc<dyn ExecutionPlan>,
            ctx.task_ctx(),
        )
        .await
        .expect("collect limit 0");
        let zero_combined = concat_batches(&exec_zero.schema(), &zero_batches).expect("concat");
        assert_eq!(zero_combined.num_rows(), 0);
        assert_eq!(
            metric_count(exec_zero.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
            Some(0)
        );

        // OFFSET 10 LIMIT 2 over 2 rows
        let exec_skip = Arc::new(
            VortexTopKScanExec::try_new(sort_exprs, 10, 2, fsc, vs, scan_schema, None)
                .expect("OFFSET past end must be accepted"),
        );
        let skip_batches = collect(
            Arc::clone(&exec_skip) as Arc<dyn ExecutionPlan>,
            ctx.task_ctx(),
        )
        .await
        .expect("collect offset past end");
        let skip_combined = concat_batches(&exec_skip.schema(), &skip_batches).expect("concat");
        assert_eq!(skip_combined.num_rows(), 0);
        assert_eq!(
            metric_count(exec_skip.as_ref(), TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
            Some(0)
        );
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// Proves Option-A overlapping parts pruning legality:
    /// - Cannot stop early / prune a second file or later granule whose best
    ///   leading key equals the heap worst (a better secondary key may exist!).
    /// - Can prune strictly worse exact granules.
    /// - Respects `NULLS FIRST` vs `NULLS LAST`, float `NaN` in `DESC`, and
    ///   declines whenever `exact == false` or sort metadata is missing/mismatched.
    #[test]
    fn option_a_overlapping_parts_pruning_null_order_and_inexact_decline() {
        let asc_nulls_last = SortOptions {
            descending: false,
            nulls_first: false,
        };
        let asc_nulls_first = SortOptions {
            descending: false,
            nulls_first: true,
        };
        let desc_nulls_last = SortOptions {
            descending: true,
            nulls_first: false,
        };

        // Part 0: sorted on col 1 ASC NULLS LAST, granule 0 = [a, a]
        let part0 = PartSortEvidence {
            sort_columns: vec![PartSortColumn {
                field_id: 1,
                descending: false,
                nulls_first: false,
            }],
            prepared_index: Some(Arc::new(PreparedFileIndex {
                row_count: 2,
                granule_rows: 8192,
                columns: vec![PreparedColumnStats {
                    col_id: 1,
                    file_stats: make_granule(
                        (0, 2),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(2),
                        Some(0),
                        true,
                    ),
                    granules: vec![make_granule(
                        (0, 2),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(2),
                        Some(0),
                        true,
                    )],
                }],
            })),
        };

        // Part 1: overlapping leading key! Granule 0 = [a, b], Granule 1 = [c, d].
        let g1_overlap = make_granule(
            (0, 3),
            Some(StatScalar::Bytes(b"a".to_vec())),
            Some(StatScalar::Bytes(b"b".to_vec())),
            Some(3),
            Some(0),
            true,
        );
        let g1_strictly_worse = make_granule(
            (3, 5),
            Some(StatScalar::Bytes(b"c".to_vec())),
            Some(StatScalar::Bytes(b"d".to_vec())),
            Some(2),
            Some(0),
            true,
        );
        let part1 = PartSortEvidence {
            sort_columns: vec![PartSortColumn {
                field_id: 1,
                descending: false,
                nulls_first: false,
            }],
            prepared_index: Some(Arc::new(PreparedFileIndex {
                row_count: 5,
                granule_rows: 8192,
                columns: vec![PreparedColumnStats {
                    col_id: 1,
                    file_stats: make_granule(
                        (0, 5),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(StatScalar::Bytes(b"d".to_vec())),
                        Some(5),
                        Some(0),
                        true,
                    ),
                    granules: vec![g1_overlap.clone(), g1_strictly_worse.clone()],
                }],
            })),
        };

        // Both overlapping parts are eligible and scheduled in best-bound order.
        let planned =
            plan_option_a_granule_order(&[part0, part1], 1, &DataType::Utf8, asc_nulls_last);
        assert_eq!(planned.len(), 3);
        assert_eq!(planned[0].part_idx, 0);
        assert_eq!(planned[1].part_idx, 1);
        assert_eq!(planned[1].granule_idx, 0);
        assert_eq!(planned[2].part_idx, 1);
        assert_eq!(planned[2].granule_idx, 1);

        // When heap worst leading key is "a":
        // - Overlapping granule [a, b] MUST NOT be pruned (secondary tie could win!).
        // - Strictly worse granule [c, d] CAN be pruned.
        let worst_a = SortVal::Bytes(b"a".to_vec());
        assert!(
            !can_prune_granule(&g1_overlap, &DataType::Utf8, &worst_a, asc_nulls_last),
            "overlapping granule with equal leading key must not be pruned"
        );
        assert!(
            can_prune_granule(
                &g1_strictly_worse,
                &DataType::Utf8,
                &worst_a,
                asc_nulls_last
            ),
            "strictly worse exact granule must be prunable"
        );

        // NULLS FIRST: granule with null_count > 0 or unknown null_count CANNOT be pruned when worst is non-null.
        let g_with_null = make_granule(
            (0, 2),
            Some(StatScalar::Bytes(b"z".to_vec())),
            Some(StatScalar::Bytes(b"z".to_vec())),
            Some(1),
            Some(1),
            true,
        );
        assert!(!can_prune_granule(
            &g_with_null,
            &DataType::Utf8,
            &worst_a,
            asc_nulls_first
        ));
        // Under NULLS LAST, the same granule's best non-null is "z" > "a", so it CAN be pruned.
        assert!(can_prune_granule(
            &g_with_null,
            &DataType::Utf8,
            &worst_a,
            asc_nulls_last
        ));

        // All-null granule under NULLS LAST is strictly worse than any non-null worst.
        let g_all_null = make_granule((0, 2), None, None, Some(0), Some(2), true);
        assert!(can_prune_granule(
            &g_all_null,
            &DataType::Utf8,
            &worst_a,
            asc_nulls_last
        ));
        assert!(!can_prune_granule(
            &g_all_null,
            &DataType::Utf8,
            &worst_a,
            asc_nulls_first
        ));

        // Inexact granule (`exact == false`) MUST NEVER be pruned and MUST decline ZoneWalk.
        let mut g_inexact = g1_strictly_worse;
        g_inexact.exact = false;
        assert!(!can_prune_granule(
            &g_inexact,
            &DataType::Utf8,
            &worst_a,
            asc_nulls_last
        ));
        let inexact_part = PartSortEvidence {
            sort_columns: vec![PartSortColumn {
                field_id: 1,
                descending: false,
                nulls_first: false,
            }],
            prepared_index: Some(Arc::new(PreparedFileIndex {
                row_count: 2,
                granule_rows: 8192,
                columns: vec![PreparedColumnStats {
                    col_id: 1,
                    file_stats: g_inexact.clone(),
                    granules: vec![g_inexact],
                }],
            })),
        };
        assert_eq!(
            evaluate_part_zone_walk(&inexact_part, 1, &DataType::Utf8, asc_nulls_last),
            ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::InexactStatistics)
        );

        // Missing sort metadata declines cleanly.
        let unsorted_part = PartSortEvidence {
            sort_columns: Vec::new(),
            prepared_index: None,
        };
        assert_eq!(
            evaluate_part_zone_walk(&unsorted_part, 1, &DataType::Utf8, asc_nulls_last),
            ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::MissingSortMetadata)
        );

        // Null order mismatch (ASC NULLS LAST part vs ASC NULLS FIRST query) declines cleanly.
        let mismatched_null_part = PartSortEvidence {
            sort_columns: vec![PartSortColumn {
                field_id: 1,
                descending: false,
                nulls_first: false,
            }],
            prepared_index: None,
        };
        assert_eq!(
            evaluate_part_zone_walk(&mismatched_null_part, 1, &DataType::Utf8, asc_nulls_first),
            ZoneWalkEligibility::Declined(ZoneWalkDeclineReason::NullOrderMismatch)
        );

        // Float DESC with unknown/nonzero NaN count must not prune against finite worst.
        let mut g_float_nan = make_granule(
            (0, 2),
            Some(StatScalar::F64(1.0)),
            Some(StatScalar::F64(2.0)),
            Some(2),
            Some(0),
            true,
        );
        g_float_nan.nan_count = Some(1);
        assert!(!can_prune_granule(
            &g_float_nan,
            &DataType::Float64,
            &SortVal::F64(10.0),
            desc_nulls_last
        ));
    }

    /// Proves dictionary-encoded Top-K counts row occurrences (NOT unique codes!).
    #[tokio::test]
    async fn top_k_scan_dictionary_counts_occurrences_not_unique_codes() {
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::ObjectStore;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjPath;
        use url::Url;

        // Build a Vortex DictArray where code 0 ("a") occurs 4 times and code 1 ("b") occurs 2 times.
        let dict_values = VarBinViewArray::from_iter_str(["a", "b"]).into_array();
        let codes = PrimitiveArray::from_iter([0u32, 0, 1, 0, 1, 0]).into_array();
        let dict_col = DictArray::try_new(codes, dict_values)
            .expect("dict array")
            .into_array();
        let ids = PrimitiveArray::from_iter([10i64, 20, 30, 40, 50, 60]).into_array();
        let struct_arr = StructArray::try_new(
            vortex::dtype::FieldNames::from(["key", "id"]),
            vec![dict_col, ids],
            6,
            Validity::NonNullable,
        )
        .expect("struct array")
        .into_array();

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let path = ObjPath::from("dict/part-0.vortex");
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
            .await
            .expect("open writer");
        session
            .write_options()
            .write(&mut writer, struct_arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown writer");

        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8View, false),
            Field::new("id", DataType::Int64, false),
        ]));
        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://dict/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://dict/dict/").expect("url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        let plan = ctx
            .sql("SELECT key, id FROM t")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let dse = plan
            .downcast_ref::<DataSourceExec>()
            .expect("DataSourceExec");
        let fsc = dse
            .data_source()
            .downcast_ref::<FileScanConfig>()
            .expect("FileScanConfig")
            .clone();
        let vs = fsc
            .file_source()
            .downcast_ref::<VortexSource>()
            .expect("VortexSource")
            .clone();

        let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("key", 0)),
            SortOptions::default(),
        )])
        .expect("sort");
        let exec = Arc::new(
            VortexTopKScanExec::try_new(sort_exprs, 0, 3, fsc, vs, plan.schema(), None)
                .expect("top-k scan"),
        );
        let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, ctx.task_ctx())
            .await
            .expect("collect");
        let combined = concat_batches(&exec.schema(), &batches).expect("concat");
        assert_eq!(combined.num_rows(), 3);
        let key_col = combined
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::StringViewArray>()
            .expect("utf8view");
        for row in 0..3 {
            assert_eq!(
                key_col.value(row),
                "a",
                "all 3 Top-K rows must be repeated occurrences of 'a'"
            );
        }
    }

    /// Proves Option-A per-granule ZoneWalk pruning actually activates on a
    /// real multi-granule persisted Vortex file while preserving a
    /// secondary-key winner in a later overlapping granule.
    #[tokio::test]
    async fn top_k_scan_zone_walk_prunes_strictly_worse_granules_while_preserving_secondary_winner()
    {
        let mut key_meta = std::collections::HashMap::new();
        key_meta.insert("PARQUET:field_id".to_owned(), "1".to_owned());
        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8, false).with_metadata(key_meta),
            Field::new("secondary", DataType::Int64, false),
            Field::new("id", DataType::Int64, false),
        ]));
        // 4 logical granules in one persisted file sorted on `key` ASC:
        //   G0 [0..2): ("a", 4, 40), ("a", 3, 30)
        //   G1 [2..5): ("a", 1, 11), ("a", 2, 20), ("b", 1, 10)  <- secondary winner in later granule!
        //   G2 [5..7): ("c", 1, 100), ("d", 1, 200)               <- strictly worse than "a" -> pruned!
        //   G3 [7..9): ("e", 1, 300), ("f", 1, 400)               <- strictly worse than "a" -> pruned!
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec![
                    "a", "a", "a", "a", "b", "c", "d", "e", "f",
                ])),
                Arc::new(Int64Array::from(vec![4, 3, 1, 2, 1, 1, 1, 1, 1])),
                Arc::new(Int64Array::from(vec![
                    40, 30, 11, 20, 10, 100, 200, 300, 400,
                ])),
            ],
        )
        .expect("multi-granule batch");

        let (ctx, mut fsc, vs, scan_schema) = setup_vortex_scan_fixture(&[batch], None).await;
        // Single worker ensures deterministic granule-by-granule ZoneWalk.
        let single_cfg = datafusion::prelude::SessionConfig::new().with_target_partitions(1);
        let single_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            single_cfg,
            Arc::clone(&ctx.runtime_env()),
        );

        let prepared_index = Arc::new(PreparedFileIndex {
            row_count: 9,
            granule_rows: 2,
            columns: vec![PreparedColumnStats {
                col_id: 1,
                file_stats: make_granule(
                    (0, 9),
                    Some(StatScalar::Bytes(b"a".to_vec())),
                    Some(StatScalar::Bytes(b"f".to_vec())),
                    Some(9),
                    Some(0),
                    true,
                ),
                granules: vec![
                    make_granule(
                        (0, 2),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(2),
                        Some(0),
                        true,
                    ),
                    make_granule(
                        (2, 5),
                        Some(StatScalar::Bytes(b"a".to_vec())),
                        Some(StatScalar::Bytes(b"b".to_vec())),
                        Some(3),
                        Some(0),
                        true,
                    ),
                    make_granule(
                        (5, 7),
                        Some(StatScalar::Bytes(b"c".to_vec())),
                        Some(StatScalar::Bytes(b"d".to_vec())),
                        Some(2),
                        Some(0),
                        true,
                    ),
                    make_granule(
                        (7, 9),
                        Some(StatScalar::Bytes(b"e".to_vec())),
                        Some(StatScalar::Bytes(b"f".to_vec())),
                        Some(2),
                        Some(0),
                        true,
                    ),
                ],
            }],
        });
        let evidence = PartSortEvidence {
            sort_columns: vec![PartSortColumn {
                field_id: 1,
                descending: false,
                nulls_first: false,
            }],
            prepared_index: Some(prepared_index),
        };
        for group in &mut fsc.file_groups {
            let files: Vec<PartitionedFile> = group
                .iter()
                .map(|file| {
                    let mut cloned = file.clone();
                    cloned.range = None;
                    cloned.extensions.insert(evidence.clone());
                    cloned
                })
                .collect();
            *group = datafusion::datasource::physical_plan::FileGroup::new(files);
        }

        let sort_exprs = LexOrdering::new(vec![
            PhysicalSortExpr::new(
                Arc::new(Column::new("key", 0)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
            PhysicalSortExpr::new(
                Arc::new(Column::new("secondary", 1)),
                SortOptions {
                    descending: false,
                    nulls_first: false,
                },
            ),
        ])
        .expect("lex ordering");

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let exec = Arc::new(
            VortexTopKScanExec::try_new(sort_exprs, 1, 2, fsc, vs, scan_schema, None)
                .expect("top-k scan"),
        );
        let batches = collect(
            Arc::clone(&exec) as Arc<dyn ExecutionPlan>,
            single_ctx.task_ctx(),
        )
        .await
        .expect("collect top-k");
        let combined = concat_batches(&exec.schema(), &batches).expect("concat");
        assert_eq!(combined.num_rows(), 2);
        let ids = combined
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id col");
        assert_eq!(
            ids.values().as_ref(),
            &[20, 30],
            "secondary-key winner in later overlapping granule G1 must be preserved"
        );
        assert_eq!(
            metric_count(exec.as_ref(), TOPK_GRANULES_PRUNED_METRIC),
            Some(2),
            "strictly worse granules G2 and G3 must be pruned by Option-A ZoneWalk"
        );
        assert_eq!(single_ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// Proves that `VortexTopKScanExec` retains its output `FusedReservation`
    /// inside the returned stream until the stream is dropped (both Phase 2
    /// gather and direct-emit paths).
    #[tokio::test]
    async fn top_k_scan_retains_output_reservation_until_stream_drop() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8, false),
            Field::new("id", DataType::Int64, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec![
                    "alpha_payload",
                    "beta_payload",
                    "gamma_payload",
                ])),
                Arc::new(Int64Array::from(vec![10, 20, 30])),
            ],
        )
        .expect("batch");

        let (ctx, fsc, vs, scan_schema) = setup_vortex_scan_fixture(&[batch], None).await;
        let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
            Arc::new(Column::new("key", 0)),
            SortOptions::default(),
        )])
        .expect("sort");

        // Case 1: Phase 2 gather (output includes non-sort payload column `id`).
        let exec_p2 = Arc::new(
            VortexTopKScanExec::try_new(
                sort_exprs.clone(),
                0,
                2,
                fsc.clone(),
                vs.clone(),
                Arc::clone(&scan_schema),
                None,
            )
            .expect("p2 exec"),
        );
        let mut stream_p2 = exec_p2.execute(0, ctx.task_ctx()).expect("execute p2");
        let out_p2 = stream_p2.next().await.expect("batch").expect("ok batch");
        assert!(out_p2.get_array_memory_size() > 0);
        assert!(
            ctx.runtime_env().memory_pool.reserved() >= out_p2.get_array_memory_size(),
            "Phase 2 output Arrow buffers must remain charged while stream is alive"
        );
        drop(stream_p2);
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);

        // Case 2: Direct-emit (output projected strictly to sort key `key`).
        let direct_schema = Arc::new(Schema::new(vec![Field::new("key", DataType::Utf8, false)]));
        let exec_direct = Arc::new(
            VortexTopKScanExec::try_new(
                sort_exprs,
                0,
                2,
                fsc,
                vs,
                scan_schema,
                Some((direct_schema, vec![0])),
            )
            .expect("direct exec"),
        );
        assert!(exec_direct.skips_phase2());
        let mut stream_direct = exec_direct
            .execute(0, ctx.task_ctx())
            .expect("execute direct");
        let out_direct = stream_direct
            .next()
            .await
            .expect("batch")
            .expect("ok batch");
        assert!(out_direct.get_array_memory_size() > 0);
        assert!(
            ctx.runtime_env().memory_pool.reserved() >= out_direct.get_array_memory_size(),
            "Direct-emit output Arrow buffers must remain charged while stream is alive"
        );
        drop(stream_direct);
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// Proves `fuse_worker_vortex_plans` fuses `VortexTopKScanExec` on
    /// distributed workers while preserving exact pre-order node count for
    /// `datafusion-distributed` metric folding.
    #[tokio::test]
    async fn fuse_worker_vortex_plans_fuses_top_k_scan_preserving_metric_topology() {
        fn count_nodes(plan: &Arc<dyn ExecutionPlan>) -> usize {
            1 + plan.children().into_iter().map(count_nodes).sum::<usize>()
        }

        fn contains_top_k(plan: &Arc<dyn ExecutionPlan>) -> bool {
            if plan.downcast_ref::<VortexTopKScanExec>().is_some() {
                return true;
            }
            plan.children().into_iter().any(contains_top_k)
        }

        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Utf8, false),
            Field::new("secondary", DataType::Int64, false),
            Field::new("id", DataType::Int64, false),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["b", "a", "a", "c"])),
                Arc::new(Int64Array::from(vec![1, 2, 1, 5])),
                Arc::new(Int64Array::from(vec![10, 20, 11, 30])),
            ],
        )
        .expect("batch");

        let (ctx, _, _, _) = setup_vortex_scan_fixture(&[batch], None).await;
        let baseline = ctx
            .sql("SELECT key, secondary, id FROM t ORDER BY key ASC, secondary ASC LIMIT 2")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let baseline_nodes = count_nodes(&baseline);

        let worker_fused = super::super::planner::fuse_worker_vortex_plans(Arc::clone(&baseline));
        assert!(
            contains_top_k(&worker_fused),
            "fuse_worker_vortex_plans must fuse VortexTopKScanExec on distributed workers"
        );
        assert_eq!(
            count_nodes(&worker_fused),
            baseline_nodes,
            "worker metric_topology_child must preserve exact pre-order node count"
        );

        let batches = collect(worker_fused, ctx.task_ctx())
            .await
            .expect("execute worker fused top-k");
        let combined = concat_batches(&schema, &batches).expect("concat");
        let ids = combined
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id col");
        assert_eq!(ids.values().as_ref(), &[11, 20]);
    }
}
