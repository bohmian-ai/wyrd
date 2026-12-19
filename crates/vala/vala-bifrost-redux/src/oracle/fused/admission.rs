//! Restricted two-pass candidate admission for composite grouped Top-K queries.
//!
//! This module owns the eligibility proof, explicit decline diagnostics, and
//! exact candidate-superset state for Journey 3.5 (`oracle/fused/admission.rs`).
//!
//! # Adapted Soundness Proof
//!
//! Two-pass candidate admission applies only to composite grouped Top-K plans
//! of the form:
//!
//! ```sql
//! SELECT scalar_key, composite_key..., COUNT(*) [, riders...]
//! FROM table
//! [WHERE predicate]
//! GROUP BY scalar_key, composite_key...
//! ORDER BY COUNT(*) DESC [, scalar_key ASC | DESC]
//! LIMIT L [OFFSET O]
//! ```
//!
//! subject to all of the following preconditions enforced by
//! [`TwoPassAdmissionSpec::try_new`]:
//!
//! 1. **Proven complete-domain ownership ([`CompleteDomainProof`]).** A single
//!    admission owner executes pass 1 over the complete multiset `S` of
//!    post-filter selected rows across all pinned files and partitions
//!    ([`AggregateOutputMode::Single`] or [`AggregateOutputMode::Final`] with
//!    complete input coverage). Split Oracle workers executing
//!    [`AggregateOutputMode::Partial`] MUST decline with
//!    [`TwoPassDeclineReason::SplitWorkerDomain`], because a key appearing once
//!    on each of two workers has local count `1` on both workers but global
//!    count `2`, so local singleton pruning could discard the true global
//!    winner.
//! 2. **Approved ordering and key membership.** Primary ordering is
//!    `COUNT(*) DESC`, the pass-1 `scalar_key` belongs to the final composite
//!    `GROUP BY` key, and any secondary ordering relevant to singleton
//!    tie-breaking follows `scalar_key` (`ASC`, `DESC`, or `Unspecified`).
//! 3. **No post-aggregation filter or suppressible error.** Queries with
//!    `HAVING` decline with [`TwoPassDeclineReason::HasHavingPredicate`]
//!    (filtering out high-count groups could promote dropped singletons).
//!    Queries with fallible deferred expressions decline with
//!    [`TwoPassDeclineReason::FallibleExpression`] so pass-2 row elimination
//!    cannot suppress an error that ordinary SQL execution would raise.
//!
//! ## Exact Superset Theorem
//!
//! Let `c(k) = |{ r in S : r.scalar_key = k }|` be the exact global selected-row
//! frequency of non-null scalar key `k` accumulated in pass 1, and let
//! `c(NULL) = |{ r in S : r.scalar_key IS NULL }|`.
//!
//! - **Upper bound:** Every composite group `(k, g)` with non-null `k` has
//!   final count `count(k, g) <= c(k)`, since every row in `(k, g)` contributes
//!   to `c(k)`.
//! - **Repeated keys (`c(k) >= 2`):** Retaining all scalar keys with
//!   `c(k) >= 2` admits every composite group with `count(k, g) >= 2` in full
//!   (and every singleton composite group sharing a repeated scalar key).
//! - **Singleton keys (`c(k) == 1`):** Each remaining non-null scalar key
//!   appears once in `S`, so it forms exactly one composite group with final
//!   count `1`. Under `ORDER BY COUNT(*) DESC [, scalar_key ASC|DESC]`, every
//!   group with `count >= 2` ranks strictly ahead of every singleton, and at
//!   most `N = L + O` singletons can appear in the top `L + O` final rows.
//!   Retaining the top `N` singleton keys in the exact [`SecondaryScalarOrder`]
//!   guarantees every possible singleton winner (including `OFFSET` and
//!   boundary ties) is admitted independently of file or partition visit order.
//! - **Conservative `NULL` admission:** Whenever `c(NULL) > 0`, `NULL` is
//!   admitted unconditionally, preserving both `NULLS FIRST` and `NULLS LAST`
//!   semantics.
//! - **Full pass-2 aggregation:** Pass 2 retains **all** selected rows of every
//!   admitted scalar key (and `NULL` when admitted), so exact group counts and
//!   rider aggregates are preserved without approximation.
//! - **Profitability separation:** [`select_profitable_scalar_key`] decides
//!   at plan time whether a second scan can avoid enough variable-length
//!   composite work to pay for Pass 1; profitability never narrows or drops an
//!   admitted candidate.

use std::mem::size_of;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use arrow::datatypes::DataType;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use tokio_util::sync::CancellationToken;

use super::keys::strings::{HashedStringKey, INLINE_STR_MAX, STRING_ARENA_SLAB_BYTES, StringArena};
use super::memory::FusedReservation;
use super::spec::AggregateOutputMode;
use crate::storage::dictionary::hash::BYTE_HASHER_SEED;

/// Pinned DataFusion `MetricValue::Count` name for scalar keys admitted into
/// pass 2 by restricted two-pass candidate admission (REQ-011).
pub(crate) const TWO_PASS_ADMITTED_KEYS_METRIC: &str = "two_pass_admitted_keys";

/// Pinned DataFusion `MetricValue::Count` name for selected rows eliminated
/// before pass 2 by restricted two-pass candidate admission (REQ-011).
pub(crate) const TWO_PASS_ELIMINATED_ROWS_METRIC: &str = "two_pass_eliminated_rows";

/// Pinned DataFusion `MetricValue::Count` name incremented when a candidate
/// plan declines restricted two-pass admission and stays on ordinary
/// aggregation (REQ-011).
pub(crate) const TWO_PASS_DECLINED_METRIC: &str = "two_pass_declined";

/// Secondary tie-breaking order on the pass-1 scalar key for singleton
/// (`count == 1`) candidate admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SecondaryScalarOrder {
    /// `ORDER BY COUNT(*) DESC, scalar_key ASC [NULLS FIRST | NULLS LAST]`.
    ///
    /// Singleton admission retains the `N = limit + offset` smallest non-null
    /// scalar keys. `NULL` is conservatively admitted whenever `null_count > 0`.
    Asc {
        /// Whether SQL `NULL` sorts before non-null values.
        nulls_first: bool,
    },
    /// `ORDER BY COUNT(*) DESC, scalar_key DESC [NULLS FIRST | NULLS LAST]`.
    ///
    /// Singleton admission retains the `N = limit + offset` largest non-null
    /// scalar keys. `NULL` is conservatively admitted whenever `null_count > 0`.
    Desc {
        /// Whether SQL `NULL` sorts before non-null values.
        nulls_first: bool,
    },
    /// `ORDER BY COUNT(*) DESC` with no secondary ordering on `scalar_key`.
    ///
    /// Any `N = limit + offset` singletons are SQL-permitted winners; admission
    /// selects the `N` smallest keys in canonical [`Ord`] order so results stay
    /// deterministic and independent of file visit order.
    Unspecified,
}

/// Reason why a grouped Top-K plan declined restricted two-pass candidate
/// admission and must execute through ordinary aggregation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum TwoPassDeclineReason {
    /// Operator executes in distributed [`AggregateOutputMode::Partial`] mode
    /// on a split Oracle worker without global scalar-key coverage.
    #[error(
        "two-pass admission declined: split Oracle worker (Partial mode) lacks global domain coverage"
    )]
    SplitWorkerDomain,
    /// Single admission owner cannot prove its first pass covers every selected
    /// pinned file and partition.
    #[error("two-pass admission declined: incomplete coverage of selected files/partitions")]
    IncompleteDomainCoverage,
    /// Query includes a `HAVING` predicate that could eliminate high-count
    /// groups and promote lower-count singletons.
    #[error("two-pass admission declined: HAVING predicate is outside the proven admission domain")]
    HasHavingPredicate,
    /// Primary sort is not `COUNT(*) DESC`.
    #[error("two-pass admission declined: primary sort is not COUNT(*) DESC")]
    NonCountPrimaryOrder,
    /// Secondary sort relevant to singleton tie-breaking does not follow the
    /// pass-1 scalar key.
    #[error("two-pass admission declined: secondary sort does not follow the pass-1 scalar key")]
    UnsupportedSecondaryOrder,
    /// Pass-1 scalar key is not a member of the final composite `GROUP BY` key.
    #[cfg(test)]
    #[error("two-pass admission declined: pass-1 scalar key is not part of the final group key")]
    ScalarKeyNotInGroupKey,
    /// Deferred pass-2 expression is fallible and row elimination could
    /// suppress an evaluation error.
    #[cfg(test)]
    #[error(
        "two-pass admission declined: fallible expression could have errors suppressed by elimination"
    )]
    FallibleExpression,
    /// Aggregate shape or `limit + offset` bound falls outside the proven
    /// admission contract.
    #[error("two-pass admission declined: unsupported aggregate shape or limit/offset overflow")]
    UnsupportedAggregateShape,
    /// Second scan cannot save enough variable-length composite work to pay for
    /// Pass 1 (for example, all group keys are fixed-width primitives or fit in
    /// single-pass `FixedPlusStr`, or the scalar key has a low-cardinality domain).
    #[error(
        "two-pass admission declined: unprofitable group-key shape (single-pass aggregate preferred)"
    )]
    UnprofitableShape,
}

/// Unwraps `Dictionary(_, value_type)` to its logical key [`DataType`].
#[inline]
fn logical_key_type(dt: &DataType) -> &DataType {
    match dt {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    }
}

/// Returns `true` when `dt` is a variable-length string or binary key type
/// whose decoding/hashing is expensive enough that avoiding it on eliminated
/// rows can pay for a second scan.
#[inline]
fn is_varlen_key_type(dt: &DataType) -> bool {
    matches!(
        logical_key_type(dt),
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    )
}

/// Returns `true` when `dt` is a narrow fixed-width primitive (`<= 16` bits)
/// whose small value domain admits nearly all rows in Pass 1.
#[inline]
fn is_low_cardinality_fixed_type(dt: &DataType) -> bool {
    matches!(
        logical_key_type(dt),
        DataType::Boolean | DataType::Int8 | DataType::UInt8 | DataType::Int16 | DataType::UInt16
    )
}

/// Returns `true` when `dt` is a high-cardinality fixed-width primitive
/// (`>= 32` bits: 32/64-bit integer, date, or timestamp) suitable for fast
/// prepared-tile Pass 1 scanning.
#[inline]
fn is_high_cardinality_fixed_type(dt: &DataType) -> bool {
    matches!(
        logical_key_type(dt),
        DataType::Int32
            | DataType::Int64
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
    )
}

/// Returns `true` when `dt` is a 64-bit fixed-width integer or timestamp key
/// whose large domain supports high singleton elimination on all-fixed-width
/// grouped Top-K shapes with scalar riders (such as `(WatchID, ClientIP)`).
#[inline]
fn is_64bit_high_cardinality_fixed_type(dt: &DataType) -> bool {
    matches!(
        logical_key_type(dt),
        DataType::Int64 | DataType::UInt64 | DataType::Date64 | DataType::Timestamp(_, _)
    )
}

/// Returns the fixed-width bit size of a non-variable-length key type (used to
/// detect shapes already handled by single-pass `FixedPlusStr` in
/// `VortexAggregateExec`).
#[inline]
fn fixed_key_bit_width(dt: &DataType) -> Option<usize> {
    match logical_key_type(dt) {
        DataType::Boolean => Some(1),
        DataType::Int8 | DataType::UInt8 => Some(8),
        DataType::Int16 | DataType::UInt16 => Some(16),
        DataType::Int32 | DataType::UInt32 | DataType::Date32 => Some(32),
        DataType::Int64 | DataType::UInt64 | DataType::Date64 | DataType::Timestamp(_, _) => {
            Some(64)
        }
        _ => None,
    }
}

/// Maximum uncosted `LIMIT + OFFSET` retention bound admitted when scan row
/// statistics are unavailable. Beyond this threshold, singleton retention is
/// too large to assume Pass-1 savings without cardinality evidence.
const MAX_UNCOSTED_RETENTION_BOUND: usize = 65_536;

/// Estimated average byte width assumed for variable-length string/binary
/// columns when column statistics do not provide a byte size.
pub(crate) const DEFAULT_VARLEN_AVG_WIDTH: usize = 32;

/// Minimum estimated rows required before a cheap rider-free `FixedPlusStr`
/// computed/3+ col mixed grouping can consider two-pass even with high NDV.
const MIN_CHEAP_FIXED_PLUS_STR_TWO_PASS_ROWS: usize = 4_096;

/// Minimum singleton row-elimination percentage required before a cheap
/// rider-free `FixedPlusStr` mixed grouping can take two-pass execution.
const MIN_CHEAP_FIXED_PLUS_STR_ELIM_PCT: usize = 85;

/// Per-column statistics and schema width inputs for two-pass profitability
/// costing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TwoPassColumnCostInput {
    /// Arrow data type of the grouping column.
    pub(crate) data_type: DataType,
    /// Estimated distinct value count (NDV), when known from file/table stats.
    pub(crate) distinct_count: Option<usize>,
    /// Estimated null row count, when known from file/table stats.
    pub(crate) null_count: Option<usize>,
    /// Estimated average byte width per row for this column.
    pub(crate) avg_byte_width: usize,
    /// `true` when this grouping column is a computed expression evaluated
    /// over a raw scan column rather than a raw stored column.
    pub(crate) is_computed: bool,
}

impl TwoPassColumnCostInput {
    /// Constructs a column cost input from schema [`DataType`] alone using
    /// default byte-width estimates and absent cardinality statistics.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_data_type(data_type: DataType) -> Self {
        let avg_byte_width = default_column_byte_width(&data_type);
        Self {
            data_type,
            distinct_count: None,
            null_count: None,
            avg_byte_width,
            is_computed: false,
        }
    }
}

/// Returns the default estimated per-row byte width for `dt`.
#[inline]
#[must_use]
pub(crate) fn default_column_byte_width(dt: &DataType) -> usize {
    match logical_key_type(dt) {
        DataType::Boolean | DataType::Int8 | DataType::UInt8 => 1,
        DataType::Int16 | DataType::UInt16 => 2,
        DataType::Int32 | DataType::UInt32 | DataType::Date32 => 4,
        DataType::Int64 | DataType::UInt64 | DataType::Date64 | DataType::Timestamp(_, _) => 8,
        _ if is_varlen_key_type(dt) => DEFAULT_VARLEN_AVG_WIDTH,
        _ => 16,
    }
}

/// Costing inputs for evaluating whether two-pass grouped Top-K pays for its
/// second scan relative to single-pass aggregation (`second_read_pays`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TwoPassCostInput<'a> {
    /// Grouping columns in `GROUP BY` order with optional column statistics.
    pub(crate) columns: &'a [TwoPassColumnCostInput],
    /// Optional pinned scalar key position when secondary `ORDER BY` fixes it.
    pub(crate) pinned_scalar_pos: Option<usize>,
    /// Total retention bound `LIMIT + OFFSET`.
    pub(crate) retention_bound: usize,
    /// Estimated input row count from scan statistics, when known.
    pub(crate) estimated_rows: Option<usize>,
    /// Whether a filter predicate is pushed down into the scan.
    pub(crate) has_filter: bool,
    /// Optional memory budget / grant in bytes, when known at plan time.
    pub(crate) memory_budget_bytes: Option<usize>,
    /// Number of distinct non-`COUNT(*)` rider columns deferred to Pass 2.
    pub(crate) rider_col_count: usize,
    /// Estimated per-row read/decode/accumulate work weight of deferred riders.
    pub(crate) rider_work_weight: u128,
}

/// Shape classification and surviving composite record-width metrics for
/// comparing single-pass vs two-pass grouped Top-K execution.
struct ShapeProfile {
    varlen_count: usize,
    is_cheap_fixed_plus_str: bool,
    has_computed: bool,
    composite_words: u128,
}

/// Per-candidate costing inputs passed to [`TwoPassCostInput::score_with_ndv`].
struct CandidateCostCtx<'a> {
    col: &'a TwoPassColumnCostInput,
    profile: &'a ShapeProfile,
    is_varlen: bool,
    scalar_pass1_weight: u128,
    other_cols_weight: u128,
    total_width_cost: u128,
}

/// Estimates Pass-1 admission-table + 2-bit prefilter state size in bytes
/// for `est_admitted_keys` scalar keys.
fn estimate_admit_state_bytes(
    col: &TwoPassColumnCostInput,
    is_varlen: bool,
    est_admitted_keys: usize,
) -> usize {
    let per_admitted_key = if is_varlen {
        size_of::<HashedStringKey>() + col.avg_byte_width + 8
    } else {
        size_of::<u64>() + 8
    };
    est_admitted_keys
        .saturating_mul(per_admitted_key)
        .saturating_add(estimate_flat_tag_table_bytes(est_admitted_keys))
        .saturating_add(estimate_prefilter_bytes(est_admitted_keys))
}

impl TwoPassCostInput<'_> {
    /// Classifies group-key layout shape, `FixedPlusStr` eligibility, and
    /// surviving composite record width in 64-bit words, returning `None` when
    /// single-pass execution is unconditionally preferred or retention cannot
    /// eliminate rows.
    fn shape_profile(&self) -> Option<ShapeProfile> {
        if self.columns.len() < 2 {
            return None;
        }

        let mut varlen_count = 0usize;
        let mut fixed_bits = 0usize;
        let mut all_non_varlen_fit_fixed = true;
        let mut has_computed = false;
        let mut key_words = 0_u128;

        for col in self.columns {
            has_computed |= col.is_computed;
            if is_varlen_key_type(&col.data_type) {
                varlen_count += 1;
                // 128-bit fingerprint + representative/length/arena payload.
                key_words = key_words
                    .saturating_add(2)
                    .saturating_add(u128::from(col.avg_byte_width.div_ceil(16) as u64));
            } else if let Some(bits) = fixed_key_bit_width(&col.data_type) {
                // Account for 1 null-validity bit per fixed column matching
                // `FixedKeySchema` packing budget.
                fixed_bits = fixed_bits.saturating_add(bits + 1);
                key_words = key_words.saturating_add(if bits > 64 { 2 } else { 1 });
            } else {
                all_non_varlen_fit_fixed = false;
                key_words = key_words.saturating_add(2);
            }
        }

        // All fixed-width keys without riders (e.g., Q40, Q41): packed fixed-key
        // single-pass aggregation is strictly cheaper than scanning twice.
        if varlen_count == 0 && self.rider_col_count == 0 {
            return None;
        }

        let is_cheap_fixed_plus_str = varlen_count == 1
            && all_non_varlen_fit_fixed
            && fixed_bits <= 128
            && self.rider_col_count == 0;

        // 2-column raw `FixedPlusStr` without riders or computed columns (e.g.,
        // Q14, Q16) runs in the compact `U64` single-pass lane; two scans + an
        // admission set do not pay off even under high NDV.
        if is_cheap_fixed_plus_str && self.columns.len() == 2 && !has_computed {
            return None;
        }

        // If scan row count is known and `LIMIT + OFFSET` retains every row (or
        // input is empty), Pass 1 cannot eliminate any rows.
        if let Some(est_rows) = self.estimated_rows
            && (est_rows == 0 || self.retention_bound >= est_rows)
        {
            return None;
        }

        // Without row-count statistics, decline extreme `LIMIT + OFFSET` bounds
        // conservatively because singleton retention alone could dominate memory.
        if self.estimated_rows.is_none() && self.retention_bound > MAX_UNCOSTED_RETENTION_BOUND {
            return None;
        }

        // Count word + rider accumulator words + optional flags word.
        let rider_words = (self.rider_col_count as u128)
            .saturating_mul(2)
            .saturating_add(u128::from(self.rider_col_count > 0));
        let composite_words = key_words.saturating_add(1).saturating_add(rider_words);

        Some(ShapeProfile {
            varlen_count,
            is_cheap_fixed_plus_str,
            has_computed,
            composite_words,
        })
    }

    /// Estimates single-pass scan + decode work weight per row when routing
    /// through `FixedPlusStr` (dictionary-fingerprint single-pass path).
    fn fixed_plus_str_scan_weight(&self) -> u128 {
        self.columns
            .iter()
            .map(|col| {
                if is_varlen_key_type(&col.data_type) {
                    let base = u128::from((col.avg_byte_width / 2) as u64).saturating_add(20);
                    if col.is_computed {
                        base.saturating_add(16)
                    } else {
                        base
                    }
                } else {
                    column_work_weight(col)
                }
            })
            .sum::<u128>()
            .saturating_add(self.rider_work_weight)
    }

    /// Returns `true` when Pass-1 working state for candidate `col` fits within
    /// `self.memory_budget_bytes` (or when no finite budget is provided).
    fn fits_memory_budget(&self, col: &TwoPassColumnCostInput, is_varlen: bool) -> bool {
        let Some(budget) = self.memory_budget_bytes else {
            return true;
        };
        let est_repeated_keys = match (self.estimated_rows, col.distinct_count) {
            (Some(est_rows), Some(ndv)) => {
                let non_null = est_rows.saturating_sub(col.null_count.unwrap_or(0).min(est_rows));
                let max_singles = if non_null <= ndv {
                    non_null
                } else {
                    ndv.saturating_mul(2).saturating_sub(non_null)
                };
                ndv.saturating_sub(max_singles)
            }
            (Some(est_rows), None) => est_rows / 4,
            (None, Some(ndv)) => ndv / 2,
            (None, None) => 0,
        };
        let retained_singletons = col
            .distinct_count
            .map_or(self.retention_bound, |ndv| ndv.min(self.retention_bound));
        let est_admitted_keys = est_repeated_keys.saturating_add(retained_singletons);
        let min_state_bytes = estimate_admit_state_bytes(col, is_varlen, est_admitted_keys);
        min_state_bytes.saturating_mul(2) <= budget
    }

    /// Estimates the normalized per-row milli-cost when both `est_rows` and
    /// `ndv` are known, returning `None` when two-pass total cost (Pass-1 scan
    /// and aggregation, admission-table build and memory footprint, Pass-2 scan
    /// and membership probes, and surviving composite record width) does not
    /// strictly beat single-pass execution.
    fn score_with_ndv(
        &self,
        ctx: &CandidateCostCtx<'_>,
        est_rows: usize,
        null_rows: usize,
        ndv: usize,
    ) -> Option<u128> {
        let non_null_rows = est_rows.saturating_sub(null_rows);
        // If every distinct key fits in `retention_bound`, zero rows can be
        // eliminated.
        if ndv <= self.retention_bound {
            return None;
        }
        let max_singletons = if non_null_rows <= ndv {
            non_null_rows
        } else {
            ndv.saturating_mul(2).saturating_sub(non_null_rows)
        };
        let est_eliminated = max_singletons.saturating_sub(self.retention_bound);
        if est_eliminated == 0 {
            return None;
        }
        // Cheap rider-free `FixedPlusStr` shapes require both sufficient row
        // volume and strong singleton elimination before paying two-pass setup.
        if ctx.profile.is_cheap_fixed_plus_str
            && (est_rows < MIN_CHEAP_FIXED_PLUS_STR_TWO_PASS_ROWS
                || est_eliminated.saturating_mul(100)
                    < est_rows.saturating_mul(MIN_CHEAP_FIXED_PLUS_STR_ELIM_PCT))
        {
            return None;
        }

        let est_surviving = est_rows.saturating_sub(est_eliminated);
        let est_repeated_keys = ndv.saturating_sub(max_singletons);
        let est_admitted_keys = est_repeated_keys
            .saturating_add(self.retention_bound.min(max_singletons))
            .saturating_add(usize::from(null_rows > 0));
        let admit_state_bytes =
            estimate_admit_state_bytes(ctx.col, ctx.is_varlen, est_admitted_keys);

        let rows_u = est_rows as u128;
        let surv_u = est_surviving as u128;
        let admit_u = est_admitted_keys as u128;
        let filter_overhead: u128 = if self.has_filter { 4 } else { 0 };

        let (one_pass_scan_eval, one_pass_agg) = if ctx.profile.is_cheap_fixed_plus_str {
            let agg_scale = if ctx.profile.has_computed || self.columns.len() >= 3 {
                4
            } else {
                3
            };
            (
                self.fixed_plus_str_scan_weight(),
                ctx.profile.composite_words.saturating_mul(agg_scale),
            )
        } else {
            (
                ctx.total_width_cost,
                ctx.profile.composite_words.saturating_mul(6),
            )
        };
        let one_pass_cost =
            rows_u.saturating_mul(one_pass_scan_eval + one_pass_agg + filter_overhead);

        let pass1_agg_weight: u128 = if ctx.is_varlen { 28 } else { 12 };
        let pass1_cost =
            rows_u.saturating_mul(ctx.scalar_pass1_weight + pass1_agg_weight + filter_overhead);

        let admit_build_per_key: u128 = if ctx.is_varlen {
            32_u128.saturating_add(ctx.col.avg_byte_width as u128)
        } else {
            18
        };
        let admit_cost = admit_u
            .saturating_mul(admit_build_per_key)
            .saturating_add((admit_state_bytes as u128) / 128);

        let prefilter_probe_weight: u128 = 3;
        let exact_probe_weight: u128 = if admit_state_bytes > 4 * 1024 * 1024 {
            14
        } else {
            6
        };
        let fp_probes = rows_u.saturating_sub(surv_u) / 50;
        let pass2_scan_probe_cost = rows_u
            .saturating_mul(ctx.scalar_pass1_weight + filter_overhead + prefilter_probe_weight)
            .saturating_add(
                surv_u
                    .saturating_add(fp_probes)
                    .saturating_mul(exact_probe_weight),
            );

        let composite_record_cost = ctx.profile.composite_words.saturating_mul(6);
        let pass2_composite_cost =
            surv_u.saturating_mul(ctx.other_cols_weight + composite_record_cost);

        let two_pass_cost = pass1_cost
            .saturating_add(admit_cost)
            .saturating_add(pass2_scan_probe_cost)
            .saturating_add(pass2_composite_cost);
        if two_pass_cost >= one_pass_cost {
            return None;
        }
        // Normalize to per-row milli-cost so costed and uncosted candidates
        // compare on the same unit scale.
        Some(two_pass_cost.saturating_mul(1_000) / rows_u.max(1))
    }

    /// Evaluates whether choosing `pos` as the Pass-1 scalar key yields lower
    /// total scan+hash+decode cost than single-pass aggregation and fits the
    /// known memory budget, returning its per-row milli-cost score.
    fn evaluate_candidate(
        &self,
        pos: usize,
        profile: &ShapeProfile,
        total_width_cost: u128,
    ) -> Option<u128> {
        let col = self.columns.get(pos)?;
        if col.is_computed || is_low_cardinality_fixed_type(&col.data_type) {
            return None;
        }
        let is_varlen = is_varlen_key_type(&col.data_type);
        let other_varlen = profile.varlen_count.saturating_sub(usize::from(is_varlen));
        let allow_64_fixed_pass1 =
            is_64bit_high_cardinality_fixed_type(&col.data_type) && self.rider_col_count > 0;
        if other_varlen == 0 && !allow_64_fixed_pass1 {
            return None;
        }

        // Fixed-width prepared tiles are cheaper per row in Pass 1 than varlen
        // Arrow fallback scans.
        let scalar_pass1_weight = if is_varlen {
            column_work_weight(col)
        } else {
            u128::from(col.avg_byte_width.max(4) as u64)
        };
        let other_cols_weight = total_width_cost.saturating_sub(column_work_weight(col));

        if !self.fits_memory_budget(col, is_varlen) {
            return None;
        }

        // Cardinality / repeat-rate / null-rate costing when statistics exist.
        if let Some(est_rows) = self.estimated_rows {
            let null_rows = col.null_count.unwrap_or(0).min(est_rows);
            // NULL is unconditionally admitted; if >= 50% of rows are NULL,
            // Pass 2 must still decode and aggregate most rows.
            if null_rows.saturating_mul(2) >= est_rows {
                return None;
            }

            if let Some(ndv) = col.distinct_count {
                let ctx = CandidateCostCtx {
                    col,
                    profile,
                    is_varlen,
                    scalar_pass1_weight,
                    other_cols_weight,
                    total_width_cost,
                };
                return self.score_with_ndv(&ctx, est_rows, null_rows, ndv);
            }

            // When row count is known but NDV is absent, require `retention_bound`
            // to be strictly small relative to `est_rows` (`< 10%`) so large
            // retention fractions decline conservatively.
            if self.retention_bound.saturating_mul(10) >= est_rows {
                return None;
            }
        }

        // Cheap rider-free `FixedPlusStr` shapes MUST NOT enter two-pass
        // speculatively when selectivity (`estimated_rows` + `distinct_count`)
        // is unknown.
        if profile.is_cheap_fixed_plus_str {
            return None;
        }

        // Fallback when NDV statistics are absent on expensive multi-varlen or
        // rider-carrying shapes: require avoided composite work to be at least
        // as large as the extra Pass-1 scalar scan cost.
        if other_cols_weight < scalar_pass1_weight {
            return None;
        }
        let base_milli = scalar_pass1_weight
            .saturating_mul(2_000)
            .saturating_add(other_cols_weight.saturating_mul(500));
        let score = if is_high_cardinality_fixed_type(&col.data_type) {
            base_milli
        } else {
            base_milli.saturating_add(1_000_000)
        };
        Some(score)
    }
}

/// Evaluates whether two-pass grouped Top-K can eliminate enough composite
/// variable-length key work to pay for a second scan (`second_read_pays`)
/// using real schema, cardinality, width, `LIMIT + OFFSET`, and memory-budget
/// inputs, returning the chosen pass-1 scalar key position in `input.columns`.
///
/// Falls back conservatively (declining to single-pass parallel
/// `VortexAggregateExec`) whenever savings cannot be established or required
/// state cannot fit within the known memory budget.
///
/// # Errors
///
/// Returns [`TwoPassDeclineReason::UnprofitableShape`] when:
/// - `columns.len() < 2`.
/// - All group keys are fixed-width primitives (single-pass packed fixed-key
///   `VortexAggregateExec` is strictly cheaper than two scans).
/// - The group keys fit single-pass `FixedPlusStr` (fixed-width key(s) fitting
///   in `<= 128` bits plus a single variable-length column).
/// - Known row/NDV/null/retention statistics show Pass 1 cannot eliminate
///   enough rows to pay for the second scan.
/// - Known `memory_budget_bytes` cannot fit the minimum Pass-1 admission and
///   Top-K retention footprint.
/// - `pinned_scalar_pos` points to a low-cardinality fixed-width key or leaves
///   no remaining variable-length column to avoid in Pass 1.
/// - No eligible profitable scalar key exists.
pub(crate) fn select_profitable_scalar_key_with_cost(
    input: &TwoPassCostInput<'_>,
) -> Result<usize, TwoPassDeclineReason> {
    let profile = input
        .shape_profile()
        .ok_or(TwoPassDeclineReason::UnprofitableShape)?;

    let total_width_cost: u128 = input
        .columns
        .iter()
        .map(column_work_weight)
        .sum::<u128>()
        .saturating_add(input.rider_work_weight);

    if let Some(pos) = input.pinned_scalar_pos {
        return input
            .evaluate_candidate(pos, &profile, total_width_cost)
            .map(|_| pos)
            .ok_or(TwoPassDeclineReason::UnprofitableShape);
    }

    let mut best: Option<(usize, u128)> = None;
    for pos in 0..input.columns.len() {
        if let Some(cost) = input.evaluate_candidate(pos, &profile, total_width_cost)
            && best.is_none_or(|(_, best_cost)| cost < best_cost)
        {
            best = Some((pos, cost));
        }
    }
    best.map(|(pos, _)| pos)
        .ok_or(TwoPassDeclineReason::UnprofitableShape)
}

/// Estimates per-row read + decode + hash work weight for one grouping column.
#[inline]
fn column_work_weight(col: &TwoPassColumnCostInput) -> u128 {
    let width = u128::from(col.avg_byte_width.max(1) as u64);
    let base = if is_varlen_key_type(&col.data_type) {
        // Variable-length string/binary columns pay Arrow offset/UTF-8 decode,
        // byte hashing, and arena copy overhead beyond raw byte width.
        width.saturating_mul(3).saturating_add(24)
    } else {
        width.saturating_add(4)
    };
    if col.is_computed {
        base.saturating_add(16)
    } else {
        base
    }
}

/// Evaluates whether two-pass grouped Top-K can eliminate enough composite
/// variable-length key work to pay for a second scan using schema types only
/// (convenience wrapper over [`select_profitable_scalar_key_with_cost`] for
/// callers without scan statistics).
///
/// # Errors
///
/// Returns [`TwoPassDeclineReason::UnprofitableShape`] when the shape is
/// unprofitable.
#[cfg(test)]
pub(crate) fn select_profitable_scalar_key(
    group_types: &[DataType],
    pinned_scalar_pos: Option<usize>,
) -> Result<usize, TwoPassDeclineReason> {
    let cols: Vec<TwoPassColumnCostInput> = group_types
        .iter()
        .cloned()
        .map(TwoPassColumnCostInput::from_data_type)
        .collect();
    select_profitable_scalar_key_with_cost(&TwoPassCostInput {
        columns: &cols,
        pinned_scalar_pos,
        retention_bound: 10,
        estimated_rows: None,
        has_filter: false,
        memory_budget_bytes: None,
        rider_col_count: 0,
        rider_work_weight: 0,
    })
}

/// Exact byte-size formula for a [`FlatTagTable<u32>`] sized for `cap`
/// entries, delegated to the single-owner implementation in
/// [`crate::oracle::fused::memory::estimate_flat_tag_table_bytes`].
#[inline]
#[must_use]
pub(crate) const fn estimate_flat_tag_table_bytes(cap: usize) -> usize {
    crate::oracle::fused::memory::estimate_flat_tag_table_bytes(cap)
}

/// Fast 64-bit integer hash mixer (splitmix64 finalizer) used by compact
/// open-addressed [`FlatTagTable`] sets and Pass-1 duplicate tables.
#[inline]
#[must_use]
pub(crate) const fn mix_u64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Computes the backing `u64` word count for a [`TwoBitPrefilter`] sized for
/// `num_keys` admitted entries (`8` bits per key, rounded up to a power of two
/// of at least `64` bits; `0` when `num_keys == 0`).
#[inline]
#[must_use]
pub(crate) fn prefilter_word_count(num_keys: usize) -> usize {
    if num_keys == 0 {
        return 0;
    }
    let num_bits = num_keys.saturating_mul(8).max(64).next_power_of_two();
    num_bits / 64
}

/// Exact byte-size formula for a [`TwoBitPrefilter`] sized for `num_keys`
/// admitted entries, used to pre-admit memory before allocation.
#[inline]
#[must_use]
pub(crate) fn estimate_prefilter_bytes(num_keys: usize) -> usize {
    prefilter_word_count(num_keys).saturating_mul(size_of::<u64>())
}

/// Compact power-of-two 2-bit negative-probe prefilter attached to
/// [`FlatU64AdmitSet`] and [`FlatBytesAdmitSet`].
///
/// Each admitted key sets two independent bit positions derived from its 64-bit
/// hash (`h` and `h.rotate_right(32)`). Non-admitted rows fail in L1/L2 on a
/// single branchless bit check without probing [`FlatTagTable`].
pub(crate) struct TwoBitPrefilter {
    /// Backing bit-array words (`len * 64` is a power of two when non-empty).
    words: Vec<u64>,
    /// Bit index mask (`(words.len() * 64) - 1`, or `0` when empty).
    bit_mask: u64,
}

impl TwoBitPrefilter {
    /// Allocates a zero-initialized [`TwoBitPrefilter`] sized for `num_keys`
    /// admitted entries.
    #[must_use]
    pub(crate) fn with_capacity(num_keys: usize) -> Self {
        let word_count = prefilter_word_count(num_keys);
        if word_count == 0 {
            return Self {
                words: Vec::new(),
                bit_mask: 0,
            };
        }
        let bit_mask = (word_count.saturating_mul(64) - 1) as u64;
        Self {
            words: vec![0u64; word_count],
            bit_mask,
        }
    }

    /// Records the two bit positions of 64-bit hash `h` in this prefilter.
    #[inline]
    pub(crate) fn insert_hash(&mut self, h: u64) {
        if self.words.is_empty() {
            return;
        }
        let b0 = usize::try_from(h & self.bit_mask).expect("prefilter bit index fits in usize");
        let b1 = usize::try_from(h.rotate_right(32) & self.bit_mask)
            .expect("prefilter bit index fits in usize");
        self.words[b0 >> 6] |= 1_u64 << (b0 & 63);
        self.words[b1 >> 6] |= 1_u64 << (b1 & 63);
    }

    /// Returns `true` if both prefilter bits for 64-bit hash `h` are set.
    ///
    /// A `false` return is an exact negative proof that `h` is not in the
    /// admission set.
    #[inline]
    #[must_use]
    pub(crate) fn may_contain_hash(&self, h: u64) -> bool {
        Self::may_contain_hoisted(&self.words, self.bit_mask, h)
    }

    /// Branchless 2-bit prefilter check using caller-hoisted `(words, bit_mask)`
    /// registers so inner Pass-2 loops avoid reloading header fields per row.
    #[inline]
    #[must_use]
    pub(crate) fn may_contain_hoisted(words: &[u64], bit_mask: u64, h: u64) -> bool {
        if words.is_empty() {
            return false;
        }
        let b0 = usize::try_from(h & bit_mask).expect("prefilter bit index fits in usize");
        let b1 = usize::try_from(h.rotate_right(32) & bit_mask)
            .expect("prefilter bit index fits in usize");
        let w0 = words[b0 >> 6] >> (b0 & 63);
        let w1 = words[b1 >> 6] >> (b1 & 63);
        ((w0 & w1) & 1) != 0
    }

    /// Returns the backing `u64` words slice for hoisting out of row loops.
    #[inline]
    #[must_use]
    pub(crate) fn words(&self) -> &[u64] {
        &self.words
    }

    /// Returns the bit-index mask for hoisting out of row loops.
    #[inline]
    #[must_use]
    pub(crate) const fn bit_mask(&self) -> u64 {
        self.bit_mask
    }

    /// Returns heap bytes currently allocated by this prefilter.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.words.capacity().saturating_mul(size_of::<u64>())
    }
}

/// Compact open-addressed Pass-1 admission set for 64-bit integer scalar keys
/// (`u64` directly, or `i64` bit-cast via `i64::cast_unsigned`) with a hoisted
/// 2-bit negative-probe prefilter.
pub(crate) struct FlatU64AdmitSet {
    prefilter: TwoBitPrefilter,
    table: FlatTagTable<u32>,
    keys: Vec<u64>,
    admit_null: bool,
    eliminated_rows: u64,
    #[cfg(test)]
    prefilter_rejects: AtomicU64,
    #[cfg(test)]
    exact_probes: AtomicU64,
    _reservation: FusedReservation,
}

impl FlatU64AdmitSet {
    /// Builds a [`FlatU64AdmitSet`] from already-deduplicated `keys`,
    /// pre-admitting the projected table and 2-bit prefilter footprint before
    /// allocating, polling `cancel` every 4,096 keys, and reconciling the
    /// reservation to exact live bytes before returning.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` cannot
    /// admit the table and prefilter storage, or [`DataFusionError::Execution`]
    /// if `cancel` is triggered.
    pub(crate) fn try_from_keys(
        keys: Vec<u64>,
        admit_null: bool,
        eliminated_rows: u64,
        mut reservation: FusedReservation,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Self> {
        const POLL_MASK: usize = 4095;
        const PREFETCH_AHEAD: usize = 8;
        let est_bytes = keys
            .capacity()
            .saturating_mul(size_of::<u64>())
            .saturating_add(estimate_flat_tag_table_bytes(keys.len()))
            .saturating_add(estimate_prefilter_bytes(keys.len()));
        reservation.sync_exact(est_bytes)?;
        let mut prefilter = TwoBitPrefilter::with_capacity(keys.len());
        let mut table = FlatTagTable::with_capacity(keys.len());
        for (slot, &key) in keys.iter().enumerate() {
            if (slot & POLL_MASK) == 0 && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if let Some(&ahead_key) = keys.get(slot + PREFETCH_AHEAD) {
                let ah = mix_u64(ahead_key);
                table.prefetch(ah);
                if !prefilter.words.is_empty() {
                    let b0 = usize::try_from(ah & prefilter.bit_mask)
                        .expect("prefilter bit index fits in usize");
                    datafusion::physical_expr_common::binary_view_map::prefetch_slice_element(
                        &prefilter.words,
                        b0 >> 6,
                    );
                }
            }
            let h = mix_u64(key);
            prefilter.insert_hash(h);
            let idx = u32::try_from(slot).expect("admitted key slot fits in u32");
            table.insert_unique(h, idx, |&s| mix_u64(keys[s as usize]));
        }
        let actual_bytes = table
            .allocation_size()
            .saturating_add(prefilter.allocated_bytes())
            .saturating_add(keys.capacity().saturating_mul(size_of::<u64>()));
        reservation.sync_exact(actual_bytes)?;
        Ok(Self {
            prefilter,
            table,
            keys,
            admit_null,
            eliminated_rows,
            #[cfg(test)]
            prefilter_rejects: AtomicU64::new(0),
            #[cfg(test)]
            exact_probes: AtomicU64::new(0),
            _reservation: reservation,
        })
    }

    /// Returns the 2-bit prefilter backing words for hoisting out of Pass-2
    /// tight loops.
    #[inline]
    #[must_use]
    pub(crate) fn prefilter_words(&self) -> &[u64] {
        self.prefilter.words()
    }

    /// Returns the 2-bit prefilter bit mask for hoisting out of Pass-2 tight
    /// loops.
    #[inline]
    #[must_use]
    pub(crate) const fn prefilter_bit_mask(&self) -> u64 {
        self.prefilter.bit_mask()
    }

    /// Returns `true` when `key` is admitted into Pass 2, checking the
    /// caller-hoisted `(filter_words, filter_mask)` 2-bit prefilter before
    /// probing [`FlatTagTable`].
    #[inline]
    #[must_use]
    pub(crate) fn is_admitted_hoisted(
        &self,
        key: u64,
        filter_words: &[u64],
        filter_mask: u64,
    ) -> bool {
        if filter_words.is_empty() {
            return false;
        }
        let h = mix_u64(key);
        if !TwoBitPrefilter::may_contain_hoisted(filter_words, filter_mask, h) {
            #[cfg(test)]
            self.prefilter_rejects.fetch_add(1, AtomicOrdering::Relaxed);
            return false;
        }
        #[cfg(test)]
        self.exact_probes.fetch_add(1, AtomicOrdering::Relaxed);
        self.table
            .find(h, |&slot| self.keys[slot as usize] == key)
            .is_some()
    }

    /// Returns `true` when `key` is admitted into Pass 2.
    #[inline]
    #[must_use]
    pub(crate) fn is_admitted(&self, key: u64) -> bool {
        self.is_admitted_hoisted(key, self.prefilter.words(), self.prefilter.bit_mask())
    }

    /// Returns total admitted keys (including `NULL` when admitted).
    #[inline]
    #[must_use]
    pub(crate) fn admitted_key_count(&self) -> usize {
        self.keys.len() + usize::from(self.admit_null)
    }

    /// Returns the number of probes rejected by the 2-bit prefilter before
    /// touching [`FlatTagTable`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn prefilter_reject_count(&self) -> u64 {
        self.prefilter_rejects.load(AtomicOrdering::Relaxed)
    }

    /// Returns the number of probes that passed the 2-bit prefilter and
    /// executed an exact [`FlatTagTable`] lookup.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn exact_probe_count(&self) -> u64 {
        self.exact_probes.load(AtomicOrdering::Relaxed)
    }
}

/// Constant-size Pass-1 admission set for boolean scalar keys.
pub(crate) struct FlatBoolAdmitSet {
    admit_false: bool,
    admit_true: bool,
    admit_null: bool,
    eliminated_rows: u64,
    _reservation: FusedReservation,
}

impl FlatBoolAdmitSet {
    /// Constructs a [`FlatBoolAdmitSet`].
    #[must_use]
    pub(crate) fn new(
        admit_false: bool,
        admit_true: bool,
        admit_null: bool,
        eliminated_rows: u64,
        reservation: FusedReservation,
    ) -> Self {
        Self {
            admit_false,
            admit_true,
            admit_null,
            eliminated_rows,
            _reservation: reservation,
        }
    }

    /// Returns `true` when `val` is admitted into Pass 2.
    #[inline]
    #[must_use]
    pub(crate) const fn is_admitted(&self, val: bool) -> bool {
        if val {
            self.admit_true
        } else {
            self.admit_false
        }
    }

    /// Returns total admitted keys (including `NULL` when admitted).
    #[inline]
    #[must_use]
    pub(crate) const fn admitted_key_count(&self) -> usize {
        self.admit_false as usize + self.admit_true as usize + self.admit_null as usize
    }
}

/// Compact open-addressed Pass-1 admission set for UTF-8 / binary scalar keys
/// supporting zero-allocation borrowed `&[u8]` probes via [`HashedStringKey`],
/// [`StringArena`], and a hoisted 2-bit negative-probe prefilter.
pub(crate) struct FlatBytesAdmitSet {
    prefilter: TwoBitPrefilter,
    table: FlatTagTable<u32>,
    keys: Vec<HashedStringKey>,
    arena: StringArena,
    hasher: LocalByteHasher,
    admit_null: bool,
    eliminated_rows: u64,
    #[cfg(test)]
    prefilter_rejects: AtomicU64,
    #[cfg(test)]
    exact_probes: AtomicU64,
    _reservation: FusedReservation,
}

impl FlatBytesAdmitSet {
    /// Builds a [`FlatBytesAdmitSet`] by taking ownership of deduplicated
    /// `source_keys` and `source_arena`, pre-admitting both source and new set
    /// storage before allocating, polling `cancel` every 4,096 keys, dropping
    /// the owned source buffers, and reconciling the reservation to exact live
    /// bytes before returning.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` cannot
    /// admit the coexisting source and candidate set, or
    /// [`DataFusionError::Execution`] if `cancel` is triggered.
    pub(crate) fn try_from_owned_keys(
        source_keys: Vec<HashedStringKey>,
        source_arena: StringArena,
        admit_null: bool,
        eliminated_rows: u64,
        mut reservation: FusedReservation,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Self> {
        const POLL_MASK: usize = 4095;
        let source_bytes = source_keys
            .capacity()
            .saturating_mul(size_of::<HashedStringKey>())
            .saturating_add(source_arena.allocated_bytes());
        let mut regular_payload_bytes = 0usize;
        let mut regular_count = 0usize;
        let mut max_regular_len = 0usize;
        let mut oversized_bytes = 0usize;
        let mut oversized_count = 0usize;
        let mut inline_buf = [0u8; INLINE_STR_MAX];
        for (idx, &k) in source_keys.iter().enumerate() {
            if (idx & POLL_MASK) == 0 && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let len = k.as_bytes(&source_arena, &mut inline_buf).len();
            if len > INLINE_STR_MAX {
                if len > STRING_ARENA_SLAB_BYTES {
                    oversized_bytes = oversized_bytes.saturating_add(len);
                    oversized_count = oversized_count.saturating_add(1);
                } else {
                    regular_payload_bytes = regular_payload_bytes.saturating_add(len);
                    regular_count = regular_count.saturating_add(1);
                    max_regular_len = max_regular_len.max(len);
                }
            }
        }
        let arena_needed = regular_payload_bytes.saturating_add(oversized_bytes);
        let arena_est = StringArena::estimate_fresh_slab_bytes(
            regular_payload_bytes,
            regular_count,
            max_regular_len,
            oversized_bytes,
            oversized_count,
        );
        let est_bytes = source_keys
            .len()
            .saturating_mul(size_of::<HashedStringKey>())
            .saturating_add(estimate_flat_tag_table_bytes(source_keys.len()))
            .saturating_add(estimate_prefilter_bytes(source_keys.len()))
            .saturating_add(arena_est);
        reservation.sync_exact(source_bytes.saturating_add(est_bytes))?;

        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut prefilter = TwoBitPrefilter::with_capacity(source_keys.len());
        let mut arena = StringArena::with_capacity(arena_needed);
        let mut keys = Vec::with_capacity(source_keys.len());
        let mut table = FlatTagTable::with_capacity(source_keys.len());
        for (slot, &src) in source_keys.iter().enumerate() {
            if (slot & POLL_MASK) == 0 && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let b = src.as_bytes(&source_arena, &mut inline_buf);
            let k = HashedStringKey::from_bytes_with_hash(b, src.hash(), &mut arena);
            let h = k.hash();
            prefilter.insert_hash(h);
            keys.push(k);
            let idx = u32::try_from(slot).expect("admitted bytes slot fits in u32");
            table.insert_unique(h, idx, |&s| keys[s as usize].hash());
        }
        drop(source_keys);
        drop(source_arena);

        let actual_bytes = table
            .allocation_size()
            .saturating_add(prefilter.allocated_bytes())
            .saturating_add(keys.capacity().saturating_mul(size_of::<HashedStringKey>()))
            .saturating_add(arena.allocated_bytes());
        reservation.sync_exact(actual_bytes)?;
        Ok(Self {
            prefilter,
            table,
            keys,
            arena,
            hasher,
            admit_null,
            eliminated_rows,
            #[cfg(test)]
            prefilter_rejects: AtomicU64::new(0),
            #[cfg(test)]
            exact_probes: AtomicU64::new(0),
            _reservation: reservation,
        })
    }

    /// Returns `true` when borrowed `bytes` is admitted into Pass 2 with zero
    /// heap allocation, checking the 2-bit prefilter before probing
    /// [`FlatTagTable`].
    #[inline]
    #[must_use]
    pub(crate) fn is_admitted(&self, bytes: &[u8]) -> bool {
        if self.keys.is_empty() {
            return false;
        }
        let h = HashedStringKey::hash_bytes(bytes, &self.hasher);
        if !self.prefilter.may_contain_hash(h) {
            #[cfg(test)]
            self.prefilter_rejects.fetch_add(1, AtomicOrdering::Relaxed);
            return false;
        }
        #[cfg(test)]
        self.exact_probes.fetch_add(1, AtomicOrdering::Relaxed);
        self.table
            .find(h, |&slot| {
                let k = self.keys[slot as usize];
                k.hash() == h && k.eq_raw_bytes(bytes, &self.arena)
            })
            .is_some()
    }

    /// Returns total admitted keys (including `NULL` when admitted).
    #[inline]
    #[must_use]
    pub(crate) fn admitted_key_count(&self) -> usize {
        self.keys.len() + usize::from(self.admit_null)
    }

    /// Returns the number of probes rejected by the 2-bit prefilter before
    /// touching [`FlatTagTable`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn prefilter_reject_count(&self) -> u64 {
        self.prefilter_rejects.load(AtomicOrdering::Relaxed)
    }

    /// Returns the number of probes that passed the 2-bit prefilter and
    /// executed an exact [`FlatTagTable`] lookup.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn exact_probe_count(&self) -> u64 {
        self.exact_probes.load(AtomicOrdering::Relaxed)
    }
}

/// Typed compact open-addressed Pass-1 admission set shared read-only across
/// all Pass-2 parallel workers.
pub(crate) enum CompactAdmitSet {
    /// Signed 64-bit integer scalar admission set (stored as bit-cast `u64`).
    I64(FlatU64AdmitSet),
    /// Unsigned 64-bit integer scalar admission set.
    U64(FlatU64AdmitSet),
    /// Boolean scalar admission set.
    Bool(FlatBoolAdmitSet),
    /// UTF-8 / binary scalar admission set with borrowed `&[u8]` probes.
    Bytes(FlatBytesAdmitSet),
}

impl CompactAdmitSet {
    /// Returns total admitted scalar keys (including `NULL` when admitted).
    #[inline]
    #[must_use]
    pub(crate) fn admitted_key_count(&self) -> usize {
        match self {
            Self::I64(s) | Self::U64(s) => s.admitted_key_count(),
            Self::Bool(s) => s.admitted_key_count(),
            Self::Bytes(s) => s.admitted_key_count(),
        }
    }

    /// Returns total selected rows eliminated before Pass 2.
    #[inline]
    #[must_use]
    pub(crate) const fn eliminated_rows(&self) -> u64 {
        match self {
            Self::I64(s) | Self::U64(s) => s.eliminated_rows,
            Self::Bool(s) => s.eliminated_rows,
            Self::Bytes(s) => s.eliminated_rows,
        }
    }

    /// Returns `true` when SQL `NULL` is conservatively admitted into Pass 2.
    #[inline]
    #[must_use]
    pub(crate) const fn admit_null(&self) -> bool {
        match self {
            Self::I64(s) | Self::U64(s) => s.admit_null,
            Self::Bool(s) => s.admit_null,
            Self::Bytes(s) => s.admit_null,
        }
    }

    /// Returns `true` when `val` is admitted (for `I64` sets).
    #[inline]
    #[must_use]
    pub(crate) fn is_admitted_i64(&self, val: i64) -> bool {
        matches!(self, Self::I64(s) if s.is_admitted(val.cast_unsigned()))
    }

    /// Returns `true` when `val` is admitted (for `U64` sets).
    #[inline]
    #[must_use]
    pub(crate) fn is_admitted_u64(&self, val: u64) -> bool {
        matches!(self, Self::U64(s) if s.is_admitted(val))
    }

    /// Returns `true` when `val` is admitted (for `Bool` sets).
    #[inline]
    #[must_use]
    pub(crate) const fn is_admitted_bool(&self, val: bool) -> bool {
        matches!(self, Self::Bool(s) if s.is_admitted(val))
    }

    /// Returns `true` when borrowed `bytes` is admitted (for `Bytes` sets).
    #[inline]
    #[must_use]
    pub(crate) fn is_admitted_bytes(&self, bytes: &[u8]) -> bool {
        matches!(self, Self::Bytes(s) if s.is_admitted(bytes))
    }

    /// Returns total probes rejected by the 2-bit prefilter before touching
    /// [`FlatTagTable`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn prefilter_reject_count(&self) -> u64 {
        match self {
            Self::I64(s) | Self::U64(s) => s.prefilter_reject_count(),
            Self::Bytes(s) => s.prefilter_reject_count(),
            Self::Bool(_) => 0,
        }
    }

    /// Returns total probes that passed the 2-bit prefilter and executed an
    /// exact [`FlatTagTable`] lookup.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn exact_probe_count(&self) -> u64 {
        match self {
            Self::I64(s) | Self::U64(s) => s.exact_probe_count(),
            Self::Bytes(s) => s.exact_probe_count(),
            Self::Bool(_) => 0,
        }
    }
}

/// Whether a single admission owner's pass 1 covers every selected pinned file
/// and partition for the query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DomainCoverage {
    /// Pass 1 observes every selected pinned file and partition.
    Complete,
    /// Pass 1 covers only a subset of selected inputs or coverage cannot be
    /// proven.
    Incomplete,
}

/// Primary `ORDER BY` shape checked for restricted two-pass admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrimaryOrderKind {
    /// Primary sort is `COUNT(*) DESC`.
    CountStarDesc,
    /// Primary sort is any other expression or direction.
    Other,
}

/// Whether the pass-1 scalar key belongs to the final composite `GROUP BY` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScalarKeyMembership {
    /// Scalar key is a member of the final composite group key.
    InFinalGroupKey,
    /// Scalar key is absent from the final composite group key.
    #[cfg(test)]
    OutsideFinalGroupKey,
}

/// Whether the query contains a post-aggregation `HAVING` filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HavingClause {
    /// No `HAVING` predicate is present.
    Absent,
    /// A `HAVING` predicate is present.
    Present,
}

/// Whether deferred pass-2 group-key or aggregate expressions can raise a
/// runtime evaluation error that row elimination could suppress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExpressionFallibility {
    /// All deferred pass-2 expressions are infallible on valid input rows.
    Infallible,
    /// At least one deferred pass-2 expression is fallible.
    #[cfg(test)]
    Fallible,
}

/// Witness that one two-pass admission owner observes the complete selected
/// domain (all pinned files and partitions contributing to final groups).
///
/// Constructible only via [`Self::verify`], making split-worker (`Partial`) or
/// incomplete-domain two-pass specifications unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CompleteDomainProof {
    #[cfg(test)]
    output_mode: AggregateOutputMode,
}

impl CompleteDomainProof {
    /// Verifies that `output_mode` and `coverage` establish complete-domain
    /// ownership under a single admission owner.
    ///
    /// # Errors
    ///
    /// - Returns [`TwoPassDeclineReason::SplitWorkerDomain`] when `output_mode`
    ///   is [`AggregateOutputMode::Partial`].
    /// - Returns [`TwoPassDeclineReason::IncompleteDomainCoverage`] when
    ///   `coverage` is [`DomainCoverage::Incomplete`].
    pub(crate) const fn verify(
        output_mode: AggregateOutputMode,
        coverage: DomainCoverage,
        _total_selected_files: usize,
        _total_selected_partitions: usize,
    ) -> Result<Self, TwoPassDeclineReason> {
        if output_mode.is_partial() {
            return Err(TwoPassDeclineReason::SplitWorkerDomain);
        }
        if !matches!(coverage, DomainCoverage::Complete) {
            return Err(TwoPassDeclineReason::IncompleteDomainCoverage);
        }
        Ok(Self {
            #[cfg(test)]
            output_mode,
        })
    }

    /// Returns the proven non-partial [`AggregateOutputMode`] (`Single` or `Final`).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn output_mode(self) -> AggregateOutputMode {
        self.output_mode
    }
}

/// Plan-level facts evaluated by [`TwoPassAdmissionSpec::try_new`] to decide
/// eligibility for restricted two-pass candidate admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TwoPassEligibilityInput {
    /// Aggregate stage (`Single`, `Final`, or `Partial`).
    pub(crate) output_mode: AggregateOutputMode,
    /// Whether this single admission owner reads every selected pinned file and
    /// partition contributing to the query.
    pub(crate) domain_coverage: DomainCoverage,
    /// Total pinned files covered by pass 1.
    pub(crate) total_selected_files: usize,
    /// Total partitions covered by pass 1.
    pub(crate) total_selected_partitions: usize,
    /// Whether the pass-1 scalar key is a member of the final composite group key.
    pub(crate) scalar_key_membership: ScalarKeyMembership,
    /// Primary sort key shape.
    pub(crate) primary_order: PrimaryOrderKind,
    /// Secondary ordering on the pass-1 scalar key, or `None` if a secondary
    /// sort expression references any other column or aggregate.
    pub(crate) secondary_scalar_order: Option<SecondaryScalarOrder>,
    /// Presence of a `HAVING` filter.
    pub(crate) having_clause: HavingClause,
    /// Fallibility of deferred pass-2 expressions.
    pub(crate) expression_fallibility: ExpressionFallibility,
    /// SQL `LIMIT` (`fetch`).
    pub(crate) limit: usize,
    /// SQL `OFFSET` (`skip`).
    pub(crate) offset: usize,
}

/// Validated specification for restricted two-pass candidate admission.
///
/// Holding a [`TwoPassAdmissionSpec`] proves that the query satisfies the
/// module-level soundness theorem: complete-domain ownership under one
/// admission owner, `ORDER BY COUNT(*) DESC [, scalar ASC|DESC]` with
/// `scalar` in the final composite group key, no `HAVING`, no suppressible
/// fallible expressions, and a non-overflowing `retention_bound = limit + offset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TwoPassAdmissionSpec {
    #[cfg(test)]
    domain_proof: CompleteDomainProof,
    limit: usize,
    offset: usize,
    #[cfg(test)]
    retention_bound: usize,
    secondary_order: SecondaryScalarOrder,
}

impl TwoPassAdmissionSpec {
    /// Validates `input` against every soundness precondition and constructs an
    /// immutable [`TwoPassAdmissionSpec`].
    ///
    /// # Errors
    ///
    /// Returns the specific [`TwoPassDeclineReason`] explaining why restricted
    /// two-pass admission is unsound for `input` and ordinary aggregation must
    /// be retained.
    pub(crate) const fn try_new(
        input: TwoPassEligibilityInput,
    ) -> Result<Self, TwoPassDeclineReason> {
        let domain_proof = match CompleteDomainProof::verify(
            input.output_mode,
            input.domain_coverage,
            input.total_selected_files,
            input.total_selected_partitions,
        ) {
            Ok(proof) => proof,
            Err(reason) => return Err(reason),
        };
        #[cfg(not(test))]
        let _ = domain_proof;

        if matches!(input.having_clause, HavingClause::Present) {
            return Err(TwoPassDeclineReason::HasHavingPredicate);
        }
        if !matches!(input.primary_order, PrimaryOrderKind::CountStarDesc) {
            return Err(TwoPassDeclineReason::NonCountPrimaryOrder);
        }
        match input.scalar_key_membership {
            ScalarKeyMembership::InFinalGroupKey => {}
            #[cfg(test)]
            ScalarKeyMembership::OutsideFinalGroupKey => {
                return Err(TwoPassDeclineReason::ScalarKeyNotInGroupKey);
            }
        }
        let Some(secondary_order) = input.secondary_scalar_order else {
            return Err(TwoPassDeclineReason::UnsupportedSecondaryOrder);
        };
        match input.expression_fallibility {
            ExpressionFallibility::Infallible => {}
            #[cfg(test)]
            ExpressionFallibility::Fallible => {
                return Err(TwoPassDeclineReason::FallibleExpression);
            }
        }
        let Some(retention_bound) = input.limit.checked_add(input.offset) else {
            return Err(TwoPassDeclineReason::UnsupportedAggregateShape);
        };
        #[cfg(not(test))]
        let _ = retention_bound;

        Ok(Self {
            #[cfg(test)]
            domain_proof,
            limit: input.limit,
            offset: input.offset,
            #[cfg(test)]
            retention_bound,
            secondary_order,
        })
    }

    /// Returns the validated complete-domain proof.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn domain_proof(&self) -> CompleteDomainProof {
        self.domain_proof
    }

    /// Returns the SQL `LIMIT`.
    #[inline]
    #[must_use]
    pub(crate) const fn limit(&self) -> usize {
        self.limit
    }

    /// Returns the SQL `OFFSET`.
    #[inline]
    #[must_use]
    pub(crate) const fn offset(&self) -> usize {
        self.offset
    }

    /// Returns the singleton retention bound `N = limit + offset`.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn retention_bound(&self) -> usize {
        self.retention_bound
    }

    /// Returns the validated secondary tie-breaking order on the scalar key.
    #[inline]
    #[must_use]
    pub(crate) const fn secondary_order(&self) -> SecondaryScalarOrder {
        self.secondary_order
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::*;

    fn eligible_input(limit: usize, offset: usize) -> TwoPassEligibilityInput {
        TwoPassEligibilityInput {
            output_mode: AggregateOutputMode::Single,
            domain_coverage: DomainCoverage::Complete,
            total_selected_files: 2,
            total_selected_partitions: 2,
            scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
            primary_order: PrimaryOrderKind::CountStarDesc,
            secondary_scalar_order: Some(SecondaryScalarOrder::Asc { nulls_first: false }),
            having_clause: HavingClause::Absent,
            expression_fallibility: ExpressionFallibility::Infallible,
            limit,
            offset,
        }
    }

    #[test]
    fn split_worker_partial_mode_and_incomplete_coverage_must_decline() {
        let mut partial_input = eligible_input(1, 0);
        partial_input.output_mode = AggregateOutputMode::Partial;
        assert_eq!(
            TwoPassAdmissionSpec::try_new(partial_input),
            Err(TwoPassDeclineReason::SplitWorkerDomain)
        );

        let mut incomplete_input = eligible_input(1, 0);
        incomplete_input.domain_coverage = DomainCoverage::Incomplete;
        assert_eq!(
            TwoPassAdmissionSpec::try_new(incomplete_input),
            Err(TwoPassDeclineReason::IncompleteDomainCoverage)
        );

        let mut final_input = eligible_input(2, 1);
        final_input.output_mode = AggregateOutputMode::Final;
        let spec = TwoPassAdmissionSpec::try_new(final_input).expect("Final mode eligible");
        assert_eq!(
            spec.domain_proof().output_mode(),
            AggregateOutputMode::Final
        );
        assert_eq!(spec.retention_bound(), 3);
    }

    #[test]
    fn having_non_count_sort_bad_secondary_sort_missing_key_and_fallible_expr_decline() {
        let mut having_input = eligible_input(1, 0);
        having_input.having_clause = HavingClause::Present;
        assert_eq!(
            TwoPassAdmissionSpec::try_new(having_input),
            Err(TwoPassDeclineReason::HasHavingPredicate)
        );

        let mut non_count_input = eligible_input(1, 0);
        non_count_input.primary_order = PrimaryOrderKind::Other;
        assert_eq!(
            TwoPassAdmissionSpec::try_new(non_count_input),
            Err(TwoPassDeclineReason::NonCountPrimaryOrder)
        );

        let mut not_in_group_input = eligible_input(1, 0);
        not_in_group_input.scalar_key_membership = ScalarKeyMembership::OutsideFinalGroupKey;
        assert_eq!(
            TwoPassAdmissionSpec::try_new(not_in_group_input),
            Err(TwoPassDeclineReason::ScalarKeyNotInGroupKey)
        );

        let mut bad_secondary_input = eligible_input(1, 0);
        bad_secondary_input.secondary_scalar_order = None;
        assert_eq!(
            TwoPassAdmissionSpec::try_new(bad_secondary_input),
            Err(TwoPassDeclineReason::UnsupportedSecondaryOrder)
        );

        let mut fallible_input = eligible_input(1, 0);
        fallible_input.expression_fallibility = ExpressionFallibility::Fallible;
        assert_eq!(
            TwoPassAdmissionSpec::try_new(fallible_input),
            Err(TwoPassDeclineReason::FallibleExpression)
        );

        let overflow_input = eligible_input(usize::MAX, 1);
        assert_eq!(
            TwoPassAdmissionSpec::try_new(overflow_input),
            Err(TwoPassDeclineReason::UnsupportedAggregateShape)
        );
    }

    #[test]
    fn metric_constants_preserve_contract() {
        assert_eq!(TWO_PASS_ADMITTED_KEYS_METRIC, "two_pass_admitted_keys");
        assert_eq!(TWO_PASS_ELIMINATED_ROWS_METRIC, "two_pass_eliminated_rows");
        assert_eq!(TWO_PASS_DECLINED_METRIC, "two_pass_declined");
    }

    #[test]
    fn profitability_gate_declines_q14_q16_q40_q41_and_admits_profitable_composite_shapes() {
        // Q40: (URLHash: Int64, EventDate: Date32) -> all fixed -> decline.
        assert_eq!(
            select_profitable_scalar_key(&[DataType::Int64, DataType::Date32], None),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
        // Q41: (WindowClientWidth: Int16, WindowClientHeight: Int16) -> all fixed -> decline.
        assert_eq!(
            select_profitable_scalar_key(&[DataType::Int16, DataType::Int16], None),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
        // Q14: (SearchEngineID: Int16, SearchPhrase: Utf8) -> FixedPlusStr / low-card -> decline.
        assert_eq!(
            select_profitable_scalar_key(&[DataType::Int16, DataType::Utf8], None),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
        // Q16: (UserID: Int64, SearchPhrase: Utf8) -> FixedPlusStr -> decline.
        assert_eq!(
            select_profitable_scalar_key(&[DataType::Int64, DataType::Utf8], None),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
        // Pinned low-card Int16 on (Int16, Utf8, Utf8) -> decline.
        assert_eq!(
            select_profitable_scalar_key(
                &[DataType::Int16, DataType::Utf8, DataType::Utf8],
                Some(0),
            ),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
        // Unpinned (Int16, Int64, Utf8, Utf8) -> skips low-card Int16 (0) and selects Int64 (1).
        assert_eq!(
            select_profitable_scalar_key(
                &[
                    DataType::Int16,
                    DataType::Int64,
                    DataType::Utf8,
                    DataType::Utf8,
                ],
                None,
            ),
            Ok(1)
        );
        // Profitable (Int64, Utf8, Utf8) -> selects Int64 (0).
        assert_eq!(
            select_profitable_scalar_key(&[DataType::Int64, DataType::Utf8, DataType::Utf8], None,),
            Ok(0)
        );
        // Tier-1 (Utf8, Utf8) with pinned secondary scalar order -> admitted at pos 0.
        assert_eq!(
            select_profitable_scalar_key(&[DataType::Utf8, DataType::Utf8], Some(0)),
            Ok(0)
        );
    }

    /// Fixed-limit test memory pool whose `try_grow` refusal returns an empty
    /// `ResourcesExhausted` error with zero heap allocations, isolating
    /// table/prefilter allocations under `count_thread_allocations`.
    #[derive(Debug)]
    struct ZeroAllocLimitPool {
        limit: usize,
        reserved: std::sync::atomic::AtomicUsize,
    }

    impl ZeroAllocLimitPool {
        /// Creates a new zero-alloc refusal pool capped at `limit` bytes.
        fn new(limit: usize) -> Self {
            Self {
                limit,
                reserved: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl std::fmt::Display for ZeroAllocLimitPool {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "ZeroAllocLimitPool(limit={})", self.limit)
        }
    }

    impl MemoryPool for ZeroAllocLimitPool {
        fn name(&self) -> &'static str {
            "ZeroAllocLimitPool"
        }

        fn grow(
            &self,
            _reservation: &datafusion::execution::memory_pool::MemoryReservation,
            additional: usize,
        ) {
            self.reserved.fetch_add(additional, AtomicOrdering::SeqCst);
        }

        fn shrink(
            &self,
            _reservation: &datafusion::execution::memory_pool::MemoryReservation,
            shrink: usize,
        ) {
            self.reserved.fetch_sub(shrink, AtomicOrdering::SeqCst);
        }

        fn try_grow(
            &self,
            _reservation: &datafusion::execution::memory_pool::MemoryReservation,
            additional: usize,
        ) -> DataFusionResult<()> {
            let mut cur = self.reserved.load(AtomicOrdering::SeqCst);
            loop {
                let Some(next) = cur.checked_add(additional) else {
                    return Err(DataFusionError::ResourcesExhausted(String::new()));
                };
                if next > self.limit {
                    return Err(DataFusionError::ResourcesExhausted(String::new()));
                }
                match self.reserved.compare_exchange_weak(
                    cur,
                    next,
                    AtomicOrdering::SeqCst,
                    AtomicOrdering::SeqCst,
                ) {
                    Ok(_) => return Ok(()),
                    Err(actual) => cur = actual,
                }
            }
        }

        fn reserved(&self) -> usize {
            self.reserved.load(AtomicOrdering::SeqCst)
        }
    }

    /// Verifies tight-pool pre-admission refuses BEFORE allocating table or
    /// prefilter storage, while a generous pool allocates above baseline.
    ///
    /// # Panics
    ///
    /// Panics if refusal allocates beyond baseline or reservations do not settle.
    fn assert_flat_u64_admit_pre_admission_and_non_vacuity() {
        let tight_keys = vec![1_u64];
        let est_bytes = tight_keys
            .capacity()
            .saturating_mul(size_of::<u64>())
            .saturating_add(estimate_flat_tag_table_bytes(tight_keys.len()))
            .saturating_add(estimate_prefilter_bytes(tight_keys.len()));
        let baseline_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(32));
        let mut baseline_res = FusedReservation::new("test_tight_admit", &baseline_pool);
        let (baseline_out, baseline_refusal_allocs) =
            crate::oracle::fused::test_support::count_thread_allocations(|| {
                baseline_res.sync_exact(est_bytes)
            });
        assert!(matches!(
            baseline_out,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(baseline_refusal_allocs, 0);
        drop(baseline_res);
        assert_eq!(baseline_pool.reserved(), 0);

        let tight: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(32));
        let tight_res = FusedReservation::new("test_tight_admit", &tight);
        let (refused_out, refused_allocs) =
            crate::oracle::fused::test_support::count_thread_allocations(|| {
                FlatU64AdmitSet::try_from_keys(tight_keys, false, 0, tight_res, None)
            });
        let err = refused_out
            .err()
            .expect("32 B pool must refuse FlatU64AdmitSet pre-admission");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(
            refused_allocs, baseline_refusal_allocs,
            "refused FlatU64AdmitSet::try_from_keys must perform zero table/prefilter \
             allocations beyond sync_exact refusal baseline (got {refused_allocs}, baseline {baseline_refusal_allocs})"
        );
        assert_eq!(tight.reserved(), 0);

        let generous: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(1024 * 1024));
        let generous_keys: Vec<u64> = (0..64).collect();
        let generous_res = FusedReservation::new("test_generous_admit", &generous);
        let (generous_out, generous_allocs) =
            crate::oracle::fused::test_support::count_thread_allocations(|| {
                FlatU64AdmitSet::try_from_keys(generous_keys, false, 0, generous_res, None)
            });
        let generous_set = generous_out.expect("generous pool must admit FlatU64AdmitSet");
        assert!(
            generous_allocs > baseline_refusal_allocs,
            "generous FlatU64AdmitSet::try_from_keys must allocate table/prefilter above \
             refusal baseline (got {generous_allocs}, baseline {baseline_refusal_allocs})"
        );
        assert!(generous_set.is_admitted(42));
        drop(generous_set);
        assert_eq!(generous.reserved(), 0);
    }

    #[test]
    fn compact_admit_set_pre_admits_before_alloc_and_releases_on_drop() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        {
            let set = FlatU64AdmitSet::try_from_keys(
                vec![
                    10_i64.cast_unsigned(),
                    42_i64.cast_unsigned(),
                    (-7_i64).cast_unsigned(),
                ],
                true,
                15,
                FusedReservation::new("test_i64_admit", &pool),
                None,
            )
            .expect("admit i64 set");
            let i64_set = CompactAdmitSet::I64(set);
            assert!(i64_set.is_admitted_i64(42));
            assert!(i64_set.is_admitted_i64(-7));
            assert!(!i64_set.is_admitted_i64(99));
            assert!(i64_set.admit_null());
            assert_eq!(i64_set.admitted_key_count(), 4);
            assert_eq!(i64_set.eliminated_rows(), 15);
            assert!(pool.reserved() > 0);
        }
        assert_eq!(pool.reserved(), 0);

        {
            let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
            let mut arena = StringArena::default();
            let keys = vec![
                HashedStringKey::from_bytes(b"short", &mut arena, &hasher),
                HashedStringKey::from_bytes(
                    b"long_out_of_line_string_key_value",
                    &mut arena,
                    &hasher,
                ),
            ];
            let set = FlatBytesAdmitSet::try_from_owned_keys(
                keys,
                arena,
                false,
                50,
                FusedReservation::new("test_bytes_admit", &pool),
                None,
            )
            .expect("admit bytes set");
            let bytes_set = CompactAdmitSet::Bytes(set);
            assert!(bytes_set.is_admitted_bytes(b"short"));
            assert!(bytes_set.is_admitted_bytes(b"long_out_of_line_string_key_value"));
            assert!(!bytes_set.is_admitted_bytes(b"missing"));
            assert!(!bytes_set.admit_null());
            assert_eq!(bytes_set.admitted_key_count(), 2);
            assert_eq!(bytes_set.eliminated_rows(), 50);
            assert!(pool.reserved() > 0);
        }
        assert_eq!(pool.reserved(), 0);

        assert_flat_u64_admit_pre_admission_and_non_vacuity();
    }

    /// Verifies [`estimate_flat_tag_table_bytes`] matches DataFusion's exact
    /// `FlatTagTable::allocation_size()` across empty, small, boundary, and
    /// large capacities.
    #[test]
    fn estimate_flat_tag_table_bytes_matches_actual_allocation_size() {
        for cap in [0, 1, 11, 12, 13, 24, 25, 100, 1024, 4096] {
            let table: FlatTagTable<u32> = FlatTagTable::with_capacity(cap);
            assert_eq!(
                estimate_flat_tag_table_bytes(cap),
                table.allocation_size(),
                "estimate must match FlatTagTable::allocation_size for cap={cap}"
            );
        }
    }

    /// Helper constructing a baseline [`TwoPassCostInput`] for cost-model tests.
    fn test_cost_input(
        columns: &[TwoPassColumnCostInput],
        pinned_scalar_pos: Option<usize>,
        retention_bound: usize,
        estimated_rows: Option<usize>,
        memory_budget_bytes: Option<usize>,
    ) -> TwoPassCostInput<'_> {
        TwoPassCostInput {
            columns,
            pinned_scalar_pos,
            retention_bound,
            estimated_rows,
            has_filter: false,
            memory_budget_bytes,
            rider_col_count: 0,
            rider_work_weight: 0,
        }
    }

    /// Verifies [`select_profitable_scalar_key_with_cost`] uses cardinality,
    /// null counts, retention bounds, and memory budgets to admit profitable
    /// shapes and conservatively decline unprofitable or over-budget shapes.
    #[test]
    fn profitability_cost_model_uses_cardinality_nulls_retention_and_budget() {
        let base_cols = [
            TwoPassColumnCostInput {
                data_type: DataType::Int64,
                distinct_count: Some(90_000),
                null_count: Some(100),
                avg_byte_width: 8,
                is_computed: false,
            },
            TwoPassColumnCostInput::from_data_type(DataType::Utf8),
            TwoPassColumnCostInput::from_data_type(DataType::Utf8),
        ];
        let mem64 = Some(64 * 1024 * 1024);

        // High-NDV scalar key over 100k rows with small LIMIT+OFFSET -> profitable!
        assert_eq!(
            select_profitable_scalar_key_with_cost(&test_cost_input(
                &base_cols,
                None,
                10,
                Some(100_000),
                mem64,
            )),
            Ok(0)
        );

        // Low-NDV scalar key where every key repeats heavily -> MUST decline.
        let mut low_ndv_cols = base_cols.clone();
        low_ndv_cols[0].distinct_count = Some(1_000);
        assert_eq!(
            select_profitable_scalar_key_with_cost(&test_cost_input(
                &low_ndv_cols,
                Some(0),
                10,
                Some(100_000),
                mem64,
            )),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );

        // High null rate (>= 50% NULLs unconditionally admitted) -> MUST decline.
        let mut high_null_cols = base_cols.clone();
        high_null_cols[0].null_count = Some(60_000);
        assert_eq!(
            select_profitable_scalar_key_with_cost(&test_cost_input(
                &high_null_cols,
                Some(0),
                10,
                Some(100_000),
                mem64,
            )),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );

        // Retention bound >= NDV or >= estimated_rows -> MUST decline.
        assert_eq!(
            select_profitable_scalar_key_with_cost(&test_cost_input(
                &base_cols,
                Some(0),
                95_000,
                Some(100_000),
                mem64,
            )),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );

        // Uncosted huge retention bound (no row stats) -> conservatively decline.
        let uncosted_cols = [
            TwoPassColumnCostInput::from_data_type(DataType::Int64),
            TwoPassColumnCostInput::from_data_type(DataType::Utf8),
            TwoPassColumnCostInput::from_data_type(DataType::Utf8),
        ];
        assert_eq!(
            select_profitable_scalar_key_with_cost(&test_cost_input(
                &uncosted_cols,
                None,
                100_000,
                None,
                None,
            )),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );

        // Memory budget too tight for retention state -> decline.
        assert_eq!(
            select_profitable_scalar_key_with_cost(&test_cost_input(
                &base_cols,
                Some(0),
                10_000,
                Some(100_000),
                Some(64 * 1024),
            )),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
    }

    /// Verifies `FixedPlusStr` shapes (`Q16` `UserID: Int64 + SearchPhrase: Utf8`
    /// and `Q14` `SearchEngineID: Int32 + SearchPhrase: Utf8`) stay on the
    /// memory-bounded single-pass grouped path and do NOT take the two-pass
    /// 64-bit scalar path even on 100M-row scans or with high-NDV statistics.
    #[test]
    fn fixed_plus_str_q16_declines_two_pass_to_safe_grouped_path() {
        let q16_uncosted_ndv = [
            TwoPassColumnCostInput::from_data_type(DataType::Int64),
            TwoPassColumnCostInput::from_data_type(DataType::Utf8),
        ];
        // Large 100M-row scan without NDV stats (Q16) -> declines to safe grouped path.
        assert_eq!(
            select_profitable_scalar_key_with_cost(&TwoPassCostInput {
                columns: &q16_uncosted_ndv,
                pinned_scalar_pos: None,
                retention_bound: 10,
                estimated_rows: Some(100_000_000),
                has_filter: false,
                memory_budget_bytes: None,
                rider_col_count: 0,
                rider_work_weight: 0,
            }),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
        // Tiny scan without NDV stats -> declines.
        assert_eq!(
            select_profitable_scalar_key_with_cost(&TwoPassCostInput {
                columns: &q16_uncosted_ndv,
                pinned_scalar_pos: None,
                retention_bound: 10,
                estimated_rows: Some(500),
                has_filter: false,
                memory_budget_bytes: None,
                rider_col_count: 0,
                rider_work_weight: 0,
            }),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
        // Explicit high-NDV Q16 -> still declines to single-pass FixedPlusStr.
        let q16_high_ndv = [
            TwoPassColumnCostInput {
                data_type: DataType::Int64,
                distinct_count: Some(90_000),
                null_count: Some(0),
                avg_byte_width: 8,
                is_computed: false,
            },
            TwoPassColumnCostInput::from_data_type(DataType::Utf8),
        ];
        assert_eq!(
            select_profitable_scalar_key_with_cost(&TwoPassCostInput {
                columns: &q16_high_ndv,
                pinned_scalar_pos: None,
                retention_bound: 10,
                estimated_rows: Some(100_000),
                has_filter: false,
                memory_budget_bytes: Some(64 * 1024 * 1024),
                rider_col_count: 0,
                rider_work_weight: 0,
            }),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
        // Q14 (SearchEngineID: Int32, SearchPhrase: Utf8) -> declines.
        let q14_int32 = [
            TwoPassColumnCostInput::from_data_type(DataType::Int32),
            TwoPassColumnCostInput::from_data_type(DataType::Utf8),
        ];
        assert_eq!(
            select_profitable_scalar_key_with_cost(&TwoPassCostInput {
                columns: &q14_int32,
                pinned_scalar_pos: None,
                retention_bound: 10,
                estimated_rows: Some(100_000_000),
                has_filter: true,
                memory_budget_bytes: None,
                rider_col_count: 0,
                rider_work_weight: 0,
            }),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
    }

    /// Proves that [`FlatU64AdmitSet`] and [`FlatBytesAdmitSet`] attach a
    /// pre-admitted 2-bit prefilter that rejects non-admitted keys before
    /// touching [`FlatTagTable`] (zero false negatives and >= 90% prefilter
    /// rejection rate on misses).
    #[test]
    fn two_bit_prefilter_rejects_misses_before_exact_table_probe() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));

        // 1. FlatU64AdmitSet proof.
        {
            let admitted_keys: Vec<u64> = (0..512_u64).map(|i| i * 3 + 7).collect();
            let set = FlatU64AdmitSet::try_from_keys(
                admitted_keys.clone(),
                false,
                10_000,
                FusedReservation::new("test_u64_prefilter", &pool),
                None,
            )
            .expect("build FlatU64AdmitSet");

            // Exact reservation includes table + keys + prefilter.
            let expected_prefilter = estimate_prefilter_bytes(admitted_keys.len());
            assert!(expected_prefilter > 0);
            assert!(pool.reserved() >= expected_prefilter);

            // Zero false negatives on all admitted keys.
            for &k in &admitted_keys {
                assert!(set.is_admitted(k), "admitted key {k} must not be rejected");
            }
            assert_eq!(set.prefilter_reject_count(), 0);
            assert_eq!(set.exact_probe_count(), admitted_keys.len() as u64);

            // Probe 10,000 non-admitted keys: >= 90% must fail in prefilter
            // before touching FlatTagTable.
            let misses = 10_000_u64;
            for i in 0..misses {
                let k = 1_000_000 + i;
                assert!(!set.is_admitted(k));
            }
            let rejects = set.prefilter_reject_count();
            let exact = set.exact_probe_count();
            assert_eq!(rejects + exact, admitted_keys.len() as u64 + misses);
            assert!(
                rejects >= (misses * 90) / 100,
                "expected >= 90% prefilter rejection on misses, got {rejects}/{misses}"
            );
        }
        assert_eq!(pool.reserved(), 0);

        // 2. FlatBytesAdmitSet proof.
        {
            let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
            let mut arena = StringArena::default();
            let raw_admitted: Vec<String> =
                (0..256).map(|i| format!("admitted_key_{i:04}")).collect();
            let keys: Vec<HashedStringKey> = raw_admitted
                .iter()
                .map(|s| HashedStringKey::from_bytes(s.as_bytes(), &mut arena, &hasher))
                .collect();
            let set = FlatBytesAdmitSet::try_from_owned_keys(
                keys,
                arena,
                false,
                5_000,
                FusedReservation::new("test_bytes_prefilter", &pool),
                None,
            )
            .expect("build FlatBytesAdmitSet");

            for s in &raw_admitted {
                assert!(set.is_admitted(s.as_bytes()));
            }
            assert_eq!(set.prefilter_reject_count(), 0);
            assert_eq!(set.exact_probe_count(), raw_admitted.len() as u64);

            let misses = 5_000_u64;
            for i in 0..misses {
                let probe = format!("absent_candidate_key_{i:06}");
                assert!(!set.is_admitted(probe.as_bytes()));
            }
            let rejects = set.prefilter_reject_count();
            let exact = set.exact_probe_count();
            assert_eq!(rejects + exact, raw_admitted.len() as u64 + misses);
            assert!(
                rejects >= (misses * 90) / 100,
                "expected >= 90% bytes prefilter rejection on misses, got {rejects}/{misses}"
            );
        }
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies that cheap rider-free computed mixed grouping (Q18-like)
    /// declines when selectivity is unknown or low-elimination, admits only
    /// under credible high-elimination NDV, and preserves Q32-style shapes
    /// carrying deferred scalar riders.
    #[test]
    fn admission_computed_mixed_requires_high_elimination_evidence_and_preserves_q32() {
        let mut q18_cols = [
            TwoPassColumnCostInput {
                data_type: DataType::Int64,
                distinct_count: None,
                null_count: None,
                avg_byte_width: 8,
                is_computed: false,
            },
            TwoPassColumnCostInput {
                data_type: DataType::Int32,
                distinct_count: None,
                null_count: None,
                avg_byte_width: 4,
                is_computed: true,
            },
            TwoPassColumnCostInput::from_data_type(DataType::Utf8),
        ];
        // Unknown NDV (large or uncosted) -> declines speculative two-pass.
        assert_eq!(
            select_profitable_scalar_key_with_cost(&test_cost_input(
                &q18_cols,
                None,
                10,
                Some(100_000_000),
                None,
            )),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
        assert_eq!(
            select_profitable_scalar_key_with_cost(&test_cost_input(
                &q18_cols, None, 10, None, None
            )),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
        // Low-elimination NDV (Q18 ~17.6M/100M and ~60k/100k) -> declines.
        q18_cols[0].distinct_count = Some(17_630_000);
        assert_eq!(
            select_profitable_scalar_key_with_cost(&test_cost_input(
                &q18_cols,
                None,
                10,
                Some(100_000_000),
                None,
            )),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
        q18_cols[0].distinct_count = Some(60_000);
        assert_eq!(
            select_profitable_scalar_key_with_cost(&test_cost_input(
                &q18_cols,
                None,
                10,
                Some(100_000),
                None,
            )),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
        // High-elimination NDV (~90% singletons) -> admits two-pass.
        q18_cols[0].distinct_count = Some(95_000);
        assert_eq!(
            select_profitable_scalar_key_with_cost(&test_cost_input(
                &q18_cols,
                None,
                10,
                Some(100_000),
                None,
            )),
            Ok(0)
        );
    }

    /// Verifies Q32-style shapes with deferred scalar riders remain admitted
    /// when NDV is high or uncosted and decline only when NDV shows poor
    /// elimination.
    #[test]
    fn admission_preserves_q32_rider_shapes_and_declines_low_ndv() {
        let q32_uncosted = [
            TwoPassColumnCostInput::from_data_type(DataType::Int64),
            TwoPassColumnCostInput::from_data_type(DataType::Int32),
        ];
        assert_eq!(
            select_profitable_scalar_key_with_cost(&TwoPassCostInput {
                columns: &q32_uncosted,
                pinned_scalar_pos: None,
                retention_bound: 10,
                estimated_rows: None,
                has_filter: false,
                memory_budget_bytes: None,
                rider_col_count: 2,
                rider_work_weight: 20,
            }),
            Ok(0)
        );

        let mut q32_costed = q32_uncosted.clone();
        q32_costed[0].distinct_count = Some(95_000);
        assert_eq!(
            select_profitable_scalar_key_with_cost(&TwoPassCostInput {
                columns: &q32_costed,
                pinned_scalar_pos: None,
                retention_bound: 10,
                estimated_rows: Some(100_000),
                has_filter: false,
                memory_budget_bytes: None,
                rider_col_count: 2,
                rider_work_weight: 20,
            }),
            Ok(0)
        );

        q32_costed[0].distinct_count = Some(1_000);
        assert_eq!(
            select_profitable_scalar_key_with_cost(&TwoPassCostInput {
                columns: &q32_costed,
                pinned_scalar_pos: None,
                retention_bound: 10,
                estimated_rows: Some(100_000),
                has_filter: false,
                memory_budget_bytes: None,
                rider_col_count: 2,
                rider_work_weight: 20,
            }),
            Err(TwoPassDeclineReason::UnprofitableShape)
        );
    }
}
